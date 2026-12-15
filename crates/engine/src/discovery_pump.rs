//! 发现泵：把 mDNS 事件消费与宿主的长操作解耦。
//!
//! `mdns-sd` 的浏览通道容量只有 10，守护线程用阻塞 `send` 投递事件。宿主在
//! 会话、对账、预演、执行与服务对端期间无法轮询发现；积压到 10 条后守护
//! 线程会卡在 `send` 上，缓存不再过期、也不再响应查询，设备在线状态因此
//! 停更，其它设备还会把本机看作离线。这里用一个常驻任务持续抽干事件、
//! 维护对端表，并直接下发 [`HostEvent::Peers`]；宿主只读取对端表解析地址，
//! 不再依赖自己是否空闲。

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use localsync_discovery::{DiscoveredPeer, Discovery, DiscoveryError, DiscoveryEvent};
use tokio::sync::{mpsc, oneshot};

use crate::host::{HostEvent, PeerView};

/// 单次等待发现事件的上限；到期后顺便检查接口变化，避免只在有事件时才重注册。
const DISCOVERY_POLL: Duration = Duration::from_secs(1);

/// 关闭时等待发现任务收尾的上限（含 goodbye 发送）；只用于避免卡死退出。
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// 发现源抽象：生产实现是 [`Discovery`]，测试用可控通道替换。
///
/// `next` 显式返回 `Send` future：发现泵直接 `tokio::spawn`，不能把
/// 非 `Send` 的借用带进任务。
trait DiscoverySource: Send + 'static {
    fn next(
        &mut self,
    ) -> impl std::future::Future<Output = localsync_discovery::Result<DiscoveryEvent>> + Send;
    fn poll_interface_changed(&mut self) -> bool;
    fn reregister(&mut self) -> localsync_discovery::Result<()>;
    fn stop(&mut self);
}

impl DiscoverySource for Discovery {
    fn next(
        &mut self,
    ) -> impl std::future::Future<Output = localsync_discovery::Result<DiscoveryEvent>> + Send {
        Discovery::next(self)
    }

    fn poll_interface_changed(&mut self) -> bool {
        Discovery::poll_interface_changed(self)
    }

    fn reregister(&mut self) -> localsync_discovery::Result<()> {
        Discovery::reregister(self)
    }

    fn stop(&mut self) {
        Discovery::stop(self);
    }
}

/// 运行中的发现泵。对端表与宿主共享；变化通过 `HostEvent::Peers` 下发。
pub(crate) struct DiscoveryPump {
    peers: Arc<Mutex<HashMap<String, DiscoveredPeer>>>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for DiscoveryPump {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscoveryPump")
            .field("peers", &lock_peers(&self.peers).len())
            .finish_non_exhaustive()
    }
}

impl DiscoveryPump {
    /// 启动发现泵；调用方应已发完启动事件，避免 `Peers` 抢在 `Ready` 之前。
    pub(crate) fn start(discovery: Discovery, events: mpsc::UnboundedSender<HostEvent>) -> Self {
        Self::start_with_source(discovery, events)
    }

    fn start_with_source<S: DiscoverySource>(
        source: S,
        events: mpsc::UnboundedSender<HostEvent>,
    ) -> Self {
        // Android 的 Wi-Fi 绑定与多播锁已在 Host 创建 Discovery 前完成；
        // 这里只启动事件泵，停机时与 Host::start 成对释放。
        let peers = Arc::new(Mutex::new(HashMap::new()));
        let (stop, stop_rx) = oneshot::channel();
        let task = tokio::spawn(run(source, events, Arc::clone(&peers), stop_rx));
        Self {
            peers,
            stop: Some(stop),
            task: Some(task),
        }
    }

    /// 按设备 ID 前缀查当前发现地址。
    pub(crate) fn first_addr(&self, prefix: [u8; 8]) -> Option<SocketAddr> {
        lock_peers(&self.peers)
            .values()
            .find(|peer| peer.device_id_prefix == prefix)?
            .addresses
            .first()
            .copied()
    }

    /// 停止发现并等待广告撤销（goodbye）完成；重复调用无副作用。
    pub(crate) async fn shutdown(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, task).await;
        }
        // 与 `Host::start` 的 `begin_discovery` 成对：发现结束就交还多播锁并取消 Wi-Fi 绑定，重复调用无副作用。
        localsync_platform::network::end_discovery();
    }
}

