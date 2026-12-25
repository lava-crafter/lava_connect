// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    ClipboardGroup, Command, CoreEvent, DEFAULT_GROUP_ID, DEFAULT_PORT, Device, Snapshot,
    display::{
        self, CODEC_H264, DISPLAY_HOST, DISPLAY_SINK, DisplayChannel, DisplayRequestParams,
        DisplayRole,
    },
    identity::{
        Identity, PersistenceFailure, PlaceMemory, TrustStore, TrustedDevice, fingerprint,
        validate_group_id, validate_group_name,
    },
    security,
};
use anyhow::{Context, Result, bail, ensure};
use lava_protocol::{self as proto, Message, envelope::Body};
use mdns_sd::{ScopedIp, ServiceDaemon, ServiceEvent, ServiceInfo};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    net::{IpAddr, SocketAddr, SocketAddrV6},
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc as async_mpsc,
};

mod clipboard;
mod link;
mod netinfo;
mod pairing;
mod second_screen;
mod select;
mod streams;
mod sync;
use clipboard::group_compatible;
use link::{LinkPhase, LinkSession, LinkState};
pub use link::{LinkRole, LinkSupport, WIFI_DIRECT};
use pairing::Pairing;
use second_screen::{DisplayPhase, DisplayRegistry, DisplayState, peer_display_role};
use select::{PathKind, Selection};
pub use select::{Reason as LinkReason, Verdict as LinkVerdict};
use streams::ExtraStream;
pub use sync::DATA_SYNC;
use sync::{ActiveSync, OpenSync, SyncRegistry};

const SERVICE_TYPE: &str = "_lava-connect._udp.local.";
const MAX_PEERS: usize = 16;
/// Wait before redialing a peer known only by its saved address, so an offline peer is not
/// probed continuously.
const ADDRESS_RETRY: Duration = Duration::from_secs(10);
/// How often this device's own addresses are re-read for display.
const ADDRESS_REFRESH: Duration = Duration::from_secs(30);
/// How often display events that did not fit in the application's queue are retried.
const EVENT_RETRY: Duration = Duration::from_millis(50);
/// Display events held for an application that is not reading them.
const MAX_PENDING_EVENTS: usize = 256;

#[derive(Clone)]
pub struct CoreConfig {
    pub storage_dir: PathBuf,
    pub device_name: String,
    pub platform: String,
    pub listen_port: u16,
    pub storage_key: Option<String>,
    pub discovery: bool,
    /// What the platform can do to bring up a Wi-Fi Direct link; nothing by default.
    pub wifi_direct: LinkSupport,
    /// The application can sync data with peers over this core: announce `DATA_SYNC`.
    pub data_sync: bool,
}

/// What the application asks of the actor, in order. Only `Command` is serializable.
enum Request {
    Command(Command),
    OpenSync(Box<OpenSync>),
}

pub struct CoreHandle {
    commands: async_mpsc::Sender<Request>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    snapshot: Arc<Mutex<Snapshot>>,
    events: mpsc::Receiver<CoreEvent>,
    thread: Option<thread::JoinHandle<()>>,
    port: u16,
    lock: Option<std::fs::File>,
    displays: DisplayRegistry,
    syncs: SyncRegistry,
}

impl CoreHandle {
    pub fn start(config: CoreConfig) -> Result<Self> {
        use fs2::FileExt;
        std::fs::create_dir_all(&config.storage_dir)?;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options.open(config.storage_dir.join(".lock"))?;
        lock.try_lock_exclusive()
            .context("another Lava Connect process is using this identity")?;
        ensure!(
            matches!(config.platform.as_str(), "android" | "linux"),
            "unsupported platform"
        );
        ensure!(
            !config.device_name.trim().is_empty() && config.device_name.len() <= 128,
            "device name must be 1–128 bytes"
        );
        let identity = Identity::load(&config.storage_dir, config.storage_key.as_deref())?;
        let trust = TrustStore::load(&config.storage_dir)?;
        let snapshot = Arc::new(Mutex::new(Snapshot {
            device_id: identity.id(),
            device_name: config.device_name.clone(),
            ..Snapshot::default()
        }));
        let (commands_tx, commands) = async_mpsc::channel(16);
        let (events_tx, events) = mpsc::sync_channel(32);
        let displays = DisplayRegistry::default();
        let actor_displays = displays.clone();
        let syncs = SyncRegistry::default();
        let actor_syncs = syncs.clone();
        let (shutdown_tx, shutdown) = tokio::sync::oneshot::channel();
        let (ready_tx, ready) = mpsc::sync_channel(1);
        let shared = snapshot.clone();
        let worker = thread::Builder::new()
            .name("lava-core".into())
            .spawn(move || {
                let outcome = (|| -> Result<()> {
                    let rt = tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .enable_all()
                        .build()?;
                    rt.block_on(async {
                        let mut actor = Actor::new(
                            config,
                            identity,
                            trust,
                            shared.clone(),
                            events_tx.clone(),
                            actor_displays,
                            actor_syncs,
                        )?;
                        let _ = ready_tx.send(Ok(actor.endpoint.local_addr()?.port()));
                        actor.run(commands, shutdown).await
                    })
                })();
                if let Err(error) = outcome {
                    let message = format!("Connection service failed: {error}");
                    let _ = ready_tx.send(Err(message.clone()));
                    shared.lock().unwrap().error = Some(message.clone());
                    let _ = events_tx.try_send(CoreEvent::Error { message });
                }
                shared.lock().unwrap().running = false;
            })?;
        let port = ready
            .recv()
            .context("core failed to start")?
            .map_err(anyhow::Error::msg)?;
        Ok(Self {
            commands: commands_tx,
            shutdown: Some(shutdown_tx),
            snapshot,
            events,
            thread: Some(worker),
            port,
            lock: Some(lock),
            displays,
            syncs,
        })
    }
    /// Takes the channel of a display session announced by `CoreEvent::DisplayStarted`.
    /// Each channel can be taken once; dropping it ends the session.
    pub fn take_display(&self, session_id: &str) -> Option<DisplayChannel> {
        self.displays.lock().unwrap().remove(session_id)
    }
    pub fn command(&self, command: Command) -> Result<()> {
        self.commands
            .try_send(Request::Command(command))
            .map_err(|_| anyhow::anyhow!("service is stopped or busy"))
    }
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.lock().unwrap().clone()
    }
    pub fn drain_events(&self) -> Vec<CoreEvent> {
        self.events.try_iter().collect()
    }
    pub fn next_event(&self) -> Option<CoreEvent> {
        self.events.try_recv().ok()
    }
    pub fn listen_port(&self) -> u16 {
        self.port
    }
    pub fn stop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
        self.lock.take();
    }
    /// Explicit address injection for tests and networks where multicast is unavailable.
    pub fn connect_address(&self, device_id: String, address: SocketAddr) -> Result<()> {
        // Routed through the same authentication path as discovered addresses.
        self.commands
            .try_send(Request::Command(Command::ConnectAddress {
                device_id,
                address: address.to_string(),
            }))
            .map_err(|_| anyhow::anyhow!("service is stopped or busy"))
    }
}
impl Drop for CoreHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Advertisement {
    name: String,
    platform: String,
    addresses: Vec<SocketAddr>,
}
struct Session {
    id: String,
    serial: uuid::Uuid,
    info: proto::DeviceInfo,
    connection: quinn::Connection,
    sender: async_mpsc::Sender<proto::Envelope>,
    /// See `security::session_binding`; of the connection the session started with.
    binding: [u8; 32],
    pairing: Option<Pairing>,
    remote_ready: bool,
    remote_allowed: Vec<i32>,
    remote_groups: Vec<String>,
    remote_groups_supported: bool,
    started: Instant,
    /// True when this device opened the connection.
    outgoing: bool,
    /// Address the user entered, for connections started with `Command::AddAddress`.
    manual_address: Option<SocketAddr>,
    /// The second-screen session with this peer, if any.
    display: Option<DisplayState>,
    /// Link token: the one this device presented (outgoing) or the peer's Hello carried.
    link_token: Option<String>,
    /// This connection (the primary one, which carries everything) runs over Wi-Fi Direct.
    direct: bool,
    /// A second connection to the same peer over the other kind of path: the direct link
    /// before it is chosen, or the LAN while the direct link is in use. Both are authenticated
    /// and messages from either are accepted; this device sends only on the primary one.
    standby: Option<Path>,
    /// What this device's Hello said about the network of the primary connection.
    local_wired: bool,
    local_place: Vec<u8>,
    /// When this device last answered a measurement request from the peer.
    probe_served: Option<Instant>,
}
/// One connection of a session (see `Session::standby`).
struct Path {
    serial: uuid::Uuid,
    connection: quinn::Connection,
    sender: async_mpsc::Sender<proto::Envelope>,
    outgoing: bool,
    direct: bool,
}
impl Path {
    fn close_soon(self) {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            self.connection.close(0u8.into(), b"session closed");
        });
    }
}
struct AbortOnDrop(tokio::task::AbortHandle);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
impl Session {
    fn send(&self, body: Body) -> Result<()> {
        self.sender
            .try_send(proto::Envelope { body: Some(body) })
            .map_err(|_| anyhow::anyhow!("peer is busy or disconnected"))
    }
    /// Closes every connection of the session.
    fn close(&self) {
        self.connection.close(0u8.into(), b"session closed");
        if let Some(standby) = &self.standby {
            standby.connection.close(0u8.into(), b"session closed");
        }
    }
    /// The serial belongs to one of this session's connections.
    fn owns(&self, serial: uuid::Uuid) -> bool {
        self.serial == serial || self.standby.as_ref().is_some_and(|p| p.serial == serial)
    }
    fn kind(&self) -> PathKind {
        if self.direct {
            PathKind::Direct
        } else {
            PathKind::Lan
        }
    }
    /// The connection of this kind, primary or standby.
    fn path(&self, kind: PathKind) -> Option<&quinn::Connection> {
        if self.kind() == kind {
            Some(&self.connection)
        } else {
            self.standby
                .as_ref()
                .filter(|p| p.direct == (kind == PathKind::Direct))
                .map(|p| &p.connection)
        }
    }
    /// The connection with this serial.
    fn connection_of(&self, serial: uuid::Uuid) -> Option<quinn::Connection> {
        if self.serial == serial {
            Some(self.connection.clone())
        } else {
            self.standby
                .as_ref()
                .filter(|p| p.serial == serial)
                .map(|p| p.connection.clone())
        }
    }
    fn has_direct(&self) -> bool {
        self.path(PathKind::Direct).is_some()
    }
    /// Makes the standby connection the primary one and the primary the standby.
    fn swap(&mut self) {
        let Some(standby) = self.standby.as_mut() else {
            return;
        };
        std::mem::swap(&mut self.serial, &mut standby.serial);
        std::mem::swap(&mut self.connection, &mut standby.connection);
        std::mem::swap(&mut self.sender, &mut standby.sender);
        std::mem::swap(&mut self.outgoing, &mut standby.outgoing);
        std::mem::swap(&mut self.direct, &mut standby.direct);
    }
    fn as_path(&self) -> Path {
        Path {
            serial: self.serial,
            connection: self.connection.clone(),
            sender: self.sender.clone(),
            outgoing: self.outgoing,
            direct: self.direct,
        }
    }
    /// Closes a duplicate connection after the peer has had time to finish its handshake;
    /// closing at once discards our buffered Hello and the peer would report a failure.
    fn close_soon(self: Box<Self>) {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            self.close();
        });
    }
}
enum NetworkEvent {
    Session(Box<Session>),
    Wire {
        id: String,
        serial: uuid::Uuid,
        message: proto::Envelope,
    },
    Closed {
        id: String,
        serial: uuid::Uuid,
    },
    DialFailed {
        id: String,
    },
    ManualDialFailed {
        address: SocketAddr,
        error: String,
    },
    /// The peer opened an extra stream; `stream` is what its first message asked for.
    Stream {
        id: String,
        serial: uuid::Uuid,
        stream: ExtraStream,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    },
    /// A display stream task ended on its own (peer finished, error or channel dropped).
    DisplayEnded {
        id: String,
        session_id: String,
        reason: String,
    },
    /// Dialing the host over a Wi-Fi Direct link failed.
    LinkDialFailed {
        id: String,
        link_id: String,
        error: String,
    },
    /// A measurement this device asked for finished.
    ProbeDone {
        id: String,
        probe: uuid::Uuid,
        sample: select::Sample,
    },
}
impl NetworkEvent {
    /// The peer whose message this is.
    fn sender(&self) -> Option<&str> {
        match self {
            Self::Wire { id, .. } | Self::Stream { id, .. } => Some(id),
            _ => None,
        }
    }
}

