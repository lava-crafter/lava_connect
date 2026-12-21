// SPDX-License-Identifier: GPL-3.0-or-later
//! Second screen over loopback QUIC: a Linux core hosts, an Android core shows.
use lava_core::{
    Command, CoreConfig, CoreEvent, CoreHandle, DISPLAY_HOST, DISPLAY_SINK, DisplayChannel,
    DisplayRequestParams, DisplayRole, Feedback, InputEvent, InputKind, RecvError, VideoFrame,
};
use std::{
    cell::RefCell,
    path::Path,
    thread,
    time::{Duration, Instant},
};

fn config(dir: &Path, name: &str, platform: &str) -> CoreConfig {
    CoreConfig {
        storage_dir: dir.into(),
        device_name: name.into(),
        platform: platform.into(),
        listen_port: 0,
        storage_key: None,
        discovery: false,
        wifi_direct: Default::default(),
        data_sync: false,
    }
}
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

/// A core plus the events it produced, so tests can wait for one without losing others.
struct Node {
    core: CoreHandle,
    events: RefCell<Vec<CoreEvent>>,
}
impl Node {
    fn start(dir: &Path, name: &str, platform: &str) -> Self {
        Self {
            core: CoreHandle::start(config(dir, name, platform)).unwrap(),
            events: RefCell::default(),
        }
    }
    fn id(&self) -> String {
        self.core.snapshot().device_id
    }
    fn command(&self, command: Command) {
        self.core.command(command).unwrap();
    }
    /// Waits for and removes the first event matching `pick`.
    fn take<T>(&self, mut pick: impl FnMut(&CoreEvent) -> Option<T>) -> T {
        let mut found = None;
        wait(|| {
            self.events.borrow_mut().extend(self.core.drain_events());
            let mut events = self.events.borrow_mut();
            if let Some(index) = events.iter().position(|e| pick(e).is_some()) {
                found = pick(&events.remove(index));
            }
            found.is_some()
        });
        found.unwrap()
    }
    fn device(&self) -> lava_core::Device {
        self.core.snapshot().devices[0].clone()
    }
    fn error(&self) -> Option<String> {
        self.core.snapshot().error
    }
}

fn code(node: &Node) -> Option<String> {
    node.device().pairing_code
}
fn pair(host: &Node, sink: &Node) {
    sink.command(Command::AddAddress {
        address: format!("127.0.0.1:{}", host.core.listen_port()),
    });
    wait(|| {
        !host.core.snapshot().devices.is_empty()
            && !sink.core.snapshot().devices.is_empty()
            && code(host).is_some()
            && code(sink).is_some()
    });
    let code = code(sink).unwrap();
    sink.command(Command::ConfirmPair {
        device_id: host.id(),
        pairing_code: code.clone(),
    });
    host.command(Command::ConfirmPair {
        device_id: sink.id(),
        pairing_code: code,
    });
    wait(|| host.device().state == "connected" && sink.device().state == "connected");
}
fn allow(node: &Node, peer: &Node, capability: i32, enabled: bool) {
    node.command(Command::SetCapability {
        device_id: peer.id(),
        capability,
        enabled,
    });
}
const PARAMS: DisplayRequestParams = DisplayRequestParams {
    width: 2560,
    height: 1600,
    density_dpi: 320,
    refresh_hz: 120,
    max_width: 1920,
    max_height: 1080,
    max_refresh_hz: 60,
};

/// Sink requests, host accepts at the fitted size; returns (host channel, sink channel).
fn start(host: &Node, sink: &Node) -> (DisplayChannel, DisplayChannel) {
    sink.command(Command::RequestDisplay {
        device_id: host.id(),
        params: PARAMS,
    });
    let (session_id, params) = host.take(|e| match e {
        CoreEvent::DisplayRequested {
            session_id, params, ..
        } => Some((session_id.clone(), *params)),
        _ => None,
    });
    assert_eq!(params, PARAMS);
    assert_eq!(host.device().display_state, "requesting");
    let (width, height, refresh_hz) = params.fit();
    host.command(Command::AcceptDisplay {
        device_id: sink.id(),
        session_id: session_id.clone(),
        width,
        height,
        refresh_hz,
    });
    let started = |node: &Node, expected: DisplayRole| {
        node.take(|e| match e {
            CoreEvent::DisplayStarted {
                session_id: id,
                role,
                width: w,
                height: h,
                refresh_hz: r,
                codec,
                ..
            } if *id == session_id => {
                assert_eq!(
                    (*role, *w, *h, *r, codec.as_str()),
                    (expected, width, height, refresh_hz, "h264")
                );
                Some(())
            }
            _ => None,
        })
    };
    started(host, DisplayRole::Host);
    started(sink, DisplayRole::Sink);
    assert!(sink.core.take_display("wrong").is_none());
    let host_channel = host.core.take_display(&session_id).unwrap();
    let sink_channel = sink.core.take_display(&session_id).unwrap();
    assert!(host.core.take_display(&session_id).is_none(), "taken once");
    wait(|| host.device().display_state == "active" && sink.device().display_state == "active");
    (host_channel, sink_channel)
}
fn stopped(node: &Node) -> String {
    node.take(|e| match e {
        CoreEvent::DisplayStopped { reason, .. } => Some(reason.clone()),
        _ => None,
    })
}
fn frame(keyframe: bool, size: usize) -> VideoFrame {
    VideoFrame {
        pts_us: 42,
        keyframe,
        data: vec![7; size],
    }
}
fn next_frame(channel: &DisplayChannel) -> VideoFrame {
    channel.next_frame(Duration::from_secs(5)).unwrap()
}

