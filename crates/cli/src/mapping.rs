//! `mapping` 子命令与 M3 CLI 辅助函数。
//!
//! 只做参数解析、路径编码与打印；事务与协议编排在 `store` / `engine`。

use std::{path::Path, sync::Arc};

use localsync_engine::{
    Engine, FixtureManifestSource, ManifestOutcome, ManifestSource, NoManifestSource,
};
use localsync_proto::{DeviceId, MappingId, SyncMode};
use localsync_store::{MappingOrigin, Store, TrustState};
use pico_args::Arguments;

use crate::{CliError, Profile, capabilities, open_store, profile};

/// `localsync mapping <list|create|accept|delete>`。
pub(crate) async fn run(args: &mut Arguments) -> Result<(), CliError> {
    let subcommand = args.subcommand()?.ok_or_else(|| {
        CliError::Message(
            "mapping 需要子命令：list / scan / create / accept / set-root / revoke / delete"
                .to_owned(),
        )
    })?;

    match subcommand.as_str() {
        "list" => {
            let profile = profile(args)?;
            let store = open_store(&profile)?;
            print_mappings(&store)?;
            Ok(())
        }
        "create" => {
            let peer_text: String = args
                .opt_value_from_str("--peer")?
                .ok_or_else(|| CliError::Message("mapping create 缺少 --peer".to_owned()))?;
            let root_text: String = args
                .opt_value_from_str("--root")?
                .ok_or_else(|| CliError::Message("mapping create 缺少 --root".to_owned()))?;
            let mode = parse_mode(args.opt_value_from_str::<_, String>("--mode")?)?;
            let profile = profile(args)?;
            let store = open_store(&profile)?;
            let peer = resolve_device(&store, &peer_text)?;
            let root_path = absolute_path(&root_text)?;
            let root = localsync_platform::encode_path(root_path)?;
            let mut engine = local_engine(&profile)?;
            let record = engine.create_mapping(peer, root, mode)?;
            println!("已创建映射：{}", record.mapping_id);
            println!(
                "对端：{}  模式：{}",
                record.peer_device_id,
                mode_label(record.default_mode)
            );
            println!("本机目录：{root_text}");
            Ok(())
        }
        "accept" => {
            let mapping_text: String = args
                .free_from_str()
                .map_err(|_| CliError::Message("mapping accept 需要映射 ID".to_owned()))?;
            let mapping_id = parse_mapping_id(&mapping_text)?;
            let root_text: String = args
                .opt_value_from_str("--root")?
                .ok_or_else(|| CliError::Message("mapping accept 缺少 --root".to_owned()))?;
            let profile = profile(args)?;
            let root_path = absolute_path(&root_text)?;
            let root = localsync_platform::encode_path(root_path)?;
            let mut engine = local_engine(&profile)?;
            let record = engine.accept_mapping(mapping_id, root)?;
            println!("已接受映射：{}", record.mapping_id);
            println!("本机目录：{root_text}");
            Ok(())
        }
        "set-root" => {
            let mapping_text: String = args
                .free_from_str()
                .map_err(|_| CliError::Message("mapping set-root 需要映射 ID".to_owned()))?;
            let mapping_id = parse_mapping_id(&mapping_text)?;
            let root_text: String = args
                .opt_value_from_str("--root")?
                .ok_or_else(|| CliError::Message("mapping set-root 缺少 --root".to_owned()))?;
            let profile = profile(args)?;
            let root_path = absolute_path(&root_text)?;
            let root = localsync_platform::encode_path(root_path)?;
            let mut engine = local_engine(&profile)?;
            let record = engine.change_mapping_root(mapping_id, root)?;
            println!("已修改映射的本机目录：{}", record.mapping_id);
            println!("本机目录：{root_text}");
            println!("旧目录的哈希缓存与基线已清空，下次同步会重新扫描。");
            Ok(())
        }
        "revoke" => {
            let mapping_text: String = args
                .free_from_str()
                .map_err(|_| CliError::Message("mapping revoke 需要映射 ID".to_owned()))?;
            let mapping_id = parse_mapping_id(&mapping_text)?;
            let profile = profile(args)?;
            let mut engine = local_engine(&profile)?;
            engine.revoke_grant(mapping_id)?;
            println!("已撤销授权（映射保留）：{mapping_id}");
            Ok(())
        }
        "delete" => {
            let mapping_text: String = args
                .free_from_str()
                .map_err(|_| CliError::Message("mapping delete 需要映射 ID".to_owned()))?;
            let mapping_id = parse_mapping_id(&mapping_text)?;
            let profile = profile(args)?;
            let mut engine = local_engine(&profile)?;
            engine.delete_mapping(mapping_id)?;
            println!("已删除映射：{mapping_id}");
            Ok(())
        }
        "scan" => {
            let mapping_text: String = args
                .free_from_str()
                .map_err(|_| CliError::Message("mapping scan 需要映射 ID".to_owned()))?;
            let mapping_id = parse_mapping_id(&mapping_text)?;
            let force = args.contains("--force");
            let profile = profile(args)?;
            let store = open_store(&profile)?;
            let mut engine =
                Engine::with_scanning(store, capabilities(), localsync_platform::path_style());
            engine.set_force_rehash(force);
            let snapshot = engine.refresh_local(mapping_id)?;
            println!(
                "扫描完成：{} 条 / {} 字节，代数 {}，摘要 {}",
                snapshot.entries.len(),
                snapshot.total_bytes,
                snapshot.generation,
                snapshot.digest.short()
            );
            println!(
                "哈希：复用 {} / 重算 {} / 写回缓存 {}；折叠碰撞 {} 处；扫描问题 {} 个",
                snapshot.reused,
                snapshot.computed,
                snapshot.hashed,
                snapshot.collisions,
                snapshot.issues
            );
            if force {
                println!("（--force：本轮忽略哈希缓存）");
            }
            Ok(())
        }
        other => Err(CliError::Message(format!(
            "未知 mapping 子命令 `{other}`，可用：list / scan / create / accept / set-root / revoke / delete"
        ))),
    }
}