async fn run<S: DiscoverySource>(
    mut source: S,
    events: mpsc::UnboundedSender<HostEvent>,
    peers: Arc<Mutex<HashMap<String, DiscoveredPeer>>>,
    mut stop: oneshot::Receiver<()>,
) {
    let mut published: Vec<PeerView> = Vec::new();
    loop {
        tokio::select! {
            _ = &mut stop => break,
            result = tokio::time::timeout(DISCOVERY_POLL, source.next()) => match result {
                Ok(Ok(event)) => publish(&peers, &events, &mut published, event),
                Ok(Err(error)) => {
                    let closed = matches!(error, DiscoveryError::ChannelClosed);
                    let _ = events.send(HostEvent::Error {
                        detail: error.to_string(),
                    });
                    if closed {
                        break;
                    }
                }
                // 静默期：继续检查接口变化，下一轮再等事件。
                Err(_elapsed) => {}
            },
        }
        if source.poll_interface_changed()
            && let Err(error) = source.reregister()
        {
            let _ = events.send(HostEvent::Error {
                detail: error.to_string(),
            });
        }
    }
    // `stop` 会先发 goodbye 再关闭守护进程，可能阻塞数百毫秒；放到阻塞线程池。
    let _ = tokio::task::spawn_blocking(move || source.stop()).await;
}

/// 更新对端表；只有视图真的变化时才下发 `Peers`，抑制重复解析造成的抖动。
fn publish(
    peers: &Mutex<HashMap<String, DiscoveredPeer>>,
    events: &mpsc::UnboundedSender<HostEvent>,
    published: &mut Vec<PeerView>,
    event: DiscoveryEvent,
) {
    let views = {
        let mut peers = lock_peers(peers);
        match event {
            DiscoveryEvent::Found(peer) => {
                peers.insert(peer.fullname.clone(), peer);
            }
            DiscoveryEvent::Removed { fullname } => {
                peers.remove(&fullname);
            }
        }
        peer_views(&peers)
    };
    if views != *published {
        *published = views.clone();
        let _ = events.send(HostEvent::Peers(views));
    }
}

fn peer_views(peers: &HashMap<String, DiscoveredPeer>) -> Vec<PeerView> {
    let mut views: Vec<PeerView> = peers
        .values()
        .map(|peer| PeerView {
            device_id_prefix: peer.device_id_prefix,
            instance: peer.fullname.clone(),
            host: peer.host.clone(),
            addresses: peer.addresses.clone(),
            protocol_version: peer.protocol_version,
        })
        .collect();
    views.sort_by(|left, right| {
        left.device_id_prefix
            .cmp(&right.device_id_prefix)
            .then_with(|| left.instance.cmp(&right.instance))
    });
    views
}

