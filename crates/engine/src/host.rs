//! 用户面宿主（M7）：命令 / 事件通道、发现、连接、配对与同步编排。
//!
//! 引擎是会话与任务状态的唯一持有者（`doc/Design.md` 第五节）。UI / Android
//! 胶水不持有 `Session`，只向 [`HostHandle`] 发 [`HostCommand`]、读 [`HostEvent`]。
//!
//! 本模块负责：
//! - 一个数据目录一个宿主：身份、Store、端点、mDNS 发现；
//! - 入站会话的信任闸门、映射对账与只读服务；
//! - 出站连接的短码配对、对账、预演 / 执行与进度事件；
//! - 本地映射 / 授权 / 回收站命令。
//!
//! 不负责：界面渲染（`ui`）、平台胶水（M8）。v1 同一时刻只处理一条会话；
//! 出站连接期间不服务对端的反向请求（与 CLI `pull` 一致），自动重连由调用方
//! 触发（UI 可重试），宿主不内置无限退避循环。

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use localsync_diff::ConflictChoice;
use localsync_discovery::{DiscoveredPeer, Discovery, DiscoveryEvent};
use localsync_fs::restore_available;
use localsync_identity::Identity;
use localsync_pairing::{
    AttemptGate, EXPORTER_BYTES, EXPORTER_CONTEXT, EXPORTER_LABEL, GateState, derive_short_code,
};
use localsync_platform::{self as platform, IdentityStore};
use localsync_proto::{
    Bye, ByeReason, Capabilities, DeviceId, EntryKind, Fault, FaultCode, MappingId, Msg,
    PairConfirm, PathBytes, PathKey, PeerName, SyncMode,
};
use localsync_store::{NewDevice, Store, SyncStatus, TrustState};
use localsync_transport::{PeerEndpoint, Session, SessionInfo, TransportError};
use tokio::sync::mpsc;

use crate::{
    Engine, EngineError, PreparedSync, PullProgress, Result, SyncTerminal, engine::ServeControl,
    generate_session_id, restore_trash,
};

/// 宿主的连接目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostTarget {
    /// 直接地址（`ip:port`）。
    Direct(SocketAddr),
    /// 发现到的设备 ID 前缀（8 字节）。
    DevicePrefix([u8; 8]),
}

impl HostTarget {
    /// 解析 `ip:port` 或 16 位十六进制设备 ID 前缀。
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if let Ok(addr) = text.parse::<SocketAddr>() {
            return Some(Self::Direct(addr));
        }
        let bytes = hex_prefix(text)?;
        Some(Self::DevicePrefix(bytes))
    }
}

fn hex_prefix(text: &str) -> Option<[u8; 8]> {
    if text.len() != 16 {
        return None;
    }
    let mut bytes = [0_u8; 8];
    let (pairs, _rest) = text.as_bytes().as_chunks::<2>();
    for (index, chunk) in pairs.iter().enumerate() {
        let high = (chunk[0] as char).to_digit(16)?;
        let low = (chunk[1] as char).to_digit(16)?;
        bytes[index] = u8::try_from(high * 16 + low).ok()?;
    }
    Some(bytes)
}

/// 宿主配置。
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// 数据目录（身份、`localsync.db`）。
    pub data_dir: PathBuf,
    /// 本机展示名。
    pub peer_name: PeerName,
    /// UDP 监听地址；`0.0.0.0:0` 表示任意端口。
    pub listen: SocketAddr,
    /// 是否启动 mDNS 广告与浏览。测试可关闭，只用 `ip:port`。
    pub discovery: bool,
}

/// 宿主命令（边界层 → 引擎）。
#[derive(Debug, Clone)]
pub enum HostCommand {
    /// 拨号并保持会话，等待后续预演 / 执行命令。
    Connect {
        /// 目标。
        target: HostTarget,
    },
    /// 结束当前出站会话。
    Disconnect,
    /// 配对：`Some` 主动拨号，`None` 等待入站。
    Pair {
        /// 目标；`None` 表示等待对端发起。
        target: Option<HostTarget>,
    },
    /// 回应短码确认（配对事件之后）。
    PairRespond {
        /// 两端短码一致时为 `true`。
        accept: bool,
    },
    /// 取消配对 / 停止等待。
    CancelPair,
    /// 创建映射：本机目录授权给对端，本端拥有 `mapping_id` 与模式。
    CreateMapping {
        /// 对端设备。
        peer: DeviceId,
        /// 本机目录。
        root: PathBuf,
    },
    /// 创建本地共享目录；当前对全部已配对设备可见。
    CreateShare {
        /// 本机目录。
        root: PathBuf,
        /// 展示名；空字符串表示使用本机路径。
        name: String,
    },
    /// 修改共享目录的本机路径与展示名。
    UpdateShare {
        /// 共享项目。
        share_id: i64,
        /// 新的本机目录。
        root: PathBuf,
        /// 展示名；空字符串表示使用本机路径。
        name: String,
    },
    /// 停止共享并删除其全部物化映射。
    DeleteShare {
        /// 共享项目。
        share_id: i64,
    },
    /// 接受镜像映射并选择本机目录。
    AcceptMapping {
        /// 映射。
        mapping_id: MappingId,
        /// 本机目录。
        root: PathBuf,
        /// 接收端选择的同步模式。
        mode: SyncMode,
    },
    /// 修改已接受映射的本机目录；旧目录的缓存与基线随之作废。
    ChangeMappingRoot {
        /// 映射。
        mapping_id: MappingId,
        /// 新的本机目录。
        root: PathBuf,
    },
    /// 删除映射（同事务撤销本端授权）。
    DeleteMapping {
        /// 映射。
        mapping_id: MappingId,
    },
    /// 只撤销本端授权，保留映射。
    RevokeGrant {
        /// 映射。
        mapping_id: MappingId,
    },
    /// 预演：全扫 + 取清单 + 计划，零用户数据写入。
    SyncPreview {
        /// 映射。
        mapping_id: MappingId,
        /// 本次模式。
        mode: SyncMode,
    },
    /// 执行最近一次预演；`choices` 是逐路径冲突选择。
    SyncExecute {
        /// 逐路径冲突选择。
        choices: Vec<(PathKey, ConflictChoice)>,
        /// 全局默认冲突选择。
        default_choice: Option<ConflictChoice>,
    },
    /// 取消当前预演（不执行）。
    SyncCancel,
    /// 列出回收站；`None` 表示全部映射。
    TrashList {
        /// 映射过滤。
        mapping_id: Option<MappingId>,
    },
    /// 撤销一条回收站记录。
    TrashRestore {
        /// 回收站行 ID。
        trash_id: i64,
    },
    /// 关闭宿主。
    Shutdown,
}

/// 发现到的设备。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerView {
    /// 设备 ID 前 8 字节。
    pub device_id_prefix: [u8; 8],
    /// mDNS 实例名。
    pub instance: String,
    /// 主机名。
    pub host: String,
    /// 可用 IPv4 地址。
    pub addresses: Vec<SocketAddr>,
    /// 对端声明的协议版本。
    pub protocol_version: u16,
}

