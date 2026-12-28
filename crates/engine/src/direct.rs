//! 临时直传的本地准备与目标规划（不依赖共享目录）。
//!
//! 规格：`doc/Design.md`「临时直传」、`doc/Protocol.md`「临时直传」。
//! 本模块只做本机侧：读取发送源文件元数据与哈希、校验下载目录、
//! 生成不覆盖现有文件的落盘文件名；网络状态机在 `host` 中编排。

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use localsync_fs::{FileStamp, file_stamp};
use localsync_platform as platform;
use localsync_proto::{
    FaultCode, MAX_TRANSFER_BYTES, MAX_TRANSFER_FILES, Msg, TransferAbort, TransferFile,
    TransferId, TransferRejected,
};
use localsync_transport::Session;

use crate::{EngineError, Result};

/// 已准备好的发送文件：源路径与上线描述。
#[derive(Debug, Clone)]
pub(crate) struct PreparedFile {
    pub source: PathBuf,
    pub file: TransferFile,
}

/// 校验并哈希用户选中的文件，生成直传清单。
pub(crate) fn prepare_files(paths: &[PathBuf]) -> Result<Vec<PreparedFile>> {
    if paths.is_empty() {
        return Err(EngineError::TransferState {
            detail: "请选择至少一个文件".to_owned(),
        });
    }
    if paths.len() > MAX_TRANSFER_FILES {
        return Err(EngineError::TransferState {
            detail: format!("一次最多传输 {MAX_TRANSFER_FILES} 个文件"),
        });
    }
    let mut total = 0_u64;
    let mut prepared = Vec::with_capacity(paths.len());
    for path in paths {
        let name = path.file_name().ok_or_else(|| EngineError::TransferState {
            detail: format!("无法读取文件名：{}", path.display()),
        })?;
        let name = platform::encode_relative_path(Path::new(name))?;
        // 协议校验同一套规则（单段、非 .localsync、长度）。
        if name.segments().count() != 1 {
            return Err(EngineError::TransferState {
                detail: format!("文件名不合法：{}", name.display_lossy()),
            });
        }
        let stamp: FileStamp = file_stamp(path)?;
        if stamp.size > localsync_proto::manifest::MAX_MANIFEST_BYTES {
            return Err(EngineError::FileTooLarge {
                size: stamp.size,
                max: localsync_proto::manifest::MAX_MANIFEST_BYTES,
            });
        }
        total = total
            .checked_add(stamp.size)
            .filter(|value| *value <= MAX_TRANSFER_BYTES)
            .ok_or_else(|| EngineError::TransferState {
                detail: format!("单次传输总大小超过上限 {MAX_TRANSFER_BYTES} 字节"),
            })?;
        let (digest, _) = localsync_fs::digest_file_stable(path)?;
        let after = file_stamp(path)?;
        if after != stamp {
            return Err(EngineError::TransferState {
                detail: format!("文件在准备传输时发生变化：{}", path.display()),
            });
        }
        prepared.push(PreparedFile {
            source: path.clone(),
            file: TransferFile {
                name,
                size: stamp.size,
                mtime_ns: stamp.mtime_ns,
                digest,
            },
        });
    }
    Ok(prepared)
}

/// 校验下载目录：允许创建，最终必须是可访问的目录。
///
/// 返回 canonicalize 后的目录路径；失败时给出可读原因。
pub(crate) fn ensure_download_dir(dir: &Path) -> Result<PathBuf> {
    if dir.as_os_str().is_empty() {
        return Err(EngineError::TransferState {
            detail: "未选择保存位置".to_owned(),
        });
    }
    if let Err(error) = std::fs::create_dir_all(dir) {
        return Err(EngineError::TransferState {
            detail: format!("无法创建保存目录 {}：{error}", dir.display()),
        });
    }
    let canonical = std::fs::canonicalize(dir).map_err(|error| EngineError::TransferState {
        detail: format!("无法访问保存目录 {}：{error}", dir.display()),
    })?;
    if !canonical.is_dir() {
        return Err(EngineError::TransferState {
            detail: format!("保存位置不是目录：{}", dir.display()),
        });
    }
    Ok(canonical)
}

