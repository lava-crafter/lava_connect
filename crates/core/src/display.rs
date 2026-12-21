// SPDX-License-Identifier: GPL-3.0-or-later
//! Second screen: the display stream that carries video from a host (virtual display) to a sink
//! (the screen showing it), and input back. Session setup runs on the control stream in
//! `runtime.rs`; this module owns the second stream once it is open.
use anyhow::{Context, Result, bail, ensure};
use lava_protocol::{self as proto, Message, display_message::Body as DisplayBody};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Notify, mpsc as async_mpsc},
};

/// Capability: this device can create a virtual display for a peer.
pub const DISPLAY_HOST: i32 = 3;
/// Capability: this device can show a peer's virtual display.
pub const DISPLAY_SINK: i32 = 4;
/// The only codec in the first phase.
pub const CODEC_H264: &str = "h264";
/// Frames queued on the host longer than this are stale: dropping them (and catching up with a
/// keyframe) keeps latency from building up when the network stalls.
const MAX_FRAME_AGE: Duration = Duration::from_millis(60);
/// Encoded frames waiting to be written on the host.
const HOST_QUEUE: usize = 2;
/// Decoded-side queue on the sink; the decoder thread should keep it near empty.
const SINK_QUEUE: usize = 3;
const FEEDBACK_QUEUE: usize = 64;
const MAX_INPUT_BATCH: usize = 64;
/// Input events per second accepted from a sink; the rest are dropped.
const MAX_INPUT_RATE: u32 = 2000;
const MAX_DIMENSION: u32 = 8192;
/// How far back the sink's delay baseline reaches, and the window judged against it.
const DELAY_HISTORY: Duration = Duration::from_secs(60);
const DELAY_WINDOW: Duration = Duration::from_secs(5);

/// Video bitrate the host encodes at: about 0.07 bits per pixel per frame, within 4–40 Mbit/s.
/// The core uses it to judge whether a connection can carry the second screen.
pub fn bitrate_kbps(width: u32, height: u32, fps: u32) -> u32 {
    let bits = width as f64 * height as f64 * fps as f64 * 0.07;
    ((bits / 1000.0) as u32).clamp(4_000, 40_000)
}

/// Sink: how late frames arrive compared with the best seen recently. Clocks of the two
/// devices differ, but only changes of arrival minus capture time matter, so they cancel out.
#[derive(Default)]
pub(crate) struct DelayMonitor {
    /// (arrival, arrival minus capture time in µs), oldest first.
    samples: Mutex<VecDeque<(Instant, i64)>>,
    /// Origin for arrival times and the newest capture time seen.
    state: Mutex<Option<(Instant, u64)>>,
}
impl DelayMonitor {
    fn record(&self, pts_us: u64) {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap();
        let (origin, newest) = state.get_or_insert((now, 0));
        // Resent frames (a static desktop's keepalive) may carry an old time; skip them.
        if pts_us <= *newest && *newest != 0 {
            return;
        }
        *newest = pts_us;
        let delay = (now - *origin).as_micros() as i64 - pts_us as i64;
        drop(state);
        let mut samples = self.samples.lock().unwrap();
        samples.push_back((now, delay));
        while samples
            .front()
            .is_some_and(|(at, _)| now - *at > DELAY_HISTORY)
        {
            samples.pop_front();
        }
    }
    /// Extra delay (ms) of the last few seconds over the recent best; None without enough frames.
    pub(crate) fn excess_ms(&self) -> Option<u32> {
        let samples = self.samples.lock().unwrap();
        excess_ms(samples.iter().copied(), Instant::now())
    }
}
/// The 90th percentile of delays in the last `DELAY_WINDOW` minus the minimum of all samples.
fn excess_ms(samples: impl Iterator<Item = (Instant, i64)>, now: Instant) -> Option<u32> {
    let mut floor = i64::MAX;
    let mut recent = Vec::new();
    for (at, delay) in samples {
        floor = floor.min(delay);
        if now.saturating_duration_since(at) <= DELAY_WINDOW {
            recent.push(delay);
        }
    }
    if recent.len() < 5 {
        return None;
    }
    recent.sort_unstable();
    let p90 = recent[(recent.len() * 9 / 10).min(recent.len() - 1)];
    Some(((p90 - floor).max(0) / 1000) as u32)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayRole {
    /// This device created the virtual display and sends video.
    Host,
    /// This device shows the peer's virtual display and sends input.
    Sink,
}

/// The display a sink asks for, as sent in `DisplayRequest`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayRequestParams {
    pub width: u32,
    pub height: u32,
    pub density_dpi: u32,
    pub refresh_hz: u32,
    /// Decoder limits; 0 means unknown.
    pub max_width: u32,
    pub max_height: u32,
    pub max_refresh_hz: u32,
}

