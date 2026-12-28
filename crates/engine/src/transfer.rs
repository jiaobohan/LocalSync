//! M5 文件传输：拉取执行器与服务端只读文件源。
//!
//! 规格：`doc/Protocol.md` 第六节、`doc/Design.md`「传输与执行」「协议与对端输入校验」、
//! `doc/Database.md` 第三节（拉取落盘事务）。
//!
//! 分工：
//! - `fs` 负责路径校验、临时文件、哈希校验、原子替换与 mtime；
//! - `transport` 负责每文件一条数据流与帧上限；
//! - 本模块只编排 `FileOpen/Accept/Done/Abort`、续传协商、剩余空间检查，
//!   并把成功结果写入 `sync_state`（与 `sync_log` 计数同事务）。
//!
//! M6 起本模块还执行严格 / 宽松的完整会话：覆盖前入回收站、严格删除、
//! 冲突三选项、类型变化、G2 方向互斥、G3 删除确认与同步后一致性校验。
//! `pull_mapping` 是 M5 兼容入口（跳过 G3）；CLI 使用 [`Engine::sync_mapping`]。
//! M7 起同一会话拆为 [`Engine::prepare_sync`]（预演，零用户数据写入）与
//! [`Engine::execute_sync`]（执行 + 校验），宿主据此把确认与冲突选择变成事件 / 命令往返。

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::{Read as _, Seek as _, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
};

use localsync_diff::{
    Action, ChangeSide, CompareMode, ConflictChoice, DiffClass, IgnoreScope, MappingPlan,
    PlanSummary, PlannedItem,
};
use localsync_fs::{
    FileSink, FsError, MAX_FILE_BYTES, PullTarget, archive_conflict, cleanup_stale_temps,
    ensure_directory, file_stamp, list_trash, move_to_trash, remove_trash, restore_from_trash,
};
use localsync_platform as platform;
use localsync_proto::{
    Capabilities, Digest, Fault, FaultCode, FileAbort, FileAccept, FileDone, FileOpen,
    MAX_FILE_CHUNK_BYTES, ManifestEntry, MappingId, Msg, PathBytes, PathKey, SyncMode,
};
use localsync_store::{BaselineRecord, BaselineStatus, NewTrashEntry, Store, SyncLogId};
use localsync_transport::Session;

use localsync_store::HashCacheEntry;

use crate::{
    Engine, EngineError, HookPoint, Result,
    cancel::CancelToken,
    durability::Durability,
    engine::{SyncLeaseGuard, SyncPhase, truncate_detail},
    local::LocalSnapshot,
};

/// 预取窗口深度（文件数）。
///
/// 只为盖住一次控制往返 + 落盘收尾的时间，不需要更大：数据仍按文件串行发送，
/// 窗口太深只会让中止时要清理的请求变多。
const PIPELINE_DEPTH: usize = 4;

/// 本轮失败后清理预取时，等待对方响应的上限。
///
/// 正常情况对方已经在发数据，响应是排队的；超时只用于对方也已出错、
/// 不会再回 `FileAccept` 的情况——宁可慢 3 秒，也不能挂死在一轮失败上。
const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// 已发出 `FileOpen`、还没消费的文件。
#[derive(Debug)]
struct PendingFile {
    /// 计划项序号：窗口队首必须与当前项一致，否则请求与响应已经对不上。
    plan_index: usize,
    entry: ManifestEntry,
    digest: Digest,
    target: PullTarget,
    directory_id: i64,
}

/// 一条计划项的请求状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CurrentRequest {
    /// `FileOpen` 已发出，窗口队首就是本项。
    Queued,
    /// 不能预取：走现场路径（`pull_file_inline`，含续传重试）。
    Inline,
    /// 目录 / 非拉取动作，没有文件请求。
    NotAFile,
}

/// 预取候选的处理结果。
#[derive(Debug)]
enum QueueOutcome {
    /// 请求已发出。
    Queued(Box<PendingFile>),
    /// 直通项（目录 / 非拉取动作），不占窗口。
    Skip,
    /// 栅栏：是文件拉取但不能预取，从这里开始停止预取。
    Fence,
}

/// 单次拉取进度。每收到一块回调一次；路径是协议原始字节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullProgress {
    /// 当前文件。
    pub path: PathBytes,
    /// 已写入字节数（含续传前缀）。
    pub received: u64,
    /// 文件总字节数。
    pub total: u64,
    /// 本次续传起点。
    pub resumed_from: u64,
    /// 当前文件在本次同步中的序号（0 起）；单文件拉取时为 0。
    pub file_index: usize,
    /// 本次同步需要传输的文件总数；0 表示未知（单文件拉取）。
    pub files_total: usize,
    /// 本次同步已完成的整体字节数（含当前文件）。
    pub bytes_done: u64,
    /// 本次同步需要传输的总字节数；0 表示未知（单文件拉取）。
    pub bytes_total: u64,
}

/// 单个文件的拉取结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullOutcome {
    /// 文件路径。
    pub path: PathBytes,
    /// 文件总字节数。
    pub bytes: u64,
    /// 本次实际传输字节数（总长减续传起点）。
    pub transferred: u64,
    /// 续传起点。
    pub resumed_from: u64,
    /// 落盘内容哈希（已校验）。
    pub digest: Digest,
}

/// 严格模式删除确认所需的信息（G3）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletePreview {
    /// 映射。
    pub mapping_id: MappingId,
    /// 本次将被移入回收站的路径（按执行顺序）。
    pub deletions: Vec<PathBytes>,
    /// 本机条目总数，用于 10% 阈值展示。
    pub total_entries: usize,
    /// 是否是该映射的首次严格同步。
    pub first_strict_sync: bool,
}

/// 会话终局（`doc/StateMachine.md` 第六节）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SyncTerminal {
    /// 严格：差异为零；宽松：源端有的本机都有且一致。
    #[default]
    Consistent,
    /// 存在 `KeepLocal` / 未决策冲突留下的待定项。
    Pending,
    /// 同步后一致性校验仍有差异。
    Inconsistent,
    /// 执行期用户取消：已写入项保留，未进入一致性校验。
    Cancelled,
}

/// 一次同步的汇总。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullSummary {
    /// 本次判等口径；`NameOnly` 表示一致性结论未校验内容。
    pub compare: CompareMode,
    /// 拉取的文件数。
    pub pulled_files: u64,
    /// 本次传输的字节数。
    pub pulled_bytes: u64,
    /// 其中从临时文件续传的文件数。
    pub resumed_files: u64,
    /// 创建的目录数。
    pub created_dirs: u64,
    /// 宽松模式保留的本机独有条目数。
    pub retained_local: u64,
    /// 移入回收站的文件数。
    pub deleted_files: u64,
    /// 移入回收站的目录数。
    pub deleted_dirs: u64,
    /// 移入回收站的总字节数。
    pub deleted_bytes: u64,
    /// 归档到 `.localsync/conflicts/` 的条目数（`KeepBoth`）。
    pub archived_conflicts: u64,
    /// 已处理的冲突数（`KeepRemote` / `KeepBoth` / `KeepLocal`）。
    pub conflicts_resolved: u64,
    /// 未决策冲突 / 待定条目数。
    pub pending: u64,
    /// 折叠碰撞条目数。
    pub collisions: u64,
    /// 同步后一致性校验的差异数（不含待定项）。
    pub verify_diff: u64,
    /// 会话终局。
    pub terminal: SyncTerminal,
}

/// 预演结果：已完成全扫、清单拉取与计划，等待用户确认 / 选择后再执行。
///
/// 预演不写用户数据；`remote` 是预演时固定下来的源端清单，执行时按它重新
/// 应用冲突选择，避免预览与执行之间源端变化导致动作与展示不一致。
#[derive(Debug, Clone)]
pub struct PreparedSync {
    /// 映射。
    pub mapping_id: MappingId,
    /// 本次同步模式。
    pub mode: SyncMode,
    /// 本次判等口径（`Hash` 默认；`NameOnly` 为界面「按名称比较」）。
    pub compare: CompareMode,
    /// 预设计划（未应用用户选择，冲突保持为 `Conflict`）。
    pub plan: MappingPlan,
    /// 本机条目总数（G3 阈值展示用）。
    pub total_entries: usize,
    /// 是否是该映射的首次严格同步。
    pub first_strict_sync: bool,
    /// 预演时固定的本机快照（执行时不再重扫）。
    local: Arc<LocalSnapshot>,
    /// 预演时固定的源端清单（与引擎的清单缓存共享，未变化时无需重传）。
    remote: Arc<Vec<ManifestEntry>>,
    /// 同步方向租约存活令牌；预演结果丢弃时自动释放。
    lease: Option<SyncLeaseGuard>,
}

impl PreparedSync {
    /// G3 需要确认时返回待删清单；宽松模式或未触发阈值时返回 `None`。
    ///
    /// 阈值与 `doc/StateMachine.md` 第五节一致：首次严格同步，或待删条目
    /// 超过 100，或超过本机条目总数的 10%。
    #[must_use]
    pub fn delete_preview(&self) -> Option<DeletePreview> {
        if self.mode != SyncMode::Strict {
            return None;
        }
        let deletions: Vec<PathBytes> = self
            .plan
            .items
            .iter()
            .filter(|item| item.action == Action::TrashLocal)
            .filter_map(|item| item.local.as_ref().map(|local| local.path.clone()))
            .collect();
        let need_confirm = self.first_strict_sync
            || deletions.len() > 100
            || deletions.len().saturating_mul(10) > self.total_entries;
        need_confirm.then_some(DeletePreview {
            mapping_id: self.mapping_id,
            deletions,
            total_entries: self.total_entries,
            first_strict_sync: self.first_strict_sync,
        })
    }

    /// 预设计划的统计（界面展示 / 日志用）。
    #[must_use]
    pub fn plan_summary(&self) -> PlanSummary {
        self.plan.summary
    }
}

enum PullAttempt {
    Done(PullOutcome),
    RetryFull,
}

impl Engine {
    /// 拉取单个文件。
    ///
    /// 调用方负责确认该条目允许拉取（`diff` 的 `Pull`）。本方法自行完成
    /// 路径校验、续传协商、数据流接收、哈希校验、原子替换与基线事务。
    pub async fn pull_file(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        entry: &ManifestEntry,
        log_id: Option<SyncLogId>,
        progress: &mut dyn FnMut(PullProgress),
    ) -> Result<PullOutcome> {
        let mapping = self.authorize_mapping(session, mapping_id)?;
        let directory_id = mapping
            .local_directory_id
            .ok_or(EngineError::MappingNotAccepted(mapping_id))?;
        let root = platform::root_from_bytes(&mapping.local_root)?;
        // 每轮同步开头已经清理过一次；这里只在直调单文件接口时按间隔兜底，
        // 避免每个文件都递归扫一遍 `.localsync/tmp`（小文件场景下是纯开销）。
        self.cleanup_stale_temps_occasionally(&root);

        // 单文件入口没有整轮可以摊平持久化，收尾时等这一件的 fsync 完成。
        let mut durability = Durability::default();
        let outcome = self
            .pull_file_inline(
                session,
                mapping_id,
                directory_id,
                &root,
                entry,
                log_id,
                &CancelToken::never(),
                progress,
                &mut durability,
            )
            .await;
        let now_ms = self.now_ms();
        let flushed = durability.flush(self.store_mut(), now_ms).await;
        match outcome {
            Ok(outcome) => {
                flushed?;
                Ok(outcome)
            }
            Err(error) => Err(error),
        }
    }

