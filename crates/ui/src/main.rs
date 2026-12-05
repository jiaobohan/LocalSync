//! M7b Slint 骨架：启动引擎宿主，展示设备、私钥保护与发现列表。
//!
//! 只使用宿主已经提供的命令 / 事件通道；配对、映射、差异、冲突与回收站界面
//! 按 M7c–M7e 接入。Slint 在主线程，`HostHandle` 自带宿主线程，UI 定时器
//! 非阻塞取事件。

// Slint 生成的代码需要 `#[allow(unsafe_code)]`，因此这里用 deny 而不是 forbid。
#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::{cell::RefCell, rc::Rc, time::Duration};

use localsync_engine::{
    HostConfig, HostEvent, HostHandle, KeyProtectionView, PeerView, SyncTerminalView,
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

use generated::{MainWindow, PeerRow};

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
    let peers = Rc::new(VecModel::<PeerRow>::default());
    window.set_peers(ModelRc::from(Rc::clone(&peers)));
    window.set_status("正在等待宿主就绪……".into());

    // 100ms 轮询：宿主事件只在本机吞吐，轮询延迟对界面无感；不用额外异步线程。
    let timer = Timer::default();
    {
        let weak = window.as_weak();
        let host = Rc::clone(&host);
        let peers = Rc::clone(&peers);
        timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            loop {
                let Ok(event) = host.borrow_mut().try_next_event() else {
                    break;
                };
                apply_event(&window, &peers, event);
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

fn apply_event(window: &MainWindow, peers: &VecModel<PeerRow>, event: HostEvent) {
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
            window.set_status("发现已启动，等待对端上线".into());
        }
        HostEvent::Peers(list) => {
            peers.set_vec(peer_rows(&list));
            window.set_status(format!("已发现 {} 台设备", list.len()).into());
        }
        HostEvent::Connected(connection) => window
            .set_status(format!("已连接：{}（{}）", connection.name, connection.address).into()),
        HostEvent::Disconnected { detail, .. } => {
            window.set_status(format!("已断开：{detail}").into());
        }
        HostEvent::PairCode { code, .. } => {
            window.set_status(format!("配对短码：{code}（配对界面在 M7c 接入）").into());
        }
        HostEvent::Paired { name, .. } => {
            window.set_status(format!("已配对：{name}").into());
        }
        HostEvent::PairFailed { detail } => {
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
            window.set_status(format!("错误：{detail}").into());
        }
        HostEvent::Shutdown => window.set_status("宿主已停止".into()),
    }
}

fn peer_rows(peers: &[PeerView]) -> Vec<PeerRow> {
    peers
        .iter()
        .map(|peer| PeerRow {
            title: peer_display_name(&peer.instance).to_owned().into(),
            host: peer.host.trim_end_matches('.').to_owned().into(),
            addresses: peer
                .addresses
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("  ")
                .into(),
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

    fn peer(prefix: u8, address: &str) -> PeerView {
        PeerView {
            device_id_prefix: [prefix; 8],
            instance: format!("device-{prefix}._localsync._udp.local."),
            host: format!("host-{prefix}.local."),
            addresses: vec![address.parse().unwrap()],
            protocol_version: 1,
        }
    }

    #[test]
    fn peer_rows_strip_service_suffix_and_keep_addresses() {
        let rows = peer_rows(&[
            peer(0xab, "192.168.1.10:47001"),
            peer(0x01, "10.0.0.2:47001"),
        ]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].title, "device-171");
        assert_eq!(rows[0].host, "host-171.local");
        assert!(rows[0].addresses.contains("192.168.1.10:47001"));
        assert!(rows[1].addresses.contains("10.0.0.2:47001"));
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
