//! 发现层：mDNS 服务注册与浏览。
//!
//! 规格：`doc/Design.md`「发现与连接」。服务类型 `_localsync._udp.local.`，
//! TXT 只放协议版本、设备 ID 指纹前缀、端口——**不放路径、不放配置**。
//!
//! 本 crate 只做"看到谁、在哪个地址"；连接与仲裁在 `transport`，
//! 会话编排在 `engine`（M6）。`mdns-sd` 自身监测接口增删（`DaemonEvent::IpAdd/IpDel`）
//! 并在地址变化后重新广播；[`Discovery::reregister`] 用于显式重注册兜底。

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use localsync_proto::{DeviceId, PROTO_VERSION};
use mdns_sd::{DaemonEvent, Receiver, ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo};

/// mDNS 服务类型。
pub const SERVICE_TYPE: &str = "_localsync._udp.local.";

/// TXT 字段：协议版本。
pub const TXT_PROTO_VERSION: &str = "v";
/// TXT 字段：设备 ID 指纹前缀（16 个十六进制字符 = 8 字节）。
pub const TXT_DEVICE_ID: &str = "id";
/// TXT 字段：监听端口（与 SRV 端口冗余，用于人工排障）。
pub const TXT_PORT: &str = "port";

/// 设备 ID 指纹前缀字节数。完整设备 ID 由证书 SPKI 在连接后确定。
pub const DEVICE_ID_PREFIX_BYTES: usize = 8;

/// 关闭时等待 goodbye / 守护进程退出的上限。mDNS 守护线程异常时不能卡住退出。
const STOP_TIMEOUT: Duration = Duration::from_millis(500);

/// 本机 SRV/A 广告的 TTL。
///
/// 默认值 120 秒让突发离线（断网 / 进程被杀，来不及发 goodbye）最多要等
/// 两分钟才被对端发现；这里压到 30 秒（`mdns-sd` 允许 10 秒起）。PTR/TXT
/// 保持默认 4500 秒：它们是浏览与查询的主索引，缩短会放大全网多播。
const ADVERTISED_HOST_TTL: u32 = 30;

/// 发现层错误。
#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("mDNS 失败：{0}")]
    Mdns(#[from] mdns_sd::Error),

    #[error("TXT 缺少字段 `{0}`")]
    MissingTxt(&'static str),

    #[error("TXT 字段 `{0}` 非法")]
    InvalidTxt(&'static str),

    #[error("TXT 端口 {txt} 与 SRV 端口 {srv} 不一致")]
    PortMismatch { txt: u16, srv: u16 },

    #[error("对端服务没有可用地址")]
    NoAddress,

    #[error("事件通道已关闭")]
    ChannelClosed,
}

pub type Result<T, E = DiscoveryError> = std::result::Result<T, E>;

/// 发现到的对端。设备 ID 只有前缀，完整值在握手（证书 SPKI）后确定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPeer {
    /// 设备 ID 前 8 字节。
    pub device_id_prefix: [u8; DEVICE_ID_PREFIX_BYTES],
    /// 完整实例名，用于匹配 `ServiceRemoved`。
    pub fullname: String,
    /// 主机名（`.local.`）。
    pub host: String,
    /// 对端声明的协议版本。
    pub protocol_version: u16,
    /// 可用地址（SRV 端口 + IPv4 地址，已排序）。
    ///
    /// v1 只支持 IPv4 局域网：IPv6 地址（含 link-local）一律忽略，
    /// 因为传输端点绑定的是 IPv4 通配地址，且 link-local 无 scope id 无法拨号。
    pub addresses: Vec<SocketAddr>,
}

impl DiscoveredPeer {
    /// 完整设备 ID 是否匹配本前缀。
    #[must_use]
    pub fn matches(&self, device_id: DeviceId) -> bool {
        device_id.as_bytes()[..DEVICE_ID_PREFIX_BYTES] == self.device_id_prefix
    }

    /// 首个可用地址。
    #[must_use]
    pub fn first_addr(&self) -> Option<SocketAddr> {
        self.addresses.first().copied()
    }
}

/// 发现事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryEvent {
    /// 发现（或重新解析）一个对端。
    Found(DiscoveredPeer),
    /// 对端下线。每个对端在一次上线周期内最多上报一次。
    Removed { fullname: String },
}

