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
//! M5 只执行安全的 `Pull`（源端有、本机无）。覆盖 / 删除 / 冲突终局需要回收站，
//! 归 M6；`pull_mapping` 会把它们计入 `deferred_*`，不会静默覆盖本机文件。

use std::{
    collections::HashMap,
    fs::File,
    io::{Read as _, Seek as _, SeekFrom},
    path::Path,
};

use localsync_fs::{
    FileSink, FsError, MAX_FILE_BYTES, PullTarget, cleanup_stale_temps, ensure_directory,
    file_stamp,
};
use localsync_platform as platform;
use localsync_proto::{
    Capabilities, Digest, Fault, FaultCode, FileAbort, FileAccept, FileDone, FileOpen,
    MAX_FILE_CHUNK_BYTES, ManifestEntry, MappingId, Msg, PathBytes, PathKey, SyncMode,
};
use localsync_store::{BaselineRecord, BaselineStatus, SyncLogId};
use localsync_transport::Session;

use crate::{Engine, EngineError, Result, engine::truncate_detail};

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

/// 一次 `pull_mapping` 的汇总。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PullSummary {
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
    /// 需要覆盖但 M5 尚未执行（等 M6 回收站）的条目数。
    pub deferred_overwrites: u64,
    /// 严格模式待删除条目数（M6）。
    pub deferred_trashes: u64,
    /// 未决策冲突 / 待定条目数。
    pub pending: u64,
    /// 折叠碰撞条目数。
    pub collisions: u64,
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
                    session, mapping_id, entry, digest, target, known_size, log_id, progress,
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
            });
        }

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

        let baseline = BaselineRecord {
            size: receipt.bytes,
            mtime_ns: accept.mtime_ns,
            hash: receipt.digest,
            synced_at: now_ms(),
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

    /// 拉取整条映射：全扫本机 → 强制拉取完整清单 → `diff` 计划 → 执行安全的 `Pull`。
    ///
    /// 当前只执行"源端有、本机无"的条目；覆盖、严格删除与冲突终局需要回收站，
    /// 由 M6 接管并计入 `deferred_*`。本方法返回的计数只代表本轮真正执行的动作。
    pub async fn pull_mapping(
        &mut self,
        session: &Session,
        mapping_id: MappingId,
        mode: SyncMode,
        choices: &HashMap<PathKey, localsync_diff::ConflictChoice>,
        log_id: Option<SyncLogId>,
        progress: &mut dyn FnMut(PullProgress),
    ) -> Result<PullSummary> {
        let mapping = self.authorize_mapping(session, mapping_id)?;
        let root = platform::root_from_bytes(&mapping.local_root)?;
        let _ = cleanup_stale_temps(&root);

        self.refresh_local(mapping_id)?;
        let (_, entries) = self
            .fetch_manifest_with_entries(session, mapping_id)
            .await?;
        let plan = self.plan(mapping_id, &entries, mode, choices)?;
        let mut baselines = self.baselines(mapping_id)?;

        let mut summary = PullSummary::default();
        for item in plan.items {
            match item.action {
                localsync_diff::Action::Pull => {
                    let Some(remote) = item.remote.as_ref() else {
                        return Err(EngineError::TransferState {
                            detail: "Pull 条目缺少源端数据".to_owned(),
                        });
                    };
                    if remote.is_dir() {
                        ensure_directory(&root, &remote.path)?;
                        summary.created_dirs += 1;
                    } else {
                        let outcome = self
                            .pull_file(session, mapping_id, remote, log_id, progress)
                            .await?;
                        summary.pulled_files += 1;
                        summary.pulled_bytes =
                            summary.pulled_bytes.saturating_add(outcome.transferred);
                        if outcome.resumed_from > 0 {
                            summary.resumed_files += 1;
                        }
                    }
                }
                localsync_diff::Action::PullOverwrite
                | localsync_diff::Action::PullAfterArchivingLocal => {
                    summary.deferred_overwrites += 1;
                }
                localsync_diff::Action::TrashLocal => summary.deferred_trashes += 1,
                localsync_diff::Action::KeepLocal => summary.retained_local += 1,
                localsync_diff::Action::Conflict | localsync_diff::Action::MarkPending => {
                    summary.pending += 1;
                }
                localsync_diff::Action::SkipCollision => summary.collisions += 1,
                localsync_diff::Action::Skip => {
                    // 内容已一致但基线缺失 / 过期时补写基线：崩溃恢复后下一轮
                    // 仍能正确判断"单方修改 / 双方修改"，且不会重复拉取。
                    if item.class == localsync_diff::DiffClass::Same
                        && let Some(local) = item.local.as_ref()
                        && let Some(hash) = local.hash
                        && baselines
                            .get(&item.key)
                            .is_none_or(|baseline| baseline.hash != hash)
                    {
                        let record = BaselineRecord {
                            size: local.size,
                            mtime_ns: local.mtime_ns,
                            hash,
                            synced_at: now_ms(),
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
                            },
                        );
                    }
                }
            }
        }
        Ok(summary)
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
        if self.local_snapshot(mapping_id).is_none() {
            if let Err(error) = self.refresh_local(mapping_id) {
                return send_file_abort(
                    session,
                    FaultCode::Internal,
                    &format!("源端扫描失败：{error}"),
                )
                .await;
            }
        }
        let Some(snapshot) = self.local_snapshot(mapping_id) else {
            return send_file_abort(session, FaultCode::Internal, "源端清单尚未就绪").await;
        };

        let key = open.path.key(style);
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

fn now_ms() -> i64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}
