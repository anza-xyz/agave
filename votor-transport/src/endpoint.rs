//! QUIC datagram endpoint
use {
    crate::{
        CONN_EVENT_CHANNEL_CAP, HANDSHAKE_BURST, HANDSHAKE_GLOBAL_RATE,
        HANDSHAKE_WORKERS_PER_ENDPOINT, MAX_ENDPOINTS, MAX_INFLIGHT_HANDSHAKES, MAX_PEER_LIST_SIZE,
        PeerListReceiver,
        client::OutboundLoop,
        error::Error,
        server::{AcceptLoop, InboundLoop},
        stats::ServerStats,
        transport::{new_client_config, new_server_config},
    },
    bytes::Bytes,
    crossbeam_channel::{Receiver, Sender, bounded},
    log::{error, warn},
    qualifier_attr::qualifiers,
    solana_keypair::{Keypair, Signer},
    solana_net_utils::{SocketAddrSpace, quic_socket::QuicSocket, token_bucket::TokenBucket},
    solana_pubkey::Pubkey,
    solana_tls_utils::NotifyKeyUpdate,
    std::{
        net::SocketAddr,
        sync::{Arc, Mutex, TryLockError},
        time::Duration,
    },
    tokio::{
        runtime::Handle,
        sync::{mpsc, watch},
        task::JoinSet,
        time::{Instant, timeout_at},
    },
    tokio_util::sync::CancellationToken,
};

pub(crate) const ENDPOINT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Envelope used to report incoming packets.
#[derive(Debug)]
pub struct Datagram {
    pub peer_pubkey: Pubkey,
    pub peer_address: SocketAddr,
    pub message: Bytes,
}

/// Outbound message for the endpoint: broadcast to all peers or unicast to one.
#[derive(Debug)]
pub enum EgressMessage {
    /// Send to every connected peer.
    Broadcast(Bytes),
    /// Send to a single peer over its existing connection (if any).
    Unicast { peer: Pubkey, message: Bytes },
}

#[cfg(any(test, feature = "dev-context-only-utils"))]
impl From<Bytes> for EgressMessage {
    fn from(message: Bytes) -> Self {
        Self::Broadcast(message)
    }
}

/// Datagram-only QUIC endpoint.
pub struct QuicDatagramEndpoint {
    cancel: CancellationToken,
    /// Spawned event-loop tasks. We must join these so a panic
    /// that tokio would otherwise swallow is surfaced.
    task_handles: JoinSet<()>,
    /// Identity rotation sender kept here so we control when the channel closes.
    key_updater: Arc<KeyUpdateNotifier>,
    ban_sender: BanSender,
    /// Inbound stats, exposed so integration tests can assert on them.
    #[cfg(any(test, feature = "dev-context-only-utils"))]
    pub server_stats: Arc<ServerStats>,
    #[cfg(any(test, feature = "dev-context-only-utils"))]
    runtime_handle: Handle,
}

impl QuicDatagramEndpoint {
    /// Spawns the inbound and outbound loops on `runtime`.
    ///
    /// `inbound_sockets` back the inbound (we-accept) direction and are
    /// expected to be SO_REUSEPORT bound to the same port to load-balance.
    /// `outbound_socket` backs the outbound (send-only) direction bound to its
    /// own port.
    /// Received datagrams flow into `inbound_datagrams`, per-peer receive rate is
    /// capped by `max_datagrams_per_second_per_peer`.
    /// `peer_list` carries the desired peer set: inbound admits those peers and
    /// closes connections to peers no longer in the set, outbound connects to
    /// peers in it as long as the peer_list enables pushing.
    /// `socket_addr_space` controls which remote addresses may start an inbound
    /// handshake.
    /// `cancel` controls when the endpoint should terminate.
    pub fn spawn(
        runtime: &Handle,
        keypair: &Keypair,
        inbound_sockets: Vec<QuicSocket>,
        outbound_socket: QuicSocket,
        inbound_datagrams: Sender<Datagram>,
        peer_list: PeerListReceiver,
        socket_addr_space: SocketAddrSpace,
        max_datagrams_per_second_per_peer: usize,
        cancel: CancellationToken,
    ) -> Result<(mpsc::Sender<EgressMessage>, Self), Error> {
        assert!(!inbound_sockets.is_empty(), "Must have sockets provided");
        assert!(
            inbound_sockets.len() <= MAX_ENDPOINTS,
            "Number of QUIC endpoints must be at most {MAX_ENDPOINTS}"
        );

        let server_stats = Arc::new(ServerStats::default());
        // Egress channel carries *distinct* messages to be sent, so we can pick the size
        // based on the max allowed per-peer rate. 5 seconds is way more than necessary.
        // Message drops in this channel are not fatal as votor does not require 100%
        // reliable delivery.
        let egress_channel_capacity = max_datagrams_per_second_per_peer.saturating_mul(5);
        let (egress_sender, egress_receiver) = mpsc::channel(egress_channel_capacity);
        let (ban_command_sender, ban_commands) = mpsc::channel(BAN_CHANNEL_CAPACITY);
        let ban_sender = BanSender(ban_command_sender);
        let (key_updater, client_key_updates, server_key_updates) =
            KeyUpdateNotifier::make_with_listeners();
        let key_updater = Arc::new(key_updater);
        let local_pubkey = keypair.pubkey();

        // Queue and rate limits are global budgets that get split across the endpoints,
        // so the config has to know how many there will be.
        let num_endpoints = inbound_sockets.len();
        let server_config =
            new_server_config(keypair, max_datagrams_per_second_per_peer, num_endpoints);
        // Spawn a quinn endpoint for each socket.
        let (inbound_endpoints, mut outbound_endpoint) = {
            // Endpoint::new requires the runtime context.
            let _guard = runtime.enter();
            let inbound_endpoints = inbound_sockets
                .into_iter()
                .map(|socket| {
                    socket
                        .into_endpoint(Some(server_config.clone()))
                        .map_err(Error::Endpoint)
                })
                .collect::<Result<Vec<_>, _>>()?;
            let outbound_endpoint = outbound_socket
                .into_endpoint(None)
                .map_err(Error::Endpoint)?;

            (inbound_endpoints, outbound_endpoint)
        };
        outbound_endpoint.set_default_client_config(new_client_config(
            keypair,
            max_datagrams_per_second_per_peer,
        ));

        let mut task_handles = JoinSet::new();
        let outbound = OutboundLoop::new(
            outbound_endpoint,
            local_pubkey,
            egress_receiver,
            client_key_updates,
            peer_list.clone(),
            cancel.clone(),
            max_datagrams_per_second_per_peer,
        );
        task_handles.spawn_on(outbound.run(), runtime);

        // Inbound event channel allows the accept loops to forward authenticated
        // connections, and per-connection tasks report lifecycle events.
        let (inbound_events_sender, inbound_events_receiver) =
            mpsc::channel(CONN_EVENT_CHANNEL_CAP);
        // To run multiple AcceptLoops per endpoint, we split the global handshake budget
        // evenly across all loops so the aggregate rate is constrained.
        let num_accept_loops = num_endpoints
            .checked_mul(HANDSHAKE_WORKERS_PER_ENDPOINT)
            .expect("HANDSHAKE_WORKERS_PER_ENDPOINT should be small");
        let handshake_burst = HANDSHAKE_BURST
            .checked_div(num_accept_loops as u64)
            .expect("num_accept_loops is nonzero");
        let max_inflight_handshakes = MAX_INFLIGHT_HANDSHAKES
            .checked_div(num_accept_loops)
            .expect("num_accept_loops is nonzero: sockets asserted non-empty, workers const > 0");
        let rate_limiter = TokenBucket::new(
            handshake_burst,
            handshake_burst,
            HANDSHAKE_GLOBAL_RATE as f64 / num_accept_loops as f64,
        );
        for endpoint in &inbound_endpoints {
            for _ in 0..HANDSHAKE_WORKERS_PER_ENDPOINT {
                let accept = AcceptLoop::new(
                    endpoint.clone(),
                    inbound_events_sender.clone(),
                    server_stats.clone(),
                    cancel.clone(),
                    socket_addr_space,
                    rate_limiter.clone(),
                    max_inflight_handshakes,
                );
                task_handles.spawn_on(accept.run(), runtime);
            }
        }
        #[cfg(any(test, feature = "dev-context-only-utils"))]
        let endpoint_server_stats = server_stats.clone();
        let inbound = InboundLoop::new(
            inbound_datagrams,
            ban_commands,
            peer_list.clone(),
            inbound_endpoints,
            inbound_events_sender,
            inbound_events_receiver,
            server_key_updates,
            server_stats,
            cancel.clone(),
            max_datagrams_per_second_per_peer,
        );
        task_handles.spawn_on(inbound.run(), runtime);

        let endpoint = Self {
            cancel,
            task_handles,
            key_updater,
            ban_sender,
            #[cfg(any(test, feature = "dev-context-only-utils"))]
            runtime_handle: runtime.clone(),
            #[cfg(any(test, feature = "dev-context-only-utils"))]
            server_stats: endpoint_server_stats,
        };
        Ok((egress_sender, endpoint))
    }

