//! 双引擎进程内夹具：两个真实引擎、两条真实 QUIC 回环端点和一份已接受的映射。
//!
//! 测试只操作本机目录与公开引擎 API；会话、身份、信任库、映射对账和清单交换
//! 都走与生产相同的代码路径。

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use localsync_diff::ConflictChoice;
use localsync_engine::{CancelToken, Engine, PullProgress, PullSummary};
use localsync_identity::Identity;
use localsync_proto::{Bye, ByeReason, Capabilities, DeviceId, MappingId, Msg, PeerName, SyncMode};
use localsync_store::{NewDevice, Store, TrustState};
use localsync_transport::{PeerEndpoint, Session};

use crate::{TempDir, TestClock};

/// 测试默认能力位：覆盖清单流式、跳过、续传与请求流水线。
#[must_use]
pub fn capabilities() -> Capabilities {
    Capabilities::STREAMING_MANIFEST
        .union(Capabilities::MANIFEST_SKIP)
        .union(Capabilities::RESUME_OFFSET)
        .union(Capabilities::PIPELINED_TRANSFER)
}

/// 回环地址：保留端点实际监听的端口。
#[must_use]
pub fn loopback(endpoint: &PeerEndpoint) -> SocketAddr {
    let local = endpoint.local_addr().expect("端点已绑定");
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local.port())
}

/// 内存信任库 + 一个已配对设备。
#[must_use]
pub fn store_with_peer(peer: DeviceId) -> Store {
    let mut store = Store::open_in_memory().expect("内存数据库");
    store
        .upsert_device(&NewDevice {
            device_id: peer,
            public_key: vec![0x5a; 44],
            display_name: "peer".to_owned(),
            trust_state: TrustState::Trusted,
            now_ms: 0,
        })
        .expect("写入信任库");
    store
}

/// 建立一条双向已握手连接，返回（拨号方，接收方）。
pub async fn connect(a: &PeerEndpoint, b: &PeerEndpoint) -> (Arc<Session>, Arc<Session>) {
    let (dialed, accepted) = tokio::join!(a.dial(loopback(b), Some(b.device_id())), b.accept());
    let a_session = dialed.expect("拨号方连接");
    let b_session = accepted.expect("接收方连接");
    let (info_a, info_b) = tokio::join!(
        a_session.establish(Some(b.device_id())),
        b_session.establish(Some(a.device_id()))
    );
    info_a.expect("拨号方握手");
    info_b.expect("接收方握手");
    (Arc::new(a_session), Arc::new(b_session))
}

/// 单个测试端点：引擎、端点、根目录与可注入时钟。
pub struct Peer {
    /// 展示名。
    pub name: String,
    /// 对端设备 ID（创建时固定）。
    pub device_id: DeviceId,
    /// QUIC 端点（含身份）。
    pub endpoint: PeerEndpoint,
    /// 真实扫描引擎。
    pub engine: Engine,
    /// 注入引擎的确定性时钟。
    pub clock: Arc<TestClock>,
    /// 映射根目录。
    pub root: TempDir,
    /// 当前已握手会话。
    pub session: Option<Arc<Session>>,
}

impl std::fmt::Debug for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Peer")
            .field("name", &self.name)
            .field("device_id", &self.device_id)
            .field("root", &self.root.path())
            .finish_non_exhaustive()
    }
}

/// 双引擎夹具。`a` 默认是映射创建端 / 源端，`b` 是接受端 / 目标端。
pub struct DualEngine {
    /// 创建端 / 源端。
    pub a: Peer,
    /// 接受端 / 目标端。
    pub b: Peer,
    /// 已接受的映射（创建前为 `None`）。
    pub mapping: Option<MappingId>,
}

impl std::fmt::Debug for DualEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DualEngine")
            .field("a", &self.a)
            .field("b", &self.b)
            .field("mapping", &self.mapping)
            .finish()
    }
}

impl DualEngine {
    /// 创建两个端点与引擎，不建连、不建映射。
    pub fn new(label: &str) -> Self {
        Self::with_capabilities(label, capabilities())
    }

    /// 同 [`DualEngine::new`]，但显式指定两端声明的能力位。
    ///
    /// 用于验证能力位缺省时的退化路径（例如未协商 `PIPELINED_TRANSFER`）。
    pub fn with_capabilities(label: &str, caps: Capabilities) -> Self {
        // 先建端点拿到设备 ID，再建对端信任库。
        let a_endpoint = bind("a", caps);
        let b_endpoint = bind("b", caps);
        let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
        let a = peer_with_endpoint("a", label, b_id, a_endpoint, caps);
        let b = peer_with_endpoint("b", label, a_id, b_endpoint, caps);
        Self {
            a,
            b,
            mapping: None,
        }
    }