struct Actor {
    config: CoreConfig,
    id: String,
    hello: proto::DeviceInfo,
    endpoint: quinn::Endpoint,
    trust: TrustStore,
    advertisements: BTreeMap<String, Advertisement>,
    sessions: BTreeMap<String, Session>,
    dialing: HashSet<String>,
    manual_dialing: HashSet<SocketAddr>,
    retry_after: HashMap<String, Instant>,
    pending_pair: HashSet<String>,
    pair_requests: pairing::Requests,
    // Bounded history covers both received clipboard IDs and local watcher echoes.
    hashes: VecDeque<(Vec<u8>, Instant)>,
    ids: VecDeque<String>,
    snapshot: Arc<Mutex<Snapshot>>,
    events: mpsc::SyncSender<CoreEvent>,
    network_tx: async_mpsc::Sender<NetworkEvent>,
    network_rx: async_mpsc::Receiver<NetworkEvent>,
    mdns: Option<ServiceDaemon>,
    mdns_rx: Option<mdns_sd::Receiver<ServiceEvent>>,
    service_name: Option<String>,
    addresses: Vec<String>,
    addresses_checked: Instant,
    /// The endpoint is dual-stack and can reach IPv6 peers.
    ipv6: bool,
    /// This device's second-screen capability (`DISPLAY_HOST` or `DISPLAY_SINK`).
    display_role: i32,
    displays: DisplayRegistry,
    sync_registry: SyncRegistry,
    /// Data sync channels by channel ID.
    syncs: HashMap<String, ActiveSync>,
    /// Device ID → display session ID announced to the application and not yet stopped.
    display_owners: HashMap<String, String>,
    /// Recently ended display sessions: a stream for one of them is a race, not an attack.
    recent_displays: VecDeque<String>,
    /// Display and link lifecycle events the application has not had room for yet, oldest
    /// first. Unlike `Changed`, losing one would leave a session or a group that nobody runs.
    pending_events: VecDeque<CoreEvent>,
    link_support: LinkSupport,
    /// Device ID → the Wi-Fi Direct link with it, from proposal until it ends.
    links: HashMap<String, LinkState>,
    /// Device ID → no automatic link attempt before this time (the last one failed).
    link_backoff: HashMap<String, Instant>,
    /// Peer addresses seen on links; mDNS may report them too, but they are not redialed.
    link_ips: VecDeque<IpAddr>,
    /// Device ID → the path selection round in progress (docs/link-selection.md).
    selections: HashMap<String, Selection>,
    /// Device ID → where the last round ended and what it measured.
    outcomes: HashMap<String, select::Outcome>,
    /// Device ID → when the last round ended / the connection last changed path.
    last_round: HashMap<String, Instant>,
    last_switch: HashMap<String, Instant>,
    /// Device ID → consecutive ticks in which the second screen fell behind.
    degraded_ticks: HashMap<String, u32>,
    /// Device ID → a path the peer moved to before this device had that connection (the
    /// `PathSelect` overtook the connection's own setup), and when.
    pending_paths: HashMap<String, (PathKind, Instant)>,
}

