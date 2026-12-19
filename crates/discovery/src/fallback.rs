//! 热点 / 受限网络下的 UDP 广播发现补充。
//!
//! mDNS 依赖组播；部分手机热点会丢弃组播，或在客户端之间隔离广播 / 组播。
//! 这里用固定端口上的短公告（未认证线索，连接后仍由证书 SPKI 校验身份）做兜底：
//! - 每台设备周期性向各 IPv4 网段的定向广播地址发送自己的公告；
//! - 收到对端公告后单播回一条公告，处理单向广播过滤；
//! - 热点主机（子网首地址，或接口不承载 IPv4 默认路由的主机）收到客户端公告后，
//!   把原公告以中继标记再广播一次，让即使不能直接互通的客户端也能互相发现
//!   （只中继发现，不转发同步数据）。
//!
//! 公告报文格式见 `doc/Protocol.md`「发现公告」。

use std::{
    collections::HashMap,
    fmt, io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use if_addrs::{IfAddr, Interface};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::sync::mpsc;

/// UDP 发现广播 / 中继的端口。
pub const BEACON_PORT: u16 = 5354;

/// 公告发送周期。
pub const BEACON_INTERVAL: Duration = Duration::from_secs(5);

/// 公告过期时间：连续错过公告后视为离线。
pub const BEACON_TTL: Duration = Duration::from_secs(30);

const MAGIC: [u8; 8] = *b"LSYNCDSC";
const FORMAT_VERSION: u8 = 1;
const PACKET_LEN: usize = 26;
const FLAG_RELAYED: u8 = 0b001;
const FLAG_UNICAST: u8 = 0b010;
const FLAG_BYE: u8 = 0b100;
const KNOWN_FLAGS: u8 = FLAG_RELAYED | FLAG_UNICAST | FLAG_BYE;

/// 单条公告的独立端口条目上限；发现输入不可信，避免伪造前缀撑爆内存。
pub(crate) const MAX_BEACON_PEERS: usize = 256;

const RELAY_INTERVAL: Duration = Duration::from_secs(2);
const REPLY_INTERVAL: Duration = Duration::from_secs(2);
const INTERFACE_REFRESH: Duration = Duration::from_secs(2);
const LOOP_SLEEP: Duration = Duration::from_millis(50);
/// 发现事件队列上限；满了就丢本次观测，下个公告周期会重新上报。
const EVENT_QUEUE: usize = 128;
/// 中继 / 回复去重表上限，避免伪造前缀把状态表撑大。
const TRACK_LIMIT: usize = 1024;

/// 发现公告（固定 26 字节，整数小端）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Beacon {
    pub prefix: [u8; 8],
    pub protocol_version: u16,
    /// 对端 LocalSync QUIC 监听端口。
    pub port: u16,
    /// 中继公告里是被中继节点的 IPv4 地址；直接公告恒为 `0.0.0.0`。
    pub origin: Ipv4Addr,
    pub flags: u8,
}

impl Beacon {
    pub(crate) const fn direct(
        prefix: [u8; 8],
        protocol_version: u16,
        port: u16,
        flags: u8,
    ) -> Self {
        Self {
            prefix,
            protocol_version,
            port,
            origin: Ipv4Addr::UNSPECIFIED,
            flags,
        }
    }

    pub(crate) const fn is_relayed(self) -> bool {
        self.flags & FLAG_RELAYED != 0
    }

    pub(crate) const fn is_unicast(self) -> bool {
        self.flags & FLAG_UNICAST != 0
    }

    pub(crate) const fn is_bye(self) -> bool {
        self.flags & FLAG_BYE != 0
    }

    pub(crate) fn encode(self) -> [u8; PACKET_LEN] {
        let mut out = [0_u8; PACKET_LEN];
        out[..8].copy_from_slice(&MAGIC);
        out[8] = FORMAT_VERSION;
        out[9] = self.flags;
        out[10..18].copy_from_slice(&self.prefix);
        out[18..20].copy_from_slice(&self.protocol_version.to_le_bytes());
        out[20..22].copy_from_slice(&self.port.to_le_bytes());
        out[22..26].copy_from_slice(&self.origin.octets());
        out
    }