/// 对端表只做短临界区读写；锁中毒时继续使用内部值，发现线程不应因此 panic。
fn lock_peers(
    peers: &Mutex<HashMap<String, DiscoveredPeer>>,
) -> MutexGuard<'_, HashMap<String, DiscoveredPeer>> {
    match peers.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    struct FakeSource {
        events: mpsc::Receiver<DiscoveryEvent>,
        stopped: Arc<AtomicBool>,
        reregisters: Arc<AtomicUsize>,
        interface_changed: bool,
    }

    impl DiscoverySource for FakeSource {
        fn next(
            &mut self,
        ) -> impl std::future::Future<Output = localsync_discovery::Result<DiscoveryEvent>> + Send
        {
            self.next_event()
        }

        fn poll_interface_changed(&mut self) -> bool {
            std::mem::take(&mut self.interface_changed)
        }

        fn reregister(&mut self) -> localsync_discovery::Result<()> {
            self.reregisters.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn stop(&mut self) {
            self.stopped.store(true, Ordering::SeqCst);
        }
    }

    impl FakeSource {
        async fn next_event(&mut self) -> localsync_discovery::Result<DiscoveryEvent> {
            match self.events.recv().await {
                Some(event) => Ok(event),
                None => Err(DiscoveryError::ChannelClosed),
            }
        }
    }

    struct Harness {
        source_tx: mpsc::Sender<DiscoveryEvent>,
        event_rx: mpsc::UnboundedReceiver<HostEvent>,
        pump: DiscoveryPump,
        stopped: Arc<AtomicBool>,
        reregisters: Arc<AtomicUsize>,
    }

    fn harness(interface_changed: bool) -> Harness {
        let (source_tx, source_rx) = mpsc::channel(4);
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let reregisters = Arc::new(AtomicUsize::new(0));
        let source = FakeSource {
            events: source_rx,
            stopped: Arc::clone(&stopped),
            reregisters: Arc::clone(&reregisters),
            interface_changed,
        };
        Harness {
            source_tx,
            event_rx,
            pump: DiscoveryPump::start_with_source(source, event_tx),
            stopped,
            reregisters,
        }
    }

    fn peer(seed: u8) -> DiscoveredPeer {
        DiscoveredPeer {
            device_id_prefix: [seed; 8],
            fullname: format!("localsync-{seed:02x}._localsync._udp.local."),
            host: format!("localsync-{seed:02x}.local."),
            protocol_version: 2,
            addresses: vec![format!("192.168.1.{seed}:47001").parse().unwrap()],
        }
    }

    async fn next_peers(rx: &mut mpsc::UnboundedReceiver<HostEvent>) -> Vec<PeerView> {
        match rx.recv().await {
            Some(HostEvent::Peers(views)) => views,
            Some(other) => panic!("预期 Peers，收到 {other:?}"),
            None => panic!("事件通道已关闭"),
        }
    }

    #[tokio::test]
    async fn pump_drains_more_events_than_the_mdns_channel_capacity() {
        // 源通道容量 4（生产是 10，更小便于测试）。宿主不读 HostEvent 时，
        // 泵也必须继续抽干，否则 mdns-sd 守护线程会阻塞在 send 上。
        let mut h = harness(false);
        tokio::time::timeout(Duration::from_secs(5), async {
            for seed in 0..32u8 {
                h.source_tx
                    .send(DiscoveryEvent::Found(peer(seed)))
                    .await
                    .unwrap();
            }
        })
        .await
        .expect("发现泵没有抽干源通道");

        let pump = h.pump;
        let mut last = Vec::new();
        while last.len() < 32 {
            last = tokio::time::timeout(Duration::from_secs(5), next_peers(&mut h.event_rx))
                .await
                .unwrap();
        }
        assert_eq!(last.len(), 32);
        assert!(
            pump.first_addr([7; 8])
                .is_some_and(|addr| addr.to_string() == "192.168.1.7:47001")
        );
        pump.shutdown().await;
        assert!(h.stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn repeated_resolution_is_not_republished_and_removal_clears_the_peer() {
        let mut h = harness(false);
        h.source_tx
            .send(DiscoveryEvent::Found(peer(1)))
            .await
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), next_peers(&mut h.event_rx))
            .await
            .unwrap();
        assert_eq!(first.len(), 1);

        // 同一对端重复解析：视图未变，不下发第二次。
        h.source_tx
            .send(DiscoveryEvent::Found(peer(1)))
            .await
            .unwrap();
        h.source_tx
            .send(DiscoveryEvent::Removed {
                fullname: peer(1).fullname,
            })
            .await
            .unwrap();
        let empty = tokio::time::timeout(Duration::from_secs(5), next_peers(&mut h.event_rx))
            .await
            .unwrap();
        assert!(empty.is_empty(), "重复解析不应产生中间 Peers 事件");
        h.pump.shutdown().await;
    }

    #[tokio::test]
    async fn interface_change_reregisters_without_waiting_for_a_new_peer() {
        let mut h = harness(true);
        h.source_tx
            .send(DiscoveryEvent::Found(peer(1)))
            .await
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), next_peers(&mut h.event_rx))
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while h.reregisters.load(Ordering::SeqCst) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "接口变化未触发重注册"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        h.pump.shutdown().await;
    }

    #[tokio::test]
    async fn closed_discovery_channel_stops_the_pump() {
        let mut h = harness(false);
        drop(h.source_tx);
        let event = tokio::time::timeout(Duration::from_secs(5), h.event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(event, HostEvent::Error { .. }));
        h.pump.shutdown().await;
        assert!(h.stopped.load(Ordering::SeqCst), "通道关闭后仍应停止发现");
    }
}
