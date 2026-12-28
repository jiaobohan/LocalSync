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
//! 会话双向：入站与出站两侧都会服务对端请求，任一端都可以发起预演 / 执行。
//! 第二条入站会话只回 `Busy` 后关闭。配对时同时拨号与接受入站，按设备 ID
//! 仲裁选同一条连接；自动重连由调用方触发（UI 可重试），宿主不内置无限退避循环。

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    future::Future,
    io::Read as _,
    net::SocketAddr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use localsync_diff::{CompareMode, ConflictChoice};
use localsync_discovery::Discovery;
use localsync_fs::{FileSink, ScanOptions, restore_available, scan, trash_exists};
use localsync_identity::Identity;
use localsync_pairing::{
    AttemptGate, EXPORTER_BYTES, EXPORTER_CONTEXT, EXPORTER_LABEL, GateState, ShortCode,
    derive_short_code,
};
use localsync_platform::{self as platform, IdentityStore};
use localsync_proto::{
    Bye, ByeReason, Capabilities, DeviceId, Digest, EntryKind, Fault, FaultCode,
    MAX_TRANSFER_FILES, ManifestEntry, MappingId, MappingsChanged, Msg, PairConfirm, PathBytes,
    PathKey, PeerName, PeerNameChanged, SyncMode, TransferAccepted, TransferFile, TransferFileDone,
    TransferFileStart, TransferId, TransferOffer, TransferRejected,
};
use localsync_store::{NewDevice, Store, SyncStatus, TrashEntry, TrustState};
use localsync_transport::{PeerEndpoint, Session, SessionInfo, Side, TransportError};
use tokio::sync::mpsc;

use crate::{
    Engine, EngineError, PreparedSync, PullProgress, PurgeSummary, Result, SyncTerminal,
    cancel::CancelToken, discovery_pump::DiscoveryPump, engine::ServeControl, generate_session_id,
    purge_all_trash, purge_trash_entries, restore_trash,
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
    /// 默认本机展示名；用户保存过 `device_name` 设置时以数据库为准。
    pub peer_name: PeerName,
    /// UDP 监听地址；`0.0.0.0:0` 表示任意端口。
    pub listen: SocketAddr,
    /// 是否启动 mDNS 广告与浏览。测试可关闭，只用 `ip:port`。
    pub discovery: bool,
    /// 入站配对请求在界面等待用户接受的时限；到期后回 `Fault(Aborted)` 并释放连接。
    pub pair_request_ttl: Duration,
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
    /// 主动拨号配对；入站配对始终开启，不需要额外的“等待”命令。
    Pair {
        /// 目标。
        target: HostTarget,
    },
    /// 回应短码确认（出站配对浮层，或界面上的入站配对请求）。
    PairRespond {
        /// 两端短码一致时为 `true`。
        accept: bool,
    },
    /// 修改本机展示名；落库并用于后续握手。
    SetDeviceName {
        /// 新名字（已按协议限制校验）。
        name: PeerName,
    },
    /// 保存界面语言偏好（`system` / `zh-CN` / `en`）；只落本机设置，不参与协议。
    SetUiLocale {
        /// 语言偏好值。
        locale: String,
    },
    /// 取消出站配对 / 拒绝待处理的入站配对请求。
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
    /// 添加本地目录到「我的目录」，可同时开启共享。
    AddDirectory {
        /// 本机目录。
        root: PathBuf,
        /// 展示名；空字符串表示使用默认名。
        name: String,
        /// 添加后是否立即开启共享。
        shared: bool,
    },
    /// 修改「我的目录」的本机路径与展示名。
    UpdateDirectory {
        /// 目录。
        directory_id: i64,
        /// 新的本机目录。
        root: PathBuf,
        /// 展示名；空字符串表示使用默认名。
        name: String,
    },
    /// 设置目录是否共享：关闭为暂停，保留映射身份。
    SetDirectoryShared {
        /// 目录。
        directory_id: i64,
        /// 是否共享。
        shared: bool,
    },
    /// 从「我的目录」移除记录；不删除磁盘文件。
    RemoveDirectory {
        /// 目录。
        directory_id: i64,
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
    /// 只读浏览对方共享目录：拉取对端清单，不要求本机已选择目录。
    BrowseMapping {
        /// 映射。
        mapping_id: MappingId,
    },
    /// 界面当前正在查看的设备详情；`None` 表示已离开详情页。
    ///
    /// 对端映射变化时只在详情可见时立即拉取，不在看时只置过期标记，
    /// 避免为不可见的列表变化触发源端全量扫描。
    SetDetailPeer {
        /// 可见的设备；`None` 表示离开详情。
        peer: Option<DeviceId>,
    },
    /// 为一条关系批量新增 / 取消忽略规则。规则只在本机生效，不进入清单。
    SetIgnore {
        /// 映射。
        mapping_id: MappingId,
        /// 相对共享目录根的路径（来自文件结构面板，可混合文件与目录）。
        paths: Vec<PathBuf>,
        /// `true` 新增规则，`false` 删除同键规则。
        ignored: bool,
    },
    /// 只读列举本机目录条目与共享排除规则，供「共享范围」选择器使用。
    BrowseShareScope {
        /// 本机目录。
        directory_id: i64,
    },
    /// 为本机目录批量新增 / 取消共享范围排除。规则随对外清单发布而生效。
    SetShareExclusions {
        /// 本机目录。
        directory_id: i64,
        /// 相对目录根的路径（可混合文件与目录）。
        paths: Vec<PathBuf>,
        /// `true` 设为不共享，`false` 恢复共享。
        excluded: bool,
    },
    /// 新增全局名称过滤：同步时忽略名称相同的文件 / 目录，对所有映射生效。
    AddNameFilter {
        /// 文件名（单个路径段）。
        name: String,
    },
    /// 删除全局名称过滤。
    RemoveNameFilter {
        /// 已存在的过滤名称（与 `NameFilters` 下发的一致）。
        name: String,
    },
    /// 预演：全扫 + 取清单 + 计划，零用户数据写入。
    SyncPreview {
        /// 映射。
        mapping_id: MappingId,
        /// 本次模式。
        mode: SyncMode,
        /// 本次判等口径：`Hash`（默认）或 `NameOnly`（界面「按名称比较」）。
        compare: CompareMode,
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
    /// 列出回收站；`None` 表示全部本机目录。
    TrashList {
        /// 映射过滤。
        mapping_id: Option<MappingId>,
    },
    /// 校验一组回收站条目当前是否可恢复；只检查传入的行，供界面按需加载。
    TrashClassify {
        /// 回收站行 ID。
        trash_ids: Vec<i64>,
    },
    /// 撤销一组回收站记录；单条失败不影响其余记录。
    TrashRestore {
        /// 回收站行 ID。
        trash_ids: Vec<i64>,
    },
    /// 彻底删除一组回收站记录（本机副本 + 索引）；单条失败不影响其余记录。
    TrashDelete {
        /// 回收站行 ID。
        trash_ids: Vec<i64>,
    },
    /// 清空回收站：彻底删除全部待恢复条目，或只清理一个本机目录。
    TrashEmpty {
        /// 本机目录 ID；`None` 表示全部目录。
        directory_id: Option<i64>,
    },
    /// 导出最近的会话日志（诊断用），结果通过 `LogsExported` 返回。
    ExportLogs,
    /// 保存或清除默认下载目录（`None` 清除）；仅本机设置，不参与协议。
    SetDownloadDir {
        /// 目录；`None` 或空路径表示清除。
        path: Option<PathBuf>,
    },
    /// 向当前会话对端发起临时直传（不依赖共享目录）。
    SendFiles {
        /// 本机待发送的文件路径。
        paths: Vec<PathBuf>,
    },
    /// 接受对端直传请求；`None` 使用本机默认下载目录，也未设置时由界面要求选择。
    AcceptTransfer {
        /// 本次保存目录；覆盖默认下载目录。
        directory: Option<PathBuf>,
    },
    /// 拒绝对端直传请求。
    RejectTransfer,
    /// 取消当前发送或接收中的直传。
    CancelTransfer,
    /// 清理应用数据：清空设备、目录、映射、缓存、回收站记录与设置；
    /// 保留本机设备身份，不删除目录内容。
    ClearAppData,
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

/// 一条忽略规则的用户面视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgnoredPathView {
    /// 相对共享目录根的路径（展示 / 回传命令）。
    pub path: PathBuf,
    /// 协议归一化键；界面用它判断子树与“上级已忽略”。
    pub path_key: PathKey,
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
    /// 本机生效的忽略规则（只影响本机计划，不跨设备同步）。
    pub ignored_paths: Vec<IgnoredPathView>,
}

/// 「我的目录」视图：一条本地目录及其共享 / 镜像状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryView {
    /// 目录 ID。
    pub directory_id: i64,
    /// 展示名；未共享时可能为空。
    pub name: String,
    /// 本机目录。
    pub root: PathBuf,
    /// 是否已发布共享（含暂停）。
    pub published: bool,
    /// 共享是否已暂停。
    pub paused: bool,
    /// 已配对设备数（当前策略下共享对全部设备可见）。
    pub peer_count: usize,
    /// 已物化的出向映射数。
    pub mapping_count: usize,
    /// 以本目录为目标的已接受镜像关系数。
    pub mirror_count: usize,
    /// 本目录待恢复的回收站条目数。
    pub pending_trash: usize,
    /// 本目录的共享范围排除规则数。
    pub excluded_count: usize,
}

/// 对方共享目录的一条清单条目（只读浏览）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFileView {
    /// 相对共享目录根的路径。
    pub path: PathBuf,
    /// 文件或目录。
    pub kind: EntryKind,
    /// 文件字节数；目录为 0。
    pub size: u64,
}

/// 对方共享目录的清单快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFilesView {
    /// 映射。
    pub mapping_id: MappingId,
    /// 条目；按路径排列，展示层的树形结构由边界层组织。
    pub entries: Vec<RemoteFileView>,
    /// 读取失败原因；成功时为 `None`。
    pub error: Option<String>,
}

/// 本机目录的一条条目（共享范围选择器）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareScopeEntryView {
    /// 相对目录根的路径。
    pub path: PathBuf,
    /// 文件或目录。
    pub kind: EntryKind,
    /// 文件字节数；目录为 0。
    pub size: u64,
}

/// 本机目录的共享范围视图：目录树与当前排除规则。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareScopeView {
    /// 本机目录。
    pub directory_id: i64,
    /// 条目；按路径排列，展示层的树形结构由边界层组织。
    pub entries: Vec<ShareScopeEntryView>,
    /// 当前共享排除规则。
    pub rules: Vec<IgnoredPathView>,
    /// 读取失败 / 不完整原因；可读取条目仍可能返回。
    pub error: Option<String>,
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
    /// 本次判等口径（`Hash` 默认；`NameOnly` 为「按名称比较」）。
    pub compare: CompareMode,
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
    /// 执行期用户取消：已写入项保留，未做一致性校验。
    Cancelled,
}

/// 一次同步的汇总。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSummaryView {
    /// 映射。
    pub mapping_id: MappingId,
    /// 终局。
    pub terminal: SyncTerminalView,
    /// 本次判等口径；`NameOnly` 表示结论未校验内容。
    pub compare: CompareMode,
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

/// 回收站条目的可恢复状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TrashStateView {
    /// 尚未校验（界面按需请求 `TrashClassify`）。
    #[default]
    Unknown,
    /// 副本存在且原路径空闲。
    Restorable,
    /// 副本存在但原路径已被占用。
    TargetOccupied,
    /// 副本已不在回收站内。
    Missing,
    /// 已超过保留期，等待清理。
    Expired,
}

impl TrashStateView {
    /// 当前是否可恢复。
    #[must_use]
    pub const fn is_restorable(self) -> bool {
        matches!(self, Self::Restorable)
    }
}

/// 一条回收站条目的校验结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrashStateEntryView {
    /// 行 ID。
    pub trash_id: i64,
    /// 状态。
    pub state: TrashStateView,
}

/// 回收站条目视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashView {
    /// 行 ID。
    pub trash_id: i64,
    /// 产生该条目的映射；目录未物化映射时为 `None`。
    pub mapping_id: Option<MappingId>,
    /// 所属本机目录。
    pub directory_id: i64,
    /// 目录展示名。
    pub directory_name: String,
    /// 本机目录根；路径损坏时为 `None`。
    pub directory_root: Option<PathBuf>,
    /// 原位置的归一化键（界面搜索用，不展示）。
    pub path_key: PathKey,
    /// 原位置。
    pub original: PathBuf,
    /// 文件 / 目录。
    pub kind: EntryKind,
    /// 大小。
    pub size: u64,
    /// 删除时间（Unix 毫秒）。
    pub deleted_at: i64,
    /// 过期时间（Unix 毫秒）。
    pub expires_at: i64,
    /// 可恢复状态；列表阶段为 `Unknown`，按需校验。
    pub state: TrashStateView,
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
    /// 本端是否主动拨号。`false` 表示对端发起；仅用于展示方向，
    /// 两种方向都可发起同步。
    /// 本地映射管理命令在两种方向下都会处理。
    pub outbound: bool,
    /// 对端协商后是否支持临时直传（`FILE_TRANSFER`）。
    pub file_transfer: bool,
}

/// 私钥保护方式（用户面 DTO）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyProtectionView {
    /// Windows DPAPI。
    Dpapi,
    /// Linux Secret Service。
    SecretService,
    /// Android Keystore。
    Keystore,
    /// 仅文件权限。
    FilePermissions,
}