    /// 单文件拉取的完整流程（含续传重试）；持久化登记进调用方的队列。
    ///
    /// 映射授权与根路径由调用方给出：整轮同步里这些值只解析一次，
    /// 不必每个文件都查一次库。
    #[allow(clippy::too_many_arguments)]
    async fn pull_file_inline(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        directory_id: i64,
        root: &Path,
        entry: &ManifestEntry,
        log_id: Option<SyncLogId>,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(PullProgress),
        durability: &mut Durability,
    ) -> Result<PullOutcome> {
        if entry.is_dir() {
            return Err(EngineError::TransferState {
                detail: "目录条目不能按文件拉取".to_owned(),
            });
        }
        if entry.size > MAX_FILE_BYTES {
            return Err(EngineError::FileTooLarge {
                size: entry.size,
                max: MAX_FILE_BYTES,
            });
        }
        let digest = entry.hash.ok_or_else(|| EngineError::TransferState {
            detail: "文件条目缺少哈希".to_owned(),
        })?;

        let mut retried = false;
        loop {
            let target = PullTarget::prepare(root, mapping_id, &entry.path)?;
            let resume_len = target.resume_len();
            let known_size =
                if self.capabilities().contains(Capabilities::RESUME_OFFSET) && resume_len > 0 {
                    Some(resume_len)
                } else {
                    None
                };
            self.send_file_open(session, mapping_id, entry, known_size)
                .await?;
            match self
                .receive_file(
                    session,
                    mapping_id,
                    directory_id,
                    entry,
                    digest,
                    target,
                    known_size,
                    log_id,
                    cancel,
                    progress,
                    durability,
                )
                .await?
            {
                PullAttempt::Done(outcome) => return Ok(outcome),
                PullAttempt::RetryFull if !retried => {
                    retried = true;
                }
                PullAttempt::RetryFull => {
                    return Err(EngineError::Fs(FsError::DigestMismatch {
                        path: entry.path.display_lossy(),
                    }));
                }
            }
        }
    }

    /// 发送一条 `FileOpen`。流水线拉取在收到对方数据之前就发出后续请求。
    async fn send_file_open(
        &self,
        session: &Session,
        mapping_id: MappingId,
        entry: &ManifestEntry,
        known_size: Option<u64>,
    ) -> Result<()> {
        session
            .send_message(&Msg::FileOpen(FileOpen {
                mapping_id,
                path: entry.path.clone(),
                known_size,
            }))
            .await?;
        Ok(())
    }