/// 为清单中的文件计算互不冲突的最终文件名（不包含目录，仅文件名）。
///
/// 目标目录内已有同名文件时追加 ` (n)` 后缀，绝不覆盖；同批重名同样
/// 通过后缀避让。返回项与 `files` 一一对应。
pub(crate) fn plan_destination_names(dir: &Path, files: &[TransferFile]) -> Result<Vec<PathBuf>> {
    let style = platform::path_style();
    let mut used: HashSet<localsync_proto::PathKey> = HashSet::new();
    let mut names = Vec::with_capacity(files.len());
    for file in files {
        let relative = platform::decode_relative_path(&file.name)?;
        let Some(original) = relative.file_name() else {
            return Err(EngineError::TransferState {
                detail: format!("文件名不合法：{}", file.name.display_lossy()),
            });
        };
        let mut attempt = 0_u32;
        let chosen = loop {
            let candidate = if attempt == 0 {
                original.to_os_string()
            } else {
                let mut name = original.to_os_string();
                name.push(format!(" ({attempt})"));
                name
            };
            let candidate_path = PathBuf::from(&candidate);
            let encoded = platform::encode_relative_path(&candidate_path)?;
            let key = encoded.key(style);
            let occupied =
                used.contains(&key) || std::fs::symlink_metadata(dir.join(&candidate)).is_ok();
            if !occupied {
                used.insert(key);
                break candidate_path;
            }
            attempt = attempt.saturating_add(1);
            if attempt > 10_000 {
                return Err(EngineError::TransferState {
                    detail: format!("无法为 {} 找到可用的文件名", file.name.display_lossy()),
                });
            }
        };
        names.push(chosen);
    }
    Ok(names)
}

/// 校验一个接收文件的目标名并准备临时落盘目标。
pub(crate) fn prepare_direct_target(
    dir: &Path,
    file_name: &Path,
    transfer_id: &str,
    index: u32,
) -> Result<localsync_fs::PullTarget> {
    let encoded = platform::encode_relative_path(file_name)?;
    Ok(localsync_fs::PullTarget::prepare_direct(
        dir,
        &encoded,
        transfer_id,
        index,
    )?)
}

/// 会话正忙（同步 / 预演 / 另一笔直传）时拒绝新直传请求。
pub(crate) async fn reject_offer_busy(session: &Session, transfer_id: TransferId) -> Result<()> {
    session
        .send_message(&Msg::TransferRejected(TransferRejected {
            transfer_id,
            detail: truncate_detail("当前会话正忙，请稍后再传输"),
        }))
        .await?;
    Ok(())
}

/// 中止当前直传的通用消息。
pub(crate) async fn send_abort(
    session: &Session,
    transfer_id: TransferId,
    code: FaultCode,
    detail: &str,
) -> Result<()> {
    session
        .send_message(&Msg::TransferAbort(TransferAbort {
            transfer_id,
            code,
            detail: truncate_detail(detail),
        }))
        .await?;
    Ok(())
}

fn truncate_detail(detail: &str) -> String {
    if detail.len() <= localsync_proto::MAX_DETAIL_BYTES {
        return detail.to_owned();
    }
    let mut end = localsync_proto::MAX_DETAIL_BYTES;
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    detail[..end].to_owned()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use localsync_proto::{Digest, PathBytes};

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "localsync-direct-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn plan_destination_names_never_overwrites() {
        let dir = temp_dir("names");
        std::fs::write(dir.join("a.txt"), b"old").unwrap();
        let files = vec![
            TransferFile {
                name: PathBytes::from_utf8("a.txt").unwrap(),
                size: 1,
                mtime_ns: 0,
                digest: Digest::from_bytes([1; 32]),
            },
            TransferFile {
                name: PathBytes::from_utf8("a.txt").unwrap(),
                size: 1,
                mtime_ns: 0,
                digest: Digest::from_bytes([1; 32]),
            },
        ];
        let names = plan_destination_names(&dir, &files).unwrap();
        assert_eq!(names[0], PathBuf::from("a.txt (1)"));
        assert_eq!(names[1], PathBuf::from("a.txt (2)"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prepare_files_hashes_and_rejects_dirs() {
        let dir = temp_dir("prepare");
        let file = dir.join("data.bin");
        std::fs::write(&file, b"hello").unwrap();
        let prepared = prepare_files(std::slice::from_ref(&file)).unwrap();
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].file.size, 5);
        let (expected, _) = localsync_fs::digest_file_stable(&file).unwrap();
        assert_eq!(prepared[0].file.digest, expected);
        assert!(prepare_files(std::slice::from_ref(&dir)).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
