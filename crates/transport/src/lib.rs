//! 传输层：QUIC 建连、双向握手、连接仲裁。
//!
//! 规格：`doc/Design.md`「发现与连接」「身份」「传输与执行」，协议：`doc/Protocol.md` 第二、三节。
//!
//! 本 crate 负责：
//! - 双栈端点（同一 UDP 端口既能发起也能接收入站连接）；
//! - TLS 双向认证 + SPKI 固定（见 [`tls`]）；
//! - 控制流上的对称握手（`Hello` / `HelloAck`，设备 ID 必须与证书一致）；
//!   握手后控制流继续用于配对等消息（[`Session::send_message`] / [`Session::recv_message`]）；
//! - TLS exporter 导出（配对短码的输入，[`Session::export_keying_material`]）；
//! - 连接仲裁的纯判定（[`keep_connection`]）。
//!
//! 不负责：发现（`discovery`）、短码派生与限速（`pairing`）、信任判定（`engine` / CLI）。
//! 自动重连由调用方（CLI）用 [`Backoff`] 编排；0-RTT 在 v1 不启用。

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod backoff;
mod file;
pub mod tls;

pub use file::DataStream;

use std::{net::SocketAddr, sync::Arc, time::Duration};

pub use backoff::Backoff;

use localsync_identity::Identity;
use localsync_proto::{
    Capabilities, DeviceId, FRAME_HEADER_BYTES, Hello, HelloAck, MAX_CONTROL_FRAME_BYTES, Msg,
    PROTO_VERSION, PeerName, decode_body, encode_frame, negotiate, verify_agreement,
};
use quinn::{
    Connection, Endpoint, IdleTimeout, RecvStream, SendStream, Side as QuinnSide, TokioRuntime,
    TransportConfig, VarInt,
};
use rustls_pki_types::CertificateDer;

/// UDP 收发缓冲（Windows 默认约 64 KB，会卡吞吐）。
const SOCKET_BUFFER_BYTES: usize = 2 * 1024 * 1024;

/// QUIC 保活间隔。
///
/// GUI 在配对短码核对、预演阅读、冲突逐项选择、严格删除确认期间可能长时间没有业务报文；
/// 没有保活时 quinn 默认 30 s 空闲超时会把连接断掉，用户点确认即报「流写入失败」。
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(5);

/// 空闲上限：有保活后只负责尽快回收真正失联的连接（丢包 / 对端崩溃）。
const MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// 控制流收件箱深度。读任务持续把帧搬进队列，上层可以安全取消
/// `recv_message`（例如宿主在等待命令与消息之间 `select`），不会丢掉半条帧。
///
/// 8 = 预取窗口（4 条 `FileOpen`）+ 对应的 `FileAccept` + 余量：流水线拉取时
/// 控制流上会连续出现多条响应，深度太小会让读任务频繁阻塞在投递上。
const CONTROL_INBOX_DEPTH: usize = 8;

/// 局域网数据面调参。
///
/// `quinn` 的 `TransportConfig::default()` 按 100 ms RTT / 12.5 MB/s 推导：
/// 单流接收窗口 1.25 MiB、MTU 从 1200 爬升、初始 RTT 333 ms。局域网 RTT 通常
/// 1–10 ms，1.25 MiB 窗口只够 40 ms RTT 下的 ~30 MB/s，WiFi 抖动时会更低；
/// MTU 从 1200 爬坡也让每个大文件的前几百 KB 慢一截。
///
/// 只调这四项，其余保持默认，依据是回环基准（`crates/engine/tests/perf_transfer.rs`）：
///
/// - `send_window` 调到 32 MiB 反而比默认 10 MiB 慢约 10%（应用层写入过快，净多
///   做一次排队与拷贝），保持默认；
/// - 拥塞控制保持 Cubic：换 BBR 在回环上慢 15–20%，而 WiFi 上的收益没有本机证据，
///   不凭猜测改默认值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tuning {
    /// 单流接收窗口：4 个满帧（1 MiB）在途，覆盖 RTT ≤ 40 ms 的 100 MB/s。
    pub stream_receive_window: u32,
    /// 连接级接收窗口：留 4 条流的余量（v1 单方向串行，实际只用 1 条）。
    pub receive_window: u32,
    /// 初始 UDP 载荷：等于 MTU 探测上界，局域网无需从 1200 爬坡。
    pub initial_mtu: u16,
    /// 首个 RTT 采样前的估计值：默认 333 ms 会让首包 PTO 过宽、慢启动起步迟。
    pub initial_rtt: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            stream_receive_window: 4 * 1024 * 1024,
            receive_window: 16 * 1024 * 1024,
            initial_mtu: 1452,
            initial_rtt: Duration::from_millis(50),
        }
    }
}