impl Actor {
    fn new(
        config: CoreConfig,
        identity: Identity,
        trust: TrustStore,
        snapshot: Arc<Mutex<Snapshot>>,
        events: mpsc::SyncSender<CoreEvent>,
        displays: DisplayRegistry,
        sync_registry: SyncRegistry,
    ) -> Result<Self> {
        let id = identity.id();
        let endpoint = security::endpoint(&identity, config.listen_port)?;
        // Linux hosts a virtual display (KWin); Android shows one.
        let display_role = if config.platform == "linux" {
            DISPLAY_HOST
        } else {
            DISPLAY_SINK
        };
        let link_support = config.wifi_direct;
        let mut capabilities = vec![1, 2, display_role];
        if link_support.any() {
            capabilities.push(WIFI_DIRECT);
        }
        if config.data_sync {
            capabilities.push(DATA_SYNC);
        }
        let hello = proto::DeviceInfo {
            id: id.clone(),
            name: config.device_name.clone(),
            platform: platform_number(&config.platform),
            version: env!("CARGO_PKG_VERSION").into(),
            capabilities,
            protocol_version: proto::PROTOCOL_VERSION,
            link_roles: link_support.roles(),
            link_token: String::new(),
            // Filled in per connection.
            wired: false,
            place: Vec::new(),
            pairing_nonces: true,
        };
        let (network_tx, network_rx) = async_mpsc::channel(32);
        let local = endpoint.local_addr()?;
        let ipv6 = local.is_ipv6();
        let mut actor = Self {
            config,
            id,
            hello,
            endpoint,
            trust,
            advertisements: BTreeMap::new(),
            sessions: BTreeMap::new(),
            dialing: HashSet::new(),
            manual_dialing: HashSet::new(),
            retry_after: HashMap::new(),
            pending_pair: HashSet::new(),
            pair_requests: Default::default(),
            hashes: VecDeque::new(),
            ids: VecDeque::new(),
            snapshot,
            events,
            network_tx,
            network_rx,
            mdns: None,
            mdns_rx: None,
            service_name: None,
            addresses: local_addresses(local.port(), ipv6),
            addresses_checked: Instant::now(),
            ipv6,
            display_role,
            displays,
            sync_registry,
            syncs: HashMap::new(),
            display_owners: HashMap::new(),
            recent_displays: VecDeque::new(),
            pending_events: VecDeque::new(),
            link_support,
            links: HashMap::new(),
            link_backoff: HashMap::new(),
            link_ips: VecDeque::new(),
            selections: HashMap::new(),
            outcomes: HashMap::new(),
            last_round: HashMap::new(),
            last_switch: HashMap::new(),
            degraded_ticks: HashMap::new(),
            pending_paths: HashMap::new(),
        };
        if actor.config.discovery {
            let mdns = ServiceDaemon::new()?;
            let port = actor.endpoint.local_addr()?.port();
            let props = [
                ("id", actor.id.as_str()),
                ("name", actor.config.device_name.as_str()),
                ("platform", actor.config.platform.as_str()),
                ("version", "1"),
            ];
            let service = ServiceInfo::new(
                SERVICE_TYPE,
                &actor.id[..16],
                &format!("lava-{}.local.", &actor.id[..16]),
                "",
                port,
                &props[..],
            )?
            .enable_addr_auto();
            actor.service_name = Some(service.get_fullname().to_owned());
            mdns.register(service)?;
            actor.mdns_rx = Some(mdns.browse(SERVICE_TYPE)?);
            actor.mdns = Some(mdns);
        }
        {
            let mut snapshot = actor.snapshot.lock().unwrap();
            snapshot.running = true;
            snapshot.listen_port = actor.endpoint.local_addr()?.port();
        }
        actor.refresh();
        Ok(actor)
    }
    async fn run(
        &mut self,
        mut commands: async_mpsc::Receiver<Request>,
        mut shutdown: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<()> {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        let mut retry_events = tokio::time::interval(EVENT_RETRY);
        retry_events.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let incoming_limit = Arc::new(tokio::sync::Semaphore::new(MAX_PEERS));
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                request = commands.recv() => match request { Some(Request::OpenSync(request)) => self.open_sync(*request), Some(Request::Command(command)) => { if let Err(error) = self.command(command) { let fatal = error.is::<PersistenceFailure>(); self.error(error.to_string()); if fatal { break; } } }, None => break },
                incoming = self.endpoint.accept() => if let Some(incoming) = incoming {
                    if let Ok(permit) = incoming_limit.clone().try_acquire_owned() {
                        let hello = self.hello.clone();
                        let tx = self.network_tx.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Ok(Ok(connection)) = tokio::time::timeout(Duration::from_secs(10), incoming).await
                                && let Err(error) = serve_connection(connection, hello, None, false, None, None, tx).await { tracing::debug!(%error, "incoming session ended"); }
                        });
                    } else { incoming.refuse(); }
                },
                Some(event) = self.network_rx.recv() => {
                    let stranger = event.sender().is_some_and(|id| self.is_stranger(id));
                    if let Err(error) = self.network_event(event) {
                        let fatal = error.is::<PersistenceFailure>();
                        if stranger && !fatal {
                            // Anyone can cause these again and again.
                            tracing::debug!(%error, "rejected an unknown device");
                        } else {
                            self.error(error.to_string());
                        }
                        if fatal { break; }
                    }
                },
                _ = tick.tick() => self.tick(),
                _ = retry_events.tick(), if !self.pending_events.is_empty() => self.flush_events(),
            }
        }
        self.release_links();
        for session in self.sessions.values() {
            session.close();
        }
        self.endpoint.close(0u8.into(), b"service stopped");
        if let Some(mdns) = &self.mdns {
            if let Some(name) = &self.service_name {
                let _ = mdns.unregister(name);
            }
            let _ = mdns.shutdown();
        }
        self.snapshot.lock().unwrap().running = false;
        self.refresh();
        Ok(())
    }
    /// Neither trusted nor in a pairing the user started here.
    fn is_stranger(&self, id: &str) -> bool {
        !self.trust.devices.contains_key(id)
            && self
                .sessions
                .get(id)
                .and_then(|s| s.pairing.as_ref())
                .is_none_or(|p| p.unknown)
    }
    fn error(&self, message: String) {
        tracing::warn!(%message, "core error");
        self.snapshot.lock().unwrap().error = Some(message.clone());
        let _ = self.events.try_send(CoreEvent::Error { message });
    }
    fn refresh(&self) {
        let mut devices = BTreeMap::new();
        for (id, trusted) in &self.trust.devices {
            devices.insert(
                id.clone(),
                Device {
                    id: id.clone(),
                    name: trusted.name.clone(),
                    platform: trusted.platform.clone(),
                    state: "offline".into(),
                    trusted: true,
                    pairing_code: None,
                    text_enabled: trusted.allowed.contains(&1),
                    image_enabled: trusted.allowed.contains(&2),
                    sync_in_group: self.trust.member(id),
                    group_compatible: false,
                    display_supported: false,
                    display_enabled: trusted.allowed.contains(&self.display_role),
                    display_ready: false,
                    display_state: "idle".into(),
                    link: String::new(),
                    direct_supported: false,
                    direct_enabled: trusted.allowed.contains(&WIFI_DIRECT),
                    direct_ready: false,
                    direct_state: "idle".into(),
                    direct_frequency_mhz: 0,
                    prefer_direct: trusted.prefer_direct,
                    link_reason: String::new(),
                    lan_kbps: 0,
                    direct_kbps: 0,
                    lan_wired: false,
                    rtt_ms: 0,
                    data_sync_supported: false,
                    data_sync_enabled: trusted.data_sync,
                    data_sync_ready: false,
                },
            );
        }
        for (id, ad) in &self.advertisements {
            let device = devices.entry(id.clone()).or_insert(Device {
                id: id.clone(),
                name: ad.name.clone(),
                platform: ad.platform.clone(),
                state: "available".into(),
                trusted: false,
                pairing_code: None,
                text_enabled: true,
                image_enabled: true,
                sync_in_group: false,
                group_compatible: false,
                display_supported: false,
                display_enabled: false,
                display_ready: false,
                display_state: "idle".into(),
                link: String::new(),
                direct_supported: false,
                direct_enabled: false,
                direct_ready: false,
                direct_state: "idle".into(),
                direct_frequency_mhz: 0,
                prefer_direct: false,
                link_reason: String::new(),
                lan_kbps: 0,
                direct_kbps: 0,
                lan_wired: false,
                rtt_ms: 0,
                data_sync_supported: false,
                data_sync_enabled: false,
                data_sync_ready: false,
            });
            device.state = if self.dialing.contains(id) {
                "connecting"
            } else {
                "available"
            }
            .into();
        }
        for (id, session) in &self.sessions {
            let trusted = self.trust.devices.get(id);
            let allowed = trusted.map(|t| t.allowed.as_slice()).unwrap_or(&[1, 2]);
            let link = self.links.get(id);
            let outcome = self.outcomes.get(id);
            devices.insert(
                id.clone(),
                Device {
                    id: id.clone(),
                    name: session.info.name.clone(),
                    platform: platform_name(session.info.platform).into(),
                    // Until the nonces are exchanged there is no code to show.
                    state: if session.pairing.as_ref().is_some_and(|p| p.code().is_some()) {
                        "pairing"
                    } else if trusted.is_some() && session.remote_ready && session.pairing.is_none()
                    {
                        "connected"
                    } else {
                        "connecting"
                    }
                    .into(),
                    trusted: trusted.is_some(),
                    pairing_code: session
                        .pairing
                        .as_ref()
                        .and_then(|p| p.code().map(str::to_owned)),
                    text_enabled: allowed.contains(&1),
                    image_enabled: allowed.contains(&2),
                    sync_in_group: self.trust.member(id),
                    group_compatible: group_compatible(session, &self.trust.active_group_id),
                    display_supported: session
                        .info
                        .capabilities
                        .contains(&peer_display_role(self.display_role)),
                    display_enabled: allowed.contains(&self.display_role),
                    display_ready: self.display_allowed(id, session),
                    display_state: match session.display.as_ref().map(|d| d.phase) {
                        None if self.selections.get(id).is_some_and(|s| s.display.is_some()) => {
                            "requesting"
                        }
                        None => "idle",
                        Some(DisplayPhase::Active) => "active",
                        Some(_) => "requesting",
                    }
                    .into(),
                    link: if session.direct { "wifi_direct" } else { "lan" }.into(),
                    direct_supported: session.info.capabilities.contains(&WIFI_DIRECT)
                        && self.link_role(id, session).is_some(),
                    direct_enabled: allowed.contains(&WIFI_DIRECT),
                    direct_ready: self.link_allowed(id, session),
                    direct_state: match link.map(|l| l.phase) {
                        _ if session.direct => "up",
                        Some(LinkPhase::Up) => "standby",
                        None => "idle",
                        Some(_) => "connecting",
                    }
                    .into(),
                    direct_frequency_mhz: link.map_or(0, |l| l.frequency_mhz),
                    prefer_direct: trusted.is_some_and(|t| t.prefer_direct),
                    link_reason: outcome
                        .and_then(|o| o.reason)
                        .and_then(|r| serde_json::to_value(r).ok())
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default(),
                    lan_kbps: outcome.map_or(0, |o| o.lan_kbps),
                    direct_kbps: outcome.map_or(0, |o| o.direct_kbps),
                    lan_wired: session.local_wired || session.info.wired,
                    // Rounded so the snapshot does not change on every tick.
                    rtt_ms: (session.connection.rtt().as_millis().min(60_000) as u32).div_ceil(5)
                        * 5,
                    data_sync_supported: self.config.data_sync
                        && session.info.capabilities.contains(&DATA_SYNC),
                    data_sync_enabled: trusted.is_some_and(|t| t.data_sync),
                    data_sync_ready: self.sync_allowed(id, session),
                },
            );
        }
        let devices: Vec<_> = devices.into_values().collect();
        let mut snapshot = self.snapshot.lock().unwrap();
        if snapshot.devices != devices
            || snapshot.groups != self.trust.groups
            || snapshot.active_group_id != self.trust.active_group_id
            || snapshot.addresses != self.addresses
        {
            snapshot.addresses = self.addresses.clone();
            snapshot.devices = devices;
            snapshot.groups = self.trust.groups.clone();
            snapshot.active_group_id = self.trust.active_group_id.clone();
            let _ = self.events.try_send(CoreEvent::Changed);
        }
    }
    fn dial(&mut self, id: &str) -> Result<()> {
        if self.sessions.contains_key(id) || self.dialing.contains(id) {
            return Ok(());
        }
        ensure!(
            self.sessions.len() + self.dialing.len() + self.manual_dialing.len() < MAX_PEERS,
            "too many connections"
        );
        // mDNS is preferred; a saved manual address covers networks without multicast.
        let address = self
            .advertisements
            .get(id)
            .and_then(|a| a.addresses.first().copied())
            .or_else(|| self.trust.devices.get(id).and_then(|t| t.address))
            .context("device is not currently available")?;
        let connecting = self.endpoint.connect(address, "lava-connect.local")?;
        self.dialing.insert(id.into());
        let expected = id.to_string();
        let hello = self.hello.clone();
        let tx = self.network_tx.clone();
        tokio::spawn(async move {
            let result = async {
                let connection =
                    tokio::time::timeout(Duration::from_secs(10), connecting).await??;
                serve_connection(
                    connection,
                    hello,
                    Some(expected.clone()),
                    true,
                    None,
                    None,
                    tx.clone(),
                )
                .await
            }
            .await;
            // A session that was established ends with Ok and its Session event already
            // cleared `dialing`; reporting it here would clobber a newer dial to the same peer.
            if let Err(error) = result {
                tracing::debug!(%error, "outgoing connection failed");
                let _ = tx.send(NetworkEvent::DialFailed { id: expected }).await;
            }
        });
        self.refresh();
        Ok(())
    }
    /// Dials an address the user entered. The peer's ID is unknown until its TLS identity is
    /// seen, so the connection is authenticated only by the pairing that follows.
    fn dial_address(&mut self, address: &str) -> Result<()> {
        let address = parse_address(address)?;
        ensure!(
            address.is_ipv4() || self.ipv6,
            "IPv6 is not available on this device"
        );
        if self.manual_dialing.contains(&address) {
            return Ok(());
        }
        ensure!(
            self.sessions.len() + self.dialing.len() + self.manual_dialing.len() < MAX_PEERS,
            "too many connections"
        );
        let connecting = self.endpoint.connect(address, "lava-connect.local")?;
        self.manual_dialing.insert(address);
        let hello = self.hello.clone();
        let tx = self.network_tx.clone();
        tokio::spawn(async move {
            let result = async {
                let connection = tokio::time::timeout(Duration::from_secs(10), connecting)
                    .await
                    .context("connection timed out")??;
                serve_connection(
                    connection,
                    hello,
                    None,
                    true,
                    Some(address),
                    None,
                    tx.clone(),
                )
                .await
            }
            .await;
            // On success the Session event already cleared `manual_dialing`.
            if let Err(error) = result {
                let error = format!("{error:#}");
                let _ = tx
                    .send(NetworkEvent::ManualDialFailed { address, error })
                    .await;
            }
        });
        Ok(())
    }
    /// Saves the address a trusted peer was reached at, so it can be redialed after a restart.
    fn remember_address(&mut self, id: &str, address: SocketAddr) -> Result<()> {
        let Some(trusted) = self.trust.devices.get(id) else {
            return Ok(());
        };
        if trusted.address == Some(address) {
            return Ok(());
        }
        let old = self.trust.clone();
        self.trust.devices.get_mut(id).unwrap().address = Some(address);
        if let Err(error) = self.trust.save(&self.config.storage_dir) {
            self.trust = old;
            return Err(error);
        }
        Ok(())
    }
    fn begin_pair(&mut self, id: &str) -> Result<()> {
        let session = self.sessions.get_mut(id).context("not connected")?;
        if session.pairing.is_none() {
            if !session.info.pairing_nonces {
                let _ = session.send(Body::PairCancel(proto::PairCancel {}));
                bail!(
                    "{} runs an older Lava Connect that cannot pair securely; update it and pair again",
                    session.info.name
                );
            }
            self.pair_requests.expect(id, Instant::now());
            let mut pairing = Pairing::new(session.binding, &self.id, id);
            pairing.started_here = true;
            session.send(Body::PairRequest(pairing.request()))?;
            session.pairing = Some(pairing);
        }
        self.refresh();
        Ok(())
    }
    /// The peer asked to pair and no pairing is open: opens one, or refuses and closes the
    /// session. A peer that only knows the old code is refused too, since someone in the middle
    /// could make that one match and would ask for it.
    fn accept_pairing(&mut self, id: &str) -> Result<bool> {
        let now = Instant::now();
        let busy = self
            .sessions
            .values()
            .any(|s| s.pairing.as_ref().is_some_and(|p| p.unknown));
        let session = self.sessions.get_mut(id).context("not connected")?;
        let unknown =
            !self.trust.devices.contains_key(id) && !self.pair_requests.take_expected(id, now);
        // Without the peer's name: anyone can cause these.
        let refusal = if !session.info.pairing_nonces {
            "A device with an older Lava Connect asked to pair; update it and pair again"
        } else if unknown && (busy || !self.pair_requests.admit(now)) {
            "Refused a pairing request, because other devices are asking too; to pair, press Pair \
             or enter the other device's address on both devices"
        } else {
            let mut pairing = Pairing::new(session.binding, &self.id, id);
            pairing.unknown = unknown;
            if pairing.commits() {
                session.send(Body::PairRequest(pairing.request()))?;
            }
            session.pairing = Some(pairing);
            return Ok(true);
        };
        let _ = session.send(Body::PairCancel(proto::PairCancel {}));
        session.close();
        if self.pair_requests.report(refusal, now) {
            self.error(refusal.into());
        }
        Ok(false)
    }
    /// Tells the user when a session ends whose pairing they started and that never got a code.
    /// The other device may have refused it, which it can only show on its own screen.
    fn report_unanswered(&self, session: &Session) {
        if session
            .pairing
            .as_ref()
            .is_some_and(|p| p.started_here && p.code().is_none())
        {
            self.error(format!(
                "Pairing with {} did not start; press Pair or enter the other device's address on \
                 both devices",
                session.info.name
            ));
        }
    }
    fn finish_pair(&mut self, id: &str) -> Result<()> {
        let session = self.sessions.get(id).context("not connected")?;
        if session
            .pairing
            .as_ref()
            .is_some_and(|p| p.local_confirm && p.remote_confirm)
        {
            // Repairing a peer's lost trust must not re-enable capabilities the
            // local user previously disabled.
            let allowed = self
                .trust
                .devices
                .get(id)
                .map(|t| t.allowed.clone())
                .unwrap_or_else(|| vec![1, 2]);
            let address = session
                .manual_address
                .or_else(|| self.trust.devices.get(id).and_then(|t| t.address));
            let old_store = self.trust.clone();
            let new_peer = !self.trust.devices.contains_key(id);
            // Re-pairing keeps what was learned about the peer's paths.
            let (prefer_direct, data_sync, places) = self
                .trust
                .devices
                .get(id)
                .map(|t| (t.prefer_direct, t.data_sync, t.places.clone()))
                .unwrap_or_default();
            self.trust.devices.insert(
                id.to_string(),
                TrustedDevice {
                    name: session.info.name.clone(),
                    platform: platform_name(session.info.platform).into(),
                    allowed,
                    address,
                    prefer_direct,
                    data_sync,
                    places,
                },
            );
            if new_peer {
                self.trust
                    .groups
                    .iter_mut()
                    .find(|g| g.id == DEFAULT_GROUP_ID)
                    .unwrap()
                    .members
                    .push(id.to_owned());
            }
            if let Err(error) = self.trust.save(&self.config.storage_dir) {
                self.trust = old_store;
                session.close();
                return Err(error);
            }
            session.send(Body::Ready(ready_for(
                &self.trust,
                id,
                &session.info,
                self.config.data_sync,
            )))?;
            let session = self.sessions.get_mut(id).unwrap();
            session.pairing = None;
            self.pair_requests.forget(id);
            // The peer's Ready may take as long as on a new session.
            session.started = Instant::now();
        }
        self.refresh();
        Ok(())
    }
    /// Messages about the session itself: pairing, grants (`Ready`) and keepalive.
    fn session_wire(&mut self, id: &str, body: Option<Body>) -> Result<()> {
        let session = self.sessions.get_mut(id).unwrap();
        match body.context("empty protocol message")? {
            Body::PairRequest(request) => {
                if session.pairing.is_none() && !self.accept_pairing(id)? {
                    return Ok(());
                }
                let session = self.sessions.get_mut(id).unwrap();
                // A peer cannot reset confirmations or the code by requesting again.
                let pairing = session.pairing.as_mut().unwrap();
                if let Some(nonce) = pairing.peer_request(request)? {
                    session.send(Body::PairNonce(nonce))?;
                }
            }
            Body::PairNonce(nonce) => {
                let pairing = session
                    .pairing
                    .as_mut()
                    .context("unexpected pairing nonce")?;
                if let Some(nonce) = pairing.peer_nonce(nonce)? {
                    session.send(Body::PairNonce(nonce))?;
                }
            }
            Body::PairConfirm(_) => {
                let pairing = session
                    .pairing
                    .as_mut()
                    .filter(|p| p.code().is_some())
                    .context("unexpected pairing confirmation")?;
                pairing.remote_confirm = true;
            }
            Body::PairCancel(_) => {
                session.close();
            }
            Body::Ready(ready) => {
                let allowed = known_grants(ready.allowed)?;
                ensure!(
                    ready.clipboard_group_ids.len() <= 1,
                    "too many active groups"
                );
                for group_id in &ready.clipboard_group_ids {
                    validate_group_id(group_id)?;
                }
                ensure!(
                    ready.clipboard_groups_supported || ready.clipboard_group_ids.is_empty(),
                    "invalid group negotiation"
                );
                session.remote_ready = true;
                session.remote_allowed = allowed;
                session.remote_groups = ready.clipboard_group_ids;
                session.remote_groups_supported = ready.clipboard_groups_supported;
            }
            Body::Clipboard(_) => unreachable!("routed to receive_clipboard"),
            Body::Hello(_) => bail!("duplicate hello"),
            Body::Ping(_) => {}
            Body::DisplayRequest(_) | Body::DisplayStop(_) => {
                unreachable!("routed to display_wire")
            }
            Body::LinkPropose(_)
            | Body::LinkAccept(_)
            | Body::LinkHostReady(_)
            | Body::LinkClose(_)
            | Body::PathSelect(_) => unreachable!("routed to link_wire"),
        }
        Ok(())
    }
    /// Service messages need a paired, trusted peer; from anyone else they close the session.
    fn require_paired(&self, id: &str, service: &str) -> Result<()> {
        let session = &self.sessions[id];
        if session.pairing.is_some() || !self.trust.devices.contains_key(id) {
            session.close();
            bail!("{service} message from an unpaired device");
        }
        Ok(())
    }
    /// Closes the session with `id` if `result` is an error, and passes it on.
    fn close_on_error(&self, id: &str, result: Result<()>) -> Result<()> {
        if result.is_err()
            && let Some(session) = self.sessions.get(id)
        {
            session.close();
        }
        result
    }
    fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::CreateGroup { name } => {
                self.add_group(uuid::Uuid::new_v4().to_string(), name)?;
            }
            Command::JoinGroup { group_id, name } => {
                self.add_group(group_id, name)?;
            }
            Command::SelectGroup { group_id } => self.select_group(group_id)?,
            Command::DeleteGroup { group_id } => self.delete_group(group_id)?,
            Command::SetGroupMember {
                group_id,
                device_id,
                enabled,
            } => self.set_group_member(group_id, device_id, enabled)?,
            Command::MarkClipboardApplied { content_hash } => {
                self.mark_clipboard_applied(content_hash)?
            }
            Command::ConnectAddress { device_id, address } => {
                ensure!(
                    valid_id(&device_id) && device_id != self.id,
                    "invalid device ID"
                );
                let address: SocketAddr = address.parse()?;
                ensure!(address.is_ipv4(), "v0.1 address must be IPv4");
                self.advertisements.insert(
                    device_id,
                    Advertisement {
                        name: "Manual address".into(),
                        platform: "unknown".into(),
                        addresses: vec![address],
                    },
                );
            }
            Command::AddAddress { address } => self.dial_address(&address)?,
            Command::Pair { device_id } => {
                if self.sessions.contains_key(&device_id) {
                    self.begin_pair(&device_id)?;
                } else {
                    self.pair_requests.expect(&device_id, Instant::now());
                    self.dial(&device_id)?;
                    self.pending_pair.insert(device_id);
                }
            }
            Command::ConfirmPair {
                device_id,
                pairing_code,
            } => {
                let session = self
                    .sessions
                    .get_mut(&device_id)
                    .context("device disconnected")?;
                let pairing = session
                    .pairing
                    .as_mut()
                    .context("no pending pairing request")?;
                ensure!(
                    pairing.code() == Some(pairing_code.as_str()),
                    "pairing session changed; compare the current code again"
                );
                pairing.local_confirm = true;
                session.send(Body::PairConfirm(proto::PairConfirm {}))?;
                self.finish_pair(&device_id)?;
            }
            Command::CancelPair { device_id } => {
                self.pair_requests.forget(&device_id);
                self.pending_pair.remove(&device_id);
                if let Some(session) = self.sessions.remove(&device_id) {
                    let _ = session.send(Body::PairCancel(proto::PairCancel {}));
                    session.close();
                }
            }
            Command::Unpair { device_id } => {
                let old = self.trust.clone();
                self.trust.devices.remove(&device_id);
                for group in &mut self.trust.groups {
                    group.members.retain(|id| id != &device_id);
                }
                if let Err(error) = self.trust.save(&self.config.storage_dir) {
                    self.trust = old;
                    return Err(error);
                }
                self.pending_pair.remove(&device_id);
                self.pair_requests.forget(&device_id);
                self.retry_after.remove(&device_id);
                if let Some(session) = self.sessions.remove(&device_id) {
                    session.close();
                }
            }
            Command::SetCapability {
                device_id,
                capability,
                enabled,
            } => {
                ensure!(
                    [1, 2, self.display_role].contains(&capability)
                        || (capability == WIFI_DIRECT && self.link_support.any())
                        // Turning it off always works, so a grant stored by a build that
                        // announced DATA_SYNC can still be withdrawn by one that does not.
                        || (capability == DATA_SYNC && (self.config.data_sync || !enabled)),
                    "unsupported capability"
                );
                let trusted = self
                    .trust
                    .devices
                    .get_mut(&device_id)
                    .context("device is not trusted")?;
                let old = trusted.clone();
                if capability == DATA_SYNC {
                    // Its own field, not `allowed`: see `TrustedDevice::data_sync`.
                    trusted.data_sync = enabled;
                } else {
                    trusted.allowed.retain(|v| *v != capability);
                    if enabled {
                        trusted.allowed.push(capability);
                    }
                }
                if let Err(error) = self.trust.save(&self.config.storage_dir) {
                    self.trust.devices.insert(device_id, old);
                    return Err(error);
                }
                if let Some(session) = self.sessions.get(&device_id) {
                    session.send(Body::Ready(ready_for(
                        &self.trust,
                        &device_id,
                        &session.info,
                        self.config.data_sync,
                    )))?;
                }
            }
            Command::SendClipboard { mime_type, data } => self.send_clipboard(mime_type, data)?,
            Command::RequestDisplay { device_id, params } => {
                self.request_display(device_id, params)?
            }
            Command::AcceptDisplay {
                device_id,
                session_id,
                width,
                height,
                refresh_hz,
            } => self.accept_display(device_id, session_id, width, height, refresh_hz)?,
            Command::RejectDisplay {
                device_id,
                session_id,
                reason,
            } => {
                if self.display_session(&device_id) == Some(session_id.as_str()) {
                    self.end_display(&device_id, &reason, true);
                }
            }
            Command::StopDisplay { device_id } => {
                self.end_display(&device_id, "stopped", true);
            }
            Command::StartLink { device_id } => self.start_link(&device_id, true)?,
            Command::SetPreferDirect { device_id, enabled } => {
                let trusted = self
                    .trust
                    .devices
                    .get_mut(&device_id)
                    .context("device is not trusted")?;
                let old = trusted.prefer_direct;
                trusted.prefer_direct = enabled;
                if let Err(error) = self.trust.save(&self.config.storage_dir) {
                    self.trust
                        .devices
                        .get_mut(&device_id)
                        .unwrap()
                        .prefer_direct = old;
                    return Err(error);
                }
            }
            Command::StopLink { device_id } => self.end_link(&device_id, "stopped", true, false),
            Command::LinkPrepared {
                link_id,
                address,
                frequency_mhz,
            } => self.link_prepared(&link_id, &address, frequency_mhz)?,
            Command::LinkJoined { link_id } => self.link_joined(&link_id)?,
            Command::LinkFailed { link_id, reason } => self.link_failed(&link_id, &reason),
        }
        self.reconcile_links();
        self.reconcile_displays();
        self.reconcile_syncs();
        self.refresh();
        Ok(())
    }
    /// Reconciles and publishes state after a network event that returns early.
    fn after_network_change(&mut self) {
        self.reconcile_links();
        self.reconcile_displays();
        self.reconcile_syncs();
        self.refresh();
    }
    /// Moves everything onto the connection of `kind`, if there is one. `notify`: this device
    /// decided, so tell the peer to do the same.
    fn select_path(&mut self, id: &str, kind: PathKind, notify: bool) {
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        if session.kind() == kind {
            return;
        }
        if session.path(kind).is_none() {
            if !notify {
                // Apply it once the connection is registered.
                self.pending_paths
                    .insert(id.to_owned(), (kind, Instant::now()));
            }
            return;
        }
        if notify {
            // Sent on the connection being left; the peer accepts messages on either.
            let _ = session.send(Body::PathSelect(proto::PathSelect {
                direct: kind == PathKind::Direct,
            }));
        }
        session.swap();
        tracing::info!(?kind, "connection moved");
        self.path_changed(id);
    }
    /// The primary connection changed: restart the settling time and let a running second
    /// screen follow.
    fn path_changed(&mut self, id: &str) {
        self.last_switch.insert(id.to_owned(), Instant::now());
        self.degraded_ticks.remove(id);
        self.display_follow_connection(id);
    }
    /// Queues a display, link or data sync lifecycle event. It is delivered in order, retried while the
    /// application's queue is full rather than dropped.
    fn reliable_event(&mut self, event: CoreEvent) {
        if self.pending_events.len() >= MAX_PENDING_EVENTS {
            // The application has stopped reading; it will not run these sessions anyway.
            tracing::warn!("lifecycle event dropped: application is not reading events");
            return;
        }
        self.pending_events.push_back(event);
        self.flush_events();
    }
    fn flush_events(&mut self) {
        while let Some(event) = self.pending_events.pop_front() {
            match self.events.try_send(event) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(event)) => {
                    self.pending_events.push_front(event);
                    break;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    self.pending_events.clear();
                    break;
                }
            }
        }
    }
    fn network_event(&mut self, event: NetworkEvent) -> Result<()> {
        match event {
            NetworkEvent::Session(session) => {
                let id = session.id.clone();
                let manual = session.manual_address;
                let trusted = self.trust.devices.contains_key(&id);
                self.dialing.remove(&id);
                if let Some(address) = manual {
                    self.manual_dialing.remove(&address);
                }
                let mut session = session;
                session.direct = match self.link_session(&session) {
                    LinkSession::Plain => false,
                    LinkSession::Link => true,
                    LinkSession::Stale => {
                        session.close();
                        return Ok(());
                    }
                };
                let mut standby = None;
                if let Some(existing) = self.sessions.get_mut(&id) {
                    // Both peers may dial each other (e.g. both saved the other's address).
                    // Both sides keep the connection opened by the lower device ID, so they
                    // converge on the same one. The rule must not depend on local state such
                    // as trust, which the two sides can see differently (one side forgot the
                    // other): each would then close a different connection and drop both.
                    // Never replace an active pairing.
                    let preferred = self.id.as_str().min(id.as_str());
                    let local = self.id.as_str();
                    let initiator = |outgoing: bool| if outgoing { local } else { id.as_str() };
                    let wins = |new: bool, old: bool| {
                        initiator(new) == preferred && initiator(old) != preferred
                    };
                    // The connection a Wi-Fi Direct link was brought up for joins as the
                    // standby until the selection moves to it; both sides recognise it by the
                    // same token. A LAN connection made while the direct link is in use becomes
                    // the standby too, ready to fall back to.
                    let as_standby = session.direct
                        || (existing.direct
                            && existing.standby.as_ref().is_none_or(|old| {
                                !old.direct && wins(session.outgoing, old.outgoing)
                            }));
                    if as_standby {
                        if let Some(old) = existing.standby.replace(session.as_path()) {
                            old.close_soon();
                        }
                        if let Some(address) = manual.filter(|_| trusted) {
                            self.remember_address(&id, address)?;
                        }
                        if session.direct {
                            self.link_up(&id);
                        }
                        if let Some((kind, at)) = self.pending_paths.remove(&id)
                            && at.elapsed() < Duration::from_secs(5)
                        {
                            self.select_path(&id, kind, false);
                        }
                        self.after_network_change();
                        return Ok(());
                    }
                    let replace = existing.pairing.is_none()
                        && !existing.direct
                        && wins(session.outgoing, existing.outgoing);
                    if !replace {
                        session.close_soon();
                        // The user entered the address of a device that is already connected:
                        // keep the address for a trusted peer, or pair over the existing session
                        // and save the address once pairing completes.
                        match manual {
                            Some(address) if trusted => self.remember_address(&id, address)?,
                            Some(address) => {
                                if let Some(existing) = self.sessions.get_mut(&id) {
                                    existing.manual_address = Some(address);
                                }
                                self.begin_pair(&id)?;
                            }
                            None => {}
                        }
                        self.refresh();
                        return Ok(());
                    }
                    if let Some(mut old) = self.sessions.remove(&id) {
                        // The standby connection belongs to the device, not to the one replaced.
                        standby = old.standby.take();
                        old.close();
                    }
                } else if self.sessions.len() >= MAX_PEERS {
                    session.close();
                    return Ok(());
                }
                if trusted {
                    if let Some(address) = manual {
                        self.remember_address(&id, address)?;
                    }
                    session.send(Body::Ready(ready_for(
                        &self.trust,
                        &id,
                        &session.info,
                        self.config.data_sync,
                    )))?;
                }
                let direct = session.direct;
                let mut session = *session;
                session.standby = standby;
                self.sessions.insert(id.clone(), session);
                if direct {
                    self.link_up(&id);
                }
                self.retry_after.remove(&id);
                if self.pending_pair.remove(&id) || (manual.is_some() && !trusted) {
                    self.begin_pair(&id)?;
                }
            }
            NetworkEvent::Wire {
                id,
                serial,
                message,
            } => {
                if !self.sessions.get(&id).is_some_and(|s| s.owns(serial)) {
                    return Ok(());
                }
                // Control-stream messages, by service. A message the service rejects closes
                // the session.
                match message.body {
                    Some(body @ (Body::DisplayRequest(_) | Body::DisplayStop(_))) => {
                        self.require_paired(&id, "display")?;
                        let result = self.display_wire(&id, body);
                        self.close_on_error(&id, result)?;
                    }
                    Some(
                        body @ (Body::LinkPropose(_)
                        | Body::LinkAccept(_)
                        | Body::LinkHostReady(_)
                        | Body::LinkClose(_)
                        | Body::PathSelect(_)),
                    ) => {
                        self.require_paired(&id, "link")?;
                        let result = match body {
                            Body::PathSelect(select) => {
                                let kind = if select.direct {
                                    PathKind::Direct
                                } else {
                                    PathKind::Lan
                                };
                                self.select_path(&id, kind, false);
                                Ok(())
                            }
                            body => self.link_wire(&id, body),
                        };
                        self.close_on_error(&id, result)?;
                    }
                    Some(Body::Clipboard(payload)) => {
                        let result = self.receive_clipboard(&id, payload);
                        self.close_on_error(&id, result)?;
                        self.finish_pair(&id)?;
                    }
                    body => {
                        let result = self.session_wire(&id, body);
                        self.close_on_error(&id, result)?;
                        self.finish_pair(&id)?;
                    }
                }
            }
            NetworkEvent::Closed { id, serial } => {
                if let Some(session) = self.sessions.get_mut(&id) {
                    if session.serial == serial {
                        if session.standby.is_some() {
                            // Carry on over the other connection at once.
                            session.swap();
                            session.standby = None;
                            self.path_changed(&id);
                        } else if let Some(session) = self.sessions.remove(&id) {
                            self.report_unanswered(&session);
                        }
                    } else if session.standby.as_ref().is_some_and(|p| p.serial == serial) {
                        session.standby = None;
                    }
                }
            }
            NetworkEvent::DialFailed { id } => {
                self.dialing.remove(&id);
                self.pending_pair.remove(&id);
                if !self.advertisements.contains_key(&id) {
                    self.retry_after.insert(id, Instant::now() + ADDRESS_RETRY);
                }
            }
            NetworkEvent::ManualDialFailed { address, error } => {
                self.manual_dialing.remove(&address);
                self.error(format!("Unable to connect to {address}: {error}"));
            }
            NetworkEvent::Stream {
                id,
                serial,
                stream,
                send,
                recv,
            } => self.extra_stream(id, serial, stream, send, recv)?,
            NetworkEvent::DisplayEnded {
                id,
                session_id,
                reason,
            } => {
                if self.display_session(&id) == Some(session_id.as_str()) {
                    self.end_display(&id, &reason, true);
                }
            }
            NetworkEvent::ProbeDone { id, probe, sample } => self.probe_done(&id, probe, sample),
            NetworkEvent::LinkDialFailed { id, link_id, error } => {
                if self
                    .links
                    .get(&id)
                    .is_some_and(|l| l.link_id == link_id && l.phase == LinkPhase::Connecting)
                {
                    self.end_link(
                        &id,
                        &format!("cannot connect over the link: {error}"),
                        true,
                        true,
                    );
                }
            }
        }
        self.after_network_change();
        Ok(())
    }
    fn tick(&mut self) {
        // Interface addresses rarely change; enumerating them every tick wastes battery.
        if self.addresses_checked.elapsed() >= ADDRESS_REFRESH {
            self.addresses_checked = Instant::now();
            self.addresses = local_addresses(self.snapshot.lock().unwrap().listen_port, self.ipv6);
        }
        if let Some(rx) = &self.mdns_rx {
            for _ in 0..64 {
                let Ok(event) = rx.try_recv() else {
                    break;
                };
                match event {
                    ServiceEvent::ServiceResolved(info) => {
                        let Some(id) = info.get_property_val_str("id") else {
                            continue;
                        };
                        if !valid_id(id)
                            || id == self.id
                            || info.get_property_val_str("version") != Some("1")
                        {
                            continue;
                        }
                        if self.advertisements.len() >= 64 && !self.advertisements.contains_key(id)
                        {
                            continue;
                        }
                        // IPv4 first: it is what most LANs route. IPv6 covers IPv6-only peers;
                        // a link-local address is only usable on the interface it came from.
                        let port = info.get_port();
                        let mut addresses: Vec<_> = info
                            .get_addresses_v4()
                            .into_iter()
                            .map(|ip| SocketAddr::new(ip.into(), port))
                            .collect();
                        if self.ipv6 {
                            addresses.extend(info.get_addresses().iter().filter_map(|ip| {
                                let ScopedIp::V6(v6) = ip else { return None };
                                let ip = *v6.addr();
                                let scope = if ip.is_unicast_link_local() {
                                    v6.scope_id().index
                                } else {
                                    0
                                };
                                Some(SocketAddr::V6(SocketAddrV6::new(ip, port, 0, scope)))
                            }));
                        }
                        // An address on a Wi-Fi Direct link stops working when the link ends.
                        addresses.retain(|a| !self.link_ips.contains(&a.ip().to_canonical()));
                        if addresses.is_empty() {
                            continue;
                        }
                        self.advertisements.insert(
                            id.to_owned(),
                            Advertisement {
                                name: info
                                    .get_property_val_str("name")
                                    .unwrap_or("Unknown device")
                                    .chars()
                                    .take(128)
                                    .collect(),
                                platform: info
                                    .get_property_val_str("platform")
                                    .unwrap_or("unknown")
                                    .chars()
                                    .take(16)
                                    .collect(),
                                addresses,
                            },
                        );
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        self.advertisements
                            .retain(|id, _| !fullname.starts_with(&id[..16]));
                    }
                    _ => {}
                }
            }
        }
        let expired: Vec<_> = self
            .sessions
            .iter()
            .filter(|(id, s)| match &s.pairing {
                Some(pairing) => pairing.expired(),
                None => {
                    (!self.trust.devices.contains_key(*id) || !s.remote_ready)
                        && s.started.elapsed() > pairing::TIMEOUT
                }
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            if let Some(session) = self.sessions.remove(&id) {
                session.close();
                self.report_unanswered(&session);
            }
        }
        for session in self.sessions.values() {
            let _ = session.send(Body::Ping(proto::Ping {}));
        }
        self.expire_display_setups();
        self.watch_paths();
        self.reconcile_links();
        self.reconcile_displays();
        self.reconcile_syncs();
        let now = Instant::now();
        let reconnect: Vec<_> = self
            .trust
            .devices
            .iter()
            .filter(|(id, trusted)| {
                if self.sessions.contains_key(*id)
                    || self.retry_after.get(*id).is_some_and(|at| *at > now)
                {
                    return false;
                }
                // Advertised peers: only the lower ID dials, so they do not race. A peer
                // known only by a saved address may not know ours, so always dial it.
                if self.advertisements.contains_key(*id) {
                    self.id < **id
                } else {
                    trusted.address.is_some()
                }
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in reconnect {
            if let Err(error) = self.dial(&id) {
                tracing::debug!(%error, "reconnect deferred");
                // A saved address that cannot be dialed at all (e.g. IPv6 after the endpoint
                // fell back to IPv4 only) fails before any DialFailed; back off the same way.
                if !self.advertisements.contains_key(&id) {
                    self.retry_after.insert(id, now + ADDRESS_RETRY);
                }
            }
        }
        self.refresh();
    }
}

/// Capabilities this core understands in a peer's `Ready.allowed`.
const KNOWN_GRANTS: [i32; 6] = [1, 2, DISPLAY_HOST, DISPLAY_SINK, WIFI_DIRECT, DATA_SYNC];
/// Most values a peer's `Ready.allowed` may carry.
const MAX_GRANTS: usize = 16;

/// The grants of a peer's `Ready` that this core understands. Unknown values are dropped rather
/// than rejected, so a newer peer can add a capability without breaking the connection.
fn known_grants(mut allowed: Vec<i32>) -> Result<Vec<i32>> {
    ensure!(allowed.len() <= MAX_GRANTS, "invalid permissions");
    allowed.retain(|c| KNOWN_GRANTS.contains(c));
    Ok(allowed)
}

/// `peer` is the peer's Hello: second-screen, Wi-Fi Direct and data sync grants are only sent
/// to peers that announced the matching capability: older peers close the connection on values
/// in `Ready.allowed` they do not know. `data_sync`: this device announces `DATA_SYNC`.
fn ready_for(
    trust: &TrustStore,
    id: &str,
    peer: &proto::DeviceInfo,
    data_sync: bool,
) -> proto::Ready {
    let trusted = &trust.devices[id];
    let mut allowed: Vec<i32> = trusted
        .allowed
        .iter()
        .copied()
        .filter(|c| match *c {
            DISPLAY_HOST => peer.capabilities.contains(&DISPLAY_SINK),
            DISPLAY_SINK => peer.capabilities.contains(&DISPLAY_HOST),
            WIFI_DIRECT => peer.capabilities.contains(&WIFI_DIRECT),
            // Granted through `TrustedDevice::data_sync` only.
            DATA_SYNC => false,
            _ => true,
        })
        .collect();
    if data_sync && trusted.data_sync && peer.capabilities.contains(&DATA_SYNC) {
        allowed.push(DATA_SYNC);
    }
    proto::Ready {
        allowed,
        clipboard_groups_supported: true,
        clipboard_group_ids: if trust.member(id) {
            vec![trust.active_group_id.clone()]
        } else {
            Vec::new()
        },
    }
}

/// Parses an address as entered by the user: `ip`, `ip:port`, `ipv6`, `[ipv6]:port`, with an
/// optional IPv6 zone (`fe80::1%wlan0` or `%3`). A missing port means `DEFAULT_PORT`.
fn parse_address(input: &str) -> Result<SocketAddr> {
    const HINT: &str =
        "enter an IP address such as 192.168.1.20, 192.168.1.20:45893 or [2001:db8::1]:45893";
    let input = input.trim();
    let (host, port) = if let Some(rest) = input.strip_prefix('[') {
        let (host, rest) = rest.split_once(']').context(HINT)?;
        let port = match rest {
            "" => None,
            rest => Some(rest.strip_prefix(':').context(HINT)?),
        };
        (host, port)
    } else if input.matches(':').count() == 1 {
        // Exactly one colon is IPv4 with a port; IPv6 always has at least two.
        let (host, port) = input.split_once(':').unwrap();
        (host, Some(port))
    } else {
        (input, None)
    };
    let port = match port {
        Some(port) => port
            .parse::<u16>()
            .ok()
            .filter(|p| *p != 0)
            .context("port must be 1–65535")?,
        None => DEFAULT_PORT,
    };
    let (ip, zone) = match host.split_once('%') {
        Some((ip, zone)) => (ip, Some(zone)),
        None => (host, None),
    };
    let ip: IpAddr = ip.parse().context(HINT)?;
    // `::ffff:a.b.c.d` is an IPv4 peer.
    let ip = ip.to_canonical();
    let address = match ip {
        IpAddr::V4(ip) => {
            ensure!(zone.is_none(), "only IPv6 addresses take a %zone");
            ensure!(
                !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast(),
                "address must belong to a single device"
            );
            SocketAddr::new(ip.into(), port)
        }
        IpAddr::V6(ip) => {
            ensure!(
                !ip.is_unspecified() && !ip.is_multicast(),
                "address must belong to a single device"
            );
            let scope = match zone {
                Some(zone) => interface_index(zone)?,
                None => 0,
            };
            ensure!(
                !ip.is_unicast_link_local() || scope != 0,
                "a link-local IPv6 address needs its interface, e.g. fe80::1%wlan0"
            );
            SocketAddr::V6(SocketAddrV6::new(ip, port, 0, scope))
        }
    };
    Ok(address)
}

/// Resolves an IPv6 zone given as an interface name or index.
fn interface_index(zone: &str) -> Result<u32> {
    if let Ok(index) = zone.parse::<u32>() {
        return Ok(index);
    }
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .find(|interface| interface.name == zone)
        .and_then(|interface| interface.index)
        .with_context(|| format!("unknown network interface {zone}"))
}

/// This device's addresses with `port`, shown so the user can enter one elsewhere: IPv4 first,
/// then routable IPv6. Link-local IPv6 is omitted because its zone only makes sense locally.
fn local_addresses(port: u16, ipv6: bool) -> Vec<String> {
    let mut addresses: Vec<SocketAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|interface| !interface.is_loopback())
        .filter_map(|interface| match interface.ip() {
            IpAddr::V4(ip) if !ip.is_link_local() => Some(SocketAddr::new(ip.into(), port)),
            IpAddr::V6(ip) if ipv6 && !ip.is_unicast_link_local() && !ip.is_loopback() => {
                Some(SocketAddr::new(ip.into(), port))
            }
            _ => None,
        })
        .collect();
    addresses.sort_by_key(|address| (address.is_ipv6(), *address));
    addresses.dedup();
    addresses.into_iter().map(|a| a.to_string()).collect()
}

fn platform_number(platform: &str) -> i32 {
    if platform == "android" { 1 } else { 2 }
}
fn platform_name(platform: i32) -> &'static str {
    match platform {
        1 => "android",
        2 => "linux",
        _ => "unknown",
    }
}
fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|v| v.is_ascii_hexdigit() && !v.is_ascii_uppercase())
}