impl DisplayRequestParams {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_DIMENSION).contains(&self.width)
                && (1..=MAX_DIMENSION).contains(&self.height)
                && (1..=2000).contains(&self.density_dpi)
                && (1..=480).contains(&self.refresh_hz)
                && self.max_width <= 2 * MAX_DIMENSION
                && self.max_height <= 2 * MAX_DIMENSION
                && self.max_refresh_hz <= 480,
            "invalid display request"
        );
        Ok(())
    }

    /// The stream the host should send: the requested size scaled down (keeping the aspect
    /// ratio) to the decoder limits, even dimensions, at most 60 Hz.
    pub fn fit(&self) -> (u32, u32, u32) {
        let (mut width, mut height) = (self.width as f64, self.height as f64);
        // A decoder that reports its limits for landscape usually also decodes the rotated size.
        let (max_w, max_h) = match (self.max_width, self.max_height) {
            (0, _) | (_, 0) => (MAX_DIMENSION, MAX_DIMENSION),
            (w, h) if (width >= height) == (w >= h) => (w, h),
            (w, h) => (h, w),
        };
        let scale = (max_w as f64 / width).min(max_h as f64 / height).min(1.0);
        width *= scale;
        height *= scale;
        let even = |v: f64| ((v as u32) & !1).max(2);
        let mut refresh = self.refresh_hz.min(60);
        if self.max_refresh_hz > 0 {
            refresh = refresh.min(self.max_refresh_hz);
        }
        (even(width), even(height), refresh.max(1))
    }
}

/// One encoded access unit (H.264 Annex-B).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFrame {
    pub pts_us: u64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    TouchDown,
    TouchMove,
    TouchUp,
    TouchCancel,
    PointerMove,
    ButtonDown,
    ButtonUp,
    Scroll,
}

/// Input from the sink. Coordinates are normalized to the virtual display (0..1).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct InputEvent {
    pub kind: InputKind,
    pub pointer_id: u32,
    pub x: f32,
    pub y: f32,
    /// 1 left, 2 right, 3 middle.
    pub button: u32,
    pub scroll_x: f32,
    pub scroll_y: f32,
}

impl InputEvent {
    fn to_proto(self) -> proto::InputEvent {
        use proto::InputKind as K;
        let kind = match self.kind {
            InputKind::TouchDown => K::TouchDown,
            InputKind::TouchMove => K::TouchMove,
            InputKind::TouchUp => K::TouchUp,
            InputKind::TouchCancel => K::TouchCancel,
            InputKind::PointerMove => K::PointerMove,
            InputKind::ButtonDown => K::PointerButtonDown,
            InputKind::ButtonUp => K::PointerButtonUp,
            InputKind::Scroll => K::Scroll,
        };
        proto::InputEvent {
            kind: kind as i32,
            pointer_id: self.pointer_id,
            x: self.x,
            y: self.y,
            button: self.button,
            scroll_x: self.scroll_x,
            scroll_y: self.scroll_y,
        }
    }