/// 传输层错误。
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("UDP 绑定失败：{0}")]
    Io(#[from] std::io::Error),

    #[error("QUIC/TLS 配置失败：{0}")]
    Config(String),

    #[error("TLS 错误：{0}")]
    Tls(#[from] rustls::Error),

    #[error("发起连接失败：{reason}")]
    Connect { reason: String },

    #[error("连接异常关闭：{reason}")]
    ConnectionLost { reason: String },

    #[error("流写入失败：{reason}")]
    Write { reason: String },

    #[error("流读取失败：{reason}")]
    Read { reason: String },

    /// 对端 reset / stop 了这条流：通常意味着它放弃了本次传输（例如中止本轮后
    /// 清空预取）。不是会话级错误，调用方可以继续服务下一条请求。
    #[error("对端中止了数据流")]
    StreamAborted,

    #[error("协议编解码失败：{0}")]
    Proto(#[from] localsync_proto::ProtoError),

    #[error("身份错误：{0}")]
    Identity(#[from] localsync_identity::IdentityError),

    #[error("对端未提供证书")]
    MissingPeerIdentity,

    #[error("对端设备 ID 与证书不一致：声称 {claimed}，证书 {actual}")]
    DeviceIdMismatch { claimed: String, actual: String },

    #[error("握手消息不符：期望 {expected}，实际 {actual}")]
    UnexpectedMessage {
        expected: &'static str,
        actual: &'static str,
    },

    #[error("对端能力位与本端复算值不一致")]
    CapabilityMismatch,

    #[error("端点已关闭")]
    EndpointClosed,

    #[error("帧过大：{size} 字节 > 上限 {max} 字节")]
    FrameTooLarge { size: usize, max: usize },

    #[error("文件数据帧不完整：需要 {expected} 字节，实际 {actual} 字节")]
    TruncatedFileFrame { expected: usize, actual: usize },

    #[error("数据流已关闭")]
    StreamClosed,

    #[error("会话未握手或控制流已关闭")]
    ControlChannelUnavailable,

    #[error("会话已握手，不能重复建立")]
    AlreadyEstablished,

    #[error("导出 TLS 密钥材料失败")]
    ExportKeyingMaterial,
}

pub type Result<T, E = TransportError> = std::result::Result<T, E>;

impl TransportError {
    fn connect(error: quinn::ConnectError) -> Self {
        Self::Connect {
            reason: error.to_string(),
        }
    }

    fn connection_lost(error: quinn::ConnectionError) -> Self {
        Self::ConnectionLost {
            reason: error.to_string(),
        }
    }

    fn write(error: quinn::WriteError) -> Self {
        Self::Write {
            reason: error.to_string(),
        }
    }

    fn read(error: quinn::ReadExactError) -> Self {
        Self::Read {
            reason: error.to_string(),
        }
    }
}

/// 本端在一条连接上的角色。
///
/// 传输层的自有抽象，不让 `quinn` 的类型渗到 `engine` / `cli`：
/// 将来若增加 TCP + TLS 后备，上层不需要改动。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    /// 本条连接的发起方（QUIC client）。
    Client,
    /// 本条连接的接收方（QUIC server）。
    Server,
}

impl Side {
    fn from_quinn(side: QuinnSide) -> Self {
        match side {
            QuinnSide::Client => Self::Client,
            QuinnSide::Server => Self::Server,
        }
    }
}

/// 对端身份与协商结果（握手完成后可见）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    /// 对端设备 ID（由证书 SPKI 得出，非对端自称）。
    pub peer_device_id: DeviceId,
    /// 对端展示名。
    pub peer_name: PeerName,
    /// 对端公钥（SubjectPublicKeyInfo 字节），用于配对短码派生。
    pub peer_public_key: Vec<u8>,
    /// 双方能力位交集。
    pub capabilities: Capabilities,
    /// 本条连接上本端的 QUIC 角色。
    pub local_side: Side,
}

/// 双栈端点：既监听入站连接，也能主动拨号。
#[derive(Debug)]
pub struct PeerEndpoint {
    endpoint: Endpoint,
    identity: Identity,
    /// 展示名可在运行期修改（本机改名），后续握手使用新值。
    display_name: std::sync::RwLock<PeerName>,
    capabilities: Capabilities,
    transport: Arc<TransportConfig>,
}

impl PeerEndpoint {
    /// 绑定 UDP 端口并同时具备服务端 / 客户端能力。
    ///
    /// `bind_addr` 用 `0.0.0.0:0` 表示任意地址、任意端口（测试与 CLI 均可）。
    pub fn bind(
        identity: Identity,
        display_name: PeerName,
        capabilities: Capabilities,
        bind_addr: SocketAddr,
    ) -> Result<Self> {
        Self::bind_tuned(
            identity,
            display_name,
            capabilities,
            bind_addr,
            MAX_IDLE_TIMEOUT,
            KEEP_ALIVE_INTERVAL,
        )
    }

    /// 绑定端点并指定空闲上限 / 保活间隔（单测用短周期验证保活行为）。
    fn bind_tuned(
        identity: Identity,
        display_name: PeerName,
        capabilities: Capabilities,
        bind_addr: SocketAddr,
        idle_timeout: Duration,
        keep_alive: Duration,
    ) -> Result<Self> {
        let socket = bind_udp(bind_addr)?;
        let transport = transport_config(idle_timeout, keep_alive)?;

        let server_config = tls::server_config(&identity, Arc::clone(&transport))?;
        let endpoint = Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(server_config),
            socket,
            Arc::new(TokioRuntime),
        )?;

        Ok(Self {
            endpoint,
            identity,
            display_name: std::sync::RwLock::new(display_name),
            capabilities,
            transport,
        })
    }

    /// 修改本端展示名；用于握手广播，已建立的连接不受影响。
    pub fn set_display_name(&self, name: PeerName) {
        match self.display_name.write() {
            Ok(mut guard) => *guard = name,
            Err(poisoned) => *poisoned.into_inner() = name,
        }
    }

    /// 当前展示名。
    fn display_name(&self) -> PeerName {
        match self.display_name.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// 本端设备 ID。
    #[must_use]
    pub fn device_id(&self) -> DeviceId {
        self.identity.device_id()
    }

    /// 本端监听地址。
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    /// 主动拨号。`expected_peer` 非空时在 TLS 阶段就固定对端 SPKI。
    ///
    /// 入站连接没有 `expected_peer`（M1 不做信任库），
    /// 调用方应在 [`Session::establish`] 后按信任库复核。
    pub async fn dial(&self, addr: SocketAddr, expected_peer: Option<DeviceId>) -> Result<Session> {
        let client_config =
            tls::client_config(&self.identity, expected_peer, Arc::clone(&self.transport))?;
        let connection = self
            .endpoint
            .connect_with(client_config, addr, tls::SERVER_NAME)
            .map_err(TransportError::connect)?
            .await
            .map_err(TransportError::connection_lost)?;
        Session::from_connection(
            connection,
            self.identity.device_id(),
            self.display_name(),
            self.identity.spki().to_vec(),
            self.capabilities,
        )
    }

    /// 等待一条入站连接。
    pub async fn accept(&self) -> Result<Session> {
        let incoming = self
            .endpoint
            .accept()
            .await
            .ok_or(TransportError::EndpointClosed)?;
        let connection = incoming.await.map_err(TransportError::connection_lost)?;
        Session::from_connection(
            connection,
            self.identity.device_id(),
            self.display_name(),
            self.identity.spki().to_vec(),
            self.capabilities,
        )
    }

    /// 关闭端点并终止所有连接（立即终止，不等对端）。
    pub fn close(&self) {
        self.endpoint.close(quinn::VarInt::from_u32(0), b"bye");
    }
}

/// 一条已建立的 QUIC 连接。
///
/// 控制流的收发保持打开：握手之后还可以继续交换消息（如配对确认）。
/// 发送用一把锁；接收由独立任务搬进收件箱，`recv_message` 可安全取消。
pub struct Session {
    connection: Connection,
    local_device_id: DeviceId,
    local_name: PeerName,
    local_public_key: Vec<u8>,
    capabilities: Capabilities,
    peer_device_id: DeviceId,
    peer_public_key: Vec<u8>,
    send: tokio::sync::Mutex<Option<SendStream>>,
    recv: tokio::sync::Mutex<Option<tokio::sync::mpsc::Receiver<Result<Msg>>>>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("local_device_id", &self.local_device_id)
            .field("peer_device_id", &self.peer_device_id)
            .field("local_side", &self.local_side())
            .finish_non_exhaustive()
    }
}