/// 一条映射的用户面视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappingView {
    /// 映射。
    pub mapping_id: MappingId,
    /// 展示名；接收端只看到共享目录名称。
    pub name: String,
    /// 对端。
    pub peer: DeviceId,
    /// 本机目录；待接受时为 `None`。
    pub root: Option<PathBuf>,
    /// 默认模式。
    pub mode: SyncMode,
    /// 是否本端创建。
    pub created_locally: bool,
    /// 是否已接受。
    pub accepted: bool,
    /// 本端授权是否已撤销。
    pub grant_revoked: bool,
    /// 等待本机选择目录（对端创建的镜像）。
    pub pending_accept: bool,
    /// 本机代数。
    pub generation: u64,
    /// 本机摘要。
    pub digest: Option<String>,
    /// 对端上次报告的代数。
    pub peer_generation: u64,
    /// 对端上次报告的摘要。
    pub peer_digest: Option<String>,
}

/// 本地共享目录视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareView {
    /// 共享项目 ID。
    pub share_id: i64,
    /// 共享目录展示名；接收端只看到这个名称。
    pub name: String,
    /// 本机目录。
    pub root: PathBuf,
    /// 是否暂停共享。
    pub paused: bool,
    /// 已配对设备数（当前策略下全部可见）。
    pub peer_count: usize,
    /// 已物化的映射数。
    pub mapping_count: usize,
}

/// 差异分类（用户面 DTO，来源是 `diff::DiffClass`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewClass {
    /// 一致。
    Same,
    /// 仅源端。
    RemoteOnly,
    /// 仅本机。
    LocalOnly,
    /// 双方都有但不同，无法归属单方。
    DifferentBoth,
    /// 本机单方修改。
    LocalChanged,
    /// 源端单方修改。
    RemoteChanged,
    /// 折叠碰撞。
    PathCollision,
}

/// 计划动作（用户面 DTO，来源是 `diff::Action`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewAction {
    /// 跳过。
    Skip,
    /// 拉取。
    Pull,
    /// 严格模式删除（入回收站）。
    Trash,
    /// 宽松模式保留本机。
    KeepLocal,
    /// 覆盖（旧版先入回收站）。
    PullOverwrite,
    /// 归档本机版本后拉取（`KeepBoth`）。
    ArchiveAndPull,
    /// 冲突未决策。
    Conflict,
    /// 保留本地并落待定。
    MarkPending,
    /// 折叠碰撞跳过。
    SkipCollision,
}

/// 差异视图中的一条。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewItemView {
    /// 归一化键：逐路径冲突选择回传给 `SyncExecute`。
    pub path_key: PathKey,
    /// 路径（优先本机，其次源端）。
    pub path: PathBuf,
    /// 条目类型。
    pub kind: Option<EntryKind>,
    /// 差异分类。
    pub class: PreviewClass,
    /// 动作。
    pub action: PreviewAction,
    /// 本机大小。
    pub local_size: Option<u64>,
    /// 源端大小。
    pub remote_size: Option<u64>,
}

/// 计划统计（与 `diff::PlanSummary` 对应）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreviewCounts {
    /// 条目总数。
    pub total: usize,
    /// 一致。
    pub same: usize,
    /// 仅源端。
    pub remote_only: usize,
    /// 仅本机。
    pub local_only: usize,
    /// 双方不同。
    pub different: usize,
    /// 折叠碰撞键数。
    pub collisions: usize,
    /// 需要拉取。
    pub pulls: usize,
    /// 覆盖前需入回收站。
    pub overwrites: usize,
    /// 严格模式删除。
    pub trashes: usize,
    /// 宽松模式保留。
    pub retains: usize,
    /// 未决策冲突。
    pub conflicts: usize,
    /// 待定。
    pub pending: usize,
}

/// 严格模式删除确认信息（G3）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletePreviewView {
    /// 待删路径。
    pub deletions: Vec<PathBuf>,
    /// 本机条目总数。
    pub total_entries: usize,
    /// 是否首次严格同步。
    pub first_strict_sync: bool,
}

/// 一次预演的用户面结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPreviewView {
    /// 映射。
    pub mapping_id: MappingId,
    /// 本次模式。
    pub mode: SyncMode,
    /// 条目总数。
    pub total_entries: usize,
    /// 统计。
    pub counts: PreviewCounts,
    /// 逐条差异。
    pub items: Vec<PreviewItemView>,
    /// 触发 G3 时的待删清单；未触发为 `None`。
    pub confirmation: Option<DeletePreviewView>,
}

/// 同步进度。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressView {
    /// 映射。
    pub mapping_id: MappingId,
    /// 当前文件。
    pub path: PathBuf,
    /// 已写入字节。
    pub received: u64,
    /// 文件总字节。
    pub total: u64,
    /// 续传起点。
    pub resumed_from: u64,
    /// 当前文件序号（0 起）。
    pub file_index: usize,
    /// 本次同步文件总数；0 表示未知。
    pub files_total: usize,
    /// 本次同步已完成字节数。
    pub bytes_done: u64,
    /// 本次同步总字节数；0 表示未知。
    pub bytes_total: u64,
}

/// 会话终局。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncTerminalView {
    /// 一致。
    Consistent,
    /// 存在待定项。
    Pending,
    /// 校验未通过。
    Inconsistent,
}

/// 一次同步的汇总。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSummaryView {
    /// 映射。
    pub mapping_id: MappingId,
    /// 终局。
    pub terminal: SyncTerminalView,
    /// 拉取文件数。
    pub pulled_files: u64,
    /// 传输字节。
    pub pulled_bytes: u64,
    /// 续传文件数。
    pub resumed_files: u64,
    /// 新建目录数。
    pub created_dirs: u64,
    /// 宽松保留。
    pub retained_local: u64,
    /// 删除文件数。
    pub deleted_files: u64,
    /// 删除目录数。
    pub deleted_dirs: u64,
    /// 删除字节。
    pub deleted_bytes: u64,
    /// 冲突归档数。
    pub archived_conflicts: u64,
    /// 冲突处理数。
    pub conflicts_resolved: u64,
    /// 待定数。
    pub pending: u64,
    /// 折叠碰撞。
    pub collisions: u64,
    /// 校验差异。
    pub verify_diff: u64,
}

/// 回收站条目视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashView {
    /// 行 ID。
    pub trash_id: i64,
    /// 映射。
    pub mapping_id: MappingId,
    /// 原位置。
    pub original: PathBuf,
    /// 文件 / 目录。
    pub kind: EntryKind,
    /// 大小。
    pub size: u64,
    /// 删除时间（Unix 毫秒）。
    pub deleted_at: i64,
    /// 内容是否还在回收站内。
    pub restorable: bool,
}

/// 已配对设备视图（信任库中 `Trusted` 的记录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedDeviceView {
    /// 设备 ID。
    pub device_id: DeviceId,
    /// 展示名。
    pub name: String,
    /// 配对完成时间（Unix 毫秒；旧记录可能为空）。
    pub paired_at: Option<i64>,
    /// 最近成功连接时间（Unix 毫秒）。
    pub last_seen_at: Option<i64>,
    /// 最近成功连接地址。
    pub last_addr: Option<String>,
}

/// 连接建立视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionView {
    /// 对端。
    pub peer: DeviceId,
    /// 对端展示名。
    pub name: String,
    /// 对端地址。
    pub address: SocketAddr,
    /// 是否已配对。
    pub trusted: bool,
    /// 本端是否主动拨号。`false` 表示对端发起，本端提供只读服务；
    /// 本地映射管理命令在两种方向下都会处理。
    pub outbound: bool,
}

/// 私钥保护方式（用户面 DTO）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyProtectionView {
    /// Windows DPAPI。
    Dpapi,
    /// Linux Secret Service。
    SecretService,
    /// 仅文件权限。
    FilePermissions,
}