    /// Validates input received from the network.
    fn from_proto(event: &proto::InputEvent) -> Result<Self> {
        use proto::InputKind as K;
        let kind = match K::try_from(event.kind).ok() {
            Some(K::TouchDown) => InputKind::TouchDown,
            Some(K::TouchMove) => InputKind::TouchMove,
            Some(K::TouchUp) => InputKind::TouchUp,
            Some(K::TouchCancel) => InputKind::TouchCancel,
            Some(K::PointerMove) => InputKind::PointerMove,
            Some(K::PointerButtonDown) => InputKind::ButtonDown,
            Some(K::PointerButtonUp) => InputKind::ButtonUp,
            Some(K::Scroll) => InputKind::Scroll,
            _ => bail!("unknown input kind"),
        };
        let unit = |v: f32| v.is_finite() && (0.0..=1.0).contains(&v);
        let scroll = |v: f32| v.is_finite() && v.abs() <= 100.0;
        ensure!(
            unit(event.x)
                && unit(event.y)
                && event.pointer_id < 16
                && event.button <= 8
                && scroll(event.scroll_x)
                && scroll(event.scroll_y),
            "invalid input event"
        );
        Ok(Self {
            kind,
            pointer_id: event.pointer_id,
            x: event.x,
            y: event.y,
            button: event.button,
            scroll_x: event.scroll_x,
            scroll_y: event.scroll_y,
        })
    }
}

/// What a sink sends back to the host application.
#[derive(Clone, Debug, PartialEq)]
pub enum Feedback {
    Input(Vec<InputEvent>),
    /// The sink lost frames or the network dropped stale ones: send a keyframe soon.
    KeyframeRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    /// The frame was dropped. Later frames are dropped until a keyframe arrives, so the
    /// application should force one.
    Full,
    /// The session ended.
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecvError {
    Timeout,
    Closed,
}

pub(crate) enum SinkOut {
    Input(Vec<InputEvent>),
    KeyframeRequest,
}

/// The application's end of an active display session, from `CoreHandle::take_display`.
/// It can be shared between threads (e.g. an encoder callback and an input thread); dropping
/// the last reference ends the session.
pub struct DisplayChannel {
    session_id: String,
    inner: Inner,
}

enum Inner {
    Host {
        frames: async_mpsc::Sender<(VideoFrame, Instant)>,
        feedback: Mutex<mpsc::Receiver<Feedback>>,
        dropping: Arc<AtomicBool>,
        /// A keyframe is owed. Kept apart from the feedback queue so a burst of input that
        /// fills the queue cannot lose it while frames are being dropped.
        keyframe: Arc<AtomicBool>,
    },
    Sink {
        frames: Mutex<mpsc::Receiver<VideoFrame>>,
        out: async_mpsc::Sender<SinkOut>,
    },
}

impl DisplayChannel {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
    pub fn role(&self) -> DisplayRole {
        match self.inner {
            Inner::Host { .. } => DisplayRole::Host,
            Inner::Sink { .. } => DisplayRole::Sink,
        }
    }

    /// Host: queues an encoded frame without blocking.
    pub fn send_frame(&self, frame: VideoFrame) -> Result<(), SendError> {
        let Inner::Host {
            frames, dropping, ..
        } = &self.inner
        else {
            return Err(SendError::Closed);
        };
        if dropping.load(Ordering::Relaxed) {
            if !frame.keyframe {
                return Err(SendError::Full);
            }
            dropping.store(false, Ordering::Relaxed);
        }
        match frames.try_send((frame, Instant::now())) {
            Ok(()) => Ok(()),
            Err(async_mpsc::error::TrySendError::Full(_)) => {
                dropping.store(true, Ordering::Relaxed);
                Err(SendError::Full)
            }
            Err(async_mpsc::error::TrySendError::Closed(_)) => Err(SendError::Closed),
        }
    }

    /// Host: the next input batch or keyframe request from the sink. A keyframe request is
    /// never lost, even when input fills the queue.
    pub fn next_feedback(&self, timeout: Duration) -> Result<Feedback, RecvError> {
        let Inner::Host {
            feedback, keyframe, ..
        } = &self.inner
        else {
            return Err(RecvError::Closed);
        };
        if keyframe.swap(false, Ordering::Relaxed) {
            return Ok(Feedback::KeyframeRequest);
        }
        let next = recv(feedback, timeout)?;
        if next == Feedback::KeyframeRequest {
            keyframe.store(false, Ordering::Relaxed);
        }
        Ok(next)
    }

