//! M7c Slint 界面：设备发现、配对短码与已配对设备。
//!
//! 只使用宿主已经提供的命令 / 事件通道；映射、差异、冲突与回收站界面
//! 按 M7d–M7e 接入。Slint 在主线程，`HostHandle` 自带宿主线程，UI 定时器
//! 非阻塞取事件。

// Slint 生成的代码需要 `#[allow(unsafe_code)]`，因此这里用 deny 而不是 forbid。
#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::{
    cell::RefCell,
    collections::HashSet,
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use localsync_engine::{
    HostCommand, HostConfig, HostEvent, HostHandle, HostTarget, KeyProtectionView, PeerView,
    SyncTerminalView, TrustedDeviceView,
};
use localsync_proto::PeerName;
use slint::{ComponentHandle as _, ModelRc, Timer, TimerMode, VecModel};

/// Slint 生成的代码带有 `unwrap` / `todo` 与非 Debug 类型，集中在这里放行；
/// 本 crate 自己的代码仍受 workspace 门禁约束。
#[allow(
    missing_debug_implementations,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::todo
)]
mod generated {
    slint::include_modules!();
}

use generated::{MainWindow, PeerRow, TrustedRow};

const LISTEN_ADDR: &str = "0.0.0.0:0";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = HostConfig {
        data_dir: localsync_platform::default_data_dir()?,
        peer_name: PeerName::new(default_peer_name())?,
        listen: LISTEN_ADDR.parse()?,
        discovery: true,
    };
    let host = Rc::new(RefCell::new(HostHandle::spawn(config)?));

    let window = MainWindow::new()?;
    let state = Rc::new(RefCell::new(UiState::default()));
    let peers = Rc::new(VecModel::<PeerRow>::default());
    let trusted = Rc::new(VecModel::<TrustedRow>::default());
    window.set_peers(ModelRc::from(Rc::clone(&peers)));
    window.set_trusted(ModelRc::from(Rc::clone(&trusted)));
    window.set_status("正在等待宿主就绪……".into());

    wire_callbacks(&window, &host);

    // 100ms 轮询：宿主事件只在本机吞吐，轮询延迟对界面无感；不用额外异步线程。
    let timer = Timer::default();
    {
        let weak = window.as_weak();
        let host = Rc::clone(&host);
        let peers = Rc::clone(&peers);
        let trusted = Rc::clone(&trusted);
        let state = Rc::clone(&state);
        timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            loop {
                let Ok(event) = host.borrow_mut().try_next_event() else {
                    break;
                };
                apply_event(&window, &mut state.borrow_mut(), &peers, &trusted, event);
            }
        });
    }

    let weak = window.as_weak();
    window.on_quit(move || {
        if let Some(window) = weak.upgrade() {
            let _ = window.hide();
        }
        let _ = slint::quit_event_loop();
    });

    window.run()?;

    // 先停事件泵，再显式关闭宿主（停止 mDNS、关闭端点、等待线程收尾）。
    drop(timer);
    if let Ok(host) = Rc::try_unwrap(host) {
        host.into_inner().shutdown();
    }
    Ok(())
}

/// 界面侧缓存的宿主事件数据：发现列表与信任列表用于互相标注「已配对」。
#[derive(Default)]
struct UiState {
    peers: Vec<PeerView>,
    trusted: Vec<TrustedDeviceView>,
}