/// 宿主事件（引擎 → 边界层）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    /// 宿主就绪。
    Ready {
        /// 设备 ID。
        device_id: DeviceId,
        /// 监听地址。
        listen: SocketAddr,
        /// 数据目录。
        data_dir: PathBuf,
        /// 私钥保护方式。
        key_protection: KeyProtectionView,
    },
    /// 发现列表变化。
    Peers(Vec<PeerView>),
    /// 已配对设备列表（启动、配对成功后与会话建立后下发）。
    Trusted(Vec<TrustedDeviceView>),
    /// 建立会话。
    Connected(ConnectionView),
    /// 会话结束。
    Disconnected {
        /// 对端。
        peer: DeviceId,
        /// 说明。
        detail: String,
    },
    /// 配对短码：两端必须显示一致后各自确认。
    PairCode {
        /// 对端。
        peer: DeviceId,
        /// 对端展示名。
        name: String,
        /// 6 位短码。
        code: String,
    },
    /// 配对成功。
    Paired {
        /// 对端。
        peer: DeviceId,
        /// 对端展示名。
        name: String,
    },
    /// 配对失败 / 取消。
    PairFailed {
        /// 说明。
        detail: String,
    },
    /// 映射列表变化。
    Mappings(Vec<MappingView>),
    /// 本地共享目录变化；不依赖任何设备或连接。
    Shares(Vec<ShareView>),
    /// 预演完成。
    Preview(SyncPreviewView),
    /// 同步进度（允许合并丢弃）。
    Progress(ProgressView),
    /// 同步结束。
    Finished(SyncSummaryView),
    /// 回收站列表。
    Trash {
        /// 映射。
        mapping_id: MappingId,
        /// 条目。
        entries: Vec<TrashView>,
    },
    /// 错误。
    Error {
        /// 说明。
        detail: String,
    },
    /// 宿主已停止。
    Shutdown,
}

/// 宿主句柄：发送命令、接收事件、关闭。
pub struct HostHandle {
    commands: mpsc::UnboundedSender<HostCommand>,
    events: mpsc::UnboundedReceiver<HostEvent>,
    endpoint: Arc<PeerEndpoint>,
    thread: Option<JoinHandle<()>>,
    device_id: DeviceId,
    listen: SocketAddr,
}

impl std::fmt::Debug for HostHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostHandle")
            .field("device_id", &self.device_id)
            .field("listen", &self.listen)
            .finish_non_exhaustive()
    }
}

impl HostHandle {
    /// 启动宿主线程；返回前已完成身份、Store 与端点初始化。
    ///
    /// # Errors
    ///
    /// 数据目录、身份、端口绑定、数据库或 mDNS 初始化失败时返回错误。
    pub fn spawn(config: HostConfig) -> Result<Self> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let thread = std::thread::Builder::new()
            .name("localsync-host".to_owned())
            .spawn(move || {
                // 身份 / Store 初始化是同步的（Linux 钥匙环可能弹窗），放在
                // 运行时之外，避免阻塞 tokio worker。
                let (engine, identity, key_protection) = match Host::prepare(&config.data_dir) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .worker_threads(2)
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(EngineError::Io(error)));
                        return;
                    }
                };
                runtime.block_on(async move {
                    match Host::start(
                        config,
                        engine,
                        identity,
                        key_protection,
                        command_rx,
                        event_tx,
                    )
                    .await
                    {
                        Ok(host) => {
                            let endpoint = Arc::clone(&host.endpoint);
                            if ready_tx
                                .send(Ok((endpoint, host.device_id, host.listen)))
                                .is_err()
                            {
                                return;
                            }
                            host.run().await;
                        }
                        Err(error) => {
                            let _ = ready_tx.send(Err(error));
                        }
                    }
                });
            })
            .map_err(EngineError::Io)?;

        let startup = ready_rx
            .recv_timeout(Duration::from_secs(15))
            .map_err(|_| EngineError::TransferState {
                detail: "宿主启动超时".to_owned(),
            })?;
        let (endpoint, device_id, listen) = startup?;
        Ok(Self {
            commands: command_tx,
            events: event_rx,
            endpoint,
            thread: Some(thread),
            device_id,
            listen,
        })
    }

    /// 本机设备 ID。
    #[must_use]
    pub fn device_id(&self) -> DeviceId {
        self.device_id
    }

    /// 本机监听地址。
    #[must_use]
    pub fn listen_addr(&self) -> SocketAddr {
        self.listen
    }

    /// 发送命令；宿主已停止时返回 `false`。
    pub fn send(&self, command: HostCommand) -> bool {
        self.commands.send(command).is_ok()
    }

    /// 等待下一个事件。
    pub async fn next_event(&mut self) -> Option<HostEvent> {
        self.events.recv().await
    }

    /// 非阻塞取事件（UI 事件循环用）。
    pub fn try_next_event(&mut self) -> std::result::Result<HostEvent, mpsc::error::TryRecvError> {
        self.events.try_recv()
    }

    /// 关闭宿主：通知线程退出并关闭端点，等待线程收尾。
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        let _ = self.commands.send(HostCommand::Shutdown);
        self.endpoint.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for HostHandle {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.stop();
        }
    }
}

enum Wake {
    Command(HostCommand),
    Inbound(Box<std::result::Result<Session, TransportError>>),
    Discovery(Option<localsync_discovery::Result<DiscoveryEvent>>),
}

struct Host {
    endpoint: Arc<PeerEndpoint>,
    device_id: DeviceId,
    listen: SocketAddr,
    data_dir: PathBuf,
    discovery: Option<Discovery>,
    engine: Engine,
    events: mpsc::UnboundedSender<HostEvent>,
    commands: mpsc::UnboundedReceiver<HostCommand>,
    peers: HashMap<String, DiscoveredPeer>,
    gate: AttemptGate,
    prepared: Option<PreparedSync>,
    stop: bool,
}

impl Host {
    /// 同步初始化：身份、Store、引擎。必须在 tokio 运行时之外调用
    /// （Linux Secret Service 可能阻塞等待用户解锁钥匙环）。
    fn prepare(data_dir: &Path) -> Result<(Engine, Identity, KeyProtectionView)> {
        std::fs::create_dir_all(data_dir)?;
        let mut identity_store = IdentityStore::new(data_dir);
        let identity = identity_store.load_or_create()?;
        let key_protection = protection_view(identity_store.protection());
        let mut store = Store::open(data_dir.join("localsync.db"))?;
        store.interrupt_in_progress(now_ms())?;
        let engine = Engine::with_scanning(store, host_capabilities(), platform::path_style());
        Ok((engine, identity, key_protection))
    }

    async fn start(
        config: HostConfig,
        engine: Engine,
        identity: Identity,
        key_protection: KeyProtectionView,
        commands: mpsc::UnboundedReceiver<HostCommand>,
        events: mpsc::UnboundedSender<HostEvent>,
    ) -> Result<Self> {
        let endpoint = Arc::new(PeerEndpoint::bind(
            identity,
            config.peer_name,
            host_capabilities(),
            config.listen,
        )?);
        let listen = endpoint.local_addr()?;
        let device_id = endpoint.device_id();
        let discovery = if config.discovery {
            Some(Discovery::start(device_id, listen.port())?)
        } else {
            None
        };

        let mut host = Self {
            endpoint,
            device_id,
            listen,
            data_dir: config.data_dir,
            discovery,
            engine,
            events,
            commands,
            peers: HashMap::new(),
            gate: AttemptGate::default(),
            prepared: None,
            stop: false,
        };
        // 上次进程在"移动文件 → 写回收站索引"之间退出时，先补记索引再开放界面。
        let _ = host.engine.recover_trash_index();
        // 已配对设备可能在应用退出期间新增；启动时补齐共享映射。
        let ensure_error = host.engine.ensure_share_mappings().err();
        host.emit(HostEvent::Ready {
            device_id,
            listen,
            data_dir: host.data_dir.clone(),
            key_protection,
        });
        host.emit_mappings();
        host.emit_trusted();
        host.emit_shares();
        if let Some(error) = ensure_error {
            host.error(&error);
        }
        Ok(host)
    }