    /// 解析并校验公告；任何多余字节、未知标志或非法地址都按不可信输入拒绝。
    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != PACKET_LEN || bytes[..8] != MAGIC || bytes[8] != FORMAT_VERSION {
            return None;
        }
        let flags = bytes[9];
        if flags & !KNOWN_FLAGS != 0 {
            return None;
        }
        let mut prefix = [0_u8; 8];
        prefix.copy_from_slice(&bytes[10..18]);
        let protocol_version = u16::from_le_bytes([bytes[18], bytes[19]]);
        let port = u16::from_le_bytes([bytes[20], bytes[21]]);
        if port == 0 {
            return None;
        }
        let origin = Ipv4Addr::new(bytes[22], bytes[23], bytes[24], bytes[25]);
        let relayed = flags & FLAG_RELAYED != 0;
        if relayed {
            if !is_usable_ipv4(origin) {
                return None;
            }
        } else if origin != Ipv4Addr::UNSPECIFIED {
            return None;
        }
        Some(Self {
            prefix,
            protocol_version,
            port,
            origin,
            flags,
        })
    }
}

/// 发现线程上报给异步发现层的观测。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FallbackEvent {
    Observed {
        prefix: [u8; 8],
        protocol_version: u16,
        /// 对端 QUIC 地址（端口来自公告）。
        address: SocketAddr,
        bye: bool,
    },
}

/// 本机一个可用 IPv4 接口的广播信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalIpv4 {
    pub ip: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub broadcast: Ipv4Addr,
    /// IPv4 默认路由是否经该接口发出（普通客户端为真，热点主机通常为假）。
    pub carries_default_route: bool,
}

impl LocalIpv4 {
    fn new(
        ip: Ipv4Addr,
        netmask: Ipv4Addr,
        broadcast: Ipv4Addr,
        default_route: Option<Ipv4Addr>,
    ) -> Self {
        let mut intf = Self {
            ip,
            netmask,
            broadcast,
            carries_default_route: false,
        };
        intf.carries_default_route = default_route.is_some_and(|source| intf.contains(source));
        intf
    }

    fn contains(self, ip: Ipv4Addr) -> bool {
        let mask = u32::from(self.netmask);
        u32::from(ip) & mask == u32::from(self.ip) & mask
    }

    fn first_host(self) -> Ipv4Addr {
        Ipv4Addr::from((u32::from(self.ip) & u32::from(self.netmask)) | 1)
    }

    /// 是否是该子网的首地址（热点主机 / 网关地址，如 `192.168.43.1`）。
    fn is_first_host(self, source: Ipv4Addr) -> bool {
        let mask = u32::from(self.netmask);
        let network = u32::from(source) & mask;
        u32::from(self.ip) == (network | 1)
    }
}

/// 计算把 `source` 的公告中继给同网段客户端时应发往的广播地址。
///
/// 热点主机通常是来源所在子网的首地址；部分热点主机使用其他地址，但同样不承载
/// 该接口的 IPv4 默认路由（客户端则经该接口访问默认网关）。两类接口承担中继，
/// 普通客户端不中继，避免在正常局域网里形成 N 倍广播。中继仅用于发现提示，
/// 不改变会话对等性。
#[must_use]
pub(crate) fn relay_broadcast(source: Ipv4Addr, interfaces: &[LocalIpv4]) -> Option<Ipv4Addr> {
    interfaces
        .iter()
        .copied()
        .find(|intf| {
            intf.ip != source
                && intf.contains(source)
                && (intf.is_first_host(source) || !intf.carries_default_route)
                && intf.broadcast != Ipv4Addr::BROADCAST
                && !intf.broadcast.is_unspecified()
        })
        .map(|intf| intf.broadcast)
}

fn is_usable_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_unspecified() && !ip.is_broadcast() && !ip.is_multicast()
}

fn directed_broadcast(ip: Ipv4Addr, netmask: Ipv4Addr) -> Option<Ipv4Addr> {
    let mask = u32::from(netmask);
    let host_bits = !mask;
    if host_bits < 2 {
        return None;
    }
    Some(Ipv4Addr::from(u32::from(ip) | host_bits))
}

/// 查询 IPv4 默认路由出口的本机地址；只触发内核选路，不发送报文。
///
/// 无默认路由时返回 `None`；热点主机即使有移动数据 / 上游网络，其热点接口的
/// 地址也不会等于默认路由出口地址，因此可按子网归属识别出“该接口不承载默认路由”。
fn default_route_source_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // RFC 5737 文档地址：`connect` 只做路由选择，不会真的发包。
    socket
        .connect(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 9))
        .ok()?;
    match socket.local_addr().ok()? {
        SocketAddr::V4(addr) if !addr.ip().is_unspecified() => Some(*addr.ip()),
        SocketAddr::V4(_) | SocketAddr::V6(_) => None,
    }
}