fn wire_callbacks(window: &MainWindow, host: &Rc<RefCell<HostHandle>>) {
    let weak = window.as_weak();
    let handle = Rc::clone(host);
    window.on_connect_peer(move |prefix, title| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Some(target) = HostTarget::parse(prefix.as_str()) else {
            window.set_status("设备地址无效，无法连接".into());
            window.set_status_error(true);
            return;
        };
        if handle.borrow().send(HostCommand::Connect { target }) {
            window.set_connecting(true);
            window.set_status_error(false);
            window.set_status(format!("正在连接：{title}").into());
        } else {
            window.set_status("宿主已停止，无法连接".into());
            window.set_status_error(true);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    window.on_pair_peer(move |prefix, title| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Some(target) = HostTarget::parse(prefix.as_str()) else {
            window.set_status("设备地址无效，无法配对".into());
            window.set_status_error(true);
            return;
        };
        if handle.borrow().send(HostCommand::Pair {
            target: Some(target),
        }) {
            window.set_pairing(true);
            window.set_pair_busy(false);
            window.set_pair_wait_mode(false);
            window.set_pair_cancelling(false);
            window.set_pair_code("".into());
            window.set_pair_title(format!("与 {title} 配对").into());
            window.set_pair_hint("已向对端发起配对，等待短码……".into());
            window.set_status_error(false);
            window.set_status(format!("正在与 {title} 配对").into());
        } else {
            window.set_status("宿主已停止，无法配对".into());
            window.set_status_error(true);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    window.on_wait_pair(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if handle.borrow().send(HostCommand::Pair { target: None }) {
            window.set_pairing(true);
            window.set_pair_busy(false);
            window.set_pair_wait_mode(true);
            window.set_pair_cancelling(false);
            window.set_pair_code("".into());
            window.set_pair_title("等待对端配对".into());
            window.set_pair_hint("让对端选择本机并发起配对；短码出现后双方核对。".into());
            window.set_status_error(false);
            window.set_status("等待对端发起配对".into());
        } else {
            window.set_status("宿主已停止，无法配对".into());
            window.set_status_error(true);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    window.on_pair_respond(move |accept| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !handle.borrow().send(HostCommand::PairRespond { accept }) {
            window.set_status("宿主已停止，无法回复配对".into());
            window.set_status_error(true);
            return;
        }
        window.set_pair_busy(true);
        window.set_pair_hint(if accept {
            "已确认，等待对端确认……".into()
        } else {
            "正在取消配对……".into()
        });
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    window.on_pair_cancel(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let sent = handle.borrow().send(HostCommand::CancelPair);
        // 等待对端模式下宿主只处理 CancelPair；短码确认阶段还需要回绝。
        let responded = handle
            .borrow()
            .send(HostCommand::PairRespond { accept: false });
        if sent || responded {
            window.set_pair_cancelling(true);
            window.set_pair_busy(true);
            window.set_pair_hint("正在取消配对……".into());
        } else {
            window.set_status("宿主已停止，无法取消配对".into());
            window.set_status_error(true);
        }
    });

    let weak = window.as_weak();
    let handle = Rc::clone(host);
    window.on_disconnect(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if handle.borrow().send(HostCommand::Disconnect) {
            window.set_status("正在断开……".into());
        } else {
            window.set_status("宿主已停止".into());
            window.set_status_error(true);
        }
    });
}

fn apply_event(
    window: &MainWindow,
    state: &mut UiState,
    peers: &VecModel<PeerRow>,
    trusted: &VecModel<TrustedRow>,
    event: HostEvent,
) {
    window.set_status_error(matches!(
        &event,
        HostEvent::PairFailed { .. } | HostEvent::Error { .. }
    ));

    match event {
        HostEvent::Ready {
            device_id,
            listen,
            key_protection,
            ..
        } => {
            let full_id = device_id.to_hex();
            window.set_device_id_full(full_id.clone().into());
            window.set_device_id(short_hex(&full_id).into());
            window.set_listen(listen.to_string().into());
            window.set_protection(protection_label(key_protection).into());
            window.set_connected(false);
            window.set_connecting(false);
            window.set_pairing(false);
            window.set_pair_wait_mode(false);
            window.set_pair_cancelling(false);
            window.set_status("发现已启动，等待对端上线".into());
        }
        HostEvent::Peers(list) => {
            state.peers = list;
            peers.set_vec(peer_rows(&state.peers, &state.trusted));
            if !window.get_pairing() && !window.get_connected() && !window.get_connecting() {
                window.set_status(format!("已发现 {} 台设备", state.peers.len()).into());
            }
        }
        HostEvent::Trusted(list) => {
            state.trusted = list;
            trusted.set_vec(trusted_rows(&state.trusted, now_ms()));
            // 发现列表按完整 ID 前缀标注「已配对」。
            peers.set_vec(peer_rows(&state.peers, &state.trusted));
        }
        HostEvent::Connected(connection) => {
            window.set_connecting(false);
            window.set_pairing(false);
            window.set_connected(true);
            window.set_connected_name(connection.name.clone().into());
            window.set_status(
                format!("已连接：{}（{}）", connection.name, connection.address).into(),
            );
        }
        HostEvent::Disconnected { detail, .. } => {
            window.set_connected(false);
            window.set_connecting(false);
            window.set_pairing(false);
            window.set_status(format!("已断开：{detail}").into());
        }
        HostEvent::PairCode { name, code, .. } => {
            let code = format_code(&code);
            window.set_pairing(true);
            window.set_pair_busy(false);
            window.set_pair_title(format!("与 {name} 配对").into());
            window.set_pair_code(code.clone().into());
            window.set_pair_hint("两端显示一致后，各自点击「短码一致，确认」。".into());
            window.set_status(format!("配对短码：{code}").into());
        }
        HostEvent::Paired { name, .. } => {
            window.set_pairing(false);
            window.set_pair_busy(false);
            window.set_pair_wait_mode(false);
            window.set_pair_cancelling(false);
            window.set_connecting(false);
            window.set_status(format!("已配对：{name}").into());
        }
        HostEvent::PairFailed { detail } => {
            window.set_connecting(false);
            window.set_pair_busy(false);
            if window.get_pair_wait_mode() && !window.get_pair_cancelling() {
                // 等待模式沿用 CLI 语义：一次失败后宿主继续等待，浮层保留。
                window.set_pair_code("".into());
                window.set_pair_hint(format!("配对失败：{detail}；继续等待对端……").into());
            } else {
                window.set_pairing(false);
                window.set_pair_wait_mode(false);
                window.set_pair_cancelling(false);
            }
            window.set_status(format!("配对失败：{detail}").into());
        }
        HostEvent::Mappings(list) => {
            window.set_mapping_count(i32::try_from(list.len()).unwrap_or(i32::MAX));
        }
        HostEvent::Preview(preview) => {
            window.set_status(format!("预演：{} 项差异", preview.items.len()).into());
        }
        HostEvent::Progress(progress) => window.set_status(
            format!(
                "同步 {}：{}/{}",
                progress.path.display(),
                progress.received,
                progress.total
            )
            .into(),
        ),
        HostEvent::Finished(summary) => {
            window.set_status(format!("同步结束：{}", terminal_label(summary.terminal)).into());
        }
        HostEvent::Trash { entries, .. } => {
            window.set_status(format!("回收站 {} 条", entries.len()).into());
        }
        HostEvent::Error { detail } => {
            window.set_connecting(false);
            window.set_pair_busy(false);
            if window.get_pairing() && window.get_pair_wait_mode() && !window.get_pair_cancelling()
            {
                // 等待模式下的发现 / 握手错误不关闭浮层，宿主仍在等待。
                window.set_pair_code("".into());
                window.set_pair_hint(format!("配对未完成：{detail}；继续等待对端……").into());
            } else {
                window.set_pairing(false);
                window.set_pair_wait_mode(false);
                window.set_pair_cancelling(false);
            }
            window.set_status(format!("错误：{detail}").into());
        }
        HostEvent::Shutdown => {
            window.set_connected(false);
            window.set_connecting(false);
            window.set_pairing(false);
            window.set_pair_wait_mode(false);
            window.set_pair_cancelling(false);
            window.set_status("宿主已停止".into());
        }
    }
}

/// 发现列表行：信任状态按完整设备 ID 的 8 字节前缀匹配（mDNS 只带前缀）。
fn peer_rows(peers: &[PeerView], trusted: &[TrustedDeviceView]) -> Vec<PeerRow> {
    let trusted_prefixes: HashSet<String> = trusted
        .iter()
        .map(|device| hex_bytes(&device.device_id.as_bytes()[..8]))
        .collect();
    peers
        .iter()
        .map(|peer| {
            let prefix = hex_bytes(&peer.device_id_prefix);
            PeerRow {
                trusted: trusted_prefixes.contains(&prefix),
                prefix: prefix.into(),
                title: peer_display_name(&peer.instance).to_owned().into(),
                host: peer.host.trim_end_matches('.').to_owned().into(),
                addresses: peer
                    .addresses
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("  ")
                    .into(),
            }
        })
        .collect()
}

fn trusted_rows(devices: &[TrustedDeviceView], now: i64) -> Vec<TrustedRow> {
    devices
        .iter()
        .map(|device| {
            let full = device.device_id.to_hex();
            TrustedRow {
                title: device.name.clone().into(),
                id: short_hex(&full).into(),
                id_full: full.into(),
                paired: device
                    .paired_at
                    .map_or_else(
                        || "配对时间未知".to_owned(),
                        |at| format!("配对：{}", relative_time(now, at)),
                    )
                    .into(),
                seen: device
                    .last_seen_at
                    .map_or_else(
                        || "从未连接".to_owned(),
                        |at| format!("最近连接：{}", relative_time(now, at)),
                    )
                    .into(),
                addr: device.last_addr.clone().unwrap_or_default().into(),
            }
        })
        .collect()
}

/// mDNS 实例名带服务类型后缀，界面上只保留可读部分。
fn peer_display_name(instance: &str) -> &str {
    instance
        .strip_suffix("._localsync._udp.local.")
        .or_else(|| instance.strip_suffix("._localsync._udp.local"))
        .unwrap_or(instance)
}

/// 设备 ID 在界面上只显示前 8 字节；完整值通过 tooltip 提供。
fn short_hex(hex: &str) -> String {
    const PREFIX_HEX: usize = 16;
    match hex.char_indices().nth(PREFIX_HEX) {
        Some((index, _)) => format!("{}…", &hex[..index]),
        None => hex.to_owned(),
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 6 位短码按 3 + 3 分组，便于两端口头核对。
fn format_code(code: &str) -> String {
    if code.len() == 6 && code.is_ascii() {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.to_owned()
    }
}

/// 相对时间只用于展示，不参与任何同步判定。
fn relative_time(now: i64, then: i64) -> String {
    let elapsed = now.saturating_sub(then).max(0);
    if elapsed < 60_000 {
        "刚刚".to_owned()
    } else if elapsed < 3_600_000 {
        format!("{} 分钟前", elapsed / 60_000)
    } else if elapsed < 86_400_000 {
        format!("{} 小时前", elapsed / 3_600_000)
    } else {
        format!("{} 天前", elapsed / 86_400_000)
    }
}

fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

fn protection_label(protection: KeyProtectionView) -> &'static str {
    match protection {
        KeyProtectionView::Dpapi => "DPAPI",
        KeyProtectionView::SecretService => "Secret Service",
        KeyProtectionView::FilePermissions => "文件权限（0600）",
    }
}

fn terminal_label(terminal: SyncTerminalView) -> &'static str {
    match terminal {
        SyncTerminalView::Consistent => "一致",
        SyncTerminalView::Pending => "有未决项",
        SyncTerminalView::Inconsistent => "校验未通过",
    }
}

/// 默认设备名：优先系统主机名，截到协议上限（64 字节）并去掉控制字符。
fn default_peer_name() -> String {
    let raw = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    let mut name = String::new();
    for character in raw.chars().filter(|character| !character.is_control()) {
        if name.len() + character.len_utf8() > 64 {
            break;
        }
        name.push(character);
    }
    if name.trim().is_empty() {
        "localsync".to_owned()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localsync_engine::ConnectionView;
    use localsync_proto::DeviceId;
    use slint::Model as _;
    use std::{
        path::{Path, PathBuf},
        sync::Once,
    };

    /// 单测进程只能初始化一次平台；软件渲染器让 `take_snapshot` 可用。
    fn init_headless_backend() {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
                i_slint_backend_testing::TestingBackendOptions {
                    mock_time: true,
                    threading: false,
                    renderer_name: Some("software".into()),
                },
            )))
            .unwrap();
        });
    }

    struct Harness {
        window: MainWindow,
        peers: Rc<VecModel<PeerRow>>,
        trusted: Rc<VecModel<TrustedRow>>,
        state: UiState,
    }

    impl Harness {
        fn new() -> Self {
            let window = MainWindow::new().unwrap();
            let peers = Rc::new(VecModel::<PeerRow>::default());
            let trusted = Rc::new(VecModel::<TrustedRow>::default());
            window.set_peers(ModelRc::from(Rc::clone(&peers)));
            window.set_trusted(ModelRc::from(Rc::clone(&trusted)));
            Self {
                window,
                peers,
                trusted,
                state: UiState::default(),
            }
        }

        fn apply(&mut self, event: HostEvent) {
            apply_event(
                &self.window,
                &mut self.state,
                &self.peers,
                &self.trusted,
                event,
            );
        }

        fn snapshot(&self, path: &Path, width: f32, height: f32) {
            self.window.show().unwrap();
            self.window
                .window()
                .set_size(slint::LogicalSize::new(width, height));
            let buffer = self.window.window().take_snapshot().unwrap();
            let image = image::RgbaImage::from_raw(
                buffer.width(),
                buffer.height(),
                buffer.as_bytes().to_vec(),
            )
            .unwrap();
            image.save(path).unwrap();
        }
    }

    fn ready_event() -> HostEvent {
        HostEvent::Ready {
            device_id: DeviceId::from_bytes([0x11; 32]),
            listen: "192.168.1.5:47001".parse().unwrap(),
            data_dir: PathBuf::from("unused"),
            key_protection: KeyProtectionView::Dpapi,
        }
    }

    fn displayed_peer(prefix: u8, name: &str, address: &str) -> PeerView {
        PeerView {
            device_id_prefix: [prefix; 8],
            instance: format!("{name}._localsync._udp.local."),
            host: format!("{name}.local."),
            addresses: vec![address.parse().unwrap()],
            protocol_version: 1,
        }
    }

    fn peer(prefix: u8, address: &str) -> PeerView {
        PeerView {
            device_id_prefix: [prefix; 8],
            instance: format!("device-{prefix}._localsync._udp.local."),
            host: format!("host-{prefix}.local."),
            addresses: vec![address.parse().unwrap()],
            protocol_version: 1,
        }
    }

    fn trusted(prefix: u8, name: &str) -> TrustedDeviceView {
        TrustedDeviceView {
            device_id: DeviceId::from_bytes([prefix; 32]),
            name: name.to_owned(),
            paired_at: Some(1_000_000),
            last_seen_at: None,
            last_addr: None,
        }
    }

    #[test]
    fn pairing_and_trust_events_drive_the_window_state() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        assert_eq!(harness.window.get_device_id(), "1111111111111111…");
        assert_eq!(harness.window.get_protection(), "DPAPI");
        assert!(!harness.window.get_pairing());

        let peer_id = DeviceId::from_bytes([0xab; 32]);
        let discovered = displayed_peer(0xab, "peer", "192.168.1.20:47001");
        harness.apply(HostEvent::Peers(vec![discovered.clone()]));
        assert_eq!(harness.peers.row_count(), 1);
        assert!(!harness.peers.row_data(0).unwrap().trusted);

        // 短码到达：浮层打开，界面按 3 + 3 分组显示。
        harness.apply(HostEvent::PairCode {
            peer: peer_id,
            name: "peer".to_owned(),
            code: "042817".to_owned(),
        });
        assert!(harness.window.get_pairing());
        assert_eq!(harness.window.get_pair_code(), "042 817");
        assert_eq!(harness.window.get_pair_title(), "与 peer 配对");
        assert_eq!(harness.window.get_status(), "配对短码：042 817");

        // 配对中的发现事件不得覆盖短码状态行。
        harness.apply(HostEvent::Peers(vec![discovered]));
        assert_eq!(harness.window.get_status(), "配对短码：042 817");

        harness.apply(HostEvent::Paired {
            peer: peer_id,
            name: "peer".to_owned(),
        });
        assert!(!harness.window.get_pairing());
        assert_eq!(harness.window.get_status(), "已配对：peer");

        // 信任列表到达后，发现行出现「已配对」标记。
        harness.apply(HostEvent::Trusted(vec![TrustedDeviceView {
            device_id: peer_id,
            name: "peer".to_owned(),
            paired_at: Some(now_ms() - 60_000),
            last_seen_at: None,
            last_addr: None,
        }]));
        assert_eq!(harness.trusted.row_count(), 1);
        assert!(harness.peers.row_data(0).unwrap().trusted);

        // 连接 / 断开复位按钮状态。
        harness.apply(HostEvent::Connected(ConnectionView {
            peer: peer_id,
            name: "peer".to_owned(),
            address: "192.168.1.20:47001".parse().unwrap(),
            trusted: true,
        }));
        assert!(harness.window.get_connected());
        assert_eq!(harness.window.get_connected_name(), "peer");

        harness.apply(HostEvent::Disconnected {
            peer: peer_id,
            detail: "已断开".to_owned(),
        });
        assert!(!harness.window.get_connected());
        assert!(!harness.window.get_connecting());
    }

    #[test]
    fn wait_mode_keeps_overlay_after_failure_until_cancel() {
        init_headless_backend();
        let mut harness = Harness::new();
        harness.apply(ready_event());
        harness.window.set_pairing(true);
        harness.window.set_pair_wait_mode(true);

        // 等待模式：一次失败后宿主仍在等待，浮层保留并清空短码。
        harness.apply(HostEvent::PairFailed {
            detail: "短码不一致".to_owned(),
        });
        assert!(harness.window.get_pairing());
        assert_eq!(harness.window.get_pair_code(), "");
        assert!(harness.window.get_pair_hint().contains("继续等待"));

        // 通用错误同样不关闭等待浮层。
        harness.apply(HostEvent::Error {
            detail: "发现事件错误".to_owned(),
        });
        assert!(harness.window.get_pairing());

        // 用户取消后，失败事件关闭浮层。
        harness.window.set_pair_cancelling(true);
        harness.apply(HostEvent::PairFailed {
            detail: "配对已取消".to_owned(),
        });
        assert!(!harness.window.get_pairing());
        assert!(!harness.window.get_pair_wait_mode());
    }

    /// 生成 M7c 布局截图（人工视觉验收用）：
    /// `cargo test -p localsync-ui --offline render_m7c_screenshots -- --ignored`。
    #[test]
    #[ignore = "生成 M7c 无头布局截图；需要时手动运行"]
    fn render_m7c_screenshots() {
        init_headless_backend();
        let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/m7c-screenshots");
        std::fs::create_dir_all(&out).unwrap();

        let mut empty = Harness::new();
        empty.apply(ready_event());
        empty.snapshot(&out.join("empty.png"), 900.0, 600.0);

        let mut discovered = Harness::new();
        discovered.apply(ready_event());
        discovered.apply(HostEvent::Peers(vec![
            displayed_peer(0xab, "laptop", "192.168.1.20:47001"),
            displayed_peer(0x01, "phone", "192.168.1.21:47001"),
        ]));
        discovered.apply(HostEvent::Trusted(vec![TrustedDeviceView {
            device_id: DeviceId::from_bytes([0x01; 32]),
            name: "phone".to_owned(),
            paired_at: Some(now_ms() - 86_400_000),
            last_seen_at: Some(now_ms() - 120_000),
            last_addr: Some("192.168.1.21:47001".to_owned()),
        }]));
        discovered.snapshot(&out.join("discovered.png"), 900.0, 600.0);
        discovered.snapshot(&out.join("discovered-min-640x420.png"), 640.0, 420.0);

        discovered.apply(HostEvent::PairCode {
            peer: DeviceId::from_bytes([0xab; 32]),
            name: "laptop".to_owned(),
            code: "042817".to_owned(),
        });
        discovered.snapshot(&out.join("pairing.png"), 900.0, 600.0);
        discovered.snapshot(&out.join("pairing-min-640x420.png"), 640.0, 420.0);
    }

    #[test]
    fn peer_rows_strip_service_suffix_and_keep_addresses() {
        let rows = peer_rows(
            &[
                peer(0xab, "192.168.1.10:47001"),
                peer(0x01, "10.0.0.2:47001"),
            ],
            &[],
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].title, "device-171");
        assert_eq!(rows[0].host, "host-171.local");
        assert!(rows[0].addresses.contains("192.168.1.10:47001"));
        assert!(rows[1].addresses.contains("10.0.0.2:47001"));
        assert!(!rows[0].trusted);
        assert_eq!(rows[0].prefix, "ab".repeat(8));
    }

    #[test]
    fn peer_rows_mark_trusted_prefix() {
        let rows = peer_rows(
            &[
                peer(0xab, "192.168.1.10:47001"),
                peer(0x01, "10.0.0.2:47001"),
            ],
            &[trusted(0x01, "laptop")],
        );
        assert!(!rows[0].trusted);
        assert!(rows[1].trusted);
    }

    #[test]
    fn trusted_rows_use_relative_time_and_short_id() {
        let now = 10 * 86_400_000;
        let devices = vec![
            TrustedDeviceView {
                device_id: DeviceId::from_bytes([0xab; 32]),
                name: "laptop".to_owned(),
                paired_at: Some(now - 3 * 86_400_000),
                last_seen_at: Some(now - 120_000),
                last_addr: Some("192.168.1.20:47001".to_owned()),
            },
            TrustedDeviceView {
                device_id: DeviceId::from_bytes([0x01; 32]),
                name: "phone".to_owned(),
                paired_at: None,
                last_seen_at: None,
                last_addr: None,
            },
        ];
        let rows = trusted_rows(&devices, now);
        assert_eq!(rows[0].title, "laptop");
        assert_eq!(rows[0].id, "abababababababab…");
        assert_eq!(rows[0].paired, "配对：3 天前");
        assert_eq!(rows[0].seen, "最近连接：2 分钟前");
        assert_eq!(rows[0].addr, "192.168.1.20:47001");
        assert_eq!(rows[1].paired, "配对时间未知");
        assert_eq!(rows[1].seen, "从未连接");
    }

    #[test]
    fn pair_code_is_grouped_for_reading() {
        assert_eq!(format_code("042817"), "042 817");
        assert_eq!(format_code("12345"), "12345");
        assert_eq!(format_code(""), "");
    }

    #[test]
    fn relative_time_covers_boundaries() {
        let now = 1_000_000_000_000;
        assert_eq!(relative_time(now, now + 5), "刚刚");
        assert_eq!(relative_time(now, now - 59_999), "刚刚");
        assert_eq!(relative_time(now, now - 60_000), "1 分钟前");
        assert_eq!(relative_time(now, now - 3_600_000), "1 小时前");
        assert_eq!(relative_time(now, now - 86_400_000), "1 天前");
    }

    #[test]
    fn peer_display_name_falls_back_to_raw_instance() {
        assert_eq!(peer_display_name("plain-instance"), "plain-instance");
        assert_eq!(peer_display_name("device._localsync._udp.local"), "device");
    }

    #[test]
    fn short_hex_keeps_ascii_prefix() {
        assert_eq!(short_hex("00112233"), "00112233");
        assert_eq!(short_hex("00112233445566778899"), "0011223344556677…");
    }

    #[test]
    fn labels_cover_every_variant() {
        assert_eq!(protection_label(KeyProtectionView::Dpapi), "DPAPI");
        assert_eq!(
            protection_label(KeyProtectionView::SecretService),
            "Secret Service"
        );
        assert_eq!(
            protection_label(KeyProtectionView::FilePermissions),
            "文件权限（0600）"
        );
        assert_eq!(terminal_label(SyncTerminalView::Consistent), "一致");
        assert_eq!(terminal_label(SyncTerminalView::Pending), "有未决项");
        assert_eq!(terminal_label(SyncTerminalView::Inconsistent), "校验未通过");
    }

    #[test]
    fn default_peer_name_is_non_empty_and_within_limit() {
        let name = default_peer_name();
        assert!(!name.trim().is_empty());
        assert!(name.len() <= 64);
    }
}
