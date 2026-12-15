//! 发现层：mDNS 服务注册与浏览。
//!
//! 规格：`doc/Design.md`「发现与连接」。服务类型 `_localsync._udp.local.`，
//! TXT 只放协议版本、设备 ID 指纹前缀、端口——**不放路径、不放配置**。
//!
//! 本 crate 只做"看到谁、在哪个地址"；连接与仲裁在 `transport`，
//! 会话编排在 `engine`（M6）。`mdns-sd` 自身监测接口增删（`DaemonEvent::IpAdd/IpDel`）
//! 并在地址变化后重新广播；[`Discovery::reregister`] 用于显式重注册兜底。
//! 热点等丢弃组播 / 屏蔽客户端互播的网络由 [`fallback`] 的 UDP 广播公告与热点主机中继兜底。

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod fallback;

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use localsync_proto::{DeviceId, PROTO_VERSION};
use mdns_sd::{DaemonEvent, Receiver, ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo};
use tokio::sync::mpsc;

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
    hex_prefix_bytes(&device_id.as_bytes()[..DEVICE_ID_PREFIX_BYTES])
}

fn hex_prefix_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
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

/// 单个设备前缀的发现来源与可见结果。
///
/// mDNS 与广播公告指向同一台设备时按设备 ID 前缀合并地址，只对上层暴露一个
/// `DiscoveredPeer`；mDNS 实例名优先，只有公告时使用与 mDNS 同构的合成实例名。
#[derive(Debug, Default)]
struct PeerRecord {
    mdns: Option<DiscoveredPeer>,
    beacon: Option<BeaconRecord>,
}

#[derive(Debug)]
struct BeaconRecord {
    protocol_version: u16,
    addresses: BTreeSet<SocketAddr>,
    expires_at: tokio::time::Instant,
}

#[derive(Debug, Default)]
struct PeerTable {
    records: HashMap<[u8; DEVICE_ID_PREFIX_BYTES], PeerRecord>,
    mdns_prefixes: HashMap<String, [u8; DEVICE_ID_PREFIX_BYTES]>,
}

impl PeerTable {
    fn mdns_resolved(&mut self, peer: DiscoveredPeer) -> Vec<DiscoveryEvent> {
        let prefix = peer.device_id_prefix;
        let mut events = Vec::new();
        let old = self
            .records
            .get(&prefix)
            .and_then(|r| visible_peer(prefix, r));
        let old_fullname = self
            .records
            .get(&prefix)
            .and_then(|r| r.mdns.as_ref().map(|mdns| mdns.fullname.clone()));
        if let Some(old_fullname) = old_fullname
            && old_fullname != peer.fullname
        {
            self.mdns_prefixes.remove(&old_fullname);
        }
        self.mdns_prefixes.insert(peer.fullname.clone(), prefix);
        let record = self.records.entry(prefix).or_default();
        record.mdns = Some(peer);
        let new = visible_peer(prefix, record);
        // 与旧版一致：每次 mDNS 重新解析都回一次 Found（即使地址没变）。
        record_event(&mut events, old, new, true);
        events
    }

    fn mdns_removed(&mut self, fullname: &str) -> Vec<DiscoveryEvent> {
        let mut events = Vec::new();
        let Some(prefix) = self.mdns_prefixes.remove(fullname) else {
            return events;
        };
        let Some(record) = self.records.get_mut(&prefix) else {
            return events;
        };
        if record
            .mdns
            .as_ref()
            .is_none_or(|mdns| mdns.fullname != fullname)
        {
            return events;
        }
        let old = visible_peer(prefix, record);
        record.mdns = None;
        let new = visible_peer(prefix, record);
        let empty = new.is_none();
        record_event(&mut events, old, new, false);
        if empty {
            self.records.remove(&prefix);
        }
        events
    }