fn local_ipv4_interfaces() -> Vec<LocalIpv4> {
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let default_route = default_route_source_ipv4();
    interfaces
        .iter()
        .filter(|intf: &&Interface| {
            intf.is_oper_up() && !intf.is_loopback() && !intf.is_link_local() && !intf.is_p2p()
        })
        .filter_map(|intf| match &intf.addr {
            IfAddr::V4(v4) => {
                let broadcast = v4
                    .broadcast
                    .or_else(|| directed_broadcast(v4.ip, v4.netmask))?;
                Some(LocalIpv4::new(v4.ip, v4.netmask, broadcast, default_route))
            }
            IfAddr::V6(_) => None,
        })
        .collect()
}

/// 后台发现线程的句柄。
pub(crate) struct Fallback {
    stop: Arc<AtomicBool>,
    announce: Arc<AtomicBool>,
    local_addr: SocketAddr,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for Fallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fallback")
            .field("local_addr", &self.local_addr)
            .finish_non_exhaustive()
    }
}

impl Fallback {
    /// 启动生产后台线程；固定端口公告，端口被占用时由调用方降级回仅 mDNS。
    pub(crate) fn start(
        own_prefix: [u8; 8],
        protocol_version: u16,
        transport_port: u16,
    ) -> io::Result<(Self, mpsc::Receiver<FallbackEvent>)> {
        Self::start_with_config(
            own_prefix,
            protocol_version,
            transport_port,
            FallbackConfig::default(),
        )
    }

    fn start_with_config(
        own_prefix: [u8; 8],
        protocol_version: u16,
        transport_port: u16,
        config: FallbackConfig,
    ) -> io::Result<(Self, mpsc::Receiver<FallbackEvent>)> {
        let (socket, local_addr) = bind_socket(config.bind)?;
        let (events_tx, events_rx) = mpsc::channel(EVENT_QUEUE);
        let stop = Arc::new(AtomicBool::new(false));
        let announce = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            socket,
            config,
            own_prefix,
            protocol_version,
            transport_port,
            events: events_tx,
            interfaces: Vec::new(),
            interfaces_at: None,
            relays: HashMap::new(),
            replies: HashMap::new(),
            last_prune: Instant::now(),
        };
        let stop_thread = Arc::clone(&stop);
        let announce_thread = Arc::clone(&announce);
        let thread = thread::Builder::new()
            .name("localsync-discovery-beacon".to_owned())
            .spawn(move || run(worker, &stop_thread, &announce_thread))?;
        Ok((
            Self {
                stop,
                announce,
                local_addr,
                thread: Some(thread),
            },
            events_rx,
        ))
    }

    #[cfg(test)]
    pub(crate) const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// 请求下一轮立刻重发公告（接口变化兜底）。
    pub(crate) fn request_announce(&self) {
        self.announce.store(true, Ordering::Relaxed);
    }

    /// 发送 goodbye 并等待后台线程退出；重复调用无副作用。
    pub(crate) fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Fallback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Debug, Clone)]
struct FallbackConfig {
    bind: SocketAddrV4,
    /// 公告 / 中继发送到的发现端口（监听端口与目标端口在测试中可分开）。
    port: u16,
    /// 测试可注入固定目标；生产为 `None`，按可用 IPv4 接口的定向广播发送。
    targets: Option<Vec<SocketAddrV4>>,
    interval: Duration,
}

impl Default for FallbackConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, BEACON_PORT),
            port: BEACON_PORT,
            targets: None,
            interval: BEACON_INTERVAL,
        }
    }
}

fn bind_socket(bind: SocketAddrV4) -> io::Result<(UdpSocket, SocketAddr)> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // 同一台机器上可能同时跑两个实例（联调 / 测试）：允许复用广播端口。
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    {
        let _ = socket.set_reuse_port(true);
    }
    socket.set_broadcast(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SockAddr::from(SocketAddr::V4(bind)))?;
    let local = socket.local_addr()?.as_socket().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "发现 socket 地址不是 IP 地址")
    })?;
    Ok((socket.into(), local))
}