/// 构造本机广告。地址由 mDNS 守护进程按网卡自动填充。
pub fn advertisement(device_id: DeviceId, port: u16) -> Result<ServiceInfo> {
    let prefix = hex_prefix(device_id);
    let instance = format!("localsync-{prefix}");
    let host = format!("localsync-{prefix}.local.");

    let mut txt = HashMap::new();
    txt.insert(TXT_PROTO_VERSION.to_owned(), PROTO_VERSION.to_string());
    txt.insert(TXT_DEVICE_ID.to_owned(), prefix);
    txt.insert(TXT_PORT.to_owned(), port.to_string());

    let mut info = ServiceInfo::new(SERVICE_TYPE, &instance, &host, (), port, txt)?;
    info.set_host_ttl(ADVERTISED_HOST_TTL)?;
    Ok(info.enable_addr_auto())
}

/// 从解析后的服务信息中提取对端；TXT 不合规即拒绝（对端输入不可信）。
pub fn parse(info: &ServiceInfo) -> Result<DiscoveredPeer> {
    parse_resolved(&info.clone().as_resolved_service())
}

fn parse_resolved(resolved: &ResolvedService) -> Result<DiscoveredPeer> {
    let txt = &resolved.txt_properties;

    let version_text = txt
        .get_property_val_str(TXT_PROTO_VERSION)
        .ok_or(DiscoveryError::MissingTxt(TXT_PROTO_VERSION))?;
    let protocol_version = version_text
        .parse::<u16>()
        .map_err(|_| DiscoveryError::InvalidTxt(TXT_PROTO_VERSION))?;

    let prefix_text = txt
        .get_property_val_str(TXT_DEVICE_ID)
        .ok_or(DiscoveryError::MissingTxt(TXT_DEVICE_ID))?;
    let device_id_prefix =
        parse_device_id_prefix(prefix_text).ok_or(DiscoveryError::InvalidTxt(TXT_DEVICE_ID))?;

    if let Some(port_text) = txt.get_property_val_str(TXT_PORT) {
        let txt_port = port_text
            .parse::<u16>()
            .map_err(|_| DiscoveryError::InvalidTxt(TXT_PORT))?;
        if txt_port != resolved.port {
            return Err(DiscoveryError::PortMismatch {
                txt: txt_port,
                srv: resolved.port,
            });
        }
    }

    // v1 只认 IPv4：端点是 IPv4 通配地址，IPv6 link-local 无 scope id 也无法拨号。
    let mut addresses: Vec<SocketAddr> = resolved
        .addresses
        .iter()
        .filter_map(|address| match address.to_ip_addr() {
            IpAddr::V4(v4) if !v4.is_unspecified() => {
                Some(SocketAddr::new(IpAddr::V4(v4), resolved.port))
            }
            _ => None,
        })
        .collect();
    addresses.sort();

    if addresses.is_empty() {
        return Err(DiscoveryError::NoAddress);
    }

    Ok(DiscoveredPeer {
        device_id_prefix,
        fullname: resolved.fullname.clone(),
        host: resolved.host.clone(),
        protocol_version,
        addresses,
    })
}

