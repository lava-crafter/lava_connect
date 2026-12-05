// SPDX-License-Identifier: GPL-3.0-or-later
//! Second screen: the display stream that carries video from a host (virtual display) to a sink
//! (the screen showing it), and input back. Session setup runs on the control stream in
//! `runtime.rs`; this module owns the second stream once it is open.
use anyhow::{Context, Result, bail, ensure};
use lava_protocol::{self as proto, Message, display_message::Body as DisplayBody};
use serde::{Deserialize, Serialize};
use std::{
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
    },
    Sink {
        frames: mpsc::SyncSender<VideoFrame>,
        out: async_mpsc::Receiver<SinkOut>,
    },
}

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
                },
            )
        }
    }
}

impl Pump {
    /// Moves data until either side ends. Returns why the session ended.
    pub(crate) async fn run(
        self,
        mut send: quinn::SendStream,
        mut recv: quinn::RecvStream,
    ) -> Result<&'static str> {
        match self {
            Pump::Host {
                mut frames,
                feedback,
                dropping,
                keyframe,
            } => {
                // Owes the application a keyframe request; the queued message only wakes it.
                let want_keyframe = || {
                    keyframe.store(true, Ordering::Relaxed);
                    let _ = feedback.try_send(Feedback::KeyframeRequest);
                };
                let writer = async {
                    // Set when the network side dropped a frame: wait for a keyframe.
                    let mut waiting = false;
                    while let Some((frame, queued)) = frames.recv().await {
                        if waiting && !frame.keyframe {
                            continue;
                        }
                        if queued.elapsed() > MAX_FRAME_AGE && !frame.keyframe {
                            waiting = true;
                            want_keyframe();
                            continue;
                        }
                        waiting = false;
                        let message = DisplayBody::Frame(proto::DisplayFrame {
                            pts_us: frame.pts_us,
                            keyframe: frame.keyframe,
                            data: frame.data,
                        });
                        write_display(&mut send, message).await?;
                    }
                    // The application dropped its channel.
                    let _ = send.finish();
                    Ok::<_, anyhow::Error>("stopped")
                };
                let reader = async {
                    let mut window = Instant::now();
                    let mut count = 0u32;
                    loop {
                        let Some(message) = read_display(&mut recv).await? else {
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
            Pump::Sink { frames, mut out } => {
                let keyframe = Notify::new();
                let reader = async {
                    let mut waiting = false;
                    loop {
                        let Some(message) = read_display(&mut recv).await? else {
                            return Ok("peer stopped");
                        };
                        let DisplayBody::Frame(frame) = message else {
                            bail!("unexpected display message from host");
                        };
                        ensure!(!frame.data.is_empty(), "empty video frame");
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
                        write_display(&mut send, message).await?;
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

/// Whether a `read_display` error came from the stream itself (reset, lost connection,
/// finished mid-frame) rather than from malformed data.
pub(crate) fn is_stream_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>().is_some()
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