#[test]
fn second_screen_is_off_by_default_and_needs_both_sides() {
    let dir = test_directory();
    let host = Node::start(&dir.path().join("host"), "Desktop", "linux");
    let sink = Node::start(&dir.path().join("sink"), "Tablet", "android");
    pair(&host, &sink);
    let (h, s) = (host.device(), sink.device());
    assert!(h.display_supported && s.display_supported);
    assert!(!h.display_enabled && !s.display_enabled && !h.display_ready);
    assert_eq!(h.link, "lan");

    // Roles are fixed by platform: a host cannot grant the sink capability.
    host.command(Command::SetCapability {
        device_id: sink.id(),
        capability: DISPLAY_SINK,
        enabled: true,
    });
    wait(|| {
        host.error()
            .is_some_and(|e| e.contains("unsupported capability"))
    });

    allow(&sink, &host, DISPLAY_SINK, true);
    wait(|| sink.device().display_enabled);
    sink.command(Command::RequestDisplay {
        device_id: host.id(),
        params: PARAMS,
    });
    wait(|| sink.error().is_some_and(|e| e.contains("not allowed")));

    allow(&host, &sink, DISPLAY_HOST, true);
    wait(|| host.device().display_ready && sink.device().display_ready);
    let (host_channel, sink_channel) = start(&host, &sink);
    drop((host_channel, sink_channel));
}

#[test]
fn frames_input_and_keyframe_requests_flow_both_ways() {
    let dir = test_directory();
    let host = Node::start(&dir.path().join("host"), "Desktop", "linux");
    let sink = Node::start(&dir.path().join("sink"), "Tablet", "android");
    pair(&host, &sink);
    allow(&host, &sink, DISPLAY_HOST, true);
    allow(&sink, &host, DISPLAY_SINK, true);
    wait(|| sink.device().display_ready);
    let (host_channel, sink_channel) = start(&host, &sink);

    host_channel.send_frame(frame(true, 300_000)).unwrap();
    let received = next_frame(&sink_channel);
    assert!(received.keyframe && received.data.len() == 300_000 && received.pts_us == 42);

    let touch = InputEvent {
        kind: InputKind::TouchDown,
        pointer_id: 0,
        x: 0.25,
        y: 0.75,
        button: 0,
        scroll_x: 0.0,
        scroll_y: 0.0,
    };
    sink_channel.send_input(vec![touch; 3]).unwrap();
    let feedback = host_channel.next_feedback(Duration::from_secs(5)).unwrap();
    assert_eq!(feedback, Feedback::Input(vec![touch; 3]));
    sink_channel.request_keyframe().unwrap();
    assert_eq!(
        host_channel.next_feedback(Duration::from_secs(5)).unwrap(),
        Feedback::KeyframeRequest
    );
    // After a keyframe request delta frames wait for the next keyframe.
    assert!(host_channel.send_frame(frame(false, 10)).is_err());
    host_channel.send_frame(frame(true, 10)).unwrap();
    assert!(next_frame(&sink_channel).keyframe);

    // Out-of-range input from a sink ends the session instead of reaching the host app.
    sink_channel
        .send_input(vec![InputEvent { x: 2.0, ..touch }])
        .unwrap();
    stopped(&host);
    stopped(&sink);
    assert_eq!(
        sink_channel.next_frame(Duration::from_secs(5)),
        Err(RecvError::Closed)
    );
    assert_eq!(host.device().display_state, "idle");
}