/// 直传清单中的一个文件（用户面 DTO）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferFileView {
    /// 文件名（展示用；实际落盘名由接收端防覆盖规则决定）。
    pub name: String,
    /// 文件大小。
    pub size: u64,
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
        /// 本机展示名（已设置过则取保存值，否则取默认值）。
        peer_name: PeerName,
    },
    /// 本机展示名已更新；后续握手向对端广播新名字。
    DeviceName(PeerName),
    /// 界面语言偏好；启动时下发保存值，保存后回发新值，清理应用数据后为 `None`。
    UiLocale {
        /// 保存的语言偏好；`None` 表示跟随系统。
        locale: Option<String>,
    },
    /// 默认下载目录；启动、保存与清理后下发，`None` 表示未设置。
    DownloadDir {
        /// 目录；未设置时为 `None`。
        path: Option<PathBuf>,
    },
    /// 收到对端直传请求，等待用户接受或拒绝。
    TransferOffered {
        /// 直传标识。
        transfer_id: TransferId,
        /// 待接收文件清单。
        files: Vec<TransferFileView>,
        /// 默认下载目录（未设置时为 `None`）。
        default_dir: Option<PathBuf>,
        /// 默认下载目录当前不可用时的说明；界面应提示重新选择位置。
        default_error: Option<String>,
    },
    /// 直传进度（允许合并）。
    TransferProgress {
        /// 直传标识。
        transfer_id: TransferId,
        /// 是否本端发送；`false` 表示本端接收。
        outgoing: bool,
        /// 当前文件名。
        name: String,
        /// 当前文件序号（0 起）。
        file_index: usize,
        /// 本次文件总数。
        files_total: usize,
        /// 当前文件已传字节。
        received: u64,
        /// 当前文件总字节。
        file_total: u64,
        /// 本次已完成字节。
        bytes_done: u64,
        /// 本次总字节。
        bytes_total: u64,
    },
    /// 直传结束（成功、拒绝、取消或失败）。
    TransferFinished {
        /// 直传标识。
        transfer_id: TransferId,
        /// 是否本端发送。
        outgoing: bool,
        /// 是否被拒绝 / 取消。
        cancelled: bool,
        /// 接收端保存目录（仅本端接收成功时有值）。
        directory: Option<PathBuf>,
        /// 成功文件数。
        files: usize,
        /// 成功字节数。
        bytes: u64,
        /// 失败或拒绝原因；成功为 `None`。
        detail: Option<String>,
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
    /// 配对短码：本机主动发起配对时到达，两端显示一致后各自确认。
    PairCode {
        /// 对端。
        peer: DeviceId,
        /// 对端展示名。
        name: String,
        /// 6 位短码。
        code: String,
    },
    /// 未配对设备请求配对：界面只提示，不弹配对浮层；等待 `PairRespond`。
    PairRequest {
        /// 对端。
        peer: DeviceId,
        /// 对端展示名。
        name: String,
        /// 6 位短码；用户核对一致后接受。
        code: String,
    },
    /// 待处理的入站配对请求结束（拒绝 / 超时 / 对端取消）。
    PairRequestClosed {
        /// 对端。
        peer: DeviceId,
        /// 说明。
        detail: String,
    },
    /// 配对成功。
    Paired {
        /// 对端。
        peer: DeviceId,
        /// 对端展示名。
        name: String,
        /// 本机是否是所选配对连接的 QUIC client（主动拨号方）。
        /// 双方同时发起时只有 client 一侧自动建立会话，避免双向重复连接。
        initiator: bool,
    },
    /// 配对失败 / 取消。
    PairFailed {
        /// 说明。
        detail: String,
    },
    /// 映射列表变化。
    Mappings(Vec<MappingView>),
    /// 「我的目录」变化；不依赖任何设备或连接。
    Directories(Vec<DirectoryView>),
    /// 本机全局名称过滤列表变化；只影响本机同步计划与校验。
    NameFilters(Vec<String>),
    /// 本机目录共享范围（目录树与排除规则）。
    ShareScope(ShareScopeView),
    /// 本机目录共享排除规则变化（保存命令返回）。
    ShareExclusions {
        /// 本机目录。
        directory_id: i64,
        /// 当前规则。
        rules: Vec<IgnoredPathView>,
    },
    /// 对方共享目录的只读清单；失败时 `entries` 为空并带 `error`。
    RemoteFiles(RemoteFilesView),
    /// 预演完成。
    Preview(SyncPreviewView),
    /// 同步进度（允许合并丢弃）。
    Progress(ProgressView),
    /// 同步结束。
    Finished(SyncSummaryView),
    /// 回收站列表。
    Trash {
        /// 待恢复条目总数（导航徽标；可能大于本次返回的条目）。
        pending: usize,
        /// 条目（全部本机目录）。
        entries: Vec<TrashView>,
    },
    /// 按需校验的回收站条目状态。
    TrashStates {
        /// 状态。
        states: Vec<TrashStateEntryView>,
    },
    /// 待恢复条目总数（导航徽标）。
    TrashCounts {
        /// 条数。
        pending: usize,
    },
    /// 一次批量恢复的结果。
    TrashRestored {
        /// 成功恢复数。
        restored: usize,
        /// 失败数。
        failed: usize,
        /// 首个失败原因。
        detail: Option<String>,
    },
    /// 一次彻底删除的结果。
    TrashDeleted {
        /// 成功删除数。
        deleted: usize,
        /// 失败数。
        failed: usize,
        /// 首个失败原因。
        detail: Option<String>,
    },
    /// 会话日志已导出到指定文件。
    LogsExported {
        /// 文件路径（用户可直接取走）。
        path: PathBuf,
    },
    /// 错误。
    Error {
        /// 说明。
        detail: String,
    },
    /// 应用数据已清理；设备身份与目录内容保持不变。
    AppDataCleared {
        /// 恢复后的默认本机展示名。
        peer_name: PeerName,
        /// 未能删除的回收站副本数。
        trash_failed: usize,
        /// 第一个回收站副本清理失败原因。
        trash_error: Option<String>,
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
                let (engine, identity, key_protection, saved_name) =
                    match Host::prepare(&config.data_dir) {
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
                        saved_name,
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
    PendingMessage(Option<std::result::Result<Msg, TransportError>>),
    PairClosed(Option<u64>),
    PairTimeout,
}

/// 待用户处理的入站配对请求。连接保持打开，但不阻塞宿主主循环。
struct PendingPair {
    /// 请求序号：忽略旧请求已经过期的连接关闭通知。
    id: u64,
    session: Session,
    info: SessionInfo,
    code: ShortCode,
    /// 对端可能先于本机用户接受而发送 `PairConfirm`：先存下派生值。
    peer_confirm: Option<Digest>,
    deadline: Instant,
}

/// 已收到但尚未由用户决定的入站直传请求。
#[derive(Debug, Clone)]
struct PendingIncomingTransfer {
    transfer_id: TransferId,
    files: Vec<TransferFile>,
}

/// 出站配对等待本机确认的时限；对端入站请求的 TTL 通常更短，会先以 `Fault` 结束。
const PAIR_DECISION_TIMEOUT: Duration = Duration::from_secs(120);
/// 发送 `PairConfirm` 后等待对端确认的时限。
const PAIR_CONFIRM_TIMEOUT: Duration = Duration::from_secs(120);
/// 出站配对建连 / 握手的时限，避免双方同时点配对时长时间互等。
const PAIR_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 普通连接的拨号 + 握手时限。对端离线时 QUIC 只会在空闲上限（60 s）报超时，
/// 界面就会长时间停在「正在连接」；局域网内 8 秒无回应已足够判定对端不在线。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// 连接超时的用户面说明：对端离线是最常见的原因，需要给出可操作结论。
const CONNECT_TIMEOUT_DETAIL: &str = "连接超时：对端无响应，设备可能已离线";
/// 只拿到冗余连接时，等待另一条（规范方向）连接的竞争窗口。
const PAIR_RACE_WINDOW: Duration = Duration::from_millis(500);
/// 共享 / 映射变更通知的去抖窗口：连续编辑只合并成一次对端拉取。
const LISTING_NOTICE_DEBOUNCE: Duration = Duration::from_millis(300);
/// 竞争窗口到期、本机出站仍在拨号时的一次短宽限；避免为一条不会被接受的
/// 出站连接等满 10 秒，同时给即将到达的拨号结果留出调度时间。
const PAIR_DIAL_GRACE: Duration = Duration::from_millis(300);
/// 执行期用户取消写入 `sync_log.abort_reason` 的固定文案（`doc/StateMachine.md`）。
const SYNC_CANCELLED_REASON: &str = "用户取消";

/// 发现期 Android 网络准备的启动失败回滚。
struct DiscoveryNetworkGuard {
    active: bool,
}

impl DiscoveryNetworkGuard {
    fn begin() -> Self {
        localsync_platform::network::begin_discovery();
        Self { active: true }
    }

    fn disarm(mut self) {
        self.active = false;
    }
}

impl Drop for DiscoveryNetworkGuard {
    fn drop(&mut self) {
        if self.active {
            localsync_platform::network::end_discovery();
        }
    }
}

/// 入站接受 / 握手 future。
///
/// 传输层要把 `Incoming` 握完才返回 `Session`；在 `tokio::select!` 里直接
/// `endpoint.accept()` 时，其它分支一旦先就绪就会丢弃这个正在握手的 future，
/// quinn 随之以握手被中止关闭连接。把 future 固定在循环外跨轮复用，取消某个
/// 分支只取消外层等待，不会中断已开始的握手。
struct IncomingAccept {
    endpoint: Arc<PeerEndpoint>,
    future: Pin<Box<dyn Future<Output = std::result::Result<Session, TransportError>> + Send>>,
}

impl IncomingAccept {
    fn new(endpoint: Arc<PeerEndpoint>) -> Self {
        let future = boxed_accept(Arc::clone(&endpoint));
        Self { endpoint, future }
    }

    async fn next(&mut self) -> std::result::Result<Session, TransportError> {
        let result = self.future.as_mut().await;
        self.future = boxed_accept(Arc::clone(&self.endpoint));
        result
    }
}

fn boxed_accept(
    endpoint: Arc<PeerEndpoint>,
) -> Pin<Box<dyn Future<Output = std::result::Result<Session, TransportError>> + Send>> {
    Box::pin(async move { endpoint.accept().await })
}

struct Host {
    endpoint: Arc<PeerEndpoint>,
    /// 跨阶段复用的入站接受 future：入站握手不会被任意循环里的其它唤醒取消。
    incoming: IncomingAccept,
    device_id: DeviceId,
    listen: SocketAddr,
    data_dir: PathBuf,
    /// `HostConfig.peer_name`：清理应用数据后恢复的默认设备名。
    default_peer_name: PeerName,
    /// mDNS 由常驻泵消费：宿主忙时也不会积压到 mdns-sd 的 10 槽通道。
    discovery: Option<DiscoveryPump>,
    engine: Engine,
    events: mpsc::UnboundedSender<HostEvent>,
    commands: mpsc::UnboundedReceiver<HostCommand>,
    gate: AttemptGate,
    prepared: Option<PreparedSync>,
    /// 界面当前正在查看的设备详情；对端列表变化时决定是否立即拉取。
    detail_peer: Option<DeviceId>,
    /// 本条会话协商出的能力位；会话结束后回到空集。
    session_caps: Capabilities,
    /// 待发送的 `MappingsChanged` 最早发送时间（去抖）。
    listing_notice_at: Option<Instant>,
    /// 进入详情时的一次性补拉（对端不支持通知时兜底）。
    refresh_requested: bool,
    pair_request_ttl: Duration,
    /// 本机改名前待通知当前会话 / 待处理请求对端的新名字。
    pending_name_notice: Option<PeerName>,
    pending_pair: Option<PendingPair>,
    /// 本机主动配对期间到达的其他设备入站连接；配对结束后再登记为待处理请求。
    deferred_pair: Option<(Session, SessionInfo)>,
    next_pending_id: u64,
    pair_closed_tx: mpsc::UnboundedSender<u64>,
    pair_closed_rx: mpsc::UnboundedReceiver<u64>,
    /// 等待引擎操作时到达的其他命令；操作结束后按原顺序处理。
    deferred: VecDeque<HostCommand>,
    /// 最近一次发出 `Connected` 的对端。空闲时收到 `Disconnect` 用它补发
    /// `Disconnected`，避免界面永久停在「正在断开」。
    last_peer: Option<DeviceId>,
    /// 已处理 `Shutdown` 命令；等发现泵停稳后再补发 `Shutdown` 事件。
    /// 命令可能在会话、对账或配对等待中被消费，集中到 `run` 收尾处理。
    announce_shutdown: bool,
    /// 会话 / 配对结束后需要执行一次应用数据清理。
    pending_clear: bool,
    /// 界面语言偏好（仅用于系统通知文案；不影响协议与会话数据）。
    ui_locale: Option<String>,
    /// 默认下载目录；`None` 表示每次接收时由用户选择。
    download_dir: Option<PathBuf>,
    /// 等待用户决定的入站直传请求。
    pending_transfer: Option<PendingIncomingTransfer>,
    stop: bool,
}

impl Host {
    /// 同步初始化：身份、Store、引擎。必须在 tokio 运行时之外调用
    /// （Linux Secret Service 可能阻塞等待用户解锁钥匙环）。
    ///
    /// 返回已保存的本机展示名（如果有）：它优先于 `HostConfig.peer_name` 的默认值。
    fn prepare(data_dir: &Path) -> Result<(Engine, Identity, KeyProtectionView, Option<PeerName>)> {
        std::fs::create_dir_all(data_dir)?;
        let mut identity_store = IdentityStore::new(data_dir);
        let identity = identity_store.load_or_create()?;
        let key_protection = protection_view(identity_store.protection());
        let mut store = Store::open(data_dir.join("localsync.db"))?;
        store.interrupt_in_progress(now_ms())?;
        // 库里的值可能被外部改坏：校验不过就忽略，回到默认名。
        let saved_name = store
            .device_name()?
            .and_then(|name| PeerName::new(name).ok());
        let engine = Engine::with_scanning(store, host_capabilities(), platform::path_style());
        Ok((engine, identity, key_protection, saved_name))
    }

    async fn start(
        config: HostConfig,
        engine: Engine,
        identity: Identity,
        key_protection: KeyProtectionView,
        saved_name: Option<PeerName>,
        commands: mpsc::UnboundedReceiver<HostCommand>,
        events: mpsc::UnboundedSender<HostEvent>,
    ) -> Result<Self> {
        let default_peer_name = config.peer_name.clone();
        let local_name = saved_name.unwrap_or(config.peer_name);
        // 先完成 Android 的 Wi-Fi 绑定与多播锁，再创建 QUIC / mDNS / 广播套接字，
        // 保证在热点无默认上网网络时这些套接字都使用该 Wi-Fi 网络；
        // 启动中途失败由 guard 释放，成功则交给发现泵停机时成对释放。
        let network_guard = config.discovery.then(DiscoveryNetworkGuard::begin);
        let endpoint = Arc::new(PeerEndpoint::bind(
            identity,
            local_name.clone(),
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
        if let Some(guard) = network_guard {
            guard.disarm();
        }
        let pair_request_ttl = config.pair_request_ttl;
        let (pair_closed_tx, pair_closed_rx) = mpsc::unbounded_channel();
        let incoming = IncomingAccept::new(Arc::clone(&endpoint));

        let ui_locale = engine.store().setting("ui_locale").ok().flatten();
        let download_dir = engine
            .store()
            .download_dir()
            .ok()
            .flatten()
            .and_then(|bytes| platform::root_from_bytes(&bytes).ok())
            .filter(|path| !path.as_os_str().is_empty());
        let mut host = Self {
            endpoint,
            incoming,
            device_id,
            listen,
            data_dir: config.data_dir,
            default_peer_name,
            discovery: None,
            engine,
            events,
            commands,
            gate: AttemptGate::default(),
            prepared: None,
            detail_peer: None,
            session_caps: Capabilities::NONE,
            listing_notice_at: None,
            refresh_requested: false,
            pair_request_ttl,
            pending_name_notice: None,
            pending_pair: None,
            deferred_pair: None,
            next_pending_id: 1,
            pair_closed_tx,
            pair_closed_rx,
            deferred: VecDeque::new(),
            last_peer: None,
            announce_shutdown: false,
            pending_clear: false,
            ui_locale,
            download_dir,
            pending_transfer: None,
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
            peer_name: local_name,
        });
        host.emit(HostEvent::UiLocale {
            locale: host.ui_locale.clone(),
        });
        host.emit_download_dir();
        host.emit_mappings();
        host.emit_trusted();
        host.emit_directories();
        host.emit_name_filters();
        if let Some(error) = ensure_error {
            host.error(&error);
        }
        // `Ready` 与启动时的列表已经发出，此时再启动发现泵，`Peers` 不会抢在
        // 就绪事件之前到达。也是从这里开始，发现事件不再依赖宿主是否空闲。
        if let Some(discovery) = discovery {
            host.discovery = Some(DiscoveryPump::start(discovery, host.events.clone()));
        }
        // 回收站徽标不依赖是否打开过页签；启动时只读一个计数。
        host.emit_trash_count();
        Ok(host)
    }

    async fn run(mut self) {
        loop {
            if self.stop {
                break;
            }
            if self.pending_clear {
                self.pending_clear = false;
                self.clear_app_data().await;
                continue;
            }
            let wake = if let Some(command) = self.deferred.pop_front() {
                Wake::Command(command)
            } else {
                let deadline = self.pending_deadline();
                let pending_session = self.pending_pair.as_ref().map(|pending| &pending.session);
                tokio::select! {
                    command = self.commands.recv() => match command {
                        Some(command) => Wake::Command(command),
                        None => break,
                    },
                    accepted = self.incoming.next() => Wake::Inbound(Box::new(accepted)),
                    message = async {
                        match pending_session {
                            Some(session) => Some(session.recv_message().await),
                            None => std::future::pending().await,
                        }
                    } => Wake::PendingMessage(message),
                    closed = self.pair_closed_rx.recv() => Wake::PairClosed(closed),
                    () = wait_until(deadline) => Wake::PairTimeout,
                }
            };
            match wake {
                Wake::Command(HostCommand::Shutdown) => {
                    self.stop = true;
                    self.announce_shutdown = true;
                }
                Wake::Command(command) => self.handle_idle_command(command).await,
                Wake::Inbound(result) => match *result {
                    Ok(session) => self.serve_session(session).await,
                    Err(TransportError::EndpointClosed) => break,
                    Err(error) => {
                        // 单条入站握手失败不应结束整个宿主；记录原因后继续监听。
                        self.error(&error);
                    }
                },
                Wake::PendingMessage(result) => self.handle_pending_pair_message(result).await,
                Wake::PairClosed(Some(id)) => self.pending_pair_closed(id),
                Wake::PairClosed(None) => {}
                Wake::PairTimeout => self.expire_pending_pair().await,
            }
        }
        if let Some(prepared) = self.prepared.take() {
            self.engine.cancel_sync(&prepared);
        }
        if let Some(pending) = self.pending_pair.take() {
            pending.session.close();
        }
        if let Some((session, _)) = self.deferred_pair.take() {
            session.close();
        }
        if let Some(pump) = self.discovery.take() {
            pump.shutdown().await;
        }
        // 发现泵停稳后再发 `Shutdown`，避免迟到的 `Peers` 落在它后面。
        if self.announce_shutdown {
            self.emit(HostEvent::Shutdown);
        }
    }

    async fn handle_idle_command(&mut self, command: HostCommand) {
        match command {
            HostCommand::Connect { target } => {
                self.connect_session(&target).await;
            }
            HostCommand::Pair { target } => {
                // 界面在命令之前可能已经把对方的入站连接登记成请求；同一目标的
                // 请求直接并入本次主动配对，不能取消掉对方正在使用的连接。
                let seeded = self.take_pending_for_target(&target);
                if seeded.is_none() {
                    self.cancel_pending_pair("已开始向其他设备发起配对").await;
                }
                self.run_pair(&target, seeded).await;
            }
            HostCommand::PairRespond { accept } => self.respond_pending_pair(accept).await,
            HostCommand::CancelPair => {
                if self.pending_pair.is_some() {
                    self.respond_pending_pair(false).await;
                }
            }
            // `run` 在分发前已处理 Shutdown；这里只剩空闲状态下的断开请求。
            HostCommand::Shutdown => {}
            HostCommand::Disconnect => {
                // 正常情况下 `Disconnected` 已由会话结束路径发出；这里再补一次
                // 终态，确保界面不会因为迟到 / 丢失的事件永远停在「正在断开」。
                if let Some(peer) = self.last_peer {
                    self.emit(HostEvent::Disconnected {
                        peer,
                        detail: "本机主动断开".to_owned(),
                    });
                } else {
                    self.error_detail("当前没有与对端的会话；请先连接");
                }
            }
            HostCommand::BrowseMapping { .. }
            | HostCommand::SendFiles { .. }
            | HostCommand::SyncPreview { .. }
            | HostCommand::SyncExecute { .. }
            | HostCommand::SyncCancel => {
                self.error_detail("当前没有与对端的会话；请先连接");
            }
            HostCommand::AcceptTransfer { .. }
            | HostCommand::RejectTransfer
            | HostCommand::CancelTransfer => {
                self.error_detail("当前没有待处理的文件传输请求");
            }
            HostCommand::SetDetailPeer { peer } => self.set_detail_peer(peer, None),
            HostCommand::ClearAppData => self.clear_app_data().await,
            other => {
                self.handle_local(other);
                self.flush_pending_name_notice().await;
            }
        }
    }

    fn pending_deadline(&self) -> Option<Instant> {
        self.pending_pair.as_ref().map(|pending| pending.deadline)
    }

    /// 清理已经过期的“对端关闭”通知；只有当前请求的序号才生效。
    fn pending_pair_closed(&mut self, id: u64) {
        let current = self
            .pending_pair
            .as_ref()
            .is_some_and(|pending| pending.id == id);
        if !current {
            return;
        }
        if let Some(pending) = self.pending_pair.take() {
            pending.session.close();
            self.emit(HostEvent::PairRequestClosed {
                peer: pending.info.peer_device_id,
                detail: "对端已取消或断开".to_owned(),
            });
        }
    }

    /// 待处理请求到期：给发起方回明确的 `Fault`，释放连接并计入失败限速。
    async fn expire_pending_pair(&mut self) {
        let Some(pending) = self.pending_pair.take() else {
            return;
        };
        let peer = pending.info.peer_device_id;
        close_with(&pending.session, FaultCode::Aborted, "配对请求已超时").await;
        pending.session.close();
        self.gate.record_failure(peer, Instant::now());
        self.emit(HostEvent::PairRequestClosed {
            peer,
            detail: "配对请求已超时".to_owned(),
        });
    }

    /// 取出与本次主动配对目标相同的待处理请求，交给 `run_pair` 继续使用。
    ///
    /// 如果界面先登记了对方的入站连接、随后才收到本机的 `Pair` 命令，直接
    /// 取消这条连接会让对方正在进行的配对失败；同一目标应合并为一次配对。
    fn take_pending_for_target(
        &mut self,
        target: &HostTarget,
    ) -> Option<(Session, SessionInfo, Option<Digest>)> {
        let pending = self.pending_pair.as_ref()?;
        if !target_matches(target, &pending.session, &pending.info) {
            return None;
        }
        let pending = self.pending_pair.take()?;
        self.emit(HostEvent::PairRequestClosed {
            peer: pending.info.peer_device_id,
            detail: "已开始配对".to_owned(),
        });
        Some((pending.session, pending.info, pending.peer_confirm))
    }

    /// 取消当前待处理请求（本机开始其他动作时调用）。
    async fn cancel_pending_pair(&mut self, detail: &str) {
        let Some(pending) = self.pending_pair.take() else {
            return;
        };
        let peer = pending.info.peer_device_id;
        // 本机主动开始其他动作不是对请求方的“配对失败”，用 Busy 以免推动对方进入冷却。
        close_with(&pending.session, FaultCode::Busy, detail).await;
        pending.session.close();
        self.emit(HostEvent::PairRequestClosed {
            peer,
            detail: detail.to_owned(),
        });
    }

    /// 清理应用数据：结束待处理配对 / 会话相关状态，按回收站清空规则移除副本，
    /// 再清空数据库、进程内缓存与设置，恢复默认设备名。目录内容与设备身份不动。
    async fn clear_app_data(&mut self) {
        if let Some(prepared) = self.prepared.take() {
            self.engine.cancel_sync(&prepared);
        }
        if let Some(pending) = self.pending_pair.take() {
            let peer = pending.info.peer_device_id;
            close_with(&pending.session, FaultCode::Aborted, "本机清理应用数据").await;
            pending.session.close();
            self.emit(HostEvent::PairRequestClosed {
                peer,
                detail: "应用数据已清理".to_owned(),
            });
        }
        if let Some((session, _)) = self.deferred_pair.take() {
            close_with(&session, FaultCode::Busy, "本机清理应用数据").await;
            session.close();
        }

        // 复用现有「清空回收站」路径：先删本机副本，成功后才删索引行。
        let (trash_failed, trash_error) = match purge_all_trash(self.engine.store_mut(), None) {
            Ok(summary) => (
                summary.failed,
                summary.first_error.as_ref().map(ToString::to_string),
            ),
            Err(error) => (1, Some(error.to_string())),
        };
        if let Err(error) = self.engine.clear_app_data() {
            self.error(&error);
            return;
        }

        self.gate = AttemptGate::default();
        self.detail_peer = None;
        self.session_caps = Capabilities::NONE;
        self.listing_notice_at = None;
        self.refresh_requested = false;
        self.pending_name_notice = None;
        self.last_peer = None;
        self.pending_clear = false;
        let name = self.default_peer_name.clone();
        self.endpoint.set_display_name(name.clone());
        self.emit(HostEvent::DeviceName(name.clone()));
        self.emit_trusted();
        self.emit_mappings();
        self.emit_directories();
        self.emit_name_filters();
        self.emit_trash(None);
        self.emit_trash_count();
        self.ui_locale = None;
        self.emit(HostEvent::UiLocale { locale: None });
        self.download_dir = None;
        self.pending_transfer = None;
        self.emit_download_dir();
        self.emit(HostEvent::AppDataCleared {
            peer_name: name,
            trash_failed,
            trash_error,
        });
    }

    /// 系统通知正文使用中文还是英文；跟随界面语言偏好，未设置时按系统语言。
    fn notification_in_chinese(&self) -> bool {
        match self.ui_locale.as_deref() {
            Some("zh-CN") => true,
            Some("en") => false,
            _ => localsync_platform::system_locale()
                .is_some_and(|tag| tag.to_ascii_lowercase().starts_with("zh")),
        }
    }

    /// 导出最近的会话日志：只读数据库，不触发同步也不改状态。
    fn export_logs(&mut self) {
        const EXPORT_LOG_LIMIT: u32 = 100;
        let records = match self.engine.store().recent_sync_logs(EXPORT_LOG_LIMIT) {
            Ok(records) => records,
            Err(error) => {
                self.error(&error);
                return;
            }
        };
        let mut text = String::new();
        text.push_str("LocalSync 会话日志\n");
        text.push_str(&format!("设备 ID：{}\n", self.device_id.to_hex()));
        text.push_str(&format!("导出条数：{}\n\n", records.len()));
        for record in &records {
            text.push_str(&format!(
                "log={} 映射={} 对端={} 模式={:?} 状态={:?}\n",
                record.log_id.get(),
                record.mapping_id.to_hex(),
                record
                    .peer_device_id
                    .iter()
                    .take(8)
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>(),
                record.mode,
                record.status
            ));
            text.push_str(&format!(
                "  开始={} 结束={} 拉取={}文件/{}字节 删除={} 冲突={} 待定={} 校验差={:?} 内容校验={}\n",
                record.started_at,
                record
                    .finished_at
                    .map_or_else(|| "未完成".to_owned(), |value| value.to_string()),
                record.pulled_files,
                record.pulled_bytes,
                record.deleted_items,
                record.conflicted_items,
                record.pending_items,
                record.verify_diff,
                record.content_verified
            ));
            if let Some(reason) = &record.abort_reason {
                text.push_str(&format!("  原因：{reason}\n"));
            }
        }
        let dir = platform::export::export_dir(&self.data_dir);
        let path = dir.join(format!("localsync-logs-{}.txt", self.engine.now_ms()));
        match std::fs::write(&path, text) {
            Ok(()) => self.emit(HostEvent::LogsExported { path }),
            Err(error) => {
                self.error_detail(&format!("导出日志失败：{}（{}）", error, path.display()))
            }
        }
    }

    fn handle_local(&mut self, command: HostCommand) {
        match command {
            HostCommand::ExportLogs => self.export_logs(),
            HostCommand::SetDownloadDir { path } => self.set_download_dir(path),
            HostCommand::SendFiles { .. }
            | HostCommand::AcceptTransfer { .. }
            | HostCommand::RejectTransfer
            | HostCommand::CancelTransfer => {}
            HostCommand::SetDeviceName { name } => {
                // 先落库再广播：写失败时端点保持旧名，界面拿到真实错误。
                let saved = self.engine.store_mut().set_device_name(name.as_str());
                match saved {
                    Ok(()) => {
                        self.endpoint.set_display_name(name.clone());
                        self.pending_name_notice = Some(name.clone());
                        self.emit(HostEvent::DeviceName(name));
                    }
                    Err(error) => self.error(&error),
                }
            }
            HostCommand::SetUiLocale { locale } => {
                let normalized = match locale.as_str() {
                    "zh-CN" => "zh-CN",
                    "en" => "en",
                    _ => "system",
                }
                .to_owned();
                match self
                    .engine
                    .store_mut()
                    .set_setting("ui_locale", &normalized)
                {
                    Ok(()) => {
                        self.ui_locale = Some(normalized.clone());
                        self.emit(HostEvent::UiLocale {
                            locale: Some(normalized),
                        });
                    }
                    Err(error) => self.error(&error),
                }
            }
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
            HostCommand::AddDirectory { root, name, shared } => match encode_root(&root) {
                Ok(encoded) => match self.engine.add_directory(encoded, name, shared) {
                    Ok(_) => self.emit_local_changes(),
                    Err(error) => self.error(&error),
                },
                Err(error) => self.error(&error),
            },
            HostCommand::UpdateDirectory {
                directory_id,
                root,
                name,
            } => match encode_root(&root) {
                Ok(encoded) => {
                    self.cancel_prepared_for_share(directory_id);
                    match self.engine.update_directory(directory_id, encoded, name) {
                        Ok(_) => self.emit_local_changes(),
                        Err(error) => self.error(&error),
                    }
                }
                Err(error) => self.error(&error),
            },
            HostCommand::SetDirectoryShared {
                directory_id,
                shared,
            } => {
                self.cancel_prepared_for_share(directory_id);
                match self.engine.set_directory_shared(directory_id, shared) {
                    Ok(()) => self.emit_local_changes(),
                    Err(error) => self.error(&error),
                }
            }
            HostCommand::RemoveDirectory { directory_id } => {
                self.cancel_prepared_for_share(directory_id);
                match self.engine.remove_directory(directory_id) {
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
            HostCommand::SetIgnore {
                mapping_id,
                paths,
                ignored,
            } => {
                // 忽略规则会改变计划；已预演的结果立即作废，方向租约也一起释放。
                if let Some(prepared) = self.prepared.take()
                    && prepared.mapping_id == mapping_id
                {
                    self.engine.cancel_sync(&prepared);
                }
                let mut first_error = None;
                let now = self.engine.now_ms();
                for path in &paths {
                    let result = (|| -> Result<()> {
                        let bytes = platform::encode_relative_path(path)?;
                        let key = bytes.key(platform::path_style());
                        if ignored {
                            let encoded = platform::encode_path(path)?;
                            self.engine
                                .add_ignore(mapping_id, key.as_bytes(), &encoded, now)?;
                        } else {
                            self.engine.remove_ignore(mapping_id, key.as_bytes())?;
                        }
                        Ok(())
                    })();
                    // 单条失败不影响其余路径；界面按已落库的规则刷新。
                    if let Err(error) = result
                        && first_error.is_none()
                    {
                        first_error = Some(error);
                    }
                }
                self.emit_mappings();
                if let Some(error) = first_error {
                    self.error(&error);
                }
            }
            HostCommand::BrowseShareScope { directory_id } => {
                let view = share_scope_view(&self.engine, directory_id);
                self.emit(HostEvent::ShareScope(view));
            }
            HostCommand::SetShareExclusions {
                directory_id,
                paths,
                excluded,
            } => {
                // 共享范围改变会改变对外清单；已预演的结果立即作废。
                self.cancel_prepared_for_directory(directory_id);
                let mut first_error = None;
                let now = self.engine.now_ms();
                for path in &paths {
                    let result = (|| -> Result<()> {
                        if path.as_os_str().is_empty() {
                            return Err(EngineError::Protocol("共享范围路径不能为空".to_owned()));
                        }
                        let bytes = platform::encode_relative_path(path)?;
                        let key = bytes.key(platform::path_style());
                        if excluded {
                            let encoded = platform::encode_path(path)?;
                            self.engine.add_share_exclusion(
                                directory_id,
                                key.as_bytes(),
                                &encoded,
                                now,
                            )?;
                        } else {
                            self.engine
                                .remove_share_exclusion(directory_id, key.as_bytes())?;
                        }
                        Ok(())
                    })();
                    if let Err(error) = result
                        && first_error.is_none()
                    {
                        first_error = Some(error);
                    }
                }
                self.emit_directories();
                let rules = share_exclusions_views(&self.engine, directory_id);
                self.emit(HostEvent::ShareExclusions {
                    directory_id,
                    rules,
                });
                if let Some(error) = first_error {
                    self.error(&error);
                }
            }
            HostCommand::AddNameFilter { name } => match self.engine.add_name_filter(&name) {
                Ok(_) => {
                    self.cancel_prepared_any();
                    self.emit_name_filters();
                }
                Err(error) => self.error(&error),
            },
            HostCommand::RemoveNameFilter { name } => match self.engine.remove_name_filter(&name) {
                Ok(_) => {
                    self.cancel_prepared_any();
                    self.emit_name_filters();
                }
                Err(error) => self.error(&error),
            },
            HostCommand::TrashList { mapping_id } => {
                // 进入回收站即清理已到期条目：沿用“先删文件、后删索引行”的规则。
                match self.engine.cleanup_expired_trash_all() {
                    Ok(_) => {}
                    Err(error) => self.error(&error),
                }
                self.emit_trash(mapping_id);
                self.emit_trash_count();
            }
            HostCommand::TrashClassify { trash_ids } => self.emit_trash_states(&trash_ids),
            HostCommand::TrashRestore { trash_ids } => {
                let now = self.engine.now_ms();
                let mut restored = 0;
                let mut failed = 0;
                let mut first_error = None;
                for trash_id in trash_ids {
                    match restore_trash(self.engine.store_mut(), trash_id, now) {
                        Ok(_) => restored += 1,
                        // 单条失败不影响其余条目；界面按已恢复的部分刷新。
                        Err(error) => {
                            failed += 1;
                            if first_error.is_none() {
                                first_error = Some(error.to_string());
                            }
                        }
                    }
                }
                self.emit_trash(None);
                self.emit_trash_count();
                self.emit(HostEvent::TrashRestored {
                    restored,
                    failed,
                    detail: first_error,
                });
            }
            HostCommand::TrashDelete { trash_ids } => {
                let summary = purge_trash_entries(self.engine.store_mut(), &trash_ids);
                self.finish_trash_delete(summary);
            }
            HostCommand::TrashEmpty { directory_id } => {
                match purge_all_trash(self.engine.store_mut(), directory_id) {
                    Ok(summary) => self.finish_trash_delete(summary),
                    Err(error) => self.error(&error),
                }
            }
            HostCommand::Shutdown
            | HostCommand::Connect { .. }
            | HostCommand::Disconnect
            | HostCommand::Pair { .. }
            | HostCommand::PairRespond { .. }
            | HostCommand::CancelPair
            | HostCommand::SetDetailPeer { .. }
            | HostCommand::BrowseMapping { .. }
            | HostCommand::SyncPreview { .. }
            | HostCommand::SyncExecute { .. }
            | HostCommand::SyncCancel
            | HostCommand::ClearAppData => {}
        }
    }

    /// 批量彻底删除结束：刷新列表与徽标，再回报结果。
    fn finish_trash_delete(&self, summary: PurgeSummary) {
        self.emit_trash(None);
        self.emit_trash_count();
        self.emit(HostEvent::TrashDeleted {
            deleted: summary.deleted,
            failed: summary.failed,
            detail: summary.first_error.as_ref().map(ToString::to_string),
        });
    }

    fn cancel_prepared_any(&mut self) {
        if let Some(prepared) = self.prepared.take() {
            self.engine.cancel_sync(&prepared);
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

    fn cancel_prepared_for_directory(&mut self, directory_id: i64) {
        let belongs = self.prepared.as_ref().is_some_and(|prepared| {
            self.engine
                .mapping(prepared.mapping_id)
                .ok()
                .flatten()
                .is_some_and(|record| record.local_directory_id == Some(directory_id))
        });
        if belongs && let Some(prepared) = self.prepared.take() {
            self.engine.cancel_sync(&prepared);
        }
    }

    // ------------------------------------------------------------------
    // 出站会话
    // ------------------------------------------------------------------

    async fn connect_session(&mut self, target: &HostTarget) {
        let Some(addr) = self.resolve_target(target) else {
            return;
        };
        // 拨号与握手共用一个时限：对端离线时 QUIC 要等满空闲上限（60 s）才报
        // 超时，界面会长时间停在「正在连接」。局域网内 8 秒无回应即可判定对端
        // 不在线；超时丢弃 `Connecting` 时 quinn 会中止这次连接尝试。
        let opened = tokio::time::timeout(CONNECT_TIMEOUT, async {
            let session = self.endpoint.dial(addr, None).await?;
            match session.establish(None).await {
                Ok(info) => Ok((session, info)),
                Err(error) => {
                    session.close();
                    Err(error)
                }
            }
        })
        .await;
        let (session, info) = match opened {
            Ok(Ok(opened)) => opened,
            Ok(Err(error)) => {
                self.error_detail(&connect_failure_detail(&error));
                return;
            }
            Err(_elapsed) => {
                self.error_detail(CONNECT_TIMEOUT_DETAIL);
                return;
            }
        };
        if !self.note_connection(&session, &info) {
            // 界面只会拨已配对设备（发现地址 / 上次地址）：走到这里通常是旧地址已
            // 被其他设备占用，或信任已被撤销，直接说“未配对”会误导。
            self.error_detail("连接的设备不是已配对的设备：请确认对端在线，或重新配对");
            reject_unauthorized(&session, "设备尚未配对：请先配对").await;
            return;
        }
        self.run_connected(session, info, true).await;
    }

    /// 一条已通过信任闸门的会话：发出 `Connected` 后，任何结束路径都必须
    /// 发一次 `Disconnected`，否则界面会停留在「已连接」。
    ///
    /// 会话方向只决定 QUIC 角色与界面展示，不限制谁能发起预演 / 执行；
    /// 控制流上的请求 / 响应按串行交换，同一时刻只有一个同步方向。
    async fn run_connected(&mut self, session: Session, info: SessionInfo, outbound: bool) {
        let peer = info.peer_device_id;
        self.last_peer = Some(peer);
        self.session_caps = info.capabilities;
        self.listing_notice_at = None;
        self.refresh_requested = false;
        self.emit(HostEvent::Connected(connection_view(
            &session, &info, true, outbound,
        )));
        // `note_connection` 已刷新最近连接时间 / 地址，同步给信任列表。
        self.emit_trusted();
        // 握手前若改过名（Hello 可能仍是旧值），补发一次改名事件。
        self.flush_name_notice(&session, info.capabilities).await;

        let detail = match self.reconcile(&session).await {
            ReconcileOutcome::Ready => {
                self.emit_mappings();
                self.session_loop(&session, &info).await
            }
            ReconcileOutcome::Failed(error) => {
                self.finish_connected_error(&session, &info, error).await
            }
            ReconcileOutcome::Stop(stop) => self.finish_stop(&session, stop).await,
        };
        session.close();
        self.session_caps = Capabilities::NONE;
        self.pending_transfer = None;
        self.listing_notice_at = None;
        self.refresh_requested = false;
        self.engine.clear_listing_flags();
        self.drain_engine_peer_name_update();
        if let Some(prepared) = self.prepared.take() {
            self.engine.cancel_sync(&prepared);
        }
        discard_stale_commands(&mut self.deferred);
        if let Some(detail) = detail {
            self.emit(HostEvent::Disconnected { peer, detail });
        }
    }

    /// 已信任会话收到 `PairConfirm`：对端清空数据后仍信任本机、本机已不信任对端时，
    /// 对端发起的连接会走到这里。本机已信任对端，校验短码后回 `PairConfirm` 补全
    /// 双向信任并按配对成功结束连接；界面收到 `Paired` 后自动重连进入正常会话。
    async fn finish_connected_error(
        &mut self,
        session: &Session,
        info: &SessionInfo,
        error: EngineError,
    ) -> Option<String> {
        if let EngineError::PeerPairConfirm { code_hash } = error {
            return match self
                .complete_trusted_re_pair(session, info, code_hash)
                .await
            {
                Ok(()) => Some("配对完成，正在重新连接".to_owned()),
                Err(detail) => {
                    self.error_detail(&detail);
                    Some(detail)
                }
            };
        }
        // 对端正常结束 / 连接断开不弹错误：它们已经由 Disconnected 表达。
        if !is_expected_session_end(&error) {
            self.error(&error);
        }
        Some(session_end_detail(&error))
    }

    /// 已信任侧回应重新配对：校验对端 `PairConfirm` 与本端派生短码，回确认并落库。
    async fn complete_trusted_re_pair(
        &mut self,
        session: &Session,
        info: &SessionInfo,
        peer_confirm: Digest,
    ) -> std::result::Result<(), String> {
        let peer = info.peer_device_id;
        let code = derive_session_code(session)?;
        let local_hash = code.to_digest();
        if peer_confirm != local_hash {
            let state = self.gate.record_failure(peer, Instant::now());
            let detail = mismatch_detail(state);
            reject_unauthorized(session, &detail).await;
            return Err(detail);
        }
        session
            .send_message(&Msg::PairConfirm(PairConfirm {
                code_hash: local_hash,
            }))
            .await
            .map_err(|error| format!("发送配对确认失败：{error}"))?;
        let addr = session.remote_address().to_string();
        let now = self.engine.now_ms();
        self.engine
            .store_mut()
            .pair_device(&new_device_named(info, &info.peer_name, now), &addr, now)
            .map_err(|error| format!("写入信任库失败：{error}"))?;
        self.gate.record_success(peer);
        if let Err(error) = self.engine.ensure_share_mappings() {
            self.error(&error);
        }
        self.emit(HostEvent::Paired {
            peer,
            name: info.peer_name.to_string(),
            initiator: session.local_side() == Side::Client,
        });
        self.emit_trusted();
        finish_session(session).await;
        self.emit_mappings();
        self.emit_directories();
        Ok(())
    }

    /// 对账期间仍响应断开：大目录扫描与等待对端列表可能耗时很久，不能让
    /// 命令通道里的「断开」排到对账结束之后。
    async fn reconcile(&mut self, session: &Session) -> ReconcileOutcome {
        let outcome = {
            let commands = &mut self.commands;
            let deferred = &mut self.deferred;
            await_urgent(self.engine.reconcile(session), commands, deferred).await
        };
        match outcome {
            Urgent::Done(Ok(_)) => ReconcileOutcome::Ready,
            Urgent::Done(Err(error)) => ReconcileOutcome::Failed(error),
            Urgent::Disconnect => ReconcileOutcome::Stop(SessionStop::Disconnect),
            Urgent::Shutdown => ReconcileOutcome::Stop(SessionStop::Shutdown),
            Urgent::Closed => ReconcileOutcome::Stop(SessionStop::Closed),
        }
    }

    async fn session_loop(&mut self, session: &Session, info: &SessionInfo) -> Option<String> {
        enum Wake {
            Command(Option<HostCommand>),
            Message(std::result::Result<Msg, TransportError>),
            PendingMessage(Option<std::result::Result<Msg, TransportError>>),
            Inbound(Box<std::result::Result<Session, TransportError>>),
            PairClosed(Option<u64>),
            PairTimeout,
            ListingNotice,
            ListingRefresh,
            ListingDeadline,
        }

        loop {
            self.drain_engine_peer_name_update();
            let listing_deadline = self.listing_notice_at;
            let pair_deadline = self.pending_deadline();
            let wake = if let Some(command) = self.deferred.pop_front() {
                Wake::Command(Some(command))
            } else if self.listing_notice_due() {
                Wake::ListingNotice
            } else if self.listing_refresh_due(session) {
                Wake::ListingRefresh
            } else {
                let pending_session = self.pending_pair.as_ref().map(|pending| &pending.session);
                tokio::select! {
                    command = self.commands.recv() => Wake::Command(command),
                    // 传输层由独立任务读控制流；这里取消 future 不会丢半条帧。
                    message = session.recv_message() => Wake::Message(message),
                    message = async {
                        match pending_session {
                            Some(pending) => Some(pending.recv_message().await),
                            None => std::future::pending().await,
                        }
                    } => Wake::PendingMessage(message),
                    accepted = self.incoming.next() => Wake::Inbound(Box::new(accepted)),
                    closed = self.pair_closed_rx.recv() => Wake::PairClosed(closed),
                    () = wait_until(pair_deadline) => Wake::PairTimeout,
                    () = wait_until(listing_deadline) => Wake::ListingDeadline,
                }
            };
            match wake {
                Wake::Command(None) => return Some("宿主已停止".to_owned()),
                Wake::ListingNotice => {
                    if let Some(stop) = self.send_listing_notice(session).await {
                        return self.finish_stop(session, stop).await;
                    }
                }
                Wake::ListingRefresh => {
                    if let Some(stop) = self.refresh_mappings(session).await {
                        return self.finish_stop(session, stop).await;
                    }
                }
                // 去抖到期只是唤醒：下一轮循环顶部会发通知或发现已无待发送项。
                Wake::ListingDeadline => {}
                Wake::Command(Some(HostCommand::Shutdown)) => {
                    return self.finish_stop(session, SessionStop::Shutdown).await;
                }
                Wake::Command(Some(HostCommand::Disconnect)) => {
                    // 主动断开方的文案要能和对端结束区分开（UI 会拼成「已断开：{detail}」）。
                    return self.finish_stop(session, SessionStop::Disconnect).await;
                }
                Wake::Command(Some(HostCommand::ClearAppData)) => {
                    return self.finish_stop(session, SessionStop::ClearAppData).await;
                }
                Wake::Command(Some(HostCommand::SetDetailPeer { peer })) => {
                    self.set_detail_peer(peer, Some(session));
                }
                Wake::Command(Some(HostCommand::BrowseMapping { mapping_id })) => {
                    if let Some(stop) = self.browse(session, mapping_id).await {
                        return self.finish_stop(session, stop).await;
                    }
                }
                Wake::Command(Some(HostCommand::SyncPreview {
                    mapping_id,
                    mode,
                    compare,
                })) => {
                    if self.pending_transfer.is_some() {
                        self.error_detail("请先接受或拒绝文件传输请求");
                    } else if let Some(stop) =
                        self.preview(session, mapping_id, mode, compare).await
                    {
                        return self.finish_stop(session, stop).await;
                    }
                }
                Wake::Command(Some(HostCommand::SyncExecute {
                    choices,
                    default_choice,
                })) => {
                    // 执行期间到达的断开 / 关闭命令由 `execute` 取消并回报。
                    if let Some(stop) = self.execute(session, choices, default_choice).await {
                        return self.finish_stop(session, stop).await;
                    }
                }
                Wake::Command(Some(HostCommand::SyncCancel)) => {
                    if let Some(prepared) = self.prepared.take() {
                        self.engine.cancel_sync(&prepared);
                    }
                }
                Wake::Command(Some(HostCommand::SendFiles { paths })) => {
                    if let Some(stop) = self.send_files(session, paths).await {
                        return self.finish_stop(session, stop).await;
                    }
                }
                Wake::Command(Some(HostCommand::AcceptTransfer { directory })) => {
                    if let Some(stop) = self.accept_transfer(session, directory).await {
                        return self.finish_stop(session, stop).await;
                    }
                }
                Wake::Command(Some(HostCommand::RejectTransfer)) => {
                    self.reject_transfer(session).await;
                }
                Wake::Command(Some(HostCommand::CancelTransfer)) => {}
                Wake::Command(Some(HostCommand::Connect { .. } | HostCommand::Pair { .. })) => {
                    self.error_detail("当前已有会话；请先断开");
                }
                Wake::Command(Some(HostCommand::PairRespond { accept })) => {
                    if self.pending_pair.is_some() {
                        self.respond_pending_pair(accept).await;
                    }
                }
                Wake::Command(Some(HostCommand::CancelPair)) => {
                    if self.pending_pair.is_some() {
                        self.respond_pending_pair(false).await;
                    }
                }
                Wake::Command(Some(command)) => {
                    self.handle_local(command);
                    self.note_listing_dirty();
                    let caps = self.session_caps;
                    self.flush_name_notice(session, caps).await;
                    self.flush_pending_name_notice().await;
                }
                Wake::Message(result) => {
                    if let Ok(Msg::PeerNameChanged(change)) = &result {
                        let name = change.device_name.clone();
                        self.apply_peer_name_update(session.peer_device_id(), name);
                        continue;
                    }
                    if let Ok(message) = &result
                        && matches!(
                            message,
                            Msg::TransferOffer(_)
                                | Msg::TransferAccepted(_)
                                | Msg::TransferRejected(_)
                                | Msg::TransferFileStart(_)
                                | Msg::TransferFileDone(_)
                                | Msg::TransferAbort(_)
                        )
                    {
                        self.handle_session_transfer_message(session, result).await;
                        continue;
                    }
                    let control = match result {
                        Ok(message) => {
                            let outcome = {
                                let commands = &mut self.commands;
                                let deferred = &mut self.deferred;
                                await_urgent(
                                    self.engine.serve_message(session, message),
                                    commands,
                                    deferred,
                                )
                                .await
                            };
                            match outcome {
                                Urgent::Done(result) => result,
                                Urgent::Disconnect => {
                                    return self
                                        .finish_stop(session, SessionStop::Disconnect)
                                        .await;
                                }
                                Urgent::Shutdown => {
                                    return self.finish_stop(session, SessionStop::Shutdown).await;
                                }
                                Urgent::Closed => {
                                    return self.finish_stop(session, SessionStop::Closed).await;
                                }
                            }
                        }
                        Err(error) => Err(error.into()),
                    };
                    match control {
                        Ok(ServeControl::Continue) => {}
                        Ok(ServeControl::Closed) => return Some("对端结束会话".to_owned()),
                        Err(error) if is_connection_closed(&error) => {
                            return Some("连接断开".to_owned());
                        }
                        Err(error) => {
                            return self.finish_connected_error(session, info, error).await;
                        }
                    }
                }
                Wake::Inbound(result) => match *result {
                    Ok(second) => self.handle_second_connection(second).await,
                    Err(TransportError::EndpointClosed) => {
                        return Some("端点已关闭".to_owned());
                    }
                    Err(error) => {
                        // 第二条入站连接握手失败不能打断当前会话。
                        self.error(&error);
                    }
                },
                Wake::PendingMessage(result) => self.handle_pending_pair_message(result).await,
                Wake::PairClosed(Some(id)) => self.pending_pair_closed(id),
                Wake::PairClosed(None) => {}
                Wake::PairTimeout => self.expire_pending_pair().await,
            }
        }
    }

    /// 结束会话并把命令结果映射成 `session_loop` 的返回文案。
    async fn finish_stop(&mut self, session: &Session, stop: SessionStop) -> Option<String> {
        finish_session(session).await;
        match stop {
            SessionStop::Disconnect => Some("本机主动断开".to_owned()),
            SessionStop::Shutdown => {
                self.announce_shutdown = true;
                self.stop = true;
                None
            }
            SessionStop::Closed => Some("宿主已停止".to_owned()),
            SessionStop::PeerEnded => Some("对端结束会话".to_owned()),
            SessionStop::ConnectionLost => Some("连接断开".to_owned()),
            SessionStop::ClearAppData => {
                self.pending_clear = true;
                Some("清理应用数据".to_owned())
            }
        }
    }

    /// 界面进入 / 离开设备详情。
    ///
    /// 进入详情时只有两种情况需要补拉：收到过对端变更事件（标记过期），
    /// 或对端不支持 `MAPPINGS_NOTIFY`（旧版本不会通知，靠进入详情兜底）。
    fn set_detail_peer(&mut self, peer: Option<DeviceId>, session: Option<&Session>) {
        self.detail_peer = peer;
        // 离开详情或换到另一台设备时，取消为上一台设备排队的补拉。
        self.refresh_requested = false;
        let (Some(peer), Some(session)) = (peer, session) else {
            return;
        };
        if session.peer_device_id() == peer
            && !self.session_caps.contains(Capabilities::MAPPINGS_NOTIFY)
        {
            self.refresh_requested = true;
        }
    }

    /// 去抖窗口已到：取走本端变更标记并告知对端。
    fn listing_notice_due(&self) -> bool {
        self.listing_notice_at
            .is_some_and(|at| Instant::now() >= at)
    }

    /// 是否需要在本轮循环刷新对端列表。
    fn listing_refresh_due(&self, session: &Session) -> bool {
        let peer = session.peer_device_id();
        self.refresh_requested
            || (self.engine.peer_listing_stale() && self.detail_peer == Some(peer))
    }

    /// 本端共享 / 映射变更后启动去抖计时；对端不支持通知时直接丢弃标记。
    fn note_listing_dirty(&mut self) {
        if !self.engine.listing_dirty() {
            return;
        }
        if !self.session_caps.contains(Capabilities::MAPPINGS_NOTIFY) {
            // 旧对端不会用这条事件：丢弃标记，等它下一次对账时自然看到。
            let _ = self.engine.take_listing_dirty();
            return;
        }
        self.listing_notice_at
            .get_or_insert_with(|| Instant::now() + LISTING_NOTICE_DEBOUNCE);
    }

    /// 发送 `MappingsChanged`；失败按连接结束处理。
    async fn send_listing_notice(&mut self, session: &Session) -> Option<SessionStop> {
        self.listing_notice_at = None;
        if !self.engine.take_listing_dirty() {
            return None;
        }
        if !self.session_caps.contains(Capabilities::MAPPINGS_NOTIFY) {
            return None;
        }
        let outcome = {
            let commands = &mut self.commands;
            let deferred = &mut self.deferred;
            await_urgent(
                session.send_message(&Msg::MappingsChanged(MappingsChanged)),
                commands,
                deferred,
            )
            .await
        };
        match outcome {
            Urgent::Done(Ok(())) => None,
            Urgent::Done(Err(error)) => {
                self.error(&error);
                Some(SessionStop::ConnectionLost)
            }
            Urgent::Disconnect => Some(SessionStop::Disconnect),
            Urgent::Shutdown => Some(SessionStop::Shutdown),
            Urgent::Closed => Some(SessionStop::Closed),
        }
    }

    /// 会话内重新拉取对端列表；失败只在非预期结束时中止会话。
    async fn refresh_mappings(&mut self, session: &Session) -> Option<SessionStop> {
        self.refresh_requested = false;
        let outcome = {
            let commands = &mut self.commands;
            let deferred = &mut self.deferred;
            await_urgent(self.engine.refresh_listing(session), commands, deferred).await
        };
        match outcome {
            Urgent::Done(Ok(_change)) => {
                self.emit_mappings();
                None
            }
            Urgent::Done(Err(error)) if is_expected_session_end(&error) => {
                Some(expected_end_stop(&error))
            }
            Urgent::Done(Err(error)) => {
                self.error(&error);
                None
            }
            Urgent::Disconnect => Some(SessionStop::Disconnect),
            Urgent::Shutdown => Some(SessionStop::Shutdown),
            Urgent::Closed => Some(SessionStop::Closed),
        }
    }

    async fn preview(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        mode: SyncMode,
        compare: CompareMode,
    ) -> Option<SessionStop> {
        if let Some(previous) = self.prepared.take() {
            self.engine.cancel_sync(&previous);
        }
        let outcome = {
            let commands = &mut self.commands;
            let deferred = &mut self.deferred;
            await_urgent(
                self.engine
                    .prepare_sync_with(session, mapping_id, mode, compare),
                commands,
                deferred,
            )
            .await
        };
        match outcome {
            Urgent::Done(Ok(prepared)) => {
                self.emit(HostEvent::Preview(preview_view(&prepared)));
                self.prepared = Some(prepared);
                None
            }
            Urgent::Done(Err(error)) if is_expected_session_end(&error) => {
                Some(expected_end_stop(&error))
            }
            Urgent::Done(Err(error)) => {
                self.error(&error);
                None
            }
            Urgent::Disconnect => {
                // `prepare_sync` 被中途丢弃时不会自己释放方向租约。
                self.engine.abort_prepare(mapping_id, mode);
                Some(SessionStop::Disconnect)
            }
            Urgent::Shutdown => {
                self.engine.abort_prepare(mapping_id, mode);
                Some(SessionStop::Shutdown)
            }
            Urgent::Closed => {
                self.engine.abort_prepare(mapping_id, mode);
                Some(SessionStop::Closed)
            }
        }
    }

    /// 只读浏览对方共享目录。失败时用专用事件回报，界面可以在目录卡片内
    /// 显示原因，不会把整个会话当成同步失败。
    async fn browse(&mut self, session: &Session, mapping_id: MappingId) -> Option<SessionStop> {
        let outcome = {
            let commands = &mut self.commands;
            let deferred = &mut self.deferred;
            await_urgent(
                self.engine.fetch_manifest_for_browse(session, mapping_id),
                commands,
                deferred,
            )
            .await
        };
        match outcome {
            Urgent::Done(Ok((_summary, entries))) => {
                self.emit(HostEvent::RemoteFiles(remote_files_view(
                    mapping_id, &entries,
                )));
                None
            }
            Urgent::Done(Err(error)) if is_expected_session_end(&error) => {
                Some(expected_end_stop(&error))
            }
            Urgent::Done(Err(error)) => {
                self.emit(HostEvent::RemoteFiles(RemoteFilesView {
                    mapping_id,
                    entries: Vec::new(),
                    error: Some(error.to_string()),
                }));
                None
            }
            Urgent::Disconnect => Some(SessionStop::Disconnect),
            Urgent::Shutdown => Some(SessionStop::Shutdown),
            Urgent::Closed => Some(SessionStop::Closed),
        }
    }

    /// 执行最近一次预演。返回 `Some(stop)` 表示执行期间收到了断开 / 关闭命令，
    /// 取消已经完成收尾，调用方按该终态结束会话。
    async fn execute(
        &mut self,
        session: &Session,
        choices: Vec<(PathKey, ConflictChoice)>,
        default_choice: Option<ConflictChoice>,
    ) -> Option<SessionStop> {
        let Some(prepared) = self.prepared.take() else {
            self.error_detail("没有可执行的预演结果；请先预演");
            return None;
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
                    return None;
                }
            },
            *session.peer_device_id().as_bytes(),
            mode,
            prepared.compare == CompareMode::Hash,
            now,
        ) {
            Ok(log_id) => log_id,
            Err(error) => {
                self.engine.cancel_sync(&prepared);
                self.error(&error);
                return None;
            }
        };

        // 同步期前台服务（Android）：只在会话期间存在，通知正文由进度节流更新。
        let syncing_text = if self.notification_in_chinese() {
            "正在同步…"
        } else {
            "Syncing…"
        };
        localsync_platform::foreground::start("LocalSync", syncing_text);

        let notification_zh = self.notification_in_chinese();
        let choices: HashMap<PathKey, ConflictChoice> = choices.into_iter().collect();
        let events = self.events.clone();
        let mut last_notified = std::time::Instant::now();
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
            // JNI 调用有成本，通知 1 s 一次即可。按字节算百分比：单文件同步时
            // 「文件序号」长期停在 0 / 1，百分比才是用户能看到的进展。
            // 通知只含控制信息，不出现文件名或路径。
            if last_notified.elapsed() >= std::time::Duration::from_secs(1) {
                let text = if update.bytes_total == 0 {
                    if notification_zh {
                        "正在同步…".to_owned()
                    } else {
                        "Syncing…".to_owned()
                    }
                } else {
                    let percent = update
                        .bytes_done
                        .saturating_mul(100)
                        .checked_div(update.bytes_total)
                        .unwrap_or(0);
                    if notification_zh {
                        format!("已传输 {percent}%")
                    } else {
                        format!("Transferred {percent}%")
                    }
                };
                localsync_platform::foreground::update("LocalSync", &text);
                last_notified = std::time::Instant::now();
            }
        };
        // 执行期间仍要轮询命令：否则取消 / 断开 / 关闭会排到整轮传输之后
        // （见 M7ai）。这类命令只置位取消令牌，future 自始至终不 drop——中途
        // 丢弃会泄漏同步方向租约，并让对端继续发送没人读取的文件流。
        let cancel = CancelToken::new();
        let wake_cancel = cancel.clone();
        let (result, stop) = {
            let future = self.engine.execute_sync_with_cancel(
                session,
                prepared,
                &choices,
                default_choice,
                Some(log_id),
                &cancel,
                &mut progress,
            );
            tokio::pin!(future);
            let mut shutdown = false;
            let mut disconnect = false;
            let result = loop {
                tokio::select! {
                    // 命令优先：已排队的取消不能先让引擎再推一轮。
                    biased;
                    command = self.commands.recv() => match command {
                        Some(HostCommand::SyncCancel) => wake_cancel.cancel(),
                        Some(HostCommand::Disconnect) => {
                            wake_cancel.cancel();
                            disconnect = true;
                        }
                        Some(HostCommand::Shutdown) => {
                            wake_cancel.cancel();
                            shutdown = true;
                        }
                        // 通道关闭 = 宿主句柄已丢弃，按关闭处理。
                        None => {
                            wake_cancel.cancel();
                            shutdown = true;
                        }
                        Some(other) => self.deferred.push_back(other),
                    },
                    result = &mut future => break result,
                }
            };
            // 关闭优先于断开：两者都在执行期到达时，必须让宿主真正退出，
            // 否则 `HostHandle::drop` 会卡在 join 上。
            let stop = if shutdown {
                Some(SessionStop::Shutdown)
            } else if disconnect {
                Some(SessionStop::Disconnect)
            } else {
                None
            };
            (result, stop)
        };

        match result {
            Ok(summary) => {
                let finished_at = self.engine.now_ms();
                // 取消不是失败：落 `Failed` + 可读原因（与 `doc/StateMachine.md`
                // 「用户取消 → Failed(Cancelled)」一致），但不走到 `Error` 事件。
                let cancelled = summary.terminal == SyncTerminal::Cancelled;
                let (status, reason) = match summary.terminal {
                    SyncTerminal::Consistent => (SyncStatus::Consistent, None),
                    SyncTerminal::Pending => (SyncStatus::Pending, None),
                    SyncTerminal::Inconsistent => (
                        SyncStatus::Failed,
                        Some(format!("一致性校验仍有 {} 项差异", summary.verify_diff)),
                    ),
                    SyncTerminal::Cancelled => {
                        (SyncStatus::Failed, Some(SYNC_CANCELLED_REASON.to_owned()))
                    }
                };
                // 取消没有进入校验，`verify_diff` 不能写成 0 冒充已核对。
                let verify_diff = (!cancelled).then_some(summary.verify_diff);
                let _ = self.engine.store_mut().finish_sync(
                    log_id,
                    status,
                    verify_diff,
                    reason.as_deref(),
                    finished_at,
                );
                self.emit(HostEvent::Finished(summary_view(mapping_id, &summary)));
                self.emit_mappings();
                // 取消 / 中途完成都可能已经产生回收站条目（覆盖 / 严格删除）。
                self.emit_trash_count();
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
                // 执行中途失败也可能已经产生回收站条目；徽标仍要反映真实数量。
                self.emit_trash_count();
            }
        }
        // 前台服务没有「同步失败也要留着」的场景：任何终局都随会话一起停。
        localsync_platform::foreground::stop();
        stop
    }

    // ------------------------------------------------------------------
    // 临时直传（不依赖共享目录）
    // ------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn emit_transfer_finished(
        &self,
        transfer_id: TransferId,
        outgoing: bool,
        cancelled: bool,
        directory: Option<PathBuf>,
        files: usize,
        bytes: u64,
        detail: Option<String>,
    ) {
        self.emit(HostEvent::TransferFinished {
            transfer_id,
            outgoing,
            cancelled,
            directory,
            files,
            bytes,
            detail,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_transfer_progress(
        &self,
        transfer_id: TransferId,
        outgoing: bool,
        name: &str,
        file_index: usize,
        files_total: usize,
        received: u64,
        file_total: u64,
        bytes_done: u64,
        bytes_total: u64,
    ) {
        self.emit(HostEvent::TransferProgress {
            transfer_id,
            outgoing,
            name: name.to_owned(),
            file_index,
            files_total,
            received,
            file_total,
            bytes_done,
            bytes_total,
        });
    }

    /// 会话空闲时收到直传相关消息：新请求进入待确认状态，其余意外消息忽略。
    async fn handle_session_transfer_message(
        &mut self,
        session: &Session,
        result: std::result::Result<Msg, TransportError>,
    ) {
        let Ok(message) = result else {
            return;
        };
        match message {
            Msg::TransferOffer(offer) => self.handle_incoming_offer(session, offer).await,
            Msg::TransferAccepted(_)
            | Msg::TransferRejected(_)
            | Msg::TransferFileStart(_)
            | Msg::TransferFileDone(_)
            | Msg::TransferAbort(_) => {
                // 没有进行中的直传：忽略迟到消息，不把它当成协议错误断开会话。
            }
            _ => {}
        }
    }

    async fn handle_incoming_offer(&mut self, session: &Session, offer: TransferOffer) {
        if !self.session_caps.contains(Capabilities::FILE_TRANSFER)
            || self.pending_transfer.is_some()
            || self.prepared.is_some()
        {
            let _ = crate::direct::reject_offer_busy(session, offer.transfer_id).await;
            return;
        }
        let default_dir = self.download_dir.clone();
        let default_error = match &default_dir {
            Some(dir) if !dir.is_dir() => Some("默认下载目录不可用，请重新选择保存位置".to_owned()),
            _ => None,
        };
        let views = offer
            .files
            .iter()
            .map(|file| TransferFileView {
                name: file.name.display_lossy(),
                size: file.size,
            })
            .collect();
        let transfer_id = offer.transfer_id;
        self.pending_transfer = Some(PendingIncomingTransfer {
            transfer_id,
            files: offer.files,
        });
        self.emit(HostEvent::TransferOffered {
            transfer_id,
            files: views,
            default_dir,
            default_error,
        });
    }

    /// 拒绝对端待确认的直传请求。
    async fn reject_transfer(&mut self, session: &Session) {
        let Some(pending) = self.pending_transfer.take() else {
            self.error_detail("当前没有待处理的文件传输请求");
            return;
        };
        let _ = session
            .send_message(&Msg::TransferRejected(TransferRejected {
                transfer_id: pending.transfer_id,
                detail: "用户拒绝接收".to_owned(),
            }))
            .await;
        self.emit_transfer_finished(pending.transfer_id, false, true, None, 0, 0, None);
    }

    /// 接受待确认的直传请求并逐个文件接收。
    async fn accept_transfer(
        &mut self,
        session: &Session,
        directory: Option<PathBuf>,
    ) -> Option<SessionStop> {
        let Some(pending) = self.pending_transfer.clone() else {
            self.error_detail("当前没有待处理的文件传输请求");
            return None;
        };
        let Some(target) = directory.or_else(|| self.download_dir.clone()) else {
            self.error_detail("未设置默认下载目录，请选择保存位置");
            return None;
        };
        let canonical = match crate::direct::ensure_download_dir(&target) {
            Ok(path) => path,
            Err(error) => {
                self.error(&error);
                return None;
            }
        };
        self.pending_transfer = None;
        self.run_incoming_transfer(session, pending, canonical)
            .await
    }

    /// 向对端发起直传：准备清单 → 等确认 → 逐文件发送 → 等确认。
    async fn send_files(&mut self, session: &Session, paths: Vec<PathBuf>) -> Option<SessionStop> {
        if !self.session_caps.contains(Capabilities::FILE_TRANSFER) {
            self.error_detail("对端版本不支持直接传输文件");
            return None;
        }
        if self.prepared.is_some() {
            self.error_detail("请先完成或取消当前预演");
            return None;
        }
        if self.pending_transfer.is_some() {
            self.error_detail("请先接受或拒绝文件传输请求");
            return None;
        }
        let prepared = match crate::direct::prepare_files(&paths) {
            Ok(files) => files,
            Err(error) => {
                self.error(&error);
                return None;
            }
        };
        let transfer_id = match generate_session_id() {
            Ok(id) => TransferId::from_bytes(*id.as_bytes()),
            Err(error) => {
                self.error(&error);
                return None;
            }
        };
        let files: Vec<TransferFile> = prepared.iter().map(|item| item.file.clone()).collect();
        let files_total = files.len();
        let bytes_total: u64 = files.iter().map(|file| file.size).sum();
        let offer = TransferOffer {
            transfer_id,
            files: files.clone(),
        };
        if let Err(error) = Msg::TransferOffer(offer.clone()).validate() {
            self.error(&error);
            return None;
        }
        if let Err(error) = session.send_message(&Msg::TransferOffer(offer)).await {
            self.error(&error);
            return Some(SessionStop::ConnectionLost);
        }

        let indices = loop {
            let wake = tokio::select! {
                command = self.commands.recv() => TransferWake::Command(command),
                message = session.recv_message() => TransferWake::Message(message),
            };
            match wake {
                TransferWake::Command(None) => return Some(SessionStop::Closed),
                TransferWake::Command(Some(command)) => match command {
                    HostCommand::CancelTransfer => {
                        let _ = crate::direct::send_abort(
                            session,
                            transfer_id,
                            FaultCode::Aborted,
                            "用户取消传输",
                        )
                        .await;
                        self.emit_transfer_finished(transfer_id, true, true, None, 0, 0, None);
                        return None;
                    }
                    HostCommand::Disconnect => {
                        let _ = crate::direct::send_abort(
                            session,
                            transfer_id,
                            FaultCode::Aborted,
                            "本机断开",
                        )
                        .await;
                        self.emit_transfer_finished(transfer_id, true, true, None, 0, 0, None);
                        return Some(SessionStop::Disconnect);
                    }
                    HostCommand::Shutdown => {
                        self.emit_transfer_finished(transfer_id, true, true, None, 0, 0, None);
                        return Some(SessionStop::Shutdown);
                    }
                    HostCommand::ClearAppData => {
                        self.emit_transfer_finished(transfer_id, true, true, None, 0, 0, None);
                        return Some(SessionStop::ClearAppData);
                    }
                    other => self.deferred.push_back(other),
                },
                TransferWake::Message(Err(error)) => {
                    self.error(&error);
                    self.emit_transfer_finished(
                        transfer_id,
                        true,
                        false,
                        None,
                        0,
                        0,
                        Some(error.to_string()),
                    );
                    return Some(SessionStop::ConnectionLost);
                }
                TransferWake::Message(Ok(message)) => match message {
                    Msg::TransferAccepted(accepted) => {
                        if accepted.transfer_id != transfer_id {
                            let _ = crate::direct::send_abort(
                                session,
                                accepted.transfer_id,
                                FaultCode::Aborted,
                                "未知的直传标识",
                            )
                            .await;
                            continue;
                        }
                        if accepted.indices.is_empty()
                            || accepted
                                .indices
                                .iter()
                                .any(|index| *index as usize >= files_total)
                        {
                            let _ = crate::direct::send_abort(
                                session,
                                transfer_id,
                                FaultCode::PathRejected,
                                "接受的文件下标无效",
                            )
                            .await;
                            self.emit_transfer_finished(
                                transfer_id,
                                true,
                                false,
                                None,
                                0,
                                0,
                                Some("对端返回了无效的接受清单".to_owned()),
                            );
                            return None;
                        }
                        break accepted.indices;
                    }
                    Msg::TransferRejected(rejected) if rejected.transfer_id == transfer_id => {
                        self.emit_transfer_finished(
                            transfer_id,
                            true,
                            true,
                            None,
                            0,
                            0,
                            Some(format!("对方拒绝接收：{}", rejected.detail)),
                        );
                        return None;
                    }
                    Msg::TransferAbort(abort) if abort.transfer_id == transfer_id => {
                        let detail = if abort.code == FaultCode::Aborted {
                            "传输已取消".to_owned()
                        } else {
                            format!("传输中止：{}", abort.detail)
                        };
                        self.emit_transfer_finished(
                            transfer_id,
                            true,
                            true,
                            None,
                            0,
                            0,
                            Some(detail),
                        );
                        return None;
                    }
                    Msg::TransferOffer(offer) => {
                        let _ = crate::direct::reject_offer_busy(session, offer.transfer_id).await;
                    }
                    Msg::TransferRejected(_)
                    | Msg::TransferFileStart(_)
                    | Msg::TransferFileDone(_)
                    | Msg::TransferAbort(_) => {}
                    other => match self.serve_transfer_aux(session, other).await {
                        Ok(None) => {}
                        Ok(Some(stop)) => {
                            self.emit_transfer_finished(transfer_id, true, true, None, 0, 0, None);
                            return Some(stop);
                        }
                        Err(error) => {
                            self.error(&error);
                            self.emit_transfer_finished(
                                transfer_id,
                                true,
                                false,
                                None,
                                0,
                                0,
                                Some(error.to_string()),
                            );
                            return Some(SessionStop::ConnectionLost);
                        }
                    },
                },
            }
        };

        let mut files_done = 0_usize;
        let mut bytes_done = 0_u64;
        for index in indices {
            let item = &prepared[index as usize];
            let name = item.file.name.display_lossy();
            let file_total = item.file.size;
            let stamp = match localsync_fs::file_stamp(&item.source) {
                Ok(stamp) => stamp,
                Err(error) => {
                    let detail = error.to_string();
                    let _ = crate::direct::send_abort(
                        session,
                        transfer_id,
                        FaultCode::Internal,
                        &detail,
                    )
                    .await;
                    self.emit_transfer_finished(
                        transfer_id,
                        true,
                        false,
                        None,
                        files_done,
                        bytes_done,
                        Some(detail),
                    );
                    return None;
                }
            };
            if stamp.size != item.file.size || stamp.mtime_ns != item.file.mtime_ns {
                let detail = format!("源文件在传输前发生变化：{}", item.source.display());
                let _ =
                    crate::direct::send_abort(session, transfer_id, FaultCode::Internal, &detail)
                        .await;
                self.emit_transfer_finished(
                    transfer_id,
                    true,
                    false,
                    None,
                    files_done,
                    bytes_done,
                    Some(detail),
                );
                return None;
            }
            let mut file = match File::open(&item.source) {
                Ok(file) => file,
                Err(error) => {
                    let detail = format!("打开源文件失败：{error}");
                    let _ = crate::direct::send_abort(
                        session,
                        transfer_id,
                        FaultCode::Internal,
                        &detail,
                    )
                    .await;
                    self.emit_transfer_finished(
                        transfer_id,
                        true,
                        false,
                        None,
                        files_done,
                        bytes_done,
                        Some(detail),
                    );
                    return None;
                }
            };
            let mut stream = match session.open_data_stream().await {
                Ok(stream) => stream,
                Err(error) => {
                    self.error(&error);
                    self.emit_transfer_finished(
                        transfer_id,
                        true,
                        false,
                        None,
                        files_done,
                        bytes_done,
                        Some(error.to_string()),
                    );
                    return Some(SessionStop::ConnectionLost);
                }
            };
            if let Err(error) = session
                .send_message(&Msg::TransferFileStart(TransferFileStart {
                    transfer_id,
                    index,
                }))
                .await
            {
                stream.reset();
                self.error(&error);
                self.emit_transfer_finished(
                    transfer_id,
                    true,
                    false,
                    None,
                    files_done,
                    bytes_done,
                    Some(error.to_string()),
                );
                return Some(SessionStop::ConnectionLost);
            }
            self.emit_transfer_progress(
                transfer_id,
                true,
                &name,
                files_done,
                files_total,
                0,
                file_total,
                bytes_done,
                bytes_total,
            );
            let mut sent = 0_u64;
            let mut buffer = vec![0_u8; localsync_proto::MAX_FILE_CHUNK_BYTES];
            let mut cancelled_stop: Option<SessionStop> = None;
            let mut cancelled = false;
            while sent < file_total {
                // 数据帧发送不做 select 取消：写到一半的帧不能被重试或丢弃。
                // 本地命令在每个帧边界处理（单帧 ≤1 MiB）。
                while let Ok(command) = self.commands.try_recv() {
                    match command {
                        HostCommand::CancelTransfer => {
                            stream.reset();
                            let _ = crate::direct::send_abort(
                                session,
                                transfer_id,
                                FaultCode::Aborted,
                                "用户取消传输",
                            )
                            .await;
                            self.emit_transfer_finished(
                                transfer_id,
                                true,
                                true,
                                None,
                                files_done,
                                bytes_done,
                                None,
                            );
                            return None;
                        }
                        HostCommand::Disconnect => {
                            stream.reset();
                            cancelled_stop = Some(SessionStop::Disconnect);
                            break;
                        }
                        HostCommand::Shutdown => {
                            stream.reset();
                            cancelled_stop = Some(SessionStop::Shutdown);
                            break;
                        }
                        HostCommand::ClearAppData => {
                            stream.reset();
                            cancelled_stop = Some(SessionStop::ClearAppData);
                            break;
                        }
                        other => self.deferred.push_back(other),
                    }
                }
                if cancelled_stop.is_some() {
                    break;
                }
                let want =
                    usize::try_from((file_total - sent).min(buffer.len() as u64)).unwrap_or(0);
                let read = match file.read(&mut buffer[..want]) {
                    Ok(0) => {
                        stream.reset();
                        let detail = "源文件在读取时提前结束".to_owned();
                        let _ = crate::direct::send_abort(
                            session,
                            transfer_id,
                            FaultCode::Internal,
                            &detail,
                        )
                        .await;
                        self.emit_transfer_finished(
                            transfer_id,
                            true,
                            false,
                            None,
                            files_done,
                            bytes_done,
                            Some(detail),
                        );
                        return None;
                    }
                    Ok(read) => read,
                    Err(error) => {
                        stream.reset();
                        let detail = format!("读取源文件失败：{error}");
                        let _ = crate::direct::send_abort(
                            session,
                            transfer_id,
                            FaultCode::Internal,
                            &detail,
                        )
                        .await;
                        self.emit_transfer_finished(
                            transfer_id,
                            true,
                            false,
                            None,
                            files_done,
                            bytes_done,
                            Some(detail),
                        );
                        return None;
                    }
                };
                match stream.send_frame(&buffer[..read]).await {
                    Ok(()) => {}
                    Err(error) => {
                        stream.reset();
                        if matches!(error, TransportError::StreamAborted) {
                            cancelled = true;
                            break;
                        }
                        self.error(&error);
                        self.emit_transfer_finished(
                            transfer_id,
                            true,
                            false,
                            None,
                            files_done,
                            bytes_done,
                            Some(error.to_string()),
                        );
                        return Some(SessionStop::ConnectionLost);
                    }
                }
                sent = sent.saturating_add(read as u64);
                self.emit_transfer_progress(
                    transfer_id,
                    true,
                    &name,
                    files_done,
                    files_total,
                    sent,
                    file_total,
                    bytes_done + sent,
                    bytes_total,
                );
            }
            if let Some(stop) = cancelled_stop {
                let _ =
                    crate::direct::send_abort(session, transfer_id, FaultCode::Aborted, "会话结束")
                        .await;
                self.emit_transfer_finished(
                    transfer_id,
                    true,
                    true,
                    None,
                    files_done,
                    bytes_done,
                    None,
                );
                return Some(stop);
            }
            if cancelled {
                // 对方重置了数据流：等待控制流上的 TransferAbort 结束本次直传。
                let detail = self.await_outgoing_abort(session, transfer_id).await;
                self.emit_transfer_finished(
                    transfer_id,
                    true,
                    true,
                    None,
                    files_done,
                    bytes_done,
                    detail,
                );
                return None;
            }
            stream.finish().ok();
            // 等接收端校验落盘确认（或中止）。
            let confirmed = loop {
                let wake = tokio::select! {
                    command = self.commands.recv() => TransferWake::Command(command),
                    message = session.recv_message() => TransferWake::Message(message),
                };
                match wake {
                    TransferWake::Command(None) => return Some(SessionStop::Closed),
                    TransferWake::Command(Some(command)) => match command {
                        HostCommand::CancelTransfer => {
                            let _ = crate::direct::send_abort(
                                session,
                                transfer_id,
                                FaultCode::Aborted,
                                "用户取消传输",
                            )
                            .await;
                            self.emit_transfer_finished(
                                transfer_id,
                                true,
                                true,
                                None,
                                files_done,
                                bytes_done,
                                None,
                            );
                            return None;
                        }
                        HostCommand::Disconnect => {
                            self.emit_transfer_finished(
                                transfer_id,
                                true,
                                true,
                                None,
                                files_done,
                                bytes_done,
                                None,
                            );
                            return Some(SessionStop::Disconnect);
                        }
                        HostCommand::Shutdown => {
                            self.emit_transfer_finished(
                                transfer_id,
                                true,
                                true,
                                None,
                                files_done,
                                bytes_done,
                                None,
                            );
                            return Some(SessionStop::Shutdown);
                        }
                        HostCommand::ClearAppData => {
                            self.emit_transfer_finished(
                                transfer_id,
                                true,
                                true,
                                None,
                                files_done,
                                bytes_done,
                                None,
                            );
                            return Some(SessionStop::ClearAppData);
                        }
                        other => self.deferred.push_back(other),
                    },
                    TransferWake::Message(Err(error)) => {
                        self.error(&error);
                        self.emit_transfer_finished(
                            transfer_id,
                            true,
                            false,
                            None,
                            files_done,
                            bytes_done,
                            Some(error.to_string()),
                        );
                        return Some(SessionStop::ConnectionLost);
                    }
                    TransferWake::Message(Ok(message)) => match message {
                        Msg::TransferFileDone(done)
                            if done.transfer_id == transfer_id && done.index == index =>
                        {
                            break true;
                        }
                        Msg::TransferAbort(abort) if abort.transfer_id == transfer_id => {
                            let detail = if abort.code == FaultCode::Aborted {
                                "传输已取消".to_owned()
                            } else {
                                format!("传输中止：{}", abort.detail)
                            };
                            self.emit_transfer_finished(
                                transfer_id,
                                true,
                                true,
                                None,
                                files_done,
                                bytes_done,
                                Some(detail),
                            );
                            return None;
                        }
                        Msg::TransferOffer(offer) => {
                            let _ =
                                crate::direct::reject_offer_busy(session, offer.transfer_id).await;
                        }
                        Msg::TransferAccepted(_)
                        | Msg::TransferRejected(_)
                        | Msg::TransferFileStart(_)
                        | Msg::TransferFileDone(_)
                        | Msg::TransferAbort(_) => {}
                        other => match self.serve_transfer_aux(session, other).await {
                            Ok(None) => {}
                            Ok(Some(stop)) => {
                                self.emit_transfer_finished(
                                    transfer_id,
                                    true,
                                    true,
                                    None,
                                    files_done,
                                    bytes_done,
                                    None,
                                );
                                return Some(stop);
                            }
                            Err(error) => {
                                self.error(&error);
                                self.emit_transfer_finished(
                                    transfer_id,
                                    true,
                                    false,
                                    None,
                                    files_done,
                                    bytes_done,
                                    Some(error.to_string()),
                                );
                                return Some(SessionStop::ConnectionLost);
                            }
                        },
                    },
                }
            };
            if !confirmed {
                break;
            }
            files_done += 1;
            bytes_done = bytes_done.saturating_add(file_total);
            self.emit_transfer_progress(
                transfer_id,
                true,
                &name,
                files_done.saturating_sub(1),
                files_total,
                file_total,
                file_total,
                bytes_done,
                bytes_total,
            );
        }
        self.emit_transfer_finished(transfer_id, true, false, None, files_done, bytes_done, None);
        None
    }

    /// 数据流被对端重置后，等待控制流上的 `TransferAbort`，返回可读原因。
    async fn await_outgoing_abort(
        &mut self,
        session: &Session,
        transfer_id: TransferId,
    ) -> Option<String> {
        let deadline = tokio::time::sleep(Duration::from_secs(3));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                () = &mut deadline => {
                    return Some("对端中止了传输".to_owned());
                }
                message = session.recv_message() => match message {
                    Ok(Msg::TransferAbort(abort)) if abort.transfer_id == transfer_id => {
                        return Some(if abort.code == FaultCode::Aborted {
                            "传输已取消".to_owned()
                        } else {
                            format!("传输中止：{}", abort.detail)
                        });
                    }
                    Ok(_) => {}
                    Err(_) => return Some("对端中止了传输".to_owned()),
                },
            }
        }
    }

    /// 处理直传等待期间到达的非直传控制消息；返回需要结束会话的原因。
    async fn serve_transfer_aux(
        &mut self,
        session: &Session,
        message: Msg,
    ) -> Result<Option<SessionStop>> {
        let outcome = {
            let commands = &mut self.commands;
            let deferred = &mut self.deferred;
            await_urgent(
                self.engine.serve_message(session, message),
                commands,
                deferred,
            )
            .await
        };
        self.drain_engine_peer_name_update();
        match outcome {
            Urgent::Done(Ok(ServeControl::Continue)) => Ok(None),
            Urgent::Done(Ok(ServeControl::Closed)) => Ok(Some(SessionStop::PeerEnded)),
            Urgent::Done(Err(error)) => Err(error),
            Urgent::Disconnect => Ok(Some(SessionStop::Disconnect)),
            Urgent::Shutdown => Ok(Some(SessionStop::Shutdown)),
            Urgent::Closed => Ok(Some(SessionStop::Closed)),
        }
    }

    /// 接收端主流程：已接受后逐文件接收、校验、原子落盘。
    async fn run_incoming_transfer(
        &mut self,
        session: &Session,
        pending: PendingIncomingTransfer,
        directory: PathBuf,
    ) -> Option<SessionStop> {
        let transfer_id = pending.transfer_id;
        let files_total = pending.files.len();
        let bytes_total: u64 = pending.files.iter().map(|file| file.size).sum();
        let names = match crate::direct::plan_destination_names(&directory, &pending.files) {
            Ok(names) => names,
            Err(error) => {
                let detail = error.to_string();
                let _ = session
                    .send_message(&Msg::TransferRejected(TransferRejected {
                        transfer_id,
                        detail: crate::engine::truncate_detail(&detail),
                    }))
                    .await;
                self.emit_transfer_finished(transfer_id, false, false, None, 0, 0, Some(detail));
                return None;
            }
        };
        if files_total > MAX_TRANSFER_FILES {
            return None;
        }
        let indices: Vec<u32> = (0..files_total)
            .filter_map(|index| u32::try_from(index).ok())
            .collect();
        if let Err(error) = session
            .send_message(&Msg::TransferAccepted(TransferAccepted {
                transfer_id,
                indices,
            }))
            .await
        {
            self.error(&error);
            return Some(SessionStop::ConnectionLost);
        }
        if let Some(first) = pending.files.first() {
            self.emit_transfer_progress(
                transfer_id,
                false,
                &first.name.display_lossy(),
                0,
                files_total,
                0,
                first.size,
                0,
                bytes_total,
            );
        }
        let mut files_done = 0_usize;
        let mut bytes_done = 0_u64;
        for (index, file) in pending.files.iter().enumerate() {
            let file_index_u32 = match u32::try_from(index) {
                Ok(value) => value,
                Err(_) => break,
            };
            let name = file.name.display_lossy();
            let file_total = file.size;
            // 等待发送端宣布开始该文件。
            let stream = loop {
                let wake = tokio::select! {
                    command = self.commands.recv() => TransferWake::Command(command),
                    message = session.recv_message() => TransferWake::Message(message),
                };
                match wake {
                    TransferWake::Command(None) => return Some(SessionStop::Closed),
                    TransferWake::Command(Some(command)) => match command {
                        HostCommand::CancelTransfer => {
                            let _ = crate::direct::send_abort(
                                session,
                                transfer_id,
                                FaultCode::Aborted,
                                "用户取消传输",
                            )
                            .await;
                            self.emit_transfer_finished(
                                transfer_id,
                                false,
                                true,
                                None,
                                files_done,
                                bytes_done,
                                None,
                            );
                            return None;
                        }
                        HostCommand::Disconnect => {
                            self.emit_transfer_finished(
                                transfer_id,
                                false,
                                true,
                                None,
                                files_done,
                                bytes_done,
                                None,
                            );
                            return Some(SessionStop::Disconnect);
                        }
                        HostCommand::Shutdown => {
                            self.emit_transfer_finished(
                                transfer_id,
                                false,
                                true,
                                None,
                                files_done,
                                bytes_done,
                                None,
                            );
                            return Some(SessionStop::Shutdown);
                        }
                        HostCommand::ClearAppData => {
                            self.emit_transfer_finished(
                                transfer_id,
                                false,
                                true,
                                None,
                                files_done,
                                bytes_done,
                                None,
                            );
                            return Some(SessionStop::ClearAppData);
                        }
                        other => self.deferred.push_back(other),
                    },
                    TransferWake::Message(Err(error)) => {
                        self.error(&error);
                        self.emit_transfer_finished(
                            transfer_id,
                            false,
                            false,
                            None,
                            files_done,
                            bytes_done,
                            Some(error.to_string()),
                        );
                        return Some(SessionStop::ConnectionLost);
                    }
                    TransferWake::Message(Ok(message)) => match message {
                        Msg::TransferFileStart(start)
                            if start.transfer_id == transfer_id
                                && start.index == file_index_u32 =>
                        {
                            match session.accept_data_stream().await {
                                Ok(stream) => break stream,
                                Err(error) => {
                                    self.error(&error);
                                    self.emit_transfer_finished(
                                        transfer_id,
                                        false,
                                        false,
                                        None,
                                        files_done,
                                        bytes_done,
                                        Some(error.to_string()),
                                    );
                                    return Some(SessionStop::ConnectionLost);
                                }
                            }
                        }
                        Msg::TransferAbort(abort) if abort.transfer_id == transfer_id => {
                            let detail = if abort.code == FaultCode::Aborted {
                                "传输已取消".to_owned()
                            } else {
                                format!("传输中止：{}", abort.detail)
                            };
                            self.emit_transfer_finished(
                                transfer_id,
                                false,
                                true,
                                None,
                                files_done,
                                bytes_done,
                                Some(detail),
                            );
                            return None;
                        }
                        Msg::TransferOffer(offer) => {
                            let _ =
                                crate::direct::reject_offer_busy(session, offer.transfer_id).await;
                        }
                        Msg::TransferAccepted(_)
                        | Msg::TransferRejected(_)
                        | Msg::TransferFileStart(_)
                        | Msg::TransferFileDone(_)
                        | Msg::TransferAbort(_) => {}
                        other => match self.serve_transfer_aux(session, other).await {
                            Ok(None) => {}
                            Ok(Some(stop)) => {
                                self.emit_transfer_finished(
                                    transfer_id,
                                    false,
                                    true,
                                    None,
                                    files_done,
                                    bytes_done,
                                    None,
                                );
                                return Some(stop);
                            }
                            Err(error) => {
                                self.error(&error);
                                self.emit_transfer_finished(
                                    transfer_id,
                                    false,
                                    false,
                                    None,
                                    files_done,
                                    bytes_done,
                                    Some(error.to_string()),
                                );
                                return Some(SessionStop::ConnectionLost);
                            }
                        },
                    },
                }
            };
            let target = match crate::direct::prepare_direct_target(
                &directory,
                &names[index],
                &transfer_id.to_hex(),
                file_index_u32,
            ) {
                Ok(target) => target,
                Err(error) => {
                    let detail = error.to_string();
                    let _ = crate::direct::send_abort(
                        session,
                        transfer_id,
                        FaultCode::PathRejected,
                        &detail,
                    )
                    .await;
                    self.error(&error);
                    self.emit_transfer_finished(
                        transfer_id,
                        false,
                        false,
                        None,
                        files_done,
                        bytes_done,
                        Some(detail),
                    );
                    return None;
                }
            };
            let final_path = target.target().to_path_buf();
            let mut sink = match FileSink::begin(target, file.size, 0, file.digest, file.mtime_ns) {
                Ok(sink) => sink,
                Err(error) => {
                    let detail = error.to_string();
                    let _ = crate::direct::send_abort(
                        session,
                        transfer_id,
                        FaultCode::Internal,
                        &detail,
                    )
                    .await;
                    self.error(&error);
                    self.emit_transfer_finished(
                        transfer_id,
                        false,
                        false,
                        None,
                        files_done,
                        bytes_done,
                        Some(detail),
                    );
                    return None;
                }
            };
            let mut stream = stream;
            let mut frame = Vec::new();
            let mut cancelled_stop: Option<SessionStop> = None;
            let mut cancelled = false;
            self.emit_transfer_progress(
                transfer_id,
                false,
                &name,
                index,
                files_total,
                0,
                file_total,
                bytes_done,
                bytes_total,
            );
            loop {
                // 命令只在帧边界读取；recv_frame_into 被取消会丢失已读的帧头。
                while let Ok(command) = self.commands.try_recv() {
                    match command {
                        HostCommand::CancelTransfer => {
                            stream.reset();
                            let _ = sink.discard();
                            let _ = crate::direct::send_abort(
                                session,
                                transfer_id,
                                FaultCode::Aborted,
                                "用户取消传输",
                            )
                            .await;
                            self.emit_transfer_finished(
                                transfer_id,
                                false,
                                true,
                                None,
                                files_done,
                                bytes_done,
                                None,
                            );
                            return None;
                        }
                        HostCommand::Disconnect => {
                            stream.reset();
                            cancelled_stop = Some(SessionStop::Disconnect);
                            break;
                        }
                        HostCommand::Shutdown => {
                            stream.reset();
                            cancelled_stop = Some(SessionStop::Shutdown);
                            break;
                        }
                        HostCommand::ClearAppData => {
                            stream.reset();
                            cancelled_stop = Some(SessionStop::ClearAppData);
                            break;
                        }
                        other => self.deferred.push_back(other),
                    }
                }
                if cancelled_stop.is_some() {
                    break;
                }
                match stream.recv_frame_into(&mut frame).await {
                    Ok(None) => break,
                    Ok(Some(len)) => {
                        if let Err(error) = sink.write(&frame[..len]) {
                            stream.reset();
                            let detail = error.to_string();
                            let _ = sink.discard();
                            let _ = crate::direct::send_abort(
                                session,
                                transfer_id,
                                FaultCode::Internal,
                                &detail,
                            )
                            .await;
                            self.error(&error);
                            self.emit_transfer_finished(
                                transfer_id,
                                false,
                                false,
                                None,
                                files_done,
                                bytes_done,
                                Some(detail),
                            );
                            return None;
                        }
                        let received = sink.received();
                        self.emit_transfer_progress(
                            transfer_id,
                            false,
                            &name,
                            index,
                            files_total,
                            received,
                            file_total,
                            bytes_done + received,
                            bytes_total,
                        );
                        if received > file_total {
                            cancelled = true;
                            break;
                        }
                    }
                    Err(error) => {
                        stream.reset();
                        if matches!(error, TransportError::StreamAborted) {
                            cancelled = true;
                            break;
                        }
                        let detail = error.to_string();
                        let _ = sink.discard();
                        let _ = crate::direct::send_abort(
                            session,
                            transfer_id,
                            FaultCode::Internal,
                            &detail,
                        )
                        .await;
                        self.error(&error);
                        self.emit_transfer_finished(
                            transfer_id,
                            false,
                            false,
                            None,
                            files_done,
                            bytes_done,
                            Some(detail),
                        );
                        return Some(SessionStop::ConnectionLost);
                    }
                }
            }
            if let Some(stop) = cancelled_stop {
                let _ = sink.discard();
                let _ =
                    crate::direct::send_abort(session, transfer_id, FaultCode::Aborted, "会话结束")
                        .await;
                self.emit_transfer_finished(
                    transfer_id,
                    false,
                    true,
                    None,
                    files_done,
                    bytes_done,
                    None,
                );
                return Some(stop);
            }
            if cancelled {
                let _ = sink.discard();
                let detail = "对端中止了传输".to_owned();
                self.emit_transfer_finished(
                    transfer_id,
                    false,
                    true,
                    None,
                    files_done,
                    bytes_done,
                    Some(detail),
                );
                return None;
            }
            if sink.received() != file_total {
                stream.reset();
                let received = sink.received();
                let _ = sink.discard();
                let detail = format!("收到的字节数不符：期望 {file_total}，实际 {received}");
                let _ =
                    crate::direct::send_abort(session, transfer_id, FaultCode::Internal, &detail)
                        .await;
                self.emit_transfer_finished(
                    transfer_id,
                    false,
                    false,
                    None,
                    files_done,
                    bytes_done,
                    Some(detail),
                );
                return None;
            }
            if std::fs::symlink_metadata(&final_path).is_ok() {
                stream.reset();
                let _ = sink.discard();
                let detail = format!("目标文件已存在，拒绝覆盖：{}", final_path.display());
                let _ = crate::direct::send_abort(
                    session,
                    transfer_id,
                    FaultCode::PathRejected,
                    &detail,
                )
                .await;
                self.emit_transfer_finished(
                    transfer_id,
                    false,
                    false,
                    None,
                    files_done,
                    bytes_done,
                    Some(detail),
                );
                return None;
            }
            if let Err(error) = sink.finish() {
                stream.reset();
                let detail = error.to_string();
                let _ =
                    crate::direct::send_abort(session, transfer_id, FaultCode::Internal, &detail)
                        .await;
                self.error(&error);
                self.emit_transfer_finished(
                    transfer_id,
                    false,
                    false,
                    None,
                    files_done,
                    bytes_done,
                    Some(detail),
                );
                return None;
            }
            if let Err(error) = localsync_fs::sync_replaced(&final_path) {
                let detail = error.to_string();
                let _ =
                    crate::direct::send_abort(session, transfer_id, FaultCode::Internal, &detail)
                        .await;
                self.error(&error);
                self.emit_transfer_finished(
                    transfer_id,
                    false,
                    false,
                    None,
                    files_done,
                    bytes_done,
                    Some(detail),
                );
                return None;
            }
            localsync_platform::media::scan(std::slice::from_ref(&final_path));
            if let Err(error) = session
                .send_message(&Msg::TransferFileDone(TransferFileDone {
                    transfer_id,
                    index: file_index_u32,
                }))
                .await
            {
                self.error(&error);
                self.emit_transfer_finished(
                    transfer_id,
                    false,
                    false,
                    Some(directory.clone()),
                    files_done,
                    bytes_done,
                    Some(error.to_string()),
                );
                return Some(SessionStop::ConnectionLost);
            }
            files_done += 1;
            bytes_done = bytes_done.saturating_add(file_total);
        }
        self.emit_transfer_finished(
            transfer_id,
            false,
            false,
            Some(directory),
            files_done,
            bytes_done,
            None,
        );
        None
    }

    // ------------------------------------------------------------------
    // 入站会话
    // ------------------------------------------------------------------

    async fn serve_session(&mut self, session: Session) {
        let info = match session.establish(None).await {
            Ok(info) => info,
            Err(error) => {
                self.error(&error);
                session.close();
                return;
            }
        };
        if !self.note_connection(&session, &info) {
            // 未配对设备的入站连接按设计只能触发配对（`doc/Design.md` 第二节）。
            // 这里只登记待处理请求，不阻塞宿主循环。
            self.begin_inbound_pair(session, info).await;
            return;
        }
        // 会话期间仍保留待处理的入站配对请求，不打断当前会话。
        self.run_connected(session, info, false).await;
    }

    /// 当前已有会话时处理第二条入站连接。
    ///
    /// 同一时刻只允许一条已配对会话：已配对设备回 `Busy` 后关闭；
    /// 未配对设备登记为待处理配对请求，不打断当前会话。
    async fn handle_second_connection(&mut self, session: Session) {
        let info = match tokio::time::timeout(PAIR_CONNECT_TIMEOUT, session.establish(None)).await {
            Ok(Ok(info)) => info,
            Ok(Err(error)) => {
                self.error(&error);
                session.close();
                return;
            }
            Err(_) => {
                session.close();
                return;
            }
        };
        if self.is_trusted(info.peer_device_id) {
            close_with(&session, FaultCode::Busy, "当前已有会话；请先断开").await;
            session.close();
            return;
        }
        self.begin_inbound_pair(session, info).await;
    }

    // ------------------------------------------------------------------
    // 配对
    // ------------------------------------------------------------------

    /// 主动配对：拨号与接受入站同时进行，按 `keep_connection` 规则选一条连接。
    ///
    /// 双方同时点对方时各自会建立两条连接；两端独立计算出的规范连接是同一条
    /// （设备 ID 小者为 QUIC client），选它即可收敛。只有一条连接时（对方没有
    /// 同时发起）等一个短暂的竞争窗口后直接使用，避免单方主动时永远等不到
    /// “规范方向”。
    async fn run_pair(
        &mut self,
        target: &HostTarget,
        seeded: Option<(Session, SessionInfo, Option<Digest>)>,
    ) {
        self.run_pair_inner(target, seeded).await;
        if self.stop {
            if let Some((session, _)) = self.deferred_pair.take() {
                session.close();
            }
            return;
        }
        if self.pending_clear {
            if let Some((session, _)) = self.deferred_pair.take() {
                session.close();
            }
            return;
        }
        if let Some((session, info)) = self.deferred_pair.take() {
            self.begin_inbound_pair(session, info).await;
        }
    }

    /// 主动配对的拨号 / 接受竞争与短码确认；结束后由 [`Self::run_pair`]
    /// 把期间到达的其他设备请求登记为待处理配对请求。
    async fn run_pair_inner(
        &mut self,
        target: &HostTarget,
        seeded: Option<(Session, SessionInfo, Option<Digest>)>,
    ) {
        // 界面命令到达前已被登记为待处理请求的同一目标：直接作为候选入站连接。
        let mut inbound = seeded;
        let mut race_deadline = inbound.as_ref().map(|_| Instant::now() + PAIR_RACE_WINDOW);
        // 这条入站连接已经是规范方向时，无需再拨号。
        if inbound
            .as_ref()
            .is_some_and(|(session, _, _)| !session.is_redundant())
        {
            if let Some((session, info, peer_confirm)) = inbound.take() {
                let _ = self.pair_over_session(&session, &info, peer_confirm).await;
                session.close();
            }
            return;
        }

        let Some(addr) = self.resolve_target(target) else {
            // 发现条目可能刚被移除；已有待处理连接时直接用它完成配对。
            if let Some((session, info, peer_confirm)) = inbound.take() {
                let _ = self.pair_over_session(&session, &info, peer_confirm).await;
                session.close();
            } else {
                // `resolve_target` 已发 `Error`；配对浮层还需要 `PairFailed` 才能关闭。
                self.pair_error("发现到的设备没有可用地址");
            }
            return;
        };

        // 出站尝试放进独立任务：主循环同时接受入站，避免双方同时拨号时
        // 各自卡在 `establish` 上。接收端被丢弃时任务会关闭已建立的连接。
        let endpoint = Arc::clone(&self.endpoint);
        let dial_target = target.clone();
        let (dial_tx, dial_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let result = dial_for_pair(endpoint, addr, dial_target).await;
            if let Err(result) = dial_tx.send(result)
                && let Ok((session, _)) = result
            {
                session.close();
            }
        });

        let mut dial = Some(dial_rx);
        let mut outbound: Option<(Session, SessionInfo, Option<Digest>)> = None;
        let mut dial_grace_used = false;

        let chosen: (Session, SessionInfo, Option<Digest>) = loop {
            enum Wake {
                Accepted(Box<std::result::Result<Session, TransportError>>),
                Dialed(Box<std::result::Result<(Session, SessionInfo), String>>),
                Command(Option<HostCommand>),
                RaceTimeout,
            }
            let wake = if let Some(command) = self.deferred.pop_front() {
                Wake::Command(Some(command))
            } else {
                tokio::select! {
                    biased;
                    accepted = self.incoming.next() => Wake::Accepted(Box::new(accepted)),
                    result = async {
                        match dial.as_mut() {
                            Some(receiver) => receiver
                                .await
                                .unwrap_or_else(|_| Err("配对连接任务已取消".to_owned())),
                            None => std::future::pending().await,
                        }
                    } => Wake::Dialed(Box::new(result)),
                    command = self.commands.recv() => Wake::Command(command),
                    () = wait_until(race_deadline) => Wake::RaceTimeout,
                }
            };
            match wake {
                Wake::Accepted(result) => match *result {
                    Ok(session) => {
                        let info = match tokio::time::timeout(
                            PAIR_CONNECT_TIMEOUT,
                            session.establish(None),
                        )
                        .await
                        {
                            Ok(Ok(info)) => info,
                            // 竞争中的另一条连接被对端放弃是正常情况；不要把它
                            // 当成宿主错误事件，否则界面会在配对过程中弹错误。
                            Ok(Err(_)) | Err(_) => {
                                session.close();
                                continue;
                            }
                        };
                        if !target_matches(target, &session, &info) {
                            if !self.is_trusted(info.peer_device_id) && self.deferred_pair.is_none()
                            {
                                self.deferred_pair = Some((session, info));
                            } else {
                                close_with(&session, FaultCode::Busy, "正在与另一台设备配对").await;
                                session.close();
                            }
                            continue;
                        }
                        if !session.is_redundant() {
                            close_pair(inbound.take());
                            close_pair(outbound.take());
                            break (session, info, None);
                        }
                        if let Some((old, _, _)) = inbound.replace((session, info, None)) {
                            old.close();
                        }
                        race_deadline.get_or_insert_with(|| Instant::now() + PAIR_RACE_WINDOW);
                    }
                    Err(error) => {
                        if !matches!(error, TransportError::EndpointClosed) {
                            self.error(&error);
                        }
                    }
                },
                Wake::Dialed(result) => {
                    dial = None;
                    match *result {
                        Ok((session, info)) => {
                            if !session.is_redundant() {
                                close_pair(inbound.take());
                                close_pair(outbound.take());
                                break (session, info, None);
                            }
                            if let Some((old, _, _)) = outbound.replace((session, info, None)) {
                                old.close();
                            }
                            race_deadline.get_or_insert_with(|| Instant::now() + PAIR_RACE_WINDOW);
                        }
                        Err(detail) => {
                            // 出站失败时，已经到达的入站连接就是唯一可用的连接。
                            if let Some(pair) = inbound.take().or_else(|| outbound.take()) {
                                break pair;
                            }
                            self.pair_error(detail);
                            return;
                        }
                    }
                }
                Wake::Command(command) => match command {
                    Some(HostCommand::CancelPair) | None => {
                        close_pair(inbound.take());
                        close_pair(outbound.take());
                        self.pair_error("配对已取消");
                        return;
                    }
                    Some(HostCommand::Shutdown) => {
                        close_pair(inbound.take());
                        close_pair(outbound.take());
                        self.announce_shutdown = true;
                        self.stop = true;
                        return;
                    }
                    Some(HostCommand::ClearAppData) => {
                        close_pair(inbound.take());
                        close_pair(outbound.take());
                        self.pending_clear = true;
                        self.pair_error("配对已取消");
                        return;
                    }
                    Some(HostCommand::Connect { .. } | HostCommand::Pair { .. }) => {
                        self.error_detail("正在配对；请先完成或取消");
                    }
                    Some(command) => self.handle_local(command),
                },
                Wake::RaceTimeout => {
                    race_deadline = None;
                    // 只有冗余入站、且本机出站仍在拨号：规范方向是本机出站。
                    // 先给一次短宽限等拨号结果；仍未完成说明对端已经在用这条
                    // 入站连接（或根本不会接受），回到入站。
                    if inbound.is_some() && outbound.is_none() && dial.is_some() && !dial_grace_used
                    {
                        dial_grace_used = true;
                        race_deadline = Some(Instant::now() + PAIR_DIAL_GRACE);
                        continue;
                    }
                    if let Some(pair) = inbound.take().or_else(|| outbound.take()) {
                        break pair;
                    }
                }
            }
        };

        // 已经选定的连接之外，不再需要拨号任务。接收端若已收到出站连接，
        // 这里显式关闭；若尚未完成，丢弃接收端会让任务关闭仍在建立的连接。
        if let Some(mut receiver) = dial.take()
            && let Ok(Ok((session, _))) = receiver.try_recv()
        {
            session.close();
        }
        close_pair(inbound.take());
        close_pair(outbound.take());
        let (session, info, peer_confirm) = chosen;
        let _ = self.pair_over_session(&session, &info, peer_confirm).await;
        session.close();
    }

    /// 出站配对：本机拨号后展示短码，等待本机确认与对端确认。
    async fn pair_over_session(
        &mut self,
        session: &Session,
        info: &SessionInfo,
        mut peer_confirm: Option<Digest>,
    ) -> bool {
        let peer = info.peer_device_id;
        let mut peer_name = info.peer_name.clone();
        if self.is_trusted(peer) {
            self.apply_peer_name_update(peer, peer_name.clone());
            self.emit(HostEvent::Paired {
                peer,
                name: peer_name.to_string(),
                initiator: session.local_side() == Side::Client,
            });
            finish_session(session).await;
            return true;
        }
        if let GateState::Cooling { remaining, stage } = self.gate.state(peer, Instant::now()) {
            let detail = format!(
                "配对失败次数过多（第 {stage} 次冷却），请 {:.0} 秒后重试",
                remaining.as_secs_f64()
            );
            reject_unauthorized(session, &detail).await;
            self.pair_error(detail);
            return false;
        }
        let Some(code) = self.derive_pair_code(session) else {
            session.close();
            return false;
        };
        self.emit(HostEvent::PairCode {
            peer,
            name: peer_name.to_string(),
            code: code.as_text(),
        });
        self.flush_name_notice(session, info.capabilities).await;

        // 等待本机确认时也读对端消息：对端拒绝 / 请求超时会立即结束，
        // 不必等到本机点确认后才在下一步发现连接已经关闭。
        //
        // 对端可能先确认（它的 `PairConfirm` 先到）：先存下派生值，等本机
        // 确认后再发送本端确认并比对，不能把这条消息当成协议错误丢弃。
        let local_hash = code.to_digest();
        let deadline = tokio::time::Instant::now() + PAIR_DECISION_TIMEOUT;
        let accept = loop {
            tokio::select! {
                command = self.commands.recv() => match command {
                    Some(HostCommand::PairRespond { accept }) => break accept,
                    Some(HostCommand::CancelPair) | None => break false,
                    Some(HostCommand::Shutdown) => {
                        self.announce_shutdown = true;
                        self.stop = true;
                        break false;
                    }
                    Some(HostCommand::ClearAppData) => {
                        self.pending_clear = true;
                        break false;
                    }
                    Some(HostCommand::Connect { .. } | HostCommand::Pair { .. }) => {
                        self.error_detail("正在配对；请先完成或取消");
                    }
                    Some(command) => {
                        self.handle_local(command);
                        self.flush_name_notice(session, info.capabilities).await;
                    }
                },
                message = session.recv_message(), if peer_confirm.is_none() => match message {
                    Ok(Msg::PairConfirm(confirm)) => {
                        if confirm.code_hash != local_hash {
                            let state = self.gate.record_failure(peer, Instant::now());
                            let detail = mismatch_detail(state);
                            reject_unauthorized(session, &detail).await;
                            self.pair_error(detail);
                            return false;
                        }
                        peer_confirm = Some(confirm.code_hash);
                    }
                    Ok(Msg::PeerNameChanged(change)) => {
                        if peer_name != change.device_name {
                            peer_name = change.device_name.clone();
                            self.apply_peer_name_update(peer, change.device_name);
                            self.emit(HostEvent::PairCode {
                                peer,
                                name: peer_name.to_string(),
                                code: code.as_text(),
                            });
                        }
                    }
                    Ok(Msg::Fault(fault)) => {
                        if matches!(fault.code, FaultCode::Unauthorized | FaultCode::Aborted) {
                            self.gate.record_failure(peer, Instant::now());
                        }
                        session.close();
                        self.pair_error(peer_fault_detail(&fault));
                        return false;
                    }
                    Ok(other) => {
                        session.close();
                        self.pair_error(format!("配对期望短码确认，收到 {}", other.kind()));
                        return false;
                    }
                    Err(error) => {
                        session.close();
                        self.pair_error(error.to_string());
                        return false;
                    }
                },
                () = tokio::time::sleep_until(deadline) => {
                    close_with(session, FaultCode::Aborted, "等待本机确认超时").await;
                    self.pair_error("等待本机确认超时");
                    return false;
                }
            }
        };
        if !accept {
            if self.pending_clear {
                close_with(session, FaultCode::Aborted, "本机清理应用数据").await;
                session.close();
                return false;
            }
            close_with(session, FaultCode::Aborted, "用户在配对确认时取消").await;
            self.pair_error("配对已取消");
            return false;
        }

        match self
            .exchange_pair_confirm(session, info, code, peer_confirm, &mut peer_name)
            .await
        {
            Ok(()) => true,
            Err(detail) => {
                self.pair_error(detail);
                false
            }
        }
    }

    /// 收发 `PairConfirm` 并写入信任库；两端共用同一份实现。
    async fn exchange_pair_confirm(
        &mut self,
        session: &Session,
        info: &SessionInfo,
        code: ShortCode,
        peer_confirm: Option<Digest>,
        peer_name: &mut PeerName,
    ) -> std::result::Result<(), String> {
        let peer = info.peer_device_id;
        let local_hash = code.to_digest();
        if let Err(error) = session
            .send_message(&Msg::PairConfirm(PairConfirm {
                code_hash: local_hash,
            }))
            .await
        {
            session.close();
            return Err(format!("发送配对确认失败：{error}"));
        }

        let peer_message = match peer_confirm {
            Some(code_hash) => Msg::PairConfirm(PairConfirm { code_hash }),
            None => {
                let deadline = tokio::time::Instant::now() + PAIR_CONFIRM_TIMEOUT;
                loop {
                    match tokio::time::timeout_at(deadline, session.recv_message()).await {
                        Ok(Ok(Msg::PeerNameChanged(change))) => {
                            if *peer_name != change.device_name {
                                *peer_name = change.device_name.clone();
                                self.apply_peer_name_update(peer, change.device_name);
                            }
                        }
                        // 对端仍信任本机时可能把这条连接当普通会话，先发来对账 /
                        // 变更 / 流水线水位消息；等待配对确认期间忽略，不当成错误。
                        Ok(Ok(
                            Msg::MappingsGet(_)
                            | Msg::MappingsChanged(_)
                            | Msg::ChangesHint(_)
                            | Msg::FileDone(_)
                            | Msg::FileAbort(_),
                        )) => {}
                        Ok(Ok(message)) => break message,
                        Ok(Err(error)) => {
                            session.close();
                            return Err(format!("等待对端配对确认失败：{error}"));
                        }
                        Err(_) => {
                            session.close();
                            return Err("等待对端配对确认超时".to_owned());
                        }
                    }
                }
            }
        };

        match peer_message {
            Msg::PairConfirm(confirm) if confirm.code_hash == local_hash => {
                let addr = session.remote_address().to_string();
                let now = self.engine.now_ms();
                if let Err(error) = self.engine.store_mut().pair_device(
                    &new_device_named(info, peer_name, now),
                    &addr,
                    now,
                ) {
                    return Err(format!("写入信任库失败：{error}"));
                }
                self.gate.record_success(peer);
                if let Err(error) = self.engine.ensure_share_mappings() {
                    self.error(&error);
                }
                self.emit(HostEvent::Paired {
                    peer,
                    name: peer_name.to_string(),
                    initiator: session.local_side() == Side::Client,
                });
                self.emit_trusted();
                finish_session(session).await;
                self.emit_mappings();
                self.emit_directories();
                Ok(())
            }
            Msg::PairConfirm(_) => {
                let state = self.gate.record_failure(peer, Instant::now());
                let detail = mismatch_detail(state);
                reject_unauthorized(session, &detail).await;
                Err(detail)
            }
            Msg::Fault(fault) => {
                if matches!(fault.code, FaultCode::Unauthorized | FaultCode::Aborted) {
                    self.gate.record_failure(peer, Instant::now());
                }
                session.close();
                Err(peer_fault_detail(&fault))
            }
            other => {
                session.close();
                Err(format!("配对期望 PairConfirm，收到 {}", other.kind()))
            }
        }
    }

    /// 从当前连接派生短码；失败时直接发 `PairFailed`，调用方负责关闭连接。
    fn derive_pair_code(&mut self, session: &Session) -> Option<ShortCode> {
        match derive_session_code(session) {
            Ok(code) => Some(code),
            Err(detail) => {
                self.pair_error(detail);
                None
            }
        }
    }

    /// 未配对入站连接：登记待处理请求并发事件，立即返回主循环。
    async fn begin_inbound_pair(&mut self, session: Session, info: SessionInfo) {
        let peer = info.peer_device_id;
        let name = info.peer_name.to_string();
        if self.is_trusted(peer) {
            self.emit(HostEvent::Paired {
                peer,
                name,
                initiator: session.local_side() == Side::Client,
            });
            finish_session(&session).await;
            return;
        }
        if let GateState::Cooling { remaining, stage } = self.gate.state(peer, Instant::now()) {
            let detail = format!(
                "配对失败次数过多（第 {stage} 次冷却），请 {:.0} 秒后重试",
                remaining.as_secs_f64()
            );
            reject_unauthorized(&session, &detail).await;
            return;
        }
        if self
            .pending_pair
            .as_ref()
            .is_some_and(|pending| pending.info.peer_device_id != peer)
        {
            close_with(&session, FaultCode::Busy, "正在处理另一配对请求").await;
            return;
        }
        // 同一对端重试：替换旧请求，避免界面残留过期短码。
        if let Some(old) = self.pending_pair.take() {
            old.session.close();
        }
        let Some(code) = self.derive_pair_code(&session) else {
            session.close();
            return;
        };

        let id = self.next_pending_id;
        self.next_pending_id = self.next_pending_id.wrapping_add(1).max(1);
        let deadline = Instant::now() + self.pair_request_ttl;
        let closed = session.closed();
        let closed_tx = self.pair_closed_tx.clone();
        tokio::spawn(async move {
            closed.await;
            let _ = closed_tx.send(id);
        });
        self.pending_pair = Some(PendingPair {
            id,
            session,
            info,
            code,
            peer_confirm: None,
            deadline,
        });
        self.emit(HostEvent::PairRequest {
            peer,
            name,
            code: code.as_text(),
        });
    }

    /// 界面接受 / 拒绝待处理请求。
    async fn respond_pending_pair(&mut self, accept: bool) {
        let Some(pending) = self.pending_pair.take() else {
            return;
        };
        let peer = pending.info.peer_device_id;
        if !accept {
            close_with(&pending.session, FaultCode::Aborted, "配对请求被拒绝").await;
            pending.session.close();
            self.gate.record_failure(peer, Instant::now());
            self.emit(HostEvent::PairRequestClosed {
                peer,
                detail: "已拒绝配对请求".to_owned(),
            });
            return;
        }

        self.flush_name_notice(&pending.session, pending.info.capabilities)
            .await;
        let mut peer_name = pending.info.peer_name.clone();
        let result = self
            .exchange_pair_confirm(
                &pending.session,
                &pending.info,
                pending.code,
                pending.peer_confirm,
                &mut peer_name,
            )
            .await;
        pending.session.close();
        if let Err(detail) = result {
            self.emit(HostEvent::PairRequestClosed {
                peer,
                detail: detail.clone(),
            });
            self.pair_error(detail);
        }
    }

    // ------------------------------------------------------------------
    // 共用辅助
    // ------------------------------------------------------------------

    fn resolve_target(&self, target: &HostTarget) -> Option<SocketAddr> {
        match target {
            HostTarget::Direct(addr) => Some(*addr),
            // 发现泵维护的对端表不依赖宿主当前是否在会话里。
            HostTarget::DevicePrefix(prefix) => self.discovery.as_ref()?.first_addr(*prefix),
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

    fn emit_mappings(&self) {
        self.emit(HostEvent::Mappings(mapping_views(&self.engine)));
    }

    fn emit_directories(&self) {
        self.emit(HostEvent::Directories(directory_views(&self.engine)));
    }

    fn emit_name_filters(&self) {
        match self.engine.name_filters() {
            Ok(filters) => self.emit(HostEvent::NameFilters(
                filters.into_iter().map(|filter| filter.name).collect(),
            )),
            Err(error) => self.error(&error),
        }
    }

    /// 本地目录 / 映射变化后同时刷新两个列表。
    fn emit_local_changes(&self) {
        self.emit_mappings();
        self.emit_directories();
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
        let filter_directory = match mapping_id {
            Some(mapping_id) => match self.engine.mapping(mapping_id) {
                Ok(Some(record)) => record.local_directory_id,
                Ok(None) => {
                    self.error(&EngineError::UnknownMapping(mapping_id));
                    return;
                }
                Err(error) => {
                    self.error(&error);
                    return;
                }
            },
            None => None,
        };
        // 映射存在但尚未选择本机目录（待接受）：没有可展示的目录，不能退化成“全部”。
        if mapping_id.is_some() && filter_directory.is_none() {
            let pending = self.engine.store().trash_pending_count().unwrap_or(0);
            self.emit(HostEvent::Trash {
                pending,
                entries: Vec::new(),
            });
            return;
        }
        let directories = match self.engine.store().local_directories_with_trash() {
            Ok(directories) => directories,
            Err(error) => {
                self.error(&error);
                return;
            }
        };
        let mappings = self.engine.mappings().unwrap_or_default();
        let mut views = Vec::new();
        for directory in directories {
            if filter_directory.is_some_and(|directory_id| directory_id != directory.directory_id) {
                continue;
            }
            let root = platform::root_from_bytes(&directory.local_path).ok();
            let name =
                directory_display_name(&directory.name, root.as_deref(), directory.directory_id);
            let mapping_id = mappings
                .iter()
                .find(|record| record.local_directory_id == Some(directory.directory_id))
                .map(|record| record.mapping_id);
            let entries = match self
                .engine
                .store()
                .trash_entries_for_directory(directory.directory_id, false)
            {
                Ok(entries) => entries,
                Err(error) => {
                    self.error(&error);
                    continue;
                }
            };
            views.extend(entries.into_iter().map(|entry| TrashView {
                trash_id: entry.trash_id,
                mapping_id,
                directory_id: directory.directory_id,
                directory_name: name.clone(),
                directory_root: root.clone(),
                path_key: PathKey::from_bytes(entry.path_key),
                original: decode_or_bytes(&entry.original_path),
                kind: entry.kind,
                size: entry.size,
                deleted_at: entry.deleted_at,
                expires_at: entry.expires_at,
                state: TrashStateView::Unknown,
            }));
        }
        // 默认最近删除在前；界面仍可切换排序。
        views.sort_by(|left, right| {
            right
                .deleted_at
                .cmp(&left.deleted_at)
                .then_with(|| right.trash_id.cmp(&left.trash_id))
        });
        let pending = self
            .engine
            .store()
            .trash_pending_count()
            .unwrap_or(views.len());
        self.emit(HostEvent::Trash {
            pending,
            entries: views,
        });
    }

    /// 只校验界面当前需要的行；列表阶段不做任何文件系统探测。
    fn emit_trash_states(&self, trash_ids: &[i64]) {
        let entries = match self.engine.store().trash_entries_by_ids(trash_ids) {
            Ok(entries) => entries,
            Err(error) => {
                self.error(&error);
                return;
            }
        };
        let now = self.engine.now_ms();
        let mut roots: HashMap<i64, Option<PathBuf>> = HashMap::new();
        let mut states = Vec::with_capacity(entries.len());
        for entry in entries {
            let root = roots.entry(entry.directory_id).or_insert_with(|| {
                self.engine
                    .store()
                    .directory(entry.directory_id)
                    .ok()
                    .flatten()
                    .and_then(|record| record.local_path)
                    .and_then(|bytes| platform::root_from_bytes(&bytes).ok())
            });
            states.push(TrashStateEntryView {
                trash_id: entry.trash_id,
                state: classify_trash_entry(&entry, root.as_deref(), now),
            });
        }
        self.emit(HostEvent::TrashStates { states });
    }

    fn emit_trash_count(&self) {
        match self.engine.store().trash_pending_count() {
            Ok(pending) => self.emit(HostEvent::TrashCounts { pending }),
            Err(error) => self.error(&error),
        }
    }

    fn emit(&self, event: HostEvent) {
        let _ = self.events.send(event);
    }

    fn emit_download_dir(&self) {
        self.emit(HostEvent::DownloadDir {
            path: self.download_dir.clone(),
        });
    }

    /// 保存或清除默认下载目录；仅写本机 `settings`，不影响协议与映射。
    fn set_download_dir(&mut self, path: Option<PathBuf>) {
        match path.filter(|path| !path.as_os_str().is_empty()) {
            None => match self.engine.store_mut().set_download_dir(None) {
                Ok(()) => {
                    self.download_dir = None;
                    self.emit_download_dir();
                }
                Err(error) => self.error(&error),
            },
            Some(path) => match crate::direct::ensure_download_dir(&path) {
                Ok(canonical) => {
                    let saved = platform::encode_path(&canonical)
                        .map_err(EngineError::from)
                        .and_then(|bytes| {
                            self.engine
                                .store_mut()
                                .set_download_dir(Some(&bytes))
                                .map_err(EngineError::from)
                        });
                    match saved {
                        Ok(()) => {
                            self.download_dir = Some(canonical);
                            self.emit_download_dir();
                        }
                        Err(error) => self.error(&error),
                    }
                }
                Err(error) => self.error(&error),
            },
        }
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

    /// 配对失败统一走 `PairFailed`，让界面关闭配对浮层并给出可读原因。
    fn pair_error(&mut self, detail: impl Into<String>) {
        self.emit(HostEvent::PairFailed {
            detail: detail.into(),
        });
    }

    /// 对端改名：更新信任库展示名并刷新设备列表；未入库时等握手 / 配对落库。
    fn apply_peer_name_update(&mut self, peer: DeviceId, name: PeerName) -> bool {
        match self
            .engine
            .store_mut()
            .update_device_display_name(peer, name.as_str())
        {
            Ok(true) => {
                self.emit_trusted();
                true
            }
            Ok(false) => false,
            Err(error) => {
                self.error(&error);
                false
            }
        }
    }

    /// 应用等待循环里收到的对端改名（由引擎暂存）。
    fn drain_engine_peer_name_update(&mut self) {
        while let Some((peer, name)) = self.engine.take_peer_name_update() {
            self.apply_peer_name_update(peer, name);
        }
    }

    /// 把本机改名通知当前会话对端；双方未协商能力时等待下次握手。
    async fn flush_name_notice(&mut self, session: &Session, caps: Capabilities) {
        let Some(name) = self.pending_name_notice.clone() else {
            return;
        };
        if !caps.contains(Capabilities::PEER_NAME_NOTIFY) {
            return;
        }
        if session
            .send_message(&Msg::PeerNameChanged(PeerNameChanged { device_name: name }))
            .await
            .is_ok()
        {
            self.pending_name_notice = None;
        }
    }

    /// 把本机改名通知待处理配对请求的对端。
    async fn flush_pending_name_notice(&mut self) {
        let Some(name) = self.pending_name_notice.clone() else {
            return;
        };
        let Some(pending) = self.pending_pair.as_ref() else {
            return;
        };
        if !pending
            .info
            .capabilities
            .contains(Capabilities::PEER_NAME_NOTIFY)
        {
            return;
        }
        if pending
            .session
            .send_message(&Msg::PeerNameChanged(PeerNameChanged { device_name: name }))
            .await
            .is_ok()
        {
            self.pending_name_notice = None;
        }
    }

    /// 待处理配对请求上的消息：改名更新展示，提前到达的 PairConfirm 暂存。
    async fn handle_pending_pair_message(
        &mut self,
        result: Option<std::result::Result<Msg, TransportError>>,
    ) {
        let Some(result) = result else {
            return;
        };
        let Some(mut pending) = self.pending_pair.take() else {
            return;
        };
        let peer = pending.info.peer_device_id;
        match result {
            Ok(Msg::PeerNameChanged(change)) => {
                if pending.info.peer_name != change.device_name {
                    pending.info.peer_name = change.device_name.clone();
                    self.apply_peer_name_update(peer, change.device_name);
                    self.emit(HostEvent::PairRequest {
                        peer,
                        name: pending.info.peer_name.to_string(),
                        code: pending.code.as_text(),
                    });
                }
                self.pending_pair = Some(pending);
            }
            Ok(Msg::PairConfirm(confirm)) => {
                pending.peer_confirm.get_or_insert(confirm.code_hash);
                self.pending_pair = Some(pending);
            }
            Ok(Msg::Bye(_)) | Err(_) => {
                pending.session.close();
                self.emit(HostEvent::PairRequestClosed {
                    peer,
                    detail: "对端已取消或断开".to_owned(),
                });
            }
            Ok(Msg::Fault(fault)) => {
                pending.session.close();
                self.emit(HostEvent::PairRequestClosed {
                    peer,
                    detail: peer_fault_detail(&fault),
                });
            }
            Ok(_) => {
                self.pending_pair = Some(pending);
            }
        }
    }
}

/// 从当前 TLS 会话派生 6 位配对短码；失败返回用户可读原因。
fn derive_session_code(session: &Session) -> std::result::Result<ShortCode, String> {
    let mut exporter = [0_u8; EXPORTER_BYTES];
    session
        .export_keying_material(EXPORTER_LABEL, EXPORTER_CONTEXT, &mut exporter)
        .map_err(|error| format!("导出配对短码失败：{error}"))?;
    derive_short_code(
        &exporter,
        session.local_public_key(),
        session.peer_public_key(),
    )
    .map_err(|error| format!("派生配对短码失败：{error}"))
}

/// 主动配对的一端：拨号 + 对称握手 + 目标校验。
async fn dial_for_pair(
    endpoint: Arc<PeerEndpoint>,
    addr: SocketAddr,
    target: HostTarget,
) -> std::result::Result<(Session, SessionInfo), String> {
    let session = tokio::time::timeout(PAIR_CONNECT_TIMEOUT, endpoint.dial(addr, None))
        .await
        .map_err(|_| "连接对端超时".to_owned())?
        .map_err(|error| error.to_string())?;
    let info = tokio::time::timeout(PAIR_CONNECT_TIMEOUT, session.establish(None))
        .await
        .map_err(|_| "对端握手超时；请让对方稍后重试".to_owned())?
        .map_err(|error| error.to_string())?;
    if !target_matches(&target, &session, &info) {
        session.close();
        return Err("对端设备与目标不符".to_owned());
    }
    Ok((session, info))
}

/// 入站连接是否就是本次配对的目标（发现前缀或直连地址）。
fn target_matches(target: &HostTarget, session: &Session, info: &SessionInfo) -> bool {
    match target {
        HostTarget::Direct(addr) => session.remote_address().ip() == addr.ip(),
        HostTarget::DevicePrefix(prefix) => &info.peer_device_id.as_bytes()[..8] == prefix,
    }
}

fn close_pair(pair: Option<(Session, SessionInfo, Option<Digest>)>) {
    if let Some((session, _, _)) = pair {
        session.close();
    }
}

/// 有截止时间时等待到期，没有待处理请求时永远挂起（不占用定时器）。
async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => {
            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
        }
        None => std::future::pending::<()>().await,
    }
}

fn host_capabilities() -> Capabilities {
    Capabilities::STREAMING_MANIFEST
        .union(Capabilities::MANIFEST_SKIP)
        .union(Capabilities::RESUME_OFFSET)
        .union(Capabilities::DIRTY_HINTS)
        .union(Capabilities::PIPELINED_TRANSFER)
        .union(Capabilities::MAPPINGS_NOTIFY)
        .union(Capabilities::PEER_NAME_NOTIFY)
        .union(Capabilities::FILE_TRANSFER)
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
            ignored_paths: ignored_path_views(engine, record.mapping_id),
        })
        .collect()
}

fn ignored_path_views(engine: &Engine, mapping_id: MappingId) -> Vec<IgnoredPathView> {
    engine
        .ignore_rules(mapping_id)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|rule| {
            let path = platform::decode_path(&rule.path).ok()?;
            Some(IgnoredPathView {
                path,
                path_key: PathKey::from_bytes(rule.path_key),
            })
        })
        .collect()
}

fn share_exclusions_views(engine: &Engine, directory_id: i64) -> Vec<IgnoredPathView> {
    engine
        .share_exclusions(directory_id)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|rule| {
            let path = platform::decode_path(&rule.path).ok()?;
            Some(IgnoredPathView {
                path,
                path_key: PathKey::from_bytes(rule.path_key),
            })
        })
        .collect()
}