    /// Sink: the next frame to decode.
    pub fn next_frame(&self, timeout: Duration) -> Result<VideoFrame, RecvError> {
        let Inner::Sink { frames, .. } = &self.inner else {
            return Err(RecvError::Closed);
        };
        recv(frames, timeout)
    }

    /// Sink: sends input to the host. Batches beyond the limit are split.
    pub fn send_input(&self, events: Vec<InputEvent>) -> Result<(), SendError> {
        let Inner::Sink { out, .. } = &self.inner else {
            return Err(SendError::Closed);
        };
        for chunk in events.chunks(MAX_INPUT_BATCH) {
            send_out(out, SinkOut::Input(chunk.to_vec()))?;
        }
        Ok(())
    }

    /// Sink: asks the host for a keyframe (after a decoder error or a dropped frame).
    pub fn request_keyframe(&self) -> Result<(), SendError> {
        let Inner::Sink { out, .. } = &self.inner else {
            return Err(SendError::Closed);
        };
        send_out(out, SinkOut::KeyframeRequest)
    }
}

fn send_out(out: &async_mpsc::Sender<SinkOut>, message: SinkOut) -> Result<(), SendError> {
    out.try_send(message).map_err(|error| match error {
        async_mpsc::error::TrySendError::Full(_) => SendError::Full,
        async_mpsc::error::TrySendError::Closed(_) => SendError::Closed,
    })
}

fn recv<T>(rx: &Mutex<mpsc::Receiver<T>>, timeout: Duration) -> Result<T, RecvError> {
    rx.lock()
        .unwrap()
        .recv_timeout(timeout)
        .map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => RecvError::Timeout,
            mpsc::RecvTimeoutError::Disconnected => RecvError::Closed,
        })
}

/// The network side of a display channel, run by the core once the stream is open.
pub(crate) enum Pump {
    Host {
        frames: async_mpsc::Receiver<(VideoFrame, Instant)>,
        feedback: mpsc::SyncSender<Feedback>,
        dropping: Arc<AtomicBool>,
        keyframe: Arc<AtomicBool>,
        /// Set when a frame was dropped or the stream changed: send nothing until a keyframe.
        waiting: bool,
    },
    Sink {
        frames: mpsc::SyncSender<VideoFrame>,
        out: async_mpsc::Receiver<SinkOut>,
        monitor: Arc<DelayMonitor>,
    },
}

/// A new stream (and its connection) for a running session; see `Pump::drive`.
pub(crate) type Stream = (quinn::Connection, quinn::SendStream, quinn::RecvStream);
pub(crate) type StreamSwitch = async_mpsc::Sender<Stream>;
/// How long a session whose connection was lost waits for the stream on the other one.
const SWITCH_GRACE: Duration = Duration::from_secs(3);

pub(crate) fn channel(session_id: String, role: DisplayRole) -> (DisplayChannel, Pump) {
    match role {
        DisplayRole::Host => {
            let (frames_tx, frames_rx) = async_mpsc::channel(HOST_QUEUE);
            let (feedback_tx, feedback_rx) = mpsc::sync_channel(FEEDBACK_QUEUE);
            let dropping = Arc::new(AtomicBool::new(false));
            let keyframe = Arc::new(AtomicBool::new(false));
            (
                DisplayChannel {
                    session_id,
                    inner: Inner::Host {
                        frames: frames_tx,
                        feedback: Mutex::new(feedback_rx),
                        dropping: dropping.clone(),
                        keyframe: keyframe.clone(),
                    },
                },
                Pump::Host {
                    frames: frames_rx,
                    feedback: feedback_tx,
                    dropping,
                    keyframe,
                    waiting: false,
                },
            )
        }
        DisplayRole::Sink => {
            let (frames_tx, frames_rx) = mpsc::sync_channel(SINK_QUEUE);
            let (out_tx, out_rx) = async_mpsc::channel(FEEDBACK_QUEUE);
            (
                DisplayChannel {
                    session_id,
                    inner: Inner::Sink {
                        frames: Mutex::new(frames_rx),
                        out: out_tx,
                    },
                },
                Pump::Sink {
                    frames: frames_tx,
                    out: out_rx,
                    monitor: Arc::default(),
                },
            )
        }
    }
}

