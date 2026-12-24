// SPDX-License-Identifier: GPL-3.0-or-later
//! Data sync over loopback QUIC: two cores negotiate the permission in `Ready` and open channels.
use lava_core::{
    Command, CoreConfig, CoreEvent, CoreHandle, DATA_SYNC, Device, DisplayRequestParams,
    SyncChannel, SyncClose, SyncError, VideoFrame,
};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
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
            platform: if name == "Desktop" {
                "linux"
            } else {
                "android"
            }
            .into(),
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
#[track_caller]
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
#[track_caller]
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

const LONG: Duration = Duration::from_secs(10);
const SHORT: Duration = Duration::from_millis(300);

/// Two paired cores that are ready for data sync. The directory must outlive them.
#[track_caller]
fn ready_pair(dir: &Path) -> (Node, Node) {
    ready_nodes(dir, "Phone", "Tablet")
}
#[track_caller]
fn ready_nodes(dir: &Path, a: &'static str, b: &'static str) -> (Node, Node) {
    let a = Node::start(&dir.join("a"), a, true);
    let b = Node::start(&dir.join("b"), b, true);
    pair(&a, &b);
    a.allow(&b, true);
    b.allow(&a, true);
    wait(|| a.ready(&b) && b.ready(&a));
    (a, b)
}
/// Gives a permission back that `node` just withdrew. Waits first until both sides show it as gone:
/// a channel opened on the strength of the old state is refused.
#[track_caller]
fn allow_again(node: &Node, peer: &Node) {
    wait(|| !node.ready(peer) && !peer.ready(node));
    node.allow(peer, true);
    wait(|| node.ready(peer) && peer.ready(node));
}
/// The next channel a peer opened to `node`.
#[track_caller]
fn incoming(node: &Node) -> SyncChannel {
    let mut taken = None;
    wait(|| {
        while let Some(event) = node.core.next_event() {
            if let CoreEvent::SyncIncoming { channel_id, .. } = event {
                taken = node.core.take_sync(&channel_id);
                assert!(node.core.take_sync(&channel_id).is_none(), "taken once");
                return true;
            }
        }
        false
    });
    taken.expect("the announced channel can be taken")
}
#[track_caller]
fn open(from: &Node, to: &Node) -> (SyncChannel, SyncChannel) {
    let near = from.core.open_sync(&to.id()).unwrap();
    let far = incoming(to);
    assert_eq!(near.id(), far.id());
    assert_eq!(far.device_id(), from.id());
    (near, far)
}
fn write_all(channel: &SyncChannel, mut data: &[u8]) {
    while !data.is_empty() {
        let count = channel.write(data, LONG).unwrap();
        data = &data[count..];
    }
}
/// Reads to the end of the peer's bytes.
fn read_to_end(channel: &SyncChannel) -> Vec<u8> {
    let mut all = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match channel.read(&mut buf, LONG).unwrap() {
            0 => return all,
            count => all.extend(&buf[..count]),
        }
    }
}
/// Reads until the channel closes, which it must do, and says why.
fn closes(channel: &SyncChannel) -> SyncClose {
    let mut buf = [0u8; 1024];
    loop {
        match channel.read(&mut buf, LONG) {
            Ok(0) => panic!("the channel finished instead of closing"),
            Ok(_) => {}
            Err(SyncError::Closed(reason)) => return reason,
            Err(SyncError::Timeout) => panic!("the channel did not close"),
        }
    }
}
fn echo(near: &SyncChannel, far: &SyncChannel) {
    for (from, to) in [(near, far), (far, near)] {
        write_all(from, b"hello");
        let mut buf = [0u8; 5];
        let mut got = 0;
        while got < 5 {
            got += to.read(&mut buf[got..], LONG).unwrap();
        }
        assert_eq!(&buf, b"hello");
    }
}