impl Session {
    fn from_connection(
        connection: Connection,
        local_device_id: DeviceId,
        local_name: PeerName,
        local_public_key: Vec<u8>,
        capabilities: Capabilities,
    ) -> Result<Self> {
        let (peer_device_id, peer_public_key) = peer_public_key(&connection)?;
        Ok(Self {
            connection,
            local_device_id,
            local_name,
            local_public_key,
            capabilities,
            peer_device_id,
            peer_public_key,
            send: tokio::sync::Mutex::new(None),
            recv: tokio::sync::Mutex::new(None),
        })
    }

    /// 对端设备 ID（来自证书 SPKI）。
    #[must_use]
    pub fn peer_device_id(&self) -> DeviceId {
        self.peer_device_id
    }

    /// 本端设备 ID。
    #[must_use]
    pub fn local_device_id(&self) -> DeviceId {
        self.local_device_id
    }

    /// 本端公钥（SubjectPublicKeyInfo 字节），配对短码派生的输入。
    #[must_use]
    pub fn local_public_key(&self) -> &[u8] {
        &self.local_public_key
    }

    /// 对端公钥（来自证书 SPKI），配对短码派生的输入。
    #[must_use]
    pub fn peer_public_key(&self) -> &[u8] {
        &self.peer_public_key
    }