    async fn run(mut self) {
        loop {
            if self.stop {
                break;
            }
            let wake = tokio::select! {
                command = self.commands.recv() => match command {
                    Some(command) => Wake::Command(command),
                    None => break,
                },
                accepted = self.endpoint.accept() => Wake::Inbound(Box::new(accepted)),
                event = next_discovery(&mut self.discovery) => Wake::Discovery(event),
            };
            match wake {
                Wake::Command(HostCommand::Shutdown) => {
                    self.emit(HostEvent::Shutdown);
                    self.stop = true;
                }
                Wake::Command(command) => self.handle_idle_command(command).await,
                Wake::Inbound(result) => match *result {
                    Ok(session) => self.serve_session(session).await,
                    Err(error) => {
                        if !matches!(error, TransportError::EndpointClosed) {
                            self.error(&error);
                        }
                        break;
                    }
                },
                Wake::Discovery(Some(Ok(event))) => self.handle_discovery(event),
                Wake::Discovery(Some(Err(error))) => self.error(&error),
                Wake::Discovery(None) => {}
            }
        }
        if let Some(prepared) = self.prepared.take() {
            self.engine.cancel_sync(&prepared);
        }
        if let Some(discovery) = self.discovery.as_mut() {
            discovery.stop();
        }
    }

    async fn handle_idle_command(&mut self, command: HostCommand) {
        match command {
            HostCommand::Connect { target } => self.connect_session(&target).await,
            HostCommand::Pair { target } => self.run_pair(target).await,
            HostCommand::Shutdown | HostCommand::Disconnect => {}
            HostCommand::PairRespond { .. } | HostCommand::CancelPair => {}
            HostCommand::SyncPreview { .. }
            | HostCommand::SyncExecute { .. }
            | HostCommand::SyncCancel => {
                self.error_detail("当前没有与对端的会话；请先连接");
            }
            other => self.handle_local(other),
        }
    }

    fn handle_local(&mut self, command: HostCommand) {
        match command {
            HostCommand::CreateMapping { peer, root } => match encode_root(&root) {
                Ok(encoded) => match self.engine.create_mapping(peer, encoded) {
                    Ok(record) => {
                        self.emit_local_changes();
                        let _ = record;
                    }
                    Err(error) => self.error(&error),
                },
                Err(error) => self.error(&error),
            },
            HostCommand::CreateShare { root, name } => match encode_root(&root) {
                Ok(encoded) => match self.engine.create_share(encoded, name) {
                    Ok(_) => self.emit_local_changes(),
                    Err(error) => self.error(&error),
                },
                Err(error) => self.error(&error),
            },
            HostCommand::UpdateShare {
                share_id,
                root,
                name,
            } => match encode_root(&root) {
                Ok(encoded) => {
                    self.cancel_prepared_for_share(share_id);
                    match self.engine.update_share(share_id, encoded, name) {
                        Ok(_) => self.emit_local_changes(),
                        Err(error) => self.error(&error),
                    }
                }
                Err(error) => self.error(&error),
            },
            HostCommand::DeleteShare { share_id } => {
                self.cancel_prepared_for_share(share_id);
                match self.engine.delete_share(share_id) {
                    Ok(()) => self.emit_local_changes(),
                    Err(error) => self.error(&error),
                }
            }
            HostCommand::AcceptMapping {
                mapping_id,
                root,
                mode,
            } => match encode_root(&root) {
                Ok(encoded) => match self.engine.accept_mapping(mapping_id, encoded, mode) {
                    Ok(_) => self.emit_local_changes(),
                    Err(error) => self.error(&error),
                },
                Err(error) => self.error(&error),
            },
            HostCommand::ChangeMappingRoot { mapping_id, root } => match encode_root(&root) {
                Ok(encoded) => {
                    if let Some(prepared) = self.prepared.take()
                        && prepared.mapping_id == mapping_id
                    {
                        self.engine.cancel_sync(&prepared);
                    }
                    match self.engine.change_mapping_root(mapping_id, encoded) {
                        Ok(_) => self.emit_local_changes(),
                        Err(error) => self.error(&error),
                    }
                }
                Err(error) => self.error(&error),
            },
            HostCommand::DeleteMapping { mapping_id } => {
                if let Some(prepared) = self.prepared.take()
                    && prepared.mapping_id == mapping_id
                {
                    self.engine.cancel_sync(&prepared);
                }
                match self.engine.delete_mapping(mapping_id) {
                    Ok(()) => self.emit_local_changes(),
                    Err(error) => self.error(&error),
                }
            }
            HostCommand::RevokeGrant { mapping_id } => match self.engine.revoke_grant(mapping_id) {
                Ok(()) => self.emit_local_changes(),
                Err(error) => self.error(&error),
            },
            HostCommand::TrashList { mapping_id } => self.emit_trash(mapping_id),
            HostCommand::TrashRestore { trash_id } => {
                let now = self.engine.now_ms();
                match restore_trash(self.engine.store_mut(), trash_id, now) {
                    Ok(entry) => self.emit_trash(Some(entry.mapping_id)),
                    Err(error) => self.error(&error),
                }
            }
            HostCommand::Shutdown
            | HostCommand::Connect { .. }
            | HostCommand::Disconnect
            | HostCommand::Pair { .. }
            | HostCommand::PairRespond { .. }
            | HostCommand::CancelPair
            | HostCommand::SyncPreview { .. }
            | HostCommand::SyncExecute { .. }
            | HostCommand::SyncCancel => {}
        }
    }

    fn cancel_prepared_for_share(&mut self, share_id: i64) {
        let belongs = self
            .prepared
            .as_ref()
            .is_some_and(|prepared| self.mapping_belongs_to_share(prepared.mapping_id, share_id));
        if belongs && let Some(prepared) = self.prepared.take() {
            self.engine.cancel_sync(&prepared);
        }
    }

    fn mapping_belongs_to_share(&self, mapping_id: MappingId, share_id: i64) -> bool {
        self.engine
            .mapping(mapping_id)
            .ok()
            .flatten()
            .is_some_and(|record| record.share_id == Some(share_id))
    }

    // ------------------------------------------------------------------
    // 出站会话
    // ------------------------------------------------------------------