type RelayKey = ([u8; 8], Ipv4Addr, u16);
type ReplyKey = ([u8; 8], Ipv4Addr);

struct Worker {
    socket: UdpSocket,
    config: FallbackConfig,
    own_prefix: [u8; 8],
    protocol_version: u16,
    transport_port: u16,
    events: mpsc::Sender<FallbackEvent>,
    interfaces: Vec<LocalIpv4>,
    interfaces_at: Option<Instant>,
    relays: HashMap<RelayKey, Instant>,
    replies: HashMap<ReplyKey, Instant>,
    last_prune: Instant,
}

impl Worker {
    fn run(&mut self, stop: &AtomicBool, announce: &AtomicBool) {
        let mut next_announce = Instant::now();
        let mut buf = [0_u8; 128];
        while !stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            self.refresh_interfaces(now);
            self.prune(now);
            if announce.swap(false, Ordering::Relaxed) || now >= next_announce {
                self.announce();
                next_announce = now + self.config.interval;
            }
            loop {
                match self.socket.recv_from(&mut buf) {
                    Ok((len, source)) => self.handle_datagram(&buf[..len], source),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
            thread::sleep(LOOP_SLEEP);
        }
        self.send_bye();
    }

    fn refresh_interfaces(&mut self, now: Instant) {
        if self
            .interfaces_at
            .is_some_and(|at| now.duration_since(at) < INTERFACE_REFRESH)
        {
            return;
        }
        self.interfaces = local_ipv4_interfaces();
        self.interfaces_at = Some(now);
    }

    fn prune(&mut self, now: Instant) {
        if now.duration_since(self.last_prune) < Duration::from_secs(5) {
            return;
        }
        self.last_prune = now;
        self.relays
            .retain(|_, at| now.duration_since(*at) < Duration::from_secs(10));
        self.replies
            .retain(|_, at| now.duration_since(*at) < Duration::from_secs(10));
    }

    fn own_beacon(&self, flags: u8) -> [u8; PACKET_LEN] {
        Beacon::direct(
            self.own_prefix,
            self.protocol_version,
            self.transport_port,
            flags,
        )
        .encode()
    }

    fn announce(&self) {
        let packet = self.own_beacon(0);
        for target in self.announce_targets() {
            let _ = self.socket.send_to(&packet, target);
        }
    }

    fn send_bye(&self) {
        let packet = self.own_beacon(FLAG_BYE);
        for target in self.announce_targets() {
            let _ = self.socket.send_to(&packet, target);
        }
    }

    fn announce_targets(&self) -> Vec<SocketAddr> {
        if let Some(targets) = &self.config.targets {
            return targets.iter().copied().map(SocketAddr::V4).collect();
        }
        let mut targets: Vec<SocketAddr> = Vec::new();
        for intf in &self.interfaces {
            targets.push(SocketAddr::V4(SocketAddrV4::new(
                intf.broadcast,
                self.config.port,
            )));
            // 定向广播被 AP 过滤时，直接单播一份给子网首地址（热点主机）。
            let gateway = intf.first_host();
            if gateway != intf.ip {
                targets.push(SocketAddr::V4(SocketAddrV4::new(gateway, self.config.port)));
            }
        }
        if targets.is_empty() {
            // 拿不到接口广播地址时退回受限广播，至少覆盖默认路由所在接口。
            targets.push(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::BROADCAST,
                self.config.port,
            )));
        }
        targets.sort();
        targets.dedup();
        targets
    }

    fn handle_datagram(&mut self, bytes: &[u8], source: SocketAddr) {
        let SocketAddr::V4(source) = source else {
            return;
        };
        let Some(beacon) = Beacon::decode(bytes) else {
            return;
        };
        if beacon.prefix == self.own_prefix {
            return;
        }
        let origin = if beacon.is_relayed() {
            beacon.origin
        } else {
            *source.ip()
        };
        if !is_usable_ipv4(origin) {
            return;
        }
        let address = SocketAddr::V4(SocketAddrV4::new(origin, beacon.port));
        let _ = self.events.try_send(FallbackEvent::Observed {
            prefix: beacon.prefix,
            protocol_version: beacon.protocol_version,
            address,
            bye: beacon.is_bye(),
        });

        // 中继公告不再回复 / 再中继，避免环路。
        if beacon.is_relayed() {
            return;
        }
        let now = Instant::now();

        // 对直接公告单播回一条自己的公告，覆盖“广播只被单向看到”的过滤。
        if !beacon.is_bye() && !beacon.is_unicast() {
            let key = (beacon.prefix, *source.ip());
            if self
                .replies
                .get(&key)
                .is_none_or(|at| now.duration_since(*at) >= REPLY_INTERVAL)
            {
                if self.replies.len() >= TRACK_LIMIT {
                    self.replies.clear();
                }
                self.replies.insert(key, now);
                let _ = self
                    .socket
                    .send_to(&self.own_beacon(FLAG_UNICAST), SocketAddr::V4(source));
            }
        }

        // 热点主机把客户端公告中继给同网段其他客户端。
        let Some(broadcast) = relay_broadcast(origin, &self.interfaces) else {
            return;
        };
        let key = (beacon.prefix, origin, beacon.port);
        let due = beacon.is_bye()
            || self
                .relays
                .get(&key)
                .is_none_or(|at| now.duration_since(*at) >= RELAY_INTERVAL);
        if !due {
            return;
        }
        if self.relays.len() >= TRACK_LIMIT {
            self.relays.clear();
        }
        self.relays.insert(key, now);
        let mut relayed = beacon;
        relayed.flags = (relayed.flags & !FLAG_UNICAST) | FLAG_RELAYED;
        relayed.origin = origin;
        let target = SocketAddr::V4(SocketAddrV4::new(broadcast, self.config.port));
        let _ = self.socket.send_to(&relayed.encode(), target);
    }
}