    /// 从 TLS 会话导出密钥材料（RFC 5705）。
    ///
    /// 两端用相同 `label` / `context` / 输出长度调用，得到相同字节。
    pub fn export_keying_material(
        &self,
        label: &[u8],
        context: &[u8],
        out: &mut [u8],
    ) -> Result<()> {
        self.connection
            .export_keying_material(out, label, context)
            .map_err(|_| TransportError::ExportKeyingMaterial)
    }

    /// 在控制流上发送一条消息（握手完成后可用）。
    pub async fn send_message(&self, msg: &Msg) -> Result<()> {
        let frame = encode_frame(msg)?;
        let mut slot = self.send.lock().await;
        let send = slot
            .as_mut()
            .ok_or(TransportError::ControlChannelUnavailable)?;
        send.write_all(&frame).await.map_err(TransportError::write)
    }

    /// 在控制流上接收一条消息（握手完成后可用）。
    ///
    /// 帧由独立读任务搬进收件箱，抹掉 future 不会丢半条帧：上层可以在
    /// 等待本地命令与等待对端消息之间自由 `select`，拿到命令后再开始一次
    /// 阻塞式请求 / 响应交换。
    pub async fn recv_message(&self) -> Result<Msg> {
        let mut slot = self.recv.lock().await;
        let recv = slot
            .as_mut()
            .ok_or(TransportError::ControlChannelUnavailable)?;
        recv.recv()
            .await
            .ok_or(TransportError::ControlChannelUnavailable)?
    }

    /// 本端在这条连接上的角色（发起方 / 接收方）。
    #[must_use]
    pub fn local_side(&self) -> Side {
        Side::from_quinn(self.connection.side())
    }

    /// 对端网络地址。
    #[must_use]
    pub fn remote_address(&self) -> SocketAddr {
        self.connection.remote_address()
    }

    /// 打开一条文件数据流（源端发送文件字节）。
    pub async fn open_data_stream(&self) -> Result<DataStream> {
        let (send, recv) = self
            .connection
            .open_bi()
            .await
            .map_err(TransportError::connection_lost)?;
        Ok(DataStream::new(send, recv))
    }

    /// 接受对端打开的文件数据流（拉取方接收文件字节）。
    pub async fn accept_data_stream(&self) -> Result<DataStream> {
        let (send, recv) = self
            .connection
            .accept_bi()
            .await
            .map_err(TransportError::connection_lost)?;
        Ok(DataStream::new(send, recv))
    }