    /// 建连并完成握手；可重复调用（先关闭旧会话）。
    pub async fn connect(&mut self) {
        if self.a.session.is_some() || self.b.session.is_some() {
            self.close_sessions().await;
        }
        let (a_session, b_session) = connect(&self.a.endpoint, &self.b.endpoint).await;
        self.a.session = Some(a_session);
        self.b.session = Some(b_session);
    }

    /// 建立映射：A 创建，B 通过列表对账看到待接受项并接受。
    pub fn create_mapping(&mut self, mode: SyncMode) -> MappingId {
        let record = self
            .a
            .engine
            .create_mapping(self.b.device_id, self.a.root.encoded())
            .expect("A 创建映射");
        let listing = self
            .a
            .engine
            .build_listing(self.b.device_id)
            .expect("A 列表");
        self.b
            .engine
            .apply_listing(self.a.device_id, &listing)
            .expect("B 对账");
        self.b
            .engine
            .accept_mapping(record.mapping_id, self.b.root.encoded(), mode)
            .expect("B 接受映射");
        self.mapping = Some(record.mapping_id);
        record.mapping_id
    }

    /// 已建立的映射。
    #[must_use]
    pub fn mapping(&self) -> MappingId {
        self.mapping.expect("先调用 create_mapping")
    }

    /// 从 A 同步到 B。
    pub async fn sync_a_to_b(&mut self, mode: SyncMode) -> localsync_engine::Result<PullSummary> {
        let mapping = self.mapping();
        run_sync(&mut self.a, &mut self.b, mapping, mode).await
    }

    /// 从 B 同步到 A。
    pub async fn sync_b_to_a(&mut self, mode: SyncMode) -> localsync_engine::Result<PullSummary> {
        let mapping = self.mapping();
        run_sync(&mut self.b, &mut self.a, mapping, mode).await
    }

    /// 从 A 同步到 B，执行期可协作式取消（M7ai）。
    ///
    /// 与 [`Self::sync_a_to_b`] 的差别只在执行入口：先 `prepare_sync`，再带令牌
    /// 调用 `execute_sync_with_cancel`。`on_progress` 在每帧回调里运行，测试可以
    /// 在这里触发 `cancel.cancel()`，验证“停在下一次文件 / 帧边界”；预演阶段的
    /// G3 删除清单按夹具约定一律确认。
    pub async fn sync_a_to_b_cancellable<F>(
        &mut self,
        mode: SyncMode,
        cancel: &CancelToken,
        mut on_progress: F,
    ) -> localsync_engine::Result<PullSummary>
    where
        F: FnMut(&PullProgress),
    {
        let mapping = self.mapping();
        run_sync_cancellable(
            &mut self.a,
            &mut self.b,
            mapping,
            mode,
            cancel,
            &mut on_progress,
        )
        .await
    }

    /// 关闭两侧会话。
    pub async fn close_sessions(&mut self) {
        let a_session = self.a.session.take();
        let b_session = self.b.session.take();
        if let Some(session) = &a_session {
            let _ = session
                .send_message(&Msg::Bye(Bye {
                    reason: ByeReason::SessionEnd,
                }))
                .await;
        }
        if let Some(session) = &b_session {
            let _ = session
                .send_message(&Msg::Bye(Bye {
                    reason: ByeReason::SessionEnd,
                }))
                .await;
        }
        for session in [a_session, b_session].into_iter().flatten() {
            session.close();
        }
    }
}

impl Drop for DualEngine {
    fn drop(&mut self) {
        self.a.endpoint.close();
        self.b.endpoint.close();
    }
}

/// 源端服务 + 目标端 `sync_mapping` 的并发执行器。
///
/// 两端都在同一个测试进程内，用 `select!` 代替 `spawn`，避免把引擎移出夹具。
async fn run_sync(
    server: &mut Peer,
    client: &mut Peer,
    mapping: MappingId,
    mode: SyncMode,
) -> localsync_engine::Result<PullSummary> {
    let server_session = session_of(server)?;
    let client_session = session_of(client)?;

    let serve = server.engine.serve(&server_session);
    tokio::pin!(serve);
    let choices: HashMap<localsync_proto::PathKey, ConflictChoice> = HashMap::new();
    let mut progress = |_update: PullProgress| {};
    let mut confirm = |_preview: &localsync_engine::DeletePreview| true;
    let sync = client.engine.sync_mapping(
        &client_session,
        mapping,
        mode,
        &choices,
        None,
        None,
        &mut confirm,
        &mut progress,
    );
    tokio::pin!(sync);

    let (result, serve_done) = tokio::select! {
        result = &mut sync => (result, false),
        result = &mut serve => (Err(server_ended(result)), true),
    };
    finish_sync(
        &mut server.session,
        &mut client.session,
        &client_session,
        serve,
        serve_done,
    )
    .await;
    result
}