fn run(worker: Worker, stop: &AtomicBool, announce: &AtomicBool) {
    let mut worker = worker;
    worker.run(stop, announce);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn beacon_roundtrip_and_rejection() {
        let direct = Beacon::direct([0x11; 8], 2, 47001, 0);
        let encoded = direct.encode();
        assert_eq!(Beacon::decode(&encoded), Some(direct));

        let relayed = Beacon {
            prefix: [0x22; 8],
            protocol_version: 2,
            port: 47002,
            origin: Ipv4Addr::new(192, 168, 43, 7),
            flags: FLAG_RELAYED,
        };
        assert_eq!(Beacon::decode(&relayed.encode()), Some(relayed));

        let mut bad = encoded;
        bad[0] = b'X';
        assert_eq!(Beacon::decode(&bad), None, "magic 不匹配必须拒绝");
        assert_eq!(Beacon::decode(&encoded[..25]), None, "截断必须拒绝");
        let mut extra = encoded.to_vec();
        extra.push(0);
        assert_eq!(Beacon::decode(&extra), None, "多余字节必须拒绝");

        let mut bad_version = encoded;
        bad_version[8] = 2;
        assert_eq!(Beacon::decode(&bad_version), None);

        let mut bad_flag = encoded;
        bad_flag[9] = 0b1000_0000;
        assert_eq!(Beacon::decode(&bad_flag), None, "未知标志必须拒绝");

        let mut zero_port = encoded;
        zero_port[20..22].copy_from_slice(&0_u16.to_le_bytes());
        assert_eq!(Beacon::decode(&zero_port), None, "端口 0 必须拒绝");

        let mut direct_with_origin = encoded;
        direct_with_origin[22..26].copy_from_slice(&[192, 168, 1, 2]);
        assert_eq!(
            Beacon::decode(&direct_with_origin),
            None,
            "直接公告不得携带中继来源"
        );

        let mut relayed_without_origin = relayed.encode();
        relayed_without_origin[22..26].fill(0);
        assert_eq!(Beacon::decode(&relayed_without_origin), None);
    }

    #[test]
    fn gateway_interface_relays_client_beacons_only() {
        let hotspot = LocalIpv4 {
            ip: Ipv4Addr::new(192, 168, 43, 1),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            broadcast: Ipv4Addr::new(192, 168, 43, 255),
            carries_default_route: false,
        };
        let client = LocalIpv4 {
            ip: Ipv4Addr::new(10, 0, 0, 2),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            broadcast: Ipv4Addr::new(10, 0, 0, 255),
            carries_default_route: true,
        };
        assert_eq!(
            relay_broadcast(Ipv4Addr::new(192, 168, 43, 7), &[hotspot]),
            Some(Ipv4Addr::new(192, 168, 43, 255)),
            "热点主机应中继客户端公告"
        );
        assert_eq!(
            relay_broadcast(Ipv4Addr::new(10, 0, 0, 9), &[client]),
            None,
            "普通客户端不承担中继"
        );
        assert_eq!(
            relay_broadcast(Ipv4Addr::new(192, 168, 44, 7), &[hotspot]),
            None,
            "不同子网不中继"
        );
    }

    #[test]
    fn default_route_marks_only_the_interface_that_carries_it() {
        let client = LocalIpv4::new(
            Ipv4Addr::new(192, 168, 2, 5),
            Ipv4Addr::new(255, 255, 255, 0),
            Ipv4Addr::new(192, 168, 2, 255),
            Some(Ipv4Addr::new(192, 168, 2, 5)),
        );
        assert!(client.carries_default_route);
        let hotspot = LocalIpv4::new(
            Ipv4Addr::new(192, 168, 43, 254),
            Ipv4Addr::new(255, 255, 255, 0),
            Ipv4Addr::new(192, 168, 43, 255),
            Some(Ipv4Addr::new(192, 168, 2, 5)),
        );
        assert!(!hotspot.carries_default_route);
        let offline = LocalIpv4::new(
            Ipv4Addr::new(192, 168, 43, 254),
            Ipv4Addr::new(255, 255, 255, 0),
            Ipv4Addr::new(192, 168, 43, 255),
            None,
        );
        assert!(!offline.carries_default_route);
    }

    #[test]
    fn non_first_host_interface_without_default_route_relays_client_beacons() {
        let hotspot = LocalIpv4 {
            ip: Ipv4Addr::new(192, 168, 43, 254),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            broadcast: Ipv4Addr::new(192, 168, 43, 255),
            carries_default_route: false,
        };
        let client = LocalIpv4 {
            ip: Ipv4Addr::new(192, 168, 43, 7),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            broadcast: Ipv4Addr::new(192, 168, 43, 255),
            carries_default_route: true,
        };
        assert_eq!(
            relay_broadcast(Ipv4Addr::new(192, 168, 43, 9), &[hotspot]),
            Some(Ipv4Addr::new(192, 168, 43, 255)),
            "热点主机地址不是子网首地址且不承载默认路由时也必须中继"
        );
        assert_eq!(
            relay_broadcast(Ipv4Addr::new(192, 168, 43, 9), &[client]),
            None,
            "承载默认路由的普通客户端不承担中继"
        );
    }

    #[test]
    fn directed_broadcast_uses_netmask() {
        assert_eq!(
            directed_broadcast(
                Ipv4Addr::new(192, 168, 43, 1),
                Ipv4Addr::new(255, 255, 255, 0)
            ),
            Some(Ipv4Addr::new(192, 168, 43, 255))
        );
        assert_eq!(
            directed_broadcast(
                Ipv4Addr::new(10, 0, 0, 1),
                Ipv4Addr::new(255, 255, 255, 252)
            ),
            Some(Ipv4Addr::new(10, 0, 0, 3))
        );
        assert_eq!(
            directed_broadcast(
                Ipv4Addr::new(10, 0, 0, 1),
                Ipv4Addr::new(255, 255, 255, 254)
            ),
            None,
            "/31 点对点链路没有定向广播"
        );
    }

    #[test]
    fn loopback_beacon_is_reported_and_unanswered_by_relay() {
        let config = FallbackConfig {
            bind: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            port: BEACON_PORT,
            targets: Some(Vec::new()),
            interval: Duration::from_secs(3600),
        };
        let (fallback, mut events) =
            Fallback::start_with_config([0xaa; 8], 2, 47001, config).unwrap();
        let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        sender
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let peer = Beacon::direct([0xbb; 8], 2, 47002, 0).encode();
        sender.send_to(&peer, fallback.local_addr()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let observed = loop {
            if let Ok(event) = events.try_recv() {
                break event;
            }
            assert!(Instant::now() < deadline, "未收到 loopback 公告事件");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            observed,
            FallbackEvent::Observed {
                prefix: [0xbb; 8],
                protocol_version: 2,
                address: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 47002)),
                bye: false,
            }
        );

        let mut reply = [0_u8; 64];
        let (len, _src) = sender.recv_from(&mut reply).unwrap();
        let reply = Beacon::decode(&reply[..len]).unwrap();
        assert_eq!(reply.prefix, [0xaa; 8]);
        assert!(reply.is_unicast(), "直接公告应收到单播回复");
        assert!(!reply.is_relayed());

        fallback.stop();
    }
}