    /// 等待连接关闭（正常断开、超时或对端主动关闭都返回）。
    ///
    /// 不暴露底层连接对象，避免上层把 `quinn` 类型写进引擎。
    pub async fn wait_closed(&self) {
        let _ = self.connection.closed().await;
    }

    /// 连接关闭的拥有型通知，可移动到独立任务里等待。
    ///
    /// 用拥有型 future 是为了不借用 [`Session`]：引擎把待处理配对请求存进
    /// 宿主状态后，仍需要一个独立的关闭信号来及时清理它。
    pub fn closed(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let connection = self.connection.clone();
        async move {
            let _ = connection.closed().await;
        }
    }

    /// 这条连接是否属于"两端同时发起"时应被丢弃的冗余连接。
    ///
    /// 规则见 [`keep_connection`]。
    #[must_use]
    pub fn is_redundant(&self) -> bool {
        !keep_connection(self.local_device_id, self.peer_device_id, self.local_side())
    }

    /// 在控制流上执行对称握手，返回对端身份与协商结果。
    ///
    /// 双方顺序完全一致：各自先写 `Hello`，再读对端 `Hello`，再写 `HelloAck`，
    /// 最后读对端 `HelloAck`。小帧写入不会填满流控窗口，因此不会互相阻塞。
    pub async fn establish(&self, expected_peer: Option<DeviceId>) -> Result<SessionInfo> {
        if self.send.lock().await.is_some() {
            return Err(TransportError::AlreadyEstablished);
        }
        if let Some(expected) = expected_peer
            && expected != self.peer_device_id
        {
            return Err(TransportError::DeviceIdMismatch {
                claimed: expected.to_hex(),
                actual: self.peer_device_id.to_hex(),
            });
        }

        let (mut send, mut recv) = match Side::from_quinn(self.connection.side()) {
            Side::Client => self.connection.open_bi().await,
            Side::Server => self.connection.accept_bi().await,
        }
        .map_err(TransportError::connection_lost)?;

        let hello = Msg::Hello(Hello {
            protocol_version: PROTO_VERSION,
            capabilities: self.capabilities,
            device_id: self.local_device_id,
            device_name: self.local_name.clone(),
        });
        send.write_all(&encode_frame(&hello)?)
            .await
            .map_err(TransportError::write)?;

        let peer_hello = read_message(&mut recv).await?;
        let peer_hello = match peer_hello {
            Msg::Hello(hello) => hello,
            other => {
                return Err(TransportError::UnexpectedMessage {
                    expected: "Hello",
                    actual: other.kind(),
                });
            }
        };

        if peer_hello.device_id != self.peer_device_id {
            return Err(TransportError::DeviceIdMismatch {
                claimed: peer_hello.device_id.to_hex(),
                actual: self.peer_device_id.to_hex(),
            });
        }

        let agreed = negotiate(
            PROTO_VERSION,
            self.capabilities,
            peer_hello.protocol_version,
            peer_hello.capabilities,
        )?;

        let ack = Msg::HelloAck(HelloAck {
            protocol_version: PROTO_VERSION,
            capabilities: agreed,
            device_id: self.local_device_id,
            device_name: self.local_name.clone(),
        });
        send.write_all(&encode_frame(&ack)?)
            .await
            .map_err(TransportError::write)?;

        let peer_ack = match read_message(&mut recv).await? {
            Msg::HelloAck(ack) => ack,
            other => {
                return Err(TransportError::UnexpectedMessage {
                    expected: "HelloAck",
                    actual: other.kind(),
                });
            }
        };

        verify_agreement(agreed, peer_ack.capabilities)
            .map_err(|_| TransportError::CapabilityMismatch)?;
        if peer_ack.device_id != self.peer_device_id {
            return Err(TransportError::DeviceIdMismatch {
                claimed: peer_ack.device_id.to_hex(),
                actual: self.peer_device_id.to_hex(),
            });
        }

        // 握手完成后控制流保持打开：配对等后续消息继续复用同一条双向流。
        // 接收方向交给独立任务，`recv_message` 只从收件箱取消息。
        let (inbox_tx, inbox_rx) = tokio::sync::mpsc::channel(CONTROL_INBOX_DEPTH);
        tokio::spawn(read_control_messages(recv, inbox_tx));
        *self.send.lock().await = Some(send);
        *self.recv.lock().await = Some(inbox_rx);

        Ok(SessionInfo {
            peer_device_id: self.peer_device_id,
            peer_name: peer_hello.device_name,
            peer_public_key: self.peer_public_key.clone(),
            capabilities: agreed,
            local_side: self.local_side(),
        })
    }

