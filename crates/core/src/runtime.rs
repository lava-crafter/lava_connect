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

mod link;
mod netinfo;
mod select;
use link::{LinkPhase, LinkSession, LinkState};
pub use link::{LinkRole, LinkSupport, WIFI_DIRECT};
use select::{PathKind, Selection};
pub use select::{Reason as LinkReason, Verdict as LinkVerdict};

const SERVICE_TYPE: &str = "_lava-connect._udp.local.";
const MAX_PEERS: usize = 16;
/// Wait before redialing a peer known only by its saved address, so an offline peer is not
/// probed continuously.
const ADDRESS_RETRY: Duration = Duration::from_secs(10);
/// How often this device's own addresses are re-read for display.
const ADDRESS_REFRESH: Duration = Duration::from_secs(30);
/// A display request that is not answered (host) or whose stream does not arrive (sink) within
/// this time is abandoned. Creating a KWin virtual output can take several seconds.
const DISPLAY_SETUP_TIMEOUT: Duration = Duration::from_secs(30);
/// How often display events that did not fit in the application's queue are retried.
const EVENT_RETRY: Duration = Duration::from_millis(50);
/// Display events held for an application that is not reading them.
const MAX_PENDING_EVENTS: usize = 256;
/// Display streams a peer may abandon before sending `DisplayOpen` within
/// `ABANDONED_STREAM_WINDOW` (a request replaced mid-setup); more is misbehaviour.
const MAX_ABANDONED_STREAMS: usize = 8;
const ABANDONED_STREAM_WINDOW: Duration = Duration::from_secs(60);

type DisplayRegistry = Arc<Mutex<HashMap<String, DisplayChannel>>>;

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
}

