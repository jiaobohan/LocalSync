//! LocalSync 双 CLI 联调工具（引擎先行阶段）。
//!
//! 三个子命令：
//!
//! - `discover`：广告本机并列出发现的设备（验证 mDNS）；
//! - `serve`：广告 + 接收连接 + 双向握手（对端用 `connect`）；
//! - `connect --to <ip:port | 16 位十六进制前缀>`：发现 / 直连 + 握手，
//!   断线后按指数退避自动重连。
//!
//! 这是边界层：只做参数解析与打印，所有协议与传输逻辑都在 `transport` / `discovery`。
//! M1 身份是临时生成的（M2 接入安全存储后才持久）。

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::{
    net::SocketAddr,
    process::ExitCode,
    sync::Arc,
    time::{Duration, Instant},
};

use localsync_discovery::{
    DEVICE_ID_PREFIX_BYTES, DiscoveredPeer, Discovery, DiscoveryEvent, parse_device_id_prefix,
};
use localsync_identity::Identity;
use localsync_proto::{Capabilities, PeerName};
use localsync_transport::{Backoff, PeerEndpoint, Session, SessionInfo};
use pico_args::Arguments;

const USAGE: &str = "\
LocalSync 联调 CLI

用法：
  localsync discover [--timeout 秒] [--name 名称] [--listen ip:port]
  localsync serve    [--timeout 秒] [--name 名称] [--listen ip:port]
  localsync connect  --to <ip:port | 设备ID前16位> [--once] [--timeout 秒] [--name 名称]

说明：
  discover  广告本机并打印发现的设备（默认 10 秒）
  serve     广告并接受入站连接，逐条打印握手结果；--timeout 到期退出
  connect   连到目标设备并握手；默认断线后指数退避重连，--once 成功即退出
";

/// 联调阶段声明的能力位。
fn capabilities() -> Capabilities {
    Capabilities::STREAMING_MANIFEST
        .union(Capabilities::MANIFEST_SKIP)
        .union(Capabilities::DIRTY_HINTS)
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

    #[error("IO：{0}")]
    Io(#[from] std::io::Error),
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
        other => Err(CliError::Message(format!(
            "未知子命令 `{other}`\n\n{USAGE}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// 子命令
// ---------------------------------------------------------------------------

async fn run_discover(args: &mut Arguments) -> Result<(), CliError> {
    let name = peer_name(args)?;
    let timeout = duration_arg(args, "--timeout")?.unwrap_or(Duration::from_secs(10));
    let endpoint = PeerEndpoint::bind(
        Identity::generate()?,
        name,
        capabilities(),
        listen_addr(args)?,
    )?;

    let port = endpoint.local_addr()?.port();
    let mut discovery = Discovery::start(endpoint.device_id(), port)?;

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
    let name = peer_name(args)?;
    let timeout = duration_arg(args, "--timeout")?;
    let endpoint = Arc::new(PeerEndpoint::bind(
        Identity::generate()?,
        name,
        capabilities(),
        listen_addr(args)?,
    )?);

    let port = endpoint.local_addr()?.port();
    let mut discovery = Discovery::start(endpoint.device_id(), port)?;

    println!("设备 ID：{}", endpoint.device_id());
    println!("监听：{}", endpoint.local_addr()?);
    println!("广告实例：{}", discovery.own_fullname());
    println!("等待入站连接（Ctrl-C 退出）……");

    let mut sessions: Vec<Session> = Vec::new();
    let result = match timeout {
        Some(timeout) => {
            match tokio::time::timeout(
                timeout,
                serve_loop(&endpoint, &mut discovery, &mut sessions),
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
        None => serve_loop(&endpoint, &mut discovery, &mut sessions).await,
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
    let name = peer_name(args)?;
    let timeout = duration_arg(args, "--timeout")?;

    let endpoint = Arc::new(PeerEndpoint::bind(
        Identity::generate()?,
        name,
        capabilities(),
        listen_addr(args)?,
    )?);

    let port = endpoint.local_addr()?.port();
    let mut discovery = Discovery::start(endpoint.device_id(), port)?;

    let (addr, expected_prefix) = match parse_target(&target_text)? {
        Target::Addr(addr) => {
            println!("直连（手动 IP 兜底）：{addr}");
            (addr, None)
        }
        Target::Prefix(prefix) => {
            let wait = timeout.unwrap_or(Duration::from_secs(15));
            println!(
                "等待发现设备 {}（最多 {} 秒）……",
                hex(prefix.as_slice()),
                wait.as_secs_f64()
            );
            let peer = resolve_prefix(&mut discovery, prefix, wait).await?;
            println!("发现：{}（{}）", hex(prefix.as_slice()), peer.host);
            (
                peer.first_addr()
                    .ok_or_else(|| CliError::Message("对端没有可用地址".to_owned()))?,
                Some(prefix),
            )
        }
    };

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

                println!(
                    "已连接：{}（{}），能力 {:?}",
                    info.peer_name, info.peer_device_id, info.capabilities
                );
                backoff.reset();

                if once {
                    session.close();
                    discovery.stop();
                    return Ok(());
                }

                session.connection().closed().await;
                println!("连接断开");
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

// ---------------------------------------------------------------------------
// 内部实现
// ---------------------------------------------------------------------------

async fn serve_loop(
    endpoint: &PeerEndpoint,
    discovery: &mut Discovery,
    sessions: &mut Vec<Session>,
) -> Result<(), CliError> {
    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                match incoming {
                    Ok(session) => {
                        let peer_id = session.peer_device_id();
                        match session.establish(None).await {
                            Ok(info) => println!(
                                "入站握手成功：{}（{}），能力 {:?}",
                                info.peer_name, info.peer_device_id, info.capabilities
                            ),
                            Err(error) => eprintln!("入站握手失败（{peer_id}）：{error}"),
                        }
                        // 持有会话，避免连接因 drop 被关闭。
                        sessions.push(session);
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
    use localsync_proto::DeviceId;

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
        assert!(parse_target("01020304050607").is_err(), "前缀必须是 8 字节");
    }

    #[test]
    fn hex_formats_lowercase_fixed_width() {
        assert_eq!(hex(&[0x00, 0x0a, 0xff]), "000aff");
    }

    #[test]
    fn device_id_prefix_matches_first_bytes() {
        let id = DeviceId::from_bytes([0x11; 32]);
        let prefix = parse_device_id_prefix(&hex(&id.as_bytes()[..8])).unwrap();
        assert_eq!(prefix, [0x11; 8]);
    }
}