/// 本机目录的共享范围视图：枚举目录条目（只读元数据，不算哈希）并带当前规则。
fn share_scope_view(engine: &Engine, directory_id: i64) -> ShareScopeView {
    let rules = share_exclusions_views(engine, directory_id);
    let directory = match engine.store().directory(directory_id) {
        Ok(Some(directory)) => directory,
        Ok(None) => {
            return ShareScopeView {
                directory_id,
                entries: Vec::new(),
                rules,
                error: Some("目录不存在".to_owned()),
            };
        }
        Err(error) => {
            return ShareScopeView {
                directory_id,
                entries: Vec::new(),
                rules,
                error: Some(error.to_string()),
            };
        }
    };
    let Some(local_path) = directory.local_path else {
        return ShareScopeView {
            directory_id,
            entries: Vec::new(),
            rules,
            error: Some("只能为「我的目录」设置共享范围".to_owned()),
        };
    };
    let root = match platform::root_from_bytes(&local_path) {
        Ok(root) => root,
        Err(error) => {
            return ShareScopeView {
                directory_id,
                entries: Vec::new(),
                rules,
                error: Some(error.to_string()),
            };
        }
    };
    let mut options = ScanOptions::new(platform::path_style());
    options.metadata_only = true;
    match scan(&root, &options, None) {
        Ok(report) => ShareScopeView {
            directory_id,
            entries: report
                .entries
                .iter()
                .map(|entry| ShareScopeEntryView {
                    path: decode_or_label(&entry.path),
                    kind: entry.kind,
                    size: entry.size,
                })
                .collect(),
            rules,
            error: (!report.complete).then(|| {
                format!(
                    "部分目录或文件无法读取（{} 项），仅列出可读取条目",
                    report.issues.len()
                )
            }),
        },
        Err(error) => ShareScopeView {
            directory_id,
            entries: Vec::new(),
            rules,
            error: Some(error.to_string()),
        },
    }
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

fn directory_views(engine: &Engine) -> Vec<DirectoryView> {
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
        .store()
        .local_directories()
        .unwrap_or_default()
        .into_iter()
        .map(|directory| {
            let directory_id = directory.directory_id;
            DirectoryView {
                directory_id,
                name: directory.name,
                root: directory
                    .local_path
                    .as_ref()
                    .map(|path| {
                        platform::root_from_bytes(path)
                            .unwrap_or_else(|_| PathBuf::from("<路径损坏>"))
                    })
                    .unwrap_or_else(|| PathBuf::from("<路径损坏>")),
                published: directory.published,
                paused: directory.paused,
                peer_count,
                mapping_count: mappings
                    .iter()
                    .filter(|mapping| {
                        mapping.is_created() && mapping.share_id == Some(directory_id)
                    })
                    .count(),
                mirror_count: mappings
                    .iter()
                    .filter(|mapping| {
                        !mapping.is_created()
                            && mapping.accepted
                            && mapping.local_directory_id == Some(directory_id)
                    })
                    .count(),
                pending_trash: engine
                    .store()
                    .pending_trash_ids(Some(directory_id))
                    .map(|ids| ids.len())
                    .unwrap_or(0),
                excluded_count: engine
                    .share_exclusions(directory_id)
                    .map(|rules| rules.len())
                    .unwrap_or(0),
            }
        })
        .collect()
}

fn protection_view(protection: platform::KeyProtection) -> KeyProtectionView {
    match protection {
        platform::KeyProtection::Dpapi => KeyProtectionView::Dpapi,
        platform::KeyProtection::SecretService => KeyProtectionView::SecretService,
        platform::KeyProtection::Keystore => KeyProtectionView::Keystore,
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

/// 目录展示名：优先发布名，其次根目录名，最后回落到目录 ID。
fn directory_display_name(name: &str, root: Option<&Path>, directory_id: i64) -> String {
    let name = name.trim();
    if !name.is_empty() {
        return name.to_owned();
    }
    if let Some(root) = root
        && let Some(name) = root.file_name()
    {
        return name.to_string_lossy().into_owned();
    }
    format!("目录 #{directory_id}")
}

/// 一条回收站条目当前的可恢复状态；与 `fs::restore_available` 同一判定。
fn classify_trash_entry(entry: &TrashEntry, root: Option<&Path>, now: i64) -> TrashStateView {
    if entry.expires_at <= now {
        return TrashStateView::Expired;
    }
    let Some(root) = root else {
        return TrashStateView::Missing;
    };
    let (Ok(original), Ok(trash)) = (
        platform::decode_path(&entry.original_path),
        platform::decode_path(&entry.trash_path),
    ) else {
        return TrashStateView::Missing;
    };
    if restore_available(root, &original, &trash) {
        TrashStateView::Restorable
    } else if trash_exists(root, &trash) {
        TrashStateView::TargetOccupied
    } else {
        TrashStateView::Missing
    }
}

fn remote_files_view(mapping_id: MappingId, entries: &[ManifestEntry]) -> RemoteFilesView {
    RemoteFilesView {
        mapping_id,
        entries: entries
            .iter()
            .map(|entry| RemoteFileView {
                path: decode_or_label(&entry.path),
                kind: entry.kind,
                size: entry.size,
            })
            .collect(),
        error: None,
    }
}

fn preview_view(prepared: &PreparedSync) -> SyncPreviewView {
    let plan = &prepared.plan;
    // 预演只展示差异：`Same` 条目保留在 `PreparedSync.plan` 里供执行阶段补写基线，
    // 但不得进入用户面事件（否则每个未变化文件都会占一行 / 一条 IPC 负载）。
    let items = plan
        .items
        .iter()
        .filter(|item| item.class != localsync_diff::DiffClass::Same)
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
        compare: prepared.compare,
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
            SyncTerminal::Cancelled => SyncTerminalView::Cancelled,
        },
        compare: summary.compare,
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
        file_transfer: info.capabilities.contains(Capabilities::FILE_TRANSFER),
    }
}

fn new_device(info: &SessionInfo, now_ms: i64) -> NewDevice {
    new_device_named(info, &info.peer_name, now_ms)
}

fn new_device_named(info: &SessionInfo, display_name: &PeerName, now_ms: i64) -> NewDevice {
    NewDevice {
        device_id: info.peer_device_id,
        public_key: info.peer_public_key.clone(),
        display_name: display_name.to_string(),
        trust_state: TrustState::Pending,
        now_ms,
    }
}

/// 对账阶段的结束方式。
#[derive(Debug)]
enum ReconcileOutcome {
    /// 对账完成，可以进入服务 / 预演循环。
    Ready,
    /// 对账失败（协议、存储或对端请求）。
    Failed(EngineError),
    /// 等待对账时收到断开 / 关闭。
    Stop(SessionStop),
}

/// 直传等待循环的唤醒来源。
enum TransferWake {
    Command(Option<HostCommand>),
    Message(std::result::Result<Msg, TransportError>),
}

/// 使会话提前结束的原因。
#[derive(Debug, Clone, Copy)]
enum SessionStop {
    /// 本机主动断开。
    Disconnect,
    /// 清理应用数据（先结束会话，再清空本机状态）。
    ClearAppData,
    /// 宿主关闭。
    Shutdown,
    /// 命令通道关闭（宿主线程已退出）。
    Closed,
    /// 对端正常结束会话。
    PeerEnded,
    /// 连接已断开。
    ConnectionLost,
}

/// 等待引擎操作时命令通道的优先结果。
#[derive(Debug)]
enum Urgent<T> {
    /// 引擎操作完成。
    Done(T),
    /// 本机请求断开，应立即丢弃未完成的操作。
    Disconnect,
    /// 宿主关闭，应立即丢弃未完成的操作。
    Shutdown,
    /// 命令通道关闭。
    Closed,
}

/// 等待耗时操作时继续观察命令通道：断开 / 关闭立即生效，其余命令暂存。
///
/// 对账、预演和服务对端请求都可能耗时（扫描大目录、发送大文件）；把这些
/// 操作排在断开之后会让界面一直停在「正在断开」，所以断开 / 关闭必须能
/// 抢占当前操作，并由调用方在丢弃 future 后清理状态。
async fn await_urgent<T>(
    future: impl std::future::Future<Output = T>,
    commands: &mut mpsc::UnboundedReceiver<HostCommand>,
    deferred: &mut VecDeque<HostCommand>,
) -> Urgent<T> {
    tokio::pin!(future);
    loop {
        tokio::select! {
            output = &mut future => return Urgent::Done(output),
            command = commands.recv() => match command {
                Some(HostCommand::Disconnect) => return Urgent::Disconnect,
                Some(HostCommand::Shutdown) => return Urgent::Shutdown,
                Some(other) => deferred.push_back(other),
                None => return Urgent::Closed,
            },
        }
    }
}

/// 丢弃只属于刚结束会话的命令，避免断开后再弹「当前没有会话」。
///
/// 本地命令（共享、映射、回收站）与连接 / 配对命令保留：它们不依赖会话，
/// 会话结束后仍应按原顺序执行。
fn discard_stale_commands(deferred: &mut VecDeque<HostCommand>) {
    deferred.retain(|command| {
        !matches!(
            command,
            HostCommand::BrowseMapping { .. }
                | HostCommand::SendFiles { .. }
                | HostCommand::AcceptTransfer { .. }
                | HostCommand::RejectTransfer
                | HostCommand::CancelTransfer
                | HostCommand::SyncPreview { .. }
                | HostCommand::SyncExecute { .. }
                | HostCommand::SyncCancel
                | HostCommand::Disconnect
        )
    });
}

fn is_connection_closed(error: &EngineError) -> bool {
    matches!(
        error,
        EngineError::Transport(
            TransportError::Read { .. }
                | TransportError::Write { .. }
                | TransportError::ConnectionLost { .. }
                | TransportError::ControlChannelUnavailable
        )
    )
}

/// 对端正常结束或连接断开：不再额外弹错误提示，由 `Disconnected` 表达。
fn is_expected_session_end(error: &EngineError) -> bool {
    matches!(error, EngineError::PeerBye { .. }) || is_connection_closed(error)
}

fn session_end_detail(error: &EngineError) -> String {
    match error {
        EngineError::PeerBye { .. } => "对端结束会话".to_owned(),
        _ if is_connection_closed(error) => "连接断开".to_owned(),
        _ => error.to_string(),
    }
}

/// 拨号失败的用户面说明：对端离线时 QUIC 只给 `timed out`，直接抛给状态行
/// 既不可读也不可操作；其余失败（配置 / 版本不符等）保留原始原因便于排查。
fn connect_failure_detail(error: &TransportError) -> String {
    match error {
        TransportError::Connect { reason } | TransportError::ConnectionLost { reason }
            if is_timeout_reason(reason) =>
        {
            CONNECT_TIMEOUT_DETAIL.to_owned()
        }
        other => other.to_string(),
    }
}

fn is_timeout_reason(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    reason.contains("timed out") || reason.contains("timeout")
}

fn expected_end_stop(error: &EngineError) -> SessionStop {
    if matches!(error, EngineError::PeerBye { .. }) {
        SessionStop::PeerEnded
    } else {
        SessionStop::ConnectionLost
    }
}

fn peer_fault_detail(fault: &Fault) -> String {
    let prefix = if fault.code == FaultCode::Busy {
        "对端忙"
    } else {
        "对端拒绝"
    };
    format!("{prefix}：{}", fault.detail)
}

fn mismatch_detail(state: GateState) -> String {
    match state {
        GateState::Cooling { remaining, .. } => format!(
            "短码不一致，配对被拒绝；冷却 {:.0} 秒",
            remaining.as_secs_f64()
        ),
        GateState::Ready => "短码不一致，配对被拒绝".to_owned(),
    }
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