impl Pump {
    /// Sink: arrival delays of this session's frames.
    pub(crate) fn monitor(&self) -> Option<Arc<DelayMonitor>> {
        match self {
            Pump::Sink { monitor, .. } => Some(monitor.clone()),
            Pump::Host { .. } => None,
        }
    }

    /// Runs the session on `stream`, moving to each stream that arrives on `next` (the
    /// connection changed) without ending the session. If the connection is lost, waits a
    /// moment for the stream on the other connection. Returns why the session ended.
    pub(crate) async fn drive(
        mut self,
        stream: Stream,
        mut next: async_mpsc::Receiver<Stream>,
    ) -> Result<&'static str> {
        let (mut connection, mut send, mut recv) = stream;
        loop {
            let switched = tokio::select! {
                result = self.run(&mut send, &mut recv) => {
                    // The connection went, or the peer dropped this stream because it already
                    // moved (its reset can overtake the new stream): wait for the new one.
                    // Malformed data still ends the session at once.
                    let moved = result.as_ref().is_err_and(|error| {
                        connection.close_reason().is_some() || is_stream_error(error)
                    });
                    if !moved {
                        return result;
                    }
                    match tokio::time::timeout(SWITCH_GRACE, next.recv()).await {
                        Ok(Some(stream)) => stream,
                        _ => return result,
                    }
                }
                Some(stream) = next.recv() => stream,
            };
            let _ = send.reset(0u32.into());
            let _ = recv.stop(0u32.into());
            (connection, send, recv) = switched;
            let _ = send.set_priority(0);
            if let Pump::Host {
                waiting,
                keyframe,
                feedback,
                ..
            } = &mut self
            {
                // The sink decodes the new stream from a keyframe.
                *waiting = true;
                keyframe.store(true, Ordering::Relaxed);
                let _ = feedback.try_send(Feedback::KeyframeRequest);
            }
        }
    }

    /// Moves data until either side ends. Returns why the session ended.
    async fn run(
        &mut self,
        send: &mut quinn::SendStream,
        recv: &mut quinn::RecvStream,
    ) -> Result<&'static str> {
        match self {
            Pump::Host {
                frames,
                feedback,
                dropping,
                keyframe,
                waiting,
            } => {
                // Owes the application a keyframe request; the queued message only wakes it.
                let want_keyframe = || {
                    keyframe.store(true, Ordering::Relaxed);
                    let _ = feedback.try_send(Feedback::KeyframeRequest);
                };
                let writer = async {
                    while let Some((frame, queued)) = frames.recv().await {
                        if *waiting && !frame.keyframe {
                            continue;
                        }
                        if queued.elapsed() > MAX_FRAME_AGE && !frame.keyframe {
                            *waiting = true;
                            want_keyframe();
                            continue;
                        }
                        *waiting = false;
                        let message = DisplayBody::Frame(proto::DisplayFrame {
                            pts_us: frame.pts_us,
                            keyframe: frame.keyframe,
                            data: frame.data,
                        });
                        write_display(send, message).await?;
                    }
                    // The application dropped its channel.
                    let _ = send.finish();
                    Ok::<_, anyhow::Error>("stopped")
                };
                let reader = async {
                    let mut window = Instant::now();
                    let mut count = 0u32;
                    loop {
                        let Some(message) = read_display(recv).await? else {
                            return Ok("peer stopped");
                        };
                        match message {
                            DisplayBody::Input(input) => {
                                ensure!(
                                    input.events.len() <= MAX_INPUT_BATCH,
                                    "input batch too large"
                                );
                                let events = input
                                    .events
                                    .iter()
                                    .map(InputEvent::from_proto)
                                    .collect::<Result<Vec<_>>>()?;
                                if window.elapsed() >= Duration::from_secs(1) {
                                    window = Instant::now();
                                    count = 0;
                                }
                                count += events.len() as u32;
                                if count > MAX_INPUT_RATE || events.is_empty() {
                                    continue;
                                }
                                if feedback.try_send(Feedback::Input(events)).is_err() {
                                    tracing::debug!("display input dropped: application busy");
                                }
                            }
                            DisplayBody::KeyframeRequest(_) => {
                                dropping.store(true, Ordering::Relaxed);
                                want_keyframe();
                            }
                            _ => bail!("unexpected display message from sink"),
                        }
                    }
                };
                tokio::select! { result = writer => result, result = reader => result }
            }
            Pump::Sink {
                frames,
                out,
                monitor,
            } => {
                let keyframe = Notify::new();
                let reader = async {
                    let mut waiting = false;
                    loop {
                        let Some(message) = read_display(recv).await? else {
                            return Ok("peer stopped");
                        };
                        let DisplayBody::Frame(frame) = message else {
                            bail!("unexpected display message from host");
                        };
                        ensure!(!frame.data.is_empty(), "empty video frame");
                        monitor.record(frame.pts_us);
                        if waiting && !frame.keyframe {
                            continue;
                        }
                        let frame = VideoFrame {
                            pts_us: frame.pts_us,
                            keyframe: frame.keyframe,
                            data: frame.data,
                        };
                        match frames.try_send(frame) {
                            Ok(()) => waiting = false,
                            Err(mpsc::TrySendError::Full(_)) => {
                                // The decoder fell behind; catch up from the next keyframe.
                                waiting = true;
                                keyframe.notify_one();
                            }
                            Err(mpsc::TrySendError::Disconnected(_)) => return Ok("stopped"),
                        }
                    }
                };
                let writer = async {
                    loop {
                        let message = tokio::select! {
                            message = out.recv() => match message {
                                Some(SinkOut::Input(events)) => DisplayBody::Input(proto::DisplayInput {
                                    events: events.into_iter().map(InputEvent::to_proto).collect(),
                                }),
                                Some(SinkOut::KeyframeRequest) => DisplayBody::KeyframeRequest(proto::DisplayKeyframeRequest {}),
                                None => break,
                            },
                            _ = keyframe.notified() => DisplayBody::KeyframeRequest(proto::DisplayKeyframeRequest {}),
                        };
                        write_display(send, message).await?;
                    }
                    let _ = send.finish();
                    Ok::<_, anyhow::Error>("stopped")
                };
                tokio::select! { result = writer => result, result = reader => result }
            }
        }
    }
}