fn hex_prefix(device_id: DeviceId) -> String {
    device_id.as_bytes()[..DEVICE_ID_PREFIX_BYTES]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 解析 16 个十六进制字符的设备 ID 前缀（CLI 的 `--to` 与 TXT 共用）。
#[must_use]
pub fn parse_device_id_prefix(text: &str) -> Option<[u8; DEVICE_ID_PREFIX_BYTES]> {
    if text.len() != DEVICE_ID_PREFIX_BYTES * 2 {
        return None;
    }
    let mut out = [0_u8; DEVICE_ID_PREFIX_BYTES];
    let (pairs, _rest) = text.as_bytes().as_chunks::<2>();
    for (index, chunk) in pairs.iter().enumerate() {
        let high = hex_digit(chunk[0])?;
        let low = hex_digit(chunk[1])?;
        out[index] = (high << 4) | low;
    }
    Some(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 已发现的对端实例，用于把重复的 `ServiceRemoved` 收敛成一次下线。
#[derive(Debug, Default)]
struct Presence {
    known: HashSet<String>,
}

impl Presence {
    /// 记录一次成功解析。重复解析不改变"在线"状态。
    fn seen(&mut self, fullname: &str) {
        self.known.insert(fullname.to_owned());
    }

    /// 只有"曾经上报过 Found、且不是自己"的移除才返回 `true`。
    ///
    /// 返回 `true` 时同时移出集合：同一实例的后续重复 `Removed` 会被忽略，
    /// 直到它再次被解析（重新上线）后才可能再次上报。
    fn removed(&mut self, fullname: &str, own_fullname: &str) -> bool {
        fullname != own_fullname && self.known.remove(fullname)
    }
}

/// 运行中的发现器：持有 mDNS 守护进程、浏览事件与接口事件。
pub struct Discovery {
    daemon: ServiceDaemon,
    events: Receiver<ServiceEvent>,
    monitor: Receiver<DaemonEvent>,
    info: ServiceInfo,
    own_prefix: [u8; DEVICE_ID_PREFIX_BYTES],
    presence: Presence,
}

impl std::fmt::Debug for Discovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Discovery")
            .field("fullname", &self.info.get_fullname())
            .finish_non_exhaustive()
    }
}

impl Discovery {
    /// 注册本机广告并开始浏览同服务类型。
    pub fn start(device_id: DeviceId, port: u16) -> Result<Self> {
        let daemon = ServiceDaemon::new()?;
        let info = advertisement(device_id, port)?;
        daemon.register(info.clone())?;
        let events = daemon.browse(SERVICE_TYPE)?;
        let monitor = daemon.monitor()?;

        Ok(Self {
            daemon,
            events,
            monitor,
            info,
            own_prefix: device_id.as_bytes()[..DEVICE_ID_PREFIX_BYTES]
                .try_into()
                .map_err(|_| DiscoveryError::InvalidTxt(TXT_DEVICE_ID))?,
            presence: Presence::default(),
        })
    }

    /// 本机广告实例名。
    #[must_use]
    pub fn own_fullname(&self) -> &str {
        self.info.get_fullname()
    }

    /// 等待下一个发现事件。
    ///
    /// 忽略自己的广告与过程事件；同一个对端在一次上线周期内最多产生一个
    /// [`DiscoveryEvent::Removed`]——重复的 `ServiceRemoved` 或无对应 `Found`
    /// 的移除事件不会上报。
    pub async fn next(&mut self) -> Result<DiscoveryEvent> {
        loop {
            let event = self
                .events
                .recv_async()
                .await
                .map_err(|_| DiscoveryError::ChannelClosed)?;

            match event {
                ServiceEvent::ServiceResolved(info) => {
                    match parse_resolved(&info) {
                        // 只有 IPv6 的对端在本阶段视为"暂不可用"，继续等其他解析结果。
                        Err(DiscoveryError::NoAddress)
                        | Err(DiscoveryError::PortMismatch { .. }) => {
                            continue;
                        }
                        Err(error) => return Err(error),
                        Ok(peer) => {
                            if peer.device_id_prefix == self.own_prefix {
                                continue;
                            }
                            self.presence.seen(&peer.fullname);
                            return Ok(DiscoveryEvent::Found(peer));
                        }
                    }
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    if self.presence.removed(&fullname, self.info.get_fullname()) {
                        return Ok(DiscoveryEvent::Removed { fullname });
                    }
                }
                _ => continue,
            }
        }
    }

    /// 排空接口事件，返回是否发生了本机地址增删。
    ///
    /// `mdns-sd` 会在地址变化后自行重播；调用方可据此显式 [`Discovery::reregister`] 兜底。
    pub fn poll_interface_changed(&mut self) -> bool {
        let mut changed = false;
        while let Ok(event) = self.monitor.try_recv() {
            match event {
                DaemonEvent::IpAdd(_) | DaemonEvent::IpDel(_) => changed = true,
                _ => {}
            }
        }
        changed
    }

    /// 显式重新注册（先撤销再注册），用于接口变化后的强制刷新。
    pub fn reregister(&mut self) -> Result<()> {
        let _ = self.daemon.unregister(self.info.get_fullname());
        self.daemon.register(self.info.clone())?;
        Ok(())
    }

    /// 撤销广告并关闭守护进程。
    ///
    /// 先显式 `unregister` 并等待状态，确保 TTL=0 的 goodbye 在退出前发出；
    /// `mdns-sd` 0.22 的 `shutdown` 也会在清理阶段补发 goodbye，显式撤销让
    /// 调用方拿到确定的发送结果。来不及发 goodbye 的离线（断网、进程被杀）
    /// 由 SRV/A 的广告 TTL 兜底（见 [`ADVERTISED_HOST_TTL`]）。
    pub fn stop(&mut self) {
        if let Ok(status) = self.daemon.unregister(self.info.get_fullname()) {
            let _ = status.recv_timeout(STOP_TIMEOUT);
        }
        if let Ok(status) = self.daemon.shutdown() {
            let _ = status.recv_timeout(STOP_TIMEOUT);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn device(seed: u8) -> DeviceId {
        DeviceId::from_bytes([seed; 32])
    }

    fn info_with(port: u16, txt: Vec<(&str, &str)>, addr: &str) -> ServiceInfo {
        let mut properties = HashMap::new();
        for (key, value) in txt {
            properties.insert(key.to_owned(), value.to_owned());
        }
        ServiceInfo::new(
            SERVICE_TYPE,
            "localsync-test",
            "localsync-test.local.",
            addr,
            port,
            properties,
        )
        .unwrap()
    }

    #[test]
    fn advertisement_carries_only_version_id_and_port() {
        let id = device(0x2a);
        let info = advertisement(id, 47821).unwrap();

        assert_eq!(
            info.get_property_val_str(TXT_PROTO_VERSION),
            Some("2"),
            "协议版本必须写入 TXT"
        );
        assert_eq!(
            info.get_property_val_str(TXT_DEVICE_ID),
            Some("2a2a2a2a2a2a2a2a"),
            "设备 ID 前缀为 8 字节十六进制"
        );
        assert_eq!(info.get_property_val_str(TXT_PORT), Some("47821"));
        assert_eq!(
            info.as_resolved_service().txt_properties.len(),
            3,
            "TXT 只允许三个字段，禁止夹带路径或配置"
        );
    }

    #[test]
    fn advertisement_uses_short_host_ttl_for_fast_offline_detection() {
        let info = advertisement(device(0x2a), 47821).unwrap();
        assert_eq!(info.get_host_ttl(), ADVERTISED_HOST_TTL);
        assert!(
            info.get_host_ttl() < 120,
            "突发离线不能等满 mDNS 默认的两分钟"
        );
        assert_eq!(
            info.get_other_ttl(),
            4500,
            "PTR/TXT 保持默认，避免浏览查询被成倍放大"
        );
    }

    #[test]
    fn parse_extracts_peer() {
        let info = info_with(
            47821,
            vec![
                (TXT_PROTO_VERSION, "2"),
                (TXT_DEVICE_ID, "0102030405060708"),
                (TXT_PORT, "47821"),
            ],
            "192.168.1.7",
        );
        let peer = parse(&info).unwrap();
        assert_eq!(peer.device_id_prefix, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(peer.protocol_version, 2);
        assert_eq!(
            peer.first_addr(),
            Some("192.168.1.7:47821".parse().unwrap())
        );
        let mut matching = [0_u8; 32];
        matching[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(peer.matches(DeviceId::from_bytes(matching)));

        let mut other = [0_u8; 32];
        other[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 9]);
        assert!(!peer.matches(DeviceId::from_bytes(other)));
    }

    #[test]
    fn parse_rejects_missing_or_bad_txt() {
        let missing_id = info_with(5000, vec![(TXT_PROTO_VERSION, "2")], "192.168.1.7");
        assert!(matches!(
            parse(&missing_id),
            Err(DiscoveryError::MissingTxt(TXT_DEVICE_ID))
        ));

        let bad_version = info_with(
            5000,
            vec![
                (TXT_PROTO_VERSION, "one"),
                (TXT_DEVICE_ID, "0102030405060708"),
            ],
            "192.168.1.7",
        );
        assert!(matches!(
            parse(&bad_version),
            Err(DiscoveryError::InvalidTxt(TXT_PROTO_VERSION))
        ));

        let bad_prefix = info_with(
            5000,
            vec![
                (TXT_PROTO_VERSION, "2"),
                (TXT_DEVICE_ID, "zz02030405060708"),
            ],
            "192.168.1.7",
        );
        assert!(matches!(
            parse(&bad_prefix),
            Err(DiscoveryError::InvalidTxt(TXT_DEVICE_ID))
        ));
    }

    #[test]
    fn parse_rejects_port_mismatch_and_no_address() {
        let mismatch = info_with(
            5000,
            vec![
                (TXT_PROTO_VERSION, "2"),
                (TXT_DEVICE_ID, "0102030405060708"),
                (TXT_PORT, "6000"),
            ],
            "192.168.1.7",
        );
        assert!(matches!(
            parse(&mismatch),
            Err(DiscoveryError::PortMismatch {
                txt: 6000,
                srv: 5000
            })
        ));

        // 地址自动填充的服务在解析前没有地址。
        let auto = advertisement(device(1), 5000).unwrap();
        assert!(matches!(parse(&auto), Err(DiscoveryError::NoAddress)));
    }

    #[test]
    fn parse_keeps_ipv4_and_ignores_ipv6() {
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            "localsync-test",
            "localsync-test.local.",
            "fe80::5f8:1fa6:8d8e:e3ad,192.168.1.7",
            47821,
            &[
                (TXT_PROTO_VERSION, "2"),
                (TXT_DEVICE_ID, "0102030405060708"),
            ][..],
        )
        .unwrap();

        let peer = parse(&info).unwrap();
        assert_eq!(
            peer.first_addr(),
            Some("192.168.1.7:47821".parse().unwrap()),
            "v1 只保留 IPv4 地址"
        );
        assert!(peer.addresses.iter().all(|addr| addr.is_ipv4()));

        // 只有 link-local IPv6 时视为不可用。
        let only_v6 = ServiceInfo::new(
            SERVICE_TYPE,
            "localsync-test",
            "localsync-test.local.",
            "fe80::1",
            47821,
            &[
                (TXT_PROTO_VERSION, "2"),
                (TXT_DEVICE_ID, "0102030405060708"),
            ][..],
        )
        .unwrap();
        assert!(matches!(parse(&only_v6), Err(DiscoveryError::NoAddress)));
    }

    #[test]
    fn prefix_roundtrip() {
        for seed in [0x00, 0x0f, 0x2a, 0xff] {
            let id = device(seed);
            let text = hex_prefix(id);
            assert_eq!(
                parse_device_id_prefix(&text),
                Some(<[u8; DEVICE_ID_PREFIX_BYTES]>::try_from(&id.as_bytes()[..8]).unwrap())
            );
        }
        assert_eq!(parse_device_id_prefix("abc"), None);
        assert_eq!(parse_device_id_prefix("01020304050607080"), None);
    }

    #[test]
    fn removed_is_reported_once_per_online_period() {
        let own = "localsync-own._localsync._udp.local.";
        let peer = "localsync-peer._localsync._udp.local.";
        let mut presence = Presence::default();

        assert!(!presence.removed(peer, own), "未 Found 过的移除不上报");
        presence.seen(peer);
        assert!(presence.removed(peer, own), "上线后第一次下线上报");
        assert!(!presence.removed(peer, own), "重复 Removed 不再上报");
        assert!(!presence.removed(own, own), "自己的移除永不上报");

        presence.seen(peer);
        assert!(presence.removed(peer, own), "重新上线后可以再次上报下线");
    }

    /// `stop` 必须先发 goodbye（TTL=0），否则对端只能等 SRV/A 的 120 秒 TTL。
    ///
    /// `cargo test -p localsync-discovery --offline stop_goodbye -- --ignored --nocapture`
    #[test]
    #[ignore = "依赖本机 mDNS 多播回环，只在手工验收 goodbye 时效时执行"]
    fn stop_goodbye_is_observed_by_peers_within_seconds() {
        use std::time::Instant;

        let observer = ServiceDaemon::new().unwrap();
        let events = observer.browse(SERVICE_TYPE).unwrap();
        let mut subject = Discovery::start(device(0x5a), 47031).unwrap();
        let fullname = subject.own_fullname().to_owned();

        let deadline = Instant::now() + std::time::Duration::from_secs(15);
        let mut resolved = false;
        while Instant::now() < deadline {
            match events.recv_timeout(std::time::Duration::from_millis(500)) {
                Ok(ServiceEvent::ServiceResolved(info)) if info.get_fullname() == fullname => {
                    resolved = true;
                    break;
                }
                Ok(_) | Err(_) => {}
            }
        }
        assert!(resolved, "15 秒内没有解析到本机广告");

        let started = Instant::now();
        subject.stop();
        let mut removed = false;
        while started.elapsed() < std::time::Duration::from_secs(5) {
            match events.recv_timeout(std::time::Duration::from_millis(200)) {
                Ok(ServiceEvent::ServiceRemoved(_, name)) if name == fullname => {
                    removed = true;
                    break;
                }
                Ok(_) | Err(_) => {}
            }
        }
        let _ = observer.shutdown();
        assert!(
            removed,
            "stop() 未在 5 秒内发出 goodbye；对端只能等 120 秒 TTL"
        );
    }
}
