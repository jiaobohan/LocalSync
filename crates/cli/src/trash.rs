//! `trash` 子命令：回收站列表与撤销。
//!
//! 只做参数解析、展示与调用 `fs` / `store`；文件移动与索引事务分别归
//! `localsync-fs` 与 `localsync-store`。

use localsync_platform as platform;
use localsync_proto::MappingId;
use localsync_store::TrashEntry;
use pico_args::Arguments;

use crate::{CliError, open_store, profile};

/// `localsync trash <list|restore>`。
pub(crate) async fn run(args: &mut Arguments) -> Result<(), CliError> {
    let subcommand = args
        .subcommand()?
        .ok_or_else(|| CliError::Message("trash 需要子命令：list / restore".to_owned()))?;
    match subcommand.as_str() {
        "list" => list(args),
        "restore" => restore(args),
        other => Err(CliError::Message(format!(
            "未知 trash 子命令 `{other}`；可用 list / restore"
        ))),
    }
}

fn list(args: &mut Arguments) -> Result<(), CliError> {
    let mapping_text: Option<String> = args.opt_value_from_str("--mapping")?;
    let include_restored = args.contains("--all");
    let profile = profile(args)?;
    let store = open_store(&profile)?;

    let mappings = match mapping_text {
        Some(text) => {
            let mapping_id = parse_mapping(&text)?;
            let record = store
                .mapping(mapping_id)?
                .ok_or_else(|| CliError::Message(format!("映射 {mapping_id} 不存在")))?;
            vec![record]
        }
        None => store.mappings()?,
    };

    let mut total = 0;
    for record in mappings {
        let entries = store.trash_entries(record.mapping_id, include_restored)?;
        if entries.is_empty() {
            continue;
        }
        let root = platform::root_from_bytes(&record.local_root)?;
        println!(
            "映射 {}（{}）回收站：{} 条{}",
            record.mapping_id,
            root.display(),
            entries.len(),
            if include_restored {
                "（含已恢复）"
            } else {
                ""
            }
        );
        for entry in entries {
            total += 1;
            print_entry(&root, &entry);
        }
    }
    if total == 0 {
        println!("回收站为空");
    } else {
        println!("共 {total} 条；`trash restore <ID>` 可撤销（目标已存在时拒绝覆盖）");
    }
    Ok(())
}

fn print_entry(root: &std::path::Path, entry: &TrashEntry) {
    let original = platform::decode_path(&entry.original_path)
        .map(|relative| root.join(relative).display().to_string())
        .unwrap_or_else(|_| "<路径损坏>".to_owned());
    let trash = platform::decode_path(&entry.trash_path);
    let state = if entry.restored_at.is_some() {
        "已恢复"
    } else if trash
        .as_ref()
        .is_ok_and(|relative| localsync_fs::trash_exists(root, relative))
    {
        "可撤销"
    } else {
        "缺失"
    };
    let kind = match entry.kind {
        localsync_proto::EntryKind::File => "文件",
        localsync_proto::EntryKind::Dir => "目录",
    };
    let now = crate::now_ms();
    let deleted = format!(
        "{:.1} 天前",
        (now.saturating_sub(entry.deleted_at)) as f64 / 86_400_000.0
    );
    let expiry = if entry.expires_at > now {
        format!(
            "{} 天后过期",
            (entry.expires_at - now).div_euclid(86_400_000)
        )
    } else {
        "已过期".to_owned()
    };
    println!(
        "  #{:<6} {state:<4} {kind}  {original}  {} 字节  {deleted}  {expiry}",
        entry.trash_id, entry.size
    );
}

fn restore(args: &mut Arguments) -> Result<(), CliError> {
    let text: String = args
        .free_from_str()
        .map_err(|_| CliError::Message("trash restore 需要回收站 ID".to_owned()))?;
    let trash_id: i64 = text
        .parse()
        .map_err(|_| CliError::Message(format!("回收站 ID 必须是整数，收到 `{text}`")))?;
    let profile = profile(args)?;
    let mut store = open_store(&profile)?;

    let entry = store
        .trash_entry(trash_id)?
        .ok_or_else(|| CliError::Message(format!("回收站记录 {trash_id} 不存在")))?;
    if entry.restored_at.is_some() {
        return Err(CliError::Message(format!(
            "回收站记录 {trash_id} 已经恢复过"
        )));
    }
    let record = store
        .mapping(entry.mapping_id)?
        .ok_or_else(|| CliError::Message(format!("映射 {} 已删除", entry.mapping_id)))?;
    let root = platform::root_from_bytes(&record.local_root)?;
    let original = platform::decode_path(&entry.original_path)?;
    let trash = platform::decode_path(&entry.trash_path)?;

    localsync_fs::restore_from_trash(&root, &original, &trash)
        .map_err(|error| CliError::Message(error.to_string()))?;
    store.mark_trash_restored(trash_id, crate::now_ms())?;
    println!(
        "已恢复 #{} → {}",
        entry.trash_id,
        root.join(&original).display()
    );
    println!("提示：若当前是严格模式且源端没有该条目，下一次同步会再次把它移入回收站");
    Ok(())
}

fn parse_mapping(text: &str) -> Result<MappingId, CliError> {
    crate::mapping::parse_mapping_id(text)
}