    pub fn key_updater(&self) -> Arc<KeyUpdateNotifier> {
        self.key_updater.clone()
    }

    /// Obtain a sender for requesting temporary peer bans.
    pub fn ban_sender(&self) -> BanSender {
        self.ban_sender.clone()
    }

    /// Signal all loops to stop without waiting for them. Idempotent.
    /// Callers that must join the egress producer should call this first so
    /// the outbound loop stops before its egress sender is dropped.
    pub fn stop(&self) {
        self.cancel.cancel();
    }

    /// Stops the Endpoint and joins all internal tasks.
    pub async fn join(mut self) {
        self.stop_and_join_tasks().await;
    }

    async fn stop_and_join_tasks(&mut self) {
        self.stop();
        let deadline = Instant::now()
            .checked_add(ENDPOINT_SHUTDOWN_TIMEOUT)
            .expect("We are adding a small const duration");
        loop {
            match timeout_at(deadline, self.task_handles.join_next()).await {
                Ok(Some(join_result)) => {
                    join_result.expect("endpoint task did not exit cleanly");
                }
                Ok(None) => break,
                Err(_elapsed) => {
                    error!("QuicDatagramEndpoint teardown timed out.");
                    debug_assert!(false, "QuicDatagramEndpoint teardown timeout");
                    break;
                }
            }
        }
    }
}

// This exists to ensure we are not allowing tokio to silently swallow panics in tests.
#[cfg(any(test, feature = "dev-context-only-utils"))]
impl Drop for QuicDatagramEndpoint {
    fn drop(&mut self) {
        // join() was called, or we are already panicking
        if self.task_handles.is_empty() || std::thread::panicking() {
            return;
        }
        if Handle::try_current().is_ok() {
            debug_assert!(false, "QuicDatagramEndpoint dropped without calling join()");
            return;
        }
        let handle = self.runtime_handle.clone();
        handle.block_on(self.stop_and_join_tasks());
    }
}

pub struct KeyUpdateNotifier {
    sender: watch::Sender<Keypair>,
    ack_sender: Sender<()>,
    /// Both transport loops acknowledge here. Holding the lock ensures only one
    /// update can be in progress at a time.
    acks: Mutex<Receiver<()>>,
}

impl KeyUpdateNotifier {
    /// Builds the notifier together with the listener for each transport loop.
    /// The only place listeners are made, so we know there can be only 2.
    pub(crate) fn make_with_listeners() -> (Self, KeyUpdateListener, KeyUpdateListener) {
        // The initial value is never observed.
        let (sender, _receiver) = watch::channel(Keypair::new_from_array([0; 32]));
        // The bound is 2 because each loop acknowledges exactly once per update.
        let (ack_sender, acks) = bounded(2);
        let notifier = Self {
            sender,
            ack_sender,
            acks: Mutex::new(acks),
        };
        let client_listener = KeyUpdateListener {
            receiver: notifier.sender.subscribe(),
            ack: notifier.ack_sender.clone(),
        };
        let server_listener = KeyUpdateListener {
            receiver: notifier.sender.subscribe(),
            ack: notifier.ack_sender.clone(),
        };
        (notifier, client_listener, server_listener)
    }
}

impl NotifyKeyUpdate for KeyUpdateNotifier {
    /// Publishes `keypair` to the transport loops and blocks until all have ack'd.
    /// Outbound connections guaranteed to be gone when this returns.
    ///
    /// Rejects the update outright if an update is already in progress.
    fn update_key(&self, keypair: &Keypair) -> Result<(), Box<dyn std::error::Error>> {
        let acks = match self.acks.try_lock() {
            Ok(acks) => acks,
            Err(TryLockError::WouldBlock) => {
                return Err("an identity update is already in progress".into());
            }
            // The validator aborts on panic, so nothing observes a poisoned lock.
            // Never continue here, a stale ack would make the next update return
            // before the transport has adopted it.
            Err(TryLockError::Poisoned(err)) => {
                unreachable!("ack receiver was poisoned while an update was in flight: {err}")
            }
        };
        self.sender
            .send(keypair.insecure_clone())
            .map_err(|_| -> Box<dyn std::error::Error> {
                "quic-datagram endpoint has shut down; identity update rejected".into()
            })?;
        // Adopting takes milliseconds, so wait until we get acks. Channel is sized
        // to exactly match number of listeners at construction.
        for _ in 0..acks
            .capacity()
            .expect("ack channel is bounded to the number of listeners")
        {
            acks.recv()
                .expect("ack channel cannot disconnect while the notifier holds a sender");
        }
        Ok(())
    }
}

/// Bundles key update reception and ACK channels.
/// These should only be constructed by KeyUpdateNotifier.
pub(crate) struct KeyUpdateListener {
    pub(crate) receiver: watch::Receiver<Keypair>,
    pub(crate) ack: Sender<()>,
}

/// Command to temporarily ban a peer.
#[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
#[cfg_attr(not(feature = "dev-context-only-utils"), qualifiers(pub(crate)))]
struct BanCommand {
    pub peer: Pubkey,
    pub duration: Duration,
}

/// Cloneable handle for requesting temporary peer bans on the endpoint.
#[derive(Clone)]
pub struct BanSender(mpsc::Sender<BanCommand>);

/// Ban channel capacity. Sized very generously (bans are rare and small) so the
/// channel never drops a ban request, including the epoch-churn overlap
/// captured by [`MAX_PEER_LIST_SIZE`].
const BAN_CHANNEL_CAPACITY: usize = MAX_PEER_LIST_SIZE * 2;

impl BanSender {
    /// Request that `peer` be banned (which also closes its connections) for
    /// `duration`. Non-blocking: the request is dropped with a warning if the
    /// ban channel is full or was closed.
    pub fn ban(&self, peer: Pubkey, duration: Duration) {
        match self.0.try_send(BanCommand { peer, duration }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!("Ban channel full, dropping ban request for peer={peer}");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                warn!("Ban channel closed: we must be exiting");
            }
        }
    }
}

