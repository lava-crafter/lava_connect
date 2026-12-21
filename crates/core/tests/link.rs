// SPDX-License-Identifier: GPL-3.0-or-later
//! Wi-Fi Direct links over loopback QUIC. The test plays both platforms: the Android core hosts
//! the "group" at 127.0.0.1 and the Linux core joins it, as in docs/wifi-direct.md route A.
use lava_core::{
    Command, CoreConfig, CoreEvent, CoreHandle, DISPLAY_HOST, DISPLAY_SINK, DisplayChannel,
    DisplayRequestParams, LinkRole, LinkSupport, VideoFrame, WIFI_DIRECT,
};
use std::{
    cell::RefCell,
    path::Path,
    thread,
    time::{Duration, Instant},
};

fn test_directory() -> tempfile::TempDir {
    let preferred = Path::new("/tmp/opencode");
    if preferred.is_dir() {
        tempfile::tempdir_in(preferred)
    } else {
        tempfile::tempdir()
    }
    .unwrap()
}
#[track_caller]
fn wait(mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "condition timed out"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

struct Node {
    core: CoreHandle,
    events: RefCell<Vec<CoreEvent>>,
}
impl Node {
    fn start(dir: &Path, name: &str, platform: &str, wifi_direct: LinkSupport) -> Self {
        // RUST_LOG=lava_core=debug shows what the cores decide.
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_test_writer()
            .try_init();
        let config = CoreConfig {
            storage_dir: dir.into(),
            device_name: name.into(),
            platform: platform.into(),
            listen_port: 0,
            storage_key: None,
            discovery: false,
            wifi_direct,
            data_sync: false,
        };
        Self {
            core: CoreHandle::start(config).unwrap(),
            events: RefCell::default(),
        }
    }
    fn id(&self) -> String {
        self.core.snapshot().device_id
    }
    fn command(&self, command: Command) {
        self.core.command(command).unwrap();
    }
    fn poll(&self) {
        self.events.borrow_mut().extend(self.core.drain_events());
    }
    #[track_caller]
    fn take<T>(&self, mut pick: impl FnMut(&CoreEvent) -> Option<T>) -> T {
        let mut found = None;
        wait(|| {
            self.poll();
            let mut events = self.events.borrow_mut();
            if let Some(index) = events.iter().position(|e| pick(e).is_some()) {
                found = pick(&events.remove(index));
            }
            found.is_some()
        });
        found.unwrap()
    }
    /// Whether an event matching `pick` arrived (without waiting).
    fn saw(&self, mut pick: impl FnMut(&CoreEvent) -> bool) -> bool {
        self.poll();
        self.events.borrow().iter().any(&mut pick)
    }
    fn device(&self) -> lava_core::Device {
        self.core.snapshot().devices[0].clone()
    }
    fn error(&self) -> Option<String> {
        self.core.snapshot().error
    }
}

const ANDROID: LinkSupport = LinkSupport {
    host: true,
    join: true,
};
const LINUX: LinkSupport = LinkSupport {
    host: false,
    join: true,
};
const PARAMS: DisplayRequestParams = DisplayRequestParams {
    width: 1920,
    height: 1200,
    density_dpi: 240,
    refresh_hz: 60,
    max_width: 1920,
    max_height: 1200,
    max_refresh_hz: 60,
};

/// A paired desktop (joins links) and tablet (hosts them). The desktop dialed, so it saved the
/// tablet's address and reconnects over the "LAN" after a link ends.
fn pair() -> (tempfile::TempDir, Node, Node) {
    let dir = test_directory();
    let desktop = Node::start(&dir.path().join("desktop"), "Desktop", "linux", LINUX);
    let tablet = Node::start(&dir.path().join("tablet"), "Tablet", "android", ANDROID);
    desktop.command(Command::AddAddress {
        address: format!("127.0.0.1:{}", tablet.core.listen_port()),
    });
    let code = |node: &Node| {
        node.core
            .snapshot()
            .devices
            .first()
            .and_then(|d| d.pairing_code.clone())
    };
    wait(|| code(&desktop).is_some() && code(&tablet).is_some());
    let pairing_code = code(&desktop).unwrap();
    desktop.command(Command::ConfirmPair {
        device_id: tablet.id(),
        pairing_code: pairing_code.clone(),
    });
    tablet.command(Command::ConfirmPair {
        device_id: desktop.id(),
        pairing_code,
    });
    wait(|| connected(&desktop, "lan") && connected(&tablet, "lan"));
    (dir, desktop, tablet)
}
fn connected(node: &Node, link: &str) -> bool {
    node.core
        .snapshot()
        .devices
        .first()
        .is_some_and(|d| d.state == "connected" && d.link == link)
}
fn allow(node: &Node, peer: &Node, capability: i32) {
    node.command(Command::SetCapability {
        device_id: peer.id(),
        capability,
        enabled: true,
    });
}
fn allow_direct(desktop: &Node, tablet: &Node) {
    allow(desktop, tablet, WIFI_DIRECT);
    allow(tablet, desktop, WIFI_DIRECT);
    wait(|| desktop.device().direct_ready && tablet.device().direct_ready);
}

struct Requested {
    link_id: String,
    role: LinkRole,
    ssid: String,
    passphrase: String,
    frequency_mhz: u32,
}
#[track_caller]
fn requested(node: &Node) -> Requested {
    node.take(|e| match e {
        CoreEvent::LinkRequested {
            link_id,
            role,
            ssid,
            passphrase,
            frequency_mhz,
            ..
        } => Some(Requested {
            link_id: link_id.clone(),
            role: *role,
            ssid: ssid.clone(),
            passphrase: passphrase.clone(),
            frequency_mhz: *frequency_mhz,
        }),
        _ => None,
    })
}
#[track_caller]
fn released(node: &Node) -> (String, String) {
    node.take(|e| match e {
        CoreEvent::LinkReleased {
            link_id, reason, ..
        } => Some((link_id.clone(), reason.clone())),
        _ => None,
    })
}
/// Plays both platforms through a successful link setup.
#[track_caller]
fn bring_up(desktop: &Node, tablet: &Node) -> String {
    let host = requested(tablet);
    assert_eq!(host.role, LinkRole::Host);
    assert!(host.ssid.starts_with("DIRECT-") && host.passphrase.len() >= 8);
    assert_eq!(tablet.device().direct_state, "connecting");
    tablet.command(Command::LinkPrepared {
        link_id: host.link_id.clone(),
        address: "127.0.0.1".into(),
        frequency_mhz: 5180,
    });
    let join = requested(desktop);
    assert_eq!(join.role, LinkRole::Join);
    assert_eq!(
        (
            &join.link_id,
            &join.ssid,
            &join.passphrase,
            join.frequency_mhz
        ),
        (&host.link_id, &host.ssid, &host.passphrase, 5180)
    );
    desktop.command(Command::LinkJoined {
        link_id: join.link_id,
    });
    wait(|| connected(desktop, "wifi_direct") && connected(tablet, "wifi_direct"));
    let device = desktop.device();
    assert_eq!(
        (device.direct_state.as_str(), device.direct_frequency_mhz),
        ("up", 5180)
    );
    host.link_id
}

#[test]
fn wifi_direct_is_off_by_default_and_needs_both_sides() {
    let (_dir, desktop, tablet) = pair();
    let (d, t) = (desktop.device(), tablet.device());
    assert!(d.direct_supported && t.direct_supported);
    assert!(!d.direct_enabled && !t.direct_enabled && !d.direct_ready);

    allow(&desktop, &tablet, WIFI_DIRECT);
    wait(|| desktop.device().direct_enabled);
    desktop.command(Command::StartLink {
        device_id: tablet.id(),
    });
    wait(|| desktop.error().is_some_and(|e| e.contains("not allowed")));
    assert!(!tablet.saw(|e| matches!(e, CoreEvent::LinkRequested { .. })));

    allow(&tablet, &desktop, WIFI_DIRECT);
    wait(|| desktop.device().direct_ready && tablet.device().direct_ready);
}

#[test]
fn a_device_without_wifi_direct_is_never_offered_a_link() {
    let dir = test_directory();
    let desktop = Node::start(
        &dir.path().join("desktop"),
        "Desktop",
        "linux",
        LinkSupport::default(),
    );
    let tablet = Node::start(&dir.path().join("tablet"), "Tablet", "android", ANDROID);
    tablet.command(Command::AddAddress {
        address: format!("127.0.0.1:{}", desktop.core.listen_port()),
    });
    wait(|| {
        tablet
            .core
            .snapshot()
            .devices
            .first()
            .is_some_and(|d| d.pairing_code.is_some())
    });
    assert!(!tablet.device().direct_supported);
    // Granting it locally is fine, but nothing can be brought up with this peer.
    desktop.command(Command::SetCapability {
        device_id: tablet.id(),
        capability: WIFI_DIRECT,
        enabled: true,
    });
    wait(|| {
        desktop
            .error()
            .is_some_and(|e| e.contains("unsupported capability"))
    });
}

#[test]
fn start_link_moves_the_connection_and_stop_returns_to_the_lan() {
    let (_dir, desktop, tablet) = pair();
    allow_direct(&desktop, &tablet);
    desktop.command(Command::StartLink {
        device_id: tablet.id(),
    });
    let link_id = bring_up(&desktop, &tablet);

    // The new connection is trusted and ready: the clipboard flows over it.
    desktop.command(Command::SendClipboard {
        mime_type: "text/plain".into(),
        data: b"over the link".to_vec(),
    });
    tablet.take(|e| match e {
        CoreEvent::ClipboardReceived { data, .. } if data == b"over the link" => Some(()),
        _ => None,
    });

    tablet.command(Command::StopLink {
        device_id: desktop.id(),
    });
    assert_eq!(released(&tablet), (link_id.clone(), "stopped".into()));
    assert_eq!(released(&desktop).0, link_id);
    wait(|| connected(&desktop, "lan") && connected(&tablet, "lan"));
    assert_eq!(desktop.device().direct_state, "idle");
}

/// Both sides allow the second screen and Wi-Fi Direct.
fn allow_all(desktop: &Node, tablet: &Node) {
    allow_direct(desktop, tablet);
    allow(desktop, tablet, DISPLAY_HOST);
    allow(tablet, desktop, DISPLAY_SINK);
    wait(|| tablet.device().display_ready);
}
fn prefer_direct(tablet: &Node, desktop: &Node) {
    tablet.command(Command::SetPreferDirect {
        device_id: desktop.id(),
        enabled: true,
    });
    wait(|| tablet.device().prefer_direct);
}
fn request_display(tablet: &Node, desktop: &Node) {
    tablet.command(Command::RequestDisplay {
        device_id: desktop.id(),
        params: PARAMS,
    });
}
/// Host accepts the pending request; returns (host channel, sink channel).
fn accept_display(desktop: &Node, tablet: &Node) -> (DisplayChannel, DisplayChannel) {
    let session_id = desktop.take(|e| match e {
        CoreEvent::DisplayRequested { session_id, .. } => Some(session_id.clone()),
        _ => None,
    });
    desktop.command(Command::AcceptDisplay {
        device_id: tablet.id(),
        session_id: session_id.clone(),
        width: 1920,
        height: 1200,
        refresh_hz: 60,
    });
    for node in [desktop, tablet] {
        node.take(|e| match e {
            CoreEvent::DisplayStarted { session_id: s, .. } if *s == session_id => Some(()),
            _ => None,
        });
    }
    (
        desktop.core.take_display(&session_id).unwrap(),
        tablet.core.take_display(&session_id).unwrap(),
    )
}
/// Video reaches the sink: the host keeps offering keyframes (as an encoder answering keyframe
/// requests would) until one arrives.
#[track_caller]
fn video_flows(host: &DisplayChannel, sink: &DisplayChannel) {
    let start = Instant::now();
    loop {
        let _ = host.send_frame(VideoFrame {
            pts_us: start.elapsed().as_micros() as u64 + 1,
            keyframe: true,
            data: vec![1; 1000],
        });
        if sink.next_frame(Duration::from_millis(50)).is_ok() {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "no video");
    }
}

#[test]
fn a_fast_lan_carries_the_second_screen_without_touching_the_radio() {
    let (_dir, desktop, tablet) = pair();
    allow_all(&desktop, &tablet);
    request_display(&tablet, &desktop);
    let (host, sink) = accept_display(&desktop, &tablet);
    video_flows(&host, &sink);
    // Loopback easily carries the stream: measured, and no group was asked for.
    let device = tablet.device();
    assert_eq!(device.link, "lan");
    assert_eq!(device.link_reason, "lan_sufficient");
    assert!(device.lan_kbps > 10_000, "{}", device.lan_kbps);
    assert!(!tablet.saw(|e| matches!(e, CoreEvent::LinkRequested { .. })));
    assert!(!desktop.saw(|e| matches!(e, CoreEvent::LinkRequested { .. })));
}

#[test]
fn preferring_direct_moves_to_the_link_before_the_second_screen_starts() {
    let (_dir, desktop, tablet) = pair();
    allow_all(&desktop, &tablet);
    prefer_direct(&tablet, &desktop);
    request_display(&tablet, &desktop);
    wait(|| tablet.device().display_state == "requesting");
    bring_up(&desktop, &tablet);
    // Only now does the host hear about the request.
    let (host, sink) = accept_display(&desktop, &tablet);
    assert!(connected(&desktop, "wifi_direct") && connected(&tablet, "wifi_direct"));
    assert_eq!(tablet.device().link_reason, "preferred");
    video_flows(&host, &sink);
}

#[test]
fn a_running_second_screen_follows_the_connection_onto_the_link_and_back() {
    let (_dir, desktop, tablet) = pair();
    allow_all(&desktop, &tablet);
    request_display(&tablet, &desktop);
    let (host, sink) = accept_display(&desktop, &tablet);
    video_flows(&host, &sink);

    // The user asks for Wi-Fi Direct while the screen runs.
    tablet.command(Command::StartLink {
        device_id: desktop.id(),
    });
    let link_id = bring_up(&desktop, &tablet);
    video_flows(&host, &sink);

    // The group disappears: the LAN connection, kept as the standby, takes over at once.
    tablet.command(Command::LinkFailed {
        link_id: link_id.clone(),
        reason: "Wi-Fi Direct group ended".into(),
    });
    assert_eq!(released(&tablet).0, link_id);
    assert_eq!(released(&desktop).0, link_id);
    wait(|| connected(&desktop, "lan") && connected(&tablet, "lan"));
    video_flows(&host, &sink);
    for node in [&desktop, &tablet] {
        assert!(!node.saw(|e| matches!(e, CoreEvent::DisplayStopped { .. })));
    }
}

#[test]
fn a_failed_link_falls_back_to_the_lan_for_the_second_screen() {
    let (_dir, desktop, tablet) = pair();
    allow_all(&desktop, &tablet);
    prefer_direct(&tablet, &desktop);
    request_display(&tablet, &desktop);
    let host = requested(&tablet);
    tablet.command(Command::LinkFailed {
        link_id: host.link_id.clone(),
        reason: "Wi-Fi Direct is off".into(),
    });
    assert_eq!(released(&tablet).0, host.link_id);
    let session_id = desktop.take(|e| match e {
        CoreEvent::DisplayRequested { session_id, .. } => Some(session_id.clone()),
        _ => None,
    });
    assert!(connected(&desktop, "lan") && connected(&tablet, "lan"));
    assert_eq!(tablet.device().link_reason, "direct_unreachable");
    // The desktop never got as far as joining, so it has nothing to release.
    assert!(!desktop.saw(|e| matches!(e, CoreEvent::LinkReleased { .. })));
    desktop.command(Command::RejectDisplay {
        device_id: tablet.id(),
        session_id,
        reason: "test".into(),
    });
    tablet.take(|e| match e {
        CoreEvent::DisplayStopped { .. } => Some(()),
        _ => None,
    });

    // The failure is remembered: the next request goes straight over the LAN.
    request_display(&tablet, &desktop);
    desktop.take(|e| match e {
        CoreEvent::DisplayRequested { .. } => Some(()),
        _ => None,
    });
    assert!(!tablet.saw(|e| matches!(e, CoreEvent::LinkRequested { .. })));
}

#[test]
fn revoking_wifi_direct_ends_the_link() {
    let (_dir, desktop, tablet) = pair();
    allow_direct(&desktop, &tablet);
    tablet.command(Command::StartLink {
        device_id: desktop.id(),
    });
    let link_id = bring_up(&desktop, &tablet);
    desktop.command(Command::SetCapability {
        device_id: tablet.id(),
        capability: WIFI_DIRECT,
        enabled: false,
    });
    assert_eq!(released(&desktop).0, link_id);
    assert_eq!(released(&tablet).0, link_id);
    wait(|| connected(&desktop, "lan") && connected(&tablet, "lan"));
}

#[test]
fn a_link_that_cannot_be_dialed_is_abandoned() {
    let (_dir, desktop, tablet) = pair();
    allow_direct(&desktop, &tablet);
    desktop.command(Command::StartLink {
        device_id: tablet.id(),
    });
    let host = requested(&tablet);
    // A group address nobody answers at (TEST-NET-1).
    tablet.command(Command::LinkPrepared {
        link_id: host.link_id.clone(),
        address: "192.0.2.1".into(),
        frequency_mhz: 2437,
    });
    let join = requested(&desktop);
    desktop.command(Command::LinkJoined {
        link_id: join.link_id,
    });
    assert_eq!(released(&desktop).0, host.link_id);
    assert_eq!(released(&tablet).0, host.link_id);
    // A user-started link reports why it failed; the LAN connection was never touched.
    wait(|| {
        desktop
            .error()
            .is_some_and(|e| e.contains("Wi-Fi Direct failed"))
    });
    assert!(connected(&desktop, "lan") && connected(&tablet, "lan"));
}