pub(crate) async fn write_display(stream: &mut quinn::SendStream, body: DisplayBody) -> Result<()> {
    let bytes = proto::DisplayMessage { body: Some(body) }.encode_to_vec();
    ensure!(
        bytes.len() <= proto::MAX_DISPLAY_FRAME_BYTES,
        "display frame too large"
    );
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await?;
    Ok(())
}

/// Whether a stream error came from the stream itself (reset, stopped, lost connection,
/// finished mid-frame) rather than from malformed data.
pub(crate) fn is_stream_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>().is_some()
        || error.downcast_ref::<quinn::WriteError>().is_some()
        || error.downcast_ref::<quinn::ReadError>().is_some()
        || error.downcast_ref::<quinn::ReadExactError>().is_some()
}

/// Reads one display message; `None` when the peer finished the stream cleanly.
pub(crate) async fn read_display(stream: &mut quinn::RecvStream) -> Result<Option<DisplayBody>> {
    let length = match stream.read_u32().await {
        Ok(length) => length as usize,
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        length > 0 && length <= proto::MAX_DISPLAY_FRAME_BYTES,
        "invalid display frame length"
    );
    let mut bytes = vec![0u8; length];
    stream.read_exact(&mut bytes).await?;
    let message = proto::DisplayMessage::decode(bytes.as_slice())?;
    Ok(Some(message.body.context("empty display message")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excess_delay_is_the_recent_p90_over_the_best_delay() {
        let now = Instant::now();
        let at = |seconds_ago: u64| now - Duration::from_secs(seconds_ago);
        // An old fast stretch sets the floor; the last seconds arrive 50 ms later.
        let mut samples: Vec<(Instant, i64)> = (10..20).map(|s| (at(s), 5_000)).collect();
        samples.extend((0..5).map(|s| (at(s), 55_000)));
        assert_eq!(excess_ms(samples.iter().copied(), now), Some(50));
        // Too few recent frames to judge (e.g. a static desktop between keepalives).
        assert_eq!(excess_ms(samples[..12].iter().copied(), now), None);
        // A steady path has no excess, whatever the clock offset.
        let steady: Vec<_> = (0..10).map(|s| (at(s), -3_000_000)).collect();
        assert_eq!(excess_ms(steady.into_iter(), now), Some(0));
    }

    #[test]
    fn bitrate_scales_with_resolution_within_limits() {
        assert_eq!(bitrate_kbps(1920, 1080, 60), 8709);
        assert_eq!(bitrate_kbps(640, 480, 30), 4_000);
        assert_eq!(bitrate_kbps(7680, 4320, 60), 40_000);
    }

    fn request(width: u32, height: u32, max: (u32, u32), refresh: u32) -> DisplayRequestParams {
        DisplayRequestParams {
            width,
            height,
            density_dpi: 320,
            refresh_hz: refresh,
            max_width: max.0,
            max_height: max.1,
            max_refresh_hz: 0,
        }
    }

    #[test]
    fn fit_keeps_size_within_limits_and_caps_refresh() {
        assert_eq!(request(2560, 1600, (0, 0), 120).fit(), (2560, 1600, 60));
        assert_eq!(
            request(2560, 1600, (1920, 1080), 60).fit(),
            (1728, 1080, 60)
        );
        // Portrait screens use the decoder's rotated limits.
        assert_eq!(
            request(1600, 2560, (1920, 1080), 60).fit(),
            (1080, 1728, 60)
        );
        assert_eq!(request(1001, 701, (0, 0), 30).fit(), (1000, 700, 30));
        let mut limited = request(1920, 1200, (0, 0), 90);
        limited.max_refresh_hz = 30;
        assert_eq!(limited.fit(), (1920, 1200, 30));
    }

    #[test]
    fn network_input_is_validated() {
        let good = proto::InputEvent {
            kind: proto::InputKind::TouchDown as i32,
            pointer_id: 1,
            x: 0.5,
            y: 1.0,
            ..Default::default()
        };
        assert_eq!(
            InputEvent::from_proto(&good).unwrap().kind,
            InputKind::TouchDown
        );
        for bad in [
            proto::InputEvent { x: 1.01, ..good },
            proto::InputEvent {
                y: f32::NAN,
                ..good
            },
            proto::InputEvent { x: -0.0001, ..good },
            proto::InputEvent { kind: 0, ..good },
            proto::InputEvent { kind: 99, ..good },
            proto::InputEvent {
                pointer_id: 16,
                ..good
            },
            proto::InputEvent {
                scroll_y: f32::INFINITY,
                ..good
            },
        ] {
            assert!(InputEvent::from_proto(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn host_channel_drops_until_keyframe_after_backpressure() {
        let (channel, _pump) = channel("s".into(), DisplayRole::Host);
        let frame = |keyframe| VideoFrame {
            pts_us: 0,
            keyframe,
            data: vec![1],
        };
        assert_eq!(channel.send_frame(frame(true)), Ok(()));
        assert_eq!(channel.send_frame(frame(false)), Ok(()));
        assert_eq!(channel.send_frame(frame(false)), Err(SendError::Full));
        // Queue still full, but even after it drains a delta frame must not be sent.
        assert_eq!(channel.send_frame(frame(false)), Err(SendError::Full));
        assert!(channel.next_frame(Duration::ZERO).is_err());
    }
}