#[test]
fn a_large_transfer_arrives_whole_while_the_other_direction_works() {
    const TOTAL: usize = 100 * 1024 * 1024;
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    let (near, far) = open(&a, &b);
    thread::scope(|scope| {
        let sender = scope.spawn(|| {
            let mut hash = Sha256::new();
            let mut chunk = vec![0u8; 1024 * 1024];
            for round in 0..TOTAL / chunk.len() {
                for (index, byte) in chunk.iter_mut().enumerate() {
                    *byte = (index * 31 + round * 7) as u8;
                }
                hash.update(&chunk);
                write_all(&near, &chunk);
            }
            near.finish();
            hash.finalize()
        });
        let receiver = scope.spawn(|| {
            write_all(&far, b"and back");
            far.finish();
            let (mut hash, mut total) = (Sha256::new(), 0);
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match far.read(&mut buf, LONG).unwrap() {
                    0 => break,
                    count => {
                        hash.update(&buf[..count]);
                        total += count;
                    }
                }
            }
            assert_eq!(total, TOTAL);
            hash.finalize()
        });
        assert_eq!(read_to_end(&near), b"and back");
        assert_eq!(sender.join().unwrap(), receiver.join().unwrap());
    });
}

#[test]
fn a_peer_that_does_not_read_makes_the_writer_wait() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    let (near, far) = open(&a, &b);
    let chunk = vec![5u8; 64 * 1024];
    let mut sent = 0;
    let error = loop {
        match near.write(&chunk, SHORT) {
            Ok(count) => sent += count,
            Err(error) => break error,
        }
        assert!(sent < 8 * 1024 * 1024, "nothing bounds what is queued");
    };
    assert_eq!(error, SyncError::Timeout);
    near.finish();
    assert_eq!(read_to_end(&far).len(), sent);
}

#[test]
fn each_direction_ends_on_its_own() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    let (near, far) = open(&a, &b);
    write_all(&near, b"question");
    near.finish();
    assert_eq!(read_to_end(&far), b"question");
    write_all(&far, b"answer");
    far.finish();
    assert_eq!(read_to_end(&near), b"answer");
}

#[test]
fn what_was_written_before_a_drop_arrives_even_while_the_peer_writes() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    for _ in 0..10 {
        let (near, far) = open(&a, &b);
        echo(&near, &far);
        let last = vec![9u8; 100_000];
        write_all(&near, &last);
        thread::scope(|scope| {
            scope.spawn(|| {
                // Ends once the other side stopped listening.
                while far.write(&[1u8; 4096], LONG).is_ok() {}
            });
            drop(near);
            assert_eq!(read_to_end(&far), last);
        });
        drop(far);
    }
    assert!(a.connected(&b) && b.connected(&a));
}

#[test]
fn stopping_a_core_disconnects_both_ends() {
    let dir = test_directory();
    let (a, mut b) = ready_pair(dir.path());
    let (near, far) = open(&a, &b);
    echo(&near, &far);
    b.core.stop();
    let gone = SyncError::Closed(SyncClose::Disconnected);
    let stopped = Instant::now();
    assert_eq!(closes(&far), SyncClose::Disconnected);
    assert_eq!(far.write(b"x", LONG), Err(gone));
    // The stopping core may be gone before its goodbye is: then only QUIC's idle timeout (30 s)
    // tells the peer.
    let mut end = near.read(&mut [0u8; 1], LONG);
    while end == Err(SyncError::Timeout) && stopped.elapsed() < Duration::from_secs(40) {
        end = near.read(&mut [0u8; 1], LONG);
    }
    assert_eq!(end, Err(gone));
    // The two directions close one after the other.
    wait(|| near.write(b"x", LONG) == Err(gone));
}

#[test]
fn withdrawing_the_permission_ends_the_channel_but_not_the_connection() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    for withdraw in [&a, &b] {
        let other = if withdraw.id() == a.id() { &b } else { &a };
        let (near, far) = open(&a, &b);
        echo(&near, &far);
        withdraw.allow(other, false);
        assert_eq!(closes(&near), SyncClose::NotAllowed);
        assert_eq!(closes(&far), SyncClose::NotAllowed);
        clipboard_arrives(&a, &b, format!("from {}", withdraw.name).as_bytes());
        allow_again(withdraw, other);
    }
    let (near, far) = open(&a, &b);
    echo(&near, &far);
    a.command(Command::Unpair { device_id: b.id() });
    closes(&near);
    closes(&far);
}