    fn beacon_seen(
        &mut self,
        prefix: [u8; DEVICE_ID_PREFIX_BYTES],
        protocol_version: u16,
        address: SocketAddr,
        expires_at: tokio::time::Instant,
    ) -> Vec<DiscoveryEvent> {
        let mut events = Vec::new();
        let is_new_beacon = self
            .records
            .get(&prefix)
            .is_none_or(|record| record.beacon.is_none());
        if is_new_beacon {
            let count = self
                .records
                .values()
                .filter(|record| record.beacon.is_some())
                .count();
            if count >= fallback::MAX_BEACON_PEERS {
                return events;
            }
        }
        let record = self.records.entry(prefix).or_default();
        let old = visible_peer(prefix, record);
        let beacon = record.beacon.get_or_insert_with(|| BeaconRecord {
            protocol_version,
            addresses: BTreeSet::new(),
            expires_at,
        });
        beacon.protocol_version = protocol_version;
        beacon.addresses.insert(address);
        beacon.expires_at = expires_at;
        let new = visible_peer(prefix, record);
        record_event(&mut events, old, new, false);
        events
    }

    fn beacon_bye(&mut self, prefix: [u8; DEVICE_ID_PREFIX_BYTES]) -> Vec<DiscoveryEvent> {
        let mut events = Vec::new();
        let Some(record) = self.records.get_mut(&prefix) else {
            return events;
        };
        if record.beacon.is_none() {
            return events;
        }
        let old = visible_peer(prefix, record);
        record.beacon = None;
        let new = visible_peer(prefix, record);
        let empty = new.is_none();
        record_event(&mut events, old, new, false);
        if empty {
            self.records.remove(&prefix);
        }
        events
    }

    fn expire(&mut self, now: tokio::time::Instant) -> Vec<DiscoveryEvent> {
        let mut events = Vec::new();
        let expired: Vec<[u8; DEVICE_ID_PREFIX_BYTES]> = self
            .records
            .iter()
            .filter_map(|(prefix, record)| {
                record
                    .beacon
                    .as_ref()
                    .filter(|beacon| beacon.expires_at <= now)
                    .map(|_| *prefix)
            })
            .collect();
        for prefix in expired {
            let Some(record) = self.records.get_mut(&prefix) else {
                continue;
            };
            let old = visible_peer(prefix, record);
            record.beacon = None;
            let new = visible_peer(prefix, record);
            let empty = new.is_none();
            record_event(&mut events, old, new, false);
            if empty {
                self.records.remove(&prefix);
            }
        }
        events
    }

    fn next_beacon_expiry(&self) -> Option<tokio::time::Instant> {
        self.records
            .values()
            .filter_map(|record| record.beacon.as_ref().map(|beacon| beacon.expires_at))
            .min()
    }
}

fn visible_peer(
    prefix: [u8; DEVICE_ID_PREFIX_BYTES],
    record: &PeerRecord,
) -> Option<DiscoveredPeer> {
    match (&record.mdns, &record.beacon) {
        (None, None) => None,
        (Some(mdns), beacon) => {
            let mut addresses = mdns.addresses.clone();
            if let Some(beacon) = beacon {
                addresses.extend(beacon.addresses.iter().copied());
            }
            addresses.sort();
            addresses.dedup();
            Some(DiscoveredPeer {
                device_id_prefix: prefix,
                fullname: mdns.fullname.clone(),
                host: mdns.host.clone(),
                protocol_version: mdns.protocol_version,
                addresses,
            })
        }
        (None, Some(beacon)) => {
            let hex = hex_prefix_bytes(&prefix);
            Some(DiscoveredPeer {
                device_id_prefix: prefix,
                fullname: format!("localsync-{hex}._localsync._udp.local."),
                host: format!("localsync-{hex}.local."),
                protocol_version: beacon.protocol_version,
                addresses: beacon.addresses.iter().copied().collect(),
            })
        }
    }
}

fn record_event(
    events: &mut Vec<DiscoveryEvent>,
    old: Option<DiscoveredPeer>,
    new: Option<DiscoveredPeer>,
    force_found: bool,
) {
    match (old, new) {
        (None, None) => {}
        (Some(old), None) => events.push(DiscoveryEvent::Removed {
            fullname: old.fullname,
        }),
        (None, Some(new)) => events.push(DiscoveryEvent::Found(new)),
        (Some(old), Some(new)) => {
            if old.fullname != new.fullname {
                events.push(DiscoveryEvent::Removed {
                    fullname: old.fullname,
                });
                events.push(DiscoveryEvent::Found(new));
            } else if old != new || force_found {
                events.push(DiscoveryEvent::Found(new));
            }
        }
    }
}

