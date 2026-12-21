// SPDX-License-Identifier: GPL-3.0-or-later
//! Data sync permission over loopback QUIC: two cores negotiate it in `Ready`.
use lava_core::{Command, CoreConfig, CoreEvent, CoreHandle, DATA_SYNC, Device};
use std::{
    path::{Path, PathBuf},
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
fn wait(mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "condition timed out"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

struct Node {
    core: CoreHandle,
    dir: PathBuf,
    name: &'static str,
    data_sync: bool,
}
impl Node {
    fn start(dir: &Path, name: &'static str, data_sync: bool) -> Self {
        Self::start_on(dir, name, data_sync, 0)
    }
    fn start_on(dir: &Path, name: &'static str, data_sync: bool, port: u16) -> Self {
        let config = CoreConfig {
            storage_dir: dir.into(),
            device_name: name.into(),
            platform: "android".into(),
            listen_port: port,
            storage_key: None,
            discovery: false,
            wifi_direct: Default::default(),
            data_sync,
        };
        Self {
            core: CoreHandle::start(config).unwrap(),
            dir: dir.into(),
            name,
            data_sync,
        }
    }
    /// Stops the core and starts it again on the same directory and port.
    fn restart(self) -> Self {
        let data_sync = self.data_sync;
        self.restart_with(data_sync)
    }
    /// Like `restart`, with `data_sync` as the new `CoreConfig.data_sync`.
    fn restart_with(mut self, data_sync: bool) -> Self {
        let port = self.core.listen_port();
        self.core.stop();
        Self::start_on(&self.dir, self.name, data_sync, port)
    }
    fn id(&self) -> String {
        self.core.snapshot().device_id
    }
    fn address(&self) -> String {
        format!("127.0.0.1:{}", self.core.listen_port())
    }
    fn command(&self, command: Command) {
        self.core.command(command).unwrap();
    }
    /// What this node shows about `peer`, if anything.
    fn peer(&self, peer: &Node) -> Option<Device> {
        let id = peer.id();
        self.core
            .snapshot()
            .devices
            .into_iter()
            .find(|d| d.id == id)
    }
    fn connected(&self, peer: &Node) -> bool {
        self.peer(peer).is_some_and(|d| d.state == "connected")
    }
    fn ready(&self, peer: &Node) -> bool {
        self.peer(peer).is_some_and(|d| d.data_sync_ready)
    }
    fn enabled(&self, peer: &Node) -> bool {
        self.peer(peer).is_some_and(|d| d.data_sync_enabled)
    }
    fn allow(&self, peer: &Node, enabled: bool) {
        self.command(Command::SetCapability {
            device_id: peer.id(),
            capability: DATA_SYNC,
            enabled,
        });
    }
    fn code(&self) -> Option<String> {
        self.core
            .snapshot()
            .devices
            .iter()
            .find_map(|d| d.pairing_code.clone())
    }
}

/// `a` adds `b` by address (so `a` saves it and redials it) and both users confirm the code.
fn pair(a: &Node, b: &Node) {
    a.command(Command::AddAddress {
        address: b.address(),
    });
    wait(|| a.code().is_some() && b.code().is_some());
    a.command(Command::ConfirmPair {
        device_id: b.id(),
        pairing_code: a.code().unwrap(),
    });
    b.command(Command::ConfirmPair {
        device_id: a.id(),
        pairing_code: b.code().unwrap(),
    });
    wait(|| a.connected(b) && b.connected(a));
}
/// Checks for a while that neither side becomes ready.
fn stays_not_ready(a: &Node, b: &Node) {
    let until = Instant::now() + Duration::from_millis(500);
    while Instant::now() < until {
        assert!(!a.ready(b) && !b.ready(a));
        thread::sleep(Duration::from_millis(20));
    }
}
fn clipboard_arrives(from: &Node, to: &Node, text: &[u8]) {
    to.core.drain_events();
    from.command(Command::SendClipboard {
        mime_type: "text/plain".into(),
        data: text.to_vec(),
    });
    wait(|| {
        to.core.drain_events().iter().any(
            |e| matches!(e, CoreEvent::ClipboardReceived { data, .. } if data.as_slice() == text),
        )
    });
}

#[test]
fn data_sync_is_off_by_default_and_needs_both_sides() {
    let dir = test_directory();
    let a = Node::start(&dir.path().join("a"), "Phone", true);
    let b = Node::start(&dir.path().join("b"), "Tablet", true);
    pair(&a, &b);
    for (node, peer) in [(&a, &b), (&b, &a)] {
        let device = node.peer(peer).unwrap();
        assert!(device.data_sync_supported);
        assert!(!device.data_sync_enabled && !device.data_sync_ready);
    }

    a.allow(&b, true);
    wait(|| a.enabled(&b));
    stays_not_ready(&a, &b);

    b.allow(&a, true);
    wait(|| a.ready(&b) && b.ready(&a));

    // Turning it off mid-session reaches the peer through a new Ready.
    a.allow(&b, false);
    wait(|| !a.ready(&b) && !b.ready(&a));
    assert!(!a.enabled(&b) && b.enabled(&a));
    a.allow(&b, true);
    wait(|| a.ready(&b) && b.ready(&a));
    assert!(a.connected(&b) && b.connected(&a));
}

#[test]
fn a_peer_that_does_not_announce_data_sync_is_never_ready() {
    let dir = test_directory();
    let a = Node::start(&dir.path().join("a"), "Phone", true);
    let old = Node::start(&dir.path().join("old"), "Tablet", false);
    pair(&a, &old);
    a.allow(&old, true);
    wait(|| a.enabled(&old));

    old.allow(&a, true);
    wait(|| {
        old.core
            .snapshot()
            .error
            .is_some_and(|e| e.contains("unsupported capability"))
    });
    stays_not_ready(&a, &old);
    for (node, peer) in [(&a, &old), (&old, &a)] {
        assert!(!node.peer(peer).unwrap().data_sync_supported);
    }
    assert!(!old.enabled(&a));
    // The grant was not sent to a peer that did not announce it: the session carries on.
    assert!(a.connected(&old) && old.connected(&a));
    clipboard_arrives(&a, &old, b"still connected");
    clipboard_arrives(&old, &a, b"both ways");
}

#[test]
fn revoking_trust_ends_data_sync_and_re_pairing_keeps_the_other_side_s_choice() {
    let dir = test_directory();
    let keeper = Node::start(&dir.path().join("keeper"), "Phone", true);
    let forgetter = Node::start(&dir.path().join("forgetter"), "Tablet", true);
    pair(&keeper, &forgetter);
    keeper.allow(&forgetter, true);
    forgetter.allow(&keeper, true);
    wait(|| keeper.ready(&forgetter) && forgetter.ready(&keeper));

    forgetter.command(Command::Unpair {
        device_id: keeper.id(),
    });
    wait(|| !keeper.ready(&forgetter) && !forgetter.ready(&keeper));
    // The trust entry and its permission are gone on the side that revoked it.
    wait(|| forgetter.peer(&keeper).is_none_or(|d| !d.trusted));
    assert!(!forgetter.enabled(&keeper));
    // The other side keeps its own choice, but cannot sync with a peer that does not trust it.
    assert!(keeper.enabled(&forgetter));

    pair(&forgetter, &keeper);
    assert!(
        keeper.enabled(&forgetter),
        "re-pairing keeps the local choice"
    );
    assert!(
        !forgetter.enabled(&keeper),
        "a new trust starts with sync off"
    );
    stays_not_ready(&keeper, &forgetter);
    forgetter.allow(&keeper, true);
    wait(|| keeper.ready(&forgetter) && forgetter.ready(&keeper));
}

#[test]
fn data_sync_permission_survives_restart() {
    let dir = test_directory();
    let a = Node::start(&dir.path().join("a"), "Phone", true);
    let b = Node::start(&dir.path().join("b"), "Tablet", true);
    pair(&a, &b);
    a.allow(&b, true);
    b.allow(&a, true);
    wait(|| a.ready(&b) && b.ready(&a));

    let store: serde_json::Value = serde_json::from_slice(
        &std::fs::read(dir.path().join("a").join("trusted_devices.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(store["devices"][b.id()]["data_sync"], true);

    // `a` saved `b`'s address when pairing, so it reconnects without discovery.
    let b = b.restart();
    let a = a.restart();
    wait(|| a.connected(&b) && b.connected(&a));
    assert!(a.enabled(&b) && b.enabled(&a));
    wait(|| a.ready(&b) && b.ready(&a));
}

#[test]
fn a_grant_stored_with_data_sync_on_can_be_withdrawn_with_it_off() {
    let dir = test_directory();
    let a = Node::start(&dir.path().join("a"), "Phone", true);
    let b = Node::start(&dir.path().join("b"), "Tablet", true);
    pair(&a, &b);
    a.allow(&b, true);
    b.allow(&a, true);
    wait(|| a.ready(&b) && b.ready(&a));

    // As in `data_sync_permission_survives_restart`: `b` first, so `a` redials a fresh core.
    let b = b.restart();
    let a = a.restart_with(false);
    wait(|| a.connected(&b) && b.connected(&a));
    // The stored grant is still shown, but a build that does not announce DATA_SYNC is never ready.
    assert!(a.enabled(&b));
    stays_not_ready(&a, &b);
    // Turning it on is refused; turning it off is not.
    a.allow(&b, true);
    wait(|| {
        a.core
            .snapshot()
            .error
            .is_some_and(|e| e.contains("unsupported capability"))
    });
    a.allow(&b, false);
    wait(|| !a.enabled(&b));
    let store: serde_json::Value = serde_json::from_slice(
        &std::fs::read(dir.path().join("a").join("trusted_devices.json")).unwrap(),
    )
    .unwrap();
    assert!(store["devices"][b.id()].get("data_sync").is_none());
}