/// Create a standalone ban channel without an Endpoint.
#[cfg(feature = "dev-context-only-utils")]
pub fn stub_ban_channel_for_tests(capacity: usize) -> (BanSender, mpsc::Receiver<BanCommand>) {
    let (sender, receiver) = mpsc::channel(capacity);
    (BanSender(sender), receiver)
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use {
        super::{BanSender, Datagram, EgressMessage, QuicDatagramEndpoint},
        crate::{
            METRICS_INTERVAL, PeerList, PeerListSender,
            client::{HANDSHAKE_TIMEOUT as CLIENT_HANDSHAKE_TIMEOUT, RECONCILE_INTERVAL},
            stats::ServerStats,
            transport::{KEEP_ALIVE_INTERVAL, MAX_IDLE_TIMEOUT},
        },
        bytes::Bytes,
        crossbeam_channel::{Receiver, bounded},
        solana_keypair::{Keypair, Signer},
        solana_net_utils::{
            SocketAddrSpace,
            quic_socket::QuicSocket,
            sockets::{
                SocketConfiguration, bind_more_with_config, bind_to, bind_to_localhost_unique,
                unique_port_range_for_tests,
            },
            udp_relay::UdpRelay,
        },
        solana_pubkey::Pubkey,
        solana_tls_utils::NotifyKeyUpdate,
        std::{
            collections::HashMap,
            iter::once,
            net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
            sync::{
                Arc,
                atomic::{AtomicBool, AtomicU64, Ordering},
            },
            time::{Duration, Instant},
        },
        tokio::{
            runtime::{Builder, Runtime},
            sync::{mpsc, watch},
        },
        tokio_util::sync::CancellationToken,
    };

    const HIGH_PPS: usize = 1000;

    fn make_runtime_for_tests() -> Runtime {
        Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("tokio multi-thread runtime")
    }

    /// Ingress channel capacity. Mirrors `solana_core`'s `MAX_ALPENGLOW_PACKET_NUM`.
    const INGRESS_CAP: usize = 10_000;

    struct Node {
        endpoint: QuicDatagramEndpoint,
        egress: mpsc::Sender<EgressMessage>,
        ingress_receiver: Receiver<Datagram>,
        addr: SocketAddr,
        keypair: Keypair,
        peer_list_sender: PeerListSender,
        ban_sender: BanSender,
    }

    impl Node {
        fn pubkey(&self) -> Pubkey {
            self.keypair.pubkey()
        }

        /// While `frozen`, the periodic metrics report does not reset server
        /// counters, so test assertions observe cumulative totals across ticks.
        fn freeze_server_stats(&self, frozen: bool) {
            self.endpoint
                .server_stats
                .report_frozen
                .store(frozen, Ordering::Relaxed);
        }

        /// Broadcast `payload` to every peer in this node's peer_list.
        fn send(&self, payload: &Bytes) {
            self.egress
                .try_send(payload.clone().into())
                .expect("This channel must never overflow");
        }

        fn unicast(&self, peer: Pubkey, payload: &Bytes) {
            self.egress
                .try_send(EgressMessage::Unicast {
                    peer,
                    message: payload.clone(),
                })
                .expect("This channel must never overflow");
        }

        fn set_peer_list(&self, map: HashMap<Pubkey, Option<SocketAddr>>) {
            self.set_peer_list_with_push(map, true);
        }

        fn set_peer_list_with_push(
            &self,
            peers: HashMap<Pubkey, Option<SocketAddr>>,
            push_enabled: bool,
        ) {
            self.peer_list_sender
                .send(Arc::new(PeerList {
                    peers,
                    push_enabled,
                }))
                .expect("peer_list receiver alive");
        }

        fn spawn_node(
            rt: &Runtime,
            keypair: Keypair,
            peer_list: HashMap<Pubkey, Option<SocketAddr>>,
            max_pps: usize,
        ) -> Node {
            let server_socket = bind_to_localhost_unique().expect("bind server UDP");
            Node::spawn_node_with_sockets(rt, keypair, peer_list, max_pps, vec![server_socket])
        }

        /// As [`spawn_node`], but the caller supplies the inbound socket(s). Used to
        /// drive the multi-endpoint (SO_REUSEPORT) path where `inbound_sockets.len() > 1`.
        fn spawn_node_with_sockets(
            rt: &Runtime,
            keypair: Keypair,
            peer_list: HashMap<Pubkey, Option<SocketAddr>>,
            max_pps: usize,
            inbound_sockets: Vec<UdpSocket>,
        ) -> Node {
            let cancel = CancellationToken::new();
            let addr = inbound_sockets[0]
                .local_addr()
                .expect("server local addr from first inbound socket");
            let client_socket =
                QuicSocket::Kernel(bind_to_localhost_unique().expect("bind client UDP"));
            // Ingress channel size mirrors prod (`solana_core::tvu`):
            // `MAX_ALPENGLOW_PACKET_NUM`.
            let (ingress_sender, ingress_receiver) = bounded(INGRESS_CAP);
            let (peer_list_sender, peer_list_receiver) = watch::channel(Arc::new(PeerList {
                peers: peer_list,
                push_enabled: true,
            }));
            let (egress, endpoint) = QuicDatagramEndpoint::spawn(
                rt.handle(),
                &keypair,
                inbound_sockets
                    .into_iter()
                    .map(QuicSocket::Kernel)
                    .collect(),
                client_socket,
                ingress_sender,
                peer_list_receiver,
                SocketAddrSpace::Unspecified,
                max_pps,
                cancel,
            )
            .expect("QuicDatagramEndpoint::spawn");
            let ban_sender = endpoint.ban_sender();
            Node {
                endpoint,
                egress,
                ingress_receiver,
                addr,
                keypair,
                peer_list_sender,
                ban_sender,
            }
        }
    }

    /// A one-entry peer_list connecting to `peer` at `addr`.
    fn peer_list_of(peer: Pubkey, addr: SocketAddr) -> HashMap<Pubkey, Option<SocketAddr>> {
        once((peer, Some(addr))).collect()
    }

    /// A one-entry peer_list for `peer` whose address is not yet known.
    fn peer_list_with_unknown_addr(peer: Pubkey) -> HashMap<Pubkey, Option<SocketAddr>> {
        once((peer, None)).collect()
    }

    /// Re-send `payload` until `cond` matches a received datagram or the default
    /// delivery window elapses.
    fn send_until_received<T>(
        sender: &Node,
        payload: &Bytes,
        receiver: &Receiver<Datagram>,
        cond: impl FnMut(&Datagram) -> Option<T>,
    ) -> Result<T, ()> {
        send_until_received_within(sender, payload, receiver, cond, Duration::from_secs(5))
    }

    /// [`send_until_received`] with an explicit delivery window.
    fn send_until_received_within<T>(
        sender: &Node,
        payload: &Bytes,
        receiver: &Receiver<Datagram>,
        cond: impl FnMut(&Datagram) -> Option<T>,
        timeout: Duration,
    ) -> Result<T, ()> {
        retry_until_received(|| sender.send(payload), receiver, cond, timeout)
    }

    /// Call `send` until `cond` matches a received datagram or `timeout` elapses.
    fn retry_until_received<T>(
        mut send: impl FnMut(),
        receiver: &Receiver<Datagram>,
        mut cond: impl FnMut(&Datagram) -> Option<T>,
        timeout: Duration,
    ) -> Result<T, ()> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            send();
            if let Ok(item) = receiver.recv_timeout(Duration::from_millis(100))
                && let Some(t) = cond(&item)
            {
                return Ok(t);
            }
        }
        Err(())
    }

    /// Drain whatever datagrams are currently buffered (including retransmit
    /// duplicates of a just-received probe), returning once the channel has been
    /// idle long enough to conclude the backlog has cleared.
    fn drain_backlog(receiver: &Receiver<Datagram>) {
        while receiver.recv_timeout(Duration::from_millis(300)).is_ok() {}
    }

    /// Assert that, while repeatedly broadcasting `payload`, this specific
    /// payload never reaches `receiver` within the attempt budget. Datagrams
    /// with any other body are ignored.
    fn assert_not_delivered(
        sender: &Node,
        payload: &Bytes,
        receiver: &Receiver<Datagram>,
        attempts: u32,
    ) {
        for _ in 0..attempts {
            sender.send(payload);
            if let Ok(d) = receiver.recv_timeout(Duration::from_millis(150)) {
                assert_ne!(&d.message, payload, "payload must not be delivered");
            }
        }
    }

    /// Keep sending `payload` until deliveries dry up for `quiet` in a row.
    /// Panics if traffic was still arriving when `timeout` elapsed.
    ///
    /// `quiet` must sit well above the delivery latency of a healthy connection
    /// (sub-millisecond on loopback) and below `MAX_IDLE_TIMEOUT`, so that a
    /// gap this long can only mean the sender's connection is gone rather than
    /// merely stalled.
    fn wait_until_delivery_stops(
        sender: &Node,
        payload: &Bytes,
        receiver: &Receiver<Datagram>,
        quiet: Duration,
        timeout: Duration,
    ) {
        let start = Instant::now();
        while start.elapsed() < timeout {
            std::thread::sleep(Duration::from_millis(50));
            sender.send(payload);
            if receiver.recv_timeout(quiet).is_err() {
                return;
            }
        }
        panic!("Connection still live after timeout");
    }

    /// Server-side count of connections that went away, however they ended.
    fn connections_reaped(stats: &ServerStats) -> u64 {
        stats.connection_lost.load(Ordering::Relaxed)
            + stats.connection_failed.load(Ordering::Relaxed)
    }

    /// Wait until the server has torn down at least one more connection than
    /// `before`, panicking if it still holds the dead one after `timeout`.
    /// See [`REAP_TIMEOUT`] for how long that legitimately takes.
    fn wait_for_reap(stats: &ServerStats, before: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while connections_reaped(stats) <= before {
            assert!(
                Instant::now() < deadline,
                "server must reap the blackholed connection instead of holding it open"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Poll `stat` until it reaches at least `target` or `timeout` elapses,
    /// returning the final observed value.
    fn wait_for_stat(stat: &AtomicU64, target: u64, timeout: Duration) -> u64 {
        let start = Instant::now();
        loop {
            let value = stat.load(Ordering::Relaxed);
            if value >= target || start.elapsed() >= timeout {
                return value;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn test_client_keeps_trying() {
        let rt = make_runtime_for_tests();
        let keypair_a = Keypair::new();
        let keypair_b = Keypair::new();
        let pubkey_a = keypair_a.pubkey();
        let pubkey_b = keypair_b.pubkey();
        let node_a = Node::spawn_node(&rt, keypair_a, HashMap::new(), HIGH_PPS);
        let node_b = Node::spawn_node(&rt, keypair_b, HashMap::new(), HIGH_PPS);
        node_a.set_peer_list(peer_list_of(pubkey_b, node_b.addr));

        let from_a = Bytes::from_static(b"from-A");
        send_until_received(&node_a, &from_a, &node_b.ingress_receiver, |d| {
            (d.peer_pubkey == pubkey_a && d.message == from_a).then_some(())
        })
        .expect_err("B should not have received anything");
        // now allow A to connect
        node_b.set_peer_list(peer_list_of(pubkey_a, node_a.addr));
        send_until_received(&node_a, &from_a, &node_b.ingress_receiver, |d| {
            (d.peer_pubkey == pubkey_a && d.message == from_a).then_some(())
        })
        .expect("B never received A's datagram");
    }
    /// Basic exchange: each node lists the other in its peer_list, datagrams flow
    /// in both directions over two independent send-only connections.
    #[test]
    fn test_delivery_flows_both_directions() {
        let rt = make_runtime_for_tests();
        let keypair_a = Keypair::new();
        let keypair_b = Keypair::new();
        let pubkey_a = keypair_a.pubkey();
        let pubkey_b = keypair_b.pubkey();
        let node_a = Node::spawn_node(&rt, keypair_a, HashMap::new(), HIGH_PPS);
        let node_b = Node::spawn_node(&rt, keypair_b, HashMap::new(), HIGH_PPS);
        node_a.set_peer_list(peer_list_of(pubkey_b, node_b.addr));
        node_b.set_peer_list(peer_list_of(pubkey_a, node_a.addr));

        let from_a = Bytes::from_static(b"from-A");
        send_until_received(&node_a, &from_a, &node_b.ingress_receiver, |d| {
            (d.peer_pubkey == pubkey_a && d.message == from_a).then_some(())
        })
        .expect("B never received A's datagram");
        let from_b = Bytes::from_static(b"from-B");
        send_until_received(&node_b, &from_b, &node_a.ingress_receiver, |d| {
            (d.peer_pubkey == pubkey_b && d.message == from_b).then_some(())
        })
        .expect("A never received B's datagram");
    }

    #[test]
    fn test_unicast_reaches_only_target_peer() {
        let rt = make_runtime_for_tests();
        let keypair_a = Keypair::new();
        let keypair_b = Keypair::new();
        let keypair_c = Keypair::new();
        let pubkey_a = keypair_a.pubkey();
        let pubkey_b = keypair_b.pubkey();
        let pubkey_c = keypair_c.pubkey();
        let node_a = Node::spawn_node(&rt, keypair_a, HashMap::new(), HIGH_PPS);
        let node_b = Node::spawn_node(&rt, keypair_b, HashMap::new(), HIGH_PPS);
        let node_c = Node::spawn_node(&rt, keypair_c, HashMap::new(), HIGH_PPS);
        node_b.set_peer_list(peer_list_of(pubkey_a, node_a.addr));
        node_c.set_peer_list(peer_list_of(pubkey_a, node_a.addr));
        node_a.set_peer_list(HashMap::from([
            (pubkey_b, Some(node_b.addr)),
            (pubkey_c, Some(node_c.addr)),
        ]));

        let warmup = Bytes::from_static(b"warmup");
        for receiver in [&node_b.ingress_receiver, &node_c.ingress_receiver] {
            send_until_received(&node_a, &warmup, receiver, |d| {
                (d.peer_pubkey == pubkey_a && d.message == warmup).then_some(())
            })
            .expect("A never connected to a peer");
        }
        drain_backlog(&node_b.ingress_receiver);
        drain_backlog(&node_c.ingress_receiver);

        let unicast = Bytes::from_static(b"unicast-to-B");
        retry_until_received(
            || node_a.unicast(pubkey_b, &unicast),
            &node_b.ingress_receiver,
            |d| (d.peer_pubkey == pubkey_a && d.message == unicast).then_some(()),
            Duration::from_secs(5),
        )
        .expect("B never received the unicast");
        while let Ok(d) = node_c
            .ingress_receiver
            .recv_timeout(Duration::from_millis(300))
        {
            assert_ne!(d.message, unicast, "a unicast to B must not reach C");
        }
    }

    /// A peer in the server's peer_list is admitted; one that is not is rejected
    /// at admission (NOT_ADMITTED) and never reaches ingress.
    #[test]
    fn test_server_admitted_peer_delivers_unadmitted_is_rejected() {
        let rt = make_runtime_for_tests();
        let keypair_a = Keypair::new();
        let pubkey_a = keypair_a.pubkey();
        let server = Node::spawn_node(
            &rt,
            Keypair::new(),
            peer_list_with_unknown_addr(pubkey_a),
            HIGH_PPS,
        );
        // Keep `handshake_rejected_unauthorized` cumulative across report ticks.
        server.freeze_server_stats(true);
        let server_pk = server.pubkey();
        let client_a = Node::spawn_node(
            &rt,
            keypair_a,
            peer_list_of(server_pk, server.addr),
            HIGH_PPS,
        );
        let client_b = Node::spawn_node(
            &rt,
            Keypair::new(),
            peer_list_of(server_pk, server.addr),
            HIGH_PPS,
        );

        let payload_a = Bytes::from_static(b"hello-from-A");
        send_until_received(&client_a, &payload_a, &server.ingress_receiver, |d| {
            (d.peer_pubkey == pubkey_a && d.message == payload_a).then_some(())
        })
        .expect("server never received payload from admitted peer A");
        drain_backlog(&server.ingress_receiver);

        let payload_b = Bytes::from_static(b"hello-from-B");
        assert_not_delivered(&client_b, &payload_b, &server.ingress_receiver, 20);
        assert!(
            server
                .endpoint
                .server_stats
                .handshake_rejected_unauthorized
                .load(Ordering::Relaxed)
                > 0,
            "unadmitted peer B's handshake should have been rejected (unauthorized)"
        );
    }

    #[test]
    fn test_unstaked_client_push_flag_gates_outbound_connections() {
        let rt = make_runtime_for_tests();
        let client_keypair = Keypair::new();
        let client_pubkey = client_keypair.pubkey();
        let server = Node::spawn_node(
            &rt,
            Keypair::new(),
            peer_list_with_unknown_addr(client_pubkey),
            HIGH_PPS,
        );
        let client = Node::spawn_node(&rt, client_keypair, HashMap::new(), HIGH_PPS);
        let peers = peer_list_of(server.pubkey(), server.addr);

        client.set_peer_list_with_push(peers.clone(), false);
        let while_disabled = Bytes::from_static(b"push-disabled");
        assert_not_delivered(&client, &while_disabled, &server.ingress_receiver, 20);

        // Same peer set, pushing enabled: the client now connects.
        client.set_peer_list(peers.clone());
        let while_enabled = Bytes::from_static(b"push-enabled");
        send_until_received(&client, &while_enabled, &server.ingress_receiver, |d| {
            (d.message == while_enabled).then_some(())
        })
        .expect("server never received a datagram once pushing was enabled");
        drain_backlog(&server.ingress_receiver);

        // Disabling it again tears the connection down.
        client.set_peer_list_with_push(peers, false);
        let after_disable = Bytes::from_static(b"push-disabled-again");
        assert_not_delivered(&client, &after_disable, &server.ingress_receiver, 20);
    }

    #[test]
    fn test_unstaked_server_admits_inbound_while_push_disabled() {
        let rt = make_runtime_for_tests();
        let client_keypair = Keypair::new();
        let client_pubkey = client_keypair.pubkey();
        let server = Node::spawn_node(&rt, Keypair::new(), HashMap::new(), HIGH_PPS);
        server.set_peer_list_with_push(peer_list_with_unknown_addr(client_pubkey), false);
        let client = Node::spawn_node(
            &rt,
            client_keypair,
            peer_list_of(server.pubkey(), server.addr),
            HIGH_PPS,
        );

        let payload = Bytes::from_static(b"inbound-while-push-disabled");
        send_until_received(&client, &payload, &server.ingress_receiver, |d| {
            (d.peer_pubkey == client_pubkey && d.message == payload).then_some(())
        })
        .expect("a non-pushing server must still admit its peers' datagrams");
    }

    /// Banning a peer closes its connections and blocks subsequent ones.
    #[test]
    fn test_server_ban_evicts_existing_and_blocks_handshake() {
        let rt = make_runtime_for_tests();
        let client_keypair = Keypair::new();
        let client_pubkey = client_keypair.pubkey();
        let server = Node::spawn_node(
            &rt,
            Keypair::new(),
            peer_list_with_unknown_addr(client_pubkey),
            HIGH_PPS,
        );
        // Keep `connection_closed_banned` cumulative across report ticks.
        server.freeze_server_stats(true);
        let client = Node::spawn_node(
            &rt,
            client_keypair,
            peer_list_of(server.pubkey(), server.addr),
            HIGH_PPS,
        );

        let probe = Bytes::from_static(b"probe");
        send_until_received(&client, &probe, &server.ingress_receiver, |d| {
            (d.message == probe).then_some(())
        })
        .expect("first datagram never arrived");
        // drain all packets from ingress
        drain_backlog(&server.ingress_receiver);

        server
            .ban_sender
            .ban(client.pubkey(), Duration::from_hours(1));

        // The connection was live (the probe was delivered), so the ban must
        // close it. This is the deterministic half of the behavior; poll for it
        // rather than racing a fixed sleep.
        let closed = wait_for_stat(
            &server.endpoint.server_stats.connection_closed_banned,
            1,
            METRICS_INTERVAL * 2,
        );
        assert!(closed >= 1, "ban must close the live connection");

        // And subsequent re-handshakes from the banned peer get nothing through.
        let after_ban = Bytes::from_static(b"after-ban");
        assert_not_delivered(&client, &after_ban, &server.ingress_receiver, 20);
    }

    /// Two client instances sharing one identity each bring up a separate
    /// inbound connection, a third same-identity instance is refused.
    #[test]
    fn test_server_two_inbound_same_identity_coexist_third_refused() {
        let rt = make_runtime_for_tests();
        let shared = Keypair::new();
        let shared_pk = shared.pubkey();
        let server = Node::spawn_node(
            &rt,
            Keypair::new(),
            peer_list_with_unknown_addr(shared_pk),
            HIGH_PPS,
        );
        let server_pk = server.pubkey();
        // Keep `handshake_rejected_overload` cumulative across report ticks.
        server.freeze_server_stats(true);
        let peers = peer_list_of(server_pk, server.addr);
        let client1 = Node::spawn_node(&rt, shared.insecure_clone(), peers.clone(), HIGH_PPS);
        let client2 = Node::spawn_node(&rt, shared.insecure_clone(), peers.clone(), HIGH_PPS);

        let payload1 = Bytes::from_static(b"from-c1");
        send_until_received(&client1, &payload1, &server.ingress_receiver, |d| {
            (d.message == payload1).then_some(())
        })
        .expect("server did not receive c1's probe");
        drain_backlog(&server.ingress_receiver);
        let payload2 = Bytes::from_static(b"from-c2");
        send_until_received(&client2, &payload2, &server.ingress_receiver, |d| {
            (d.message == payload2).then_some(())
        })
        .expect("server did not receive c2's probe (second same-identity inbound)");
        drain_backlog(&server.ingress_receiver);

        let client3 = Node::spawn_node(&rt, shared.insecure_clone(), peers.clone(), HIGH_PPS);
        let blocked = Bytes::from_static(b"from-c3-table-full");
        assert_not_delivered(&client3, &blocked, &server.ingress_receiver, 30);
        assert!(
            server
                .endpoint
                .server_stats
                .handshake_rejected_overload
                .load(Ordering::Relaxed)
                > 0,
            "third same-identity inbound should be refused (TooManyConnections)"
        );
    }

    /// Dropping a peer from peer_list tears down all of its inbound connections.
    #[test]
    fn test_server_peer_list_eviction_closes_live_connections() {
        let rt = make_runtime_for_tests();
        // Two instances of one identity give the server two inbound connections.
        let shared = Keypair::new();
        let shared_pk = shared.pubkey();
        let server = Node::spawn_node(
            &rt,
            Keypair::new(),
            peer_list_with_unknown_addr(shared_pk),
            HIGH_PPS,
        );
        // Keep `connection_closed_not_in_peer_list` cumulative across report ticks.
        server.freeze_server_stats(true);
        let peers = peer_list_of(server.pubkey(), server.addr);
        let client1 = Node::spawn_node(&rt, shared.insecure_clone(), peers.clone(), HIGH_PPS);
        let client2 = Node::spawn_node(&rt, shared.insecure_clone(), peers.clone(), HIGH_PPS);

        let payload1 = Bytes::from_static(b"from-c1");
        send_until_received(&client1, &payload1, &server.ingress_receiver, |d| {
            (d.message == payload1).then_some(())
        })
        .expect("server never received c1's probe");
        drain_backlog(&server.ingress_receiver);
        let payload2 = Bytes::from_static(b"from-c2");
        send_until_received(&client2, &payload2, &server.ingress_receiver, |d| {
            (d.message == payload2).then_some(())
        })
        .expect("server never received c2's probe (second same-identity inbound)");
        drain_backlog(&server.ingress_receiver);

        server.set_peer_list(HashMap::new());
        // Poll for both closes rather than racing a fixed sleep.
        let closed = wait_for_stat(
            &server
                .endpoint
                .server_stats
                .connection_closed_not_in_peer_list,
            2,
            METRICS_INTERVAL * 2,
        );
        assert!(
            closed >= 2,
            "dropping the peer from the peer_list must close all (2) of its connections"
        );

        // Neither instance can deliver after eviction.
        let after = Bytes::from_static(b"after-eviction");
        assert_not_delivered(&client1, &after, &server.ingress_receiver, 20);
        assert_not_delivered(&client2, &after, &server.ingress_receiver, 20);
    }

    /// Peer rate-limit check: a burst above the refill rate is
    /// dropped and the connection survives. A sustained flood that drains
    /// the bucket dry closes the connection.
    #[test]
    fn test_server_rate_limit_drops_then_closes_on_sustained_flood() {
        // pps=20 => shaper bucket = ceil(20*BURST_WINDOW=1s)=20,
        // flood bucket = ceil(20*DOS_WINDOW=60s)=1200, drained by drops only.
        const PPS: usize = 20;
        const BURST: usize = 20;
        let rt = make_runtime_for_tests();
        let client_keypair = Keypair::new();
        let client_pubkey = client_keypair.pubkey();
        let server = Node::spawn_node(
            &rt,
            Keypair::new(),
            peer_list_with_unknown_addr(client_pubkey),
            PPS,
        );
        // Keep `datagram_rate_limited` / `connection_lost` cumulative across report ticks.
        server.freeze_server_stats(true);
        let client = Node::spawn_node(
            &rt,
            client_keypair,
            peer_list_of(server.pubkey(), server.addr),
            PPS,
        );

        let probe = Bytes::from_static(b"probe");
        send_until_received(&client, &probe, &server.ingress_receiver, |d| {
            (d.message == probe).then_some(())
        })
        .expect("first datagram never arrived");
        drain_backlog(&server.ingress_receiver);

        rt.block_on(async {
            for i in 0..(BURST * 4) {
                let payload = Bytes::from(format!("burst-{i:04}").into_bytes());
                let _ = client.egress.send(payload.into()).await;
            }
        });
        std::thread::sleep(Duration::from_secs(1));

        assert!(
            server
                .endpoint
                .server_stats
                .datagram_rate_limited
                .load(Ordering::Relaxed)
                > 0,
            "burst above the allowance should have the packets dropped"
        );

        let mut delivered = 0usize;
        while server
            .ingress_receiver
            .recv_timeout(Duration::from_millis(50))
            .is_ok()
        {
            delivered = delivered.saturating_add(1);
        }
        // BURST passes through immediately; on top of that the bucket keeps
        // refilling at PPS/sec during the send loop and the 1s settle window,
        // so a slow scheduler can let ~PPS more through. +30 is headroom over
        // BURST(=PPS=20) for that refill plus scheduling jitter.
        assert!(
            delivered <= BURST + 30,
            "delivered {delivered} datagrams post-probe, exceeds the allowance {BURST}"
        );

        // Dropped datagrams must not build up debt, so the SAME connection
        // resumes delivery as soon as the shaper refills.
        let resume = Bytes::from_static(b"after-refill");
        send_until_received_within(
            &client,
            &resume,
            &server.ingress_receiver,
            |d| (d.message == resume).then_some(()),
            Duration::from_secs(1),
        )
        .expect("delivery should resume within 1s after the burst ends");

        // A sustained flood that drains the bucket dry closes the connection
        // (connection_lost grows).
        let lost_before = server
            .endpoint
            .server_stats
            .connection_lost
            .load(Ordering::Relaxed);
        let flood = Bytes::from_static(b"flood");
        rt.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                for _ in 0..2000 {
                    let _ = client.egress.send(flood.clone().into()).await;
                }
                if server
                    .endpoint
                    .server_stats
                    .connection_lost
                    .load(Ordering::Relaxed)
                    > lost_before
                {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for rate-limit connection close"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
    }

    /// Changing the client identity closes its outbound connections and
    /// reconnects to all peers.
    #[test]
    fn test_client_identity_rotation_resends_under_new_identity() {
        let rt = make_runtime_for_tests();
        let keypair1 = Keypair::new();
        let pubkey1 = keypair1.pubkey();
        let keypair2 = Keypair::new();
        let pubkey2 = keypair2.pubkey();
        // Server admits both the old and new client identities so the rotated
        // client is still accepted after re-handshaking under K2.
        let server = Node::spawn_node(
            &rt,
            Keypair::new(),
            HashMap::from([(pubkey1, None), (pubkey2, None)]),
            HIGH_PPS,
        );
        let client = Node::spawn_node(
            &rt,
            keypair1,
            peer_list_of(server.pubkey(), server.addr),
            HIGH_PPS,
        );

        let payload1 = Bytes::from_static(b"under-K1");
        send_until_received(&client, &payload1, &server.ingress_receiver, |d| {
            (d.peer_pubkey == pubkey1 && d.message == payload1).then_some(())
        })
        .expect("server never received message attributed to K1");
        drain_backlog(&server.ingress_receiver);

        client
            .endpoint
            .key_updater()
            .update_key(&keypair2)
            .expect("identity rotation accepted");

        let payload2 = Bytes::from_static(b"under-K2");
        send_until_received(&client, &payload2, &server.ingress_receiver, |d| {
            (d.peer_pubkey == pubkey2 && d.message == payload2).then_some(())
        })
        .expect("server never received message attributed to K2 after rotation");
    }

    /// An identity change stops delivery only for as long as the re-handshake
    /// takes. Only an upper bound is asserted: on loopback the outage is
    /// sub-millisecond and often drops nothing, so requiring a loss would be flaky.
    #[test]
    fn test_client_identity_change_delivery_gap_is_bounded() {
        // Under HIGH_PPS, so the peer rate limiter cannot manufacture a gap.
        const SEND_INTERVAL: Duration = Duration::from_millis(5);
        const MAX_RESUME_DELAY: Duration = Duration::from_secs(2);
        // Longer than the bound, so the assert fails rather than the loop timing out.
        const WAIT_LIMIT: Duration = Duration::from_secs(5);

        let rt = make_runtime_for_tests();
        let keypair1 = Keypair::new();
        let pubkey1 = keypair1.pubkey();
        let keypair2 = Keypair::new();
        let pubkey2 = keypair2.pubkey();
        let server = Node::spawn_node(
            &rt,
            Keypair::new(),
            HashMap::from([(pubkey1, None), (pubkey2, None)]),
            HIGH_PPS,
        );
        let client = Node::spawn_node(
            &rt,
            keypair1,
            peer_list_of(server.pubkey(), server.addr),
            HIGH_PPS,
        );

        let probe = Bytes::from_static(b"probe");
        send_until_received(&client, &probe, &server.ingress_receiver, |d| {
            (d.message == probe).then_some(())
        })
        .expect("server never received the pre-change probe");
        drain_backlog(&server.ingress_receiver);

        let stop = Arc::new(AtomicBool::new(false));
        let sender_stop = stop.clone();
        let egress = client.egress.clone();
        let sender = std::thread::spawn(move || {
            let mut seq = 0u32;
            while !sender_stop.load(Ordering::Relaxed) {
                let _ = egress.try_send(Bytes::from(seq.to_be_bytes().to_vec()).into());
                seq = seq.wrapping_add(1);
                std::thread::sleep(SEND_INTERVAL);
            }
        });

        client
            .endpoint
            .key_updater()
            .update_key(&keypair2)
            .expect("identity change accepted");
        let changed_at = Instant::now();

        // Attribution to the new identity is what proves the re-handshake completed.
        let mut resumed = None;
        while changed_at.elapsed() < WAIT_LIMIT {
            match server.ingress_receiver.recv_timeout(SEND_INTERVAL * 4) {
                Ok(d) if d.peer_pubkey == pubkey2 && d.message.len() == 4 => {
                    resumed = Some(Instant::now());
                    break;
                }
                Ok(_) => continue,
                Err(_) => continue,
            }
        }
        stop.store(true, Ordering::Relaxed);
        sender.join().expect("sender thread panicked");

        let resumed = resumed.unwrap_or_else(|| {
            panic!("delivery never resumed under the new identity within {WAIT_LIMIT:?}")
        });
        let gap = resumed.saturating_duration_since(changed_at);
        assert!(
            gap < MAX_RESUME_DELAY,
            "delivery resumed {gap:?} after the change, over the {MAX_RESUME_DELAY:?} bound"
        );
    }

    /// Changing the server identity closes every inbound connection that was
    /// accepted under the old identity (close code IDENTITY_CHANGED).
    #[test]
    fn test_server_identity_rotation_evicts_inbound() {
        let rt = make_runtime_for_tests();
        let client_keypair = Keypair::new();
        let client_pubkey = client_keypair.pubkey();
        let server = Node::spawn_node(
            &rt,
            Keypair::new(),
            peer_list_with_unknown_addr(client_pubkey),
            HIGH_PPS,
        );
        // Keep `connection_closed_identity_changed` cumulative across report ticks.
        server.freeze_server_stats(true);
        let server_pubkey1 = server.pubkey();
        let client = Node::spawn_node(
            &rt,
            client_keypair,
            peer_list_of(server_pubkey1, server.addr),
            HIGH_PPS,
        );

        let payload1 = Bytes::from_static(b"under-server-id-1");
        send_until_received(&client, &payload1, &server.ingress_receiver, |d| {
            (d.message == payload1).then_some(())
        })
        .expect("server never received datagram under original identity");
        drain_backlog(&server.ingress_receiver);

        let server_keypair2 = Keypair::new();
        let server_pubkey2 = server_keypair2.pubkey();
        server
            .endpoint
            .key_updater()
            .update_key(&server_keypair2)
            .expect("server identity rotation must be accepted");
        // update_key returns only once the rotation has been applied.
        assert!(
            server
                .endpoint
                .server_stats
                .connection_closed_identity_changed
                .load(Ordering::Relaxed)
                > 0,
            "server identity rotation must evict the inbound table"
        );

        // Datagrams to the OLD pubkey no longer arrive.
        let stale = Bytes::from_static(b"to-old-server-id");
        assert_not_delivered(&client, &stale, &server.ingress_receiver, 20);

        // The new identity is reachable at the same address once the client
        // peer_list is updated to it.
        client.set_peer_list(peer_list_of(server_pubkey2, server.addr));
        let payload2 = Bytes::from_static(b"under-server-id-2");
        send_until_received(&client, &payload2, &server.ingress_receiver, |d| {
            (d.message == payload2).then_some(())
        })
        .expect("server never received datagram under new identity");
    }

    /// Each id change waits for its own application, so back-to-back updates succeed.
    #[test]
    fn test_back_to_back_identity_updates() {
        let rt = make_runtime_for_tests();
        let client_keypair = Keypair::new();
        let client_pubkey = client_keypair.pubkey();
        let server = Node::spawn_node(
            &rt,
            Keypair::new(),
            peer_list_with_unknown_addr(client_pubkey),
            HIGH_PPS,
        );
        let client = Node::spawn_node(
            &rt,
            client_keypair,
            peer_list_of(server.pubkey(), server.addr),
            HIGH_PPS,
        );

        let payload = Bytes::from_static(b"pre-rotation");
        send_until_received(&client, &payload, &server.ingress_receiver, |d| {
            (d.message == payload).then_some(())
        })
        .expect("server never received datagram under original identity");

        for _ in 0..3 {
            server
                .endpoint
                .key_updater()
                .update_key(&Keypair::new())
                .expect("every rotation must be applied");
        }
    }

    /// When a peer's address changes in the peer_list, the outbound
    /// loop closes the stale connection and connects to the new address.
    #[test]
    fn test_client_addr_change_reconnects_to_new_addr() {
        let rt = make_runtime_for_tests();
        let server_keypair = Keypair::new();
        let server_pubkey = server_keypair.pubkey();
        let client_keypair = Keypair::new();
        let client_pubkey = client_keypair.pubkey();
        let server1 = Node::spawn_node(
            &rt,
            server_keypair.insecure_clone(),
            peer_list_with_unknown_addr(client_pubkey),
            HIGH_PPS,
        );
        let client = Node::spawn_node(
            &rt,
            client_keypair,
            peer_list_of(server_pubkey, server1.addr),
            HIGH_PPS,
        );

        let probe = Bytes::from_static(b"p1");
        send_until_received(&client, &probe, &server1.ingress_receiver, |d| {
            (d.message == probe).then_some(())
        })
        .expect("server1 did not receive probe");
        drain_backlog(&server1.ingress_receiver);

        // Server takes the same identity at a new address (gossip publishes a move).
        let server2 = Node::spawn_node(
            &rt,
            server_keypair.insecure_clone(),
            peer_list_with_unknown_addr(client_pubkey),
            HIGH_PPS,
        );
        client.set_peer_list(peer_list_of(server_pubkey, server2.addr));

        let probe2 = Bytes::from_static(b"p2");
        send_until_received(&client, &probe2, &server2.ingress_receiver, |d| {
            (d.message == probe2).then_some(())
        })
        .expect("server2 did not receive probe2");

        // The stale connection to server1 must be closed,
        // server1 must not see post-move data.
        let stray = server1
            .ingress_receiver
            .recv_timeout(Duration::from_millis(800));
        assert!(stray.is_err(), "Server1 must not see datagrams anymore!");
    }

    #[test]
    fn test_client_connections_excludes_self() {
        let rt = make_runtime_for_tests();
        let keypair = Keypair::new();
        let self_pubkey = keypair.pubkey();
        let node = Node::spawn_node(&rt, keypair, HashMap::new(), HIGH_PPS);
        // A report tick would reset the counters asserted to be zero below,
        // hiding a self-connection that did happen.
        node.freeze_server_stats(true);
        // Our own identity, mapped to our own inbound address.
        node.set_peer_list(peer_list_of(self_pubkey, node.addr));

        // Nothing loops back...
        let payload = Bytes::from_static(b"to-self");
        assert_not_delivered(&node, &payload, &node.ingress_receiver, 20);
        // ...and the inbound side never even saw a handshake: a self-connection would
        // have reached our own accept loop. With the connection skipped, every server
        // counter stays at zero.
        let stats = &node.endpoint.server_stats;
        assert_eq!(
            stats.handshakes_started.load(Ordering::Relaxed),
            0,
            "self-exclusion must skip the connection, no inbound handshake should start"
        );
        assert_eq!(
            stats.datagrams_received.load(Ordering::Relaxed),
            0,
            "no datagram should loop back to self"
        );
    }

    /// Background GC: after an inbound connection closes, the peer entry lingers as
    /// a tombstone (the per-peer rate limiter is retained in case the peer reconnects
    /// quickly). Once that limiter refills, the inbound loop must reclaim the entry.
    #[test]
    fn test_server_reclaims_departed_peer_entries() {
        let rt = make_runtime_for_tests();
        let client_keypair = Keypair::new();
        let client_pubkey = client_keypair.pubkey();
        let server = Node::spawn_node(
            &rt,
            Keypair::new(),
            peer_list_with_unknown_addr(client_pubkey),
            HIGH_PPS,
        );
        let client = Node::spawn_node(
            &rt,
            client_keypair,
            peer_list_of(server.pubkey(), server.addr),
            HIGH_PPS,
        );
        // Keep `connection_lost` cumulative until it has been observed.
        server.freeze_server_stats(true);
        let stats = &server.endpoint.server_stats;

        // Establish the connection: the server now holds one inbound peer entry.
        let probe = Bytes::from_static(b"probe");
        send_until_received(&client, &probe, &server.ingress_receiver, |d| {
            (d.peer_pubkey == client_pubkey && d.message == probe).then_some(())
        })
        .expect("server never received the probe");
        assert!(
            stats.peak_unique_peers.load(Ordering::Relaxed) >= 1,
            "the admitted connection must register a unique peer"
        );

        // Close from the client side by dropping the server from its peer_list. The
        // server observes the close (connection_lost) and should close the connection,
        // leaving an empty tombstone entry behind.
        client.set_peer_list(HashMap::new());
        let lost = wait_for_stat(&stats.connection_lost, 1, MAX_IDLE_TIMEOUT * 2);
        assert_eq!(lost, 1, "server must observe the client-initiated close");
        // The reclaim below is observed through the report tick re-baselining
        // `peak_unique_peers`, so reporting has to run again.
        server.freeze_server_stats(false);

        // The background maintenance tick must reclaim the entry once
        // its rate limiter has refilled. peak_unique_peers returns to zero after
        // that reclaim runs.
        let start = Instant::now();

        while stats.peak_unique_peers.load(Ordering::Relaxed) != 0
            && start.elapsed() < METRICS_INTERVAL * 2
        {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(
            stats.peak_unique_peers.load(Ordering::Relaxed),
            0,
            "background maintenance must reclaim the closed peer's entry"
        );
    }

    /// A server with SO_REUSEPORT inbound sockets must accept packets from all of them.
    /// On platforms without SO_REUSEPORT, `bind_more_with_config` yields one socket
    /// and this degrades to a delivery check, but should still pass.
    #[test]
    fn test_server_socket_reuseport_delivers() {
        const NUM_SIBLINGS: usize = 3;
        const NUM_CLIENTS: usize = 6;
        let rt = make_runtime_for_tests();

        let first = bind_to_localhost_unique().expect("bind first inbound socket");
        let inbound_sockets =
            bind_more_with_config(first, NUM_SIBLINGS, SocketConfiguration::default())
                .expect("bind additional reuseport inbound sockets");
        // The kernel hashes each connection's 4-tuple to a socket, but we do not
        // know which one. So we spawn many connections to make sure we cover
        // multiple Endpoints with high probability.
        let client_keypairs: Vec<Keypair> = (0..NUM_CLIENTS).map(|_| Keypair::new()).collect();
        let server_peer_list = client_keypairs
            .iter()
            .map(|kp| (kp.pubkey(), None))
            .collect();
        let server = Node::spawn_node_with_sockets(
            &rt,
            Keypair::new(),
            server_peer_list,
            HIGH_PPS,
            inbound_sockets,
        );
        let server_pubkey = server.pubkey();
        // Own the client Node instances so they do not get dropped.
        let clients: Vec<Node> = client_keypairs
            .into_iter()
            .map(|kp| Node::spawn_node(&rt, kp, peer_list_of(server_pubkey, server.addr), HIGH_PPS))
            .collect();

        // Every client must get a datagram through.
        for (i, client) in clients.iter().enumerate() {
            let client_pubkey = client.pubkey();
            let probe = Bytes::from(format!("reuseport-probe-{i}").into_bytes());
            send_until_received(client, &probe, &server.ingress_receiver, |d| {
                (d.peer_pubkey == client_pubkey && d.message == probe).then_some(())
            })
            .expect("server never received a datagram from one of the clients");
            // Clear this client's retransmits before checking the next one.
            drain_backlog(&server.ingress_receiver);
        }
    }

    /// A live outbound connection whose server disappears must be detected as dead
    /// and reconnected once the server is back.
    #[test]
    fn test_client_reconnects_after_server_restart() {
        let rt = make_runtime_for_tests();
        let server_keypair = Keypair::new();
        let server_pubkey = server_keypair.pubkey();
        let client_keypair = Keypair::new();
        let client_pubkey = client_keypair.pubkey();

        let localhost = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let server_port = unique_port_range_for_tests(1).start;
        let server_addr = SocketAddr::new(localhost, server_port);
        let server_socket = bind_to(localhost, server_port).expect("bind server to reserved port");

        let server = Node::spawn_node_with_sockets(
            &rt,
            server_keypair.insecure_clone(),
            peer_list_with_unknown_addr(client_pubkey),
            HIGH_PPS,
            vec![server_socket],
        );
        let client = Node::spawn_node(
            &rt,
            client_keypair,
            peer_list_of(server_pubkey, server_addr),
            HIGH_PPS,
        );

        let probe = Bytes::from_static(b"before-restart");
        send_until_received(&client, &probe, &server.ingress_receiver, |d| {
            (d.peer_pubkey == client_pubkey && d.message == probe).then_some(())
        })
        .expect("server never received the pre-restart probe");

        // Kill the server and stay silent: with nothing being sent, the client
        // cannot notice the death via a failed `send_datagram`, so the dead
        // connection is reclaimed by reconcile once the idle timeout fires.
        drop(server);
        std::thread::sleep(MAX_IDLE_TIMEOUT + Duration::from_secs(2));

        // Restart on the same port under the same identity.
        let server_socket = bind_to(localhost, server_port).expect("bind server to reserved port");
        let server = Node::spawn_node_with_sockets(
            &rt,
            server_keypair,
            peer_list_with_unknown_addr(client_pubkey),
            HIGH_PPS,
            vec![server_socket],
        );

        let after = Bytes::from_static(b"after-restart");
        send_until_received(&client, &after, &server.ingress_receiver, |d| {
            (d.peer_pubkey == client_pubkey && d.message == after).then_some(())
        })
        .expect("client did not reconnect and resume delivery after server restart");
    }

    /// Worst-case time from reopening a blackholed direction to a datagram going across:
    ///
    /// - `MAX_IDLE_TIMEOUT`: the client may still believe the connection is up at
    ///   the moment we reopen. Both peers run `KEEP_ALIVE_INTERVAL`, so while only
    ///   the send path is broken the server's keep-alives keep resetting the
    ///   client's idle timer until the server itself times out; only then does the
    ///   client's own timer start running out.
    /// - `CLIENT_HANDSHAKE_TIMEOUT`: a doomed attempt spawned just before we
    ///   reopened holds the peer in `Connecting`.
    /// - `RECONCILE_INTERVAL`: until the tick that spawns the next attempt.
    /// - `CLIENT_HANDSHAKE_TIMEOUT` again: the attempt that has to succeed.
    ///
    /// Delivery itself then takes one send cycle, which the poll loop covers.
    const RECONNECT_TIMEOUT: Duration = MAX_IDLE_TIMEOUT
        .saturating_add(CLIENT_HANDSHAKE_TIMEOUT.saturating_mul(2))
        .saturating_add(RECONCILE_INTERVAL);

    /// Worst-case time for the server to tear down a connection whose peer went
    /// silent, measured from the last packet the server received:
    ///
    /// - `MAX_IDLE_TIMEOUT`: the server's idle timer.
    /// - `KEEP_ALIVE_INTERVAL`: sending an ack-eliciting keep-alive while none is
    ///   outstanding restarts the idle timer once more.
    ///
    /// Doubled, because this budget is only ever spent when the test is about
    /// to fail anyway.
    const REAP_TIMEOUT: Duration = MAX_IDLE_TIMEOUT
        .saturating_add(KEEP_ALIVE_INTERVAL)
        .saturating_mul(2);

    /// Matches a datagram carrying exactly `payload` from `peer`.
    fn datagram_from(peer: Pubkey, payload: Bytes) -> impl FnMut(&Datagram) -> Option<()> {
        move |d: &Datagram| (d.peer_pubkey == peer && d.message == payload).then_some(())
    }

    /// A client and a server that can only reach each other through a relay,
    /// either direction of which can be blackholed independently.
    struct BlackholedPair {
        client: Node,
        server: Node,
        blackhole: UdpRelay,
        _rt: Runtime,
    }

    impl BlackholedPair {
        /// Spawn the pair and establish the baseline: a single connection through
        /// the relay, over which datagrams demonstrably arrive.
        fn spawn() -> BlackholedPair {
            let rt = make_runtime_for_tests();
            let client_keypair = Keypair::new();
            let client_pubkey = client_keypair.pubkey();
            let server = Node::spawn_node(
                &rt,
                Keypair::new(),
                peer_list_with_unknown_addr(client_pubkey),
                HIGH_PPS,
            );
            // Counters must stay cumulative: these tests outlive several
            // reporting ticks.
            server.freeze_server_stats(true);

            // The client can only reach the server through the relay. Delivery is
            // asserted on peer_pubkey, never on peer_address: from the server's
            // side every packet now originates at the relay's back socket.
            let blackhole = UdpRelay::spawn(server.addr);
            let client = Node::spawn_node(
                &rt,
                client_keypair,
                peer_list_of(server.pubkey(), blackhole.client_facing_address()),
                HIGH_PPS,
            );

            let probe = Bytes::from_static(b"pre-blackhole");
            send_until_received(
                &client,
                &probe,
                &server.ingress_receiver,
                datagram_from(client_pubkey, probe.clone()),
            )
            .expect("server never received the pre-blackhole probe");
            assert_eq!(
                server
                    .endpoint
                    .server_stats
                    .handshakes_completed
                    .load(Ordering::Relaxed),
                1,
                "baseline must be a single established connection"
            );
            drain_backlog(&server.ingress_receiver);

            BlackholedPair {
                client,
                blackhole,
                server,
                _rt: rt,
            }
        }

        fn stats(&self) -> &ServerStats {
            &self.server.endpoint.server_stats
        }

        /// Assert that `payload` cannot reach the server while the path is broken,
        /// and that the relay is what caused it.
        /// `dropped` chooses the metric to probe to confirm drop source.
        fn assert_silenced(&self, payload: &Bytes, dropped: fn(&UdpRelay) -> u64) {
            let dropped_before = dropped(&self.blackhole);
            assert_not_delivered(&self.client, payload, &self.server.ingress_receiver, 10);
            assert!(
                dropped(&self.blackhole) > dropped_before,
                "the relay, not a client that stopped sending, must be what silenced the path"
            );
        }

        /// Broadcast `payload` until the server receives it.
        fn expect_recovery(&self, payload: Bytes, context: &str) {
            send_until_received_within(
                &self.client,
                &payload,
                &self.server.ingress_receiver,
                datagram_from(self.client.pubkey(), payload.clone()),
                RECONNECT_TIMEOUT,
            )
            .unwrap_or_else(|_| panic!("client must rebuild the connection: {context}"));
        }

        /// Recovery must have gone through a fresh handshake, and the server must
        /// have treated it as the same peer coming back rather than a new one.
        fn assert_reconnected(&self) {
            assert!(
                self.stats().handshakes_completed.load(Ordering::Relaxed) >= 2,
                "recovery must go through a fresh handshake, not a surviving connection"
            );
            assert_eq!(
                self.stats()
                    .handshake_rejected_overload
                    .load(Ordering::Relaxed),
                0,
                "reconnecting after a blackhole must not be refused for lack of slots"
            );
            assert_eq!(
                self.stats().peak_unique_peers.load(Ordering::Relaxed),
                1,
                "every reconnect must land on the same peer entry"
            );
        }
    }

    /// Only server->client is lost: datagrams still reach the server and
    /// `send_datagram` still returns Ok, so nothing but the idle timeout can tell
    /// the client that its connection is sending to nowhere.
    #[test]
    fn test_client_recovers_from_return_path_blackhole() {
        let pair = BlackholedPair::spawn();
        let reaped_before = connections_reaped(pair.stats());

        pair.blackhole.set_drop_towards_client(true);
        let payload = Bytes::from_static(b"return-path-blackhole");
        // The client only learns of the break when its idle timer expires, so
        // silence must appear within MAX_IDLE_TIMEOUT plus the quiet window, and
        // the budget leaves room for a slow CI machine on top of that.
        wait_until_delivery_stops(
            &pair.client,
            &payload,
            &pair.server.ingress_receiver,
            Duration::from_secs(2),
            MAX_IDLE_TIMEOUT * 3,
        );
        // Handshake replies travel the blackholed direction, so reconnects keep
        // failing and the relay keeps dropping the server's side of them.
        pair.assert_silenced(&payload, UdpRelay::dropped_towards_client);
        wait_for_reap(pair.stats(), reaped_before, REAP_TIMEOUT);

        pair.blackhole.set_drop_towards_client(false);
        pair.expect_recovery(
            Bytes::from_static(b"after-return-path"),
            "the return path is restored",
        );
        pair.assert_reconnected();
    }

    /// Both directions lose all packets: nothing arrives from the first packet onwards.
    #[test]
    fn test_client_recovers_from_symmetric_blackhole() {
        let pair = BlackholedPair::spawn();
        let reaped_before = connections_reaped(pair.stats());

        pair.blackhole.set_drop_towards_server(true);
        pair.blackhole.set_drop_towards_client(true);
        pair.assert_silenced(
            &Bytes::from_static(b"symmetric-blackhole"),
            UdpRelay::dropped_towards_server,
        );
        wait_for_reap(pair.stats(), reaped_before, REAP_TIMEOUT);

        pair.blackhole.set_drop_towards_server(false);
        pair.blackhole.set_drop_towards_client(false);
        pair.expect_recovery(
            Bytes::from_static(b"after-symmetric"),
            "the path is restored",
        );
        pair.assert_reconnected();
    }

    /// Client->server packets are lost: the return path stays intact, so the client
    /// keeps hearing from the server while everything it sends vanishes, its
    /// reconnect attempts included, since the handshake's Initial packets travel
    /// the broken direction.
    #[test]
    fn test_client_recovers_from_send_path_blackhole() {
        let pair = BlackholedPair::spawn();
        let reaped_before = connections_reaped(pair.stats());

        pair.blackhole.set_drop_towards_server(true);
        pair.assert_silenced(
            &Bytes::from_static(b"send-path-blackhole"),
            UdpRelay::dropped_towards_server,
        );
        wait_for_reap(pair.stats(), reaped_before, REAP_TIMEOUT);

        pair.blackhole.set_drop_towards_server(false);
        pair.expect_recovery(
            Bytes::from_static(b"after-send-path"),
            "its send path is restored",
        );
        pair.assert_reconnected();
    }

    /// The client verifies the server's attested identity against the pubkey it
    /// intended to reach.
    #[test]
    fn test_client_rejects_identity_mismatch() {
        let rt = make_runtime_for_tests();
        let client_keypair = Keypair::new();
        let client_pubkey = client_keypair.pubkey();
        let server = Node::spawn_node(
            &rt,
            Keypair::new(),
            peer_list_with_unknown_addr(client_pubkey),
            HIGH_PPS,
        );
        let server_pubkey = server.pubkey();

        // The client's peer_list points at the server's address but expects a
        // different identity there.
        let wrong_pubkey = Keypair::new().pubkey();
        let client = Node::spawn_node(
            &rt,
            client_keypair,
            peer_list_of(wrong_pubkey, server.addr),
            HIGH_PPS,
        );

        let to_impostor = Bytes::from_static(b"to-impostor");
        assert_not_delivered(&client, &to_impostor, &server.ingress_receiver, 20);

        // Retarget the client at the server's true identity: delivery resumes,
        // proving the server was reachable and willing all along, so the identity
        // mismatch was the sole blocker.
        client.set_peer_list(peer_list_of(server_pubkey, server.addr));
        let to_true_identity = Bytes::from_static(b"to-true-identity");
        send_until_received(&client, &to_true_identity, &server.ingress_receiver, |d| {
            (d.peer_pubkey == client_pubkey && d.message == to_true_identity).then_some(())
        })
        .expect("delivery must resume once the client targets the server's true identity");
    }
}
