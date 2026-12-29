use crate::client::ClientManager;
use crate::config::local_commit;
use lan_mouse_ipc::{ClientHandle, DEFAULT_PORT};
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    io,
    net::SocketAddr,
    rc::Rc,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::{
    net::UdpSocket,
    sync::Mutex,
    task::{JoinSet, spawn_local},
};
use webrtc_dtls::{
    config::{Config, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
};
use webrtc_util::Conn;

#[derive(Debug, Error)]
pub(crate) enum LanMouseConnectionError {
    #[error(transparent)]
    Bind(#[from] io::Error),
    #[error(transparent)]
    Dtls(#[from] webrtc_dtls::Error),
    #[error(transparent)]
    Webrtc(#[from] webrtc_util::Error),
    #[error("not connected")]
    NotConnected,
    #[error("emulation is disabled on the target device")]
    TargetEmulationDisabled,
    #[error("Connection timed out")]
    Timeout,
}

const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
// Give a configured wired address priority without waiting for its full DTLS
// timeout when the cable is unplugged. Fallback paths race after this delay.
const PREFERRED_ADDRESS_GRACE: Duration = Duration::from_millis(250);

/// A wired link answers a ping well within this. A connection that takes
/// longer went over Wi-Fi or a detour, where gestures and scrolling stutter,
/// so the peer's other addresses are worth trying.
const SLOW_ROUND_TRIP: Duration = Duration::from_millis(3);
/// Rounds of pings, about two seconds each, a connection is judged by: the
/// typical one counts, since a single late round is a busy peer and not a slow
/// path.
const ROUND_TRIP_ROUNDS: usize = 5;
/// How often a slow connection looks for a faster address.
const PROBE_INTERVAL: Duration = Duration::from_secs(30);
/// How long a probe waits for each ping to be answered.
const PROBE_PING_TIMEOUT: Duration = Duration::from_millis(250);
/// A faster connection found longer ago than this is not trusted to still work.
const FASTER_PATH_MAX_AGE: Duration = Duration::from_secs(30);

/// Ping bookkeeping of every outgoing connection.
#[derive(Default)]
struct Pings {
    /// connections that answered since they were last checked
    answered: HashSet<SocketAddr>,
    /// when the latest ping left
    sent: HashMap<SocketAddr, Instant>,
    /// fastest answer of the round of pings in progress
    best: HashMap<SocketAddr, Duration>,
    /// fastest answer of each of the last [`ROUND_TRIP_ROUNDS`] rounds
    rounds: HashMap<SocketAddr, VecDeque<Duration>>,
}

impl Pings {
    fn sent(&mut self, addr: SocketAddr) {
        self.sent.insert(addr, Instant::now());
    }

    fn answered(&mut self, addr: SocketAddr) {
        self.answered.insert(addr);
        if let Some(sent) = self.sent.remove(&addr) {
            let round_trip = sent.elapsed();
            let best = self.best.entry(addr).or_insert(round_trip);
            *best = round_trip.min(*best);
        }
    }

    /// Close a round of pings; false if none of them was answered.
    fn finish_round(&mut self, addr: SocketAddr) -> bool {
        match self.best.remove(&addr) {
            Some(best) => {
                let rounds = self.rounds.entry(addr).or_default();
                rounds.push_back(best);
                if rounds.len() > ROUND_TRIP_ROUNDS {
                    rounds.pop_front();
                }
            }
            None => {
                self.rounds.remove(&addr);
            }
        }
        self.answered.remove(&addr)
    }

    fn forget(&mut self, addr: SocketAddr) {
        self.answered.remove(&addr);
        self.sent.remove(&addr);
        self.best.remove(&addr);
        self.rounds.remove(&addr);
    }

    /// Median of the last rounds, the faster one of two in the middle.
    fn round_trip(&self, addr: SocketAddr) -> Option<Duration> {
        let mut rounds: Vec<_> = self.rounds.get(&addr)?.iter().copied().collect();
        rounds.sort_unstable();
        rounds.get(rounds.len().checked_sub(1)? / 2).copied()
    }

    /// The round trip of a connection that is too slow for a wired link.
    fn slow(&self, addr: SocketAddr) -> Option<Duration> {
        self.round_trip(addr).filter(|r| *r >= SLOW_ROUND_TRIP)
    }
}

/// A connection to another address of a client that answers faster than the
/// one in use.
struct FasterPath {
    addr: SocketAddr,
    conn: Arc<dyn Conn + Send + Sync>,
    found: Instant,
}

async fn connect(
    addr: SocketAddr,
    cert: Certificate,
) -> Result<(Arc<dyn Conn + Sync + Send>, SocketAddr), (SocketAddr, LanMouseConnectionError)> {
    log::debug!("connecting to {addr} ...");
    let conn = Arc::new(
        UdpSocket::bind("0.0.0.0:0")
            .await
            .map_err(|e| (addr, e.into()))?,
    );
    conn.connect(addr).await.map_err(|e| (addr, e.into()))?;
    let config = Config {
        certificates: vec![cert],
        server_name: "ignored".to_owned(),
        insecure_skip_verify: true,
        extended_master_secret: ExtendedMasterSecretType::Require,
        ..Default::default()
    };
    let timeout = tokio::time::sleep(DEFAULT_CONNECTION_TIMEOUT);
    tokio::select! {
        _ = timeout => Err((addr, LanMouseConnectionError::Timeout)),
        result = DTLSConn::new(conn, config, true, None) => match result {
            Ok(dtls_conn) => Ok((Arc::new(dtls_conn), addr)),
            Err(e) => Err((addr, e.into())),
        }
    }
}

/// Fastest of four pings on a connection nothing else reads from.
async fn round_trip(conn: &Arc<dyn Conn + Send + Sync>) -> Option<Duration> {
    let (ping, len): ([u8; MAX_EVENT_SIZE], usize) = ProtoEvent::Ping.into();
    let mut received = [0u8; 1024];
    let mut best: Option<Duration> = None;
    for _ in 0..4 {
        let sent = Instant::now();
        conn.send(&ping[..len]).await.ok()?;
        let pong = async {
            loop {
                let size = conn.recv(&mut received).await.ok()?;
                if size == 0 || size > MAX_EVENT_SIZE {
                    continue;
                }
                let mut buf = [0u8; MAX_EVENT_SIZE];
                buf[..size].copy_from_slice(&received[..size]);
                if let Ok(ProtoEvent::Pong(_)) = buf.try_into() {
                    return Some(sent.elapsed());
                }
            }
        };
        match tokio::time::timeout(PROBE_PING_TIMEOUT, pong).await {
            Ok(Some(elapsed)) => best = Some(best.map_or(elapsed, |best| best.min(elapsed))),
            Ok(None) => break,
            Err(_) => {}
        }
    }
    best
}

/// Whether moving from a connection answering in `current` to one answering
/// in `candidate` is worth it: the difference must be beyond ping jitter.
fn clearly_faster(candidate: Duration, current: Duration) -> bool {
    candidate * 2 <= current
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Probe {
    /// the interval has passed: probe, and resolve the hostname again
    Due,
    /// an address turned up that the last probe did not know: try it at once
    NewAddress,
    Wait,
}

fn next_probe(last: Option<&(Instant, Vec<SocketAddr>)>, addrs: &[SocketAddr]) -> Probe {
    match last {
        Some((at, _)) if at.elapsed() >= PROBE_INTERVAL => Probe::Due,
        Some((_, tried)) if addrs.iter().any(|addr| !tried.contains(addr)) => Probe::NewAddress,
        Some(_) => Probe::Wait,
        None => Probe::Due,
    }
}

/// Connect to `addrs` and keep the first connection that answers pings
/// clearly faster than `current`.
async fn find_faster_path(
    addrs: Vec<SocketAddr>,
    cert: Certificate,
    current: Duration,
) -> Option<FasterPath> {
    let mut attempts = JoinSet::new();
    for addr in addrs {
        attempts.spawn_local(connect(addr, cert.clone()));
    }
    while let Some(attempt) = attempts.join_next().await {
        match attempt.expect("join error") {
            Ok((conn, addr)) => {
                let candidate = round_trip(&conn).await;
                log::debug!(
                    "{addr} answers in {candidate:?}, the connection in use in {current:?}"
                );
                if candidate.is_some_and(|candidate| clearly_faster(candidate, current)) {
                    return Some(FasterPath {
                        addr,
                        conn,
                        found: Instant::now(),
                    });
                }
                let _ = conn.close().await;
            }
            Err((addr, e)) => log::debug!("no faster path via {addr}: `{e}`"),
        }
    }
    None
}

async fn connect_any(
    addrs: &[SocketAddr],
    cert: Certificate,
) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), LanMouseConnectionError> {
    let Some((&preferred, fallbacks)) = addrs.split_first() else {
        return Err(LanMouseConnectionError::NotConnected);
    };
    let mut joinset = JoinSet::new();
    joinset.spawn_local(connect(preferred, cert.clone()));
    tokio::select! {
        biased;
        result = joinset.join_next() => match result.expect("preferred attempt").expect("join error") {
            Ok(conn) => return Ok(conn),
            Err((addr, error)) => log::warn!("failed to connect to {addr}: `{error}`"),
        },
        _ = tokio::time::sleep(PREFERRED_ADDRESS_GRACE) => {},
    }
    for &addr in fallbacks {
        joinset.spawn_local(connect(addr, cert.clone()));
    }
    loop {
        match joinset.join_next().await {
            None => return Err(LanMouseConnectionError::NotConnected),
            Some(r) => match r.expect("join error") {
                Ok(conn) => return Ok(conn),
                Err((a, e)) => {
                    log::warn!("failed to connect to {a}: `{e}`")
                }
            },
        };
    }
}

pub(crate) struct LanMouseConnection {
    cert: Certificate,
    client_manager: ClientManager,
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    conns: Rc<Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>>,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    recv_rx: Receiver<(ClientHandle, ProtoEvent)>,
    recv_tx: Sender<(ClientHandle, ProtoEvent)>,
    pings: Rc<RefCell<Pings>>,
    /// faster connections found in the background, not yet in use
    faster: Rc<RefCell<HashMap<ClientHandle, FasterPath>>>,
    /// when each client's other addresses were last probed, and which
    probed: RefCell<HashMap<ClientHandle, (Instant, Vec<SocketAddr>)>>,
}

impl LanMouseConnection {
    pub(crate) fn new(
        cert: Certificate,
        client_manager: ClientManager,
        authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    ) -> Self {
        let (recv_tx, recv_rx) = channel();
        Self {
            cert,
            client_manager,
            authorized_keys,
            conns: Default::default(),
            connecting: Default::default(),
            recv_rx,
            recv_tx,
            pings: Default::default(),
            faster: Default::default(),
            probed: Default::default(),
        }
    }

    pub(crate) async fn recv(&mut self) -> (ClientHandle, ProtoEvent) {
        self.recv_rx.recv().await.expect("channel closed")
    }

    pub(crate) fn supports_enter_with_position(&self, handle: ClientHandle) -> bool {
        self.client_manager.supports_enter_with_position(handle)
    }

    /// Keep every client on its fastest address: move to the faster
    /// connections found since the last call, and look for one where the
    /// connection in use answers too slowly for a wired link. The first
    /// address to connect is kept otherwise, which leaves a client on Wi-Fi
    /// for good when its wired address resolves late.
    ///
    /// The peer tracks held keys and the entered state per connection, so
    /// call this only while no input is being forwarded. Returns the clients
    /// on a slow connection, whose addresses are worth resolving again.
    pub(crate) async fn improve_paths(&self) -> Vec<ClientHandle> {
        let found: Vec<_> = self.faster.borrow_mut().drain().collect();
        for (handle, path) in found {
            self.move_to(handle, path).await;
        }
        let mut slow = vec![];
        for handle in self.client_manager.active_clients() {
            let Some(active) = self.client_manager.active_addr(handle) else {
                continue;
            };
            let Some(round_trip) = self.pings.borrow().slow(active) else {
                continue;
            };
            let addrs: Vec<SocketAddr> = self
                .client_manager
                .get_ips(handle)
                .unwrap_or_default()
                .into_iter()
                .filter(|ip| *ip != active.ip())
                .map(|ip| SocketAddr::new(ip, active.port()))
                .collect();
            let last = self.probed.borrow().get(&handle).cloned();
            let probe = next_probe(last.as_ref(), &addrs);
            let at = match (probe, last) {
                (Probe::Wait, _) => continue,
                (Probe::NewAddress, Some((at, _))) => at,
                _ => {
                    slow.push(handle);
                    Instant::now()
                }
            };
            self.probed.borrow_mut().insert(handle, (at, addrs.clone()));
            if addrs.is_empty() {
                continue;
            }
            log::debug!("client ({handle}) @ {active} answers in {round_trip:?}, trying {addrs:?}");
            let (cert, faster) = (self.cert.clone(), self.faster.clone());
            spawn_local(async move {
                let Some(path) = find_faster_path(addrs, cert, round_trip).await else {
                    return;
                };
                let replaced = faster.borrow_mut().insert(handle, path);
                if let Some(replaced) = replaced {
                    let _ = replaced.conn.close().await;
                }
            });
        }
        slow
    }

    async fn move_to(&self, handle: ClientHandle, path: FasterPath) {
        let FasterPath { addr, conn, found } = path;
        let previous = self
            .client_manager
            .active_addr(handle)
            .filter(|previous| *previous != addr);
        // the connection in use may have recovered since the probe started
        let previous = previous.filter(|previous| {
            found.elapsed() <= FASTER_PATH_MAX_AGE && self.pings.borrow().slow(*previous).is_some()
        });
        let Some(previous) = previous else {
            let _ = conn.close().await;
            return;
        };
        log::info!("client ({handle}) moving from {previous} to the faster {addr}");
        self.conns.lock().await.insert(addr, conn.clone());
        self.client_manager.set_active_addr(handle, Some(addr));
        start_session(
            self.client_manager.clone(),
            handle,
            addr,
            conn,
            self.conns.clone(),
            self.recv_tx.clone(),
            self.pings.clone(),
            self.authorized_keys.clone(),
        )
        .await;
        let replaced = self.conns.lock().await.remove(&previous);
        if let Some(replaced) = replaced {
            let _ = replaced.close().await;
        }
        self.pings.borrow_mut().forget(previous);
    }

    pub(crate) async fn send(
        &self,
        event: ProtoEvent,
        handle: ClientHandle,
    ) -> Result<(), LanMouseConnectionError> {
        if let ProtoEvent::Input(input_event::Event::Trackpad(trackpad)) = event {
            if !self.client_manager.supports_macos_trackpad(handle) {
                // Older or non-Mac peer: pixel scroll only, gestures dropped.
                for axis in trackpad.scroll_fallback() {
                    let axis = ProtoEvent::Input(input_event::Event::Pointer(axis));
                    self.send_one(axis, handle).await?;
                }
                return Ok(());
            }
        }
        self.send_one(event, handle).await
    }

    async fn send_one(
        &self,
        event: ProtoEvent,
        handle: ClientHandle,
    ) -> Result<(), LanMouseConnectionError> {
        let Some(event) = keyboard_event_for_peer(
            event,
            self.client_manager.supports_source_key_repeat(handle),
        ) else {
            return Ok(());
        };
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let buf = &buf[..len];
        if let Some(addr) = self.client_manager.active_addr(handle) {
            let conn = {
                let conns = self.conns.lock().await;
                conns.get(&addr).cloned()
            };
            if let Some(conn) = conn {
                if !self.client_manager.alive(handle) {
                    return Err(LanMouseConnectionError::TargetEmulationDisabled);
                }
                match conn.send(buf).await {
                    Ok(_) => {}
                    Err(e) => {
                        log::warn!("client {handle} failed to send: {e}");
                        disconnect(&self.client_manager, handle, addr, &self.conns).await;
                    }
                }
                log::trace!("{event} >->->->->- {addr}");
                return Ok(());
            }
        }

        // check if we are already trying to connect
        let mut connecting = self.connecting.lock().await;
        if !connecting.contains(&handle) {
            connecting.insert(handle);
            // connect in the background
            spawn_local(connect_to_handle(
                self.client_manager.clone(),
                self.cert.clone(),
                handle,
                self.conns.clone(),
                self.connecting.clone(),
                self.recv_tx.clone(),
                self.pings.clone(),
                self.authorized_keys.clone(),
            ));
        }
        Err(LanMouseConnectionError::NotConnected)
    }
}

// Each connection task owns clones of its I/O and authorization state.
#[allow(clippy::too_many_arguments)]
async fn connect_to_handle(
    client_manager: ClientManager,
    cert: Certificate,
    handle: ClientHandle,
    conns: Rc<Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>>,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    pings: Rc<RefCell<Pings>>,
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
) -> Result<(), LanMouseConnectionError> {
    log::info!("client {handle} connecting ...");
    client_manager.set_peer_protocol_capabilities(handle, false, false, false);
    // sending did not work, figure out active conn.
    if let Some(addrs) = client_manager.get_ips(handle) {
        let port = client_manager.get_port(handle).unwrap_or(DEFAULT_PORT);
        let addrs = addrs
            .into_iter()
            .map(|a| SocketAddr::new(a, port))
            .collect::<Vec<_>>();
        log::info!("client ({handle}) connecting ... (ips: {addrs:?})");
        let res = connect_any(&addrs, cert).await;
        let (conn, addr) = match res {
            Ok(c) => c,
            Err(e) => {
                connecting.lock().await.remove(&handle);
                return Err(e);
            }
        };
        log::info!("client ({handle}) connected @ {addr}");
        client_manager.set_active_addr(handle, Some(addr));
        conns.lock().await.insert(addr, conn.clone());
        connecting.lock().await.remove(&handle);
        start_session(
            client_manager,
            handle,
            addr,
            conn,
            conns,
            tx,
            pings,
            authorized_keys,
        )
        .await;
        return Ok(());
    }
    connecting.lock().await.remove(&handle);
    Err(LanMouseConnectionError::NotConnected)
}

/// Introduce this build on a fresh connection and start its ping and receive
/// tasks.
#[allow(clippy::too_many_arguments)]
async fn start_session(
    client_manager: ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conn: Arc<dyn Conn + Send + Sync>,
    conns: Rc<Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    pings: Rc<RefCell<Pings>>,
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
) {
    // Best-effort version handshake. Send our commit hash once
    // immediately after the DTLS handshake; the listen side
    // mirrors a Hello back so the receive loop can populate
    // `peer_commit`. Old peers will silently skip this event
    // per the forward-compat handler in [`receive_loop`].
    let (buf, len) = ProtoEvent::Hello {
        commit: local_commit(),
    }
    .into();
    if let Err(e) = conn.send(&buf[..len]).await {
        log::debug!("hello send to {addr} failed: {e}");
    }
    let (buf, len) = local_capabilities().into();
    if let Err(e) = conn.send(&buf[..len]).await {
        log::debug!("capabilities send to {addr} failed: {e}");
    }

    // poll connection for active
    spawn_local(ping_pong(addr, conn.clone(), pings.clone()));

    // receiver
    spawn_local(receive_loop(
        client_manager,
        handle,
        addr,
        conn,
        conns,
        tx,
        pings,
        authorized_keys,
    ));
}

async fn ping_pong(addr: SocketAddr, conn: Arc<dyn Conn + Send + Sync>, pings: Rc<RefCell<Pings>>) {
    loop {
        // Retry negotiation even when a previous capability reply was lost.
        {
            let (buf, len) = local_capabilities().into();
            if let Err(e) = conn.send(&buf[..len]).await {
                log::warn!("{addr}: capability send error `{e}`, closing connection");
                let _ = conn.close().await;
                pings.borrow_mut().forget(addr);
                return;
            }
        }
        let (buf, len) = ProtoEvent::Ping.into();

        // send 4 pings, at least one must be answered
        for _ in 0..4 {
            pings.borrow_mut().sent(addr);
            if let Err(e) = conn.send(&buf[..len]).await {
                log::warn!("{addr}: send error `{e}`, closing connection");
                let _ = conn.close().await;
                break;
            }
            log::trace!("PING >->->->->- {addr}");

            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        if !pings.borrow_mut().finish_round(addr) {
            log::warn!("{addr} did not respond, closing connection");
            let _ = conn.close().await;
            pings.borrow_mut().forget(addr);
            return;
        }
        log::debug!(
            "{addr}: ping round trip {:?}",
            pings.borrow().round_trip(addr)
        );
    }
}

#[allow(clippy::too_many_arguments)]
async fn receive_loop(
    client_manager: ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conn: Arc<dyn Conn + Send + Sync>,
    conns: Rc<Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    pings: Rc<RefCell<Pings>>,
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
) {
    #[cfg(target_os = "macos")]
    let (profiles, files) = {
        let dtls = conn
            .as_any()
            .downcast_ref::<DTLSConn>()
            .expect("DTLS connection");
        let certificates = dtls.connection_state().await.peer_certificates;
        let fingerprint = certificates
            .first()
            .map(|c| crate::crypto::generate_fingerprint(c))
            .unwrap_or_default();
        (
            crate::mouse_profile::session(
                conn.clone(),
                authorized_keys.clone(),
                fingerprint.clone(),
            ),
            crate::file_bridge::session(conn.clone(), authorized_keys, fingerprint, true),
        )
    };
    #[cfg(not(target_os = "macos"))]
    let _ = authorized_keys;
    let mut received = [0u8; 1024];
    while let Ok(size) = conn.recv(&mut received).await {
        #[cfg(target_os = "macos")]
        if received[..size].starts_with(crate::mouse_profile::MAGIC) {
            let _ = profiles.try_send(received[..size].to_vec());
            continue;
        }
        #[cfg(target_os = "macos")]
        if received[..size].starts_with(crate::file_bridge::MAGIC) {
            let _ = files.try_send(received[..size].to_vec());
            continue;
        }
        if size == 0 || size > MAX_EVENT_SIZE {
            continue;
        }
        let mut buf = [0u8; MAX_EVENT_SIZE];
        buf[..size].copy_from_slice(&received[..size]);
        match buf.try_into() {
            Ok(event) => {
                log::trace!("{addr} <==<==<== {event}");
                match event {
                    ProtoEvent::Pong(b) => {
                        // a connection being replaced by a faster one must
                        // not take the client back
                        if client_manager
                            .active_addr(handle)
                            .is_none_or(|active| active == addr)
                        {
                            client_manager.set_active_addr(handle, Some(addr));
                        }
                        client_manager.set_alive(handle, b);
                        pings.borrow_mut().answered(addr);
                        // the capture task wants to know when the peer it is
                        // sending to stops being a live target (see there)
                        if tx.send((handle, event)).is_err() {
                            return shutting_down(addr);
                        }
                    }
                    ProtoEvent::Hello { commit } => {
                        client_manager.set_peer_commit(handle, Some(commit));
                    }
                    ProtoEvent::Capabilities {
                        enter_with_position,
                        source_key_repeat,
                        macos_trackpad,
                    } => {
                        client_manager.set_peer_protocol_capabilities(
                            handle,
                            enter_with_position,
                            source_key_repeat,
                            macos_trackpad,
                        );
                    }
                    event => {
                        if tx.send((handle, event)).is_err() {
                            return shutting_down(addr);
                        }
                    }
                }
            }
            // Skip undecodable datagrams without dropping the
            // connection. Each DTLS recv is one framed message, so
            // skipping is safe and keeps us forward-compatible with
            // peers that send event types we don't yet know about.
            Err(e) => log::debug!("ignoring undecodable event from {addr}: {e}"),
        }
    }
    log::warn!("recv error");
    disconnect(&client_manager, handle, addr, &conns).await;
}

/// The service stops listening before its connections are gone, so a peer can
/// still get an event through in between.
fn shutting_down(addr: SocketAddr) {
    log::debug!("{addr}: event ignored, shutting down");
}

async fn disconnect(
    client_manager: &ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conns: &Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>,
) {
    log::warn!("client ({handle}) @ {addr} connection closed");
    conns.lock().await.remove(&addr);
    // unless a faster connection to the same client has taken over
    if client_manager
        .active_addr(handle)
        .is_none_or(|active| active == addr)
    {
        client_manager.set_active_addr(handle, None);
        client_manager.set_peer_commit(handle, None);
        client_manager.set_peer_protocol_capabilities(handle, false, false, false);
    }
    let active: Vec<SocketAddr> = conns.lock().await.keys().copied().collect();
    log::info!("active connections: {active:?}");
}

/// Only macOS capture currently produces source-timed repeats. Other backends
/// and older receivers retain the existing press/release behavior.
/// What this build can receive, advertised to every peer.
pub(crate) fn local_capabilities() -> ProtoEvent {
    ProtoEvent::Capabilities {
        enter_with_position: true,
        source_key_repeat: cfg!(target_os = "macos"),
        macos_trackpad: cfg!(target_os = "macos"),
    }
}

fn keyboard_event_for_peer(mut event: ProtoEvent, source_repeat: bool) -> Option<ProtoEvent> {
    if cfg!(target_os = "macos") {
        if let ProtoEvent::Input(input_event::Event::Keyboard(input_event::KeyboardEvent::Key {
            state,
            ..
        })) = &mut event
        {
            *state = match (*state, source_repeat) {
                (1, true) => input_event::KEY_PRESSED_NO_REPEAT,
                (input_event::KEY_REPEATED, false) => return None,
                (state, _) => state,
            };
        }
    }
    Some(event)
}

#[cfg(all(test, target_os = "macos"))]
mod repeat_tests {
    use super::*;
    use input_event::{Event, KEY_PRESSED_NO_REPEAT, KEY_REPEATED, KeyboardEvent};

    fn key(state: u8) -> ProtoEvent {
        ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
            time: 42,
            key: 30,
            state,
        }))
    }
    fn state(event: Option<ProtoEvent>) -> Option<u8> {
        match event {
            Some(ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key { state, .. }))) => {
                Some(state)
            }
            _ => None,
        }
    }

    #[test]
    fn old_peers_get_legacy_presses_and_no_source_repeats() {
        assert_eq!(state(keyboard_event_for_peer(key(1), false)), Some(1));
        assert_eq!(
            state(keyboard_event_for_peer(key(KEY_REPEATED), false)),
            None
        );
        assert_eq!(state(keyboard_event_for_peer(key(0), false)), Some(0));
    }

    #[test]
    fn new_peers_get_explicit_presses_repeats_and_releases() {
        assert_eq!(
            state(keyboard_event_for_peer(key(1), true)),
            Some(KEY_PRESSED_NO_REPEAT)
        );
        assert_eq!(
            state(keyboard_event_for_peer(key(KEY_REPEATED), true)),
            Some(KEY_REPEATED)
        );
        assert_eq!(state(keyboard_event_for_peer(key(0), true)), Some(0));
    }
}

