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
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read as _, Seek as _, SeekFrom},
    path::Path,
    sync::Arc,
};

use localsync_diff::{
    Action, ChangeSide, CompareMode, ConflictChoice, DiffClass, MappingPlan, PlanSummary,
    PlannedItem,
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

use crate::{
    Engine, EngineError, HookPoint, Result,
    engine::{StrictPhase, truncate_detail},
    local::LocalSnapshot,
};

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

        let mapping = self.authorize_mapping(session, mapping_id)?;
        let directory_id = mapping
            .local_directory_id
            .ok_or(EngineError::MappingNotAccepted(mapping_id))?;
        let root = platform::root_from_bytes(&mapping.local_root)?;
        let _ = cleanup_stale_temps(&root);

        let mut retried = false;
        loop {
            let target = PullTarget::prepare(&root, mapping_id, &entry.path)?;
            let resume_len = target.resume_len();
            let known_size =
                if self.capabilities().contains(Capabilities::RESUME_OFFSET) && resume_len > 0 {
                    Some(resume_len)
                } else {
                    None
                };

            match self
                .pull_file_once(
                    session,
                    mapping_id,
                    directory_id,
                    entry,
                    digest,
                    target,
                    known_size,
                    log_id,
                    progress,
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

    #[allow(clippy::too_many_arguments)]
    async fn pull_file_once(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        directory_id: i64,
        entry: &ManifestEntry,
        digest: Digest,
        target: PullTarget,
        known_size: Option<u64>,
        log_id: Option<SyncLogId>,
        progress: &mut dyn FnMut(PullProgress),
    ) -> Result<PullAttempt> {
        let needed = entry.size.saturating_sub(known_size.unwrap_or(0));
        let available_path = target
            .target()
            .parent()
            .map_or_else(|| target.root().to_path_buf(), Path::to_path_buf);
        let available = platform::available_space(&available_path)?;
        if available < needed {
            return Err(EngineError::NotEnoughSpace { needed, available });
        }

        session
            .send_message(&Msg::FileOpen(FileOpen {
                mapping_id,
                path: entry.path.clone(),
                known_size,
            }))
            .await?;

        let accept = match session.recv_message().await? {
            Msg::FileAccept(accept) => accept,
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
            other => {
                return Err(EngineError::Protocol(format!(
                    "等待 FileAccept 时收到 {}",
                    other.kind()
                )));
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

        loop {
            let frame = match stream.recv_frame().await {
                Ok(frame) => frame,
                Err(error) => {
                    if sink.keep().is_err() {
                        // 保留临时文件失败不影响主错误；临时文件仍可能在。
                    }
                    let _ = send_file_abort(session, FaultCode::Internal, &error.to_string()).await;
                    return Err(error.into());
                }
            };
            let Some(frame) = frame else {
                break;
            };
            if let Err(error) = sink.write(&frame) {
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
            directory_id,
            mapping_id,
            path_key.as_bytes(),
            &baseline,
            log_id,
            receipt.bytes.saturating_sub(receipt.resumed_from),
        )?;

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
    /// 严格租约与删除规则；执行与同步后校验沿用同一口径。
    pub async fn prepare_sync_with(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        mode: SyncMode,
        compare: CompareMode,
    ) -> Result<PreparedSync> {
        let strict = mode == SyncMode::Strict;
        if strict {
            self.begin_strict(session, mapping_id)?;
        }
        let prepared = self
            .prepare_sync_inner(session, mapping_id, mode, compare)
            .await;
        if prepared.is_err() && strict {
            self.end_strict(mapping_id);
        }
        prepared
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
        self.set_strict_phase(mapping_id, StrictPhase::Planning);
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
        Ok(PreparedSync {
            mapping_id,
            mode,
            compare,
            plan,
            total_entries: snapshot.entries.len(),
            first_strict_sync,
            local: Arc::new(snapshot),
            remote,
        })
    }

    /// 取消预演结果并释放严格方向租约（未执行时使用）。
    pub fn cancel_sync(&mut self, prepared: &PreparedSync) {
        if prepared.mode == SyncMode::Strict {
            self.end_strict(prepared.mapping_id);
        }
    }

    /// 中止尚未完成的预演并释放严格方向租约。
    ///
    /// 宿主在等待预演时收到断开命令，会直接丢弃 `prepare_sync` 的 future；
    /// 此时没有 `PreparedSync` 可交给 [`Self::cancel_sync`]，需要这个入口清掉
    /// 已经占用的严格租约（宽松模式为空操作）。预演不写用户数据，中途丢弃
    /// future 不会留下半完成状态。
    pub fn abort_prepare(&mut self, mapping_id: MappingId, mode: SyncMode) {
        if mode == SyncMode::Strict {
            self.end_strict(mapping_id);
        }
    }

    /// 执行预演结果：按用户选择重新生成计划 → 执行 → 校验。
    ///
    /// 无论成功失败，严格方向租约都在返回前释放。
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
        let mapping_id = prepared.mapping_id;
        let strict = prepared.mode == SyncMode::Strict;
        let result = self
            .execute_sync_inner(
                session,
                &prepared,
                choices,
                default_choice,
                log_id,
                progress,
            )
            .await;
        if strict {
            self.end_strict(mapping_id);
        }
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
        progress: &mut dyn FnMut(PullProgress),
    ) -> Result<PullSummary> {
        let mapping = self.authorize_mapping(session, prepared.mapping_id)?;
        let mapping_id = prepared.mapping_id;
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

        self.set_strict_phase(mapping_id, StrictPhase::Executing);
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
        let mut transfer_file_index = 0usize;
        let mut transfer_bytes_done = 0u64;
        for item in &plan.items {
            if is_blocked_descendant(item.key.as_bytes(), &blocked) {
                continue;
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
                            &root,
                            remote,
                            log_id,
                            &mut wrapped,
                            &mut summary,
                        )
                        .await?;
                    }
                    if !remote.is_dir() {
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
                            self.archive_local(&root, local, &mut summary)?;
                        } else {
                            self.trash_local(mapping_id, &root, local, log_id, &mut summary)?;
                        }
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
                            &root,
                            remote,
                            log_id,
                            &mut wrapped,
                            &mut summary,
                        )
                        .await?;
                    }
                    if !remote.is_dir() {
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
                    self.trash_local(mapping_id, &root, local, log_id, &mut summary)?;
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
                    if prepared.compare == CompareMode::Hash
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

        self.hit(HookPoint::SyncBeforeVerify)?;
        self.set_strict_phase(mapping_id, StrictPhase::Verifying);
        summary.verify_diff = self
            .verify_mapping(session, mapping_id, mode, prepared.compare)
            .await?;
        summary.terminal = if summary.verify_diff > 0 {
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

    #[allow(clippy::too_many_arguments)]
    async fn pull_remote(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        root: &Path,
        remote: &ManifestEntry,
        log_id: Option<SyncLogId>,
        progress: &mut dyn FnMut(PullProgress),
        summary: &mut PullSummary,
    ) -> Result<()> {
        if remote.is_dir() {
            ensure_directory(root, &remote.path)?;
            summary.created_dirs += 1;
            return Ok(());
        }
        let outcome = self
            .pull_file(session, mapping_id, remote, log_id, progress)
            .await?;
        summary.pulled_files += 1;
        summary.pulled_bytes = summary.pulled_bytes.saturating_add(outcome.transferred);
        if outcome.resumed_from > 0 {
            summary.resumed_files += 1;
        }
        Ok(())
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
    fn cleanup_expired_trash(&mut self, mapping_id: MappingId, root: &Path) -> Result<()> {
        for entry in self.store().expired_trash(mapping_id, self.now_ms())? {
            let Ok(trash_relative) = platform::decode_path(&entry.trash_path) else {
                continue;
            };
            if remove_trash(root, &trash_relative).is_ok() {
                let _ = self.store_mut().delete_trash_row(entry.trash_id);
            }
        }
        Ok(())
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
        if self.strict_rejects_inbound(mapping_id, session.peer_device_id()) {
            return send_file_abort(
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
                return Err(error.into());
            }
            remaining = remaining.saturating_sub(read as u64);
        }
        stream.finish()?;

        // 发送期间源文件若被改写，拉取方的落盘哈希校验会发现（`FileAccept.digest`
        // 来自清单）。这里不再额外发 FileAbort：拉取方已开始等待确认，
        // 迟到的 FileAbort 会与下一条请求的响应错位。
        let expected = entry.size.saturating_sub(offset);
        match session.recv_message().await? {
            Msg::FileDone(done) => {
                if done.received_bytes != expected {
                    return Err(EngineError::Protocol(format!(
                        "FileDone.received_bytes {} 与期望 {expected} 不符",
                        done.received_bytes
                    )));
                }
                Ok(())
            }
            Msg::FileAbort(_) => Ok(()),
            Msg::Fault(fault) => Err(EngineError::PeerFault {
                code: fault.code,
                detail: fault.detail,
            }),
            Msg::Bye(bye) => Err(EngineError::PeerBye { reason: bye.reason }),
            other => Err(EngineError::Protocol(format!(
                "等待 FileDone 时收到 {}",
                other.kind()
            ))),
        }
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