/// 同 [`run_sync`]，但执行走可取消入口（预演与执行分两步，中间不重扫）。
async fn run_sync_cancellable(
    server: &mut Peer,
    client: &mut Peer,
    mapping: MappingId,
    mode: SyncMode,
    cancel: &CancelToken,
    on_progress: &mut dyn FnMut(&PullProgress),
) -> localsync_engine::Result<PullSummary> {
    let server_session = session_of(server)?;
    let client_session = session_of(client)?;

    let serve = server.engine.serve(&server_session);
    tokio::pin!(serve);

    let prepared = tokio::select! {
        result = client.engine.prepare_sync(&client_session, mapping, mode) => result?,
        result = &mut serve => return Err(server_ended(result)),
    };
    // 夹具与 `run_sync` 的 confirm=true 等价：删除清单一律确认。
    let _ = prepared.delete_preview();
    let choices: HashMap<localsync_proto::PathKey, ConflictChoice> = HashMap::new();
    let mut progress = |update: PullProgress| on_progress(&update);
    let sync = client.engine.execute_sync_with_cancel(
        &client_session,
        prepared,
        &choices,
        None,
        None,
        cancel,
        &mut progress,
    );
    tokio::pin!(sync);

    let (result, serve_done) = tokio::select! {
        result = &mut sync => (result, false),
        result = &mut serve => (Err(server_ended(result)), true),
    };
    finish_sync(
        &mut server.session,
        &mut client.session,
        &client_session,
        serve,
        serve_done,
    )
    .await;
    result
}

fn session_of(peer: &Peer) -> localsync_engine::Result<Arc<Session>> {
    peer.session
        .clone()
        .ok_or_else(|| localsync_engine::EngineError::TransferState {
            detail: "夹具尚未建连".to_owned(),
        })
}

/// 服务端在同步完成前退出：把原因回传给测试。
fn server_ended(result: localsync_engine::Result<()>) -> localsync_engine::EngineError {
    match result {
        Ok(()) => localsync_engine::EngineError::TransferState {
            detail: "服务端在同步完成前收到 Bye".to_owned(),
        },
        Err(error) => error,
    }
}

/// 让服务端收到 Bye 并退出，避免遗留循环；已经完成的 future 不能再 poll。
async fn finish_sync(
    server_session: &mut Option<Arc<Session>>,
    client_session_slot: &mut Option<Arc<Session>>,
    client_session: &Session,
    serve: std::pin::Pin<&mut impl std::future::Future<Output = localsync_engine::Result<()>>>,
    serve_done: bool,
) {
    if serve_done {
        // 服务端在协议中途退出时连接状态已不可继续使用；与真实断线一致，丢弃会话。
        if let Some(session) = server_session.take() {
            session.close();
        }
        if let Some(session) = client_session_slot.take() {
            session.close();
        }
        return;
    }
    let _ = client_session
        .send_message(&Msg::Bye(Bye {
            reason: ByeReason::SessionEnd,
        }))
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

fn bind(name: &str, caps: Capabilities) -> PeerEndpoint {
    let identity = Identity::generate().expect("生成身份");
    let display = PeerName::new(name).expect("设备名");
    PeerEndpoint::bind(
        identity,
        display,
        caps,
        "0.0.0.0:0".parse().expect("通配地址"),
    )
    .expect("绑定端点")
}

fn peer_with_endpoint(
    name: &str,
    label: &str,
    other: DeviceId,
    endpoint: PeerEndpoint,
    caps: Capabilities,
) -> Peer {
    let device_id = endpoint.device_id();
    let clock = Arc::new(TestClock::default());
    let mut engine = Engine::with_scanning(
        store_with_peer(other),
        caps.intersection(Capabilities::SUPPORTED),
        localsync_platform::path_style(),
    );
    engine.set_clock(Arc::clone(&clock) as Arc<dyn localsync_engine::Clock>);
    Peer {
        name: name.to_owned(),
        device_id,
        endpoint,
        engine,
        clock,
        root: TempDir::new(&format!("{label}-{name}")),
        session: None,
    }
}