pub struct CoreHandle {
    commands: async_mpsc::Sender<Command>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    snapshot: Arc<Mutex<Snapshot>>,
    events: mpsc::Receiver<CoreEvent>,
    thread: Option<thread::JoinHandle<()>>,
    port: u16,
    lock: Option<std::fs::File>,
    displays: DisplayRegistry,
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
        })
    }
    /// Takes the channel of a display session announced by `CoreEvent::DisplayStarted`.
    /// Each channel can be taken once; dropping it ends the session.
    pub fn take_display(&self, session_id: &str) -> Option<DisplayChannel> {
        self.displays.lock().unwrap().remove(session_id)
    }
    pub fn command(&self, command: Command) -> Result<()> {
        self.commands
            .try_send(command)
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
            .try_send(Command::ConnectAddress {
                device_id,
                address: address.to_string(),
            })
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
    code: String,
    pairing: bool,
    local_confirm: bool,
    remote_confirm: bool,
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
struct DisplayState {
    session_id: String,
    phase: DisplayPhase,
    started: Instant,
    /// The task moving the display stream; aborted when the state is dropped.
    _task: Option<AbortOnDrop>,
    /// Hands the running session a stream on another connection.
    switch: Option<display::StreamSwitch>,
    /// Host: what the session was opened with, to reopen it elsewhere.
    open: Option<proto::DisplayOpen>,
    /// Sink: arrival delays, to notice a path that no longer keeps up.
    monitor: Option<Arc<display::DelayMonitor>>,
    /// Rate the stream needs, with headroom.
    demand_kbps: u32,
}
#[derive(Clone, Copy, PartialEq)]
enum DisplayPhase {
    /// Sink: request sent, waiting for the host to open the display stream.
    Requested,
    /// Host: waiting for the application to create the virtual display.
    Pending,
    Active,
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
    /// The peer opened a display stream; `open` is its first message.
    DisplayStream {
        id: String,
        serial: uuid::Uuid,
        open: proto::DisplayOpen,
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
    /// The peer opened a measurement stream; `request` is its first message.
    ProbeStream {
        id: String,
        serial: uuid::Uuid,
        request: proto::ProbeRequest,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    },
    /// A measurement this device asked for finished.
    ProbeDone {
        id: String,
        probe: uuid::Uuid,
        sample: select::Sample,
    },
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
        mut commands: async_mpsc::Receiver<Command>,
        mut shutdown: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<()> {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        let mut retry_events = tokio::time::interval(EVENT_RETRY);
        retry_events.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let incoming_limit = Arc::new(tokio::sync::Semaphore::new(MAX_PEERS));
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                command = commands.recv() => match command { Some(command) => { if let Err(error) = self.command(command) { let fatal = error.is::<PersistenceFailure>(); self.error(error.to_string()); if fatal { break; } } }, None => break },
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
                Some(event) = self.network_rx.recv() => { if let Err(error) = self.network_event(event) { let fatal = error.is::<PersistenceFailure>(); self.error(error.to_string()); if fatal { break; } } },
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
                    state: if session.pairing {
                        "pairing"
                    } else if trusted.is_some() && session.remote_ready {
                        "connected"
                    } else {
                        "connecting"
                    }
                    .into(),
                    trusted: trusted.is_some(),
                    pairing_code: session.pairing.then(|| session.code.clone()),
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
        if !session.pairing {
            session.pairing = true;
            session.started = Instant::now();
            session.local_confirm = false;
            session.remote_confirm = false;
            session.send(Body::PairRequest(proto::PairRequest {}))?;
        }
        self.refresh();
        Ok(())
    }
    fn finish_pair(&mut self, id: &str) -> Result<()> {
        let session = self.sessions.get(id).context("not connected")?;
        if session.pairing && session.local_confirm && session.remote_confirm {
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
            let (prefer_direct, places) = self
                .trust
                .devices
                .get(id)
                .map(|t| (t.prefer_direct, t.places.clone()))
                .unwrap_or_default();
            self.trust.devices.insert(
                id.to_string(),
                TrustedDevice {
                    name: session.info.name.clone(),
                    platform: platform_name(session.info.platform).into(),
                    allowed,
                    address,
                    prefer_direct,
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
            session.send(Body::Ready(ready_for(&self.trust, id, &session.info)))?;
            let session = self.sessions.get_mut(id).unwrap();
            session.pairing = false;
        }
        self.refresh();
        Ok(())
    }
    fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::CreateGroup { name } => {
                self.add_group(uuid::Uuid::new_v4().to_string(), name)?;
            }
            Command::JoinGroup { group_id, name } => {
                self.add_group(group_id, name)?;
            }
            Command::SelectGroup { group_id } => {
                ensure!(
                    self.trust.groups.iter().any(|g| g.id == group_id),
                    "unknown group"
                );
                let old = self.trust.clone();
                self.trust.active_group_id = group_id;
                self.save_groups(old)?;
            }
            Command::DeleteGroup { group_id } => {
                ensure!(group_id != DEFAULT_GROUP_ID, "cannot delete default group");
                ensure!(
                    self.trust.groups.iter().any(|g| g.id == group_id),
                    "unknown group"
                );
                let old = self.trust.clone();
                self.trust.groups.retain(|g| g.id != group_id);
                if self.trust.active_group_id == group_id {
                    self.trust.active_group_id = DEFAULT_GROUP_ID.into();
                }
                self.save_groups(old)?;
            }
            Command::SetGroupMember {
                group_id,
                device_id,
                enabled,
            } => {
                ensure!(
                    self.trust.devices.contains_key(&device_id),
                    "device is not trusted"
                );
                let old = self.trust.clone();
                let group = self
                    .trust
                    .groups
                    .iter_mut()
                    .find(|g| g.id == group_id)
                    .context("unknown group")?;
                group.members.retain(|id| id != &device_id);
                if enabled {
                    group.members.push(device_id);
                }
                self.save_groups(old)?;
            }
            Command::MarkClipboardApplied { content_hash } => {
                let hash = hex::decode(content_hash)?;
                ensure!(hash.len() == 32, "invalid clipboard hash");
                // Android may apply an event hours after receipt. Refresh echo
                // suppression at actual platform application, not just arrival.
                self.hashes.retain(|(old, _)| *old != hash);
                self.hashes.push_back((hash, Instant::now()));
                while self.hashes.len() > 256 {
                    self.hashes.pop_front();
                }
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
                ensure!(session.pairing, "no pending pairing request");
                ensure!(
                    session.code == pairing_code,
                    "pairing session changed; compare the current code again"
                );
                session.local_confirm = true;
                session.send(Body::PairConfirm(proto::PairConfirm {}))?;
                self.finish_pair(&device_id)?;
            }
            Command::CancelPair { device_id } => {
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
                        || (capability == WIFI_DIRECT && self.link_support.any()),
                    "unsupported capability"
                );
                let trusted = self
                    .trust
                    .devices
                    .get_mut(&device_id)
                    .context("device is not trusted")?;
                let old = trusted.allowed.clone();
                trusted.allowed.retain(|v| *v != capability);
                if enabled {
                    trusted.allowed.push(capability);
                }
                if let Err(error) = self.trust.save(&self.config.storage_dir) {
                    self.trust.devices.get_mut(&device_id).unwrap().allowed = old;
                    return Err(error);
                }
                if let Some(session) = self.sessions.get(&device_id) {
                    session.send(Body::Ready(ready_for(
                        &self.trust,
                        &device_id,
                        &session.info,
                    )))?;
                }
            }
            Command::SendClipboard { mime_type, data } => {
                let capability = validate_clipboard(&mime_type, &data)?;
                let hash = clipboard_hash(&mime_type, &data);
                if self
                    .hashes
                    .iter()
                    .any(|(h, seen)| *h == hash && seen.elapsed() < Duration::from_secs(30))
                {
                    return Ok(());
                }
                let payload = proto::ClipboardPayload {
                    id: uuid::Uuid::new_v4().to_string(),
                    origin_device_id: self.id.clone(),
                    content_hash: hash.clone(),
                    mime_type,
                    data,
                    timestamp: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)?
                        .as_millis() as i64,
                    group_id: if self.trust.active_group_id == DEFAULT_GROUP_ID {
                        String::new()
                    } else {
                        self.trust.active_group_id.clone()
                    },
                };
                let mut sent = false;
                let mut failures = 0;
                for (id, session) in &self.sessions {
                    if self
                        .trust
                        .devices
                        .get(id)
                        .is_some_and(|t| t.allowed.contains(&capability))
                        && session.remote_ready
                        && !session.pairing
                        && session.info.capabilities.contains(&capability)
                        && session.remote_allowed.contains(&capability)
                        && self.trust.member(id)
                        && group_compatible(session, &self.trust.active_group_id)
                    {
                        // A slow/offline peer must not prevent delivery to healthy members.
                        match session.send(Body::Clipboard(payload.clone())) {
                            Ok(()) => sent = true,
                            Err(_) => failures += 1,
                        }
                    }
                }
                if sent {
                    self.remember(hash, payload.id);
                }
                ensure!(
                    failures == 0,
                    "clipboard delivery failed for {failures} peer(s)"
                );
            }
            Command::RequestDisplay { device_id, params } => {
                ensure!(
                    self.display_role == DISPLAY_SINK,
                    "this device cannot show a second screen"
                );
                params.validate()?;
                let session = self
                    .sessions
                    .get(&device_id)
                    .context("device is not connected")?;
                ensure!(
                    self.display_allowed(&device_id, session),
                    "second screen is not allowed with this device"
                );
                if self.display_owners.contains_key(&device_id) {
                    self.end_display(&device_id, "replaced by a new request", true);
                }
                let session_id = uuid::Uuid::new_v4().to_string();
                self.display_owners
                    .insert(device_id.clone(), session_id.clone());
                // Choose the path before the screen starts (docs/link-selection.md): moving
                // a running screen costs a keyframe.
                if self.selectable(&device_id) {
                    let (width, height, refresh) = params.fit();
                    let demand = display_demand(width, height, refresh);
                    self.begin_selection(&device_id, demand, false, Some((session_id, params)));
                } else {
                    self.send_display_request(&device_id, session_id, params);
                }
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
        self.refresh();
        Ok(())
    }
    /// Reconciles and publishes state after a network event that returns early.
    fn after_network_change(&mut self) {
        self.reconcile_links();
        self.reconcile_displays();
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
    /// The primary connection changed: a running second screen follows it.
    fn path_changed(&mut self, id: &str) {
        self.last_switch.insert(id.to_owned(), Instant::now());
        self.degraded_ticks.remove(id);
        let Some(session) = self.sessions.get(id) else {
            return;
        };
        // The host reopens the stream; the sink waits for it.
        if let Some(state) = &session.display
            && state.phase == DisplayPhase::Active
            && let (Some(switch), Some(open)) = (state.switch.clone(), state.open.clone())
        {
            let connection = session.connection.clone();
            tokio::spawn(async move {
                let result = async {
                    let (mut send, recv) = connection.open_bi().await?;
                    let _ = send.set_priority(0);
                    display::write_display(
                        &mut send,
                        proto::display_message::Body::Open(proto::DisplayOpen {
                            resume: true,
                            ..open
                        }),
                    )
                    .await?;
                    switch
                        .send((connection, send, recv))
                        .await
                        .map_err(|_| anyhow::anyhow!("second screen ended"))
                }
                .await;
                if let Err(error) = result {
                    tracing::debug!(%error, "second screen could not follow the connection");
                }
            });
        }
    }
    /// Sink: sends a second-screen request over the current connection, unless the application
    /// stopped it meanwhile. A request that cannot be sent ends with `DisplayStopped`.
    fn send_display_request(&mut self, id: &str, session_id: String, params: DisplayRequestParams) {
        if self.display_owners.get(id) != Some(&session_id) {
            return;
        }
        let sent = match self.sessions.get(id) {
            Some(session) if self.display_allowed(id, session) => session
                .send(Body::DisplayRequest(proto::DisplayRequest {
                    session_id: session_id.clone(),
                    width: params.width,
                    height: params.height,
                    density_dpi: params.density_dpi,
                    refresh_hz: params.refresh_hz,
                    codecs: vec![CODEC_H264.into()],
                    max_width: params.max_width,
                    max_height: params.max_height,
                    max_refresh_hz: params.max_refresh_hz,
                }))
                .map_err(|error| error.to_string()),
            Some(_) => Err("second screen is not allowed with this device".into()),
            None => Err("disconnected".into()),
        };
        match sent {
            Ok(()) => {
                self.sessions.get_mut(id).unwrap().display = Some(DisplayState {
                    session_id,
                    phase: DisplayPhase::Requested,
                    started: Instant::now(),
                    _task: None,
                    switch: None,
                    open: None,
                    monitor: None,
                    demand_kbps: 0,
                });
            }
            Err(reason) => self.display_stopped(id, &reason),
        }
    }
    /// Whether a second-screen session with this connected peer is allowed by both sides.
    fn display_allowed(&self, id: &str, session: &Session) -> bool {
        let peer = peer_display_role(self.display_role);
        self.trust
            .devices
            .get(id)
            .is_some_and(|t| t.allowed.contains(&self.display_role))
            && session.remote_ready
            && !session.pairing
            && session.info.capabilities.contains(&peer)
            && session.remote_allowed.contains(&peer)
    }
    fn display_session(&self, id: &str) -> Option<&str> {
        self.sessions
            .get(id)
            .and_then(|s| s.display.as_ref())
            .map(|d| d.session_id.as_str())
    }
    /// Queues a display or link lifecycle event. It is delivered in order, retried while the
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
    fn accept_display(
        &mut self,
        device_id: String,
        session_id: String,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<()> {
        ensure!(
            self.display_role == DISPLAY_HOST,
            "this device cannot host a second screen"
        );
        ensure!(
            (2..=8192).contains(&width)
                && (2..=8192).contains(&height)
                && (1..=240).contains(&refresh_hz),
            "invalid display size"
        );
        let session = self
            .sessions
            .get(&device_id)
            .context("device disconnected")?;
        ensure!(
            session
                .display
                .as_ref()
                .is_some_and(|d| d.session_id == session_id && d.phase == DisplayPhase::Pending),
            "the display request is no longer pending"
        );
        ensure!(
            self.display_allowed(&device_id, session),
            "second screen is not allowed with this device"
        );
        let (channel, pump) = display::channel(session_id.clone(), DisplayRole::Host);
        let connection = session.connection.clone();
        let open = proto::DisplayOpen {
            session_id: session_id.clone(),
            width,
            height,
            refresh_hz,
            codec: CODEC_H264.into(),
            resume: false,
        };
        let (switch, switches) = async_mpsc::channel(2);
        let task = {
            let tx = self.network_tx.clone();
            let id = device_id.clone();
            let session_id = session_id.clone();
            let open = open.clone();
            tokio::spawn(async move {
                let result = async {
                    let (mut send, recv) = connection.open_bi().await?;
                    let _ = send.set_priority(0);
                    display::write_display(&mut send, proto::display_message::Body::Open(open))
                        .await?;
                    pump.drive((connection, send, recv), switches).await
                }
                .await;
                let reason = match result {
                    Ok(reason) => reason.to_string(),
                    Err(error) => format!("{error:#}"),
                };
                let _ = tx
                    .send(NetworkEvent::DisplayEnded {
                        id,
                        session_id,
                        reason,
                    })
                    .await;
            })
        };
        let state = self
            .sessions
            .get_mut(&device_id)
            .and_then(|s| s.display.as_mut())
            .unwrap();
        state.phase = DisplayPhase::Active;
        state._task = Some(AbortOnDrop(task.abort_handle()));
        state.switch = Some(switch);
        state.open = Some(open);
        state.demand_kbps = display_demand(width, height, refresh_hz);
        self.displays
            .lock()
            .unwrap()
            .insert(session_id.clone(), channel);
        self.reliable_event(CoreEvent::DisplayStarted {
            device_id,
            session_id,
            role: DisplayRole::Host,
            width,
            height,
            refresh_hz,
            codec: CODEC_H264.into(),
        });
        Ok(())
    }
    /// Ends the display session with a peer (if any) and tells the application.
    fn end_display(&mut self, id: &str, reason: &str, notify_peer: bool) {
        if let Some(selection) = self.selections.get_mut(id) {
            selection.display = None;
        }
        if let Some(session) = self.sessions.get_mut(id)
            && let Some(state) = session.display.take()
            && notify_peer
        {
            let _ = session.send(Body::DisplayStop(proto::DisplayStop {
                session_id: state.session_id.clone(),
                reason: reason.chars().take(200).collect(),
            }));
        }
        self.display_stopped(id, reason);
    }
    fn display_stopped(&mut self, id: &str, reason: &str) {
        if let Some(session_id) = self.display_owners.remove(id) {
            self.displays.lock().unwrap().remove(&session_id);
            self.recent_displays.push_back(session_id.clone());
            while self.recent_displays.len() > 16 {
                self.recent_displays.pop_front();
            }
            self.reliable_event(CoreEvent::DisplayStopped {
                device_id: id.to_owned(),
                session_id,
                reason: reason.to_owned(),
            });
        }
    }
    /// Ends display sessions whose permission was revoked or whose connection is gone.
    fn reconcile_displays(&mut self) {
        let revoked: Vec<String> = self
            .sessions
            .iter()
            .filter(|(id, s)| s.display.is_some() && !self.display_allowed(id, s))
            .map(|(id, _)| id.clone())
            .collect();
        for id in revoked {
            self.end_display(&id, "second screen is no longer allowed", true);
        }
        let gone: Vec<String> =
            self.display_owners
                .iter()
                .filter(|(id, session_id)| {
                    self.display_session(id) != Some(session_id.as_str())
                        && !self.selections.get(*id).is_some_and(|s| {
                            s.display.as_ref().is_some_and(|(s, _)| s == *session_id)
                        })
                })
                .map(|(id, _)| id.clone())
                .collect();
        for id in gone {
            self.display_stopped(&id, "disconnected");
        }
    }
    /// Display messages on the control stream.
    fn display_wire(&mut self, id: &str, body: Body) -> Result<()> {
        let allowed = self.display_allowed(id, &self.sessions[id]);
        match body {
            Body::DisplayRequest(request) => {
                ensure!(
                    self.display_role == DISPLAY_HOST,
                    "unexpected display request"
                );
                ensure!(
                    uuid::Uuid::parse_str(&request.session_id).is_ok() && request.codecs.len() <= 8,
                    "invalid display request"
                );
                let params = DisplayRequestParams {
                    width: request.width,
                    height: request.height,
                    density_dpi: request.density_dpi,
                    refresh_hz: request.refresh_hz,
                    max_width: request.max_width,
                    max_height: request.max_height,
                    max_refresh_hz: request.max_refresh_hz,
                };
                params.validate()?;
                let refusal = if !allowed {
                    Some("second screen is not allowed on the host")
                } else if !request.codecs.iter().any(|c| c == CODEC_H264) {
                    Some("no common video codec")
                } else {
                    None
                };
                if let Some(reason) = refusal {
                    // Permissions can change while a request is in flight: refuse, do not disconnect.
                    self.sessions[id].send(Body::DisplayStop(proto::DisplayStop {
                        session_id: request.session_id,
                        reason: reason.into(),
                    }))?;
                    return Ok(());
                }
                if self.sessions[id].display.is_some() {
                    // The sink restarted its screen; the old session is obsolete.
                    self.end_display(id, "replaced by a new request", false);
                }
                self.sessions.get_mut(id).unwrap().display = Some(DisplayState {
                    session_id: request.session_id.clone(),
                    phase: DisplayPhase::Pending,
                    started: Instant::now(),
                    _task: None,
                    switch: None,
                    open: None,
                    monitor: None,
                    demand_kbps: 0,
                });
                self.display_owners
                    .insert(id.to_owned(), request.session_id.clone());
                self.reliable_event(CoreEvent::DisplayRequested {
                    device_id: id.to_owned(),
                    session_id: request.session_id,
                    params,
                });
            }
            Body::DisplayStop(stop) => {
                if self.display_session(id) == Some(stop.session_id.as_str()) {
                    let reason: String = stop.reason.chars().take(200).collect();
                    let reason = if reason.is_empty() {
                        "stopped by the other device".to_owned()
                    } else {
                        reason
                    };
                    self.end_display(id, &reason, false);
                }
            }
            _ => bail!("not a display message"),
        }
        Ok(())
    }
    fn add_group(&mut self, group_id: String, name: String) -> Result<()> {
        validate_group_id(&group_id)?;
        validate_group_name(&name)?;
        ensure!(self.trust.groups.len() < 16, "too many groups (maximum 16)");
        ensure!(
            !self.trust.groups.iter().any(|g| g.id == group_id),
            "group already exists; select it instead"
        );
        let old = self.trust.clone();
        self.trust.groups.push(ClipboardGroup {
            id: group_id.clone(),
            name,
            members: Vec::new(),
        });
        self.trust.active_group_id = group_id;
        self.save_groups(old)
    }

    fn save_groups(&mut self, old: TrustStore) -> Result<()> {
        if let Err(error) = self.trust.save(&self.config.storage_dir) {
            self.trust = old;
            return Err(error);
        }
        // Suppression history remains across switches: never echo the old group's
        // system clipboard into a newly selected group.
        for (id, session) in &self.sessions {
            if self.trust.devices.contains_key(id) {
                // Close on failure so the peer cannot retain obsolete grants.
                if session
                    .send(Body::Ready(ready_for(&self.trust, id, &session.info)))
                    .is_err()
                {
                    session.close();
                }
            }
        }
        Ok(())
    }
    fn remember(&mut self, hash: Vec<u8>, id: String) {
        self.hashes.push_back((hash, Instant::now()));
        self.ids.push_back(id);
        while self.hashes.len() > 256 {
            self.hashes.pop_front();
        }
        while self.ids.len() > 256 {
            self.ids.pop_front();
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
                    let replace = !existing.pairing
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
                    session.send(Body::Ready(ready_for(&self.trust, &id, &session.info)))?;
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
            } if matches!(
                message.body,
                Some(Body::DisplayRequest(_) | Body::DisplayStop(_))
            ) =>
            {
                let Some(session) = self.sessions.get(&id).filter(|s| s.owns(serial)) else {
                    return Ok(());
                };
                if session.pairing || !self.trust.devices.contains_key(&id) {
                    session.close();
                    bail!("display message from an unpaired device");
                }
                let result = self.display_wire(&id, message.body.unwrap());
                if result.is_err()
                    && let Some(session) = self.sessions.get(&id)
                {
                    session.close();
                }
                result?;
            }
            NetworkEvent::Wire {
                id,
                serial,
                message,
            } if matches!(
                message.body,
                Some(
                    Body::LinkPropose(_)
                        | Body::LinkAccept(_)
                        | Body::LinkHostReady(_)
                        | Body::LinkClose(_)
                        | Body::PathSelect(_)
                )
            ) =>
            {
                let Some(session) = self.sessions.get(&id).filter(|s| s.owns(serial)) else {
                    return Ok(());
                };
                if session.pairing || !self.trust.devices.contains_key(&id) {
                    session.close();
                    bail!("link message from an unpaired device");
                }
                let result = match message.body.unwrap() {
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
                if result.is_err()
                    && let Some(session) = self.sessions.get(&id)
                {
                    session.close();
                }
                result?;
            }
            NetworkEvent::Wire {
                id,
                serial,
                message,
            } => {
                let Some(session) = self.sessions.get_mut(&id).filter(|s| s.owns(serial)) else {
                    return Ok(());
                };
                let result: Result<()> = (|| {
                    match message.body.context("empty protocol message")? {
                        Body::PairRequest(_) => {
                            if !session.pairing {
                                // A peer cannot reset confirmations/code by repeatedly requesting.
                                session.pairing = true;
                                session.started = Instant::now();
                                session.local_confirm = false;
                                session.remote_confirm = false;
                            }
                        }
                        Body::PairConfirm(_) => {
                            ensure!(session.pairing, "unexpected pairing confirmation");
                            session.remote_confirm = true;
                        }
                        Body::PairCancel(_) => {
                            session.close();
                        }
                        Body::Ready(ready) => {
                            ensure!(
                                ready.allowed.len() <= 8
                                    && ready
                                        .allowed
                                        .iter()
                                        .all(|c| (1..=4).contains(c) || *c == WIFI_DIRECT),
                                "invalid permissions"
                            );
                            ensure!(
                                ready.clipboard_group_ids.len() <= 1,
                                "too many active groups"
                            );
                            for group_id in &ready.clipboard_group_ids {
                                validate_group_id(group_id)?;
                            }
                            ensure!(
                                ready.clipboard_groups_supported
                                    || ready.clipboard_group_ids.is_empty(),
                                "invalid group negotiation"
                            );
                            session.remote_ready = true;
                            session.remote_allowed = ready.allowed;
                            session.remote_groups = ready.clipboard_group_ids;
                            session.remote_groups_supported = ready.clipboard_groups_supported;
                        }
                        Body::Clipboard(payload) => {
                            let capability = validate_clipboard(&payload.mime_type, &payload.data)?;
                            ensure!(
                                self.trust
                                    .devices
                                    .get(&id)
                                    .is_some_and(|t| t.allowed.contains(&capability))
                                    && session.remote_ready
                                    && !session.pairing
                                    && session.info.capabilities.contains(&capability),
                                "unauthorized clipboard message"
                            );
                            let group_id = if payload.group_id.is_empty() {
                                DEFAULT_GROUP_ID
                            } else {
                                payload.group_id.as_str()
                            };
                            validate_group_id(group_id)?;
                            // Normal config changes can race in-flight frames. Drop
                            // those without changing trust or remembering their hash.
                            if group_id != self.trust.active_group_id
                                || !self.trust.member(&id)
                                || !group_compatible(session, group_id)
                            {
                                return Ok(());
                            }
                            ensure!(payload.origin_device_id == id, "invalid clipboard origin");
                            ensure!(
                                uuid::Uuid::parse_str(&payload.id).is_ok(),
                                "invalid clipboard ID"
                            );
                            ensure!(
                                payload.content_hash
                                    == clipboard_hash(&payload.mime_type, &payload.data),
                                "clipboard checksum mismatch"
                            );
                            if !self.ids.contains(&payload.id)
                                && !self.hashes.iter().any(|(h, seen)| {
                                    *h == payload.content_hash
                                        && seen.elapsed() < Duration::from_secs(30)
                                })
                            {
                                self.events
                                    .try_send(CoreEvent::ClipboardReceived {
                                        device_id: id.clone(),
                                        group_id: group_id.to_owned(),
                                        mime_type: payload.mime_type,
                                        data: payload.data,
                                        content_hash: hex::encode(&payload.content_hash),
                                    })
                                    .map_err(|_| anyhow::anyhow!("clipboard receiver is busy"))?;
                                self.hashes
                                    .push_back((payload.content_hash, Instant::now()));
                                self.ids.push_back(payload.id);
                                while self.hashes.len() > 256 {
                                    self.hashes.pop_front();
                                }
                                while self.ids.len() > 256 {
                                    self.ids.pop_front();
                                }
                            }
                        }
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
                })();
                if result.is_err() {
                    session.close();
                }
                result?;
                self.finish_pair(&id)?;
            }
            NetworkEvent::Closed { id, serial } => {
                if let Some(session) = self.sessions.get_mut(&id) {
                    if session.serial == serial {
                        if session.standby.is_some() {
                            // Carry on over the other connection at once.
                            session.swap();
                            session.standby = None;
                            self.path_changed(&id);
                        } else {
                            self.sessions.remove(&id);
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
            NetworkEvent::DisplayStream {
                id,
                serial,
                open,
                send,
                recv,
            } => self.display_stream(id, serial, open, send, recv)?,
            NetworkEvent::DisplayEnded {
                id,
                session_id,
                reason,
            } => {
                if self.display_session(&id) == Some(session_id.as_str()) {
                    self.end_display(&id, &reason, true);
                }
            }
            NetworkEvent::ProbeStream {
                id,
                serial,
                request,
                send,
                recv,
            } => self.serve_probe(id, serial, request, send, recv),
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
    /// Sink: the host accepted a request by opening the display stream.
    fn display_stream(
        &mut self,
        id: String,
        serial: uuid::Uuid,
        open: proto::DisplayOpen,
        mut send: quinn::SendStream,
        mut recv: quinn::RecvStream,
    ) -> Result<()> {
        let Some(session) = self.sessions.get(&id).filter(|s| s.owns(serial)) else {
            return Ok(());
        };
        let proto::DisplayOpen {
            session_id,
            width,
            height,
            refresh_hz,
            codec,
            resume,
        } = open;
        if resume {
            // The host moved a running session to another connection.
            let target = session
                .display
                .as_ref()
                .filter(|d| d.session_id == session_id && d.phase == DisplayPhase::Active)
                .and_then(|d| d.switch.clone());
            match (target, session.connection_of(serial)) {
                (Some(switch), Some(connection)) if self.display_role == DISPLAY_SINK => {
                    if let Err(error) = switch.try_send((connection, send, recv)) {
                        tracing::debug!(%error, "second screen ended before it could move");
                    }
                }
                _ => {
                    let _ = send.reset(0u32.into());
                    let _ = recv.stop(0u32.into());
                }
            }
            return Ok(());
        }
        let requested = self.display_role == DISPLAY_SINK
            && session
                .display
                .as_ref()
                .is_some_and(|d| d.session_id == session_id && d.phase == DisplayPhase::Requested);
        if requested
            && !(codec == CODEC_H264
                && (2..=8192).contains(&width)
                && (2..=8192).contains(&height)
                && (1..=240).contains(&refresh_hz))
        {
            session.close();
            bail!("invalid display stream parameters");
        }
        if !requested {
            if self.recent_displays.contains(&session_id) || session.display.is_some() {
                // Raced with a stop or a new request on either side: refuse only this stream.
                let _ = send.reset(0u32.into());
                let _ = recv.stop(0u32.into());
                return Ok(());
            }
            session.close();
            bail!("unexpected display stream");
        }
        if !self.display_allowed(&id, session) {
            let _ = send.reset(0u32.into());
            let _ = recv.stop(0u32.into());
            return Ok(());
        }
        let _ = send.set_priority(0);
        let connection = session.connection_of(serial).unwrap();
        let (channel, pump) = display::channel(session_id.clone(), DisplayRole::Sink);
        let monitor = pump.monitor();
        let (switch, switches) = async_mpsc::channel(2);
        let task = {
            let tx = self.network_tx.clone();
            let id = id.clone();
            let session_id = session_id.clone();
            tokio::spawn(async move {
                let reason = match pump.drive((connection, send, recv), switches).await {
                    Ok(reason) => reason.to_string(),
                    Err(error) => format!("{error:#}"),
                };
                let _ = tx
                    .send(NetworkEvent::DisplayEnded {
                        id,
                        session_id,
                        reason,
                    })
                    .await;
            })
        };
        let state = self
            .sessions
            .get_mut(&id)
            .and_then(|s| s.display.as_mut())
            .unwrap();
        state.phase = DisplayPhase::Active;
        state._task = Some(AbortOnDrop(task.abort_handle()));
        state.switch = Some(switch);
        state.monitor = monitor;
        state.demand_kbps = display_demand(width, height, refresh_hz);
        self.displays
            .lock()
            .unwrap()
            .insert(session_id.clone(), channel);
        self.reliable_event(CoreEvent::DisplayStarted {
            device_id: id,
            session_id,
            role: DisplayRole::Sink,
            width,
            height,
            refresh_hz,
            codec: CODEC_H264.into(),
        });
        Ok(())
    }
    /// Ends path selection rounds that take too long, and starts one when a running second
    /// screen stops keeping up with its path (docs/link-selection.md).
    fn watch_paths(&mut self) {
        let expired: Vec<String> = self
            .selections
            .iter()
            .filter(|(_, s)| s.started.elapsed() > select::ROUND_TIMEOUT)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            self.finish_selection(&id, select::Decision::Stay(LinkReason::TimedOut));
        }
        let mut degraded = Vec::new();
        for (id, session) in &self.sessions {
            let Some(state) = session.display.as_ref() else {
                self.degraded_ticks.remove(id);
                continue;
            };
            let Some(monitor) = state
                .monitor
                .as_ref()
                .filter(|_| state.phase == DisplayPhase::Active)
            else {
                continue;
            };
            let behind = monitor
                .excess_ms()
                .is_some_and(|ms| ms > select::DEGRADED_EXCESS_MS)
                || session.connection.rtt() > select::DEGRADED_RTT;
            let ticks = self.degraded_ticks.entry(id.clone()).or_default();
            *ticks = if behind { *ticks + 1 } else { 0 };
            let settled = |at: Option<&Instant>| at.is_none_or(|at| at.elapsed() > select::SETTLE);
            if *ticks >= select::DEGRADED_TICKS
                && !self.selections.contains_key(id)
                && settled(self.last_round.get(id))
                && settled(self.last_switch.get(id))
            {
                degraded.push((id.clone(), state.demand_kbps));
            }
        }
        for (id, demand) in degraded {
            self.degraded_ticks.remove(&id);
            if self.selectable(&id) {
                tracing::info!("second screen is falling behind; checking the other path");
                self.begin_selection(&id, demand, true, None);
            }
        }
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
        self.sessions.retain(|id, s| {
            if (!self.trust.devices.contains_key(id) || !s.remote_ready || s.pairing)
                && s.started.elapsed() > Duration::from_secs(120)
            {
                s.close();
                false
            } else {
                true
            }
        });
        for session in self.sessions.values() {
            let _ = session.send(Body::Ping(proto::Ping {}));
        }
        let stalled: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, s)| {
                s.display.as_ref().is_some_and(|d| {
                    d.phase != DisplayPhase::Active && d.started.elapsed() > DISPLAY_SETUP_TIMEOUT
                })
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stalled {
            self.end_display(&id, "second screen setup timed out", true);
        }
        self.watch_paths();
        self.reconcile_links();
        self.reconcile_displays();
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

/// `peer` is the peer's Hello: second-screen and Wi-Fi Direct grants are only sent to peers that
/// announced the matching capability, because v0.1 peers reject unknown values in `Ready.allowed`.
fn ready_for(trust: &TrustStore, id: &str, peer: &proto::DeviceInfo) -> proto::Ready {
    proto::Ready {
        allowed: trust.devices[id]
            .allowed
            .iter()
            .copied()
            .filter(|c| match *c {
                DISPLAY_HOST => peer.capabilities.contains(&DISPLAY_SINK),
                DISPLAY_SINK => peer.capabilities.contains(&DISPLAY_HOST),
                WIFI_DIRECT => peer.capabilities.contains(&WIFI_DIRECT),
                _ => true,
            })
            .collect(),
        clipboard_groups_supported: true,
        clipboard_group_ids: if trust.member(id) {
            vec![trust.active_group_id.clone()]
        } else {
            Vec::new()
        },
    }
}

fn group_compatible(session: &Session, group_id: &str) -> bool {
    session.remote_ready
        && remote_group_matches(
            session.remote_groups_supported,
            &session.remote_groups,
            group_id,
        )
}

fn remote_group_matches(supported: bool, groups: &[String], group_id: &str) -> bool {
    if supported {
        groups.iter().any(|id| id == group_id)
    } else {
        group_id == DEFAULT_GROUP_ID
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

/// Rate a second screen of this size needs from the path, with headroom for keyframes.
fn display_demand(width: u32, height: u32, refresh_hz: u32) -> u32 {
    (display::bitrate_kbps(width, height, refresh_hz) as f32 * select::DEMAND_HEADROOM) as u32
}

fn peer_display_role(role: i32) -> i32 {
    if role == DISPLAY_HOST {
        DISPLAY_SINK
    } else {
        DISPLAY_HOST
    }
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
pub fn clipboard_hash(mime: &str, data: &[u8]) -> Vec<u8> {
    let mut hash = Sha256::new();
    hash.update(mime.as_bytes());
    hash.update([0]);
    hash.update(data);
    hash.finalize().to_vec()
}
fn validate_clipboard(mime: &str, data: &[u8]) -> Result<i32> {
    ensure!(
        data.len() <= proto::MAX_CLIPBOARD_BYTES,
        "clipboard exceeds 8 MiB limit"
    );
    match mime {
        "text/plain" => {
            std::str::from_utf8(data).context("clipboard is not UTF-8")?;
            Ok(1)
        }
        "image/png" => {
            ensure!(
                data.len() >= 45 && data.starts_with(b"\x89PNG\r\n\x1a\n"),
                "clipboard is not PNG"
            );
            ensure!(
                data[8..12] == 13u32.to_be_bytes() && &data[12..16] == b"IHDR",
                "invalid PNG header"
            );
            let width = u32::from_be_bytes(data[16..20].try_into()?);
            let height = u32::from_be_bytes(data[20..24].try_into()?);
            ensure!(
                width > 0 && height > 0 && u64::from(width) * u64::from(height) <= 16_000_000,
                "PNG exceeds 16 megapixels"
            );
            ensure!(
                &data[data.len() - 12..] == b"\x00\x00\x00\x00IEND\xae\x42\x60\x82",
                "incomplete PNG"
            );
            Ok(2)
        }
        _ => bail!("unsupported clipboard MIME type"),
    }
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
        let code = security::pairing_code(&connection, &hello.id, &id)?;
        Ok::<_, anyhow::Error>((id, info, code, send, recv, hello.wired, hello.place))
    };
    let handshake = tokio::time::timeout(Duration::from_secs(10), handshake).await;
    let (id, info, code, mut send, mut recv, local_wired, local_place) = match handshake {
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
        code,
        pairing: false,
        local_confirm: false,
        remote_confirm: false,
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
    let streams = async {
        let mut abandoned: VecDeque<Instant> = VecDeque::new();
        loop {
            let (mut send, mut recv) = connection.accept_bi().await?;
            let open =
                tokio::time::timeout(Duration::from_secs(5), display::read_display(&mut recv))
                    .await;
            let open = match open {
                Ok(Ok(Some(proto::display_message::Body::Open(open)))) => open,
                Ok(Ok(Some(proto::display_message::Body::ProbeRequest(request)))) => {
                    tx.send(NetworkEvent::ProbeStream {
                        id: id.clone(),
                        serial,
                        request,
                        send,
                        recv,
                    })
                    .await?;
                    continue;
                }
                // A malformed stream is a protocol violation; see docs/second-screen.md.
                Ok(Ok(Some(_))) => {
                    bail!("extra stream must start with DisplayOpen or ProbeRequest")
                }
                Ok(Err(error)) if !display::is_stream_error(&error) => return Err(error),
                // Finished, reset or stalled before DisplayOpen: the peer abandoned this
                // stream (e.g. its request was replaced). Drop only the stream; the control
                // stream and clipboard stay up.
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {
                    let _ = send.reset(0u32.into());
                    let _ = recv.stop(0u32.into());
                    abandoned.retain(|at| at.elapsed() < ABANDONED_STREAM_WINDOW);
                    abandoned.push_back(Instant::now());
                    ensure!(
                        abandoned.len() <= MAX_ABANDONED_STREAMS,
                        "too many abandoned display streams"
                    );
                    tracing::debug!("display stream abandoned before DisplayOpen");
                    continue;
                }
            };
            tx.send(NetworkEvent::DisplayStream {
                id: id.clone(),
                serial,
                open,
                send,
                recv,
            })
            .await?;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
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
        result = streams => { if let Err(error) = result { tracing::debug!(%error, "display stream rejected"); } },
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
    fn legacy_peers_only_match_default_and_new_peers_require_explicit_group() {
        let custom = uuid::Uuid::new_v4().to_string();
        assert!(remote_group_matches(false, &[], DEFAULT_GROUP_ID));
        assert!(!remote_group_matches(false, &[], &custom));
        assert!(!remote_group_matches(true, &[], DEFAULT_GROUP_ID));
        assert!(!remote_group_matches(
            true,
            &[DEFAULT_GROUP_ID.into()],
            &custom
        ));
        assert!(remote_group_matches(
            true,
            std::slice::from_ref(&custom),
            &custom
        ));
    }
    #[test]
    fn applying_delayed_clipboard_refreshes_echo_window() {
        let dir = crate::test_directory();
        let identity = Identity::load(dir.path(), None).unwrap();
        let config = CoreConfig {
            storage_dir: dir.path().into(),
            device_name: "Delayed clipboard test".into(),
            platform: "linux".into(),
            listen_port: 0,
            storage_key: None,
            discovery: false,
            wifi_direct: Default::default(),
        };
        let (events, _rx) = mpsc::sync_channel(8);
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut actor = Actor::new(
                config,
                identity,
                TrustStore::default(),
                Arc::new(Mutex::new(Snapshot::default())),
                events,
                DisplayRegistry::default(),
            )
            .unwrap();
            let hash = clipboard_hash("text/plain", b"queued while Android is backgrounded");
            actor
                .hashes
                .push_back((hash.clone(), Instant::now() - Duration::from_secs(60)));
            assert!(actor.hashes[0].1.elapsed() > Duration::from_secs(30));
            actor
                .command(Command::MarkClipboardApplied {
                    content_hash: hex::encode(&hash),
                })
                .unwrap();
            assert_eq!(actor.hashes.len(), 1);
            assert_eq!(actor.hashes[0].0, hash);
            assert!(actor.hashes[0].1.elapsed() < Duration::from_secs(1));
            assert!(
                actor
                    .command(Command::MarkClipboardApplied {
                        content_hash: "ab".into()
                    })
                    .is_err()
            );
        });
    }
    #[test]
    fn untrusted_tls_peer_cannot_send_clipboard_even_after_claiming_ready() {
        let dir = crate::test_directory();
        let victim = CoreHandle::start(CoreConfig {
            storage_dir: dir.path().join("victim"),
            device_name: "Victim".into(),
            platform: "linux".into(),
            listen_port: 0,
            storage_key: None,
            discovery: false,
            wifi_direct: Default::default(),
        })
        .unwrap();
        let identity = Identity::load(&dir.path().join("attacker"), None).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let endpoint = security::endpoint(&identity, 0).unwrap();
            let connection = endpoint
                .connect(
                    ([127, 0, 0, 1], victim.listen_port()).into(),
                    "lava-connect.local",
                )
                .unwrap()
                .await
                .unwrap();
            let (mut send, mut recv) = connection.open_bi().await.unwrap();
            let info = proto::DeviceInfo {
                id: identity.id(),
                name: "Attacker".into(),
                platform: 2,
                version: "0.1.0".into(),
                capabilities: vec![1, 2],
                protocol_version: 1,
                ..Default::default()
            };
            write_frame(
                &mut send,
                &proto::Envelope {
                    body: Some(Body::Hello(info)),
                },
            )
            .await
            .unwrap();
            read_frame(&mut recv).await.unwrap();
            write_frame(
                &mut send,
                &proto::Envelope {
                    body: Some(Body::Ready(proto::Ready {
                        allowed: vec![1, 2],
                        ..Default::default()
                    })),
                },
            )
            .await
            .unwrap();
            let data = b"must never be delivered".to_vec();
            let payload = proto::ClipboardPayload {
                id: uuid::Uuid::new_v4().to_string(),
                origin_device_id: identity.id(),
                content_hash: clipboard_hash("text/plain", &data),
                mime_type: "text/plain".into(),
                data,
                timestamp: 0,
                group_id: String::new(),
            };
            write_frame(
                &mut send,
                &proto::Envelope {
                    body: Some(Body::Clipboard(payload)),
                },
            )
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
            assert!(victim.snapshot().devices.iter().all(|d| !d.trusted));
            endpoint.close(0u8.into(), b"test done");
        });
    }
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
                places: Vec::new(),
            },
        );
        let peer = |capabilities: Vec<i32>| proto::DeviceInfo {
            capabilities,
            ..Default::default()
        };
        // A v0.1 peer closes the connection on unknown values in Ready.allowed.
        assert_eq!(
            ready_for(&trust, "peer", &peer(vec![1, 2])).allowed,
            vec![1, 2]
        );
        assert_eq!(
            ready_for(&trust, "peer", &peer(vec![1, 2, DISPLAY_SINK])).allowed,
            vec![1, 2, DISPLAY_HOST]
        );
        trust
            .devices
            .get_mut("peer")
            .unwrap()
            .allowed
            .push(WIFI_DIRECT);
        assert_eq!(
            ready_for(&trust, "peer", &peer(vec![1, 2, DISPLAY_SINK])).allowed,
            vec![1, 2, DISPLAY_HOST]
        );
        assert_eq!(
            ready_for(&trust, "peer", &peer(vec![1, 2, WIFI_DIRECT])).allowed,
            vec![1, 2, WIFI_DIRECT]
        );
    }
    #[test]
    fn untrusted_peer_cannot_open_a_display_stream() {
        let dir = crate::test_directory();
        let victim = CoreHandle::start(CoreConfig {
            storage_dir: dir.path().join("victim"),
            device_name: "Victim".into(),
            platform: "android".into(),
            listen_port: 0,
            storage_key: None,
            discovery: false,
            wifi_direct: Default::default(),
        })
        .unwrap();
        let identity = Identity::load(&dir.path().join("attacker"), None).unwrap();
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
            let (mut send, mut recv) = connection.open_bi().await.unwrap();
            let info = proto::DeviceInfo {
                id: identity.id(),
                name: "Attacker".into(),
                platform: 2,
                version: "0.1.0".into(),
                capabilities: vec![1, 2, DISPLAY_HOST],
                protocol_version: 1,
                ..Default::default()
            };
            write_frame(
                &mut send,
                &proto::Envelope {
                    body: Some(Body::Hello(info)),
                },
            )
            .await
            .unwrap();
            read_frame(&mut recv).await.unwrap();
            let (mut video, _) = connection.open_bi().await.unwrap();
            display::write_display(
                &mut video,
                proto::display_message::Body::Open(proto::DisplayOpen {
                    session_id: uuid::Uuid::new_v4().to_string(),
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    codec: CODEC_H264.into(),
                    resume: false,
                }),
            )
            .await
            .unwrap();
            display::write_display(
                &mut video,
                proto::display_message::Body::Frame(proto::DisplayFrame {
                    pts_us: 0,
                    keyframe: true,
                    data: vec![0, 0, 0, 1],
                }),
            )
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(3), connection.closed())
                .await
                .unwrap();
            assert!(
                !victim
                    .drain_events()
                    .iter()
                    .any(|event| matches!(event, CoreEvent::DisplayStarted { .. }))
            );
            endpoint.close(0u8.into(), b"test done");
        });
    }
    #[test]
    fn an_abandoned_display_stream_does_not_close_the_connection() {
        let dir = crate::test_directory();
        let victim = CoreHandle::start(CoreConfig {
            storage_dir: dir.path().join("victim"),
            device_name: "Victim".into(),
            platform: "android".into(),
            listen_port: 0,
            storage_key: None,
            discovery: false,
            wifi_direct: Default::default(),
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
            let (mut send, mut recv) = connection.open_bi().await.unwrap();
            let info = proto::DeviceInfo {
                id: identity.id(),
                name: "Peer".into(),
                platform: 2,
                version: "0.1.0".into(),
                capabilities: vec![1, 2, DISPLAY_HOST],
                protocol_version: 1,
                ..Default::default()
            };
            write_frame(
                &mut send,
                &proto::Envelope {
                    body: Some(Body::Hello(info)),
                },
            )
            .await
            .unwrap();
            read_frame(&mut recv).await.unwrap();
            let abandon = |half_written: bool| {
                let connection = connection.clone();
                async move {
                    // Fails once the victim has closed the connection.
                    let Ok((mut video, _)) = connection.open_bi().await else {
                        return;
                    };
                    if half_written {
                        // The length of a DisplayOpen whose body never comes.
                        let _ = video.write_u32(40).await;
                        let _ = video.reset(0u32.into());
                    } else {
                        let _ = video.finish();
                    }
                }
            };
            abandon(true).await;
            abandon(false).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(1500), connection.closed())
                    .await
                    .is_err(),
                "abandoning a display stream must not close the connection"
            );
            // A peer that keeps doing it is misbehaving.
            for _ in 0..MAX_ABANDONED_STREAMS {
                abandon(true).await;
            }
            tokio::time::timeout(Duration::from_secs(3), connection.closed())
                .await
                .unwrap();
            endpoint.close(0u8.into(), b"test done");
        });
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

    #[test]
    fn payload_validation_and_domain_separated_hash() {
        assert!(validate_clipboard("text/plain", b"hello").is_ok());
        assert!(validate_clipboard("text/plain", &[255]).is_err());
        assert!(validate_clipboard("image/png", b"not png").is_err());
        assert!(validate_clipboard("text/html", b"hello").is_err());
        assert!(
            validate_clipboard("text/plain", &vec![0; proto::MAX_CLIPBOARD_BYTES + 1]).is_err()
        );
        assert_ne!(
            clipboard_hash("text/plain", b"same"),
            clipboard_hash("image/png", b"same")
        );
    }
}