/// 运行中的发现器：持有 mDNS 守护进程、浏览事件、接口事件与 UDP 广播兜底。
pub struct Discovery {
    daemon: ServiceDaemon,
    events: Receiver<ServiceEvent>,
    monitor: Receiver<DaemonEvent>,
    info: ServiceInfo,
    own_prefix: [u8; DEVICE_ID_PREFIX_BYTES],
    fallback: Option<fallback::Fallback>,
    fallback_events: Option<mpsc::Receiver<fallback::FallbackEvent>>,
    peers: PeerTable,
    pending: VecDeque<DiscoveryEvent>,
}

impl std::fmt::Debug for Discovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Discovery")
            .field("fullname", &self.info.get_fullname())
            .finish_non_exhaustive()
    }
}

enum Wake {
    Mdns(Option<ServiceEvent>),
    Beacon(Option<fallback::FallbackEvent>),
    Expire,
}

impl Discovery {
    /// 注册本机广告并开始浏览同服务类型，同时启动 UDP 广播兜底。
    ///
    /// UDP 端口被占用等失败只降级为仅 mDNS，不让发现整体失败。
    pub fn start(device_id: DeviceId, port: u16) -> Result<Self> {
        let daemon = ServiceDaemon::new()?;
        let info = advertisement(device_id, port)?;
        daemon.register(info.clone())?;
        let events = daemon.browse(SERVICE_TYPE)?;
        let monitor = daemon.monitor()?;
        let own_prefix: [u8; DEVICE_ID_PREFIX_BYTES] = device_id.as_bytes()
            [..DEVICE_ID_PREFIX_BYTES]
            .try_into()
            .map_err(|_| DiscoveryError::InvalidTxt(TXT_DEVICE_ID))?;
        let (fallback, fallback_events) =
            match fallback::Fallback::start(own_prefix, PROTO_VERSION, port) {
                Ok((handle, receiver)) => (Some(handle), Some(receiver)),
                Err(_) => (None, None),
            };

        Ok(Self {
            daemon,
            events,
            monitor,
            info,
            own_prefix,
            fallback,
            fallback_events,
            peers: PeerTable::default(),
            pending: VecDeque::new(),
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
    /// 的移除事件不会上报。mDNS 与 UDP 公告按设备 ID 前缀合并，只下发一份地址表。
    pub async fn next(&mut self) -> Result<DiscoveryEvent> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(event);
            }
            let expiry = self.peers.next_beacon_expiry();
            let wake = {
                let mdns = self.events.recv_async();
                let beacon = recv_fallback(&mut self.fallback_events);
                tokio::pin!(mdns);
                tokio::pin!(beacon);
                tokio::select! {
                    result = &mut mdns => Wake::Mdns(result.ok()),
                    event = &mut beacon => Wake::Beacon(event),
                    () = sleep_until_optional(expiry) => Wake::Expire,
                }
            };
            match wake {
                Wake::Mdns(None) => return Err(DiscoveryError::ChannelClosed),
                Wake::Mdns(Some(event)) => self.handle_mdns(event)?,
                Wake::Beacon(Some(event)) => self.handle_beacon(event),
                Wake::Beacon(None) => {
                    self.fallback_events = None;
                }
                Wake::Expire => {
                    let events = self.peers.expire(tokio::time::Instant::now());
                    self.pending.extend(events);
                }
            }
        }
    }