#[test]
fn clipboard_is_delivered_while_video_saturates_the_link() {
    let dir = test_directory();
    let host = Node::start(&dir.path().join("host"), "Desktop", "linux");
    let sink = Node::start(&dir.path().join("sink"), "Tablet", "android");
    pair(&host, &sink);
    allow(&host, &sink, DISPLAY_HOST, true);
    allow(&sink, &host, DISPLAY_SINK, true);
    wait(|| sink.device().display_ready);
    let (host_channel, sink_channel) = start(&host, &sink);
    let running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let producer = {
        let running = running.clone();
        thread::spawn(move || {
            let mut sent = 0;
            while running.load(std::sync::atomic::Ordering::Relaxed) {
                if host_channel.send_frame(frame(true, 1_000_000)).is_ok() {
                    sent += 1;
                }
                thread::sleep(Duration::from_millis(2));
            }
            sent
        })
    };
    // The sink decodes slowly, so the display stream stays full.
    let consumer = {
        let running = running.clone();
        thread::spawn(move || {
            let mut received = 0;
            while running.load(std::sync::atomic::Ordering::Relaxed) {
                if sink_channel.next_frame(Duration::from_millis(50)).is_ok() {
                    received += 1;
                    thread::sleep(Duration::from_millis(30));
                }
            }
            received
        })
    };
    thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    host.command(Command::SendClipboard {
        mime_type: "text/plain".into(),
        data: b"through the video".to_vec(),
    });
    sink.take(|e| match e {
        CoreEvent::ClipboardReceived { data, .. } if data == b"through the video" => Some(()),
        _ => None,
    });
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "clipboard waited {:?} behind video",
        started.elapsed()
    );
    running.store(false, std::sync::atomic::Ordering::Relaxed);
    let sent = producer.join().unwrap();
    let received = consumer.join().unwrap();
    assert!(sent > 0 && received > 0, "sent {sent}, received {received}");
}

#[test]
fn revoking_permission_or_dropping_a_channel_ends_the_session() {
    let dir = test_directory();
    let host = Node::start(&dir.path().join("host"), "Desktop", "linux");
    let sink = Node::start(&dir.path().join("sink"), "Tablet", "android");
    pair(&host, &sink);
    allow(&host, &sink, DISPLAY_HOST, true);
    allow(&sink, &host, DISPLAY_SINK, true);
    wait(|| sink.device().display_ready);

    let (_host_channel, sink_channel) = start(&host, &sink);
    allow(&host, &sink, DISPLAY_HOST, false);
    stopped(&host);
    stopped(&sink);
    assert_eq!(
        sink_channel.next_frame(Duration::from_secs(5)),
        Err(RecvError::Closed)
    );
    wait(|| !sink.device().display_ready);

    allow(&host, &sink, DISPLAY_HOST, true);
    wait(|| sink.device().display_ready);
    let (host_channel, sink_channel) = start(&host, &sink);
    drop(sink_channel);
    stopped(&sink);
    stopped(&host);
    assert!(matches!(
        host_channel.send_frame(frame(true, 10)),
        Err(lava_core::SendError::Closed)
    ));

    // A sink can withdraw a request the host has not answered yet.
    sink.command(Command::RequestDisplay {
        device_id: host.id(),
        params: PARAMS,
    });
    host.take(|e| matches!(e, CoreEvent::DisplayRequested { .. }).then_some(()));
    sink.command(Command::StopDisplay {
        device_id: host.id(),
    });
    stopped(&sink);
    stopped(&host);

    // Unpairing ends an active session.
    let (_host_channel, _sink_channel) = start(&host, &sink);
    host.command(Command::Unpair {
        device_id: sink.id(),
    });
    stopped(&host);
    stopped(&sink);
}

#[test]
fn host_can_reject_a_request() {
    let dir = test_directory();
    let host = Node::start(&dir.path().join("host"), "Desktop", "linux");
    let sink = Node::start(&dir.path().join("sink"), "Tablet", "android");
    pair(&host, &sink);
    allow(&host, &sink, DISPLAY_HOST, true);
    allow(&sink, &host, DISPLAY_SINK, true);
    wait(|| sink.device().display_ready);
    sink.command(Command::RequestDisplay {
        device_id: host.id(),
        params: PARAMS,
    });
    let session_id = host.take(|e| match e {
        CoreEvent::DisplayRequested { session_id, .. } => Some(session_id.clone()),
        _ => None,
    });
    host.command(Command::RejectDisplay {
        device_id: sink.id(),
        session_id,
        reason: "virtual output unavailable".into(),
    });
    assert_eq!(stopped(&sink), "virtual output unavailable");
    stopped(&host);
    // The connection survives a refusal.
    host.command(Command::SendClipboard {
        mime_type: "text/plain".into(),
        data: b"still connected".to_vec(),
    });
    sink.take(|e| matches!(e, CoreEvent::ClipboardReceived { .. }).then_some(()));
}

