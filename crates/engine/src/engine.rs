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
//! - M6 的严格方向租约（`strict_leases`）与 G2 入站仲裁。

use std::{
    collections::{HashMap, HashSet},
    fmt,
    path::PathBuf,
    sync::Arc,
};

use localsync_diff::{Baseline, ConflictChoice, MappingPlan, plan_mapping};
use localsync_fs::{ScanOptions, ScanReport, scan};
use localsync_platform::{self as platform, Watcher};
use localsync_proto::{
    Capabilities, ChunkLimits, DeviceId, Digest, Fault, FaultCode, MAX_DETAIL_BYTES, MAX_MAPPINGS,
    ManifestBegin, ManifestChunk, ManifestChunker, ManifestEnd, ManifestEntry, ManifestNotModified,
    ManifestOpen, MappingId, MappingInfo, MappingState, MappingsGet, MappingsListing, Msg, PathKey,
    PathStyle, SyncMode,
};
use localsync_store::{HashCacheEntry, MappingRecord, Store};
use localsync_transport::Session;

use crate::{
    EngineError, EngineHooks, HookPoint, LocalManifestSource, LocalSnapshot, ManifestSource,
    NoHooks, Result, SharedClock, StoreHashCache, SystemClock,
    receiver::{ManifestReceiver, ManifestSummary},
};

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

/// 扫描配置。启用扫描时存在；夹具模式为 `None`。
#[derive(Debug, Clone, Copy)]
struct ScanConfig {
    style: PathStyle,
    force_rehash: bool,
}

/// 严格同步会话所处阶段（G2 方向互斥的仲裁依据）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StrictPhase {
    /// 已抢占方向，正在取对端清单。
    Fetching,
    /// 已拿到清单、正在生成计划 / 等待 G3 确认。
    Planning,
    /// 已开始写本机（拉取 / 回收站），此阶段拒绝任何反向请求。
    Executing,
    /// 正在做同步后一致性校验。
    Verifying,
}

/// 一条映射上的严格方向租约。
#[derive(Debug, Clone, Copy)]
struct StrictLease {
    local: DeviceId,
    peer: DeviceId,
    phase: StrictPhase,
}