    async fn connect_session(&mut self, target: &HostTarget) {
        let Some(addr) = self.resolve_target(target) else {
            return;
        };
        let session = match self.endpoint.dial(addr, None).await {
            Ok(session) => session,
            Err(error) => {
                self.error(&error);
                return;
            }
        };
        let session = Arc::new(session);
        let info = match session.establish(None).await {
            Ok(info) => info,
            Err(error) => {
                self.error(&error);
                session.close();
                return;
            }
        };
        if !self.note_connection(&session, &info) {
            self.error_detail("设备尚未配对：请先配对");
            reject_unauthorized(&session, "设备尚未配对：请先配对").await;
            return;
        }
        self.emit(HostEvent::Connected(connection_view(
            &session, &info, true, true,
        )));
        // `note_connection` 已刷新最近连接时间 / 地址，同步给信任列表。
        self.emit_trusted();
        if let Err(error) = self.engine.reconcile(&session).await {
            self.error(&error);
            session.close();
            return;
        }
        self.emit_mappings();

        loop {
            let Some(command) = self.commands.recv().await else {
                break;
            };
            match command {
                HostCommand::Shutdown => {
                    finish_session(&session).await;
                    self.emit(HostEvent::Shutdown);
                    self.stop = true;
                    break;
                }
                HostCommand::Disconnect => {
                    finish_session(&session).await;
                    self.emit(HostEvent::Disconnected {
                        peer: info.peer_device_id,
                        // 主动断开方的文案要能和对端结束区分开（UI 会拼成「已断开：{detail}」）。
                        detail: "本机主动断开".to_owned(),
                    });
                    break;
                }
                HostCommand::SyncPreview { mapping_id, mode } => {
                    self.preview(&session, mapping_id, mode).await;
                }
                HostCommand::SyncExecute {
                    choices,
                    default_choice,
                } => self.execute(&session, choices, default_choice).await,
                HostCommand::SyncCancel => {
                    if let Some(prepared) = self.prepared.take() {
                        self.engine.cancel_sync(&prepared);
                    }
                }
                HostCommand::PairRespond { .. } | HostCommand::CancelPair => {}
                other => self.handle_local(other),
            }
        }
        if let Some(prepared) = self.prepared.take() {
            self.engine.cancel_sync(&prepared);
        }
    }

    async fn preview(&mut self, session: &Session, mapping_id: MappingId, mode: SyncMode) {
        if let Some(previous) = self.prepared.take() {
            self.engine.cancel_sync(&previous);
        }
        match self.engine.prepare_sync(session, mapping_id, mode).await {
            Ok(prepared) => {
                self.emit(HostEvent::Preview(preview_view(&prepared)));
                self.prepared = Some(prepared);
            }
            Err(error) => self.error(&error),
        }
    }

    async fn execute(
        &mut self,
        session: &Session,
        choices: Vec<(PathKey, ConflictChoice)>,
        default_choice: Option<ConflictChoice>,
    ) {
        let Some(prepared) = self.prepared.take() else {
            self.error_detail("没有可执行的预演结果；请先预演");
            return;
        };
        let mapping_id = prepared.mapping_id;
        let mode = prepared.mode;
        let now = self.engine.now_ms();
        let log_id = match self.engine.store_mut().begin_sync(
            mapping_id,
            match generate_session_id() {
                Ok(session_id) => session_id,
                Err(error) => {
                    self.engine.cancel_sync(&prepared);
                    self.error(&error);
                    return;
                }
            },
            *session.peer_device_id().as_bytes(),
            mode,
            now,
        ) {
            Ok(log_id) => log_id,
            Err(error) => {
                self.engine.cancel_sync(&prepared);
                self.error(&error);
                return;
            }
        };

        let choices: HashMap<PathKey, ConflictChoice> = choices.into_iter().collect();
        let events = self.events.clone();
        let mut progress = |update: PullProgress| {
            let _ = events.send(HostEvent::Progress(ProgressView {
                mapping_id,
                path: decode_or_label(&update.path),
                received: update.received,
                total: update.total,
                resumed_from: update.resumed_from,
                file_index: update.file_index,
                files_total: update.files_total,
                bytes_done: update.bytes_done,
                bytes_total: update.bytes_total,
            }));
        };
        let result = self
            .engine
            .execute_sync(
                session,
                prepared,
                &choices,
                default_choice,
                Some(log_id),
                &mut progress,
            )
            .await;

        match result {
            Ok(summary) => {
                let finished_at = self.engine.now_ms();
                let status = match summary.terminal {
                    SyncTerminal::Consistent => SyncStatus::Consistent,
                    SyncTerminal::Pending => SyncStatus::Pending,
                    SyncTerminal::Inconsistent => SyncStatus::Failed,
                };
                let reason = match summary.terminal {
                    SyncTerminal::Inconsistent => {
                        Some(format!("一致性校验仍有 {} 项差异", summary.verify_diff))
                    }
                    _ => None,
                };
                let _ = self.engine.store_mut().finish_sync(
                    log_id,
                    status,
                    Some(summary.verify_diff),
                    reason.as_deref(),
                    finished_at,
                );
                self.emit(HostEvent::Finished(summary_view(mapping_id, &summary)));
                self.emit_mappings();
            }
            Err(error) => {
                let finished_at = self.engine.now_ms();
                let _ = self.engine.store_mut().finish_sync(
                    log_id,
                    SyncStatus::Failed,
                    None,
                    Some(&error.to_string()),
                    finished_at,
                );
                self.error(&error);
            }
        }
    }

    // ------------------------------------------------------------------
    // 入站会话
    // ------------------------------------------------------------------

    async fn serve_session(&mut self, session: Session) {
        let peer = session.peer_device_id();
        let info = match session.establish(None).await {
            Ok(info) => info,
            Err(error) => {
                self.error(&error);
                session.close();
                return;
            }
        };
        if !self.note_connection(&session, &info) {
            self.error_detail("设备尚未配对：请先配对");
            reject_unauthorized(&session, "设备尚未配对：请先配对").await;
            return;
        }
        self.emit(HostEvent::Connected(connection_view(
            &session, &info, true, false,
        )));
        self.emit_trusted();
        if let Err(error) = self.engine.reconcile(&session).await {
            self.error(&error);
            session.close();
            return;
        }
        self.emit_mappings();

        if let Some(detail) = self.serve_inbound(&session).await {
            self.emit(HostEvent::Disconnected { peer, detail });
        }
        session.close();
    }