    /// 主动关闭连接。
    pub fn close(&self) {
        self.connection.close(quinn::VarInt::from_u32(0), b"bye");
    }
}

/// 两端同时发起时保留哪一条：设备 ID 较小的一方作为 QUIC client 的那条。
///
/// 对称判定，两端独立计算也必然一致（`doc/Design.md`「发现与连接」）。
#[must_use]
pub fn keep_connection(local: DeviceId, peer: DeviceId, local_side: Side) -> bool {
    let local_should_be_client = local < peer;
    local_should_be_client == (local_side == Side::Client)
}

/// 统一的 QUIC 传输参数：保活避免 GUI 长时间无报文时连接被空闲超时关闭。
fn transport_config(idle_timeout: Duration, keep_alive: Duration) -> Result<Arc<TransportConfig>> {
    let idle = IdleTimeout::try_from(idle_timeout)
        .map_err(|error| TransportError::Config(format!("空闲超时无效：{error}")))?;
    let tuning = Tuning::default();
    let mut config = TransportConfig::default();
    config.max_idle_timeout(Some(idle));
    config.keep_alive_interval(Some(keep_alive));
    config
        .stream_receive_window(VarInt::from_u32(tuning.stream_receive_window))
        .receive_window(VarInt::from_u32(tuning.receive_window))
        .initial_mtu(tuning.initial_mtu)
        .initial_rtt(tuning.initial_rtt);
    Ok(Arc::new(config))
}

/// 建 UDP socket 并显式设置收发缓冲（Windows 默认约 64 KB，会卡吞吐）。
fn bind_udp(bind_addr: SocketAddr) -> Result<std::net::UdpSocket> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(bind_addr),
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    socket.set_nonblocking(true)?;
    // 缓冲设置失败不致命（部分平台有上限），继续用默认值。
    let _ = socket.set_recv_buffer_size(SOCKET_BUFFER_BYTES);
    let _ = socket.set_send_buffer_size(SOCKET_BUFFER_BYTES);
    socket.bind(&bind_addr.into())?;
    Ok(socket.into())
}

fn peer_public_key(connection: &Connection) -> Result<(DeviceId, Vec<u8>)> {
    let identity = connection
        .peer_identity()
        .ok_or(TransportError::MissingPeerIdentity)?;
    let certificates = identity
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| TransportError::MissingPeerIdentity)?;
    let end_entity = certificates
        .first()
        .ok_or(TransportError::MissingPeerIdentity)?;
    let spki = localsync_identity::spki_from_certificate(end_entity.as_ref())?;
    let device_id = localsync_identity::device_id_from_spki(&spki);
    Ok((device_id, spki))
}

/// 持续读取控制流并把消息放进收件箱；收到错误后投递一次再退出。
async fn read_control_messages(
    mut recv: RecvStream,
    inbox: tokio::sync::mpsc::Sender<Result<Msg>>,
) {
    loop {
        // 收件箱关闭（会话被丢弃）时立即退出，不能继续握着接收流把连接留在半开状态。
        let result = tokio::select! {
            () = inbox.closed() => break,
            result = read_message(&mut recv) => result,
        };
        match result {
            Ok(message) => {
                if inbox.send(Ok(message)).await.is_err() {
                    break;
                }
            }
            Err(error) => {
                let _ = inbox.send(Err(error)).await;
                break;
            }
        }
    }
}