#[cfg(test)]
mod address_preference_tests {
    use super::*;
    use webrtc_util::conn::Listener;

    async fn check_preference(preferred_available: bool) {
        let cert = Certificate::generate_self_signed(vec!["localhost".to_owned()]).unwrap();
        let listener = webrtc_dtls::listener::listen(
            "127.0.0.1:0",
            Config {
                certificates: vec![cert.clone()],
                extended_master_secret: ExtendedMasterSecretType::Require,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let live_addr = listener.addr().await.unwrap();
        // A bound socket that never responds models a disconnected cable.
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let silent_addr = silent.local_addr().unwrap();
        let addresses = if preferred_available {
            [live_addr, silent_addr]
        } else {
            [silent_addr, live_addr]
        };
        let (outbound, inbound) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(connect_any(&addresses, cert), listener.accept())
        })
        .await
        .expect("Wi-Fi fallback must not wait for the five-second connection timeout");
        let (outbound, chosen) = outbound.unwrap();
        let (inbound, _) = inbound.unwrap();
        assert_eq!(chosen, live_addr);
        let mut packet = [0; 2048];
        if preferred_available {
            assert_eq!(
                silent.try_recv(&mut packet).unwrap_err().kind(),
                io::ErrorKind::WouldBlock,
                "fallback must not be attempted when the preferred address connects promptly"
            );
        } else {
            assert!(
                silent.try_recv(&mut packet).is_ok(),
                "preferred address must be tried first"
            );
        }
        outbound.close().await.unwrap();
        inbound.close().await.unwrap();
        listener.close().await.unwrap();
    }