#[test]
fn display_events_wait_for_a_busy_application_instead_of_being_dropped() {
    let dir = test_directory();
    let host = Node::start(&dir.path().join("host"), "Desktop", "linux");
    let sink = Node::start(&dir.path().join("sink"), "Tablet", "android");
    pair(&host, &sink);
    allow(&host, &sink, DISPLAY_HOST, true);
    allow(&sink, &host, DISPLAY_SINK, true);
    wait(|| sink.device().display_ready);
    host.events.borrow_mut().extend(host.core.drain_events());
    host.events.borrow_mut().clear();
    // Each request after the first replaces the previous one: the host gets a
    // DisplayRequested and a DisplayStopped per request, more than its 32-event queue, while
    // its application reads nothing.
    const REQUESTS: usize = 24;
    for _ in 0..REQUESTS {
        sink.command(Command::RequestDisplay {
            device_id: host.id(),
            params: PARAMS,
        });
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(300));
    let mut events = Vec::new();
    wait(|| {
        events.extend(host.core.drain_events());
        events
            .iter()
            .filter(|e| matches!(e, CoreEvent::DisplayRequested { .. }))
            .count()
            == REQUESTS
    });
    // In order: the last event announces the request that is still current.
    let last = events
        .iter()
        .rev()
        .find_map(|e| match e {
            CoreEvent::DisplayRequested { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .unwrap();
    let (width, height, refresh_hz) = PARAMS.fit();
    host.command(Command::AcceptDisplay {
        device_id: sink.id(),
        session_id: last.clone(),
        width,
        height,
        refresh_hz,
    });
    sink.take(|e| match e {
        CoreEvent::DisplayStarted { session_id, .. } if *session_id == last => Some(()),
        _ => None,
    });
}

#[test]
fn a_stale_session_cannot_end_the_one_that_replaced_it() {
    let dir = test_directory();
    let host = Node::start(&dir.path().join("host"), "Desktop", "linux");
    let sink = Node::start(&dir.path().join("sink"), "Tablet", "android");
    pair(&host, &sink);
    allow(&host, &sink, DISPLAY_HOST, true);
    allow(&sink, &host, DISPLAY_SINK, true);
    wait(|| sink.device().display_ready);
    let (old_host, _old_sink) = start(&host, &sink);
    let old = old_host.session_id().to_owned();
    // The sink rotated and asked again; the old session ends on both sides.
    let (new_host, new_sink) = start(&host, &sink);
    assert_ne!(new_host.session_id(), old);
    // The old session's thread fails late and gives up on its session only.
    host.command(Command::RejectDisplay {
        device_id: sink.id(),
        session_id: old,
        reason: "encoder failed".into(),
    });
    thread::sleep(Duration::from_millis(300));
    assert_eq!(host.device().display_state, "active");
    new_host.send_frame(frame(true, 10)).unwrap();
    assert!(next_frame(&new_sink).keyframe);
}

#[test]
fn a_keyframe_request_is_not_lost_behind_queued_input() {
    let dir = test_directory();
    let host = Node::start(&dir.path().join("host"), "Desktop", "linux");
    let sink = Node::start(&dir.path().join("sink"), "Tablet", "android");
    pair(&host, &sink);
    allow(&host, &sink, DISPLAY_HOST, true);
    allow(&sink, &host, DISPLAY_SINK, true);
    wait(|| sink.device().display_ready);
    let (host_channel, sink_channel) = start(&host, &sink);
    let touch = InputEvent {
        kind: InputKind::TouchMove,
        pointer_id: 0,
        x: 0.5,
        y: 0.5,
        button: 0,
        scroll_x: 0.0,
        scroll_y: 0.0,
    };
    // The host application is busy: its 64-batch input queue fills up.
    for _ in 0..80 {
        let _ = sink_channel.send_input(vec![touch]);
        thread::sleep(Duration::from_millis(2));
    }
    thread::sleep(Duration::from_millis(300));
    sink_channel.request_keyframe().unwrap();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        host_channel.next_feedback(Duration::from_secs(1)).unwrap(),
        Feedback::KeyframeRequest
    );
    // Delta frames are dropped until the keyframe the application now knows to send.
    assert!(host_channel.send_frame(frame(false, 10)).is_err());
    host_channel.send_frame(frame(true, 10)).unwrap();
    assert!(next_frame(&sink_channel).keyframe);
}