    /// 入站服务循环：对端请求与本机命令串行处理。
    ///
    /// 入站方向只限制“本机发起同步”，不限制本机配置共享目录与回收站；
    /// 本地命令只访问 `store`，不读写当前会话，因此可与对端请求安全交错。
    /// 返回 `None` 表示宿主已关闭，不再发 `Disconnected`。
    async fn serve_inbound(&mut self, session: &Session) -> Option<String> {
        enum Wake {
            Command(Option<HostCommand>),
            Message(std::result::Result<Msg, TransportError>),
        }

        // 接收 future 跨 select 保存：命令分支获胜时不能丢弃半条帧。
        let mut incoming = Box::pin(session.recv_message());
        loop {
            match tokio::select! {
                command = self.commands.recv() => Wake::Command(command),
                message = &mut incoming => Wake::Message(message),
            } {
                Wake::Command(None) => return Some("宿主已停止".to_owned()),
                Wake::Command(Some(HostCommand::Shutdown)) => {
                    drop(incoming);
                    finish_session(session).await;
                    self.emit(HostEvent::Shutdown);
                    self.stop = true;
                    return None;
                }
                Wake::Command(Some(HostCommand::Disconnect)) => {
                    drop(incoming);
                    finish_session(session).await;
                    return Some("本机主动断开".to_owned());
                }
                Wake::Command(Some(
                    HostCommand::SyncPreview { .. }
                    | HostCommand::SyncExecute { .. }
                    | HostCommand::SyncCancel,
                )) => {
                    self.error_detail("本次会话由对端发起；请在本机主动连接后再同步");
                }
                Wake::Command(Some(HostCommand::Connect { .. } | HostCommand::Pair { .. })) => {
                    self.error_detail("当前已有会话；请先断开");
                }
                Wake::Command(Some(HostCommand::PairRespond { .. } | HostCommand::CancelPair)) => {}
                Wake::Command(Some(command)) => self.handle_local(command),
                Wake::Message(result) => {
                    drop(incoming);
                    let control = match result {
                        Ok(message) => self.engine.serve_message(session, message).await,
                        Err(error) => Err(error.into()),
                    };
                    match control {
                        Ok(ServeControl::Continue) => {}
                        Ok(ServeControl::Closed) => return Some("对端结束会话".to_owned()),
                        Err(error) if is_connection_closed(&error) => {
                            return Some("连接断开".to_owned());
                        }
                        Err(error) => {
                            self.error(&error);
                            return Some(error.to_string());
                        }
                    }
                    incoming = Box::pin(session.recv_message());
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // 配对
    // ------------------------------------------------------------------

    async fn run_pair(&mut self, target: Option<HostTarget>) {
        match target {
            Some(target) => {
                let Some(addr) = self.resolve_target(&target) else {
                    return;
                };
                let session = match self.endpoint.dial(addr, None).await {
                    Ok(session) => session,
                    Err(error) => {
                        self.error(&error);
                        return;
                    }
                };
                let session = Arc::new(session);
                let info = match session.establish(None).await {
                    Ok(info) => info,
                    Err(error) => {
                        self.error(&error);
                        session.close();
                        return;
                    }
                };
                let _ = self.pair_over_session(&session, &info).await;
                session.close();
            }
            None => loop {
                let wake = tokio::select! {
                    accepted = self.endpoint.accept() => Wake::Inbound(Box::new(accepted)),
                    command = self.commands.recv() => match command {
                        Some(command) => Wake::Command(command),
                        None => {
                            self.stop = true;
                            return;
                        }
                    },
                    event = next_discovery(&mut self.discovery) => Wake::Discovery(event),
                };
                match wake {
                    Wake::Command(HostCommand::CancelPair) => {
                        self.emit(HostEvent::PairFailed {
                            detail: "配对已取消".to_owned(),
                        });
                        return;
                    }
                    Wake::Command(HostCommand::Shutdown) => {
                        self.emit(HostEvent::Shutdown);
                        self.stop = true;
                        return;
                    }
                    Wake::Command(_) => {}
                    Wake::Inbound(result) => match *result {
                        Ok(session) => {
                            let info = match session.establish(None).await {
                                Ok(info) => info,
                                Err(error) => {
                                    self.error(&error);
                                    session.close();
                                    continue;
                                }
                            };
                            let paired = self.pair_over_session(&session, &info).await;
                            session.close();
                            if paired {
                                return;
                            }
                        }
                        Err(error) => {
                            if !matches!(error, TransportError::EndpointClosed) {
                                self.error(&error);
                            }
                            return;
                        }
                    },
                    Wake::Discovery(Some(Ok(event))) => self.handle_discovery(event),
                    Wake::Discovery(Some(Err(error))) => self.error(&error),
                    Wake::Discovery(None) => {}
                }
            },
        }
    }

    async fn pair_over_session(&mut self, session: &Session, info: &SessionInfo) -> bool {
        let peer = info.peer_device_id;
        let name = info.peer_name.to_string();
        if self.is_trusted(peer) {
            self.emit(HostEvent::Paired { peer, name });
            finish_session(session).await;
            return true;
        }
        if let GateState::Cooling { remaining, stage } = self.gate.state(peer, Instant::now()) {
            let detail = format!(
                "配对失败次数过多（第 {stage} 次冷却），请 {:.0} 秒后重试",
                remaining.as_secs_f64()
            );
            reject_unauthorized(session, &detail).await;
            self.emit(HostEvent::PairFailed { detail });
            return false;
        }

        let mut exporter = [0_u8; EXPORTER_BYTES];
        if let Err(error) =
            session.export_keying_material(EXPORTER_LABEL, EXPORTER_CONTEXT, &mut exporter)
        {
            self.error(&error);
            session.close();
            return false;
        }
        let code = match derive_short_code(
            &exporter,
            session.local_public_key(),
            session.peer_public_key(),
        ) {
            Ok(code) => code,
            Err(error) => {
                self.error(&error);
                session.close();
                return false;
            }
        };
        self.emit(HostEvent::PairCode {
            peer,
            name: name.clone(),
            code: code.as_text(),
        });

        let accept = loop {
            match self.commands.recv().await {
                Some(HostCommand::PairRespond { accept }) => break accept,
                Some(HostCommand::CancelPair) | None => break false,
                Some(HostCommand::Shutdown) => {
                    self.stop = true;
                    break false;
                }
                Some(_) => {}
            }
        };
        if !accept {
            close_with(session, FaultCode::Aborted, "用户在配对确认时取消").await;
            self.emit(HostEvent::PairFailed {
                detail: "配对已取消".to_owned(),
            });
            return false;
        }

        let local_hash = code.to_digest();
        if let Err(error) = session
            .send_message(&Msg::PairConfirm(PairConfirm {
                code_hash: local_hash,
            }))
            .await
        {
            self.error(&error);
            session.close();
            return false;
        }

        let peer_message =
            match tokio::time::timeout(Duration::from_secs(120), session.recv_message()).await {
                Ok(Ok(message)) => message,
                Ok(Err(error)) => {
                    self.error(&error);
                    session.close();
                    return false;
                }
                Err(_) => {
                    self.error_detail("等待对端配对确认超时");
                    session.close();
                    return false;
                }
            };

        match peer_message {
            Msg::PairConfirm(confirm) if confirm.code_hash == local_hash => {
                let addr = session.remote_address().to_string();
                let now = self.engine.now_ms();
                if let Err(error) =
                    self.engine
                        .store_mut()
                        .pair_device(&new_device(info, now), &addr, now)
                {
                    self.error(&error);
                    session.close();
                    return false;
                }
                self.gate.record_success(peer);
                if let Err(error) = self.engine.ensure_share_mappings() {
                    self.error(&error);
                }
                self.emit(HostEvent::Paired { peer, name });
                self.emit_trusted();
                finish_session(session).await;
                self.emit_mappings();
                self.emit_shares();
                true
            }
            Msg::PairConfirm(_) => {
                let state = self.gate.record_failure(peer, Instant::now());
                let detail = match state {
                    GateState::Cooling { remaining, .. } => format!(
                        "短码不一致，配对被拒绝；冷却 {:.0} 秒",
                        remaining.as_secs_f64()
                    ),
                    GateState::Ready => "短码不一致，配对被拒绝".to_owned(),
                };
                reject_unauthorized(session, &detail).await;
                self.emit(HostEvent::PairFailed { detail });
                false
            }
            Msg::Fault(fault) => {
                if fault.code == FaultCode::Unauthorized {
                    self.gate.record_failure(peer, Instant::now());
                }
                session.close();
                self.emit(HostEvent::PairFailed {
                    detail: format!("对端拒绝：{}", fault.detail),
                });
                false
            }
            other => {
                session.close();
                self.error_detail(&format!("配对期望 PairConfirm，收到 {}", other.kind()));
                false
            }
        }
    }

    // ------------------------------------------------------------------
    // 共用辅助
    // ------------------------------------------------------------------

    fn resolve_target(&self, target: &HostTarget) -> Option<SocketAddr> {
        match target {
            HostTarget::Direct(addr) => Some(*addr),
            HostTarget::DevicePrefix(prefix) => {
                let peer = self
                    .peers
                    .values()
                    .find(|peer| &peer.device_id_prefix == prefix)?;
                let addr = peer.addresses.first().copied();
                if addr.is_none() {
                    self.error_detail("发现到的设备没有可用地址");
                }
                addr
            }
        }
    }

    fn note_connection(&mut self, session: &Session, info: &SessionInfo) -> bool {
        let addr = session.remote_address().to_string();
        let now = self.engine.now_ms();
        match self
            .engine
            .store_mut()
            .note_connection(&new_device(info, now), &addr, now)
        {
            Ok(TrustState::Trusted) => true,
            Ok(_) => false,
            Err(error) => {
                self.error(&error);
                false
            }
        }
    }

    fn is_trusted(&self, peer: DeviceId) -> bool {
        self.engine
            .store()
            .device(peer)
            .ok()
            .flatten()
            .is_some_and(|record| record.trust_state == TrustState::Trusted)
    }

    fn handle_discovery(&mut self, event: DiscoveryEvent) {
        match event {
            DiscoveryEvent::Found(peer) => {
                self.peers.insert(peer.fullname.clone(), peer);
                self.emit_peers();
            }
            DiscoveryEvent::Removed { fullname } => {
                self.peers.remove(&fullname);
                self.emit_peers();
            }
        }
    }

    fn emit_peers(&mut self) {
        if let Some(discovery) = self.discovery.as_mut()
            && discovery.poll_interface_changed()
            && let Err(error) = discovery.reregister()
        {
            self.error(&error);
        }
        let mut peers: Vec<PeerView> = self
            .peers
            .values()
            .map(|peer| PeerView {
                device_id_prefix: peer.device_id_prefix,
                instance: peer.fullname.clone(),
                host: peer.host.clone(),
                addresses: peer.addresses.clone(),
                protocol_version: peer.protocol_version,
            })
            .collect();
        peers.sort_by(|a, b| {
            a.device_id_prefix
                .cmp(&b.device_id_prefix)
                .then_with(|| a.instance.cmp(&b.instance))
        });
        self.emit(HostEvent::Peers(peers));
    }

    fn emit_mappings(&self) {
        self.emit(HostEvent::Mappings(mapping_views(&self.engine)));
    }

    fn emit_shares(&self) {
        self.emit(HostEvent::Shares(share_views(&self.engine)));
    }

    /// 本地共享 / 映射变化后同时刷新两个列表。
    fn emit_local_changes(&self) {
        self.emit_mappings();
        self.emit_shares();
    }

    fn emit_trusted(&self) {
        let records = match self.engine.store().devices() {
            Ok(records) => records,
            Err(error) => {
                self.error(&error);
                return;
            }
        };
        let views = records
            .into_iter()
            .filter(|record| record.trust_state == TrustState::Trusted)
            .map(|record| TrustedDeviceView {
                device_id: record.device_id,
                name: record.display_name,
                paired_at: record.paired_at,
                last_seen_at: record.last_seen_at,
                last_addr: record.last_addr,
            })
            .collect();
        self.emit(HostEvent::Trusted(views));
    }

    fn emit_trash(&self, mapping_id: Option<MappingId>) {
        let targets: Vec<MappingId> = match mapping_id {
            Some(mapping_id) => vec![mapping_id],
            None => self
                .engine
                .mappings()
                .unwrap_or_default()
                .into_iter()
                .map(|record| record.mapping_id)
                .collect(),
        };
        for mapping_id in targets {
            let root = self
                .engine
                .mapping(mapping_id)
                .ok()
                .flatten()
                .and_then(|record| platform::root_from_bytes(&record.local_root).ok());
            let entries = match self.engine.store().trash_entries(mapping_id, false) {
                Ok(entries) => entries,
                Err(error) => {
                    self.error(&error);
                    continue;
                }
            };
            let views: Vec<TrashView> = entries
                .into_iter()
                .map(|entry| {
                    // 能用 "恢复" 的唯一条件：副本存在且原路径空闲（与 fs 层拒绝条件同源）。
                    let restorable = platform::decode_path(&entry.original_path)
                        .ok()
                        .zip(platform::decode_path(&entry.trash_path).ok())
                        .zip(root.as_ref())
                        .is_some_and(|((original, trash), root)| {
                            restore_available(root, &original, &trash)
                        });
                    TrashView {
                        trash_id: entry.trash_id,
                        mapping_id: entry.mapping_id,
                        original: decode_or_bytes(&entry.original_path),
                        kind: entry.kind,
                        size: entry.size,
                        deleted_at: entry.deleted_at,
                        restorable,
                    }
                })
                .collect();
            self.emit(HostEvent::Trash {
                mapping_id,
                entries: views,
            });
        }
    }

    fn emit(&self, event: HostEvent) {
        let _ = self.events.send(event);
    }

    fn error(&self, error: &impl std::fmt::Display) {
        self.emit(HostEvent::Error {
            detail: error.to_string(),
        });
    }

    fn error_detail(&self, detail: &str) {
        self.emit(HostEvent::Error {
            detail: detail.to_owned(),
        });
    }
}

async fn next_discovery(
    discovery: &mut Option<Discovery>,
) -> Option<localsync_discovery::Result<DiscoveryEvent>> {
    match discovery {
        Some(discovery) => Some(discovery.next().await),
        None => std::future::pending().await,
    }
}

fn host_capabilities() -> Capabilities {
    Capabilities::STREAMING_MANIFEST
        .union(Capabilities::MANIFEST_SKIP)
        .union(Capabilities::RESUME_OFFSET)
        .union(Capabilities::DIRTY_HINTS)
}

fn encode_root(root: &Path) -> Result<Vec<u8>> {
    Ok(platform::encode_path(root)?)
}

fn mapping_views(engine: &Engine) -> Vec<MappingView> {
    let shares: HashMap<i64, String> = engine
        .shares()
        .unwrap_or_default()
        .into_iter()
        .map(|share| (share.share_id, share.name))
        .collect();
    engine
        .mappings()
        .unwrap_or_default()
        .into_iter()
        .map(|record| MappingView {
            mapping_id: record.mapping_id,
            name: mapping_name(&record, &shares),
            peer: record.peer_device_id,
            root: if record.local_root.is_empty() {
                None
            } else {
                platform::root_from_bytes(&record.local_root).ok()
            },
            mode: record.default_mode,
            created_locally: record.is_created(),
            accepted: record.accepted,
            grant_revoked: record.grant_revoked,
            pending_accept: !record.accepted,
            generation: record.generation,
            digest: record
                .manifest_digest
                .map(|digest| short_hex(digest.as_bytes())),
            peer_generation: record.peer_generation,
            peer_digest: record
                .peer_digest
                .map(|digest| short_hex(digest.as_bytes())),
        })
        .collect()
}

fn mapping_name(record: &localsync_store::MappingRecord, shares: &HashMap<i64, String>) -> String {
    if !record.name.is_empty() {
        return record.name.clone();
    }
    if let Some(name) = record
        .share_id
        .and_then(|share_id| shares.get(&share_id))
        .filter(|name| !name.is_empty())
    {
        return name.clone();
    }
    if record.local_root.is_empty() {
        return "共享目录".to_owned();
    }
    platform::root_from_bytes(&record.local_root)
        .map(|root| root.display().to_string())
        .unwrap_or_else(|_| "共享目录".to_owned())
}

fn share_views(engine: &Engine) -> Vec<ShareView> {
    let peer_count = engine
        .store()
        .devices()
        .map(|devices| {
            devices
                .into_iter()
                .filter(|device| device.trust_state == TrustState::Trusted)
                .count()
        })
        .unwrap_or(0);
    let mappings = engine.mappings().unwrap_or_default();
    engine
        .shares()
        .unwrap_or_default()
        .into_iter()
        .map(|share| ShareView {
            share_id: share.share_id,
            name: share.name,
            root: platform::root_from_bytes(&share.root_path)
                .unwrap_or_else(|_| PathBuf::from("<路径损坏>")),
            paused: share.paused,
            peer_count,
            mapping_count: mappings
                .iter()
                .filter(|mapping| mapping.share_id == Some(share.share_id))
                .count(),
        })
        .collect()
}

fn protection_view(protection: platform::KeyProtection) -> KeyProtectionView {
    match protection {
        platform::KeyProtection::Dpapi => KeyProtectionView::Dpapi,
        platform::KeyProtection::SecretService => KeyProtectionView::SecretService,
        platform::KeyProtection::FilePermissions => KeyProtectionView::FilePermissions,
    }
}

fn short_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn decode_or_label(path: &PathBytes) -> PathBuf {
    platform::decode_relative_path(path).unwrap_or_else(|_| PathBuf::from("<路径损坏>"))
}

fn decode_or_bytes(bytes: &[u8]) -> PathBuf {
    platform::decode_path(bytes).unwrap_or_else(|_| PathBuf::from("<路径损坏>"))
}

fn preview_view(prepared: &PreparedSync) -> SyncPreviewView {
    let plan = &prepared.plan;
    let items = plan
        .items
        .iter()
        .map(|item| PreviewItemView {
            path_key: item.key.clone(),
            path: item.local.as_ref().or(item.remote.as_ref()).map_or_else(
                || PathBuf::from("<碰撞>"),
                |entry| decode_or_label(&entry.path),
            ),
            kind: item
                .local
                .as_ref()
                .or(item.remote.as_ref())
                .map(|entry| entry.kind),
            class: preview_class(item.class),
            action: preview_action(item.action),
            local_size: item.local.as_ref().map(|entry| entry.size),
            remote_size: item.remote.as_ref().map(|entry| entry.size),
        })
        .collect();
    let confirmation = prepared.delete_preview().map(|preview| DeletePreviewView {
        deletions: preview.deletions.iter().map(decode_or_label).collect(),
        total_entries: preview.total_entries,
        first_strict_sync: preview.first_strict_sync,
    });
    SyncPreviewView {
        mapping_id: prepared.mapping_id,
        mode: prepared.mode,
        total_entries: prepared.total_entries,
        counts: PreviewCounts {
            total: plan.summary.total,
            same: plan.summary.same,
            remote_only: plan.summary.remote_only,
            local_only: plan.summary.local_only,
            different: plan.summary.different,
            collisions: plan.summary.collisions,
            pulls: plan.summary.pulls,
            overwrites: plan.summary.overwrites,
            trashes: plan.summary.trashes,
            retains: plan.summary.retains,
            conflicts: plan.summary.conflicts,
            pending: plan.summary.pending,
        },
        items,
        confirmation,
    }
}

fn preview_class(class: localsync_diff::DiffClass) -> PreviewClass {
    use localsync_diff::{ChangeSide, DiffClass};
    match class {
        DiffClass::Same => PreviewClass::Same,
        DiffClass::RemoteOnly => PreviewClass::RemoteOnly,
        DiffClass::LocalOnly => PreviewClass::LocalOnly,
        DiffClass::PathCollision => PreviewClass::PathCollision,
        DiffClass::Different(ChangeSide::Both) => PreviewClass::DifferentBoth,
        DiffClass::Different(ChangeSide::LocalChanged) => PreviewClass::LocalChanged,
        DiffClass::Different(ChangeSide::RemoteChanged) => PreviewClass::RemoteChanged,
    }
}

fn preview_action(action: localsync_diff::Action) -> PreviewAction {
    use localsync_diff::Action;
    match action {
        Action::Skip => PreviewAction::Skip,
        Action::Pull => PreviewAction::Pull,
        Action::TrashLocal => PreviewAction::Trash,
        Action::KeepLocal => PreviewAction::KeepLocal,
        Action::PullOverwrite => PreviewAction::PullOverwrite,
        Action::PullAfterArchivingLocal => PreviewAction::ArchiveAndPull,
        Action::Conflict => PreviewAction::Conflict,
        Action::MarkPending => PreviewAction::MarkPending,
        Action::SkipCollision => PreviewAction::SkipCollision,
    }
}

fn summary_view(mapping_id: MappingId, summary: &crate::PullSummary) -> SyncSummaryView {
    SyncSummaryView {
        mapping_id,
        terminal: match summary.terminal {
            SyncTerminal::Consistent => SyncTerminalView::Consistent,
            SyncTerminal::Pending => SyncTerminalView::Pending,
            SyncTerminal::Inconsistent => SyncTerminalView::Inconsistent,
        },
        pulled_files: summary.pulled_files,
        pulled_bytes: summary.pulled_bytes,
        resumed_files: summary.resumed_files,
        created_dirs: summary.created_dirs,
        retained_local: summary.retained_local,
        deleted_files: summary.deleted_files,
        deleted_dirs: summary.deleted_dirs,
        deleted_bytes: summary.deleted_bytes,
        archived_conflicts: summary.archived_conflicts,
        conflicts_resolved: summary.conflicts_resolved,
        pending: summary.pending,
        collisions: summary.collisions,
        verify_diff: summary.verify_diff,
    }
}

fn connection_view(
    session: &Session,
    info: &SessionInfo,
    trusted: bool,
    outbound: bool,
) -> ConnectionView {
    ConnectionView {
        peer: info.peer_device_id,
        name: info.peer_name.to_string(),
        address: session.remote_address(),
        trusted,
        outbound,
    }
}

fn new_device(info: &SessionInfo, now_ms: i64) -> NewDevice {
    NewDevice {
        device_id: info.peer_device_id,
        public_key: info.peer_public_key.clone(),
        display_name: info.peer_name.to_string(),
        trust_state: TrustState::Pending,
        now_ms,
    }
}

fn is_connection_closed(error: &EngineError) -> bool {
    matches!(
        error,
        EngineError::Transport(TransportError::Read { .. } | TransportError::ConnectionLost { .. })
    )
}

async fn reject_unauthorized(session: &Session, detail: &str) {
    close_with(session, FaultCode::Unauthorized, detail).await;
}

async fn close_with(session: &Session, code: FaultCode, detail: &str) {
    let _ = session
        .send_message(&Msg::Fault(Fault {
            code,
            detail: detail.chars().take(256).collect(),
        }))
        .await;
    let _ = session
        .send_message(&Msg::Bye(Bye {
            reason: ByeReason::SessionEnd,
        }))
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(1), session.recv_message()).await;
    session.close();
}

async fn finish_session(session: &Session) {
    if session
        .send_message(&Msg::Bye(Bye {
            reason: ByeReason::SessionEnd,
        }))
        .await
        .is_ok()
    {
        let _ = tokio::time::timeout(Duration::from_secs(2), session.recv_message()).await;
    }
    session.close();
}

fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}