    fn handle_mdns(&mut self, event: ServiceEvent) -> Result<()> {
        match event {
            ServiceEvent::ServiceResolved(info) => match parse_resolved(&info) {
                // 只有 IPv6 的对端在本阶段视为"暂不可用"，继续等其他解析结果。
                Err(DiscoveryError::NoAddress) | Err(DiscoveryError::PortMismatch { .. }) => {}
                Err(error) => return Err(error),
                Ok(peer) => {
                    if peer.device_id_prefix != self.own_prefix {
                        let events = self.peers.mdns_resolved(peer);
                        self.pending.extend(events);
                    }
                }
            },
            ServiceEvent::ServiceRemoved(_, fullname) if fullname != self.info.get_fullname() => {
                let events = self.peers.mdns_removed(&fullname);
                self.pending.extend(events);
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_beacon(&mut self, event: fallback::FallbackEvent) {
        let fallback::FallbackEvent::Observed {
            prefix,
            protocol_version,
            address,
            bye,
        } = event;
        if prefix == self.own_prefix {
            return;
        }
        let events = if bye {
            self.peers.beacon_bye(prefix)
        } else {
            let expires_at = tokio::time::Instant::now() + fallback::BEACON_TTL;
            self.peers
                .beacon_seen(prefix, protocol_version, address, expires_at)
        };
        self.pending.extend(events);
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
        let result = self.daemon.register(self.info.clone());
        if let Some(fallback) = &self.fallback {
            fallback.request_announce();
        }
        result.map_err(DiscoveryError::from)
    }

    /// 撤销广告并关闭守护进程。
    ///
    /// 先显式 `unregister` 并等待状态，确保 TTL=0 的 goodbye 在退出前发出；
    /// UDP 公告同时发 goodbye，让只通过广播发现的对端立即下线。
    /// `mdns-sd` 0.22 的 `shutdown` 也会在清理阶段补发 goodbye，显式撤销让
    /// 调用方拿到确定的发送结果。来不及发 goodbye 的离线（断网、进程被杀）
    /// 由 SRV/A 的广告 TTL 与广播公告 TTL 兜底（见 [`ADVERTISED_HOST_TTL`]、
    /// [`fallback::BEACON_TTL`]）。
    pub fn stop(&mut self) {
        if let Some(fallback) = self.fallback.take() {
            fallback.stop();
        }
        if let Ok(status) = self.daemon.unregister(self.info.get_fullname()) {
            let _ = status.recv_timeout(STOP_TIMEOUT);
        }
        if let Ok(status) = self.daemon.shutdown() {
            let _ = status.recv_timeout(STOP_TIMEOUT);
        }
    }
}

async fn recv_fallback(
    receiver: &mut Option<mpsc::Receiver<fallback::FallbackEvent>>,
) -> Option<fallback::FallbackEvent> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until_optional(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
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

    fn mdns_peer(prefix: [u8; 8], fullname: &str, address: &str) -> DiscoveredPeer {
        DiscoveredPeer {
            device_id_prefix: prefix,
            fullname: fullname.to_owned(),
            host: "localsync-test.local.".to_owned(),
            protocol_version: 2,
            addresses: vec![address.parse().unwrap()],
        }
    }

    #[test]
    fn beacon_peer_is_merged_with_mdns_and_removed_on_bye() {
        let mut table = PeerTable::default();
        let prefix = [0x01; 8];
        let synthetic = "localsync-0101010101010101._localsync._udp.local.";
        let beacon_addr: SocketAddr = "192.168.43.7:47001".parse().unwrap();
        let expires = tokio::time::Instant::now() + fallback::BEACON_TTL;

        let events = table.beacon_seen(prefix, 2, beacon_addr, expires);
        assert_eq!(
            events,
            vec![DiscoveryEvent::Found(DiscoveredPeer {
                device_id_prefix: prefix,
                fullname: synthetic.to_owned(),
                host: "localsync-0101010101010101.local.".to_owned(),
                protocol_version: 2,
                addresses: vec![beacon_addr],
            })]
        );
        assert!(
            table
                .beacon_seen(prefix, 2, beacon_addr, expires)
                .is_empty(),
            "重复公告不应产生抖动"
        );

        let mdns_addr: SocketAddr = "10.0.0.5:47001".parse().unwrap();
        let events = table.mdns_resolved(mdns_peer(prefix, synthetic, &mdns_addr.to_string()));
        assert_eq!(events.len(), 1, "同一设备只应下发一份合并结果");
        match &events[0] {
            DiscoveryEvent::Found(peer) => {
                assert_eq!(
                    peer.addresses,
                    vec![beacon_addr.min(mdns_addr), beacon_addr.max(mdns_addr)]
                );
                assert_eq!(peer.fullname, synthetic);
            }
            other => panic!("预期 Found，收到 {other:?}"),
        }

        let events = table.mdns_removed(synthetic);
        assert_eq!(
            events,
            vec![DiscoveryEvent::Found(DiscoveredPeer {
                device_id_prefix: prefix,
                fullname: synthetic.to_owned(),
                host: "localsync-0101010101010101.local.".to_owned(),
                protocol_version: 2,
                addresses: vec![beacon_addr],
            })],
            "mDNS 下线但公告仍在时保留在线，只缩回公告地址"
        );

        let events = table.beacon_bye(prefix);
        assert_eq!(
            events,
            vec![DiscoveryEvent::Removed {
                fullname: synthetic.to_owned(),
            }]
        );
        assert!(table.records.is_empty());
    }

    #[test]
    fn mdns_removed_is_reported_once_per_online_period() {
        let mut table = PeerTable::default();
        let prefix = [0x02; 8];
        let fullname = "localsync-peer._localsync._udp.local.";
        let peer = mdns_peer(prefix, fullname, "192.168.1.7:47821");

        assert!(
            table.mdns_removed(fullname).is_empty(),
            "未 Found 过的移除不上报"
        );
        assert_eq!(
            table.mdns_resolved(peer.clone()),
            vec![DiscoveryEvent::Found(peer.clone())]
        );
        assert_eq!(
            table.mdns_removed(fullname),
            vec![DiscoveryEvent::Removed {
                fullname: fullname.to_owned(),
            }],
            "上线后第一次下线上报"
        );
        assert!(
            table.mdns_removed(fullname).is_empty(),
            "重复 Removed 不再上报"
        );

        assert_eq!(
            table.mdns_resolved(peer.clone()),
            vec![DiscoveryEvent::Found(peer)],
            "重新上线后再次下发"
        );
        assert_eq!(
            table.mdns_removed(fullname),
            vec![DiscoveryEvent::Removed {
                fullname: fullname.to_owned(),
            }]
        );
    }

    #[test]
    fn mdns_fullname_change_removes_old_then_founds_new() {
        let mut table = PeerTable::default();
        let prefix = [0x03; 8];
        let old = "localsync-old._localsync._udp.local.";
        let new = "localsync-new._localsync._udp.local.";
        assert_eq!(
            table.mdns_resolved(mdns_peer(prefix, old, "192.168.1.7:47821")),
            vec![DiscoveryEvent::Found(mdns_peer(
                prefix,
                old,
                "192.168.1.7:47821"
            ))]
        );
        let events = table.mdns_resolved(mdns_peer(prefix, new, "192.168.1.7:47821"));
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            DiscoveryEvent::Removed {
                fullname: old.to_owned()
            }
        );
        assert_eq!(
            events[1],
            DiscoveryEvent::Found(mdns_peer(prefix, new, "192.168.1.7:47821"))
        );
    }

    #[test]
    fn beacon_expires_after_ttl() {
        let mut table = PeerTable::default();
        let prefix = [0x04; 8];
        let addr: SocketAddr = "192.168.43.9:47001".parse().unwrap();
        let start = tokio::time::Instant::now();
        let expires = start + fallback::BEACON_TTL;
        assert_eq!(table.beacon_seen(prefix, 2, addr, expires).len(), 1);
        assert_eq!(table.next_beacon_expiry(), Some(expires));
        assert!(
            table.expire(expires - Duration::from_secs(1)).is_empty(),
            "未到期不应下线"
        );
        let events = table.expire(expires + Duration::from_millis(1));
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], DiscoveryEvent::Removed { .. }));
        assert!(table.expire(expires + Duration::from_secs(1)).is_empty());
        assert_eq!(table.next_beacon_expiry(), None);
    }

    #[test]
    fn beacon_peer_table_is_bounded() {
        let mut table = PeerTable::default();
        let expires = tokio::time::Instant::now() + fallback::BEACON_TTL;
        let addr: SocketAddr = "192.168.43.9:47001".parse().unwrap();
        for index in 0..fallback::MAX_BEACON_PEERS {
            let mut prefix = [0_u8; 8];
            prefix[..4].copy_from_slice(&(index as u32).to_le_bytes());
            let _ = table.beacon_seen(prefix, 2, addr, expires);
        }
        let mut overflow = [0_u8; 8];
        overflow[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(
            table.beacon_seen(overflow, 2, addr, expires).is_empty(),
            "超限新前缀必须丢弃"
        );
        assert_eq!(
            table
                .records
                .values()
                .filter(|r| r.beacon.is_some())
                .count(),
            fallback::MAX_BEACON_PEERS
        );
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