    /// 等 `FileAccept`、收数据、校验并落盘；调用前 `FileOpen` 必须已经发出。
    #[allow(clippy::too_many_arguments)]
    async fn receive_file(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        directory_id: i64,
        entry: &ManifestEntry,
        digest: Digest,
        target: PullTarget,
        known_size: Option<u64>,
        log_id: Option<SyncLogId>,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(PullProgress),
        durability: &mut Durability,
    ) -> Result<PullAttempt> {
        let accept = loop {
            match session.recv_message().await? {
                Msg::FileAccept(accept) => break accept,
                // 事件可随时到达：不占请求槽，记下过期后继续等同一个响应。
                Msg::MappingsChanged(_) => {
                    self.note_peer_listing_stale();
                }
                Msg::PeerNameChanged(change) => {
                    self.note_peer_name_changed(session.peer_device_id(), change.device_name);
                }
                // 对端可能在本机拉取期间发起一次列表刷新：照常回列表，
                // 不能把它的请求当成 `FileAccept`。
                Msg::MappingsGet(_) => {
                    let listing = self.build_listing(session.peer_device_id())?;
                    session.send_message(&Msg::MappingsListing(listing)).await?;
                }
                Msg::TransferOffer(offer) => {
                    crate::direct::reject_offer_busy(session, offer.transfer_id).await?;
                }
                Msg::TransferAccepted(_)
                | Msg::TransferRejected(_)
                | Msg::TransferFileStart(_)
                | Msg::TransferFileDone(_)
                | Msg::TransferAbort(_) => {}
                Msg::FileAbort(abort) => {
                    return Err(EngineError::PeerFileAbort {
                        code: abort.code,
                        detail: abort.detail,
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
                Msg::PairConfirm(confirm) => {
                    return Err(EngineError::PeerPairConfirm {
                        code_hash: confirm.code_hash,
                    });
                }
                other => {
                    return Err(EngineError::Protocol(format!(
                        "等待 FileAccept 时收到 {}",
                        other.kind()
                    )));
                }
            }
        };

        // 服务端只能给同一份内容；offset 只能是从头或本端声明的续传长度。
        if accept.total_size != entry.size || accept.digest != digest {
            reject_incoming_stream(
                session,
                FaultCode::Internal,
                "FileAccept 的大小或哈希与清单不符",
            )
            .await;
            return Err(EngineError::Protocol(
                "FileAccept 的大小或哈希与清单不符".to_owned(),
            ));
        }
        if accept.offset > accept.total_size {
            reject_incoming_stream(session, FaultCode::Internal, "FileAccept.offset 超过总长")
                .await;
            return Err(EngineError::Protocol(
                "FileAccept.offset 超过总长".to_owned(),
            ));
        }
        if accept.offset != 0 && known_size != Some(accept.offset) {
            reject_incoming_stream(
                session,
                FaultCode::Internal,
                "FileAccept.offset 与请求的续传长度不符",
            )
            .await;
            return Err(EngineError::Protocol(
                "FileAccept.offset 与请求的续传长度不符".to_owned(),
            ));
        }
        if !self.capabilities().contains(Capabilities::RESUME_OFFSET) && accept.offset != 0 {
            reject_incoming_stream(
                session,
                FaultCode::Internal,
                "未协商 RESUME_OFFSET 却收到非零 offset",
            )
            .await;
            return Err(EngineError::Protocol(
                "未协商 RESUME_OFFSET 却收到非零 offset".to_owned(),
            ));
        }

        let available_path = target
            .target()
            .parent()
            .map_or_else(|| target.root().to_path_buf(), Path::to_path_buf);
        let available = platform::available_space(&available_path)?;
        let needed = accept.total_size.saturating_sub(accept.offset);
        if available < needed {
            reject_incoming_stream(session, FaultCode::Internal, "剩余空间不足").await;
            return Err(EngineError::NotEnoughSpace { needed, available });
        }

        let sink = match FileSink::begin(
            target,
            accept.total_size,
            accept.offset,
            accept.digest,
            accept.mtime_ns,
        ) {
            Ok(sink) => sink,
            Err(error) => {
                reject_incoming_stream(session, FaultCode::Internal, &error.to_string()).await;
                return Err(error.into());
            }
        };
        let mut sink = sink;
        let mut stream = session.accept_data_stream().await?;

        progress(PullProgress {
            path: entry.path.clone(),
            received: sink.received(),
            total: accept.total_size,
            resumed_from: accept.offset,
            file_index: 0,
            files_total: 0,
            bytes_done: sink.received(),
            bytes_total: 0,
        });

        // 帧缓冲区跨帧复用：数据面每帧最大 1 MiB，逐帧分配 + 清零在批量拉取时
        // 是纯开销（`recv_frame_into` 只增不减容量）。进度仍按帧回调：1 MiB 是
        // 中断 / 续传用例依赖的粒度，再粗会让“收到 1 MiB 后断开”无法触发。
        let mut frame = Vec::new();
        loop {
            // 只停在帧边界：已写入的字节完整落在临时文件里，目标路径没有半文件。
            // 内容已经全部收完（只剩 EOF）时不在取消：按正常路径原子替换，
            // 下一次文件边界再停，避免为一件已完成的内容丢掉整份临时文件。
            if cancel.is_cancelled() && sink.received() < sink.total_size() {
                // 与断线 / 杀进程一致：保留临时前缀供下一轮续传。
                if sink.keep().is_err() {
                    // 保留失败不影响取消结论；下一轮会因前缀不符重新拉取。
                }
                let _ = send_file_abort(session, FaultCode::Aborted, "用户取消同步").await;
                stream.reset();
                return Err(EngineError::SyncCancelled);
            }
            let len = match stream.recv_frame_into(&mut frame).await {
                Ok(frame) => frame,
                Err(error) => {
                    if sink.keep().is_err() {
                        // 保留临时文件失败不影响主错误；临时文件仍可能在。
                    }
                    let _ = send_file_abort(session, FaultCode::Internal, &error.to_string()).await;
                    return Err(error.into());
                }
            };
            let Some(len) = len else {
                break;
            };
            if let Err(error) = sink.write(&frame[..len]) {
                let _ = sink.discard();
                let _ = send_file_abort(session, FaultCode::Internal, &error.to_string()).await;
                return Err(error.into());
            }
            progress(PullProgress {
                path: entry.path.clone(),
                received: sink.received(),
                total: accept.total_size,
                resumed_from: accept.offset,
                file_index: 0,
                files_total: 0,
                bytes_done: sink.received(),
                bytes_total: 0,
            });
        }

        self.hit(HookPoint::FileBeforeFinalize)?;
        let target_path = sink.target().to_path_buf();
        let receipt = match sink.finish() {
            Ok(receipt) => receipt,
            Err(FsError::DigestMismatch { .. }) if accept.offset > 0 => {
                // 临时前缀与源端内容不符（常见于源文件在断点后变化）：删除后从头重来一次。
                let _ = send_file_abort(
                    session,
                    FaultCode::Internal,
                    "续传前缀哈希不符，丢弃临时文件重试",
                )
                .await;
                return Ok(PullAttempt::RetryFull);
            }
            Err(error) => {
                let _ = send_file_abort(session, FaultCode::Internal, &error.to_string()).await;
                return Err(error.into());
            }
        };

        self.hit(HookPoint::FileAfterReplace)?;
        let baseline = BaselineRecord {
            size: receipt.bytes,
            // 用落盘后的真实 mtime：源端纳秒在目标文件系统上可能被截断，
            // 写 `accept.mtime_ns` 会让哈希缓存永远无法命中。
            mtime_ns: receipt.mtime_ns,
            hash: receipt.digest,
            synced_at: self.now_ms(),
            status: BaselineStatus::Synced,
            pending_since: None,
        };
        let path_key = entry.path.key(self.path_style()?);
        self.store_mut().commit_pull(
            mapping_id,
            path_key.as_bytes(),
            &baseline,
            log_id,
            receipt.bytes.saturating_sub(receipt.resumed_from),
        )?;
        // fsync 与哈希缓存都推迟：本轮后续文件的传输与落盘和刷盘并行，
        // 缓存行必须晚于刷盘成功（见 `durability` 模块文档）。
        durability.queue(
            target_path,
            directory_id,
            path_key.as_bytes().to_vec(),
            HashCacheEntry {
                size: receipt.bytes,
                mtime_ns: receipt.mtime_ns,
                hash: receipt.digest,
            },
        );

        session
            .send_message(&Msg::FileDone(FileDone {
                received_bytes: receipt.bytes.saturating_sub(receipt.resumed_from),
            }))
            .await?;

        Ok(PullAttempt::Done(PullOutcome {
            path: entry.path.clone(),
            bytes: receipt.bytes,
            transferred: receipt.bytes.saturating_sub(receipt.resumed_from),
            resumed_from: receipt.resumed_from,
            digest: receipt.digest,
        }))
    }

    /// 执行一次同步会话：预演（全扫 → 取清单 → 计划）→ G3 确认 → 执行 → 校验。
    ///
    /// `confirm` 是 G3 的用户确认回调；严格模式首次同步或待删条目超过阈值时调用，
    /// 返回 `false` 即取消（不做任何写操作）。`choices` 只对冲突生效；未提供选择的
    /// 冲突会落为待定，绝不默认覆盖。
    ///
    /// 界面接入应改用 [`Self::prepare_sync`] + [`Self::execute_sync`]，把确认与
    /// 冲突选择变成事件 / 命令往返；本方法是 CLI 的兼容入口。
    #[allow(clippy::too_many_arguments)]
    pub async fn sync_mapping(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        mode: SyncMode,
        choices: &HashMap<PathKey, ConflictChoice>,
        default_choice: Option<ConflictChoice>,
        log_id: Option<SyncLogId>,
        confirm: &mut dyn FnMut(&DeletePreview) -> bool,
        progress: &mut dyn FnMut(PullProgress),
    ) -> Result<PullSummary> {
        let prepared = self.prepare_sync(session, mapping_id, mode).await?;
        if let Some(preview) = prepared.delete_preview()
            && !confirm(&preview)
        {
            self.cancel_sync(&prepared);
            return Err(EngineError::SyncCancelled);
        }
        self.execute_sync(session, prepared, choices, default_choice, log_id, progress)
            .await
    }

    /// 预演一次同步：全扫本机 → 强制拉取完整清单 → 生成计划，返回可展示的结果。
    ///
    /// **不写用户数据**：只允许扫描缓存、代数与清单摘要落库。严格模式在此抢占
    /// 方向租约；取消时调用 [`Self::cancel_sync`]，执行结束会自动释放。
    pub async fn prepare_sync(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        mode: SyncMode,
    ) -> Result<PreparedSync> {
        self.prepare_sync_with(session, mapping_id, mode, CompareMode::Hash)
            .await
    }

    /// 同 [`Self::prepare_sync`]，并指定本次判等口径。
    ///
    /// `CompareMode::NameOnly` 只影响"双方同路径"如何判等，不改变扫描、清单交换、
    /// 方向租约与删除规则；执行与同步后校验沿用同一口径。
    pub async fn prepare_sync_with(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        mode: SyncMode,
        compare: CompareMode,
    ) -> Result<PreparedSync> {
        let lease = self.begin_sync(session, mapping_id)?;
        match self
            .prepare_sync_inner(session, mapping_id, mode, compare)
            .await
        {
            Ok(mut prepared) => {
                prepared.lease = Some(lease);
                Ok(prepared)
            }
            Err(error) => {
                self.end_sync(mapping_id);
                Err(error)
            }
        }
    }

    async fn prepare_sync_inner(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        mode: SyncMode,
        compare: CompareMode,
    ) -> Result<PreparedSync> {
        self.authorize_mapping(session, mapping_id)?;
        // G1：扫描不完整时 refresh_local 直接失败，绝不基于残缺视图删除。
        let snapshot = self.refresh_local(mapping_id)?;
        let (_, remote) = self
            .fetch_manifest_with_entries(session, mapping_id)
            .await?;
        self.set_sync_phase(mapping_id, SyncPhase::Planning);
        // 预演阶段还没有用户选择：冲突保留为 Conflict，执行前再按选择重算。
        let plan = self.plan_from_entries(
            mapping_id,
            &snapshot.entries,
            remote.as_slice(),
            mode,
            &HashMap::<PathKey, ConflictChoice>::new(),
            None,
            compare,
        )?;
        let first_strict_sync =
            mode == SyncMode::Strict && !self.store().has_successful_strict_sync(mapping_id)?;
        // G3 的 10% 阈值只看会参与计划的条目：被忽略的内容既不会被删除，
        // 也不应抬高分母稀释删除比例。
        let style = self.path_style()?;
        let ignores = self.ignore_set(mapping_id)?;
        let keys: Vec<PathKey> = snapshot
            .entries
            .iter()
            .map(|entry| entry.path.key(style))
            .collect();
        let scopes = ignores.scopes(keys.iter());
        let total_entries = snapshot
            .entries
            .iter()
            .zip(&keys)
            .filter(
                |(entry, key)| match scopes.get(*key).copied().unwrap_or(IgnoreScope::None) {
                    IgnoreScope::Ignored => false,
                    IgnoreScope::AncestorOfIgnored => !entry.is_dir(),
                    IgnoreScope::None => true,
                },
            )
            .count();
        Ok(PreparedSync {
            mapping_id,
            mode,
            compare,
            plan,
            total_entries,
            first_strict_sync,
            local: Arc::new(snapshot),
            remote,
            lease: None,
        })
    }

    /// 取消预演结果并释放同步方向租约（未执行时使用）。
    pub fn cancel_sync(&mut self, prepared: &PreparedSync) {
        self.end_sync(prepared.mapping_id);
    }

    /// 中止尚未完成的预演并释放同步方向租约。
    ///
    /// 宿主在等待预演时收到断开命令，会直接丢弃 `prepare_sync` 的 future；
    /// 此时没有 `PreparedSync` 可交给 [`Self::cancel_sync`]，需要这个入口清掉
    /// 已经占用的方向租约（严格 / 宽松共用）。预演不写用户数据，中途丢弃
    /// future 不会留下半完成状态。`_mode` 保留用于调用方兼容。
    pub fn abort_prepare(&mut self, mapping_id: MappingId, _mode: SyncMode) {
        self.end_sync(mapping_id);
    }

    /// 执行预演结果：按用户选择重新生成计划 → 执行 → 校验。
    ///
    /// 无论成功失败，同步方向租约都在返回前释放。CLI 与测试使用这个入口；
    /// 宿主改用 [`Self::execute_sync_with_cancel`]，以便执行期间响应用户取消。
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_sync(
        &mut self,
        session: &Session,
        prepared: PreparedSync,
        choices: &HashMap<PathKey, ConflictChoice>,
        default_choice: Option<ConflictChoice>,
        log_id: Option<SyncLogId>,
        progress: &mut dyn FnMut(PullProgress),
    ) -> Result<PullSummary> {
        self.execute_sync_with_cancel(
            session,
            prepared,
            choices,
            default_choice,
            log_id,
            &CancelToken::never(),
            progress,
        )
        .await
    }

    /// 同 [`Self::execute_sync`]，并在文件 / 帧边界响应协作式取消。
    ///
    /// 取消语义与断线一致（`doc/StateMachine.md`「失败与中断」）：
    /// - 已完成文件不回滚，基线已提交，下一轮预演只看到剩余差异；
    /// - 当前文件不落盘，已写入的临时前缀保留供续传；
    /// - 预取窗口与在途流在返回前收尾，不把残留响应留给下一条 `FileOpen`；
    /// - 跳过一致性校验，终局为 [`SyncTerminal::Cancelled`]，由宿主记
    ///   `sync_log.status = 3` + 可读原因。
    ///
    /// 令牌命中后不立即返回，而是走普通错误路径退出，因此同步方向租约、
    /// 落盘屏障与日志计数仍按原有顺序收尾。
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_sync_with_cancel(
        &mut self,
        session: &Session,
        prepared: PreparedSync,
        choices: &HashMap<PathKey, ConflictChoice>,
        default_choice: Option<ConflictChoice>,
        log_id: Option<SyncLogId>,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(PullProgress),
    ) -> Result<PullSummary> {
        let mapping_id = prepared.mapping_id;
        let result = self
            .execute_sync_inner(
                session,
                &prepared,
                choices,
                default_choice,
                log_id,
                cancel,
                progress,
            )
            .await;
        self.end_sync(mapping_id);
        result
    }

    /// M5 兼容入口：不做 G3 交互，严格模式会直接执行删除。
    ///
    /// CLI 必须使用 [`Engine::sync_mapping`] 并接入确认回调；这个方法只供已自行
    /// 取得用户确认的调用方与测试使用。
    pub async fn pull_mapping(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        mode: SyncMode,
        choices: &HashMap<PathKey, ConflictChoice>,
        log_id: Option<SyncLogId>,
        progress: &mut dyn FnMut(PullProgress),
    ) -> Result<PullSummary> {
        let mut confirm = |_preview: &DeletePreview| true;
        self.sync_mapping(
            session,
            mapping_id,
            mode,
            choices,
            None,
            log_id,
            &mut confirm,
            progress,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_sync_inner(
        &mut self,
        session: &Session,
        prepared: &PreparedSync,
        choices: &HashMap<PathKey, ConflictChoice>,
        default_choice: Option<ConflictChoice>,
        log_id: Option<SyncLogId>,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(PullProgress),
    ) -> Result<PullSummary> {
        let mapping = self.authorize_mapping(session, prepared.mapping_id)?;
        let mapping_id = prepared.mapping_id;
        // 目录 id 只用于基线 / 哈希缓存写入；只有真的拉取文件时才必须有值。
        let directory_id = mapping.local_directory_id;
        let mode = prepared.mode;
        let root = platform::root_from_bytes(&mapping.local_root)?;
        let style = self.path_style()?;
        self.recover_mapping_trash(mapping_id, &root, style)?;
        let _ = cleanup_stale_temps(&root);
        self.cleanup_expired_trash(mapping_id, &root)?;

        // 用户选择在执行前才确定：用预演时固定的本机快照与源端清单重新生成动作。
        let plan = self.plan_from_entries(
            mapping_id,
            &prepared.local.entries,
            prepared.remote.as_slice(),
            mode,
            choices,
            default_choice,
            prepared.compare,
        )?;

        self.set_sync_phase(mapping_id, SyncPhase::Executing);
        let mut baselines = self.baselines(mapping_id)?;
        let mut summary = PullSummary {
            compare: prepared.compare,
            ..PullSummary::default()
        };
        // 被保留 / 未决策 / 碰撞的目录，其子树不得单独执行：否则严格模式会在
        // 父目录待定的同时还把里面的文件删掉。子树在 `Verify` 里按前缀排除。
        let blocked: Vec<Vec<u8>> = plan
            .items
            .iter()
            .filter(|item| {
                matches!(
                    item.action,
                    Action::Conflict | Action::MarkPending | Action::SkipCollision
                )
            })
            .map(|item| item.key.as_bytes().to_vec())
            .collect();
        // 整体进度：只统计真正会写入文件的动作，目录创建不占文件数。
        let transfer_bytes_total = plan
            .items
            .iter()
            .filter(|item| !is_blocked_descendant(item.key.as_bytes(), &blocked))
            .filter(|item| {
                matches!(
                    item.action,
                    Action::Pull | Action::PullOverwrite | Action::PullAfterArchivingLocal
                )
            })
            .filter_map(|item| item.remote.as_ref())
            .filter(|remote| !remote.is_dir())
            .map(|remote| remote.size)
            .sum::<u64>();
        let transfer_files_total = plan
            .items
            .iter()
            .filter(|item| !is_blocked_descendant(item.key.as_bytes(), &blocked))
            .filter(|item| {
                matches!(
                    item.action,
                    Action::Pull | Action::PullOverwrite | Action::PullAfterArchivingLocal
                )
            })
            .filter(|item| item.remote.as_ref().is_some_and(|remote| !remote.is_dir()))
            .count();
        self.reset_pipeline_watermark();
        // 本轮所有落盘文件共用一个持久化队列：fsync 与后续文件并行，校验前统一收口。
        let mut durability = Durability::default();
        // 预取窗口与「当前项」一一对应：head 就是本轮要消费的那一件。
        let mut inflight: VecDeque<PendingFile> = VecDeque::new();
        // Android 的媒体库刷新：本轮真正写入过的绝对路径交给扫描，
        // 删除过的路径单独按行清理（扫描父目录不会递归删子行）。
        let mut written: Vec<PathBuf> = Vec::new();
        let mut removed: Vec<PathBuf> = Vec::new();
        let run = self
            .run_plan(
                session,
                mapping_id,
                directory_id,
                &root,
                &plan.items,
                &blocked,
                transfer_bytes_total,
                transfer_files_total,
                prepared.compare,
                log_id,
                cancel,
                &mut baselines,
                &mut summary,
                &mut durability,
                &mut inflight,
                &mut written,
                &mut removed,
                progress,
            )
            .await;
        // 取消或中途失败也照做：已经落盘 / 移入回收站的文件同样要反映到媒体库。
        localsync_platform::media::scan(&written);
        localsync_platform::media::removed(&removed);
        if run.is_err() {
            // 本轮失败 / 取消：把已发送的预取请求清空，会话仍可继续使用。
            self.drain_inflight(session, &mut inflight).await;
        }
        let cancelled = match run {
            Ok(()) => cancel.is_cancelled(),
            Err(EngineError::SyncCancelled) => true,
            // 退出时宿主先关端点：在途流会先报传输错误。用户意图已经表达，
            // 按停止收尾（已写的临时前缀仍由错误路径保留）。
            Err(EngineError::Transport(_)) if cancel.is_cancelled() => true,
            Err(error) => return Err(error),
        };

        // 持久化屏障：本轮全部文件落盘后才允许报告成功与做一致性校验。
        // 校验依赖哈希缓存（见 `durability` 模块文档），顺序不能颠倒。
        // 取消也走这道屏障：已完成的文件必须真正落盘，缓存才与内容对齐。
        let now_ms = self.now_ms();
        durability.flush(self.store_mut(), now_ms).await?;
        if cancelled {
            // 取消不进入校验：已完成文件已落盘、基线已提交，下一次预演自然
            // 看到剩余差异。日志仍记录本轮处理过的冲突 / 待定数。
            if let Some(log_id) = log_id {
                self.store_mut().add_sync_totals(
                    log_id,
                    summary.conflicts_resolved,
                    summary.pending,
                )?;
            }
            summary.terminal = SyncTerminal::Cancelled;
            return Ok(summary);
        }
        self.hit(HookPoint::SyncBeforeVerify)?;
        self.set_sync_phase(mapping_id, SyncPhase::Verifying);
        summary.verify_diff = self
            .verify_mapping(session, mapping_id, mode, prepared.compare)
            .await?;
        // 校验期间到达的取消：校验只读，不再丢弃结果，但终局仍记“用户停止”。
        summary.terminal = if cancel.is_cancelled() {
            SyncTerminal::Cancelled
        } else if summary.verify_diff > 0 {
            SyncTerminal::Inconsistent
        } else if summary.pending > 0 {
            SyncTerminal::Pending
        } else {
            SyncTerminal::Consistent
        };

        if let Some(log_id) = log_id {
            self.store_mut().add_sync_totals(
                log_id,
                summary.conflicts_resolved,
                summary.pending,
            )?;
        }
        Ok(summary)
    }

    /// 按计划顺序执行条目，并在可能时预取后续文件请求。
    ///
    /// 预取不改变任何本机副作用：只提前发 `FileOpen`，落盘、回收站、归档仍按计划
    /// 顺序执行。窗口只覆盖「紧接当前项之后、连续可预取」的文件：
    ///
    /// - 目录与非拉取动作直通，不占窗口；
    /// - 带续传前缀的文件是**栅栏**：不预取，留给现场请求。续传前缀哈希不符时要
    ///   整文件重试，重试会重新发一条 `FileOpen`；只有栅栏保证重试时窗口为空，
    ///   `FileOpen` / `FileAccept` 的先进先出对应才不会被打破；
    /// - 仅当双方都声明 `PIPELINED_TRANSFER` 时启用（对端未声明就退回逐文件往返）。
    #[allow(clippy::too_many_arguments)]
    async fn run_plan(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        directory_id: Option<i64>,
        root: &Path,
        items: &[PlannedItem],
        blocked: &[Vec<u8>],
        transfer_bytes_total: u64,
        transfer_files_total: usize,
        compare: CompareMode,
        log_id: Option<SyncLogId>,
        cancel: &CancelToken,
        baselines: &mut HashMap<PathKey, localsync_diff::Baseline>,
        summary: &mut PullSummary,
        durability: &mut Durability,
        inflight: &mut VecDeque<PendingFile>,
        written: &mut Vec<PathBuf>,
        removed: &mut Vec<PathBuf>,
        progress: &mut dyn FnMut(PullProgress),
    ) -> Result<()> {
        let mut prefetch_cursor = 0usize;
        let mut transfer_file_index = 0usize;
        let mut transfer_bytes_done = 0u64;
        for (index, item) in items.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(EngineError::SyncCancelled);
            }
            if is_blocked_descendant(item.key.as_bytes(), blocked) {
                continue;
            }
            let request = self
                .prepare_current(
                    session,
                    mapping_id,
                    directory_id,
                    root,
                    item,
                    index,
                    inflight,
                )
                .await?;
            // 现场路径要求窗口为空（续传重试要按顺序重发 `FileOpen`），
            // 所以栅栏项这一轮不补窗口。
            if request != CurrentRequest::Inline {
                self.prefetch(
                    session,
                    mapping_id,
                    directory_id,
                    root,
                    items,
                    blocked,
                    index,
                    &mut prefetch_cursor,
                    inflight,
                )
                .await?;
            }
            match item.action {
                Action::Pull => {
                    let remote =
                        item.remote
                            .as_ref()
                            .ok_or_else(|| EngineError::TransferState {
                                detail: "Pull 条目缺少源端数据".to_owned(),
                            })?;
                    {
                        let mut wrapped = |update: PullProgress| {
                            let mut update = update;
                            update.file_index = transfer_file_index;
                            update.files_total = transfer_files_total;
                            update.bytes_done = transfer_bytes_done.saturating_add(update.received);
                            update.bytes_total = transfer_bytes_total;
                            progress(update);
                        };
                        self.pull_remote(
                            session,
                            mapping_id,
                            directory_id,
                            root,
                            remote,
                            request,
                            log_id,
                            cancel,
                            &mut wrapped,
                            summary,
                            durability,
                            inflight,
                        )
                        .await?;
                    }
                    if !remote.is_dir() {
                        note_media_written(written, root, &remote.path);
                        transfer_file_index = transfer_file_index.saturating_add(1);
                        transfer_bytes_done = transfer_bytes_done.saturating_add(remote.size);
                    }
                }
                Action::PullOverwrite | Action::PullAfterArchivingLocal => {
                    let remote =
                        item.remote
                            .as_ref()
                            .ok_or_else(|| EngineError::TransferState {
                                detail: "覆盖条目缺少源端数据".to_owned(),
                            })?;
                    if let Some(local) = item.local.as_ref() {
                        if item.action == Action::PullAfterArchivingLocal {
                            self.archive_local(root, local, summary)?;
                        } else {
                            self.trash_local(mapping_id, root, local, log_id, summary)?;
                        }
                        note_media_removed(removed, root, &local.path);
                    }
                    {
                        let mut wrapped = |update: PullProgress| {
                            let mut update = update;
                            update.file_index = transfer_file_index;
                            update.files_total = transfer_files_total;
                            update.bytes_done = transfer_bytes_done.saturating_add(update.received);
                            update.bytes_total = transfer_bytes_total;
                            progress(update);
                        };
                        self.pull_remote(
                            session,
                            mapping_id,
                            directory_id,
                            root,
                            remote,
                            request,
                            log_id,
                            cancel,
                            &mut wrapped,
                            summary,
                            durability,
                            inflight,
                        )
                        .await?;
                    }
                    if !remote.is_dir() {
                        note_media_written(written, root, &remote.path);
                        transfer_file_index = transfer_file_index.saturating_add(1);
                        transfer_bytes_done = transfer_bytes_done.saturating_add(remote.size);
                    }
                    if matches!(item.class, DiffClass::Different(ChangeSide::Both)) {
                        summary.conflicts_resolved += 1;
                    }
                }
                Action::TrashLocal => {
                    let local = item
                        .local
                        .as_ref()
                        .ok_or_else(|| EngineError::TransferState {
                            detail: "删除条目缺少本机数据".to_owned(),
                        })?;
                    self.trash_local(mapping_id, root, local, log_id, summary)?;
                    note_media_removed(removed, root, &local.path);
                }
                Action::KeepLocal => {
                    // 宽松模式保留本机独有项。若它曾因冲突处于待定，源端已经
                    // 不存在该路径，待定状态自然消解；删除旧基线，避免源端将来
                    // 重新出现时按"单方修改"静默覆盖本机。
                    if baselines
                        .get(&item.key)
                        .is_some_and(|baseline| baseline.pending)
                    {
                        self.store_mut()
                            .delete_baseline(mapping_id, item.key.as_bytes())?;
                    }
                    summary.retained_local += 1;
                }
                Action::Conflict | Action::MarkPending => {
                    self.mark_pending_item(mapping_id, item)?;
                    summary.pending += 1;
                    if item.action == Action::MarkPending {
                        summary.conflicts_resolved += 1;
                    }
                }
                Action::SkipCollision => summary.collisions += 1,
                Action::Skip => {
                    // 内容已一致但基线缺失 / 过期 / 处于待定时补写：崩溃恢复后下一轮
                    // 仍能正确判断"单方修改 / 双方修改"，待定条目也会在这里自动清除。
                    // 按名称口径没有经过内容校验，**不得**写基线：否则切回哈希口径会把
                    // 未经核对的内容当成"一致版本"，单方修改会被漏判。
                    if compare == CompareMode::Hash
                        && item.class == DiffClass::Same
                        && let Some(local) = item.local.as_ref()
                        && let Some(hash) = local.hash
                        && baselines
                            .get(&item.key)
                            .is_none_or(|baseline| baseline.hash != hash || baseline.pending)
                    {
                        let record = BaselineRecord {
                            size: local.size,
                            mtime_ns: local.mtime_ns,
                            hash,
                            synced_at: self.now_ms(),
                            status: BaselineStatus::Synced,
                            pending_since: None,
                        };
                        self.store_mut()
                            .put_baseline(mapping_id, item.key.as_bytes(), &record)?;
                        baselines.insert(
                            item.key.clone(),
                            localsync_diff::Baseline {
                                size: local.size,
                                mtime_ns: local.mtime_ns,
                                hash,
                                pending: false,
                            },
                        );
                    }
                }
            }
        }
        if cancel.is_cancelled() {
            return Err(EngineError::SyncCancelled);
        }
        Ok(())
    }

    /// 为一条计划项准备 `FileOpen` 请求。
    ///
    /// - [`QueueOutcome::Queued`]：请求已发出（或本项已在窗口里）；
    /// - [`QueueOutcome::Skip`]：目录 / 非拉取动作，直通；
    /// - [`QueueOutcome::Fence`]：是文件拉取但**不可预取**（有续传前缀 / 超限 /
    ///   缺哈希）。必须留给现场路径，且从它开始停止预取——续传失配会整文件重试，
    ///   重试要重新发 `FileOpen`，只有窗口为空时先进先出对应才不会被打破。
    #[allow(clippy::too_many_arguments)]
    async fn queue_request(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        directory_id: Option<i64>,
        root: &Path,
        item: &PlannedItem,
        index: usize,
    ) -> Result<QueueOutcome> {
        let planned_pull = matches!(
            item.action,
            Action::Pull | Action::PullOverwrite | Action::PullAfterArchivingLocal
        );
        let Some(remote) = item.remote.as_ref() else {
            return Ok(QueueOutcome::Skip);
        };
        if !planned_pull || remote.is_dir() {
            return Ok(QueueOutcome::Skip);
        }
        if remote.size > MAX_FILE_BYTES || remote.hash.is_none() {
            return Ok(QueueOutcome::Fence);
        }
        let directory_id = directory_id.ok_or(EngineError::MappingNotAccepted(mapping_id))?;
        // `prepare` 会建父目录与临时目录：本轮本来就要做，提前不影响语义。
        //
        // 失败一律当栅栏而不是报错：预取阶段目标可能暂时不合法——本机同名目录还
        // 没入回收站（类型变化）、父路径此刻还是普通文件（目录 → 文件的类型变化），
        // 这些都要等计划里更早的条目执行完。真正的路径错误由现场路径给出。
        let Ok(target) = PullTarget::prepare(root, mapping_id, &remote.path) else {
            return Ok(QueueOutcome::Fence);
        };
        if target.resume_len() > 0 {
            return Ok(QueueOutcome::Fence);
        }
        self.send_file_open(session, mapping_id, remote, None)
            .await?;
        Ok(QueueOutcome::Queued(Box::new(PendingFile {
            plan_index: index,
            entry: remote.clone(),
            digest: remote.hash.ok_or_else(|| EngineError::TransferState {
                detail: format!("文件条目缺少哈希：{}", remote.path.display_lossy()),
            })?,
            target,
            directory_id,
        })))
    }

    /// 确保当前项的请求已就位；决定本项走窗口还是现场路径。
    #[allow(clippy::too_many_arguments)]
    async fn prepare_current(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        directory_id: Option<i64>,
        root: &Path,
        item: &PlannedItem,
        index: usize,
        inflight: &mut VecDeque<PendingFile>,
    ) -> Result<CurrentRequest> {
        // 目录 / 非拉取动作直通：窗口里的条目属于后续项，这里不做队首比对。
        let planned_pull = matches!(
            item.action,
            Action::Pull | Action::PullOverwrite | Action::PullAfterArchivingLocal
        );
        let is_file_pull =
            planned_pull && item.remote.as_ref().is_some_and(|remote| !remote.is_dir());
        if !is_file_pull {
            return Ok(CurrentRequest::NotAFile);
        }
        if let Some(head) = inflight.front() {
            if head.plan_index == index {
                return Ok(CurrentRequest::Queued);
            }
            let detail = format!(
                "预取窗口与计划顺序失步：当前项 #{index} {}，窗口队首 #{} {}",
                item.remote
                    .as_ref()
                    .map_or("<无源端条目>".to_owned(), |remote| remote
                        .path
                        .display_lossy()),
                head.plan_index,
                head.entry.path.display_lossy()
            );
            return Err(EngineError::TransferState { detail });
        }
        match self
            .queue_request(session, mapping_id, directory_id, root, item, index)
            .await?
        {
            QueueOutcome::Queued(pending) => {
                inflight.push_back(*pending);
                self.note_pipeline_depth(inflight.len());
                Ok(CurrentRequest::Queued)
            }
            QueueOutcome::Skip => Ok(CurrentRequest::NotAFile),
            QueueOutcome::Fence => Ok(CurrentRequest::Inline),
        }
    }

    /// 把预取窗口补满：只覆盖「紧接当前项之后、连续可预取」的文件。
    #[allow(clippy::too_many_arguments)]
    async fn prefetch(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        directory_id: Option<i64>,
        root: &Path,
        items: &[PlannedItem],
        blocked: &[Vec<u8>],
        index: usize,
        cursor: &mut usize,
        inflight: &mut VecDeque<PendingFile>,
    ) -> Result<()> {
        if !self
            .capabilities()
            .contains(Capabilities::PIPELINED_TRANSFER)
            || inflight.len() >= PIPELINE_DEPTH
        {
            return Ok(());
        }
        if *cursor <= index {
            *cursor = index + 1;
        }
        while inflight.len() < PIPELINE_DEPTH && *cursor < items.len() {
            let candidate = &items[*cursor];
            if is_blocked_descendant(candidate.key.as_bytes(), blocked) {
                *cursor += 1;
                continue;
            }
            match self
                .queue_request(session, mapping_id, directory_id, root, candidate, *cursor)
                .await?
            {
                QueueOutcome::Queued(pending) => {
                    inflight.push_back(*pending);
                    self.note_pipeline_depth(inflight.len());
                }
                QueueOutcome::Skip => {}
                QueueOutcome::Fence => break,
            }
            *cursor += 1;
        }
        Ok(())
    }

    /// 消费一条文件拉取项：窗口命中就直接收，否则走现场路径（含续传重试）。
    #[allow(clippy::too_many_arguments)]
    async fn pull_remote(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        directory_id: Option<i64>,
        root: &Path,
        remote: &ManifestEntry,
        request: CurrentRequest,
        log_id: Option<SyncLogId>,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(PullProgress),
        summary: &mut PullSummary,
        durability: &mut Durability,
        inflight: &mut VecDeque<PendingFile>,
    ) -> Result<()> {
        if remote.is_dir() {
            ensure_directory(root, &remote.path)?;
            summary.created_dirs += 1;
            return Ok(());
        }
        let outcome = match request {
            CurrentRequest::Queued => {
                let pending = inflight
                    .pop_front()
                    .ok_or_else(|| EngineError::TransferState {
                        detail: "预取窗口为空但当前项被标记为已排队".to_owned(),
                    })?;
                let attempt = self
                    .receive_file(
                        session,
                        mapping_id,
                        pending.directory_id,
                        &pending.entry,
                        pending.digest,
                        pending.target,
                        None,
                        log_id,
                        cancel,
                        progress,
                        durability,
                    )
                    .await?;
                // 窗口里的条目都没有续传前缀（`known_size = None`），不会要求整文件重试。
                let PullAttempt::Done(outcome) = attempt else {
                    let detail = format!(
                        "预取文件 {} 不应要求整文件重试",
                        remote.path.display_lossy()
                    );
                    return Err(EngineError::TransferState { detail });
                };
                outcome
            }
            CurrentRequest::Inline => {
                let directory_id =
                    directory_id.ok_or(EngineError::MappingNotAccepted(mapping_id))?;
                self.pull_file_inline(
                    session,
                    mapping_id,
                    directory_id,
                    root,
                    remote,
                    log_id,
                    cancel,
                    progress,
                    durability,
                )
                .await?
            }
            CurrentRequest::NotAFile => {
                let detail = format!("目录条目不能按文件拉取：{}", remote.path.display_lossy());
                return Err(EngineError::TransferState { detail });
            }
        };
        summary.pulled_files += 1;
        summary.pulled_bytes = summary.pulled_bytes.saturating_add(outcome.transferred);
        if outcome.resumed_from > 0 {
            summary.resumed_files += 1;
        }
        Ok(())
    }

    /// 本轮失败时清空预取，让会话仍可继续使用。
    ///
    /// 没消费的 `FileAccept` 必须读掉，否则下一轮会把它们当成新请求的响应；
    /// 收到后立刻 reset 数据流，对端据此跳过该文件（`TransportError::StreamAborted`），
    /// 不会把整条会话拆掉。对端也已出错、不再响应时按 [`DRAIN_TIMEOUT`] 放弃。
    async fn drain_inflight(&mut self, session: &Session, inflight: &mut VecDeque<PendingFile>) {
        while !inflight.is_empty() {
            let message = tokio::time::timeout(DRAIN_TIMEOUT, session.recv_message()).await;
            match message {
                Ok(Ok(Msg::FileAccept(_))) => {
                    inflight.pop_front();
                    let stream =
                        tokio::time::timeout(DRAIN_TIMEOUT, session.accept_data_stream()).await;
                    if let Ok(Ok(mut stream)) = stream {
                        stream.reset();
                    }
                }
                Ok(Ok(Msg::FileAbort(_))) => {
                    inflight.pop_front();
                }
                // 事件不打乱文件请求 / 响应的先进先出对应：读完继续等同一个响应。
                Ok(Ok(Msg::MappingsChanged(_))) => {
                    self.note_peer_listing_stale();
                }
                Ok(Ok(Msg::PeerNameChanged(change))) => {
                    self.note_peer_name_changed(session.peer_device_id(), change.device_name);
                }
                // 对端刷新列表时仍要应答，否则它会一直等在本轮刷新里。
                Ok(Ok(Msg::MappingsGet(_))) => {
                    if let Ok(listing) = self.build_listing(session.peer_device_id()) {
                        let _ = session.send_message(&Msg::MappingsListing(listing)).await;
                    }
                }
                Ok(Ok(Msg::TransferOffer(offer))) => {
                    let _ = crate::direct::reject_offer_busy(session, offer.transfer_id).await;
                }
                Ok(Ok(Msg::TransferAccepted(_)))
                | Ok(Ok(Msg::TransferRejected(_)))
                | Ok(Ok(Msg::TransferFileStart(_)))
                | Ok(Ok(Msg::TransferFileDone(_)))
                | Ok(Ok(Msg::TransferAbort(_))) => {}
                // 配对确认是事件，不在预取清理里处理；留给宿主重新配对流程。
                Ok(Ok(Msg::PairConfirm(_))) => break,
                _ => break,
            }
        }
        inflight.clear();
    }

    /// 把本机条目移入回收站并写索引；条目已不在磁盘上时视为已完成。
    fn trash_local(
        &mut self,
        mapping_id: MappingId,
        root: &Path,
        local: &ManifestEntry,
        log_id: Option<SyncLogId>,
        summary: &mut PullSummary,
    ) -> Result<()> {
        let relative = platform::decode_relative_path(&local.path)?;
        if !entry_exists(&root.join(&relative))? {
            return Ok(());
        }

        let moved = move_to_trash(root, &local.path, self.now_ms())?;
        self.hit(HookPoint::TrashAfterMove)?;
        let original_path = platform::encode_path(&moved.original_relative)?;
        let trash_path = platform::encode_path(&moved.trash_relative)?;
        let style = self.path_style()?;
        let path_key = local.path.key(style);
        let entry = NewTrashEntry {
            mapping_id,
            original_path: &original_path,
            path_key: path_key.as_bytes(),
            kind: moved.kind,
            size: moved.size,
            hash: local.hash,
            trash_path: &trash_path,
            deleted_at: self.now_ms(),
        };
        if let Err(error) = self.store_mut().record_trash(&entry, log_id) {
            // 索引写失败时尽力把文件移回，避免留下无法撤销的孤儿。
            let _ = restore_from_trash(root, &moved.original_relative, &moved.trash_relative);
            return Err(error.into());
        }

        match moved.kind {
            localsync_proto::EntryKind::File => summary.deleted_files += 1,
            localsync_proto::EntryKind::Dir => summary.deleted_dirs += 1,
        }
        summary.deleted_bytes = summary.deleted_bytes.saturating_add(moved.size);
        Ok(())
    }

    /// 把本机版本归档到 `.localsync/conflicts/`（`KeepBoth`）。
    fn archive_local(
        &mut self,
        root: &Path,
        local: &ManifestEntry,
        summary: &mut PullSummary,
    ) -> Result<()> {
        let relative = platform::decode_relative_path(&local.path)?;
        if !entry_exists(&root.join(&relative))? {
            return Ok(());
        }
        archive_conflict(root, &local.path, self.now_ms())?;
        summary.archived_conflicts += 1;
        Ok(())
    }

    /// 把冲突 / 未决策条目落为待定基线。
    ///
    /// 目录没有哈希，用全零摘要占位；`Baseline.pending` 会让分类继续按冲突处理，
    /// 因此占位值不会参与任何一致性判定。
    fn mark_pending_item(&mut self, mapping_id: MappingId, item: &PlannedItem) -> Result<()> {
        let Some(local) = item.local.as_ref() else {
            return Ok(());
        };
        let hash = local.hash.unwrap_or_else(|| Digest::from_bytes([0_u8; 32]));
        let now = self.now_ms();
        self.store_mut().put_pending(
            mapping_id,
            item.key.as_bytes(),
            local.size,
            local.mtime_ns,
            hash,
            now,
        )?;
        Ok(())
    }

    /// 同步后一致性校验：重扫本机、重新取源端清单，逐项比对。
    ///
    /// 待定条目（`sync_state.status = 1`）是显式例外，不计入差异；严格模式要求
    /// 差异为零，宽松模式只忽略"仅本机"。
    async fn verify_mapping(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        mode: SyncMode,
        compare: CompareMode,
    ) -> Result<u64> {
        self.refresh_local(mapping_id)?;
        let (_, entries) = self
            .fetch_manifest_with_entries(session, mapping_id)
            .await?;
        // 按名称口径下同路径条目恒为 `Same`，校验只覆盖新增 / 缺失 / 碰撞 / 类型变化。
        let plan = self.plan_with_default_and_compare(
            mapping_id,
            entries.as_slice(),
            mode,
            &HashMap::new(),
            None,
            compare,
        )?;
        let pending: std::collections::HashSet<Vec<u8>> =
            self.store().pending_keys(mapping_id)?.into_iter().collect();

        let mut diff = 0_u64;
        for item in &plan.items {
            if pending.contains(item.key.as_bytes())
                || pending
                    .iter()
                    .any(|ancestor| is_descendant(item.key.as_bytes(), ancestor))
            {
                continue;
            }
            let counted = match mode {
                SyncMode::Strict => !matches!(item.class, DiffClass::Same),
                SyncMode::Loose => matches!(
                    item.class,
                    DiffClass::RemoteOnly | DiffClass::Different(_) | DiffClass::PathCollision
                ),
            };
            if counted {
                diff = diff.saturating_add(1);
            }
        }
        Ok(diff)
    }

    /// 扫描所有本机映射的回收站目录，把"文件已移动、索引未写"的孤儿补记入库。
    ///
    /// 只读回收站元数据（`fs::list_trash`），不移动、不删除任何用户文件。
    /// 启动时由宿主调用；单条映射失败不影响其它映射。
    pub fn recover_trash_index(&mut self) -> Result<usize> {
        let Some(style) = self.scanning_style() else {
            return Ok(0);
        };
        let records = self.store().mappings()?;
        let mut recovered = 0;
        for record in records {
            if !record.accepted || record.grant_revoked || record.local_root.is_empty() {
                continue;
            }
            let Ok(root) = platform::root_from_bytes(&record.local_root) else {
                continue;
            };
            if let Ok(count) = self.recover_mapping_trash(record.mapping_id, &root, style) {
                recovered += count;
            }
        }
        Ok(recovered)
    }

    /// 补记一条映射的孤儿回收站条目。返回新增行数。
    fn recover_mapping_trash(
        &mut self,
        mapping_id: MappingId,
        root: &Path,
        style: localsync_proto::PathStyle,
    ) -> Result<usize> {
        let items = list_trash(root)?;
        if items.is_empty() {
            return Ok(0);
        }
        let indexed: HashSet<Vec<u8>> = self
            .store()
            .trash_entries(mapping_id, true)?
            .into_iter()
            .map(|entry| entry.trash_path)
            .collect();
        let mut recovered = 0;
        for item in items {
            let trash_path = platform::encode_path(&item.trash_relative)?;
            if indexed.contains(&trash_path) {
                continue;
            }
            let path_bytes = platform::encode_relative_path(&item.original_relative)?;
            let path_key = path_bytes.key(style);
            let original_path = platform::encode_path(&item.original_relative)?;
            let entry = NewTrashEntry {
                mapping_id,
                original_path: &original_path,
                path_key: path_key.as_bytes(),
                kind: item.kind,
                size: item.size,
                hash: None,
                trash_path: &trash_path,
                deleted_at: item.deleted_at,
            };
            self.store_mut().record_trash(&entry, None)?;
            recovered += 1;
        }
        Ok(recovered)
    }

    /// 清理过期回收站：先删文件，再删索引行；单条失败不影响本轮同步。
    /// 返回删除的条目数。
    fn cleanup_expired_trash(&mut self, mapping_id: MappingId, root: &Path) -> Result<usize> {
        let Some(directory_id) = self
            .store()
            .mapping(mapping_id)?
            .and_then(|mapping| mapping.local_directory_id)
        else {
            return Ok(0);
        };
        self.cleanup_expired_trash_on_directory(directory_id, root)
    }

    /// 清理全部本机目录的过期回收站条目；进入回收站页时调用。
    ///
    /// 与同步执行时的清理共用同一条规则：先删文件、成功后才删索引行。
    /// 单个目录失败不影响其它目录，返回成功删除的条目数。
    pub fn cleanup_expired_trash_all(&mut self) -> Result<usize> {
        let directories = self.store().local_directories_with_trash()?;
        let mut removed = 0;
        for directory in directories {
            let Ok(root) = platform::root_from_bytes(&directory.local_path) else {
                continue;
            };
            if let Ok(count) =
                self.cleanup_expired_trash_on_directory(directory.directory_id, &root)
            {
                removed += count;
            }
        }
        Ok(removed)
    }

    /// 按目录清理到期条目。
    fn cleanup_expired_trash_on_directory(
        &mut self,
        directory_id: i64,
        root: &Path,
    ) -> Result<usize> {
        let mut removed = 0;
        for entry in self
            .store()
            .expired_trash_on_directory(directory_id, self.now_ms())?
        {
            let Ok(trash_relative) = platform::decode_path(&entry.trash_path) else {
                continue;
            };
            if remove_trash(root, &trash_relative).is_ok() {
                let _ = self.store_mut().delete_trash_row(entry.trash_id);
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// 服务一个 `FileOpen`：校验授权 / 快照 / 路径 / 文件戳，发送数据流并等待 `FileDone`。
    ///
    /// 访问错误回 `Fault`；单文件错误回 `FileAbort` 并保持会话可用。
    pub(crate) async fn serve_file(&mut self, session: &Session, open: FileOpen) -> Result<()> {
        let mapping_id = open.mapping_id;
        let Some(mapping) = self.store().mapping(mapping_id)? else {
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
            return send_file_abort(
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

        let style = match self.scanning_style() {
            Some(style) => style,
            None => {
                return send_file_abort(
                    session,
                    FaultCode::Internal,
                    "源端未启用目录扫描，无法提供文件",
                )
                .await;
            }
        };
        if self.local_snapshot(mapping_id).is_none()
            && let Err(error) = self.refresh_local(mapping_id)
        {
            return send_file_abort(
                session,
                FaultCode::Internal,
                &format!("源端扫描失败：{error}"),
            )
            .await;
        }
        let Some(snapshot) = self.local_snapshot(mapping_id) else {
            return send_file_abort(session, FaultCode::Internal, "源端清单尚未就绪").await;
        };

        let key = open.path.key(style);
        if snapshot.is_collided(&key) {
            return send_file_abort(
                session,
                FaultCode::PathRejected,
                &format!(
                    "源端存在同名折叠冲突，无法确定 {} 对应的文件",
                    open.path.display_lossy()
                ),
            )
            .await;
        }
        let Some(entry) = snapshot.entry(&key).cloned() else {
            return send_file_abort(
                session,
                FaultCode::PathRejected,
                &format!("源端没有条目 {}", open.path.display_lossy()),
            )
            .await;
        };
        if entry.is_dir() {
            return send_file_abort(session, FaultCode::PathRejected, "条目是目录").await;
        }
        let Some(digest) = entry.hash else {
            return send_file_abort(session, FaultCode::Internal, "条目缺少哈希").await;
        };

        let root = platform::root_from_bytes(&mapping.local_root)?;
        let canonical_root = std::fs::canonicalize(&root)?;
        let relative = platform::decode_relative_path(&entry.path)?;
        let path = root.join(relative);
        if let Ok(metadata) = std::fs::symlink_metadata(&path)
            && metadata.file_type().is_symlink()
        {
            return send_file_abort(session, FaultCode::PathRejected, "源文件是符号链接").await;
        }
        let canonical = match std::fs::canonicalize(&path) {
            Ok(canonical) => canonical,
            Err(error) => {
                return send_file_abort(
                    session,
                    FaultCode::Internal,
                    &format!("源文件不可读：{error}"),
                )
                .await;
            }
        };
        if !canonical.starts_with(&canonical_root) {
            return send_file_abort(
                session,
                FaultCode::PathRejected,
                "源文件 canonicalize 后不在映射根内",
            )
            .await;
        }
        let stamp = match file_stamp(&canonical) {
            Ok(stamp) => stamp,
            Err(error) => {
                return send_file_abort(session, FaultCode::PathRejected, &error.to_string()).await;
            }
        };
        if stamp.size != entry.size || stamp.mtime_ns != entry.mtime_ns {
            return send_file_abort(
                session,
                FaultCode::Internal,
                "源文件在清单生成后已变化，请重新同步",
            )
            .await;
        }

        let offset = match open.known_size {
            Some(size)
                if self.capabilities().contains(Capabilities::RESUME_OFFSET)
                    && size <= entry.size =>
            {
                size
            }
            _ => 0,
        };

        // 先打开文件与数据流，再发 FileAccept：任何失败都能在拉取方等待
        // FileAccept 时回 FileAbort，不会让它卡在 accept_data_stream。
        let mut file = match File::open(&canonical) {
            Ok(file) => file,
            Err(error) => {
                return send_file_abort(
                    session,
                    FaultCode::Internal,
                    &format!("打开源文件失败：{error}"),
                )
                .await;
            }
        };
        if offset > 0
            && let Err(error) = file.seek(SeekFrom::Start(offset))
        {
            return send_file_abort(
                session,
                FaultCode::Internal,
                &format!("定位续传起点失败：{error}"),
            )
            .await;
        }

        let mut stream = match session.open_data_stream().await {
            Ok(stream) => stream,
            Err(error) => {
                return send_file_abort(
                    session,
                    FaultCode::Internal,
                    &format!("打开数据流失败：{error}"),
                )
                .await;
            }
        };

        if let Err(error) = session
            .send_message(&Msg::FileAccept(FileAccept {
                offset,
                total_size: entry.size,
                mtime_ns: entry.mtime_ns,
                digest,
            }))
            .await
        {
            stream.reset();
            return Err(error.into());
        }

        let mut remaining = entry.size.saturating_sub(offset);
        let mut buffer = vec![0_u8; MAX_FILE_CHUNK_BYTES];
        while remaining > 0 {
            let want = usize::try_from(remaining.min(MAX_FILE_CHUNK_BYTES as u64)).unwrap_or(0);
            let read = match file.read(&mut buffer[..want]) {
                Ok(0) => {
                    stream.reset();
                    return send_file_abort(session, FaultCode::Internal, "源文件在读取时提前结束")
                        .await;
                }
                Ok(read) => read,
                Err(error) => {
                    stream.reset();
                    return send_file_abort(
                        session,
                        FaultCode::Internal,
                        &format!("读取源文件失败：{error}"),
                    )
                    .await;
                }
            };
            if let Err(error) = stream.send_frame(&buffer[..read]).await {
                stream.reset();
                if matches!(error, localsync_transport::TransportError::StreamAborted) {
                    // 对端放弃了这一件（中止本轮 / 清空预取）：跳过它继续服务后续请求，
                    // 不把整条会话拆掉。
                    return Ok(());
                }
                return Err(error.into());
            }
            remaining = remaining.saturating_sub(read as u64);
        }
        stream.finish()?;
        // **不在这里等 `FileDone`**：流水线拉取时拉取方可能在上一件还没确认时就发来
        // 下一条 `FileOpen`，阻塞等待会让两端互相等（拉取方等 `FileAccept`、源端等
        // `FileDone`）。`FileDone` / `FileAbort` 由 `serve_message` 当作水位事件处理；
        // 接收侧自己会校验长度与整文件哈希，源端不需要它来判定成功。
        Ok(())
    }

    fn authorize_mapping(
        &self,
        session: &Session,
        mapping_id: MappingId,
    ) -> Result<localsync_store::MappingRecord> {
        let mapping = self
            .store()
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
        if mapping.local_root.is_empty() {
            return Err(EngineError::MappingNotAccepted(mapping_id));
        }
        Ok(mapping)
    }

    fn path_style(&self) -> Result<localsync_proto::PathStyle> {
        self.scanning_style().ok_or(EngineError::ScanningDisabled)
    }
}

/// 拒绝一个已经协商好的文件流：在控制流上回 `FileAbort`。
///
/// 数据流可能已由源端打开；调用方在本方法返回后按错误路径关闭连接，
/// 源端的写会在连接关闭时结束，不会把本次失败当作成功。
async fn reject_incoming_stream(session: &Session, code: FaultCode, detail: &str) {
    let _ = send_file_abort(session, code, detail).await;
}

async fn send_file_abort(session: &Session, code: FaultCode, detail: &str) -> Result<()> {
    session
        .send_message(&Msg::FileAbort(FileAbort {
            code,
            detail: truncate_detail(detail),
        }))
        .await?;
    Ok(())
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

/// `key` 是否是 `ancestor` 的严格子路径（按 `/` 分段）。
fn is_descendant(key: &[u8], ancestor: &[u8]) -> bool {
    key.len() > ancestor.len()
        && key.starts_with(ancestor)
        && key.get(ancestor.len()) == Some(&b'/')
}

/// 记录一个刚写入的绝对路径，供 Android 媒体库刷新使用。
///
/// 超过 [`localsync_platform::media::MAX_SCAN_PATHS`] 后不再追加：剩下的文件由
/// 系统扫描兜底，避免十万条级同步在收尾时堆一大坨 JNI 字符串。
fn note_media_written(touched: &mut Vec<PathBuf>, root: &Path, encoded: &PathBytes) {
    if touched.len() >= localsync_platform::media::MAX_SCAN_PATHS {
        return;
    }
    if let Ok(relative) = platform::decode_relative_path(encoded) {
        touched.push(root.join(relative));
    }
}

/// 被删除 / 移走的条目：记的是文件本身的绝对路径，删除后由
/// `MediaStore` 按路径清掉残留的行（扫描目录不会递归处理子项）。
fn note_media_removed(removed: &mut Vec<PathBuf>, root: &Path, encoded: &PathBytes) {
    if removed.len() >= localsync_platform::media::MAX_SCAN_PATHS {
        return;
    }
    if let Ok(relative) = platform::decode_relative_path(encoded) {
        removed.push(root.join(relative));
    }
}

fn is_blocked_descendant(key: &[u8], blocked: &[Vec<u8>]) -> bool {
    blocked.iter().any(|ancestor| is_descendant(key, ancestor))
}

fn entry_exists(path: &Path) -> Result<bool, FsError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        // `NotADirectory`：祖先不是目录（例如父目录已被整目录归档后又写成文件），
        // 此时该路径不可能存在，与 Windows 的 `ERROR_PATH_NOT_FOUND` 同义。
        // 两者都按“不存在”处理，否则同一份计划在 Windows 绿、在 Linux 失败。
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(source) => Err(FsError::Io {
            path: path.display().to_string(),
            source,
        }),
    }
}

/// 撤销一条回收站记录：把内容移回原路径并标记已恢复。
///
/// 目标已存在时 [`restore_from_trash`] 会拒绝，不覆盖任何现有文件。CLI 与宿主
/// 共用这一个实现，避免撤销语义分叉。
///
/// # Errors
///
/// 记录不存在 / 已恢复、映射已删除、路径损坏或目标已存在时返回错误。
pub fn restore_trash(
    store: &mut Store,
    trash_id: i64,
    now_ms: i64,
) -> Result<localsync_store::TrashEntry> {
    let entry = store
        .trash_entry(trash_id)?
        .ok_or_else(|| EngineError::TransferState {
            detail: format!("回收站记录 {trash_id} 不存在"),
        })?;
    if entry.restored_at.is_some() {
        return Err(EngineError::TransferState {
            detail: format!("回收站记录 {trash_id} 已经恢复过"),
        });
    }
    let directory =
        store
            .directory(entry.directory_id)?
            .ok_or_else(|| EngineError::TransferState {
                detail: format!("回收站记录 {trash_id} 所属目录已删除"),
            })?;
    let local_path = directory
        .local_path
        .ok_or_else(|| EngineError::TransferState {
            detail: format!("回收站记录 {trash_id} 所属目录没有本机路径"),
        })?;
    let root = platform::root_from_bytes(&local_path)?;
    let original = platform::decode_path(&entry.original_path)?;
    let trash = platform::decode_path(&entry.trash_path)?;
    restore_from_trash(&root, &original, &trash)?;
    store.mark_trash_restored(trash_id, now_ms)?;
    Ok(entry)
}

/// 彻底删除一条回收站记录：删除本机副本，成功后才删除索引行。
///
/// 这是用户显式发起的「彻底删除」，与严格同步删除文件的路径相互独立；严格同步
/// 仍然先把内容移入回收站。副本已缺失时只清理索引行，保证索引不会永久滞留。
///
/// # Errors
///
/// 记录不存在、目录已删除、路径损坏或删除文件失败时返回错误。
pub fn purge_trash(store: &mut Store, trash_id: i64) -> Result<()> {
    let entry = store
        .trash_entry(trash_id)?
        .ok_or_else(|| EngineError::TransferState {
            detail: format!("回收站记录 {trash_id} 不存在"),
        })?;
    if entry.restored_at.is_some() {
        return Err(EngineError::TransferState {
            detail: format!("回收站记录 {trash_id} 已经恢复过"),
        });
    }
    let directory =
        store
            .directory(entry.directory_id)?
            .ok_or_else(|| EngineError::TransferState {
                detail: format!("回收站记录 {trash_id} 所属目录已删除"),
            })?;
    let local_path = directory
        .local_path
        .ok_or_else(|| EngineError::TransferState {
            detail: format!("回收站记录 {trash_id} 所属目录没有本机路径"),
        })?;
    let root = platform::root_from_bytes(&local_path)?;
    let trash = platform::decode_path(&entry.trash_path)?;
    remove_trash(&root, &trash)?;
    store.delete_trash_row(trash_id)?;
    Ok(())
}

/// 一次批量彻底删除的结果。
#[derive(Debug, Default)]
pub struct PurgeSummary {
    /// 成功删除的本机副本与索引行数。
    pub deleted: usize,
    /// 失败条数。
    pub failed: usize,
    /// 首个失败原因；没有失败时为 `None`。
    pub first_error: Option<EngineError>,
}

/// 逐条彻底删除一批回收站行；单条失败不影响其余条目。
///
/// 与 [`purge_trash`] 共用同一条删除路径：先删本机副本，成功后才删索引行。
pub fn purge_trash_entries(store: &mut Store, trash_ids: &[i64]) -> PurgeSummary {
    let mut summary = PurgeSummary::default();
    for trash_id in trash_ids {
        match purge_trash(store, *trash_id) {
            Ok(()) => summary.deleted += 1,
            Err(error) => {
                summary.failed += 1;
                if summary.first_error.is_none() {
                    summary.first_error = Some(error);
                }
            }
        }
    }
    summary
}

/// 清空回收站：按执行时的全量待恢复行逐条彻底删除。
///
/// `directory_id` 为 `None` 时覆盖全部本机目录；单条失败不影响其余条目。
/// 行集合由 `store` 重新查询，不复用界面的分页 / 过滤结果。
///
/// # Errors
///
/// 读取待恢复行失败时返回错误；单条删除失败只记入 [`PurgeSummary`]。
pub fn purge_all_trash(store: &mut Store, directory_id: Option<i64>) -> Result<PurgeSummary> {
    let trash_ids = store.pending_trash_ids(directory_id)?;
    Ok(purge_trash_entries(store, &trash_ids))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf, process};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "localsync-engine-{label}-{}-{}",
                process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_millis())
                    .unwrap_or(0)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn stale_temp_cleanup_is_throttled_per_root() {
        let mut engine = Engine::with_scanning(
            Store::open_in_memory().unwrap(),
            Capabilities::STREAMING_MANIFEST,
            localsync_proto::PathStyle::Sensitive,
        );
        let root = TempDir::new("temp-cleanup");
        let other = TempDir::new("temp-cleanup-other");

        assert!(
            engine.cleanup_stale_temps_occasionally(&root.0),
            "首次访问某个映射根时必须真的清理一次"
        );
        assert!(
            !engine.cleanup_stale_temps_occasionally(&root.0),
            "同一映射根在间隔内不得重复递归扫描"
        );
        assert!(
            engine.cleanup_stale_temps_occasionally(&other.0),
            "节流按映射根独立计算"
        );
    }

    #[test]
    fn cleanup_expired_trash_all_removes_only_expired_entries() {
        use localsync_proto::{Digest, EntryKind, MappingId, SyncMode};
        use localsync_store::{NewDevice, NewTrashEntry, TrustState};

        let mut engine = Engine::with_scanning(
            Store::open_in_memory().unwrap(),
            Capabilities::STREAMING_MANIFEST,
            localsync_proto::PathStyle::Sensitive,
        );
        let root = TempDir::new("trash-cleanup");
        let peer = localsync_proto::DeviceId::from_bytes([7; 32]);
        engine
            .store_mut()
            .upsert_device(&NewDevice {
                device_id: peer,
                public_key: vec![1; 44],
                display_name: "peer".to_owned(),
                trust_state: TrustState::Trusted,
                now_ms: 0,
            })
            .unwrap();
        let mapping = engine
            .store_mut()
            .create_mapping(
                MappingId::from_bytes([1; 16]),
                peer,
                &platform::encode_path(&root.0).unwrap(),
                SyncMode::Loose,
                0,
            )
            .unwrap()
            .mapping_id;

        let now = engine.now_ms();
        let expired = now - localsync_store::TRASH_RETENTION_MS - 86_400_000;
        for (name, deleted_at) in [("old.txt", expired), ("fresh.txt", now)] {
            let trash_relative = PathBuf::from(format!(".localsync/trash/{deleted_at}/{name}"));
            let absolute = root.0.join(&trash_relative);
            fs::create_dir_all(absolute.parent().unwrap()).unwrap();
            fs::write(&absolute, name.as_bytes()).unwrap();
            let original_path = platform::encode_path(Path::new(name)).unwrap();
            let trash_path = platform::encode_path(&trash_relative).unwrap();
            engine
                .store_mut()
                .record_trash(
                    &NewTrashEntry {
                        mapping_id: mapping,
                        original_path: &original_path,
                        path_key: name.as_bytes(),
                        kind: EntryKind::File,
                        size: name.len() as u64,
                        hash: Some(Digest::from_bytes([9; 32])),
                        trash_path: &trash_path,
                        deleted_at,
                    },
                    None,
                )
                .unwrap();
        }

        assert_eq!(engine.cleanup_expired_trash_all().unwrap(), 1);
        assert!(
            !root
                .0
                .join(".localsync/trash")
                .join(expired.to_string())
                .join("old.txt")
                .exists(),
            "过期条目必须连同文件一起清理"
        );
        assert!(
            root.0
                .join(".localsync/trash")
                .join(now.to_string())
                .join("fresh.txt")
                .exists(),
            "未过期条目不受影响"
        );
        assert_eq!(engine.store().trash_pending_count().unwrap(), 1);
    }

    #[test]
    fn purge_trash_removes_selected_copy_and_index_only() {
        use localsync_proto::{Digest, EntryKind, MappingId, SyncMode};
        use localsync_store::{NewDevice, NewTrashEntry, TrustState};

        let mut engine = Engine::with_scanning(
            Store::open_in_memory().unwrap(),
            Capabilities::STREAMING_MANIFEST,
            localsync_proto::PathStyle::Sensitive,
        );
        let root = TempDir::new("trash-purge");
        let peer = localsync_proto::DeviceId::from_bytes([8; 32]);
        engine
            .store_mut()
            .upsert_device(&NewDevice {
                device_id: peer,
                public_key: vec![1; 44],
                display_name: "peer".to_owned(),
                trust_state: TrustState::Trusted,
                now_ms: 0,
            })
            .unwrap();
        let mapping = engine
            .store_mut()
            .create_mapping(
                MappingId::from_bytes([2; 16]),
                peer,
                &platform::encode_path(&root.0).unwrap(),
                SyncMode::Loose,
                0,
            )
            .unwrap()
            .mapping_id;

        let now = engine.now_ms();
        let mut ids = Vec::new();
        for (name, offset) in [("keep.txt", 0), ("purge.txt", 1)] {
            let deleted_at = now - offset;
            let trash_relative = PathBuf::from(format!(".localsync/trash/{deleted_at}/{name}"));
            let absolute = root.0.join(&trash_relative);
            fs::create_dir_all(absolute.parent().unwrap()).unwrap();
            fs::write(&absolute, name.as_bytes()).unwrap();
            let original_path = platform::encode_path(Path::new(name)).unwrap();
            let trash_path = platform::encode_path(&trash_relative).unwrap();
            let id = engine
                .store_mut()
                .record_trash(
                    &NewTrashEntry {
                        mapping_id: mapping,
                        original_path: &original_path,
                        path_key: name.as_bytes(),
                        kind: EntryKind::File,
                        size: name.len() as u64,
                        hash: Some(Digest::from_bytes([9; 32])),
                        trash_path: &trash_path,
                        deleted_at,
                    },
                    None,
                )
                .unwrap();
            ids.push((id, trash_relative));
        }

        purge_trash(engine.store_mut(), ids[1].0).unwrap();
        assert!(
            !root.0.join(&ids[1].1).exists(),
            "彻底删除必须移除选中的本机副本"
        );
        assert!(
            root.0.join(&ids[0].1).exists(),
            "未选中的回收站副本不得被删除"
        );
        assert!(
            engine.store().trash_entry(ids[1].0).unwrap().is_none(),
            "彻底删除成功后索引行必须消失"
        );
        assert_eq!(engine.store().trash_pending_count().unwrap(), 1);
    }

    #[test]
    fn purge_all_trash_clears_only_the_selected_directory() {
        use localsync_proto::{Digest, EntryKind, MappingId, SyncMode};
        use localsync_store::{NewDevice, NewTrashEntry, TrustState};

        let mut engine = Engine::with_scanning(
            Store::open_in_memory().unwrap(),
            Capabilities::STREAMING_MANIFEST,
            localsync_proto::PathStyle::Sensitive,
        );
        let first_root = TempDir::new("trash-empty-first");
        let second_root = TempDir::new("trash-empty-second");
        let peer = localsync_proto::DeviceId::from_bytes([9; 32]);
        engine
            .store_mut()
            .upsert_device(&NewDevice {
                device_id: peer,
                public_key: vec![1; 44],
                display_name: "peer".to_owned(),
                trust_state: TrustState::Trusted,
                now_ms: 0,
            })
            .unwrap();

        let now = engine.now_ms();
        let mut roots = Vec::new();
        let mut copies = Vec::new();
        for (index, root) in [&first_root, &second_root].into_iter().enumerate() {
            let name = format!("item{index}.txt");
            let mapping = engine
                .store_mut()
                .create_mapping(
                    MappingId::from_bytes([index as u8 + 1; 16]),
                    peer,
                    &platform::encode_path(&root.0).unwrap(),
                    SyncMode::Loose,
                    0,
                )
                .unwrap()
                .mapping_id;
            let trash_relative = PathBuf::from(format!(".localsync/trash/{now}/{name}"));
            let absolute = root.0.join(&trash_relative);
            fs::create_dir_all(absolute.parent().unwrap()).unwrap();
            fs::write(&absolute, name.as_bytes()).unwrap();
            let original_path = platform::encode_path(Path::new(&name)).unwrap();
            let trash_path = platform::encode_path(&trash_relative).unwrap();
            engine
                .store_mut()
                .record_trash(
                    &NewTrashEntry {
                        mapping_id: mapping,
                        original_path: &original_path,
                        path_key: name.as_bytes(),
                        kind: EntryKind::File,
                        size: name.len() as u64,
                        hash: Some(Digest::from_bytes([9; 32])),
                        trash_path: &trash_path,
                        deleted_at: now + index as i64,
                    },
                    None,
                )
                .unwrap();
            roots.push(mapping);
            copies.push(absolute);
        }

        let first_directory = engine
            .store()
            .mapping(roots[0])
            .unwrap()
            .unwrap()
            .local_directory_id
            .unwrap();
        let summary = purge_all_trash(engine.store_mut(), Some(first_directory)).unwrap();
        assert_eq!((summary.deleted, summary.failed), (1, 0));
        assert!(summary.first_error.is_none());
        assert!(!copies[0].exists(), "选中目录的本机副本必须删除");
        assert!(copies[1].exists(), "其它目录的副本不受影响");
        assert_eq!(engine.store().trash_pending_count().unwrap(), 1);

        let summary = purge_all_trash(engine.store_mut(), None).unwrap();
        assert_eq!((summary.deleted, summary.failed), (1, 0));
        assert!(!copies[1].exists());
        assert_eq!(engine.store().trash_pending_count().unwrap(), 0);
    }

    #[test]
    fn path_below_a_file_is_treated_as_missing() {
        let dir = TempDir::new("entry-exists");
        let file = dir.0.join("node");
        fs::write(&file, b"file").unwrap();

        assert!(entry_exists(&file).unwrap());
        // 祖先不是目录时该路径不可能存在。Linux 返回 `NotADirectory`，Windows
        // 返回 `NotFound`；调用方按"不存在"跳过，不能因此让整轮同步失败。
        assert!(!entry_exists(&file.join("child.txt")).unwrap());
    }
}