async fn read_message(recv: &mut RecvStream) -> Result<Msg> {
    let mut header = [0_u8; FRAME_HEADER_BYTES];
    recv.read_exact(&mut header)
        .await
        .map_err(TransportError::read)?;
    let declared = u32::from_be_bytes(header) as usize;
    if declared > MAX_CONTROL_FRAME_BYTES {
        return Err(TransportError::FrameTooLarge {
            size: declared,
            max: MAX_CONTROL_FRAME_BYTES,
        });
    }

    let mut body = vec![0_u8; declared];
    recv.read_exact(&mut body)
        .await
        .map_err(TransportError::read)?;
    Ok(decode_body(&body)?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use localsync_proto::{Bye, ByeReason};

    fn id(seed: u8) -> DeviceId {
        DeviceId::from_bytes([seed; 32])
    }

    #[test]
    fn smaller_device_id_becomes_client() {
        let small = id(1);
        let large = id(2);

        assert!(keep_connection(small, large, Side::Client));
        assert!(!keep_connection(small, large, Side::Server));
        assert!(!keep_connection(large, small, Side::Client));
        assert!(keep_connection(large, small, Side::Server));
    }

    #[test]
    fn exactly_one_side_of_a_simultaneous_dial_survives() {
        let small = id(1);
        let large = id(2);

        // 情形一：A(小) 发起的那条，A 端是 Client，B 端是 Server。
        let a_keeps = keep_connection(small, large, Side::Client);
        let b_keeps = keep_connection(large, small, Side::Server);
        assert!(a_keeps && b_keeps, "两端必须保留同一条连接");

        // 情形二：B(大) 发起的那条，两端都丢弃。
        assert!(!keep_connection(small, large, Side::Server));
        assert!(!keep_connection(large, small, Side::Client));
    }

    fn tuned_peer(name: &str) -> PeerEndpoint {
        PeerEndpoint::bind_tuned(
            Identity::generate().unwrap(),
            PeerName::new(name).unwrap(),
            Capabilities::NONE,
            "0.0.0.0:0".parse().unwrap(),
            // 远小于实际等待时长：没有 keep-alive 时连接必定超时。
            Duration::from_millis(600),
            Duration::from_millis(100),
        )
        .unwrap()
    }

    fn loopback(endpoint: &PeerEndpoint) -> SocketAddr {
        let local = endpoint.local_addr().unwrap();
        SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            local.port(),
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn keep_alive_keeps_idle_control_stream_usable() {
        let a = tuned_peer("a");
        let b = tuned_peer("b");
        let (a_id, b_id) = (a.device_id(), b.device_id());

        let (dialed, accepted) = tokio::join!(a.dial(loopback(&b), Some(b_id)), b.accept());
        let (a_session, b_session) = (dialed.unwrap(), accepted.unwrap());
        let _ = tokio::join!(
            a_session.establish(Some(b_id)),
            b_session.establish(Some(a_id))
        );

        // 空闲 1.5 s，超过 600 ms 空闲上限；保活应在两端互相触发。
        tokio::time::sleep(Duration::from_millis(1_500)).await;

        a_session
            .send_message(&Msg::Bye(Bye {
                reason: ByeReason::SessionEnd,
            }))
            .await
            .expect("保活期间控制流应保持可写");
        let received = tokio::time::timeout(Duration::from_secs(2), b_session.recv_message())
            .await
            .expect("对端应在保活连接上收到消息")
            .unwrap();
        assert_eq!(received.kind(), "Bye");

        a.close();
        b.close();
    }

    #[test]
    fn tuning_keeps_a_full_frame_pipeline_over_lan_mtu() {
        let tuning = Tuning::default();
        let chunk = u64::try_from(localsync_proto::MAX_FILE_CHUNK_BYTES).unwrap();
        assert!(
            u64::from(tuning.stream_receive_window) >= 4 * chunk,
            "单流窗口至少要容纳 4 个满帧，否则 RTT 一升就断流"
        );
        assert!(
            tuning.receive_window >= tuning.stream_receive_window,
            "连接窗口不得小于单流窗口"
        );
        // 1500 字节链路 MTU − IPv4 头 20 − UDP 头 8，并保持在 quinn 默认探测上界 1452。
        assert_eq!(tuning.initial_mtu, 1452);
        assert!(tuning.initial_rtt < Duration::from_millis(333));
    }

    #[test]
    fn transport_config_applies_the_lan_tuning() {
        let config = transport_config(MAX_IDLE_TIMEOUT, KEEP_ALIVE_INTERVAL).unwrap();
        let rendered = format!("{config:?}");
        let tuning = Tuning::default();
        for expected in [
            format!("stream_receive_window: {}", tuning.stream_receive_window),
            format!("receive_window: {}", tuning.receive_window),
            format!("initial_mtu: {}", tuning.initial_mtu),
        ] {
            assert!(rendered.contains(&expected), "缺少 {expected}：{rendered}");
        }
    }
}
