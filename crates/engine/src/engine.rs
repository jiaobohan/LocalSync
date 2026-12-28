//! 引擎：本机映射操作、扫描编排、清单服务与差异计划。
//!
//! 所有状态变更都经过 `store` 的事务；本模块只做协议编排与校验。
//! 请求槽约束：同一方向上同时最多一个未完成请求。CLI 与测试按此串行使用，
//! 收到不属于当前请求的响应即视为协议错误。
//!
//! M4 起本模块还负责：
//!
//! - 扫描本机映射根并推进代数（[`Engine::refresh_local`]）；
//! - 接收侧按规范序列重算清单摘要（`receiver`）；
//! - 用 `diff` 生成计划（[`Engine::plan`]）与基线读取；
//! - 文件监听的启停与脏路径收集（[`Engine::start_watching`] / [`Engine::take_dirty`]）；
//! - 本地根的归一化去重与嵌套重叠预检；
//! - M6 的同步方向租约（`sync_leases`）与 G2 入站仲裁；严格与宽松模式共用。

use std::{
    collections::{HashMap, HashSet},
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

use localsync_diff::{
    Baseline, CompareMode, ConflictChoice, IgnoreRules, MappingPlan, plan_mapping_with_ignores,
};
use localsync_fs::{ScanOptions, ScanReport, check_reserved_area, digest_entries, scan};
use localsync_platform::{self as platform, Watcher};
use localsync_proto::{
    Capabilities, ChunkLimits, DeviceId, Digest, Fault, FaultCode, MAX_DETAIL_BYTES, MAX_MAPPINGS,
    MAX_SHARE_NAME_BYTES, ManifestBegin, ManifestChunk, ManifestChunker, ManifestEnd,
    ManifestEntry, ManifestNotModified, ManifestOpen, MappingId, MappingInfo, MappingState,
    MappingsGet, MappingsListing, Msg, PathBytes, PathKey, PathStyle, PeerName, ShareName,
    SyncMode,
};
use localsync_store::{DirectoryRecord, HashCacheEntry, MappingRecord, ShareRecord, Store};
use localsync_transport::Session;

use crate::{
    EngineError, EngineHooks, HookPoint, LocalManifestSource, LocalSnapshot, ManifestSource,
    NoHooks, Result, SharedClock, StoreHashCache, SystemClock,
    receiver::{ManifestReceiver, ManifestSummary},
};

/// 同一映射根两次残留临时文件清理之间的最小间隔。
const STALE_TEMP_CLEAN_INTERVAL_MS: i64 = 60_000;

/// 一次清单请求的终局。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestOutcome {
    /// 代数与摘要都没变，源端未发送清单。
    NotModified {
        /// 源端当前代数。
        generation: u64,
        /// 源端当前摘要。
        digest: Digest,
    },
    /// 收到完整清单并通过结构与计数校验。
    Received(ManifestSummary),
}

/// 本进程缓存的对端清单。
///
/// `MANIFEST_SKIP` 只允许在**真正拿到过**同一份清单后使用：`entries = None`
/// 表示只收到过摘要（`fetch_manifest`），此时可以跳过摘要交换，但不能用于
/// 差异计划；`fetch_manifest_with_entries` 只有在条目命中时才发 `known_*`。
/// 缓存不持久化，进程重启后首轮检查仍是完整交换。
#[derive(Debug, Clone)]
struct PeerManifest {
    summary: ManifestSummary,
    entries: Option<Arc<Vec<ManifestEntry>>>,
}

/// 一次入站消息处理后的去向。
pub(crate) enum ServeControl {
    /// 继续服务下一条请求。
    Continue,
    /// 对端已结束会话。
    Closed,
}

/// 扫描配置。启用扫描时存在；夹具模式为 `None`。
#[derive(Debug, Clone, Copy)]
struct ScanConfig {
    style: PathStyle,
    force_rehash: bool,
}

/// 同步会话所处阶段（G2 方向互斥的仲裁依据）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SyncPhase {
    /// 已抢占方向，正在取对端清单。
    Fetching,
    /// 已拿到清单、正在生成计划 / 等待 G3 确认。
    Planning,
    /// 已开始写本机（拉取 / 回收站），此阶段拒绝任何反向请求。
    Executing,
    /// 正在做同步后一致性校验。
    Verifying,
}

/// 一条映射上的同步方向租约（严格 / 宽松共用）。
#[derive(Debug, Clone)]
struct SyncLease {
    directory_id: i64,
    local: DeviceId,
    peer: DeviceId,
    phase: SyncPhase,
    /// 租约存活令牌的弱引用；预演 future / `PreparedSync` 全部丢弃后失效。
    token: Weak<()>,
}

impl SyncLease {
    fn is_active(&self) -> bool {
        self.token.upgrade().is_some()
    }
}

/// 方向租约的存活令牌。
///
/// 预演 future 被中途丢弃（宿主断开 / 测试 `select!`）时无法调用
/// [`Engine::abort_prepare`]；最后一个令牌克隆销毁后弱引用失效，
/// 租约自动视为已释放，不会把映射永久卡在 `Busy`。
#[derive(Debug, Clone)]
pub(crate) struct SyncLeaseGuard(Arc<()>);

impl SyncLeaseGuard {
    fn new() -> Self {
        Self(Arc::new(()))
    }

    fn token(&self) -> Weak<()> {
        Arc::downgrade(&self.0)
    }
}

/// 编排引擎。持有持久化句柄与清单来源；会话状态由方法参数显式传入。
pub struct Engine {
    store: Store,
    source: Arc<dyn ManifestSource>,
    /// 启用真实扫描时的快照仓库；夹具模式为 `None`。
    local: Option<Arc<LocalManifestSource>>,
    capabilities: Capabilities,
    /// 本进程内收到的对端清单（摘要 + 可选条目）。列表里的摘要不能单独作为
    /// 跳过依据：只有真正收到过完整清单后才允许发送 `known_*`。
    peer_manifests: HashMap<MappingId, PeerManifest>,
    /// 扫描配置（`None` 表示只用夹具 / 不扫描）。
    scanning: Option<ScanConfig>,
    /// 已启动的文件监听（本机目录 → watcher）。
    watchers: HashMap<i64, Watcher>,
    /// 同步方向租约（映射 → 租约）。严格与宽松模式共用，保证同一会话
    /// 同一时刻只处理一个同步方向。
    sync_leases: HashMap<MappingId, SyncLease>,
    /// 本轮同步里预取窗口达到过的最大深度（诊断用）。
    ///
    /// 1 表示逐文件往返（未协商 `PIPELINED_TRANSFER` 或没有可预取的后续项）。
    /// 测试用它证明流水线真的在工作，排障时也能区分"没预取"与"预取了但没快"。
    pipeline_watermark: usize,
    /// 每个映射根最近一次清理残留临时文件的时间（`now_ms`）。
    ///
    /// 拉取循环逐文件清理 `.localsync/tmp` 是纯开销（2000 个小文件 = 2000 次目录扫描），
    /// 改为一轮同步开头清理、直调单文件接口时按间隔兜底。
    temp_cleanup: HashMap<PathBuf, i64>,
    /// 时间源；测试可注入确定性时钟。
    clock: SharedClock,
    /// 持久化边界故障注入点；生产为空钩子。
    hooks: Arc<dyn EngineHooks>,
    /// 本端发布的映射集合 / 名称 / 授权状态已变化，等待告知在线对端。
    listing_dirty: bool,
    /// 收到对端 `MappingsChanged`：对端列表可能已过期，空闲点重新拉取。
    peer_listing_stale: bool,
    /// 收到对端 `PeerNameChanged`：等待宿主在安全点更新信任库与界面。
    peer_name_update: Option<(DeviceId, PeerName)>,
}

impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine")
            .field("capabilities", &self.capabilities)
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// 创建引擎。`capabilities` 是握手后的协商结果（决定能否使用 `MANIFEST_SKIP`）。
    #[must_use]
    pub fn new(store: Store, source: Arc<dyn ManifestSource>, capabilities: Capabilities) -> Self {
        Self {
            store,
            source,
            local: None,
            capabilities,
            peer_manifests: HashMap::new(),
            scanning: None,
            watchers: HashMap::new(),
            sync_leases: HashMap::new(),
            pipeline_watermark: 0,
            temp_cleanup: HashMap::new(),
            clock: Arc::new(SystemClock),
            hooks: Arc::new(NoHooks),
            listing_dirty: false,
            peer_listing_stale: false,
            peer_name_update: None,
        }
    }

    /// 启用真实目录扫描的引擎。
    ///
    /// `style` 取 `platform::path_style()`；mtime 容差按每条映射的根路径探测。
    #[must_use]
    pub fn with_scanning(store: Store, capabilities: Capabilities, style: PathStyle) -> Self {
        let local = Arc::new(LocalManifestSource::new());
        let source: Arc<dyn ManifestSource> = Arc::clone(&local) as Arc<dyn ManifestSource>;
        Self {
            store,
            source,
            local: Some(local),
            capabilities,
            peer_manifests: HashMap::new(),
            scanning: Some(ScanConfig {
                style,
                force_rehash: false,
            }),
            watchers: HashMap::new(),
            sync_leases: HashMap::new(),
            pipeline_watermark: 0,
            temp_cleanup: HashMap::new(),
            clock: Arc::new(SystemClock),
            hooks: Arc::new(NoHooks),
            listing_dirty: false,
            peer_listing_stale: false,
            peer_name_update: None,
        }
    }

    /// 本轮同步的预取窗口最大深度；新一轮开始时归零。
    #[must_use]
    pub fn pipeline_watermark(&self) -> usize {
        self.pipeline_watermark
    }

    /// 记一次预取窗口深度；只增不减，由新一轮开始时归零。
    pub(crate) fn note_pipeline_depth(&mut self, depth: usize) {
        self.pipeline_watermark = self.pipeline_watermark.max(depth);
    }

    /// 新一轮执行开始：清掉上一轮的水位。
    pub(crate) fn reset_pipeline_watermark(&mut self) {
        self.pipeline_watermark = 0;
    }

    /// 按间隔清理映射根下的残留临时文件。
    ///
    /// `fs::cleanup_stale_temps` 每次要递归遍历 `.localsync/tmp`；拉取循环里逐文件调用
    /// 在 2000 个小文件上是 2000 次多余扫描。这里按映射根节流到
    /// [`STALE_TEMP_CLEAN_INTERVAL_MS`]，返回是否真的执行了清理。
    pub(crate) fn cleanup_stale_temps_occasionally(&mut self, root: &Path) -> bool {
        let now = self.now_ms();
        if let Some(last) = self.temp_cleanup.get(root)
            && now.saturating_sub(*last) < STALE_TEMP_CLEAN_INTERVAL_MS
        {
            return false;
        }
        self.temp_cleanup.insert(root.to_path_buf(), now);
        let _ = localsync_fs::cleanup_stale_temps(root);
        true
    }

    /// 替换时间源。测试夹具在创建引擎后注入 `TestClock`。
    pub fn set_clock(&mut self, clock: SharedClock) {
        self.clock = clock;
    }

    /// 替换故障注入钩子。生产路径保持默认 [`NoHooks`]。
    pub fn set_hooks(&mut self, hooks: Arc<dyn EngineHooks>) {
        self.hooks = hooks;
    }

    /// 当前时间（Unix 毫秒）。
    #[must_use]
    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    /// 到达注入点；未注入时立即返回。
    pub(crate) fn hit(&self, point: HookPoint) -> Result<()> {
        self.hooks.hit(point)?;
        Ok(())
    }

    /// 抢占某映射的同步方向。已有活动同步会话时返回 [`EngineError::StrictBusy`]。
    ///
    /// 返回的令牌必须与本次预演结果一起存活；令牌全部丢弃即视为释放。
    pub(crate) fn begin_sync(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
    ) -> Result<SyncLeaseGuard> {
        self.sync_leases.retain(|_, lease| lease.is_active());
        let directory_id = self
            .local_directory_of(mapping_id)?
            .ok_or(EngineError::MappingNotAccepted(mapping_id))?;
        if self
            .sync_leases
            .values()
            .any(|lease| lease.directory_id == directory_id)
        {
            return Err(EngineError::StrictBusy { mapping_id });
        }
        let guard = SyncLeaseGuard::new();
        self.sync_leases.insert(
            mapping_id,
            SyncLease {
                directory_id,
                local: session.local_device_id(),
                peer: session.peer_device_id(),
                phase: SyncPhase::Fetching,
                token: guard.token(),
            },
        );
        Ok(guard)
    }

    /// 推进同步会话阶段；未持有有效租约时是空操作。
    pub(crate) fn set_sync_phase(&mut self, mapping_id: MappingId, phase: SyncPhase) {
        if let Some(lease) = self.sync_leases.get_mut(&mapping_id)
            && lease.is_active()
        {
            lease.phase = phase;
        }
    }

    /// 释放同步方向。
    pub(crate) fn end_sync(&mut self, mapping_id: MappingId) {
        self.sync_leases.remove(&mapping_id);
    }

    /// G2：本机是否应拒绝对端的反向请求。
    ///
    /// 仲裁规则与连接仲裁一致：双方同时发起时设备 ID 小者保留。
    /// - 同一本机目录已有对其他设备的同步方向：拒绝；
    /// - 本机已进入计划 / 执行 / 校验阶段：任何反向请求一律拒绝（先发起者优先）；
    /// - 本机仍在取清单：本机较小时拒绝对端（本机胜），较大时先服务对端
    ///   （对端小者胜，本机稍后会收到对端的 `Busy` 并退让）。
    pub(crate) fn sync_rejects_inbound(&self, mapping_id: MappingId, peer: DeviceId) -> bool {
        let Ok(Some(directory_id)) = self.local_directory_of(mapping_id) else {
            return false;
        };
        self.sync_leases
            .values()
            .filter(|lease| lease.is_active() && lease.directory_id == directory_id)
            .any(|lease| {
                if lease.peer != peer {
                    return true;
                }
                match lease.phase {
                    SyncPhase::Fetching => lease.local < lease.peer,
                    SyncPhase::Planning | SyncPhase::Executing | SyncPhase::Verifying => true,
                }
            })
    }

    fn local_directory_of(&self, mapping_id: MappingId) -> Result<Option<i64>> {
        Ok(self
            .store
            .mapping(mapping_id)?
            .and_then(|record| record.local_directory_id))
    }

    /// 是否启用真实扫描。
    #[must_use]
    pub fn scanning_enabled(&self) -> bool {
        self.scanning.is_some()
    }

    /// 协商后的能力位。
    #[must_use]
    pub(crate) fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    /// 路径归一化风格；未启用扫描时返回 `None`。
    #[must_use]
    pub(crate) fn scanning_style(&self) -> Option<PathStyle> {
        self.scanning.map(|config| config.style)
    }

    /// 强制下一次扫描忽略哈希缓存。
    pub fn set_force_rehash(&mut self, force: bool) {
        if let Some(config) = self.scanning.as_mut() {
            config.force_rehash = force;
        }
    }

    /// 本地快照（最近一次扫描结果）。
    #[must_use]
    pub fn local_snapshot(&self, mapping_id: MappingId) -> Option<Arc<LocalSnapshot>> {
        let directory_id = self
            .store
            .mapping(mapping_id)
            .ok()
            .flatten()
            .and_then(|record| record.local_directory_id)?;
        self.local.as_ref()?.snapshot(directory_id)
    }

    /// 只读存储句柄。
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// 可变存储句柄（CLI 的本地命令用）。
    pub fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    /// 创建映射并生成随机 `mapping_id`。
    ///
    /// 同一本机目录对应一个本地共享项；目录已被共享时只补一条该对端的映射。
    pub fn create_mapping(
        &mut self,
        peer: localsync_proto::DeviceId,
        local_root: Vec<u8>,
    ) -> Result<MappingRecord> {
        let local_root = self.resolve_local_root(&local_root)?;
        let mapping_id = generate_mapping_id()?;
        if let Some(share) = self.share_for_root(&local_root)? {
            self.ensure_share_root_available(&local_root, Some(share.share_id))?;
            if let Some(existing) = self.outgoing_for_peer_root(peer, &local_root)? {
                return Err(EngineError::MappingRootConflict { existing });
            }
            let record =
                self.store
                    .add_share_mapping(share.share_id, peer, mapping_id, self.now_ms())?;
            self.ensure_share_mappings()?;
            self.note_listing_dirty();
            return Ok(record);
        }
        self.ensure_share_root_available(&local_root, None)?;

        // 本地共享项默认对全部已配对设备可见；目标设备即使尚未配对也保留映射。
        let mut targets = vec![peer];
        targets.extend(
            self.trusted_peers()?
                .into_iter()
                .filter(|trusted| *trusted != peer),
        );
        let mut mappings = Vec::with_capacity(targets.len());
        for target in targets {
            mappings.push((target, generate_mapping_id()?));
        }
        let target_id = mappings[0].1;
        let name = self.default_share_name(&local_root)?;
        self.store
            .create_share(&local_root, &name, &mappings, self.now_ms())?;
        self.note_listing_dirty();
        self.store
            .mapping(target_id)?
            .ok_or(EngineError::UnknownMapping(target_id))
    }

    /// 创建本地共享项目；当前策略是对全部已配对设备可见。
    pub fn create_share(&mut self, local_root: Vec<u8>, name: String) -> Result<ShareRecord> {
        let local_root = self.resolve_local_root(&local_root)?;
        self.ensure_share_root_available(&local_root, None)?;
        let name = self.normalize_share_name(&local_root, &name)?;
        let peers = self.trusted_peers()?;
        let mut mappings = Vec::with_capacity(peers.len());
        for peer in peers {
            mappings.push((peer, generate_mapping_id()?));
        }
        let share = self
            .store
            .create_share(&local_root, &name, &mappings, self.now_ms())?;
        self.note_listing_dirty();
        Ok(share)
    }

    /// 本地共享项目列表。
    pub fn shares(&self) -> Result<Vec<ShareRecord>> {
        Ok(self.store.shares()?)
    }

    /// 取一个本地共享项目。
    pub fn share(&self, share_id: i64) -> Result<Option<ShareRecord>> {
        Ok(self.store.share(share_id)?)
    }

    /// 为全部已配对设备补齐共享映射；返回新建的映射数。
    pub fn ensure_share_mappings(&mut self) -> Result<usize> {
        let peers = self.trusted_peers()?;
        let shares = self.store.shares()?;
        let mut existing: HashMap<i64, HashSet<localsync_proto::DeviceId>> = HashMap::new();
        for mapping in self.store.mappings()? {
            if let Some(share_id) = mapping.share_id {
                existing
                    .entry(share_id)
                    .or_default()
                    .insert(mapping.peer_device_id);
            }
        }

        let mut created = 0;
        for share in shares.iter().filter(|share| !share.paused) {
            let visible = existing.get(&share.share_id);
            for peer in &peers {
                if visible.is_some_and(|set| set.contains(peer)) {
                    continue;
                }
                let mapping_id = generate_mapping_id()?;
                match self
                    .store
                    .add_share_mapping(share.share_id, *peer, mapping_id, self.now_ms())
                {
                    Ok(_) => created += 1,
                    // 该对端已把同一目录作为镜像映射：跳过这一对，不影响其它共享项。
                    Err(localsync_store::StoreError::MappingRootConflict { .. }) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        if created > 0 {
            self.note_listing_dirty();
        }
        Ok(created)
    }

    /// 修改共享项目的本机目录，名称保持不变。
    pub fn change_share_root(&mut self, share_id: i64, local_root: Vec<u8>) -> Result<ShareRecord> {
        let name = self
            .store
            .share(share_id)?
            .ok_or(EngineError::UnknownShare { share_id })?
            .name;
        self.update_share(share_id, local_root, name)
    }

    /// 修改共享项目的路径与名称；路径变化时同步所有物化映射并清理旧状态。
    pub fn update_share(
        &mut self,
        share_id: i64,
        local_root: Vec<u8>,
        name: String,
    ) -> Result<ShareRecord> {
        let local_root = self.resolve_local_root(&local_root)?;
        let current = self
            .store
            .share(share_id)?
            .ok_or(EngineError::UnknownShare { share_id })?;
        self.ensure_share_root_available(&local_root, Some(share_id))?;
        let name = self.normalize_share_name(&local_root, &name)?;
        let root_changed = current.root_path != local_root;
        if root_changed {
            for mapping_id in self.store.mapping_ids_for_share(share_id)? {
                self.clear_mapping_state(mapping_id);
            }
        }
        let share = self
            .store
            .update_share(share_id, &local_root, &name, self.now_ms())?;
        if root_changed {
            self.clear_directory_state(share_id);
        }
        self.note_listing_dirty();
        Ok(share)
    }

    /// 删除共享项目及其全部物化映射。
    pub fn delete_share(&mut self, share_id: i64) -> Result<()> {
        let mapping_ids = self.store.mapping_ids_for_share(share_id)?;
        for mapping_id in &mapping_ids {
            self.clear_mapping_state(*mapping_id);
        }
        self.store.delete_share(share_id, self.now_ms())?;
        self.clear_directory_state(share_id);
        self.note_listing_dirty();
        Ok(())
    }

    /// 暂停共享：撤销全部对端授权，保留映射供对端看到降级状态。
    pub fn revoke_share(&mut self, share_id: i64) -> Result<()> {
        self.store.revoke_share(share_id, self.now_ms())?;
        self.note_listing_dirty();
        Ok(())
    }

    /// 恢复已暂停的共享：换发授权并补齐新配对设备的出向关系。
    pub fn resume_share(&mut self, share_id: i64) -> Result<()> {
        self.store.resume_share(share_id, self.now_ms())?;
        self.ensure_share_mappings()?;
        self.note_listing_dirty();
        Ok(())
    }

    /// 添加一条本地目录；`shared` 为 `true` 时同一步开启共享。
    ///
    /// 同一路径已存在时复用并更新展示名；默认不共享。
    pub fn add_directory(
        &mut self,
        local_root: Vec<u8>,
        name: String,
        shared: bool,
    ) -> Result<DirectoryRecord> {
        let local_root = self.resolve_local_root(&local_root)?;
        let root = platform::root_from_bytes(&local_root)?;
        check_reserved_area(&root)?;
        let name = self.normalize_directory_name(&name)?;
        let key = platform::root_key(&root)?;
        let mut existing_id = None;
        for directory in self.store.local_directories()? {
            let Some(path) = directory.local_path.as_ref() else {
                continue;
            };
            let other = platform::root_key(&platform::root_from_bytes(path)?)?;
            if other == key {
                existing_id = Some(directory.directory_id);
                break;
            }
            if platform::roots_overlap(&key, &other) {
                return Err(self.directory_conflict(&directory));
            }
        }
        let record = if let Some(directory_id) = existing_id {
            if name.is_empty() {
                self.store
                    .directory(directory_id)?
                    .ok_or(EngineError::UnknownDirectory { directory_id })?
            } else {
                self.update_directory(directory_id, local_root, name)?
            }
        } else {
            self.store
                .add_local_directory(&local_root, &name, self.now_ms())?
        };
        if shared {
            self.set_directory_shared(record.directory_id, true)?;
            return self.store.directory(record.directory_id)?.ok_or(
                EngineError::UnknownDirectory {
                    directory_id: record.directory_id,
                },
            );
        }
        Ok(record)
    }

    /// 修改本地目录的本机路径与展示名；已暂停 / 未共享目录同样可改。
    pub fn update_directory(
        &mut self,
        directory_id: i64,
        local_root: Vec<u8>,
        name: String,
    ) -> Result<DirectoryRecord> {
        let local_root = self.resolve_local_root(&local_root)?;
        let current = self
            .store
            .directory(directory_id)?
            .filter(|directory| directory.local_path.is_some())
            .ok_or(EngineError::UnknownDirectory { directory_id })?;
        self.ensure_share_root_available(&local_root, Some(directory_id))?;
        let name = if current.published {
            self.normalize_share_name(&local_root, &name)?
        } else {
            self.normalize_directory_name(&name)?
        };
        let root_changed = current.local_path.as_deref() != Some(local_root.as_slice());
        let mapping_ids: Vec<MappingId> = self
            .store
            .mappings()?
            .into_iter()
            .filter(|mapping| mapping.local_directory_id == Some(directory_id))
            .map(|mapping| mapping.mapping_id)
            .collect();
        if root_changed {
            for mapping_id in &mapping_ids {
                self.clear_mapping_state(*mapping_id);
            }
        }
        let updated =
            self.store
                .update_local_directory(directory_id, &local_root, &name, self.now_ms())?;
        if root_changed {
            self.clear_directory_state(directory_id);
        }
        if current.published {
            self.note_listing_dirty();
        }
        Ok(updated)
    }

    /// 设置目录是否共享：关闭 = 暂停（保留映射身份），开启 = 发布或恢复。
    pub fn set_directory_shared(&mut self, directory_id: i64, shared: bool) -> Result<()> {
        let directory = self
            .store
            .directory(directory_id)?
            .filter(|directory| directory.local_path.is_some())
            .ok_or(EngineError::UnknownDirectory { directory_id })?;
        if shared {
            if directory.published {
                if directory.paused {
                    self.resume_share(directory_id)?;
                }
                return Ok(());
            }
            let root = directory
                .local_path
                .clone()
                .ok_or(EngineError::UnknownDirectory { directory_id })?;
            self.ensure_share_root_available(&root, Some(directory_id))?;
            let candidate = if directory.name.trim().is_empty() {
                self.default_share_name(&root)?
            } else {
                directory.name.clone()
            };
            let name = self.normalize_share_name(&root, &candidate)?;
            let peers = self.trusted_peers()?;
            let mut mappings = Vec::with_capacity(peers.len());
            for peer in peers {
                mappings.push((peer, generate_mapping_id()?));
            }
            self.store
                .create_share(&root, &name, &mappings, self.now_ms())?;
            self.note_listing_dirty();
        } else if directory.published && !directory.paused {
            self.revoke_share(directory_id)?;
        }
        Ok(())
    }

    /// 从「我的目录」移除记录；不删除磁盘文件。
    pub fn remove_directory(&mut self, directory_id: i64) -> Result<()> {
        let directory = self
            .store
            .directory(directory_id)?
            .filter(|directory| directory.local_path.is_some())
            .ok_or(EngineError::UnknownDirectory { directory_id })?;
        let mapping_ids = if directory.published {
            self.store.mapping_ids_for_share(directory_id)?
        } else {
            Vec::new()
        };
        self.store
            .remove_local_directory(directory_id, self.now_ms())?;
        for mapping_id in mapping_ids {
            self.clear_mapping_state(mapping_id);
        }
        self.clear_directory_state(directory_id);
        if directory.published {
            self.note_listing_dirty();
        }
        Ok(())
    }

    /// 接受镜像映射。
    pub fn accept_mapping(
        &mut self,
        mapping_id: MappingId,
        local_root: Vec<u8>,
        mode: SyncMode,
    ) -> Result<MappingRecord> {
        let local_root = self.resolve_local_root(&local_root)?;
        self.ensure_mapping_root_available(&local_root, Some(mapping_id))?;
        Ok(self
            .store
            .accept_mapping_with_mode(mapping_id, &local_root, mode, self.now_ms())?)
    }

    /// 修改已接受映射的本机目录。
    ///
    /// 本机目录是本地字段，不改变 `mapping_id` / 模式 / 对端镜像；旧目录的
    /// 快照、监听与已接收的对端清单全文丢弃，哈希缓存与基线由 `store` 清理，
    /// 对端代数 / 摘要缓存保留（描述对端目录，未变化）。
    /// 本端共享映射的目录由共享项目统一管理，会同步到该共享项的所有映射。
    pub fn change_mapping_root(
        &mut self,
        mapping_id: MappingId,
        local_root: Vec<u8>,
    ) -> Result<MappingRecord> {
        let local_root = self.resolve_local_root(&local_root)?;
        let record = self
            .store
            .mapping(mapping_id)?
            .ok_or(EngineError::UnknownMapping(mapping_id))?;
        if let Some(share_id) = record.share_id {
            self.change_share_root(share_id, local_root)?;
            return self
                .store
                .mapping(mapping_id)?
                .ok_or(EngineError::UnknownMapping(mapping_id));
        }

        self.ensure_mapping_root_available(&local_root, Some(mapping_id))?;
        let old_directory = record.local_directory_id;
        self.clear_mapping_state(mapping_id);
        let changed = self
            .store
            .change_mapping_root(mapping_id, &local_root, self.now_ms())?;
        if let Some(old_directory) = old_directory {
            self.clear_directory_state(old_directory);
        }
        Ok(changed)
    }

    /// 删除映射（同事务撤销本端授权），并丢弃快照与监听。
    /// 本端共享映射会删除整个共享项目，即对所有已配对设备停止共享。
    pub fn delete_mapping(&mut self, mapping_id: MappingId) -> Result<()> {
        let record = self
            .store
            .mapping(mapping_id)?
            .ok_or(EngineError::UnknownMapping(mapping_id))?;
        if let Some(share_id) = record.share_id {
            return self.delete_share(share_id);
        }
        let created = record.is_created();
        let directory = record.local_directory_id;
        self.clear_mapping_state(mapping_id);
        self.store.delete_mapping(mapping_id, self.now_ms())?;
        if created {
            self.note_listing_dirty();
        }
        if let Some(directory) = directory {
            self.clear_directory_state(directory);
        }
        Ok(())
    }

    /// 只撤销本端授权，保留映射；对端下次对账会看到 `GrantRevoked`。
    /// 本端共享映射会暂停整个共享项目。
    pub fn revoke_grant(&mut self, mapping_id: MappingId) -> Result<()> {
        let record = self
            .store
            .mapping(mapping_id)?
            .ok_or(EngineError::UnknownMapping(mapping_id))?;
        if let Some(share_id) = record.share_id {
            return self.revoke_share(share_id);
        }
        let created = record.is_created();
        self.store.revoke_mapping_grant(mapping_id, self.now_ms())?;
        if created {
            self.note_listing_dirty();
        }
        Ok(())
    }

    fn clear_mapping_state(&mut self, mapping_id: MappingId) {
        let directory_id = self
            .store
            .mapping(mapping_id)
            .ok()
            .flatten()
            .and_then(|record| record.local_directory_id);
        self.peer_manifests.remove(&mapping_id);
        let Some(directory_id) = directory_id else {
            return;
        };
        // 目录仍被其它关系引用时保留快照与监听；目录删除后才清理。
        if self.store.directory(directory_id).ok().flatten().is_none() {
            self.watchers.remove(&directory_id);
            if let Some(local) = &self.local {
                local.remove(directory_id);
            }
        }
    }

    fn clear_directory_state(&mut self, directory_id: i64) {
        self.watchers.remove(&directory_id);
        if let Some(local) = &self.local {
            local.remove(directory_id);
        }
    }

    fn trusted_peers(&self) -> Result<Vec<localsync_proto::DeviceId>> {
        Ok(self
            .store
            .devices()?
            .into_iter()
            .filter(|device| device.trust_state == localsync_store::TrustState::Trusted)
            .map(|device| device.device_id)
            .collect())
    }

    fn share_for_root(&self, local_root: &[u8]) -> Result<Option<ShareRecord>> {
        let key = platform::root_key(&platform::root_from_bytes(local_root)?)?;
        for share in self.store.shares()? {
            let other = platform::root_key(&platform::root_from_bytes(&share.root_path)?)?;
            if other == key {
                return Ok(Some(share));
            }
        }
        Ok(None)
    }

    /// 把用户输入的路径对齐到已有目录节点，避免大小写 / 尾随分隔符变体
    /// 在 `store` 里建出第二个同目录节点。
    fn resolve_local_root(&self, local_root: &[u8]) -> Result<Vec<u8>> {
        let key = platform::root_key(&platform::root_from_bytes(local_root)?)?;
        for directory in self.store.local_directories()? {
            let Some(path) = directory.local_path else {
                continue;
            };
            let other = platform::root_key(&platform::root_from_bytes(&path)?)?;
            if other == key {
                return Ok(path);
            }
        }
        Ok(local_root.to_vec())
    }

    fn outgoing_for_peer_root(
        &self,
        peer: localsync_proto::DeviceId,
        local_root: &[u8],
    ) -> Result<Option<MappingId>> {
        let key = platform::root_key(&platform::root_from_bytes(local_root)?)?;
        for record in self.store.mappings_for_peer(peer)? {
            if !record.is_created() || record.local_root.is_empty() {
                continue;
            }
            let other = platform::root_key(&platform::root_from_bytes(&record.local_root)?)?;
            if other == key {
                return Ok(Some(record.mapping_id));
            }
        }
        Ok(None)
    }

    fn normalize_directory_name(&self, name: &str) -> Result<String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Ok(String::new());
        }
        Ok(ShareName::new(trimmed)?.as_str().to_owned())
    }

    fn normalize_share_name(&self, local_root: &[u8], name: &str) -> Result<String> {
        let trimmed = name.trim();
        let candidate = if trimmed.is_empty() {
            self.default_share_name(local_root)?
        } else {
            trimmed.to_owned()
        };
        Ok(ShareName::new(candidate)?.as_str().to_owned())
    }

    fn default_share_name(&self, local_root: &[u8]) -> Result<String> {
        let path = platform::root_from_bytes(local_root)?;
        let mut text: String = path
            .display()
            .to_string()
            .chars()
            .map(|character| {
                if character.is_control() {
                    ' '
                } else {
                    character
                }
            })
            .collect();
        if text.is_empty() {
            text = "共享目录".to_owned();
        }
        let mut end = 0;
        for (index, character) in text.char_indices() {
            let next = index + character.len_utf8();
            if next > MAX_SHARE_NAME_BYTES {
                break;
            }
            end = next;
        }
        text.truncate(end);
        Ok(text)
    }

    /// 全部映射（CLI 展示）。
    pub fn mappings(&self) -> Result<Vec<MappingRecord>> {
        Ok(self.store.mappings()?)
    }

    /// 取一条映射。
    pub fn mapping(&self, mapping_id: MappingId) -> Result<Option<MappingRecord>> {
        Ok(self.store.mapping(mapping_id)?)
    }

    // ------------------------------------------------------------------
    // M4：扫描、基线与差异计划
    // ------------------------------------------------------------------

    /// 扫描一条映射的本机根并发布清单快照。
    ///
    /// 规则（`doc/Database.md` 第三节、`doc/StateMachine.md` G1）：
    ///
    /// - 摘要变化才推进代数；`generation + 1` 与摘要更新是同一条语句；
    /// - **扫描不完整时拒绝发布**：源端清单若缺条目，对端严格模式会据此删除
    ///   本机文件，因此宁可让服务端返回 `Fault`，也不能发出残缺清单；
    /// - 哈希缓存按批写回；只在完整扫描时清理失效行。
    pub fn refresh_local(&mut self, mapping_id: MappingId) -> Result<LocalSnapshot> {
        let mapping = self
            .store
            .mapping(mapping_id)?
            .ok_or(EngineError::UnknownMapping(mapping_id))?;
        if !mapping.accepted || mapping.local_root.is_empty() {
            return Err(EngineError::MappingNotAccepted(mapping_id));
        }
        if mapping.grant_revoked {
            return Err(EngineError::UnauthorizedMapping(mapping_id));
        }
        let directory_id = mapping
            .local_directory_id
            .ok_or(EngineError::MappingNotAccepted(mapping_id))?;
        self.refresh_directory(directory_id, mapping_id)
    }

    /// 扫描一个本机目录并发布清单快照；同目录的多条关系共用一份结果。
    fn refresh_directory(&mut self, directory_id: i64, label: MappingId) -> Result<LocalSnapshot> {
        let Some(config) = self.scanning else {
            return Err(EngineError::ScanningDisabled);
        };
        let directory = self
            .store
            .directory(directory_id)?
            .ok_or(EngineError::UnknownMapping(label))?;
        let Some(local_path) = directory.local_path.clone() else {
            return Err(EngineError::MappingNotAccepted(label));
        };
        let root = platform::root_from_bytes(&local_path)?;
        let mut options = ScanOptions::new(config.style);
        options.force_rehash = config.force_rehash;

        let report = {
            let cache = StoreHashCache::new(&self.store, directory_id);
            scan(&root, &options, Some(&cache))?
        };

        self.hit(HookPoint::ScanBeforeHashPersist)?;
        self.persist_hashes(directory_id, &report, config.style)?;
        self.hit(HookPoint::ScanBeforeGeneration)?;

        if !report.complete {
            return Err(EngineError::ScanIncomplete {
                mapping_id: label,
                issues: u64::try_from(report.issues.len()).unwrap_or(u64::MAX),
            });
        }

        // 源端「共享范围」只影响对外发布的清单：本机完整扫描条目仍保留，
        // 供同一目录作为镜像目标时的本机计划使用；发布清单按共享排除规则过滤。
        let exclusions = self.share_exclusion_rules(directory_id)?;
        let entries = Arc::new(report.entries);
        let (published_entries, published_digest, published_total_bytes, collision_keys) =
            if exclusions.is_empty() {
                let collision_keys = report
                    .collisions
                    .iter()
                    .map(|collision| collision.key.clone())
                    .collect();
                (
                    Arc::clone(&entries),
                    report.digest,
                    report.total_bytes,
                    collision_keys,
                )
            } else {
                let filtered: Vec<ManifestEntry> = entries
                    .iter()
                    .filter(|entry| !exclusions.is_ignored(&entry.path.key(config.style)))
                    .cloned()
                    .collect();
                let digest = digest_entries(filtered.iter());
                let total_bytes = filtered
                    .iter()
                    .filter(|entry| !entry.is_dir())
                    .map(|entry| entry.size)
                    .sum();
                let collision_keys = Self::duplicate_keys(&filtered, config.style);
                (Arc::new(filtered), digest, total_bytes, collision_keys)
            };
        let generation = if directory.manifest_digest == Some(published_digest) {
            directory.generation
        } else {
            directory.generation.saturating_add(1)
        };
        self.store
            .set_local_manifest(label, generation, published_digest, self.now_ms())?;
        self.hit(HookPoint::ScanBeforePublish)?;

        let index = published_entries
            .iter()
            .enumerate()
            .map(|(position, entry)| (entry.path.key(config.style), position))
            .collect();
        let snapshot = LocalSnapshot {
            directory_id,
            generation,
            digest: published_digest,
            entries,
            published_entries,
            index,
            collision_keys,
            total_bytes: published_total_bytes,
            complete: report.complete,
            collisions: report.collisions.len(),
            hashed: report.hashed.len(),
            issues: report.issues.len(),
            reused: report.stats.reused,
            computed: report.stats.computed,
        };
        if let Some(local) = &self.local {
            local.publish(snapshot.clone());
        }
        Ok(snapshot)
    }

    /// 服务某对端前刷新它创建的全部映射；失败只体现在快照缺失上，
    /// 清单请求会返回 `Fault`，不影响列表对账。
    fn refresh_created(&mut self, peer: localsync_proto::DeviceId) {
        if self.scanning.is_none() {
            return;
        }
        let Ok(records) = self.store.mappings_for_peer(peer) else {
            return;
        };
        let mut seen = HashSet::new();
        for record in records
            .iter()
            .filter(|record| record.is_created() && record.accepted && !record.grant_revoked)
        {
            let Some(directory_id) = record.local_directory_id else {
                continue;
            };
            if !seen.insert(directory_id) {
                continue;
            }
            let _ = self.refresh_directory(directory_id, record.mapping_id);
        }
    }

    fn persist_hashes(
        &mut self,
        directory_id: i64,
        report: &ScanReport,
        style: PathStyle,
    ) -> Result<()> {
        const BATCH: usize = 512;

        for chunk in report.hashed.chunks(BATCH) {
            let rows: Vec<(Vec<u8>, HashCacheEntry)> = chunk
                .iter()
                .map(|(key, cached)| {
                    (
                        key.as_bytes().to_vec(),
                        HashCacheEntry {
                            size: cached.size,
                            mtime_ns: cached.mtime_ns,
                            hash: cached.hash,
                        },
                    )
                })
                .collect();
            self.store
                .hash_cache_put_batch(directory_id, &rows, self.now_ms())?;
        }

        if report.complete {
            // 碰撞键条目保留在清单里，`keep` 自然覆盖它们。
            let keep: HashSet<Vec<u8>> = report
                .entries
                .iter()
                .map(|entry| entry.path.key(style).as_bytes().to_vec())
                .collect();
            self.store.hash_cache_prune(directory_id, &keep)?;
        }
        Ok(())
    }

    /// 共享目录与已有本机目录的预检。
    ///
    /// - 完全相同的目录：直接复用（同一目录可以同时是共享源和镜像目标）；
    ///   只有它已经是另一条共享的发布目录时才拒绝。
    /// - 祖先 / 后代：仍拒绝，避免嵌套 `.localsync` 被外层扫描、严格删除误伤。
    fn ensure_share_root_available(
        &self,
        local_root: &[u8],
        except_share: Option<i64>,
    ) -> Result<()> {
        let root = platform::root_from_bytes(local_root)?;
        // 选定目录的那一刻就解释 `.localsync` 的问题（同名文件 / 符号链接 / 根外卷），
        // 而不是等到第一次同步才在写回收站或拉取临时文件时失败。
        check_reserved_area(&root)?;
        let key = platform::root_key(&platform::root_from_bytes(local_root)?)?;
        for directory in self.store.local_directories()? {
            if Some(directory.directory_id) == except_share {
                continue;
            }
            let Some(path) = directory.local_path.as_ref() else {
                continue;
            };
            let other = platform::root_key(&platform::root_from_bytes(path)?)?;
            if other == key {
                if directory.published {
                    return Err(EngineError::ShareExists {
                        share_id: directory.directory_id,
                    });
                }
                continue;
            }
            if platform::roots_overlap(&key, &other) {
                return Err(self.directory_conflict(&directory));
            }
        }
        Ok(())
    }

    /// 镜像选择本机目录的预检。
    ///
    /// 完全相同的目录允许复用（同一目录可以同时被共享与镜像）；同一目录
    /// 只允许一条已接受的镜像关系。祖先 / 后代仍拒绝。
    fn ensure_mapping_root_available(
        &self,
        local_root: &[u8],
        except: Option<MappingId>,
    ) -> Result<()> {
        let root = platform::root_from_bytes(local_root)?;
        // 同 `ensure_share_root_available`：选择目录时就把 `.localsync` 的问题说清楚。
        check_reserved_area(&root)?;
        let key = platform::root_key(&root)?;
        for directory in self.store.local_directories()? {
            let Some(path) = directory.local_path.as_ref() else {
                continue;
            };
            let other = platform::root_key(&platform::root_from_bytes(path)?)?;
            if other == key {
                if let Some(existing) = self
                    .store
                    .mirror_on_directory(directory.directory_id, except)?
                {
                    return Err(EngineError::MappingRootConflict { existing });
                }
                continue;
            }
            if platform::roots_overlap(&key, &other) {
                return Err(self.directory_conflict(&directory));
            }
        }
        Ok(())
    }

    fn directory_conflict(&self, directory: &localsync_store::DirectoryRecord) -> EngineError {
        if directory.published {
            return EngineError::ShareRootConflict {
                share_id: directory.directory_id,
            };
        }
        match self
            .store
            .first_mapping_on_directory(directory.directory_id)
        {
            Ok(Some(mapping_id)) => EngineError::MappingRootConflict {
                existing: mapping_id,
            },
            _ => EngineError::ShareRootConflict {
                share_id: directory.directory_id,
            },
        }
    }

    /// 读取一条关系的忽略规则。
    ///
    /// 规则只影响本机计划与校验，不进入清单、不跨设备同步；`diff` 按归一化键
    /// 做分段前缀匹配。
    pub fn ignore_rules(
        &self,
        mapping_id: MappingId,
    ) -> Result<Vec<localsync_store::IgnoreRuleRecord>> {
        Ok(self.store.ignore_rules(mapping_id)?)
    }

    /// 读取一个本机目录的共享排除规则。
    pub fn share_exclusions(
        &self,
        directory_id: i64,
    ) -> Result<Vec<localsync_store::ShareExclusionRecord>> {
        Ok(self.store.share_exclusions(directory_id)?)
    }

    /// 新增一条共享排除规则；返回是否插入了新行。
    pub fn add_share_exclusion(
        &mut self,
        directory_id: i64,
        path_key: &[u8],
        path: &[u8],
        now_ms: i64,
    ) -> Result<bool> {
        let inserted = self
            .store
            .add_share_exclusion(directory_id, path_key, path, now_ms)?;
        self.note_listing_dirty();
        Ok(inserted)
    }

    /// 删除一条共享排除规则；返回是否删除了行。
    pub fn remove_share_exclusion(&mut self, directory_id: i64, path_key: &[u8]) -> Result<bool> {
        let removed = self.store.remove_share_exclusion(directory_id, path_key)?;
        self.note_listing_dirty();
        Ok(removed)
    }

    /// 共享排除键集（`diff::IgnoreRules` 统一负责分段前缀匹配）。
    fn share_exclusion_rules(&self, directory_id: i64) -> Result<IgnoreRules> {
        let rules = self.store.share_exclusions(directory_id)?;
        Ok(IgnoreRules::new(
            rules
                .into_iter()
                .map(|rule| PathKey::from_bytes(rule.path_key)),
        ))
    }

    /// 读取本机全局名称过滤规则（所有映射共用）。
    pub fn name_filters(&self) -> Result<Vec<localsync_store::NameFilterRecord>> {
        Ok(self.store.name_filters()?)
    }

    /// 新增一条全局名称过滤规则；按平台风格归一化名称并保持重复添加幂等。
    pub fn add_name_filter(&mut self, name: &str) -> Result<bool> {
        let key = self.name_filter_key(name)?;
        let now = self.now_ms();
        Ok(self.store.add_name_filter(key.as_bytes(), name, now)?)
    }

    /// 删除一条全局名称过滤规则；返回是否真的删除了行。
    pub fn remove_name_filter(&mut self, name: &str) -> Result<bool> {
        let key = self.name_filter_key(name)?;
        Ok(self.store.remove_name_filter(key.as_bytes())?)
    }

    fn name_filter_key(&self, name: &str) -> Result<PathKey> {
        if name.trim().is_empty() {
            return Err(EngineError::Protocol("过滤名称不能为空".to_owned()));
        }
        let bytes = PathBytes::from_utf8(name).map_err(|_| {
            EngineError::Protocol(
                "过滤名称只能是单个文件名，不能包含路径分隔符或控制字符".to_owned(),
            )
        })?;
        if bytes.segments().count() != 1 {
            return Err(EngineError::Protocol(
                "过滤名称只能是单个文件名，不能包含路径分隔符或控制字符".to_owned(),
            ));
        }
        let style = self.scanning_style().unwrap_or_else(platform::path_style);
        let key = bytes.key(style);
        if key.is_empty() {
            return Err(EngineError::Protocol(
                "过滤名称规范化后为空，请换一个文件名".to_owned(),
            ));
        }
        Ok(key)
    }

    /// 新增一条忽略规则。路径键与展示路径由边界层派生后传入。
    pub fn add_ignore(
        &mut self,
        mapping_id: MappingId,
        path_key: &[u8],
        path: &[u8],
        now_ms: i64,
    ) -> Result<()> {
        self.store
            .add_ignore_rule(mapping_id, path_key, path, now_ms)?;
        Ok(())
    }

    /// 删除一条忽略规则。
    pub fn remove_ignore(&mut self, mapping_id: MappingId, path_key: &[u8]) -> Result<()> {
        self.store.remove_ignore_rule(mapping_id, path_key)?;
        Ok(())
    }

    /// 把持久化规则转成 `diff` 的比较集合（关系路径规则 + 本机全局名称过滤）。
    pub(crate) fn ignore_set(&self, mapping_id: MappingId) -> Result<IgnoreRules> {
        let rules = self.store.ignore_rules(mapping_id)?;
        let names = self.store.name_filters()?;
        Ok(IgnoreRules::with_names(
            rules
                .into_iter()
                .map(|rule| PathKey::from_bytes(rule.path_key)),
            names
                .into_iter()
                .map(|filter| PathKey::from_bytes(filter.name_key)),
        ))
    }

    /// 读取某映射的全部基线（`sync_state`）。
    pub fn baselines(&self, mapping_id: MappingId) -> Result<HashMap<PathKey, Baseline>> {
        let rows = self.store.baselines(mapping_id)?;
        let mut baselines = HashMap::with_capacity(rows.len());
        for (key, record) in rows {
            baselines.insert(
                PathKey::from_bytes(key),
                Baseline {
                    size: record.size,
                    mtime_ns: record.mtime_ns,
                    hash: record.hash,
                    pending: record.status == localsync_store::BaselineStatus::Pending,
                },
            );
        }
        Ok(baselines)
    }

    /// 用最近一次本地快照与本轮对端清单生成计划（默认哈希口径）。
    ///
    /// 本地快照未就绪（未扫描 / 扫描不完整）时返回错误：不得拿不完整视图做判定。
    pub fn plan(
        &self,
        mapping_id: MappingId,
        remote: &[localsync_proto::ManifestEntry],
        mode: SyncMode,
        choices: &HashMap<PathKey, ConflictChoice>,
    ) -> Result<MappingPlan> {
        self.plan_with_default(mapping_id, remote, mode, choices, None)
    }

    /// 生成计划，并允许一个全局默认冲突选择（默认哈希口径）。
    ///
    /// CLI 的 `--conflict` 只能给一个全局选项；逐路径选择仍通过 `choices`。
    pub(crate) fn plan_with_default(
        &self,
        mapping_id: MappingId,
        remote: &[localsync_proto::ManifestEntry],
        mode: SyncMode,
        choices: &HashMap<PathKey, ConflictChoice>,
        default_choice: Option<ConflictChoice>,
    ) -> Result<MappingPlan> {
        self.plan_with_default_and_compare(
            mapping_id,
            remote,
            mode,
            choices,
            default_choice,
            CompareMode::Hash,
        )
    }

    /// 生成计划，`compare` 决定双方都有时的判等口径（界面「按名称比较」）。
    pub(crate) fn plan_with_default_and_compare(
        &self,
        mapping_id: MappingId,
        remote: &[localsync_proto::ManifestEntry],
        mode: SyncMode,
        choices: &HashMap<PathKey, ConflictChoice>,
        default_choice: Option<ConflictChoice>,
        compare: CompareMode,
    ) -> Result<MappingPlan> {
        let Some(config) = self.scanning else {
            return Err(EngineError::ScanningDisabled);
        };
        let Some(snapshot) = self.local_snapshot(mapping_id) else {
            return Err(EngineError::ManifestUnavailable(format!(
                "映射 {mapping_id} 尚未扫描"
            )));
        };
        let baselines = self.baselines(mapping_id)?;
        let ignores = self.ignore_set(mapping_id)?;
        Ok(plan_mapping_with_ignores(
            &snapshot.entries,
            remote,
            |key| baselines.get(key).copied(),
            config.style,
            mode,
            compare,
            &ignores,
            |key| choices.get(key).copied().or(default_choice),
        ))
    }

    /// 发布清单中的折叠碰撞键（同一归一化键出现多条不同路径）。
    fn duplicate_keys(entries: &[ManifestEntry], style: PathStyle) -> HashSet<PathKey> {
        let mut seen = HashSet::new();
        let mut duplicates = HashSet::new();
        for entry in entries {
            let key = entry.path.key(style);
            if !seen.insert(key.clone()) {
                duplicates.insert(key);
            }
        }
        duplicates
    }

    /// 用调用方提供的本机条目生成计划（预演 / 执行使用同一份快照）。
    ///
    /// 预演时固定快照与源端清单，执行时按用户选择重新判定，避免两次读取
    /// 之间发生变化导致展示与执行不一致。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan_from_entries(
        &self,
        mapping_id: MappingId,
        local: &[ManifestEntry],
        remote: &[ManifestEntry],
        mode: SyncMode,
        choices: &HashMap<PathKey, ConflictChoice>,
        default_choice: Option<ConflictChoice>,
        compare: CompareMode,
    ) -> Result<MappingPlan> {
        let style = self.scanning_style().ok_or(EngineError::ScanningDisabled)?;
        let baselines = self.baselines(mapping_id)?;
        let ignores = self.ignore_set(mapping_id)?;
        Ok(plan_mapping_with_ignores(
            local,
            remote,
            |key| baselines.get(key).copied(),
            style,
            mode,
            compare,
            &ignores,
            |key| choices.get(key).copied().or(default_choice),
        ))
    }

    /// 清理应用数据：清空持久化状态与进程内缓存，保留引擎配置（扫描 / 能力 / 时钟）。
    ///
    /// 磁盘目录与回收站副本不在这里处理；调用方负责在清空数据库前按回收站
    /// 清空规则移除副本，避免目录内容被误删或索引残留。
    ///
    /// # Errors
    ///
    /// 持久化清理失败时返回错误；内存缓存保持不变，便于调用方报错。
    pub fn clear_app_data(&mut self) -> Result<()> {
        self.store.clear_app_data()?;
        self.peer_manifests.clear();
        self.watchers.clear();
        self.sync_leases.clear();
        self.pipeline_watermark = 0;
        self.temp_cleanup.clear();
        if let Some(local) = &self.local {
            local.clear();
        }
        self.clear_listing_flags();
        self.peer_name_update = None;
        Ok(())
    }

    /// 为全部已接受映射启动文件监听，返回启动成功的条数。
    ///
    /// 失败（平台不支持 / 不可用）不报错：正确性地板是全扫，监听只是触发器。
    pub fn start_watching(&mut self) -> Result<usize> {
        if self.scanning.is_none() {
            return Err(EngineError::ScanningDisabled);
        }
        let records = self.store.mappings()?;
        let mut started = 0;
        for record in records
            .iter()
            .filter(|record| record.accepted && !record.local_root.is_empty())
        {
            let Some(directory_id) = record.local_directory_id else {
                continue;
            };
            if self.watchers.contains_key(&directory_id) {
                continue;
            }
            let Ok(root) = platform::root_from_bytes(&record.local_root) else {
                continue;
            };
            if let Ok(watcher) = platform::watch(&root) {
                self.watchers.insert(directory_id, watcher);
                started += 1;
            }
        }
        Ok(started)
    }

    /// 已启动的监听数。
    #[must_use]
    pub fn watcher_count(&self) -> usize {
        self.watchers.len()
    }

    /// 取走监听到的脏路径（按本机目录分组）。
    ///
    /// 事件只用于触发刷新与给对端 `ChangesHint`；**漏报由全扫兜底**。
    pub fn take_dirty(&mut self) -> Vec<(i64, Vec<PathBuf>)> {
        let mut dirty = Vec::new();
        for (directory_id, watcher) in &self.watchers {
            let paths = watcher.drain();
            if !paths.is_empty() {
                dirty.push((*directory_id, paths));
            }
        }
        dirty
    }

    /// 按监听事件刷新清单。哈希缓存保证只有变化文件重算。
    ///
    /// 目录遍历仍走全量扫描：v1 不按子树做增量遍历，宁可多走一次目录，
    /// 也不接受"监听漏报导致漏判"。
    pub fn refresh_dirty(&mut self) -> Result<Vec<LocalSnapshot>> {
        let dirty = self.take_dirty();
        let mut snapshots = Vec::new();
        for (directory_id, _paths) in dirty {
            let Some(label) = self.store.first_mapping_on_directory(directory_id)? else {
                continue;
            };
            if let Ok(snapshot) = self.refresh_directory(directory_id, label) {
                snapshots.push(snapshot);
            }
        }
        Ok(snapshots)
    }

    /// 构造发给某对端的列表：只含本端创建的映射。
    ///
    /// `generation` / `digest` 以 [`ManifestSource`] 为准（M3 夹具，M4 扫描结果）；
    /// 清单尚未就绪时退回数据库字段。
    pub fn build_listing(&mut self, peer: localsync_proto::DeviceId) -> Result<MappingsListing> {
        self.materialize_peer_shares(peer)?;
        self.refresh_created(peer);
        let records = self.store.mappings_for_peer(peer)?;
        let mut mappings = Vec::new();
        for record in records.iter().filter(|record| record.is_created()) {
            let header = self.source.header(record);
            let name = if record.name.is_empty() {
                self.default_share_name(&record.local_root)?
            } else {
                record.name.clone()
            };
            mappings.push(MappingInfo {
                mapping_id: record.mapping_id,
                name: ShareName::new(name)?,
                generation: header.map_or(record.generation, |value| value.generation),
                digest: header.map_or(record.manifest_digest, |value| Some(value.digest)),
                state: if record.grant_revoked {
                    MappingState::GrantRevoked
                } else {
                    MappingState::Active
                },
            });
        }

        if mappings.len() > MAX_MAPPINGS {
            return Err(EngineError::TooManyMappings {
                detail: format!("{} 条，上限 {MAX_MAPPINGS}", mappings.len()),
            });
        }
        Ok(MappingsListing { mappings })
    }

    /// 为已信任对端补齐已发布共享目录缺失的出向关系。
    ///
    /// 配对成功与启动时会调用 [`Self::ensure_share_mappings`]，但信任状态也可能由 CLI
    /// 配对或旧版本数据直接写入；列表构建只读关系表，一旦漏建就会让对端在首轮对账里
    /// 看不到本端共享目录。这里在生成列表前按当前对端补一次，已存在的关系保持不变。
    fn materialize_peer_shares(&mut self, peer: localsync_proto::DeviceId) -> Result<()> {
        let trusted = self
            .store
            .device(peer)?
            .is_some_and(|record| record.trust_state == localsync_store::TrustState::Trusted);
        if !trusted {
            return Ok(());
        }
        let visible: HashSet<i64> = self
            .store
            .mappings_for_peer(peer)?
            .into_iter()
            .filter(|record| record.is_created())
            .filter_map(|record| record.share_id)
            .collect();
        for share in self.store.shares()? {
            if share.paused || visible.contains(&share.share_id) {
                continue;
            }
            let mapping_id = generate_mapping_id()?;
            match self
                .store
                .add_share_mapping(share.share_id, peer, mapping_id, self.now_ms())
            {
                Ok(_) => {}
                // 同一目录已有该对端的出向关系（例如迁移遗留）：列表仍以已有关系为准。
                Err(localsync_store::StoreError::MappingRootConflict { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// 应用对端的一轮完整列表。
    pub fn apply_listing(
        &mut self,
        peer: localsync_proto::DeviceId,
        listing: &MappingsListing,
    ) -> Result<localsync_store::ListingChange> {
        Ok(self.store.apply_listing(peer, listing, self.now_ms())?)
    }

    /// 本端对外可见的映射列表已变化（集合 / 名称 / 授权状态）。
    ///
    /// 只置脏标记，不在变更点发消息：宿主在命令处理完后统一去抖发送，
    /// 避免连续编辑共享目录时产生多次对账。
    fn note_listing_dirty(&mut self) {
        self.listing_dirty = true;
    }

    /// 是否有待告知对端的列表变更（不清除标记）。
    #[must_use]
    pub fn listing_dirty(&self) -> bool {
        self.listing_dirty
    }

    /// 取走“待告知对端”标记。
    pub fn take_listing_dirty(&mut self) -> bool {
        std::mem::take(&mut self.listing_dirty)
    }

    /// 对端列表是否可能已过期（收到过 `MappingsChanged`）。
    #[must_use]
    pub fn peer_listing_stale(&self) -> bool {
        self.peer_listing_stale
    }

    /// 收到对端列表变更事件；事件可随时到达，不占请求槽。
    pub(crate) fn note_peer_listing_stale(&mut self) {
        self.peer_listing_stale = true;
    }

    /// 会话结束 / 新会话开始时丢弃上一轮的列表状态。
    pub(crate) fn clear_listing_flags(&mut self) {
        self.listing_dirty = false;
        self.peer_listing_stale = false;
    }

    /// 收到对端改名事件；事件可随时到达，不占请求槽。
    ///
    /// 引擎只暂存最新值，宿主在命令处理完或等待循环返回后统一写库并发事件。
    pub(crate) fn note_peer_name_changed(&mut self, peer: DeviceId, name: PeerName) {
        self.peer_name_update = Some((peer, name));
    }

    /// 取走待应用的对端改名；同一批只保留最后一次。
    pub(crate) fn take_peer_name_update(&mut self) -> Option<(DeviceId, PeerName)> {
        self.peer_name_update.take()
    }

    /// 建立会话后的对账：双方对称发送 `MappingsGet`，各自回列表。
    ///
    /// 两个条件都满足才返回：本端收到列表、本端已回复对端的列表请求。
    pub async fn reconcile(&mut self, session: &Session) -> Result<localsync_store::ListingChange> {
        // 本轮完整列表会覆盖两侧的变更，先清掉上一轮遗留的标记。
        self.clear_listing_flags();
        self.exchange_listing(session, true).await
    }

    /// 会话内按需重新对账（由对端 `MappingsChanged` 或进入设备详情触发）。
    ///
    /// 与 [`Self::reconcile`] 共用接收循环，对端同时发起对账时也能正常完成。
    /// 若本轮有镜像进入缺失计数，再拉一轮：完整列表连续两次缺失才删除，
    /// 让删除 / 暂停在同一会话内收敛，而不必等下一次连接。
    pub async fn refresh_listing(
        &mut self,
        session: &Session,
    ) -> Result<localsync_store::ListingChange> {
        // 以本次请求为界：请求之后到达的事件才代表可能更新的变更。
        self.peer_listing_stale = false;
        let mut change = self.exchange_listing(session, false).await?;
        if change.missing > 0 {
            change = self.exchange_listing(session, false).await?;
        }
        Ok(change)
    }

    /// 发 `MappingsGet`、收一轮 `MappingsListing`，期间照常应答对端请求。
    ///
    /// `require_served_get` 只用于会话建立时的对称对账：必须确认本端已回复
    /// 对端的列表请求才能进入服务阶段。会话内刷新只要拿到列表即可，迟到的
    /// 对端请求由宿主后续的 `serve_message` 处理。
    async fn exchange_listing(
        &mut self,
        session: &Session,
        require_served_get: bool,
    ) -> Result<localsync_store::ListingChange> {
        let peer = session.peer_device_id();
        session.send_message(&Msg::MappingsGet(MappingsGet)).await?;

        let mut change = localsync_store::ListingChange::default();
        let mut got_listing = false;
        let mut served_get = false;
        loop {
            let message = session.recv_message().await?;
            match message {
                Msg::MappingsListing(listing) => {
                    if got_listing {
                        return Err(EngineError::Protocol(
                            "对端重复发送 MappingsListing".to_owned(),
                        ));
                    }
                    change = self.apply_listing(peer, &listing)?;
                    got_listing = true;
                }
                Msg::MappingsGet(_) => {
                    let listing = self.build_listing(peer)?;
                    session.send_message(&Msg::MappingsListing(listing)).await?;
                    served_get = true;
                }
                Msg::MappingsChanged(_) => {
                    // 事件在列表之前到达：该轮快照已包含这次变更；在列表之后
                    // 到达才说明还有一份更新的列表要拉。
                    if got_listing {
                        self.peer_listing_stale = true;
                    }
                }
                Msg::PeerNameChanged(change) => {
                    self.note_peer_name_changed(peer, change.device_name);
                }
                // 刷新与对端正在进行的预演 / 拉取可以交错：等待列表期间照常
                // 服务对方的请求，不能把对端在途的请求当成协议错误。
                Msg::ManifestOpen(open) => {
                    self.serve_manifest(session, open).await?;
                }
                Msg::FileOpen(open) => {
                    self.serve_file(session, open).await?;
                }
                // 临时直传与同步 / 预演互斥：等待列表时收到直传请求直接拒绝。
                Msg::TransferOffer(offer) => {
                    crate::direct::reject_offer_busy(session, offer.transfer_id).await?;
                }
                // 流水线拉取的水位事件：不占请求槽，也不是本轮列表的响应。
                Msg::FileDone(_) | Msg::FileAbort(_) => {}
                // 对端在已信任会话里要求重新配对（例如本机清空数据后对端仍信任本机）：
                // 交给宿主比对短码并回确认，不能当成协议错误。
                Msg::PairConfirm(confirm) => {
                    return Err(EngineError::PeerPairConfirm {
                        code_hash: confirm.code_hash,
                    });
                }
                Msg::Fault(fault) => {
                    return Err(EngineError::PeerFault {
                        code: fault.code,
                        detail: fault.detail,
                    });
                }
                Msg::Bye(bye) => {
                    return Err(EngineError::PeerBye { reason: bye.reason });
                }
                other => {
                    return Err(EngineError::Protocol(format!(
                        "等待映射列表时收到 {}",
                        other.kind()
                    )));
                }
            }

            if got_listing && (!require_served_get || served_get) {
                return Ok(change);
            }
        }
    }

    /// 服务入站请求，直到对端 `Bye` 或连接断开。
    pub async fn serve(&mut self, session: &Session) -> Result<()> {
        loop {
            let message = session.recv_message().await?;
            match self.serve_message(session, message).await? {
                ServeControl::Continue => {}
                ServeControl::Closed => return Ok(()),
            }
        }
    }

    /// 处理一条入站请求；供宿主在等待本地命令时逐条驱动。
    ///
    /// 拆出单条处理是为了让宿主在入站服务期间仍能响应本地映射命令；
    /// 消息处理本身保持串行，映射变更与对端读取不会同时发生。
    pub(crate) async fn serve_message(
        &mut self,
        session: &Session,
        message: Msg,
    ) -> Result<ServeControl> {
        match message {
            Msg::MappingsGet(_) => {
                let listing = self.build_listing(session.peer_device_id())?;
                session.send_message(&Msg::MappingsListing(listing)).await?;
                Ok(ServeControl::Continue)
            }
            Msg::ManifestOpen(open) => {
                self.serve_manifest(session, open).await?;
                Ok(ServeControl::Continue)
            }
            Msg::FileOpen(open) => {
                self.serve_file(session, open).await?;
                Ok(ServeControl::Continue)
            }
            // 流水线拉取（`PIPELINED_TRANSFER`）下这两条是水位事件：拉取方可以连续
            // 发 `FileOpen`，源端不再逐文件阻塞等待确认。落盘成败由拉取方自己校验，
            // 源端只需要不把它们当成"意外的响应"。
            Msg::FileDone(_) | Msg::FileAbort(_) => Ok(ServeControl::Continue),
            // 服务阶段由宿主拦截直传消息；这里只兜底拒绝新请求，避免误判协议错误。
            Msg::TransferOffer(offer) => {
                crate::direct::reject_offer_busy(session, offer.transfer_id).await?;
                Ok(ServeControl::Continue)
            }
            Msg::TransferAccepted(_)
            | Msg::TransferRejected(_)
            | Msg::TransferFileStart(_)
            | Msg::TransferFileDone(_)
            | Msg::TransferAbort(_) => Ok(ServeControl::Continue),
            // 事件：对端刚修改了共享 / 映射，不占请求槽；空闲点由宿主重新拉列表。
            Msg::MappingsChanged(_) => {
                self.peer_listing_stale = true;
                Ok(ServeControl::Continue)
            }
            // 事件：对端改名，不占请求槽；宿主应用后刷新信任列表。
            Msg::PeerNameChanged(change) => {
                self.note_peer_name_changed(session.peer_device_id(), change.device_name);
                Ok(ServeControl::Continue)
            }
            Msg::Bye(_) => Ok(ServeControl::Closed),
            Msg::PairConfirm(confirm) => Err(EngineError::PeerPairConfirm {
                code_hash: confirm.code_hash,
            }),
            Msg::Fault(fault) => Err(EngineError::PeerFault {
                code: fault.code,
                detail: fault.detail,
            }),
            other => Err(EngineError::Protocol(format!(
                "服务阶段收到 {}",
                other.kind()
            ))),
        }
    }

    /// 从对端拉取清单。调用前应先完成 [`Self::reconcile`]。
    pub async fn fetch_manifest(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
    ) -> Result<ManifestOutcome> {
        let (outcome, _) = self
            .fetch_manifest_inner(session, mapping_id, false, true)
            .await?;
        Ok(outcome)
    }

    /// 拉取清单并保留条目，供差异计划 / 拉取使用。
    ///
    /// 若本进程缓存过同一代 / 摘要的条目，发送 `known_*` 走 `MANIFEST_SKIP`，
    /// 对端回 `ManifestNotModified` 时直接复用缓存，未变化的文件不再重传。
    /// 首次检查或摘要不匹配时仍退回完整清单；清单经磁盘暂存并在完整校验后
    /// 一次性返回（`pull_mapping` 需要交给 `diff`）。
    pub async fn fetch_manifest_with_entries(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
    ) -> Result<(ManifestSummary, Arc<Vec<ManifestEntry>>)> {
        let (outcome, entries) = self
            .fetch_manifest_inner(session, mapping_id, true, true)
            .await?;
        Ok((manifest_summary(mapping_id, outcome, &entries), entries))
    }

    /// 拉取对端清单用于只读浏览。
    ///
    /// 与 [`Self::fetch_manifest_with_entries`] 的区别只在授权前提：浏览是只读的，
    /// 不要求本机已经为该镜像选择目录（`accepted`）；仍要求映射属于当前对端且
    /// 本端授权未被撤销。对端公开目录不会因此被写入，协议消息也不变。
    pub async fn fetch_manifest_for_browse(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
    ) -> Result<(ManifestSummary, Arc<Vec<ManifestEntry>>)> {
        let (outcome, entries) = self
            .fetch_manifest_inner(session, mapping_id, true, false)
            .await?;
        Ok((manifest_summary(mapping_id, outcome, &entries), entries))
    }

    async fn fetch_manifest_inner(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        collect_entries: bool,
        require_accepted: bool,
    ) -> Result<(ManifestOutcome, Arc<Vec<ManifestEntry>>)> {
        let mapping = self
            .store
            .mapping(mapping_id)?
            .ok_or(EngineError::UnknownMapping(mapping_id))?;

        if mapping.peer_device_id != session.peer_device_id() {
            return Err(EngineError::UnauthorizedMapping(mapping_id));
        }
        if require_accepted && !mapping.accepted {
            return Err(EngineError::MappingNotAccepted(mapping_id));
        }
        if mapping.grant_revoked {
            return Err(EngineError::UnauthorizedMapping(mapping_id));
        }

        // 只有摘要与缓存一致、且（需要条目时）条目也在缓存里，才允许跳过交换。
        let cached = self
            .peer_manifests
            .get(&mapping_id)
            .filter(|cached| mapping.peer_digest == Some(cached.summary.digest))
            .filter(|cached| mapping.peer_generation == cached.summary.generation)
            .filter(|cached| !collect_entries || cached.entries.is_some())
            .cloned();
        let known = cached
            .as_ref()
            .map(|cached| (cached.summary.generation, cached.summary.digest));
        session
            .send_message(&Msg::ManifestOpen(ManifestOpen {
                mapping_id,
                known_generation: known.map(|(generation, _)| generation),
                known_digest: known.map(|(_, digest)| digest),
            }))
            .await?;

        loop {
            let message = session.recv_message().await?;
            match message {
                Msg::ManifestNotModified(not_modified) => {
                    if not_modified.mapping_id != mapping_id {
                        return Err(EngineError::Protocol(format!(
                            "ManifestNotModified 映射不符：期望 {mapping_id}，收到 {}",
                            not_modified.mapping_id
                        )));
                    }
                    let (known_generation, digest) = known.ok_or_else(|| {
                        EngineError::Protocol("对端回复未修改但本端没有已知摘要".to_owned())
                    })?;
                    if not_modified.generation != known_generation {
                        return Err(EngineError::Protocol(format!(
                            "ManifestNotModified 代数不符：期望 {known_generation}，收到 {}",
                            not_modified.generation
                        )));
                    }
                    let entries = cached
                        .and_then(|cached| cached.entries)
                        .unwrap_or_else(|| Arc::new(Vec::new()));
                    self.hit(HookPoint::ManifestBeforeStore)?;
                    self.store.set_peer_manifest(
                        mapping_id,
                        not_modified.generation,
                        digest,
                        self.now_ms(),
                    )?;
                    return Ok((
                        ManifestOutcome::NotModified {
                            generation: not_modified.generation,
                            digest,
                        },
                        entries,
                    ));
                }
                Msg::ManifestBegin(begin) => {
                    if begin.mapping_id != mapping_id {
                        return Err(EngineError::Protocol(format!(
                            "ManifestBegin 映射不符：期望 {mapping_id}，收到 {}",
                            begin.mapping_id
                        )));
                    }
                    let receiver = ManifestReceiver::begin(&begin)?;
                    return self
                        .receive_manifest(session, mapping_id, receiver, collect_entries)
                        .await;
                }
                Msg::Fault(fault) => {
                    return Err(EngineError::PeerFault {
                        code: fault.code,
                        detail: fault.detail,
                    });
                }
                Msg::MappingsGet(_) => {
                    let listing = self.build_listing(session.peer_device_id())?;
                    session.send_message(&Msg::MappingsListing(listing)).await?;
                }
                Msg::MappingsChanged(_) => {
                    // 事件可随时到达：记下过期，等本次清单 / 传输结束再刷新。
                    self.peer_listing_stale = true;
                }
                Msg::PeerNameChanged(change) => {
                    self.note_peer_name_changed(session.peer_device_id(), change.device_name);
                }
                Msg::TransferOffer(offer) => {
                    crate::direct::reject_offer_busy(session, offer.transfer_id).await?;
                }
                Msg::ManifestOpen(open) => {
                    self.serve_manifest(session, open).await?;
                }
                Msg::PairConfirm(confirm) => {
                    return Err(EngineError::PeerPairConfirm {
                        code_hash: confirm.code_hash,
                    });
                }
                Msg::Bye(bye) => {
                    return Err(EngineError::PeerBye { reason: bye.reason });
                }
                other => {
                    return Err(EngineError::Protocol(format!(
                        "等待清单响应时收到 {}",
                        other.kind()
                    )));
                }
            }
        }
    }

    async fn receive_manifest(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        mut receiver: ManifestReceiver,
        collect_entries: bool,
    ) -> Result<(ManifestOutcome, Arc<Vec<ManifestEntry>>)> {
        loop {
            let message = session.recv_message().await?;
            match message {
                Msg::ManifestChunk(chunk) => {
                    receiver.push(&chunk)?;
                }
                Msg::ManifestEnd(end) => {
                    let (summary, entries) = if collect_entries {
                        let (summary, entries) = receiver.finish_with_entries(&end)?;
                        (summary, Some(Arc::new(entries)))
                    } else {
                        (receiver.finish(&end)?, None)
                    };
                    self.hit(HookPoint::ManifestBeforeStore)?;
                    self.store.set_peer_manifest(
                        mapping_id,
                        summary.generation,
                        summary.digest,
                        self.now_ms(),
                    )?;
                    self.peer_manifests.insert(
                        mapping_id,
                        PeerManifest {
                            summary,
                            entries: entries.clone(),
                        },
                    );
                    return Ok((
                        ManifestOutcome::Received(summary),
                        entries.unwrap_or_else(|| Arc::new(Vec::new())),
                    ));
                }
                Msg::Fault(fault) => {
                    return Err(EngineError::PeerFault {
                        code: fault.code,
                        detail: fault.detail,
                    });
                }
                Msg::MappingsGet(_) => {
                    let listing = self.build_listing(session.peer_device_id())?;
                    session.send_message(&Msg::MappingsListing(listing)).await?;
                }
                Msg::MappingsChanged(_) => {
                    self.peer_listing_stale = true;
                }
                Msg::PeerNameChanged(change) => {
                    self.note_peer_name_changed(session.peer_device_id(), change.device_name);
                }
                Msg::TransferOffer(offer) => {
                    crate::direct::reject_offer_busy(session, offer.transfer_id).await?;
                }
                Msg::ManifestOpen(open) => {
                    self.serve_manifest(session, open).await?;
                }
                Msg::PairConfirm(confirm) => {
                    return Err(EngineError::PeerPairConfirm {
                        code_hash: confirm.code_hash,
                    });
                }
                Msg::Bye(bye) => {
                    return Err(EngineError::PeerBye { reason: bye.reason });
                }
                other => {
                    return Err(EngineError::Protocol(format!(
                        "接收清单时收到 {}",
                        other.kind()
                    )));
                }
            }
        }
    }

    pub(crate) async fn serve_manifest(
        &mut self,
        session: &Session,
        open: ManifestOpen,
    ) -> Result<()> {
        let mapping_id = open.mapping_id;
        let Some(mapping) = self.store.mapping(mapping_id)? else {
            return send_fault(
                session,
                FaultCode::UnknownMapping,
                &format!("映射 {mapping_id} 不存在"),
            )
            .await;
        };

        if mapping.peer_device_id != session.peer_device_id() {
            return send_fault(
                session,
                FaultCode::Unauthorized,
                &format!("映射 {mapping_id} 不属于当前对端"),
            )
            .await;
        }
        if self.sync_rejects_inbound(mapping_id, session.peer_device_id()) {
            return send_fault(
                session,
                FaultCode::Busy,
                &format!("映射 {mapping_id} 的同步方向已被占用"),
            )
            .await;
        }
        if !mapping.accepted || mapping.grant_revoked {
            return send_fault(
                session,
                FaultCode::Unauthorized,
                &format!("映射 {mapping_id} 未接受或授权已撤销"),
            )
            .await;
        }

        // 访问校验通过后才扫描：未知 / 越权映射必须回对应的 Fault，而不是被扫描错误掩盖。
        if self.scanning.is_some()
            && let Err(error) = self.refresh_local(mapping_id)
        {
            return send_fault(
                session,
                FaultCode::Internal,
                &format!("无法提供清单：{error}"),
            )
            .await;
        }

        let Some(header) = self.source.header(&mapping) else {
            return send_fault(
                session,
                FaultCode::Internal,
                &format!("映射 {mapping_id} 的清单尚未就绪"),
            )
            .await;
        };

        if self.capabilities.contains(Capabilities::MANIFEST_SKIP)
            && open.known_generation == Some(header.generation)
            && open.known_digest == Some(header.digest)
        {
            session
                .send_message(&Msg::ManifestNotModified(ManifestNotModified {
                    mapping_id,
                    generation: header.generation,
                }))
                .await?;
            return Ok(());
        }

        let Some(mut stream) = self.source.stream(&mapping) else {
            return send_fault(
                session,
                FaultCode::Internal,
                &format!("映射 {mapping_id} 的清单流不可用"),
            )
            .await;
        };
        if stream.header() != header {
            return Err(EngineError::ManifestInconsistent {
                detail: "清单头与流头不一致".to_owned(),
            });
        }

        session
            .send_message(&Msg::ManifestBegin(ManifestBegin {
                mapping_id,
                generation: header.generation,
                entry_count: header.entry_count,
                total_bytes: header.total_bytes,
                digest: header.digest,
            }))
            .await?;

        let mut chunker = ManifestChunker::new(ChunkLimits::default())?;
        let mut chunk_count = 0_u32;
        let mut entries = 0_u64;
        let mut bytes = 0_u64;

        while let Some(entry) = stream.next_entry()? {
            entries = entries.saturating_add(1);
            if !entry.is_dir() {
                bytes = bytes.saturating_add(entry.size);
            }
            if let Some(chunk_entries) = chunker.push(entry)? {
                self.hit(HookPoint::ManifestBeforeChunk)?;
                session
                    .send_message(&Msg::ManifestChunk(ManifestChunk {
                        seq: chunk_count,
                        entries: chunk_entries,
                    }))
                    .await?;
                chunk_count = chunk_count.checked_add(1).ok_or_else(|| {
                    EngineError::ManifestInconsistent {
                        detail: "块数溢出".to_owned(),
                    }
                })?;
            }
        }
        if let Some(chunk_entries) = chunker.finish() {
            self.hit(HookPoint::ManifestBeforeChunk)?;
            session
                .send_message(&Msg::ManifestChunk(ManifestChunk {
                    seq: chunk_count,
                    entries: chunk_entries,
                }))
                .await?;
            chunk_count =
                chunk_count
                    .checked_add(1)
                    .ok_or_else(|| EngineError::ManifestInconsistent {
                        detail: "块数溢出".to_owned(),
                    })?;
        }

        if entries != header.entry_count || bytes != header.total_bytes {
            return Err(EngineError::ManifestInconsistent {
                detail: format!(
                    "清单源实际 {entries} 条 / {bytes} 字节，头部声明 {} 条 / {} 字节",
                    header.entry_count, header.total_bytes
                ),
            });
        }

        self.hit(HookPoint::ManifestBeforeEnd)?;
        session
            .send_message(&Msg::ManifestEnd(ManifestEnd {
                mapping_id,
                generation: header.generation,
                digest: header.digest,
                chunk_count,
            }))
            .await?;
        Ok(())
    }
}

async fn send_fault(session: &Session, code: FaultCode, detail: &str) -> Result<()> {
    session
        .send_message(&Msg::Fault(Fault {
            code,
            detail: truncate_detail(detail),
        }))
        .await?;
    Ok(())
}

fn manifest_summary(
    mapping_id: MappingId,
    outcome: ManifestOutcome,
    entries: &[ManifestEntry],
) -> ManifestSummary {
    match outcome {
        ManifestOutcome::Received(summary) => summary,
        ManifestOutcome::NotModified { generation, digest } => ManifestSummary {
            mapping_id,
            generation,
            digest,
            // NotModified 只在条目缓存命中时才会返回；计数按缓存条目回填。
            entry_count: u64::try_from(entries.len()).unwrap_or(u64::MAX),
            total_bytes: entries
                .iter()
                .filter(|entry| !entry.is_dir())
                .map(|entry| entry.size)
                .sum(),
        },
    }
}

pub fn generate_mapping_id() -> Result<MappingId> {
    let mut bytes = [0_u8; 16];
    random_bytes(&mut bytes)?;
    Ok(MappingId::from_bytes(bytes))
}

/// 生成随机会话 ID（`sync_log.session_id`）。
pub fn generate_session_id() -> Result<localsync_proto::SessionId> {
    let mut bytes = [0_u8; 16];
    random_bytes(&mut bytes)?;
    Ok(localsync_proto::SessionId::from_bytes(bytes))
}

fn random_bytes(bytes: &mut [u8]) -> Result<()> {
    use ring::rand::SecureRandom as _;

    let random = ring::rand::SystemRandom::new();
    random.fill(bytes).map_err(|_| EngineError::Random)
}

pub(crate) fn truncate_detail(detail: &str) -> String {
    let mut end = 0;
    for (index, character) in detail.char_indices() {
        let next = index + character.len_utf8();
        if next > MAX_DETAIL_BYTES {
            break;
        }
        end = next;
    }
    detail[..end].to_owned()
}