fn print_mappings(store: &Store) -> Result<(), CliError> {
    let mappings = store.mappings()?;
    if mappings.is_empty() {
        println!("（没有映射）");
        return Ok(());
    }

    for record in mappings {
        println!(
            "{}  对端={}  来源={}  状态={}  模式={}",
            record.mapping_id,
            record.peer_device_id.short(),
            origin_label(record.origin),
            if record.accepted {
                "已接受"
            } else {
                "待接受"
            },
            mode_label(record.default_mode)
        );
        let root = if record.local_root.is_empty() {
            "<未选择>".to_owned()
        } else {
            localsync_platform::decode_path(&record.local_root)?
                .display()
                .to_string()
        };
        let local_digest = record
            .manifest_digest
            .map_or_else(|| "-".to_owned(), |digest| digest.short());
        let peer_digest = record
            .peer_digest
            .map_or_else(|| "-".to_owned(), |digest| digest.short());
        let pending = store.pending_count(record.mapping_id)?;
        println!(
            "  本机目录={root}  授权={}  本机代数={}  本机摘要={local_digest}  对端代数={}  对端摘要={peer_digest}  待定={pending}",
            if !record.accepted {
                "未接受"
            } else if record.grant_revoked {
                "已撤销"
            } else {
                "有效"
            },
            record.generation,
            record.peer_generation
        );
    }
    Ok(())
}

fn absolute_path(text: &str) -> Result<&Path, CliError> {
    let path = Path::new(text);
    if !path.is_absolute() {
        return Err(CliError::Message(format!(
            "本地目录必须是绝对路径：`{text}`"
        )));
    }
    Ok(path)
}

pub(crate) fn parse_mode(mode: Option<String>) -> Result<SyncMode, CliError> {
    match mode.as_deref() {
        None | Some("loose") => Ok(SyncMode::Loose),
        Some("strict") => Ok(SyncMode::Strict),
        Some(other) => Err(CliError::Message(format!(
            "--mode 只能是 loose 或 strict，收到 `{other}`"
        ))),
    }
}

fn mode_label(mode: SyncMode) -> &'static str {
    match mode {
        SyncMode::Loose => "宽松",
        SyncMode::Strict => "严格",
    }
}

fn origin_label(origin: MappingOrigin) -> &'static str {
    match origin {
        MappingOrigin::Created => "本端创建",
        MappingOrigin::Mirrored => "对端镜像",
    }
}