/// 编排引擎。持有持久化句柄与清单来源；会话状态由方法参数显式传入。
pub struct Engine {
    store: Store,
    source: Arc<dyn ManifestSource>,
    /// 启用真实扫描时的快照仓库；夹具模式为 `None`。
    local: Option<Arc<LocalManifestSource>>,
    capabilities: Capabilities,
    /// 本进程内已完成接收的清单。M3 不持久化清单内容，因此只有真正收到过
    /// 完整清单后才允许发送 `known_*` 触发跳过；列表里的摘要不能单独作为跳过依据。
    received_manifests: HashMap<MappingId, Digest>,
    /// 扫描配置（`None` 表示只用夹具 / 不扫描）。
    scanning: Option<ScanConfig>,
    /// 已启动的文件监听（映射 → watcher）。
    watchers: HashMap<MappingId, Watcher>,
    /// 严格同步的方向租约（映射 → 租约）。宽松模式不仲裁。
    strict_leases: HashMap<MappingId, StrictLease>,
    /// 时间源；测试可注入确定性时钟。
    clock: SharedClock,
    /// 持久化边界故障注入点；生产为空钩子。
    hooks: Arc<dyn EngineHooks>,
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
            received_manifests: HashMap::new(),
            scanning: None,
            watchers: HashMap::new(),
            strict_leases: HashMap::new(),
            clock: Arc::new(SystemClock),
            hooks: Arc::new(NoHooks),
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
            received_manifests: HashMap::new(),
            scanning: Some(ScanConfig {
                style,
                force_rehash: false,
            }),
            watchers: HashMap::new(),
            strict_leases: HashMap::new(),
            clock: Arc::new(SystemClock),
            hooks: Arc::new(NoHooks),
        }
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

    /// 抢占某映射的严格方向。已有活动严格会话时返回 [`EngineError::StrictBusy`]。
    pub(crate) fn begin_strict(&mut self, session: &Session, mapping_id: MappingId) -> Result<()> {
        if self.strict_leases.contains_key(&mapping_id) {
            return Err(EngineError::StrictBusy { mapping_id });
        }
        self.strict_leases.insert(
            mapping_id,
            StrictLease {
                local: session.local_device_id(),
                peer: session.peer_device_id(),
                phase: StrictPhase::Fetching,
            },
        );
        Ok(())
    }

    /// 推进严格会话阶段；非严格会话调用是空操作。
    pub(crate) fn set_strict_phase(&mut self, mapping_id: MappingId, phase: StrictPhase) {
        if let Some(lease) = self.strict_leases.get_mut(&mapping_id) {
            lease.phase = phase;
        }
    }

    /// 释放严格方向。
    pub(crate) fn end_strict(&mut self, mapping_id: MappingId) {
        self.strict_leases.remove(&mapping_id);
    }

    /// G2：本机是否应拒绝对端的反向请求。
    ///
    /// 仲裁规则与连接仲裁一致：双方同时发起时设备 ID 小者保留。
    /// - 本机已进入执行 / 校验阶段：任何反向请求一律拒绝（先发起者优先）；
    /// - 本机仍在取清单 / 计划：本机较小时拒绝对端（本机胜），较大时先服务对端
    ///   （对端小者胜，本机稍后会收到对端的 `Busy` 并退让）。
    pub(crate) fn strict_rejects_inbound(&self, mapping_id: MappingId, peer: DeviceId) -> bool {
        match self.strict_leases.get(&mapping_id) {
            None => false,
            Some(lease) => match lease.phase {
                StrictPhase::Executing | StrictPhase::Verifying => true,
                StrictPhase::Fetching | StrictPhase::Planning => {
                    lease.local < lease.peer && peer == lease.peer
                }
            },
        }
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
        self.local.as_ref()?.snapshot(mapping_id)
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
    pub fn create_mapping(
        &mut self,
        peer: localsync_proto::DeviceId,
        local_root: Vec<u8>,
        mode: SyncMode,
    ) -> Result<MappingRecord> {
        self.ensure_root_available(&local_root, None)?;
        let mapping_id = generate_mapping_id()?;
        Ok(self
            .store
            .create_mapping(mapping_id, peer, &local_root, mode, self.now_ms())?)
    }

    /// 接受镜像映射。
    pub fn accept_mapping(
        &mut self,
        mapping_id: MappingId,
        local_root: Vec<u8>,
    ) -> Result<MappingRecord> {
        self.ensure_root_available(&local_root, Some(mapping_id))?;
        Ok(self
            .store
            .accept_mapping(mapping_id, &local_root, self.now_ms())?)
    }

    /// 修改已接受映射的本机目录。
    ///
    /// 本机目录是本地字段，不改变 `mapping_id` / 模式 / 对端镜像；旧目录的
    /// 快照、监听与已接收的对端清单全文丢弃，哈希缓存与基线由 `store` 清理，
    /// 对端代数 / 摘要缓存保留（描述对端目录，未变化）。
    pub fn change_mapping_root(
        &mut self,
        mapping_id: MappingId,
        local_root: Vec<u8>,
    ) -> Result<MappingRecord> {
        self.ensure_root_available(&local_root, Some(mapping_id))?;
        self.watchers.remove(&mapping_id);
        if let Some(local) = &self.local {
            local.remove(mapping_id);
        }
        self.received_manifests.remove(&mapping_id);
        Ok(self
            .store
            .change_mapping_root(mapping_id, &local_root, self.now_ms())?)
    }

    /// 删除映射（同事务撤销本端授权），并丢弃快照与监听。
    pub fn delete_mapping(&mut self, mapping_id: MappingId) -> Result<()> {
        self.watchers.remove(&mapping_id);
        if let Some(local) = &self.local {
            local.remove(mapping_id);
        }
        self.received_manifests.remove(&mapping_id);
        Ok(self.store.delete_mapping(mapping_id, self.now_ms())?)
    }

    /// 只撤销本端授权，保留映射；对端下次对账会看到 `GrantRevoked`。
    pub fn revoke_grant(&mut self, mapping_id: MappingId) -> Result<()> {
        Ok(self.store.revoke_mapping_grant(mapping_id, self.now_ms())?)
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
        let Some(config) = self.scanning else {
            return Err(EngineError::ScanningDisabled);
        };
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

        let root = platform::root_from_bytes(&mapping.local_root)?;
        let mut options = ScanOptions::new(config.style);
        options.force_rehash = config.force_rehash;

        let report = {
            let cache = StoreHashCache::new(&self.store, mapping_id);
            scan(&root, &options, Some(&cache))?
        };

        self.hit(HookPoint::ScanBeforeHashPersist)?;
        self.persist_hashes(mapping_id, &report, config.style)?;
        self.hit(HookPoint::ScanBeforeGeneration)?;

        if !report.complete {
            return Err(EngineError::ScanIncomplete {
                mapping_id,
                issues: u64::try_from(report.issues.len()).unwrap_or(u64::MAX),
            });
        }

        let generation = if mapping.manifest_digest == Some(report.digest) {
            mapping.generation
        } else {
            mapping.generation.saturating_add(1)
        };
        self.store
            .set_local_manifest(mapping_id, generation, report.digest, self.now_ms())?;
        self.hit(HookPoint::ScanBeforePublish)?;

        let index = report
            .entries
            .iter()
            .enumerate()
            .map(|(position, entry)| (entry.path.key(config.style), position))
            .collect();
        let snapshot = LocalSnapshot {
            mapping_id,
            generation,
            digest: report.digest,
            entries: Arc::new(report.entries),
            index,
            total_bytes: report.total_bytes,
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
        for record in records
            .iter()
            .filter(|record| record.is_created() && record.accepted && !record.grant_revoked)
        {
            let _ = self.refresh_local(record.mapping_id);
        }
    }

    fn persist_hashes(
        &mut self,
        mapping_id: MappingId,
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
                .hash_cache_put_batch(mapping_id, &rows, self.now_ms())?;
        }

        if report.complete {
            let mut keep: HashSet<Vec<u8>> = report
                .entries
                .iter()
                .map(|entry| entry.path.key(style).as_bytes().to_vec())
                .collect();
            for collision in &report.collisions {
                keep.insert(collision.key.as_bytes().to_vec());
            }
            self.store.hash_cache_prune(mapping_id, &keep)?;
        }
        Ok(())
    }

    /// 拒绝与已有映射根相等或嵌套的本地目录。
    ///
    /// 重叠的映射会重复扫描同一批文件，严格模式下两次同步还会互相删除对方的条目。
    /// 判定用平台归一化键（Windows / Android 折叠大小写与尾随点空格），
    /// `store` 只保留字节精确去重作为二道防线。
    fn ensure_root_available(&self, local_root: &[u8], except: Option<MappingId>) -> Result<()> {
        let key = platform::root_key(&platform::root_from_bytes(local_root)?)?;
        for record in self.store.mappings()? {
            if Some(record.mapping_id) == except || !record.accepted || record.local_root.is_empty()
            {
                continue;
            }
            let other = platform::root_key(&platform::root_from_bytes(&record.local_root)?)?;
            if platform::roots_overlap(&key, &other) {
                return Err(EngineError::MappingRootConflict {
                    existing: record.mapping_id,
                });
            }
        }
        Ok(())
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

    /// 用最近一次本地快照与本轮对端清单生成计划。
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

    /// 生成计划，并允许一个全局默认冲突选择。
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
        let Some(config) = self.scanning else {
            return Err(EngineError::ScanningDisabled);
        };
        let Some(snapshot) = self
            .local
            .as_ref()
            .and_then(|local| local.snapshot(mapping_id))
        else {
            return Err(EngineError::ManifestUnavailable(format!(
                "映射 {mapping_id} 尚未扫描"
            )));
        };
        let baselines = self.baselines(mapping_id)?;
        Ok(plan_mapping(
            &snapshot.entries,
            remote,
            |key| baselines.get(key).copied(),
            config.style,
            mode,
            |key| choices.get(key).copied().or(default_choice),
        ))
    }

    /// 用调用方提供的本机条目生成计划（预演 / 执行使用同一份快照）。
    ///
    /// 预演时固定快照与源端清单，执行时按用户选择重新判定，避免两次读取
    /// 之间发生变化导致展示与执行不一致。
    pub(crate) fn plan_from_entries(
        &self,
        mapping_id: MappingId,
        local: &[ManifestEntry],
        remote: &[ManifestEntry],
        mode: SyncMode,
        choices: &HashMap<PathKey, ConflictChoice>,
        default_choice: Option<ConflictChoice>,
    ) -> Result<MappingPlan> {
        let style = self.scanning_style().ok_or(EngineError::ScanningDisabled)?;
        let baselines = self.baselines(mapping_id)?;
        Ok(plan_mapping(
            local,
            remote,
            |key| baselines.get(key).copied(),
            style,
            mode,
            |key| choices.get(key).copied().or(default_choice),
        ))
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
            if self.watchers.contains_key(&record.mapping_id) {
                continue;
            }
            let Ok(root) = platform::root_from_bytes(&record.local_root) else {
                continue;
            };
            if let Ok(watcher) = platform::watch(&root) {
                self.watchers.insert(record.mapping_id, watcher);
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

    /// 取走监听到的脏路径（按映射分组）。
    ///
    /// 事件只用于触发刷新与给对端 `ChangesHint`；**漏报由全扫兜底**。
    pub fn take_dirty(&mut self) -> Vec<(MappingId, Vec<PathBuf>)> {
        let mut dirty = Vec::new();
        for (mapping_id, watcher) in &self.watchers {
            let paths = watcher.drain();
            if !paths.is_empty() {
                dirty.push((*mapping_id, paths));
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
        for (mapping_id, _paths) in dirty {
            if let Ok(snapshot) = self.refresh_local(mapping_id) {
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
        self.refresh_created(peer);
        let records = self.store.mappings_for_peer(peer)?;
        let mut mappings = Vec::new();
        for record in records.iter().filter(|record| record.is_created()) {
            let header = self.source.header(record);
            mappings.push(MappingInfo {
                mapping_id: record.mapping_id,
                mode: record.default_mode,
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

    /// 应用对端的一轮完整列表。
    pub fn apply_listing(
        &mut self,
        peer: localsync_proto::DeviceId,
        listing: &MappingsListing,
    ) -> Result<localsync_store::ListingChange> {
        Ok(self.store.apply_listing(peer, listing, self.now_ms())?)
    }

    /// 建立会话后的对账：双方对称发送 `MappingsGet`，各自回列表。
    ///
    /// 两个条件都满足才返回：本端收到列表、本端已回复对端的列表请求。
    pub async fn reconcile(&mut self, session: &Session) -> Result<localsync_store::ListingChange> {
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
                Msg::ManifestOpen(open) => {
                    self.serve_manifest(session, open).await?;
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
                        "对账阶段收到 {}",
                        other.kind()
                    )));
                }
            }

            if got_listing && served_get {
                return Ok(change);
            }
        }
    }

    /// 服务入站请求，直到对端 `Bye` 或连接断开。
    pub async fn serve(&mut self, session: &Session) -> Result<()> {
        loop {
            let message = session.recv_message().await?;
            match message {
                Msg::MappingsGet(_) => {
                    let listing = self.build_listing(session.peer_device_id())?;
                    session.send_message(&Msg::MappingsListing(listing)).await?;
                }
                Msg::ManifestOpen(open) => {
                    self.serve_manifest(session, open).await?;
                }
                Msg::FileOpen(open) => {
                    self.serve_file(session, open).await?;
                }
                Msg::Bye(_) => return Ok(()),
                Msg::Fault(fault) => {
                    return Err(EngineError::PeerFault {
                        code: fault.code,
                        detail: fault.detail,
                    });
                }
                other => {
                    return Err(EngineError::Protocol(format!(
                        "服务阶段收到 {}",
                        other.kind()
                    )));
                }
            }
        }
    }

    /// 从对端拉取清单。调用前应先完成 [`Self::reconcile`]。
    pub async fn fetch_manifest(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
    ) -> Result<ManifestOutcome> {
        let (outcome, _) = self
            .fetch_manifest_inner(session, mapping_id, false, false)
            .await?;
        Ok(outcome)
    }

    /// 强制拉取完整清单并保留条目，供 M5 的差异计划 / 拉取使用。
    ///
    /// 不使用 `MANIFEST_SKIP`：拉取必须拿到具体条目，不能拿上次摘要跳过。
    /// 清单仍经磁盘暂存，条目在完整校验通过后一次性返回（`pull_mapping` 需要
    /// 交给 `diff`；M6 会改为按批从暂存表取）。
    pub async fn fetch_manifest_with_entries(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
    ) -> Result<(ManifestSummary, Vec<ManifestEntry>)> {
        let (outcome, entries) = self
            .fetch_manifest_inner(session, mapping_id, true, true)
            .await?;
        match outcome {
            ManifestOutcome::Received(summary) => Ok((summary, entries)),
            ManifestOutcome::NotModified { .. } => Err(EngineError::Protocol(
                "请求完整清单却收到 ManifestNotModified".to_owned(),
            )),
        }
    }

    async fn fetch_manifest_inner(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        force_full: bool,
        collect_entries: bool,
    ) -> Result<(ManifestOutcome, Vec<ManifestEntry>)> {
        let mapping = self
            .store
            .mapping(mapping_id)?
            .ok_or(EngineError::UnknownMapping(mapping_id))?;

        if mapping.peer_device_id != session.peer_device_id() {
            return Err(EngineError::UnauthorizedMapping(mapping_id));
        }
        if !mapping.accepted {
            return Err(EngineError::MappingNotAccepted(mapping_id));
        }
        if mapping.grant_revoked {
            return Err(EngineError::UnauthorizedMapping(mapping_id));
        }

        let known = if force_full {
            None
        } else {
            mapping
                .peer_digest
                .filter(|digest| self.received_manifests.get(&mapping_id) == Some(digest))
                .map(|digest| (mapping.peer_generation, digest))
        };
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
                    let (_, digest) = known.ok_or_else(|| {
                        EngineError::Protocol("对端回复未修改但本端没有已知摘要".to_owned())
                    })?;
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
                        Vec::new(),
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
                Msg::ManifestOpen(open) => {
                    self.serve_manifest(session, open).await?;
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
    ) -> Result<(ManifestOutcome, Vec<ManifestEntry>)> {
        loop {
            let message = session.recv_message().await?;
            match message {
                Msg::ManifestChunk(chunk) => {
                    receiver.push(&chunk)?;
                }
                Msg::ManifestEnd(end) => {
                    let (summary, entries) = if collect_entries {
                        receiver.finish_with_entries(&end)?
                    } else {
                        (receiver.finish(&end)?, Vec::new())
                    };
                    self.hit(HookPoint::ManifestBeforeStore)?;
                    self.store.set_peer_manifest(
                        mapping_id,
                        summary.generation,
                        summary.digest,
                        self.now_ms(),
                    )?;
                    self.received_manifests.insert(mapping_id, summary.digest);
                    return Ok((ManifestOutcome::Received(summary), entries));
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
                Msg::ManifestOpen(open) => {
                    self.serve_manifest(session, open).await?;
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
        if self.strict_rejects_inbound(mapping_id, session.peer_device_id()) {
            return send_fault(
                session,
                FaultCode::Busy,
                &format!("映射 {mapping_id} 的严格同步方向已被占用"),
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