#[test]
fn a_channel_needs_a_ready_peer() {
    let dir = test_directory();
    let a = Node::start(&dir.path().join("a"), "Phone", true);
    let old = Node::start(&dir.path().join("old"), "Tablet", false);
    assert_eq!(a.core.open_sync(&old.id()).err(), Some(SyncClose::NotReady));
    pair(&a, &old);
    a.allow(&old, true);
    wait(|| a.enabled(&old));
    assert_eq!(a.core.open_sync(&old.id()).err(), Some(SyncClose::NotReady));
    clipboard_arrives(&a, &old, b"still connected");
}

#[test]
fn a_third_channel_to_a_peer_is_refused_until_one_ends() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    let first = open(&a, &b);
    let second = open(&a, &b);
    assert_eq!(a.core.open_sync(&b.id()).err(), Some(SyncClose::Busy));
    // The limit is per direction.
    let back = open(&b, &a);
    echo(&back.0, &back.1);
    drop(first);
    let mut third = None;
    wait(|| {
        third = a.core.open_sync(&b.id()).ok();
        third.is_some()
    });
    let (near, far) = (third.unwrap(), incoming(&b));
    echo(&near, &far);
    echo(&second.0, &second.1);
}

#[test]
fn giving_up_on_channels_at_once_does_not_cost_the_connection() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    for round in 0..20 {
        wait(|| match a.core.open_sync(&b.id()) {
            Ok(channel) if round % 2 == 0 => {
                channel.abort();
                true
            }
            Ok(_) => true,
            Err(SyncClose::Busy) => {
                // Slots at the other end are free once its application let go.
                for event in b.core.drain_events() {
                    if let CoreEvent::SyncIncoming { channel_id, .. } = event {
                        b.core.take_sync(&channel_id);
                    }
                }
                false
            }
            Err(error) => panic!("{error}"),
        });
    }
    thread::sleep(SHORT);
    assert!(a.connected(&b) && b.connected(&a));
    clipboard_arrives(&a, &b, b"still connected");
}

#[test]
fn refusing_a_channel_reaches_its_opener() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    let (near, far) = open(&a, &b);
    far.abort();
    assert_eq!(closes(&near), SyncClose::Aborted);
}

#[test]
fn both_sides_can_open_a_channel_at_once() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    let from_a = a.core.open_sync(&b.id()).unwrap();
    let from_b = b.core.open_sync(&a.id()).unwrap();
    let (at_b, at_a) = (incoming(&b), incoming(&a));
    echo(&from_a, &at_b);
    echo(&from_b, &at_a);
}

#[test]
fn a_channel_opened_as_soon_as_the_peer_is_ready_is_accepted() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    for _ in 0..15 {
        b.allow(&a, false);
        wait(|| !a.ready(&b));
        b.allow(&a, true);
        let mut near = None;
        wait(|| {
            near = a.core.open_sync(&b.id()).ok();
            near.is_some()
        });
        let far = incoming(&b);
        echo(&near.unwrap(), &far);
    }
}