fn resolve_device(store: &Store, text: &str) -> Result<DeviceId, CliError> {
    let needle = text.trim().to_ascii_lowercase();
    if needle.is_empty() || !needle.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(CliError::Message(format!(
            "`{text}` 不是十六进制设备 ID 或前缀"
        )));
    }

    let matches: Vec<_> = store
        .devices()?
        .into_iter()
        .filter(|device| device.device_id.to_hex().starts_with(&needle))
        .collect();

    match matches.as_slice() {
        [] => Err(CliError::Message(format!("没有设备匹配 `{text}`"))),
        [device] => {
            if device.trust_state != TrustState::Trusted {
                return Err(CliError::Message(format!(
                    "设备 {} 尚未配对，不能创建映射",
                    device.device_id
                )));
            }
            Ok(device.device_id)
        }
        many => Err(CliError::Message(format!(
            "前缀 `{text}` 匹配 {} 台设备，请提供更长前缀",
            many.len()
        ))),
    }
}

/// 解析 32 位十六进制映射 ID。
pub(crate) fn parse_mapping_id(text: &str) -> Result<MappingId, CliError> {
    let text = text.trim();
    if text.len() != MappingId::LEN * 2 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(CliError::Message(format!(
            "映射 ID 必须是 {} 位十六进制，收到 `{text}`",
            MappingId::LEN * 2
        )));
    }

    let mut bytes = [0_u8; MappingId::LEN];
    for (index, byte) in bytes.iter_mut().enumerate() {
        let start = index * 2;
        *byte = u8::from_str_radix(&text[start..start + 2], 16)
            .map_err(|_| CliError::Message(format!("映射 ID 非法：`{text}`")))?;
    }
    Ok(MappingId::from_bytes(bytes))
}

/// M3 清单夹具；未指定 `--fixture-entries` 时不提供清单。
pub(crate) fn fixture_source(args: &mut Arguments) -> Result<Arc<dyn ManifestSource>, CliError> {
    let entries: Option<u64> = args.opt_value_from_str("--fixture-entries")?;
    let generation: Option<u64> = args.opt_value_from_str("--fixture-generation")?;

    match entries {
        Some(entries) if entries > localsync_proto::MAX_MANIFEST_ENTRIES => {
            Err(CliError::Message(format!(
                "--fixture-entries 不能超过 {}",
                localsync_proto::MAX_MANIFEST_ENTRIES
            )))
        }
        Some(entries) => Ok(Arc::new(FixtureManifestSource::new(
            entries,
            generation.unwrap_or(1),
        ))),
        None if generation.is_some() => Err(CliError::Message(
            "--fixture-generation 需要同时提供 --fixture-entries".to_owned(),
        )),
        None => Ok(Arc::new(NoManifestSource)),
    }
}

/// 本地映射操作用的引擎（不涉及会话；扫描按需触发）。
fn local_engine(profile: &Profile) -> Result<Engine, CliError> {
    Ok(Engine::with_scanning(
        open_store(profile)?,
        capabilities(),
        localsync_platform::path_style(),
    ))
}

/// 依据 `--scan` 选择引擎：真实目录扫描，或 M3 的夹具 / 空来源。
pub(crate) fn engine(
    profile: &Profile,
    capabilities: localsync_proto::Capabilities,
    scan: bool,
    source: &Arc<dyn ManifestSource>,
) -> Result<Engine, CliError> {
    let store = open_store(profile)?;
    if scan {
        Ok(Engine::with_scanning(
            store,
            capabilities,
            localsync_platform::path_style(),
        ))
    } else {
        Ok(Engine::new(store, Arc::clone(source), capabilities))
    }
}

/// 打印清单拉取终局。
pub(crate) fn print_manifest_outcome(mapping_id: MappingId, outcome: ManifestOutcome) {
    match outcome {
        ManifestOutcome::NotModified { generation, digest } => {
            println!(
                "清单未变：映射 {mapping_id}  代数 {generation}  摘要 {}",
                digest.short()
            );
        }
        ManifestOutcome::Received(summary) => {
            println!(
                "清单已接收：映射 {}  {} 条  {} 字节  代数 {}  摘要 {}",
                summary.mapping_id,
                summary.entry_count,
                summary.total_bytes,
                summary.generation,
                summary.digest.short()
            );
        }
    }
}
