//! LocalSync 双 CLI 联调工具（引擎先行阶段）。
//!
//! 子命令：
//!
//! - `discover`：广告本机并列出发现的设备（验证 mDNS）；
//! - `serve`：广告 + 接收连接 + 信任校验 + 映射对账 / 清单服务；
//! - `connect --to <ip:port | 16 位十六进制前缀>`：发现 / 直连 + 映射对账，
//!   可 `--fetch` 拉取清单，断线后按指数退避自动重连；
//! - `pull`：连接已配对设备，执行一次严格 / 宽松同步；
//! - `pair`：短码配对（`--to` 主动拨号，`--wait` 等待入站）；
//! - `mapping`：本地映射管理（M3）；
//! - `trash`：回收站列表与撤销（M6）。
//!
//! 这是边界层：只做参数解析、打印与用户确认，协议与传输逻辑在 `transport`，
//! 短码派生在 `pairing`，信任库在 `store`，身份与数据目录在 `platform`。

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod mapping;
mod trash;

use std::{
    net::SocketAddr,
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use localsync_diff::ConflictChoice;
use localsync_discovery::{
    DEVICE_ID_PREFIX_BYTES, DiscoveredPeer, Discovery, DiscoveryEvent, parse_device_id_prefix,
};
use localsync_engine::{DeletePreview, Engine, EngineError, ManifestSource, SyncTerminal};
use localsync_identity::Identity;
use localsync_pairing::{
    AttemptGate, EXPORTER_BYTES, EXPORTER_CONTEXT, EXPORTER_LABEL, GateState, derive_short_code,
};
use localsync_platform::IdentityStore;
use localsync_proto::{Bye, ByeReason, Capabilities, Fault, FaultCode, Msg, PairConfirm, PeerName};
use localsync_store::{NewDevice, Store, SyncStatus, TrustState};
use localsync_transport::{Backoff, PeerEndpoint, Session, SessionInfo};
use pico_args::Arguments;

const USAGE: &str = "\
LocalSync 联调 CLI

用法：
  localsync discover [--timeout 秒] [--name 名称] [--listen ip:port] [--data-dir 目录]
  localsync serve    [--timeout 秒] [--scan] [--name 名称] [--listen ip:port] [--data-dir 目录]
  localsync connect  --to <ip:port | 设备ID前16位> [--once] [--fetch 映射ID] [--scan]
                     [--fixture-entries N] [--fixture-generation G] [--timeout 秒] [--name 名称] [--data-dir 目录]
  localsync pull     --to <ip:port | 设备ID前16位> --mapping <映射ID> [--mode loose|strict]
                     [--conflict keep-remote|keep-both|keep-local] [--yes]
                     [--timeout 秒] [--name 名称] [--listen ip:port] [--data-dir 目录]
  localsync pair     [--to <ip:port | 设备ID前16位>] [--timeout 秒] [--name 名称] [--listen ip:port] [--data-dir 目录]
  localsync mapping list [--data-dir 目录]
  localsync mapping scan <映射ID> [--force] [--data-dir 目录]
  localsync mapping create --peer <设备ID或前缀> --root <目录> [--data-dir 目录]
  localsync mapping accept <映射ID> --root <目录> [--mode loose|strict] [--data-dir 目录]
  localsync mapping set-root <映射ID> --root <目录> [--data-dir 目录]
  localsync mapping revoke <映射ID> [--data-dir 目录]
  localsync mapping delete <映射ID> [--data-dir 目录]
  localsync trash list [--mapping <映射ID>] [--all] [--data-dir 目录]
  localsync trash restore <回收站ID> [--data-dir 目录]

说明：
  discover  广告本机并打印发现的设备（默认 10 秒）
  serve     广告并接受入站连接，只服务已配对设备；--timeout 到期退出
  connect   连到已配对设备并握手；默认断线后指数退避重连，--once 成功即退出
  pull      执行一次同步：严格模式删除前展示待删清单并二次确认，覆盖 / 删除
            一律先入回收站；--yes 跳过确认（自动化用）
  pair      短码配对：--to 主动拨号；不带 --to 时等待入站（默认 10 分钟）
  mapping   本地映射管理；scan 扫描本机目录、更新哈希缓存与代数；
            set-root 修改已接受映射的本机目录（旧缓存与基线作废）
  trash     回收站：list 查看、restore 撤销（目标已存在时拒绝覆盖）
  --conflict 冲突默认选择；逐路径选择留给后续 UI
  --yes     跳过严格模式删除确认（仍会先入回收站）
  --scan    用真实目录扫描提供清单（M4）；缺省时清单来自夹具或为空
  --force   mapping scan 时忽略哈希缓存强制重哈希
  --fixture-entries 为每条映射生成 N 条合成清单条目（未加 --scan 时生效）
  --fixture-generation 夹具目录代数（默认 1）
  --data-dir 覆盖数据目录；默认取 LOCALSYNC_DATA_DIR 或平台默认目录
";

/// 联调阶段声明的能力位。
fn capabilities() -> Capabilities {
    Capabilities::STREAMING_MANIFEST
        .union(Capabilities::MANIFEST_SKIP)
        .union(Capabilities::RESUME_OFFSET)
        .union(Capabilities::DIRTY_HINTS)
        .union(Capabilities::PIPELINED_TRANSFER)
}

#[derive(Debug, thiserror::Error)]
enum CliError {
    #[error("{0}")]
    Message(String),

    #[error("参数错误：{0}")]
    Args(#[from] pico_args::Error),

    #[error("传输层：{0}")]
    Transport(#[from] localsync_transport::TransportError),

    #[error("发现层：{0}")]
    Discovery(#[from] localsync_discovery::DiscoveryError),

    #[error("协议：{0}")]
    Proto(#[from] localsync_proto::ProtoError),

    #[error("身份：{0}")]
    Identity(#[from] localsync_identity::IdentityError),

    #[error("平台：{0}")]
    Platform(#[from] localsync_platform::PlatformError),

    #[error("配对：{0}")]
    Pairing(#[from] localsync_pairing::PairingError),

    #[error("存储：{0}")]
    Store(#[from] localsync_store::StoreError),

    #[error("引擎：{0}")]
    Engine(#[from] localsync_engine::EngineError),

    #[error("IO：{0}")]
    Io(#[from] std::io::Error),
}

/// 数据目录与数据库路径。
#[derive(Debug, Clone)]
struct Profile {
    data_dir: PathBuf,
    db_path: PathBuf,
}

/// 配对流程的终局。
#[derive(Debug, Clone, PartialEq, Eq)]
enum PairOutcome {
    Paired,
    Cancelled,
    Failed(String),
}

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("无法启动异步运行时：{error}");
            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(dispatch()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("错误：{error}");
            ExitCode::FAILURE
        }
    }
}

async fn dispatch() -> Result<(), CliError> {
    let mut args = Arguments::from_env();

    if args.contains(["-h", "--help"]) {
        print!("{USAGE}");
        return Ok(());
    }

    let Some(command) = args.subcommand()? else {
        print!("{USAGE}");
        return Ok(());
    };

    match command.as_str() {
        "discover" => run_discover(&mut args).await,
        "serve" => run_serve(&mut args).await,
        "connect" => run_connect(&mut args).await,
        "pull" => run_pull(&mut args).await,
        "pair" => run_pair(&mut args).await,
        "mapping" => mapping::run(&mut args).await,
        "trash" => trash::run(&mut args).await,
        other => Err(CliError::Message(format!(
            "未知子命令 `{other}`\n\n{USAGE}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// 子命令
// ---------------------------------------------------------------------------

async fn run_discover(args: &mut Arguments) -> Result<(), CliError> {
    let profile = profile(args)?;
    let name = peer_name(args)?;
    let timeout = duration_arg(args, "--timeout")?.unwrap_or(Duration::from_secs(10));
    let endpoint = PeerEndpoint::bind(
        load_identity(&profile)?,
        name,
        capabilities(),
        listen_addr(args)?,
    )?;

    let port = endpoint.local_addr()?.port();
    let mut discovery = Discovery::start(endpoint.device_id(), port)?;

    println!("数据目录：{}", profile.data_dir.display());
    println!("设备 ID：{}", endpoint.device_id());
    println!("监听：{}", endpoint.local_addr()?);
    println!("广告实例：{}", discovery.own_fullname());
    println!("开始发现，{} 秒后退出……", timeout.as_secs_f64());

    let deadline = Instant::now() + timeout;
    while let Some(remaining) = remaining_until(deadline) {
        drain_interface_changes(&mut discovery);

        match tokio::time::timeout(remaining, discovery.next()).await {
            Ok(Ok(DiscoveryEvent::Found(peer))) => print_peer(&peer),
            Ok(Ok(DiscoveryEvent::Removed { fullname })) => println!("下线：{fullname}"),
            Ok(Err(error)) => eprintln!("发现事件错误：{error}"),
            Err(_) => break,
        }
    }

    discovery.stop();
    Ok(())
}

async fn run_serve(args: &mut Arguments) -> Result<(), CliError> {
    let profile = profile(args)?;
    let name = peer_name(args)?;
    let timeout = duration_arg(args, "--timeout")?;
    let scan = args.contains("--scan");
    let source = mapping::fixture_source(args)?;
    let endpoint = Arc::new(PeerEndpoint::bind(
        load_identity(&profile)?,
        name,
        capabilities(),
        listen_addr(args)?,
    )?);

    let port = endpoint.local_addr()?.port();
    let mut discovery = Discovery::start(endpoint.device_id(), port)?;

    println!("数据目录：{}", profile.data_dir.display());
    println!("设备 ID：{}", endpoint.device_id());
    println!("监听：{}", endpoint.local_addr()?);
    println!("广告实例：{}", discovery.own_fullname());
    println!("等待入站连接（Ctrl-C 退出）……");

    let result = match timeout {
        Some(timeout) => {
            match tokio::time::timeout(
                timeout,
                serve_loop(&endpoint, &mut discovery, &profile, &source, scan),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    println!("到达 --timeout，退出");
                    Ok(())
                }
            }
        }
        None => serve_loop(&endpoint, &mut discovery, &profile, &source, scan).await,
    };
    result?;

    discovery.stop();
    Ok(())
}

async fn run_connect(args: &mut Arguments) -> Result<(), CliError> {
    let target_text: String = args
        .opt_value_from_str("--to")?
        .ok_or_else(|| CliError::Message("缺少 --to <ip:port | 设备ID前16位>".to_owned()))?;
    let once = args.contains("--once");
    let fetch = args.opt_value_from_str::<_, String>("--fetch")?;
    let scan = args.contains("--scan");
    let source = mapping::fixture_source(args)?;
    let profile = profile(args)?;
    let name = peer_name(args)?;
    let timeout = duration_arg(args, "--timeout")?;

    let endpoint = Arc::new(PeerEndpoint::bind(
        load_identity(&profile)?,
        name,
        capabilities(),
        listen_addr(args)?,
    )?);

    let port = endpoint.local_addr()?.port();
    let mut discovery = Discovery::start(endpoint.device_id(), port)?;

    println!("数据目录：{}", profile.data_dir.display());
    let (addr, expected_prefix) = resolve_target(&mut discovery, &target_text, timeout).await?;

    let mut backoff = Backoff::default();
    loop {
        drain_interface_changes(&mut discovery);

        match connect_once(&endpoint, addr).await {
            Ok((session, info)) => {
                if let Some(prefix) = expected_prefix {
                    let actual = session.peer_device_id();
                    if actual.as_bytes()[..DEVICE_ID_PREFIX_BYTES] != prefix {
                        return Err(CliError::Message(format!(
                            "对端设备 ID 前缀不符：发现 {prefix:02x?}，握手得到 {actual}"
                        )));
                    }
                }

                let trust = record_connection(&profile, &session, &info)?;
                if trust == TrustState::Trusted {
                    println!(
                        "已连接：{}（{}），能力 {:?}",
                        info.peer_name, info.peer_device_id, info.capabilities
                    );
                } else {
                    let hint = "设备尚未配对：请在两端运行 localsync pair";
                    eprintln!("{hint}");
                    reject_unauthorized(&session, hint).await;
                    if once {
                        discovery.stop();
                        return Err(CliError::Message(hint.to_owned()));
                    }
                }

                backoff.reset();

                if trust == TrustState::Trusted {
                    let mut engine = mapping::engine(&profile, info.capabilities, scan, &source)?;
                    let result =
                        handle_trusted_session(&mut engine, &session, fetch.as_deref(), once).await;
                    if once {
                        session.close();
                        discovery.stop();
                        return result;
                    }
                    match result {
                        Ok(()) => println!("连接断开"),
                        Err(error) => eprintln!("会话错误：{error}"),
                    }
                    session.close();
                }
            }
            Err(error) => {
                eprintln!("连接失败：{error}");
                if once {
                    discovery.stop();
                    return Err(error);
                }
            }
        }

        let delay = backoff.next_delay();
        println!(
            "{:.1} 秒后重连（第 {} 次）",
            delay.as_secs_f64(),
            backoff.attempt()
        );
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            _ = tokio::signal::ctrl_c() => {
                println!("收到 Ctrl-C，退出");
                discovery.stop();
                return Ok(());
            }
        }
    }
}

/// 已配对连接：映射对账 → 可选清单拉取 →（非 `--once`）持续服务入站请求。
async fn handle_trusted_session(
    engine: &mut Engine,
    session: &Session,
    fetch: Option<&str>,
    once: bool,
) -> Result<(), CliError> {
    engine.reconcile(session).await?;
    println!(
        "映射对账完成：{}（{}）",
        session.peer_device_id().short(),
        session.remote_address()
    );

    if let Some(text) = fetch {
        let mapping_id = mapping::parse_mapping_id(text)?;
        let outcome = engine.fetch_manifest(session, mapping_id).await?;
        mapping::print_manifest_outcome(mapping_id, outcome);
    }

    if once {
        return Ok(());
    }

    tokio::select! {
        result = engine.serve(session) => {
            if let Err(error) = result
                && !is_connection_closed(&error)
            {
                return Err(error.into());
            }
        }
        _ = tokio::signal::ctrl_c() => {
            println!("收到 Ctrl-C，退出");
        }
    }
    Ok(())
}

/// 对端正常关闭时传输层报 `Read` / `ConnectionLost`，不是协议错误。
fn is_connection_closed(error: &localsync_engine::EngineError) -> bool {
    matches!(
        error,
        localsync_engine::EngineError::Transport(
            localsync_transport::TransportError::Read { .. }
                | localsync_transport::TransportError::ConnectionLost { .. }
        )
    )
}

async fn run_pull(args: &mut Arguments) -> Result<(), CliError> {
    let target_text: String = args
        .opt_value_from_str("--to")?
        .ok_or_else(|| CliError::Message("pull 缺少 --to <ip:port | 设备ID前16位>".to_owned()))?;
    let mapping_text: String = args
        .opt_value_from_str("--mapping")?
        .ok_or_else(|| CliError::Message("pull 缺少 --mapping <映射ID>".to_owned()))?;
    let mode_override: Option<String> = args.opt_value_from_str("--mode")?;
    let conflict = parse_conflict_choice(args.opt_value_from_str("--conflict")?)?;
    let assume_yes = args.contains("--yes");
    let profile = profile(args)?;
    let name = peer_name(args)?;
    let timeout = duration_arg(args, "--timeout")?;
    let endpoint = Arc::new(PeerEndpoint::bind(
        load_identity(&profile)?,
        name,
        capabilities(),
        listen_addr(args)?,
    )?);

    let port = endpoint.local_addr()?.port();
    let mut discovery = Discovery::start(endpoint.device_id(), port)?;
    println!("数据目录：{}", profile.data_dir.display());

    let result = async {
        let (addr, expected_prefix) = resolve_target(&mut discovery, &target_text, timeout).await?;
        let (session, info) = connect_once(&endpoint, addr).await?;
        if let Some(prefix) = expected_prefix
            && session.peer_device_id().as_bytes()[..DEVICE_ID_PREFIX_BYTES] != prefix
        {
            return Err(CliError::Message(format!(
                "对端设备 ID 前缀不符：发现 {prefix:02x?}，握手得到 {}",
                session.peer_device_id()
            )));
        }

        match record_connection(&profile, &session, &info)? {
            TrustState::Trusted => {}
            _ => {
                let hint = "设备尚未配对：请先在两端运行 localsync pair";
                reject_unauthorized(&session, hint).await;
                return Err(CliError::Message(hint.to_owned()));
            }
        }
        println!(
            "已连接：{}（{}），能力 {:?}",
            info.peer_name, info.peer_device_id, info.capabilities
        );

        let mapping_id = mapping::parse_mapping_id(&mapping_text)?;
        let mut engine = Engine::with_scanning(
            open_store(&profile)?,
            info.capabilities,
            localsync_platform::path_style(),
        );
        engine.reconcile(&session).await?;
        let record = engine
            .mapping(mapping_id)?
            .ok_or_else(|| CliError::Message(format!("映射 {mapping_id} 不存在")))?;
        if record.peer_device_id != session.peer_device_id() {
            return Err(CliError::Message(format!(
                "映射 {mapping_id} 属于设备 {}，与当前连接 {} 不符",
                record.peer_device_id,
                session.peer_device_id()
            )));
        }
        let mode = match mode_override {
            Some(text) => mapping::parse_mode(Some(text))?,
            None => record.default_mode,
        };

        let log_id = engine.store_mut().begin_sync(
            mapping_id,
            localsync_engine::generate_session_id()?,
            *session.peer_device_id().as_bytes(),
            mode,
            true,
            now_ms(),
        )?;

        let mut last: Option<(localsync_proto::PathBytes, u64)> = None;
        let mut progress = |update: localsync_engine::PullProgress| {
            let percent = update
                .received
                .saturating_mul(100)
                .checked_div(update.total)
                .unwrap_or(100);
            let bucket = percent / 10;
            let changed = last
                .as_ref()
                .is_none_or(|(path, seen)| path != &update.path || *seen != bucket);
            if changed {
                println!(
                    "拉取 {}：{percent}%（{}/{}）{}",
                    update.path.display_lossy(),
                    update.received,
                    update.total,
                    if update.resumed_from > 0 {
                        format!("，从 {} 续传", update.resumed_from)
                    } else {
                        String::new()
                    }
                );
                last = Some((update.path.clone(), bucket));
            }
        };

        let peer_name = info.peer_name.to_string();
        let mut confirm = |preview: &DeletePreview| {
            if assume_yes {
                return true;
            }
            println!(
                "严格模式：以对端 {peer_name} 为源，将把本机 {} / {} 个条目移入回收站{}",
                preview.deletions.len(),
                preview.total_entries,
                if preview.first_strict_sync {
                    "（首次严格同步）"
                } else {
                    ""
                }
            );
            for path in preview.deletions.iter().take(20) {
                println!("  - {}", path.display_lossy());
            }
            if preview.deletions.len() > 20 {
                println!("  …… 共 {} 项", preview.deletions.len());
            }
            print!("确认执行？[y/N] ");
            let _ = std::io::Write::flush(&mut std::io::stdout());
            read_confirmation_blocking()
        };

        let result = engine
            .sync_mapping(
                &session,
                mapping_id,
                mode,
                &std::collections::HashMap::new(),
                conflict,
                Some(log_id),
                &mut confirm,
                &mut progress,
            )
            .await;

        match result {
            Ok(summary) => {
                let status = match summary.terminal {
                    SyncTerminal::Consistent => SyncStatus::Consistent,
                    SyncTerminal::Pending => SyncStatus::Pending,
                    SyncTerminal::Inconsistent => SyncStatus::Failed,
                    // CLI 不接取消令牌；保留分支只为穷举。
                    SyncTerminal::Cancelled => SyncStatus::Failed,
                };
                let reason = match summary.terminal {
                    SyncTerminal::Inconsistent => {
                        Some(format!("一致性校验仍有 {} 项差异", summary.verify_diff))
                    }
                    SyncTerminal::Cancelled => Some("用户取消".to_owned()),
                    _ => None,
                };
                engine.store_mut().finish_sync(
                    log_id,
                    status,
                    Some(summary.verify_diff),
                    reason.as_deref(),
                    now_ms(),
                )?;
                println!(
                    "同步完成：拉取文件 {}（续传 {}）/ {} 字节 / 新建目录 {}",
                    summary.pulled_files,
                    summary.resumed_files,
                    summary.pulled_bytes,
                    summary.created_dirs
                );
                println!(
                    "删除：文件 {} / 目录 {} / {} 字节 / 冲突归档 {} / 冲突处理 {}",
                    summary.deleted_files,
                    summary.deleted_dirs,
                    summary.deleted_bytes,
                    summary.archived_conflicts,
                    summary.conflicts_resolved
                );
                println!(
                    "其他：待定 {} / 折叠碰撞 {} / 宽松保留 {} / 校验差异 {}",
                    summary.pending,
                    summary.collisions,
                    summary.retained_local,
                    summary.verify_diff
                );
                match summary.terminal {
                    SyncTerminal::Consistent => println!("结论：一致"),
                    SyncTerminal::Pending => {
                        println!(
                            "结论：未完全一致（{} 项待定，可用 --conflict 重新选择）",
                            summary.pending
                        )
                    }
                    SyncTerminal::Inconsistent => println!(
                        "结论：失败（同步后校验仍有 {} 项差异）",
                        summary.verify_diff
                    ),
                    SyncTerminal::Cancelled => println!("结论：已停止（用户取消）"),
                }
                finish_session(&session).await;
                if summary.terminal == SyncTerminal::Inconsistent {
                    Err(CliError::Message(
                        "同步后一致性校验未通过；本机已写入的内容请按上面的差异清单复查".to_owned(),
                    ))
                } else {
                    Ok(())
                }
            }
            Err(error) if is_busy(&error) => {
                let _ = engine.store_mut().finish_sync(
                    log_id,
                    SyncStatus::Failed,
                    None,
                    Some("同步方向被占用（Busy）"),
                    now_ms(),
                );
                println!("对端正在执行同步：本端退让，转入服务模式等待对端完成……");
                match engine.serve(&session).await {
                    Ok(()) => {}
                    Err(error) if is_connection_closed(&error) => {}
                    Err(error) => eprintln!("服务对端时出错：{error}"),
                }
                session.close();
                Ok(())
            }
            Err(error) => {
                let _ = engine.store_mut().finish_sync(
                    log_id,
                    SyncStatus::Failed,
                    None,
                    Some(&error.to_string()),
                    now_ms(),
                );
                session.close();
                Err(CliError::Engine(error))
            }
        }
    }
    .await;

    discovery.stop();
    result
}

async fn run_pair(args: &mut Arguments) -> Result<(), CliError> {
    let target_text: Option<String> = args.opt_value_from_str("--to")?;
    let wait_mode = args.contains("--wait");
    if wait_mode && target_text.is_some() {
        return Err(CliError::Message(
            "--to 与 --wait 只能二选一：--to 主动拨号，--wait 等待入站".to_owned(),
        ));
    }

    let profile = profile(args)?;
    let name = peer_name(args)?;
    let timeout = duration_arg(args, "--timeout")?;
    let endpoint = PeerEndpoint::bind(
        load_identity(&profile)?,
        name,
        capabilities(),
        listen_addr(args)?,
    )?;

    let port = endpoint.local_addr()?.port();
    let mut discovery = Discovery::start(endpoint.device_id(), port)?;

    println!("数据目录：{}", profile.data_dir.display());
    println!("设备 ID：{}", endpoint.device_id());
    println!("监听：{}", endpoint.local_addr()?);
    println!("广告实例：{}", discovery.own_fullname());

    let mut gate = AttemptGate::default();
    let result = match target_text {
        Some(text) => {
            let (addr, expected_prefix) = resolve_target(&mut discovery, &text, timeout).await?;
            println!("连接 {addr} 进行配对……");
            pair_dial(&endpoint, &profile, addr, expected_prefix, &mut gate).await
        }
        None => {
            println!("等待对端发起配对（Ctrl-C 退出）……");
            pair_wait(&endpoint, &profile, &mut discovery, &mut gate, timeout).await
        }
    };

    discovery.stop();
    result
}

// ---------------------------------------------------------------------------
// 配对
// ---------------------------------------------------------------------------

async fn pair_dial(
    endpoint: &PeerEndpoint,
    profile: &Profile,
    addr: SocketAddr,
    expected_prefix: Option<[u8; DEVICE_ID_PREFIX_BYTES]>,
    gate: &mut AttemptGate,
) -> Result<(), CliError> {
    let (session, info) = connect_once(endpoint, addr).await?;

    if let Some(prefix) = expected_prefix
        && session.peer_device_id().as_bytes()[..DEVICE_ID_PREFIX_BYTES] != prefix
    {
        return Err(CliError::Message(format!(
            "对端设备 ID 前缀不符：发现 {prefix:02x?}，握手得到 {}",
            session.peer_device_id()
        )));
    }

    match pair_over_session(profile, &session, &info, gate).await? {
        PairOutcome::Paired => Ok(()),
        PairOutcome::Cancelled => {
            println!("配对已取消");
            Ok(())
        }
        PairOutcome::Failed(reason) => Err(CliError::Message(format!("配对失败：{reason}"))),
    }
}

async fn pair_wait(
    endpoint: &PeerEndpoint,
    profile: &Profile,
    discovery: &mut Discovery,
    gate: &mut AttemptGate,
    timeout: Option<Duration>,
) -> Result<(), CliError> {
    let limit = timeout.unwrap_or(Duration::from_secs(600));
    let deadline = Instant::now() + limit;
    // 固定入站握手 future：发现事件先到时不能丢弃正在握手的连接。
    let mut accept = Box::pin(endpoint.accept());

    loop {
        let remaining = remaining_until(deadline).ok_or_else(|| {
            CliError::Message(format!("{} 秒内没有完成配对", limit.as_secs_f64()))
        })?;

        tokio::select! {
            accepted = tokio::time::timeout(remaining, accept.as_mut()) => {
                match accepted {
                    Err(_) => {
                        return Err(CliError::Message(format!(
                            "{} 秒内没有完成配对",
                            limit.as_secs_f64()
                        )));
                    }
                    Ok(Err(error)) => return Err(error.into()),
                    Ok(Ok(session)) => {
                        accept = Box::pin(endpoint.accept());
                        let peer_id = session.peer_device_id();
                        match session.establish(None).await {
                            Ok(info) => match pair_over_session(profile, &session, &info, gate).await {
                                Ok(PairOutcome::Paired) => return Ok(()),
                                Ok(PairOutcome::Cancelled) => println!("配对已取消，继续等待……"),
                                Ok(PairOutcome::Failed(reason)) => {
                                    println!("配对失败（{reason}），继续等待……");
                                }
                                Err(error) => eprintln!("配对错误：{error}"),
                            },
                            Err(error) => eprintln!("入站握手失败（{peer_id}）：{error}"),
                        }
                        session.close();
                    }
                }
            }
            event = discovery.next() => {
                match event {
                    Ok(DiscoveryEvent::Found(peer)) => print_peer(&peer),
                    Ok(DiscoveryEvent::Removed { fullname }) => println!("下线：{fullname}"),
                    Err(error) => eprintln!("发现事件错误：{error}"),
                }
            }
        }
    }
}

/// 在已握手的连接上完成短码配对。两端调用同一序列：
/// 派生短码 → 用户确认 → 各发 `PairConfirm` → 各读对端 `PairConfirm` → 互发 `Bye`。
async fn pair_over_session(
    profile: &Profile,
    session: &Session,
    info: &SessionInfo,
    gate: &mut AttemptGate,
) -> Result<PairOutcome, CliError> {
    let peer = info.peer_device_id;

    if already_trusted(profile, peer)? {
        println!("设备 {} 已配对，无需重复配对", info.peer_name);
        finish_session(session).await;
        return Ok(PairOutcome::Paired);
    }

    if let GateState::Cooling { remaining, stage } = gate.state(peer, Instant::now()) {
        let detail = format!(
            "配对失败次数过多（第 {stage} 次冷却），请 {:.0} 秒后重试",
            remaining.as_secs_f64()
        );
        println!("{detail}");
        reject_unauthorized(session, &detail).await;
        return Ok(PairOutcome::Failed("冷却中".to_owned()));
    }

    let mut exporter = [0_u8; EXPORTER_BYTES];
    session.export_keying_material(EXPORTER_LABEL, EXPORTER_CONTEXT, &mut exporter)?;
    let code = derive_short_code(
        &exporter,
        session.local_public_key(),
        session.peer_public_key(),
    )?;

    println!("对端：{}（{}）", info.peer_name, peer);
    println!("短码：{code}");
    print!("两端显示一致后按 y 确认，其他任意键取消：");
    std::io::Write::flush(&mut std::io::stdout())?;

    if !read_confirmation().await? {
        close_with(session, FaultCode::Aborted, "用户在配对确认时取消").await;
        return Ok(PairOutcome::Cancelled);
    }

    let local_hash = code.to_digest();
    session
        .send_message(&Msg::PairConfirm(PairConfirm {
            code_hash: local_hash,
        }))
        .await?;

    // 本端确认后对端可能还在看屏幕，给一个上限，避免半开连接永久占用等待流程。
    let peer_message = tokio::time::timeout(Duration::from_secs(120), session.recv_message())
        .await
        .map_err(|_| CliError::Message("等待对端配对确认超时".to_owned()))??;

    match peer_message {
        Msg::PairConfirm(confirm) if confirm.code_hash == local_hash => {
            let mut store = open_store(profile)?;
            store.pair_device(
                &new_device(info),
                &session.remote_address().to_string(),
                now_ms(),
            )?;
            gate.record_success(peer);
            println!("配对成功：{}（{}）", info.peer_name, peer);
            finish_session(session).await;
            Ok(PairOutcome::Paired)
        }
        Msg::PairConfirm(_) => {
            let state = gate.record_failure(peer, Instant::now());
            let detail = match state {
                GateState::Cooling { remaining, .. } => format!(
                    "短码不一致，配对被拒绝；冷却 {:.0} 秒",
                    remaining.as_secs_f64()
                ),
                GateState::Ready => "短码不一致，配对被拒绝".to_owned(),
            };
            reject_unauthorized(session, &detail).await;
            Ok(PairOutcome::Failed(detail))
        }
        Msg::Fault(fault) => {
            // 用户主动取消（Aborted）不算配对失败，只有短码 / 信任被拒才进限速。
            if fault.code == FaultCode::Unauthorized {
                gate.record_failure(peer, Instant::now());
            }
            session.close();
            Ok(PairOutcome::Failed(format!("对端拒绝：{}", fault.detail)))
        }
        other => {
            session.close();
            Err(CliError::Message(format!(
                "配对期望 PairConfirm，收到 {}",
                other.kind()
            )))
        }
    }
}

fn already_trusted(profile: &Profile, peer: localsync_proto::DeviceId) -> Result<bool, CliError> {
    let store = open_store(profile)?;
    Ok(store
        .device(peer)?
        .is_some_and(|record| record.trust_state == TrustState::Trusted))
}

// ---------------------------------------------------------------------------
// 内部实现
// ---------------------------------------------------------------------------

async fn serve_loop(
    endpoint: &PeerEndpoint,
    discovery: &mut Discovery,
    profile: &Profile,
    source: &Arc<dyn ManifestSource>,
    scan: bool,
) -> Result<(), CliError> {
    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                match incoming {
                    Ok(session) => {
                        let peer_id = session.peer_device_id();
                        match session.establish(None).await {
                            Ok(info) => match record_connection(profile, &session, &info) {
                                Ok(TrustState::Trusted) => {
                                    println!(
                                        "入站握手成功（已配对）：{}（{}），能力 {:?}",
                                        info.peer_name, info.peer_device_id, info.capabilities
                                    );
                                    let source = Arc::clone(source);
                                    let capabilities = info.capabilities;
                                    let profile = profile.clone();
                                    tokio::spawn(async move {
                                        let mut engine = match mapping::engine(
                                            &profile,
                                            capabilities,
                                            scan,
                                            &source,
                                        ) {
                                            Ok(engine) => engine,
                                            Err(error) => {
                                                eprintln!("无法创建引擎：{error}");
                                                session.close();
                                                return;
                                            }
                                        };
                                        let change = match engine.reconcile(&session).await {
                                            Ok(change) => change,
                                            Err(error) => {
                                                eprintln!("映射对账失败：{error}");
                                                session.close();
                                                return;
                                            }
                                        };
                                        println!(
                                            "映射对账完成：{}（{}）新增 {} / 更新 {} / 删除 {} / 对端撤销授权 {} / 待接受 {}",
                                            session.peer_device_id().short(),
                                            session.remote_address(),
                                            change.added,
                                            change.updated,
                                            change.deleted,
                                            change.revoked,
                                            change.pending_total
                                        );
                                        match engine.serve(&session).await {
                                            Ok(()) => println!(
                                                "会话结束：{}",
                                                session.peer_device_id().short()
                                            ),
                                            Err(error) if is_connection_closed(&error) => {
                                                println!(
                                                    "连接断开：{}",
                                                    session.peer_device_id().short()
                                                );
                                            }
                                            Err(error) => eprintln!("会话错误：{error}"),
                                        }
                                        session.close();
                                    });
                                }
                                Ok(_) => {
                                    let hint = "设备尚未配对：请先用 localsync pair 配对";
                                    println!("拒绝未配对设备 {peer_id}：{hint}");
                                    reject_unauthorized(&session, hint).await;
                                }
                                Err(error) => eprintln!("信任库读取失败（{peer_id}）：{error}"),
                            },
                            Err(error) => eprintln!("入站握手失败（{peer_id}）：{error}"),
                        }
                    }
                    Err(error) => eprintln!("接受连接失败：{error}"),
                }
            }
            event = discovery.next() => {
                match event {
                    Ok(DiscoveryEvent::Found(peer)) => print_peer(&peer),
                    Ok(DiscoveryEvent::Removed { fullname }) => println!("下线：{fullname}"),
                    Err(error) => eprintln!("发现事件错误：{error}"),
                }
            }
            _ = tokio::signal::ctrl_c() => {
                println!("收到 Ctrl-C，退出");
                return Ok(());
            }
        }
    }
}

async fn connect_once(
    endpoint: &PeerEndpoint,
    addr: SocketAddr,
) -> Result<(Session, SessionInfo), CliError> {
    let session = endpoint.dial(addr, None).await?;
    let info = session.establish(None).await?;
    Ok((session, info))
}

/// 把握手结果写进信任库并返回现有信任状态。
fn record_connection(
    profile: &Profile,
    session: &Session,
    info: &SessionInfo,
) -> Result<TrustState, CliError> {
    let mut store = open_store(profile)?;
    let addr = session.remote_address().to_string();
    Ok(store.note_connection(&new_device(info), &addr, now_ms())?)
}

fn new_device(info: &SessionInfo) -> NewDevice {
    NewDevice {
        device_id: info.peer_device_id,
        public_key: info.peer_public_key.clone(),
        display_name: info.peer_name.to_string(),
        trust_state: TrustState::Pending,
        now_ms: now_ms(),
    }
}

fn open_store(profile: &Profile) -> Result<Store, CliError> {
    std::fs::create_dir_all(&profile.data_dir)?;
    let mut store = Store::open(&profile.db_path)?;
    // 崩溃恢复：本进程启动时，上一次运行遗留的进行中会话一律补记为失败。
    // 同一数据目录不支持多个并发 CLI 进程；引擎内部只打开一次 Store。
    store.interrupt_in_progress(now_ms())?;
    Ok(store)
}

fn load_identity(profile: &Profile) -> Result<Identity, CliError> {
    let mut store = IdentityStore::new(&profile.data_dir);
    let identity = store.load_or_create()?;
    if !store.protection().is_system_key_store() {
        eprintln!("警告：私钥仅受文件权限保护（0700 目录 + 0600 文件），系统级密钥存储不可用");
    }
    Ok(identity)
}

fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

/// 告知对端被拒绝，然后关闭连接。失败只影响对端提示，不影响本端流程。
async fn reject_unauthorized(session: &Session, detail: &str) {
    close_with(session, FaultCode::Unauthorized, detail).await;
}

/// 发送 `Fault` + `Bye` 后等对端读完再关连接。
///
/// 直接 `close()` 会让 QUIC 丢弃尚未送达的帧，对端只能看到 connection lost，
/// 拿不到可读的拒绝原因。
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

/// 正常收尾：互发 `Bye` 并等对端读完，避免关闭连接时丢掉刚发出的确认。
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

/// 严格模式删除确认（在引擎回调里同步读取，回调本身不是 async）。
fn read_confirmation_blocking() -> bool {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && is_affirmative(&line)
}

fn parse_conflict_choice(text: Option<String>) -> Result<Option<ConflictChoice>, CliError> {
    match text.as_deref() {
        None => Ok(None),
        Some("keep-remote") => Ok(Some(ConflictChoice::KeepRemote)),
        Some("keep-both") => Ok(Some(ConflictChoice::KeepBoth)),
        Some("keep-local") => Ok(Some(ConflictChoice::KeepLocal)),
        Some(other) => Err(CliError::Message(format!(
            "--conflict 只接受 keep-remote / keep-both / keep-local，收到 `{other}`"
        ))),
    }
}

fn is_busy(error: &EngineError) -> bool {
    matches!(
        error,
        EngineError::PeerFault {
            code: FaultCode::Busy,
            ..
        } | EngineError::StrictBusy { .. }
    )
}

async fn read_confirmation() -> Result<bool, CliError> {
    let handle = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map(|_| line)
    });
    let line = handle
        .await
        .map_err(|error| CliError::Message(format!("读取输入失败：{error}")))??;
    Ok(is_affirmative(&line))
}

fn is_affirmative(line: &str) -> bool {
    matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes" | "是"
    )
}

async fn resolve_target(
    discovery: &mut Discovery,
    target_text: &str,
    timeout: Option<Duration>,
) -> Result<(SocketAddr, Option<[u8; DEVICE_ID_PREFIX_BYTES]>), CliError> {
    match parse_target(target_text)? {
        Target::Addr(addr) => {
            println!("直连（手动 IP 兜底）：{addr}");
            Ok((addr, None))
        }
        Target::Prefix(prefix) => {
            let wait = timeout.unwrap_or(Duration::from_secs(15));
            println!(
                "等待发现设备 {}（最多 {} 秒）……",
                hex(prefix.as_slice()),
                wait.as_secs_f64()
            );
            let peer = resolve_prefix(discovery, prefix, wait).await?;
            println!("发现：{}（{}）", hex(prefix.as_slice()), peer.host);
            let addr = peer
                .first_addr()
                .ok_or_else(|| CliError::Message("对端没有可用地址".to_owned()))?;
            Ok((addr, Some(prefix)))
        }
    }
}

async fn resolve_prefix(
    discovery: &mut Discovery,
    prefix: [u8; DEVICE_ID_PREFIX_BYTES],
    timeout: Duration,
) -> Result<DiscoveredPeer, CliError> {
    let deadline = Instant::now() + timeout;
    while let Some(remaining) = remaining_until(deadline) {
        match tokio::time::timeout(remaining, discovery.next()).await {
            Ok(Ok(DiscoveryEvent::Found(peer))) if peer.device_id_prefix == prefix => {
                return Ok(peer);
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => eprintln!("发现事件错误：{error}"),
            Err(_) => break,
        }
    }

    Err(CliError::Message(format!(
        "在 {} 秒内未发现设备 {}",
        timeout.as_secs_f64(),
        hex(prefix.as_slice())
    )))
}

fn drain_interface_changes(discovery: &mut Discovery) {
    if discovery.poll_interface_changed() {
        println!("本机网卡地址变化，重新注册广告");
        if let Err(error) = discovery.reregister() {
            eprintln!("重新注册失败：{error}");
        }
    }
}

fn print_peer(peer: &DiscoveredPeer) {
    let addresses: Vec<String> = peer.addresses.iter().map(ToString::to_string).collect();
    println!(
        "发现：{}  版本 {}  主机 {}  地址 {}",
        hex(peer.device_id_prefix.as_slice()),
        peer.protocol_version,
        peer.host,
        addresses.join(", ")
    );
}

enum Target {
    Addr(SocketAddr),
    Prefix([u8; DEVICE_ID_PREFIX_BYTES]),
}

fn parse_target(text: &str) -> Result<Target, CliError> {
    if let Ok(addr) = text.parse::<SocketAddr>() {
        return Ok(Target::Addr(addr));
    }
    if let Some(prefix) = parse_device_id_prefix(text) {
        return Ok(Target::Prefix(prefix));
    }
    Err(CliError::Message(format!(
        "`{text}` 既不是 ip:port，也不是 16 位十六进制设备 ID 前缀"
    )))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn profile(args: &mut Arguments) -> Result<Profile, CliError> {
    let data_dir = match args.opt_value_from_str::<_, String>("--data-dir")? {
        Some(dir) => PathBuf::from(dir),
        None => localsync_platform::default_data_dir()?,
    };
    let db_path = data_dir.join("localsync.db");
    Ok(Profile { data_dir, db_path })
}

fn peer_name(args: &mut Arguments) -> Result<PeerName, CliError> {
    let name: String = args
        .opt_value_from_str("--name")?
        .unwrap_or_else(|| "localsync".to_owned());
    Ok(PeerName::new(name)?)
}

fn listen_addr(args: &mut Arguments) -> Result<SocketAddr, CliError> {
    let text: String = args
        .opt_value_from_str("--listen")?
        .unwrap_or_else(|| "0.0.0.0:0".to_owned());
    text.parse::<SocketAddr>()
        .map_err(|_| CliError::Message(format!("--listen 需要 ip:port，收到 `{text}`")))
}

fn duration_arg(args: &mut Arguments, key: &'static str) -> Result<Option<Duration>, CliError> {
    let seconds: Option<f64> = args.opt_value_from_str(key)?;
    match seconds {
        Some(seconds) if seconds.is_finite() && seconds > 0.0 => {
            Ok(Some(Duration::from_secs_f64(seconds)))
        }
        Some(_) => Err(CliError::Message(format!("{key} 必须是正数秒"))),
        None => Ok(None),
    }
}

fn remaining_until(deadline: Instant) -> Option<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        None
    } else {
        Some(remaining)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_addr_and_prefix_targets() {
        assert!(matches!(
            parse_target("192.168.1.9:47821").unwrap(),
            Target::Addr(_)
        ));
        assert!(matches!(
            parse_target("0102030405060708").unwrap(),
            Target::Prefix(prefix) if prefix == [1, 2, 3, 4, 5, 6, 7, 8]
        ));
        assert!(parse_target("not-a-target").is_err());
    }

    #[test]
    fn accepts_only_explicit_affirmatives() {
        assert!(is_affirmative("y\n"));
        assert!(is_affirmative(" Y "));
        assert!(is_affirmative("yes"));
        assert!(is_affirmative("是"));
        assert!(!is_affirmative(""));
        assert!(!is_affirmative("n"));
        assert!(!is_affirmative("确认"));
    }
}