#[test]
fn sync_and_a_second_screen_share_a_connection() {
    let dir = test_directory();
    let (desktop, tablet) = ready_nodes(dir.path(), "Desktop", "Tablet");
    desktop.command(Command::SetCapability {
        device_id: tablet.id(),
        capability: lava_core::DISPLAY_HOST,
        enabled: true,
    });
    tablet.command(Command::SetCapability {
        device_id: desktop.id(),
        capability: lava_core::DISPLAY_SINK,
        enabled: true,
    });
    wait(|| tablet.peer(&desktop).is_some_and(|d| d.display_ready));
    wait(|| desktop.peer(&tablet).is_some_and(|d| d.display_ready));
    tablet.command(Command::RequestDisplay {
        device_id: desktop.id(),
        params: DisplayRequestParams {
            width: 1280,
            height: 800,
            density_dpi: 240,
            refresh_hz: 60,
            max_width: 0,
            max_height: 0,
            max_refresh_hz: 0,
        },
    });
    wait(|| {
        desktop.core.drain_events().into_iter().any(|event| {
            let CoreEvent::DisplayRequested { session_id, .. } = event else {
                return false;
            };
            desktop.command(Command::AcceptDisplay {
                device_id: tablet.id(),
                session_id,
                width: 1280,
                height: 800,
                refresh_hz: 60,
            });
            true
        })
    });
    let started = |node: &Node| {
        let mut channel = None;
        wait(|| {
            for event in node.core.drain_events() {
                if let CoreEvent::DisplayStarted { session_id, .. } = event {
                    channel = node.core.take_display(&session_id);
                }
            }
            channel.is_some()
        });
        channel.unwrap()
    };
    let (host, sink) = (started(&desktop), started(&tablet));
    let (near, far) = open(&desktop, &tablet);

    let stop = std::sync::atomic::AtomicBool::new(false);
    let received = std::sync::atomic::AtomicUsize::new(0);
    use std::sync::atomic::Ordering::Relaxed;
    thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Relaxed) {
                let _ = near.write(&[3u8; 64 * 1024], Duration::from_millis(50));
            }
        });
        scope.spawn(|| {
            let mut buf = vec![0u8; 64 * 1024];
            while !stop.load(Relaxed) {
                if let Ok(count) = far.read(&mut buf, Duration::from_millis(50)) {
                    received.fetch_add(count, Relaxed);
                }
            }
        });
        let mut frames = 0;
        for index in 0..60u64 {
            let _ = host.send_frame(VideoFrame {
                pts_us: index * 16_667,
                keyframe: index == 0,
                data: vec![1u8; 20_000],
            });
            if sink.next_frame(Duration::from_millis(500)).is_ok() {
                frames += 1;
            }
        }
        clipboard_arrives(&desktop, &tablet, b"while syncing");
        stop.store(true, Relaxed);
        assert!(frames >= 50, "only {frames} of 60 frames arrived");
    });
    assert!(received.load(Relaxed) > 1024 * 1024, "sync made progress");
}

/// The ID of the next channel a peer opened to `node`, without taking it.
#[track_caller]
fn announced(node: &Node) -> String {
    let mut id = None;
    wait(|| {
        while let Some(event) = node.core.next_event() {
            if let CoreEvent::SyncIncoming { channel_id, .. } = event {
                id = Some(channel_id);
                return true;
            }
        }
        false
    });
    id.unwrap()
}

#[test]
fn channels_nobody_took_count_towards_the_limit_after_their_peer_left() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    for _ in 0..2 {
        let near = a.core.open_sync(&b.id()).unwrap();
        write_all(&near, b"one way");
        drop(near);
        announced(&b);
    }
    thread::sleep(SHORT);
    // This side has places again; the peer still holds two channels.
    let mut third = None;
    wait(|| {
        third = a.core.open_sync(&b.id()).ok();
        third.is_some()
    });
    assert_eq!(closes(&third.unwrap()), SyncClose::Busy);
}

#[test]
fn a_taken_channel_counts_towards_the_limit_until_it_is_dropped() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    let mut taken = Vec::new();
    for _ in 0..2 {
        let (near, far) = open(&a, &b);
        write_all(&near, b"unread");
        near.finish();
        far.finish();
        assert_eq!(read_to_end(&near), b"");
        drop(near);
        taken.push(far);
    }
    thread::sleep(SHORT);
    let refused = a.core.open_sync(&b.id()).unwrap();
    assert_eq!(closes(&refused), SyncClose::Busy);
    drop(refused);
    assert_eq!(read_to_end(&taken[0]), b"unread");
    taken.pop();
    thread::sleep(SHORT);
    let (near, far) = open(&a, &b);
    echo(&near, &far);
}

#[test]
fn a_permission_withdrawn_right_after_opening_does_not_look_like_the_end() {
    // The peer says nothing back, so the opener cannot reset the stream at once. The peer may also
    // have finished its own direction, or the opening application may have dropped the channel.
    for (finished, dropped) in [(false, false), (true, false), (false, true)] {
        let dir = test_directory();
        let (a, b) = ready_pair(dir.path());
        let (near, far) = open(&a, &b);
        while near.write(&[1u8; 64 * 1024], SHORT).is_ok() {}
        if finished {
            far.finish();
        }
        let near = (!dropped).then_some(near);
        a.allow(&b, false);
        assert_eq!(closes(&far), SyncClose::NotAllowed);
        drop(near);
    }
}