async fn write_frame(stream: &mut quinn::SendStream, message: &proto::Envelope) -> Result<()> {
    let bytes = message.encode_to_vec();
    ensure!(
        bytes.len() <= proto::MAX_FRAME_BYTES,
        "protocol frame too large"
    );
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await?;
    Ok(())
}
async fn read_frame(stream: &mut quinn::RecvStream) -> Result<proto::Envelope> {
    let length = stream.read_u32().await? as usize;
    ensure!(
        length > 0 && length <= proto::MAX_FRAME_BYTES,
        "invalid protocol frame length"
    );
    let mut bytes = vec![0u8; length];
    stream.read_exact(&mut bytes).await?;
    Ok(proto::Envelope::decode(bytes.as_slice())?)
}
async fn serve_connection(
    connection: quinn::Connection,
    hello: proto::DeviceInfo,
    expected: Option<String>,
    outgoing: bool,
    manual_address: Option<SocketAddr>,
    link_token: Option<String>,
    tx: async_mpsc::Sender<NetworkEvent>,
) -> Result<()> {
    let handshake = async {
        let certs = connection
            .peer_identity()
            .context("missing peer certificate")?
            .downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
            .map_err(|_| anyhow::anyhow!("invalid peer identity"))?;
        ensure!(certs.len() == 1, "identity must have one certificate");
        let id = fingerprint(certs[0].as_ref());
        if let Some(expected) = expected {
            ensure!(id == expected, "device fingerprint changed");
        }
        ensure!(id != hello.id, "cannot connect to self");
        let (wired, place) = netinfo::context(connection.local_ip());
        let hello = proto::DeviceInfo {
            wired,
            place,
            ..hello
        };
        let (mut send, mut recv) = if outgoing {
            connection.open_bi().await?
        } else {
            connection.accept_bi().await?
        };
        write_frame(
            &mut send,
            &proto::Envelope {
                body: Some(Body::Hello(hello.clone())),
            },
        )
        .await?;
        let message = read_frame(&mut recv).await?;
        let Some(Body::Hello(info)) = message.body else {
            bail!("expected device hello");
        };
        ensure!(
            info.id == id,
            "hello fingerprint does not match TLS identity"
        );
        ensure!(
            info.protocol_version == proto::PROTOCOL_VERSION,
            "unsupported protocol version"
        );
        ensure!(
            info.name.len() <= 128
                && !info.name.trim().is_empty()
                && info.version.len() <= 32
                && info.capabilities.len() <= 32
                && info.link_roles.len() <= 4
                && (info.link_token.is_empty() || link::valid_token(&info.link_token))
                && info.place.len() <= 32,
            "invalid device hello"
        );
        let binding = security::session_binding(&connection)?;
        Ok::<_, anyhow::Error>((id, info, binding, send, recv, hello.wired, hello.place))
    };
    let handshake = tokio::time::timeout(Duration::from_secs(10), handshake).await;
    let (id, info, binding, mut send, mut recv, local_wired, local_place) = match handshake {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
            connection.close(1u8.into(), b"handshake rejected");
            return Err(error.context("handshake failed"));
        }
        Err(_) => {
            connection.close(1u8.into(), b"handshake rejected");
            bail!("handshake timed out");
        }
    };
    let serial = uuid::Uuid::new_v4();
    let link_token = if outgoing {
        link_token
    } else {
        Some(info.link_token.clone()).filter(|t| !t.is_empty())
    };
    let (sender, mut messages) = async_mpsc::channel(4);
    tx.send(NetworkEvent::Session(Box::new(Session {
        id: id.clone(),
        serial,
        info,
        connection: connection.clone(),
        sender,
        binding,
        pairing: None,
        remote_ready: false,
        remote_allowed: Vec::new(),
        remote_groups: Vec::new(),
        remote_groups_supported: false,
        started: Instant::now(),
        outgoing,
        manual_address,
        display: None,
        link_token,
        direct: false,
        standby: None,
        local_wired,
        local_place,
        probe_served: None,
    })))
    .await?;
    // Clipboard and pings must not wait behind video on the display stream.
    let _ = send.set_priority(1);
    let streams = streams::accept_streams(&connection, &id, serial, &tx);
    let writer = async {
        while let Some(message) = messages.recv().await {
            tokio::time::timeout(Duration::from_secs(20), write_frame(&mut send, &message))
                .await??;
        }
        Ok::<(), anyhow::Error>(())
    };
    let reader = async {
        loop {
            // A partial frame must not indefinitely hold a session/large allocation.
            let message =
                tokio::time::timeout(Duration::from_secs(60), read_frame(&mut recv)).await??;
            tx.send(NetworkEvent::Wire {
                id: id.clone(),
                serial,
                message,
            })
            .await?;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {
        result = writer => { if let Err(error) = result { tracing::debug!(%error, "writer closed"); } },
        result = reader => { if let Err(error) = result { tracing::debug!(%error, "reader closed"); } },
        result = streams => { if let Err(error) = result { tracing::debug!(%error, "extra stream rejected"); } },
        _ = connection.closed() => {}
    }
    connection.close(0u8.into(), b"session ended");
    let _ = tx.send(NetworkEvent::Closed { id, serial }).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grants_are_only_sent_to_peers_that_announced_the_capability() {
        let mut trust = TrustStore::default();
        trust.devices.insert(
            "peer".into(),
            TrustedDevice {
                name: "Peer".into(),
                platform: "android".into(),
                allowed: vec![1, 2, DISPLAY_HOST],
                address: None,
                prefer_direct: false,
                data_sync: false,
                places: Vec::new(),
            },
        );
        let peer = |capabilities: Vec<i32>| proto::DeviceInfo {
            capabilities,
            ..Default::default()
        };
        // A v0.1 peer closes the connection on unknown values in Ready.allowed.
        assert_eq!(
            ready_for(&trust, "peer", &peer(vec![1, 2]), false).allowed,
            vec![1, 2]
        );
        assert_eq!(
            ready_for(&trust, "peer", &peer(vec![1, 2, DISPLAY_SINK]), false).allowed,
            vec![1, 2, DISPLAY_HOST]
        );
        trust
            .devices
            .get_mut("peer")
            .unwrap()
            .allowed
            .push(WIFI_DIRECT);
        assert_eq!(
            ready_for(&trust, "peer", &peer(vec![1, 2, DISPLAY_SINK]), false).allowed,
            vec![1, 2, DISPLAY_HOST]
        );
        assert_eq!(
            ready_for(&trust, "peer", &peer(vec![1, 2, WIFI_DIRECT]), false).allowed,
            vec![1, 2, WIFI_DIRECT]
        );
        // Data sync: only when this device announces it, the user allowed it for this peer and
        // the peer announced it.
        let sync_peer = peer(vec![1, 2, DATA_SYNC]);
        assert_eq!(
            ready_for(&trust, "peer", &sync_peer, true).allowed,
            vec![1, 2]
        );
        trust.devices.get_mut("peer").unwrap().data_sync = true;
        assert_eq!(
            ready_for(&trust, "peer", &sync_peer, true).allowed,
            vec![1, 2, DATA_SYNC]
        );
        assert_eq!(
            ready_for(&trust, "peer", &sync_peer, false).allowed,
            vec![1, 2]
        );
        assert_eq!(
            ready_for(&trust, "peer", &peer(vec![1, 2]), true).allowed,
            vec![1, 2]
        );
        // A DATA_SYNC value in `allowed` (not written by this core) is never sent from there.
        let trusted = trust.devices.get_mut("peer").unwrap();
        trusted.data_sync = false;
        trusted.allowed.push(DATA_SYNC);
        assert_eq!(
            ready_for(&trust, "peer", &sync_peer, true).allowed,
            vec![1, 2]
        );
    }
    #[test]
    fn unknown_grants_are_dropped_and_too_many_rejected() {
        let sent = vec![1, 5, 2, 6, DISPLAY_SINK, 99, WIFI_DIRECT, DATA_SYNC, -1, 0];
        assert_eq!(
            known_grants(sent).unwrap(),
            vec![1, 2, DISPLAY_SINK, WIFI_DIRECT, DATA_SYNC]
        );
        assert!(known_grants(vec![99; MAX_GRANTS]).unwrap().is_empty());
        assert!(known_grants(vec![1; MAX_GRANTS + 1]).is_err());
    }
    #[test]
    fn oversized_frame_is_rejected_before_payload_read() {
        let dir = crate::test_directory();
        let victim = CoreHandle::start(CoreConfig {
            storage_dir: dir.path().join("victim"),
            device_name: "Victim".into(),
            platform: "linux".into(),
            listen_port: 0,
            storage_key: None,
            discovery: false,
            wifi_direct: Default::default(),
            data_sync: false,
        })
        .unwrap();
        let identity = Identity::load(&dir.path().join("peer"), None).unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let endpoint = security::endpoint(&identity, 0).unwrap();
            let connection = endpoint
                .connect(
                    ([127, 0, 0, 1], victim.listen_port()).into(),
                    "lava-connect.local",
                )
                .unwrap()
                .await
                .unwrap();
            let (mut send, _recv) = connection.open_bi().await.unwrap();
            send.write_u32((proto::MAX_FRAME_BYTES + 1) as u32)
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), connection.closed())
                .await
                .unwrap();
            assert!(
                !victim
                    .drain_events()
                    .iter()
                    .any(|event| matches!(event, CoreEvent::ClipboardReceived { .. }))
            );
            endpoint.close(0u8.into(), b"test done");
        });
    }
    fn victim(dir: &std::path::Path) -> CoreHandle {
        CoreHandle::start(CoreConfig {
            storage_dir: dir.join("victim"),
            device_name: "Victim".into(),
            platform: "linux".into(),
            listen_port: 0,
            storage_key: None,
            discovery: false,
            wifi_direct: Default::default(),
            data_sync: false,
        })
        .unwrap()
    }
    /// Another device, played by the test. Dropping it ends its connection.
    struct Raw {
        endpoint: quinn::Endpoint,
        identity: Identity,
    }
    impl Raw {
        fn new(dir: &std::path::Path) -> Self {
            let identity = Identity::load(dir, None).unwrap();
            let endpoint = security::endpoint(&identity, 0).unwrap();
            Self { endpoint, identity }
        }
        fn hello(&self, pairing_nonces: bool) -> proto::DeviceInfo {
            proto::DeviceInfo {
                id: self.identity.id(),
                name: "Peer".into(),
                platform: 1,
                version: "0.1.0".into(),
                capabilities: vec![1, 2],
                protocol_version: proto::PROTOCOL_VERSION,
                pairing_nonces,
                ..Default::default()
            }
        }
        /// Says Hello and asks to pair; whether the victim goes along.
        async fn ask(&self, victim: &CoreHandle, pairing_nonces: bool) -> bool {
            let commitment = if self.identity.id() < victim.snapshot().device_id {
                vec![1; 32]
            } else {
                Vec::new()
            };
            let request = Body::PairRequest(proto::PairRequest { commitment });
            self.say(victim, pairing_nonces, request).await
        }
        async fn say(&self, victim: &CoreHandle, pairing_nonces: bool, body: Body) -> bool {
            let connection = self
                .endpoint
                .connect(
                    ([127, 0, 0, 1], victim.listen_port()).into(),
                    "lava-connect.local",
                )
                .unwrap()
                .await
                .unwrap();
            let (mut send, mut recv) = connection.open_bi().await.unwrap();
            for body in [Body::Hello(self.hello(pairing_nonces)), body] {
                write_frame(&mut send, &proto::Envelope { body: Some(body) })
                    .await
                    .unwrap();
            }
            let accepted = async {
                loop {
                    match read_frame(&mut recv).await.map(|m| m.body) {
                        Ok(Some(Body::PairRequest(_) | Body::PairNonce(_))) => return true,
                        Ok(Some(Body::PairCancel(_))) | Err(_) => return false,
                        Ok(_) => {}
                    }
                }
            };
            let accepted = tokio::time::timeout(Duration::from_secs(5), accepted)
                .await
                .unwrap();
            // Keeps the pairing open until `leave`.
            std::mem::forget((send, recv));
            accepted
        }
        async fn leave(&self, victim: &CoreHandle) {
            self.endpoint.close(0u8.into(), b"done");
            let id = self.identity.id();
            let gone = async {
                while victim.snapshot().devices.iter().any(|d| d.id == id) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(5), gone)
                .await
                .unwrap();
        }
    }
    fn errors(victim: &CoreHandle) -> Vec<String> {
        victim
            .drain_events()
            .into_iter()
            .filter_map(|e| match e {
                CoreEvent::Error { message } => Some(message),
                _ => None,
            })
            .collect()
    }
    #[test]
    fn a_peer_without_nonces_cannot_pair() {
        let dir = crate::test_directory();
        let victim = victim(dir.path());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            for i in 0..3 {
                let old = Raw::new(&dir.path().join(format!("{i}")));
                assert!(!old.ask(&victim, false).await);
                old.leave(&victim).await;
            }
        });
        let errors = errors(&victim);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("older Lava Connect"));
    }
    #[test]
    fn unknown_devices_pair_one_at_a_time() {
        let dir = crate::test_directory();
        let victim = victim(dir.path());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let first = Raw::new(&dir.path().join("first"));
            let second = Raw::new(&dir.path().join("second"));
            assert!(first.ask(&victim, true).await);
            assert!(!second.ask(&victim, true).await);
            first.leave(&victim).await;
            assert!(second.ask(&victim, true).await);
            // This one never answers with its nonce, and loses its place soon.
            let id = second.identity.id();
            let started = Instant::now();
            while victim.snapshot().devices.iter().any(|d| d.id == id) {
                assert!(started.elapsed() < Duration::from_secs(20));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(started.elapsed() > Duration::from_secs(5));
            let third = Raw::new(&dir.path().join("third"));
            assert!(third.ask(&victim, true).await);
        });
    }
    /// Waits for an error on a device where the user started a pairing.
    async fn unanswered(asker: &CoreHandle) {
        let started = Instant::now();
        loop {
            let errors = errors(asker);
            if !errors.is_empty() {
                assert_eq!(errors.len(), 1, "{errors:?}");
                assert!(errors[0].contains("did not start"), "{errors:?}");
                assert!(asker.snapshot().devices.is_empty());
                return;
            }
            assert!(started.elapsed() < Duration::from_secs(20));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    #[test]
    fn a_refused_user_is_told_and_entering_the_address_on_both_devices_helps() {
        let dir = crate::test_directory();
        let refusing = victim(dir.path());
        let asker = victim(&dir.path().join("asker"));
        let enter = |on: &CoreHandle, of: &CoreHandle| {
            on.command(Command::AddAddress {
                address: format!("127.0.0.1:{}", of.listen_port()),
            })
            .unwrap();
        };
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let holder = Raw::new(&dir.path().join("holder"));
            assert!(holder.ask(&refusing, true).await);
            enter(&asker, &refusing);
            unanswered(&asker).await;
            enter(&refusing, &asker);
            let started = Instant::now();
            let code = |core: &CoreHandle, peer: &CoreHandle| {
                let id = peer.snapshot().device_id;
                let devices = core.snapshot().devices;
                let device = devices.into_iter().find(|d| d.id == id)?;
                device.pairing_code
            };
            loop {
                let codes = (code(&asker, &refusing), code(&refusing, &asker));
                if codes.0.is_some() && codes.1.is_some() {
                    assert_eq!(codes.0, codes.1);
                    break;
                }
                assert!(started.elapsed() < Duration::from_secs(5));
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
    }
    #[test]
    fn the_user_is_told_when_the_other_device_stays_silent() {
        let dir = crate::test_directory();
        let asker = victim(dir.path());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let silent = Raw::new(&dir.path().join("silent"));
            let address = silent.endpoint.local_addr().unwrap();
            asker
                .command(Command::AddAddress {
                    address: format!("127.0.0.1:{}", address.port()),
                })
                .unwrap();
            let connection = silent.endpoint.accept().await.unwrap().await.unwrap();
            let (mut send, _recv) = connection.accept_bi().await.unwrap();
            let hello = Body::Hello(silent.hello(true));
            write_frame(&mut send, &proto::Envelope { body: Some(hello) })
                .await
                .unwrap();
            unanswered(&asker).await;
        });
    }
    #[test]
    fn nonsense_from_unknown_devices_is_not_shown_to_the_user() {
        let dir = crate::test_directory();
        let victim = victim(dir.path());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let peer = Raw::new(&dir.path().join("peer"));
            let nonce = Body::PairNonce(proto::PairNonce { nonce: vec![1; 32] });
            assert!(!peer.say(&victim, true, nonce).await);
            peer.leave(&victim).await;
        });
        assert!(errors(&victim).is_empty());
        assert!(victim.snapshot().error.is_none());
    }
    #[test]
    fn a_cancelled_pairing_is_not_expected_any_more() {
        let dir = crate::test_directory();
        let victim = victim(dir.path());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let holder = Raw::new(&dir.path().join("holder"));
            assert!(holder.ask(&victim, true).await);
            let peer = Raw::new(&dir.path().join("peer"));
            let device_id = peer.identity.id();
            for command in [
                Command::Pair {
                    device_id: device_id.clone(),
                },
                Command::CancelPair { device_id },
            ] {
                victim.command(command).unwrap();
            }
            assert!(!peer.ask(&victim, true).await);
        });
    }
    #[test]
    fn a_device_the_user_picked_gets_past_unknown_ones_once() {
        let dir = crate::test_directory();
        let victim = victim(dir.path());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            // Each one is a new identity on a new connection, like someone trying codes.
            for i in 0..12 {
                let peer = Raw::new(&dir.path().join(format!("{i}")));
                assert_eq!(peer.ask(&victim, true).await, i < 8, "request {i}");
                peer.leave(&victim).await;
            }
            assert_eq!(errors(&victim).len(), 1);
            let wanted = Raw::new(&dir.path().join("wanted"));
            assert!(!wanted.ask(&victim, true).await);
            wanted.leave(&victim).await;
            // The device is not reachable from here, but the user has asked for it.
            victim
                .command(Command::Pair {
                    device_id: wanted.identity.id(),
                })
                .unwrap();
            let wanted = Raw::new(&dir.path().join("wanted"));
            assert!(wanted.ask(&victim, true).await);
            wanted.leave(&victim).await;
            let wanted = Raw::new(&dir.path().join("wanted"));
            assert!(!wanted.ask(&victim, true).await);
        });
    }
    #[test]
    fn manual_addresses_default_the_port_and_reject_non_unicast() {
        let v6 = |text: &str, port, scope| {
            SocketAddr::V6(SocketAddrV6::new(text.parse().unwrap(), port, 0, scope))
        };
        for (input, expected) in [
            (
                " 192.168.1.20 ",
                SocketAddr::from(([192, 168, 1, 20], DEFAULT_PORT)),
            ),
            ("10.0.0.2:5000", SocketAddr::from(([10, 0, 0, 2], 5000))),
            ("[10.0.0.2]:5000", SocketAddr::from(([10, 0, 0, 2], 5000))),
            (
                "::ffff:10.0.0.2",
                SocketAddr::from(([10, 0, 0, 2], DEFAULT_PORT)),
            ),
            ("2001:db8::1", v6("2001:db8::1", DEFAULT_PORT, 0)),
            ("[2001:db8::1]", v6("2001:db8::1", DEFAULT_PORT, 0)),
            ("[2001:db8::1]:5000", v6("2001:db8::1", 5000, 0)),
            ("::1", v6("::1", DEFAULT_PORT, 0)),
            ("fe80::1%3", v6("fe80::1", DEFAULT_PORT, 3)),
            ("[fe80::1%3]:5000", v6("fe80::1", 5000, 3)),
        ] {
            assert_eq!(parse_address(input).unwrap(), expected, "{input}");
        }
        // A saved scoped address must survive the trust store's string round trip.
        let scoped = v6("fe80::1", 5000, 3);
        assert_eq!(scoped.to_string().parse::<SocketAddr>().unwrap(), scoped);
        for bad in [
            "",
            "host.local",
            "10.0.0.2:",
            "10.0.0.2:0",
            "10.0.0.2:70000",
            "10.0.0.2%3",
            "0.0.0.0",
            "224.0.0.251",
            "255.255.255.255",
            "::",
            "ff02::1",
            "fe80::1",
            "[fe80::1]:5000",
            "fe80::1%no-such-interface",
            "[2001:db8::1]5000",
            "[2001:db8::1",
        ] {
            assert!(parse_address(bad).is_err(), "{bad} must be rejected");
        }
    }
}