    #[tokio::test]
    async fn healthy_preferred_address_is_used_before_fallback() {
        tokio::task::LocalSet::new()
            .run_until(check_preference(true))
            .await;
    }

    #[tokio::test]
    async fn unavailable_preferred_address_falls_back_without_full_timeout() {
        tokio::task::LocalSet::new()
            .run_until(check_preference(false))
            .await;
    }
}

#[cfg(test)]
mod faster_path_tests {
    use super::*;
    use std::cell::Cell;
    use webrtc_util::conn::Listener;

    /// A peer that answers pings, as the listening side of a daemon does, and
    /// counts the input events it is sent.
    async fn peer(cert: Certificate) -> (SocketAddr, Rc<Cell<u32>>) {
        let listener = webrtc_dtls::listener::listen(
            "127.0.0.1:0",
            Config {
                certificates: vec![cert],
                extended_master_secret: ExtendedMasterSecretType::Require,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let addr = listener.addr().await.unwrap();
        let inputs = Rc::new(Cell::new(0));
        let counter = inputs.clone();
        spawn_local(async move {
            while let Ok((conn, _)) = listener.accept().await {
                let inputs = counter.clone();
                spawn_local(async move {
                    let (pong, len): ([u8; MAX_EVENT_SIZE], usize) = ProtoEvent::Pong(true).into();
                    let mut received = [0u8; 1024];
                    while let Ok(size) = conn.recv(&mut received).await {
                        let mut buf = [0u8; MAX_EVENT_SIZE];
                        buf[..size].copy_from_slice(&received[..size]);
                        match buf.try_into() {
                            Ok(ProtoEvent::Ping) => {
                                let _ = conn.send(&pong[..len]).await;
                            }
                            Ok(ProtoEvent::Input(_)) => inputs.set(inputs.get() + 1),
                            _ => {}
                        }
                    }
                });
            }
        });
        (addr, inputs)
    }

    /// An address that reaches `target` with every datagram `delay` late in
    /// each direction, as a path over Wi-Fi does.
    async fn slow_path(target: SocketAddr, delay: Duration) -> SocketAddr {
        let front = Rc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let back = Rc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        back.connect(target).await.unwrap();
        let addr = front.local_addr().unwrap();
        let client = Rc::new(Cell::new(None));
        {
            let (front, back, client) = (front.clone(), back.clone(), client.clone());
            spawn_local(async move {
                let mut packet = [0u8; 2048];
                while let Ok((size, from)) = front.recv_from(&mut packet).await {
                    client.set(Some(from));
                    let (back, packet) = (back.clone(), packet[..size].to_vec());
                    spawn_local(async move {
                        tokio::time::sleep(delay).await;
                        let _ = back.send(&packet).await;
                    });
                }
            });
        }
        spawn_local(async move {
            let mut packet = [0u8; 2048];
            while let Ok(size) = back.recv(&mut packet).await {
                let Some(client) = client.get() else { continue };
                let (front, packet) = (front.clone(), packet[..size].to_vec());
                spawn_local(async move {
                    tokio::time::sleep(delay).await;
                    let _ = front.send_to(&packet, client).await;
                });
            }
        });
        addr
    }

    async fn check_move() {
        let cert = Certificate::generate_self_signed(vec!["localhost".to_owned()]).unwrap();
        let (wired, wired_inputs) = peer(cert.clone()).await;
        let (behind_wifi, wifi_inputs) = peer(cert.clone()).await;
        let wifi = slow_path(behind_wifi, Duration::from_millis(5)).await;

        let clients = ClientManager::default();
        let handle = clients.add_client();
        clients.set_fix_ips(handle, vec![wifi.ip()]);
        clients.set_port(handle, wifi.port());
        let conn = LanMouseConnection::new(cert.clone(), clients.clone(), Default::default());
        let input = ProtoEvent::Input(input_event::Event::Pointer(
            input_event::PointerEvent::Motion {
                time: 0,
                dx: 1.0,
                dy: 0.0,
            },
        ));

        // the first event only starts the connection, to the one known address
        assert!(conn.send(input, handle).await.is_err());
        let measure = async {
            loop {
                let round_trip = conn.pings.borrow().round_trip(wifi);
                match round_trip {
                    Some(round_trip) => break round_trip,
                    None => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        };
        let round_trip = tokio::time::timeout(Duration::from_secs(5), measure)
            .await
            .expect("a round of pings measures the connection");
        assert_eq!(clients.active_addr(handle), Some(wifi));
        assert!(round_trip >= SLOW_ROUND_TRIP, "{round_trip:?}");

        let faster = find_faster_path(vec![wired], cert, round_trip)
            .await
            .expect("the wired address answers clearly faster");
        conn.move_to(handle, faster).await;
        assert_eq!(clients.active_addr(handle), Some(wired));
        conn.send(input, handle).await.unwrap();

        // the replaced connection winds down without taking the client along
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!((wired_inputs.get(), wifi_inputs.get()), (1, 0));
        assert_eq!(clients.active_addr(handle), Some(wired));
        assert!(!conn.conns.lock().await.contains_key(&wifi));
    }

    async fn check_recovered() {
        let cert = Certificate::generate_self_signed(vec!["localhost".to_owned()]).unwrap();
        let (wired, _) = peer(cert.clone()).await;
        let (other, _) = peer(cert.clone()).await;
        let clients = ClientManager::default();
        let handle = clients.add_client();
        clients.set_active_addr(handle, Some(wired));
        let conn = LanMouseConnection::new(cert.clone(), clients.clone(), Default::default());

        // slow when the probe started, quick again before it is acted on
        let late = Duration::from_millis(12);
        round(&mut conn.pings.borrow_mut(), wired, late);
        let found = find_faster_path(vec![other], cert, Duration::from_secs(1))
            .await
            .expect("loopback answers faster than one second");
        round(&mut conn.pings.borrow_mut(), wired, late / 30);
        conn.move_to(handle, found).await;
        assert_eq!(clients.active_addr(handle), Some(wired));
        assert!(conn.conns.lock().await.is_empty());
    }

    #[tokio::test]
    async fn a_connection_that_recovered_during_the_probe_is_kept() {
        tokio::task::LocalSet::new()
            .run_until(check_recovered())
            .await;
    }

    #[tokio::test]
    async fn a_client_connected_over_a_slow_path_moves_to_a_faster_address() {
        tokio::task::LocalSet::new().run_until(check_move()).await;
    }

    async fn check_shutdown() {
        let cert = Certificate::generate_self_signed(vec!["localhost".to_owned()]).unwrap();
        let (live, _) = peer(cert.clone()).await;
        let (conn, addr) = connect(live, cert).await.expect("peer is listening");
        let clients = ClientManager::default();
        let handle = clients.add_client();
        let (tx, rx) = channel();
        drop(rx);

        // the peer keeps answering while the daemon shuts down
        let (ping, len): ([u8; MAX_EVENT_SIZE], usize) = ProtoEvent::Ping.into();
        conn.send(&ping[..len]).await.unwrap();
        let receive = receive_loop(
            clients,
            handle,
            addr,
            conn,
            Default::default(),
            tx,
            Default::default(),
            Default::default(),
        );
        tokio::time::timeout(Duration::from_secs(3), receive)
            .await
            .expect("the loop must end once nobody receives its events");
    }

    #[tokio::test]
    async fn an_event_arriving_during_shutdown_ends_the_receive_loop() {
        tokio::task::LocalSet::new()
            .run_until(check_shutdown())
            .await;
    }

    async fn check_probe() {
        let cert = Certificate::generate_self_signed(vec!["localhost".to_owned()]).unwrap();
        let (live, _) = peer(cert.clone()).await;
        // A bound socket that never responds models a disconnected cable.
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addrs = vec![silent.local_addr().unwrap(), live];

        let found = tokio::time::timeout(
            Duration::from_secs(3),
            find_faster_path(addrs.clone(), cert.clone(), Duration::from_secs(1)),
        )
        .await
        .expect("an address that answers must not wait for one that does not")
        .expect("loopback answers faster than one second");
        assert_eq!(found.addr, live);
        found.conn.close().await.unwrap();

        // nothing answers faster than a connection that takes no time
        let kept = tokio::time::timeout(
            Duration::from_secs(1),
            find_faster_path(vec![live], cert, Duration::ZERO),
        )
        .await
        .unwrap();
        assert!(kept.is_none());
    }

    #[tokio::test]
    async fn probe_keeps_only_a_connection_that_answers_clearly_faster() {
        tokio::task::LocalSet::new().run_until(check_probe()).await;
    }

    #[test]
    fn a_path_must_beat_ping_jitter_to_replace_the_one_in_use() {
        let ms = Duration::from_millis;
        assert!(clearly_faster(Duration::from_micros(400), ms(7)));
        assert!(!clearly_faster(ms(5), ms(7)));
        assert!(!clearly_faster(ms(7), ms(7)));
    }

    #[test]
    fn a_late_address_is_probed_without_waiting_for_the_interval() {
        let wired: SocketAddr = "169.254.127.94:4242".parse().unwrap();
        let other: SocketAddr = "10.0.0.2:4242".parse().unwrap();
        assert_eq!(next_probe(None, &[]), Probe::Due);
        let last = (Instant::now(), vec![other]);
        assert_eq!(next_probe(Some(&last), &[other]), Probe::Wait);
        assert_eq!(next_probe(Some(&last), &[other, wired]), Probe::NewAddress);
        if let Some(long_ago) = Instant::now().checked_sub(PROBE_INTERVAL) {
            assert_eq!(
                next_probe(Some(&(long_ago, vec![other])), &[other]),
                Probe::Due
            );
        }
    }

    #[test]
    fn a_round_of_pings_reports_its_fastest_answer() {
        let addr: SocketAddr = "192.168.68.75:4242".parse().unwrap();
        let mut pings = Pings::default();
        pings.sent(addr);
        assert!(!pings.finish_round(addr), "no answer yet");
        assert!(pings.round_trip(addr).is_none());

        pings.sent(addr);
        pings.answered(addr);
        assert!(pings.finish_round(addr));
        assert!(pings.round_trip(addr).unwrap() < Duration::from_secs(1));

        // an unanswered round leaves no stale measurement behind
        assert!(!pings.finish_round(addr));
        assert!(pings.round_trip(addr).is_none());
    }

    /// Record a complete round answered in `round_trip`.
    fn round(pings: &mut Pings, addr: SocketAddr, round_trip: Duration) {
        pings.answered.insert(addr);
        pings.best.insert(addr, round_trip);
        assert!(pings.finish_round(addr));
    }

    #[test]
    fn one_slow_round_does_not_make_a_wired_connection_slow() {
        let wired: SocketAddr = "169.254.127.94:4242".parse().unwrap();
        let (fast, late) = (Duration::from_micros(400), Duration::from_millis(12));
        let mut pings = Pings::default();
        for _ in 0..ROUND_TRIP_ROUNDS {
            round(&mut pings, wired, fast);
        }
        for _ in 0..ROUND_TRIP_ROUNDS / 2 {
            round(&mut pings, wired, late);
            assert_eq!(pings.slow(wired), None);
        }
        // most of the last rounds were late: no longer a hiccup
        round(&mut pings, wired, late);
        assert_eq!(pings.slow(wired), Some(late));
    }

    #[test]
    fn one_quick_round_does_not_make_a_wifi_connection_fast() {
        let wifi: SocketAddr = "192.168.68.75:4242".parse().unwrap();
        let (fluke, usual) = (Duration::from_millis(2), Duration::from_millis(7));
        let mut pings = Pings::default();
        for _ in 0..ROUND_TRIP_ROUNDS {
            round(&mut pings, wifi, usual);
        }
        round(&mut pings, wifi, fluke);
        assert_eq!(pings.slow(wifi), Some(usual));
    }

    #[test]
    fn a_connection_that_starts_slow_is_known_after_one_round() {
        let wifi: SocketAddr = "192.168.68.75:4242".parse().unwrap();
        let mut pings = Pings::default();
        round(&mut pings, wifi, Duration::from_millis(7));
        assert_eq!(pings.slow(wifi), Some(Duration::from_millis(7)));
    }

    #[tokio::test]
    async fn closing_a_replaced_connection_keeps_the_client_connected() {
        let clients = ClientManager::default();
        let handle = clients.add_client();
        let wifi: SocketAddr = "192.168.68.75:4242".parse().unwrap();
        let wired: SocketAddr = "169.254.127.94:4242".parse().unwrap();
        let conns = Mutex::new(HashMap::new());
        clients.set_active_addr(handle, Some(wired));
        clients.set_peer_protocol_capabilities(handle, true, true, true);

        disconnect(&clients, handle, wifi, &conns).await;
        assert_eq!(clients.active_addr(handle), Some(wired));
        assert!(clients.supports_macos_trackpad(handle));

        disconnect(&clients, handle, wired, &conns).await;
        assert_eq!(clients.active_addr(handle), None);
        assert!(!clients.supports_macos_trackpad(handle));
    }
}