#[test]
fn what_arrived_whole_stays_when_the_permission_goes() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    let (near, far) = open(&a, &b);
    write_all(&near, b"all of it");
    near.finish();
    thread::sleep(SHORT);
    a.allow(&b, false);
    thread::sleep(SHORT);
    assert_eq!(read_to_end(&far), b"all of it");
}

#[test]
fn a_waiting_channel_is_gone_once_the_permission_is() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    for unpair in [false, true] {
        let near = a.core.open_sync(&b.id()).unwrap();
        write_all(&near, b"not to be read");
        drop(near);
        let id = announced(&b);
        thread::sleep(SHORT);
        if unpair {
            b.command(Command::Unpair { device_id: a.id() });
            wait(|| b.peer(&a).is_none_or(|d| !d.trusted));
        } else {
            b.allow(&a, false);
            wait(|| !b.enabled(&a));
        }
        assert!(b.core.take_sync(&id).is_none());
        if !unpair {
            allow_again(&b, &a);
        }
    }
}

#[test]
fn both_directions_give_the_reason_the_channel_ended() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    for _ in 0..10 {
        let (near, far) = open(&a, &b);
        echo(&near, &far);
        b.allow(&a, false);
        let end = loop {
            if let Err(error) = near.write(&[1u8; 1024], LONG) {
                break error;
            }
        };
        assert_eq!(end, SyncError::Closed(SyncClose::NotAllowed));
        assert_eq!(closes(&near), SyncClose::NotAllowed);
        allow_again(&b, &a);
    }
}

#[test]
fn opening_a_channel_while_the_peer_starts_pairing_again_keeps_the_connection() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    for _ in 0..10 {
        b.command(Command::Pair { device_id: a.id() });
        // Until this side has heard of the pairing too.
        while a.code().is_none() {
            drop(a.core.open_sync(&b.id()));
        }
        thread::sleep(Duration::from_millis(100));
        for (node, peer) in [(&a, &b), (&b, &a)] {
            node.command(Command::ConfirmPair {
                device_id: peer.id(),
                pairing_code: node.code().expect("still pairing"),
            });
        }
        wait(|| a.ready(&b) && b.ready(&a));
        for event in b.core.drain_events() {
            if let CoreEvent::SyncIncoming { channel_id, .. } = event {
                b.core.take_sync(&channel_id);
            }
        }
    }
}

/// A channel with both ends connected to sockets, and how many of the two have ended.
fn open_sockets(a: &Node, b: &Node) -> (UnixStream, UnixStream, Arc<AtomicUsize>) {
    let (near, far) = open(a, b);
    let ended = Arc::new(AtomicUsize::new(0));
    let socket = |channel: SyncChannel| {
        let ended = ended.clone();
        let socket = channel
            .into_socket(move || {
                ended.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
        socket.set_read_timeout(Some(LONG)).unwrap();
        socket.set_write_timeout(Some(LONG)).unwrap();
        socket
    };
    (socket(near), socket(far), ended)
}
fn socket_echo(near: &UnixStream, far: &UnixStream) {
    for (mut from, mut to) in [(near, far), (far, near)] {
        from.write_all(b"hello").unwrap();
        let mut buf = [0u8; 5];
        to.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
    }
}
fn read_all(mut socket: &UnixStream) -> Vec<u8> {
    let mut all = Vec::new();
    socket.read_to_end(&mut all).unwrap();
    all
}

#[test]
fn sockets_carry_both_directions_at_once() {
    const TOTAL: usize = 20 * 1024 * 1024;
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    let (near, far, ended) = open_sockets(&a, &b);
    let data = |seed: usize| -> Vec<u8> {
        (0..TOTAL)
            .map(|i| (i * 31 + i / 977 + seed) as u8)
            .collect()
    };
    let (there, back) = (data(1), data(2));
    thread::scope(|scope| {
        for (mut socket, bytes) in [(&near, &there), (&far, &back)] {
            scope.spawn(move || {
                socket.write_all(bytes).unwrap();
                socket.shutdown(Shutdown::Write).unwrap();
            });
        }
        let reader = scope.spawn(|| read_all(&far) == there);
        assert!(read_all(&near) == back);
        assert!(reader.join().unwrap());
    });
    // Both directions finished, so both ends are done although the applications keep theirs open.
    wait(|| ended.load(Ordering::SeqCst) == 2);
}

#[test]
fn a_socket_shut_down_for_writing_still_reads_the_answer() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    let (mut near, mut far, ended) = open_sockets(&a, &b);
    near.write_all(b"question").unwrap();
    near.shutdown(Shutdown::Write).unwrap();
    assert_eq!(read_all(&far), b"question");
    // Longer than the bridge takes to look for a hangup.
    thread::sleep(Duration::from_millis(1200));
    assert_eq!(ended.load(Ordering::SeqCst), 0);
    far.write_all(b"answer").unwrap();
    drop(far);
    assert_eq!(read_all(&near), b"answer");
    drop(near);
    wait(|| ended.load(Ordering::SeqCst) == 2);
}

#[test]
fn what_was_written_before_a_socket_closed_arrives() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    let last = vec![9u8; 300_000];
    for unread in [false, true] {
        let (mut near, mut far, ended) = open_sockets(&a, &b);
        socket_echo(&near, &far);
        if unread {
            far.write_all(b"never read").unwrap();
            thread::sleep(Duration::from_millis(200));
        }
        near.write_all(&last).unwrap();
        drop(near);
        assert_eq!(read_all(&far), last);
        drop(far);
        wait(|| ended.load(Ordering::SeqCst) == 2);
    }
}

#[test]
fn closing_a_silent_socket_frees_the_channel() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    let (near, far, ended) = open_sockets(&a, &b);
    // The peer has sent nothing and never closes; only the hangup tells.
    let closed = Instant::now();
    drop(near);
    wait(|| ended.load(Ordering::SeqCst) >= 1);
    assert!(closed.elapsed() < Duration::from_secs(3));
    assert_eq!(read_all(&far), b"");
    drop(far);
    wait(|| ended.load(Ordering::SeqCst) == 2);
    // More often than there are places for channels.
    for _ in 0..12 {
        let (near, far, ended) = open_sockets(&a, &b);
        socket_echo(&near, &far);
        drop((near, far));
        wait(|| ended.load(Ordering::SeqCst) == 2);
    }
    assert!(a.connected(&b) && b.connected(&a));
}

#[test]
fn a_socket_nobody_reads_makes_the_writer_wait() {
    let dir = test_directory();
    let (a, b) = ready_pair(dir.path());
    let (mut near, far, _) = open_sockets(&a, &b);
    near.set_write_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let chunk = vec![5u8; 64 * 1024];
    let mut sent = 0;
    loop {
        match near.write(&chunk) {
            Ok(count) => sent += count,
            Err(error) => {
                assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
                break;
            }
        }
        assert!(sent < 8 * 1024 * 1024, "nothing bounds what is queued");
    }
    near.shutdown(Shutdown::Write).unwrap();
    assert_eq!(read_all(&far).len(), sent);
}

#[test]
fn a_channel_that_closes_closes_its_sockets() {
    let dir = test_directory();
    let (a, mut b) = ready_pair(dir.path());
    let fails = |mut socket: &UnixStream| {
        assert_eq!(read_all(socket), b"");
        // An error, not a signal that ends the process.
        wait(|| matches!(socket.write(b"x"), Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe));
    };
    let (near, far, ended) = open_sockets(&a, &b);
    socket_echo(&near, &far);
    a.allow(&b, false);
    fails(&near);
    fails(&far);
    wait(|| ended.load(Ordering::SeqCst) == 2);
    allow_again(&a, &b);
    let (near, far, ended) = open_sockets(&a, &b);
    socket_echo(&near, &far);
    b.core.stop();
    fails(&far);
    // The other core may only notice through QUIC's idle timeout; its application can leave earlier.
    drop(near);
    wait(|| ended.load(Ordering::SeqCst) == 2);
}
