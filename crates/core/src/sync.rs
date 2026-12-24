// SPDX-License-Identifier: GPL-3.0-or-later
//! Data sync channels: an application's own bytes over one QUIC stream, with bounded buffers and
//! blocking calls. Unlike a display channel nothing is ever dropped: a full buffer makes the
//! writer wait, on this device and through QUIC flow control on the peer. Who may open one is
//! decided in `runtime/sync.rs`; the wire format is in docs/protocol.md.
use crate::display;
use anyhow::Result;
use lava_protocol as proto;
use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;

/// Bytes buffered per direction between the application and the QUIC stream.
const PIPE_BYTES: usize = 256 * 1024;
/// Most bytes moved between a pipe and the stream in one step.
const CHUNK_BYTES: usize = 64 * 1024;
/// Below the control stream (1) and video (0): sync only uses what those leave.
const PRIORITY: i32 = -1;

/// Why a channel ended before both directions finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncClose {
    /// Data sync with this device is not ready (`Device::data_sync_ready`).
    NotReady,
    /// One of the two sides does not allow data sync (any more).
    NotAllowed,
    /// Too many channels are open.
    Busy,
    /// The application on either side refused, dropped or aborted the channel.
    Aborted,
    /// Nothing moved for a long time, or the stream could not be opened in time.
    TimedOut,
    /// The connection is gone, or the core stopped.
    Disconnected,
}
impl SyncClose {
    /// The QUIC error code of a reset or stopped stream.
    fn code(self) -> u32 {
        match self {
            Self::Disconnected => 0,
            Self::NotReady | Self::NotAllowed => 1,
            Self::Busy => 2,
            Self::Aborted => 3,
            Self::TimedOut => 4,
        }
    }
    fn from_code(code: quinn::VarInt) -> Self {
        match code.into_inner() {
            1 => Self::NotAllowed,
            2 => Self::Busy,
            4 => Self::TimedOut,
            _ => Self::Aborted,
        }
    }
}
impl std::fmt::Display for SyncClose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotReady => "data sync is not ready with this device",
            Self::NotAllowed => "data sync is not allowed",
            Self::Busy => "too many data sync channels",
            Self::Aborted => "the data sync channel was aborted",
            Self::TimedOut => "the data sync channel timed out",
            Self::Disconnected => "disconnected",
        })
    }
}
impl std::error::Error for SyncClose {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncError {
    /// Nothing could be read or written within the timeout; the channel is still open.
    Timeout,
    Closed(SyncClose),
}
impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => f.write_str("timed out"),
            Self::Closed(reason) => reason.fmt(f),
        }
    }
}
impl std::error::Error for SyncError {}

/// One direction: a bounded byte queue with a blocking end (the application) and an async end
/// (the task that moves the stream). Each end has one user at a time.
struct Pipe {
    state: Mutex<PipeState>,
    /// Wakes the blocking end.
    changed: Condvar,
    /// Wakes the async end; keeps one permit, so a change before it waits is not missed.
    notify: Notify,
}
#[derive(Default)]
struct PipeState {
    data: VecDeque<u8>,
    /// No more bytes follow those in `data`.
    ended: bool,
    closed: Option<SyncClose>,
}
/// What the async end finds in a pipe it empties.
enum Taken {
    Data(Vec<u8>),
    Ended,
    Closed,
}
impl Pipe {
    fn new() -> Self {
        Self {
            state: Mutex::default(),
            changed: Condvar::new(),
            notify: Notify::new(),
        }
    }
    /// Changes the state and wakes both ends.
    fn update(&self, change: impl FnOnce(&mut PipeState)) {
        change(&mut self.state.lock().unwrap());
        self.changed.notify_all();
        self.notify.notify_one();
    }
    /// Does nothing once closed: what was discarded then would pass for all there was.
    fn end(&self) {
        self.update(|s| {
            if s.closed.is_none() {
                s.ended = true;
            }
        });
    }
    /// Closes the pipe; the first reason stays. `discard`: also forget the bytes in it.
    fn close(&self, reason: SyncClose, discard: bool) {
        self.update(|s| {
            s.closed.get_or_insert(reason);
            if discard && !s.data.is_empty() {
                s.data.clear();
                // The reader has not reached the end, and now never will.
                s.ended = false;
            }
        });
    }
    /// Blocks until `ready` returns something or `timeout` passes.
    fn wait<T>(
        &self,
        timeout: Duration,
        mut ready: impl FnMut(&mut PipeState) -> Option<Result<T, SyncClose>>,
    ) -> Result<T, SyncError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(result) = ready(&mut state) {
                drop(state);
                self.notify.notify_one();
                return result.map_err(SyncError::Closed);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(SyncError::Timeout);
            }
            state = self.changed.wait_timeout(state, left).unwrap().0;
        }
    }
    fn read(&self, buf: &mut [u8], timeout: Duration) -> Result<usize, SyncError> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.wait(timeout, |s| {
            if !s.data.is_empty() {
                let count = buf.len().min(s.data.len());
                for (to, from) in buf.iter_mut().zip(s.data.drain(..count)) {
                    *to = from;
                }
                Some(Ok(count))
            } else if s.ended {
                Some(Ok(0))
            } else {
                s.closed.map(Err)
            }
        })
    }
    fn write(&self, data: &[u8], timeout: Duration) -> Result<usize, SyncError> {
        self.wait(timeout, |s| {
            if let Some(reason) = s.closed {
                return Some(Err(reason));
            }
            if s.ended {
                return Some(Err(SyncClose::Aborted));
            }
            let count = data.len().min(PIPE_BYTES - s.data.len());
            if count == 0 && !data.is_empty() {
                return None;
            }
            s.data.extend(&data[..count]);
            Some(Ok(count))
        })
    }
    /// Async end: waits until `ready` returns something.
    async fn until<T>(&self, mut ready: impl FnMut(&mut PipeState) -> Option<T>) -> T {
        loop {
            // The guard must not live across the await.
            let found = ready(&mut self.state.lock().unwrap());
            if let Some(found) = found {
                self.changed.notify_all();
                return found;
            }
            self.notify.notified().await;
        }
    }
    /// The next bytes to send.
    async fn take(&self) -> Taken {
        self.until(|s| {
            if s.closed.is_some() {
                Some(Taken::Closed)
            } else if !s.data.is_empty() {
                let count = s.data.len().min(CHUNK_BYTES);
                Some(Taken::Data(s.data.drain(..count).collect()))
            } else {
                s.ended.then_some(Taken::Ended)
            }
        })
        .await
    }
    /// How many bytes fit, once any do; `None` once closed.
    async fn room(&self) -> Option<usize> {
        self.until(|s| match s.closed {
            Some(_) => Some(None),
            None => (s.data.len() < PIPE_BYTES).then(|| Some(PIPE_BYTES - s.data.len())),
        })
        .await
    }
    async fn closed(&self) {
        self.until(|s| s.closed.map(|_| ())).await
    }
}

/// What the application's end, the task moving the stream and the actor share.
struct Link {
    /// To the peer.
    outgoing: Pipe,
    /// From the peer.
    incoming: Pipe,
    cancelled: Mutex<Option<SyncClose>>,
    cancel: Notify,
    dropped: Notify,
    /// When bytes last moved, on the stream or between a pipe and the application.
    activity: Mutex<Instant>,
}
impl Link {
    fn touch(&self) {
        *self.activity.lock().unwrap() = Instant::now();
    }
    /// Ends both directions at once; the first reason stays.
    fn cancel(&self, reason: SyncClose) {
        self.cancelled.lock().unwrap().get_or_insert(reason);
        self.outgoing.close(reason, true);
        self.incoming.close(reason, true);
        self.cancel.notify_one();
    }
}

/// One end of a data sync channel. One thread may read while another writes. Dropping it
/// delivers what was written, then ends the channel; it gives up once the peer takes nothing for 30 s, or after
/// two and a half.
///
/// Written does not mean received: the peer may still refuse the channel (`SyncClose::Busy`) or
/// stop reading. And the end of the peer's bytes does not say that the peer was done: a peer that
/// gave up right after opening ends its direction the same way. The application's own protocol
/// must confirm what arrived.
pub struct SyncChannel {
    id: String,
    device_id: String,
    link: Arc<Link>,
    /// The channel's place in the limits: until it is dropped it may hold bytes nobody read.
    slot: Option<Arc<dyn Send + Sync>>,
}
impl SyncChannel {
    pub(crate) fn keep(&mut self, slot: Arc<dyn Send + Sync>) {
        self.slot = Some(slot);
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn device_id(&self) -> &str {
        &self.device_id
    }
    /// Reads what is there, waiting up to `timeout` for the first byte. `Ok(0)`: the peer finished
    /// its direction.
    pub fn read(&self, buf: &mut [u8], timeout: Duration) -> Result<usize, SyncError> {
        self.moved(self.link.incoming.read(buf, timeout))
    }
    /// Queues some of `data`, waiting up to `timeout` for room; returns how much was taken.
    pub fn write(&self, data: &[u8], timeout: Duration) -> Result<usize, SyncError> {
        self.moved(self.link.outgoing.write(data, timeout))
    }
    fn moved(&self, result: Result<usize, SyncError>) -> Result<usize, SyncError> {
        if matches!(result, Ok(1..)) {
            self.link.touch();
        }
        result
    }
    /// Bytes read from the channel moved on, to an application behind it.
    pub(crate) fn delivering(&self) {
        self.link.touch();
    }
    /// Ends this direction after the queued bytes; reading goes on.
    pub fn finish(&self) {
        self.link.outgoing.end();
    }
    /// Ends both directions at once and discards what is queued (refusal or error).
    pub fn abort(&self) {
        self.link.cancel(SyncClose::Aborted);
    }
    /// The channel closed before the end of the peer's bytes, so the rest of them never comes.
    pub(crate) fn cut_short(&self) -> bool {
        let state = self.link.incoming.state.lock().unwrap();
        state.closed.is_some() && !state.ended
    }
}
impl Drop for SyncChannel {
    fn drop(&mut self) {
        self.link.outgoing.end();
        self.link.incoming.close(SyncClose::Aborted, true);
        self.link.dropped.notify_one();
    }
}

/// The actor's hold on a channel.
pub(crate) struct SyncControl(Arc<Link>);
impl SyncControl {
    pub(crate) fn cancel(&self, reason: SyncClose) {
        self.0.cancel(reason);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SyncTimeouts {
    /// Opening the stream and sending `SyncOpen`.
    pub open: Duration,
    /// How long the peer may take to read `SyncOpen`; see `SyncPump::run`.
    pub settle: Duration,
    /// How long the peer may still take to read `SyncOpen` once the permission is gone.
    pub withdraw: Duration,
    /// How long the peer may take nothing of what was written, once the application dropped the
    /// channel.
    pub linger: Duration,
    /// How long that may go on in all, so that a slow peer does not keep the channel's place.
    pub linger_total: Duration,
    /// Nothing moving in either direction, here or on the stream; only collects channels someone forgot to close.
    pub idle: Duration,
}
impl Default for SyncTimeouts {
    fn default() -> Self {
        Self {
            open: Duration::from_secs(10),
            settle: Duration::from_secs(20),
            withdraw: Duration::from_secs(3),
            // A peer's buffers free up in steps of 64 KiB: one that reads less than that in 30 s
            // is given up too. Longer would keep the places of a peer whose application hangs.
            linger: Duration::from_secs(30),
            linger_total: Duration::from_secs(150),
            idle: Duration::from_secs(300),
        }
    }
}

/// Moves bytes between a channel and its QUIC stream. Whatever happens to it, also being dropped
/// unfinished when the core stops, the application's end learns that the channel is over.
pub(crate) struct SyncPump {
    link: Arc<Link>,
    timeouts: SyncTimeouts,
    /// A byte of the peer has arrived, or the end of its direction.
    heard: AtomicBool,
}
impl Drop for SyncPump {
    fn drop(&mut self) {
        // Bytes that did arrive, and an end that was reached, stay readable.
        self.link.outgoing.close(SyncClose::Disconnected, true);
        self.link.incoming.close(SyncClose::Disconnected, false);
    }
}

pub(crate) fn channel(id: String, device_id: String) -> (SyncChannel, SyncPump, SyncControl) {
    let link = Arc::new(Link {
        outgoing: Pipe::new(),
        incoming: Pipe::new(),
        cancelled: Mutex::default(),
        cancel: Notify::new(),
        dropped: Notify::new(),
        activity: Mutex::new(Instant::now()),
    });
    let pump = SyncPump {
        link: link.clone(),
        timeouts: SyncTimeouts::default(),
        heard: AtomicBool::new(false),
    };
    let control = SyncControl(link.clone());
    let channel = SyncChannel {
        id,
        device_id,
        link,
        slot: None,
    };
    (channel, pump, control)
}

/// What a peer does, for tests without a connection.
#[cfg(test)]
impl SyncPump {
    /// Bytes from the peer; returns how many fitted within `timeout`.
    pub(crate) fn arrive(&self, data: &[u8], timeout: Duration) -> usize {
        self.link.incoming.write(data, timeout).unwrap_or(0)
    }
    pub(crate) fn finish_arriving(&self) {
        self.link.incoming.end();
    }
    /// Takes what waits to be sent, as a stream with room does.
    pub(crate) fn depart(&self) -> usize {
        self.depart_some(usize::MAX)
    }
    pub(crate) fn depart_some(&self, limit: usize) -> usize {
        let mut count = 0;
        self.link.outgoing.update(|s| {
            count = s.data.len().min(limit);
            s.data.drain(..count);
        });
        count
    }
    pub(crate) fn closed(&self) -> Option<SyncClose> {
        self.link.outgoing.state.lock().unwrap().closed
    }
}

impl SyncPump {
    /// Opens the stream for `channel_id` on `connection` and moves it until it ends.
    pub(crate) async fn open(self, connection: quinn::Connection, channel_id: String) {
        // Not cut short when the application gives up meanwhile: a stream that ends before its
        // first message counts as abandoned, and the peer allows only a few of those.
        let opening = async {
            let (mut send, recv) = connection.open_bi().await?;
            let _ = send.set_priority(PRIORITY);
            let open = proto::SyncOpen { channel_id };
            display::write_display(&mut send, proto::display_message::Body::SyncOpen(open)).await?;
            anyhow::Ok((send, recv))
        };
        match tokio::time::timeout(self.timeouts.open, opening).await {
            Ok(Ok((send, recv))) => self.run(connection, send, recv, true).await,
            Ok(Err(error)) => tracing::debug!(%error, "data sync stream could not be opened"),
            Err(_) => self.link.cancel(SyncClose::TimedOut),
        }
    }
    /// Moves a stream the peer opened until it ends.
    pub(crate) async fn accept(
        self,
        connection: quinn::Connection,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    ) {
        let _ = send.set_priority(PRIORITY);
        self.run(connection, send, recv, false).await;
    }
    async fn run(
        self,
        connection: quinn::Connection,
        mut send: quinn::SendStream,
        mut recv: quinn::RecvStream,
        opener: bool,
    ) {
        self.touch();
        let started = Instant::now();
        tokio::select! {
            // The directions are independent: one that ends or fails leaves the other running, so
            // that a peer's last bytes are still read after it stopped listening.
            _ = async { tokio::join!(self.send_all(&mut send), self.receive_all(&mut recv)) } => {}
            _ = self.link.cancel.notified() => {}
            _ = connection.closed() => return,
            _ = self.idle() => self.link.cancel(SyncClose::TimedOut),
            _ = async {
                self.link.dropped.notified().await;
                self.touch();
                let limit = self.timeouts.linger_total;
                let _ = tokio::time::timeout(limit, self.still_for(self.timeouts.linger)).await;
            } => self.link.cancel(SyncClose::Aborted),
        }
        let cancelled = *self.link.cancelled.lock().unwrap();
        if let Some(reason) = cancelled {
            // A reset discards what the peer has not read yet, which may be the `SyncOpen` itself;
            // the peer would count the stream as abandoned. Until it has answered or had plenty of
            // time to read that message, end normally.
            let unread =
                !self.heard.load(Ordering::Relaxed) && started.elapsed() < self.timeouts.settle;
            if opener && unread {
                let _ = recv.stop(reason.code().into());
                if reason != SyncClose::NotAllowed {
                    let _ = send.finish();
                    return;
                }
                // The user can take the permission back in the middle of a transfer, so that must
                // not look like its end: a reset it is, only a little later. A peer that has read
                // the message may stop this direction before that.
                tokio::select! {
                    _ = send.stopped() => {}
                    _ = connection.closed() => return,
                    _ = tokio::time::sleep(self.timeouts.withdraw) => {}
                }
                let _ = send.reset(reason.code().into());
            } else {
                let _ = send.reset(reason.code().into());
                let _ = recv.stop(reason.code().into());
            }
        }
    }
    fn touch(&self) {
        self.link.touch();
    }
    async fn idle(&self) {
        self.still_for(self.timeouts.idle).await;
    }
    /// Until nothing has moved for `limit`.
    async fn still_for(&self, limit: Duration) {
        loop {
            let deadline = *self.link.activity.lock().unwrap() + limit;
            if deadline <= Instant::now() {
                return;
            }
            tokio::time::sleep_until(deadline.into()).await;
        }
    }
    async fn send_all(&self, send: &mut quinn::SendStream) {
        let pipe = &self.link.outgoing;
        let stopped = send.stopped();
        tokio::pin!(stopped);
        loop {
            let taken = tokio::select! {
                taken = pipe.take() => taken,
                // Also noticed while there is nothing to send.
                result = &mut stopped => {
                    let reason = match result {
                        Ok(Some(code)) => SyncClose::from_code(code),
                        _ => SyncClose::Disconnected,
                    };
                    return pipe.close(reason, true);
                }
            };
            match taken {
                Taken::Data(data) => {
                    let mut rest = &data[..];
                    while !rest.is_empty() {
                        match send.write(rest).await {
                            Ok(count) => rest = &rest[count..],
                            Err(error) => {
                                let reason = match error {
                                    quinn::WriteError::Stopped(code) => SyncClose::from_code(code),
                                    _ => SyncClose::Disconnected,
                                };
                                return pipe.close(reason, true);
                            }
                        }
                        // Also a slow peer that takes only a part is still there.
                        self.touch();
                    }
                }
                Taken::Ended => {
                    let _ = send.finish();
                    return;
                }
                Taken::Closed => return,
            }
        }
    }
    async fn receive_all(&self, recv: &mut quinn::RecvStream) {
        let pipe = &self.link.incoming;
        let mut buf = vec![0u8; CHUNK_BYTES];
        loop {
            let Some(room) = pipe.room().await else {
                // The first stop counts, so it must carry the reason if there is one.
                let cancelled = *self.link.cancelled.lock().unwrap();
                let reason = cancelled.unwrap_or(SyncClose::Aborted);
                let _ = recv.stop(reason.code().into());
                return;
            };
            let limit = room.min(CHUNK_BYTES);
            let read = tokio::select! {
                read = recv.read(&mut buf[..limit]) => read,
                // The next `room` finds it closed.
                _ = pipe.closed() => continue,
            };
            match read {
                Ok(Some(count)) => {
                    self.heard.store(true, Ordering::Relaxed);
                    self.touch();
                    pipe.update(|s| {
                        if s.closed.is_none() {
                            s.data.extend(&buf[..count]);
                        }
                    });
                }
                Ok(None) => {
                    // It read `SyncOpen` if it ended its direction.
                    self.heard.store(true, Ordering::Relaxed);
                    return pipe.end();
                }
                Err(quinn::ReadError::Reset(code)) => {
                    return pipe.close(SyncClose::from_code(code), false);
                }
                Err(_) => return pipe.close(SyncClose::Disconnected, false),
            }
        }
    }
}

/// Refuses a stream the peer opened.
pub(crate) fn refuse(mut send: quinn::SendStream, mut recv: quinn::RecvStream, reason: SyncClose) {
    let _ = send.reset(reason.code().into());
    let _ = recv.stop(reason.code().into());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    const SOON: Duration = Duration::from_millis(50);
    const LONG: Duration = Duration::from_secs(10);

    #[test]
    fn a_full_pipe_makes_the_writer_wait_until_bytes_are_taken() {
        let pipe = Arc::new(Pipe::new());
        let data = vec![7u8; PIPE_BYTES + 10];
        assert_eq!(pipe.write(&data, SOON), Ok(PIPE_BYTES));
        assert_eq!(pipe.write(&data, SOON), Err(SyncError::Timeout));
        let writer = {
            let pipe = pipe.clone();
            thread::spawn(move || pipe.write(&[1, 2, 3], LONG))
        };
        thread::sleep(SOON);
        let mut buf = [0u8; 100];
        assert_eq!(pipe.read(&mut buf, SOON), Ok(100));
        assert_eq!(writer.join().unwrap(), Ok(3));
    }

    #[test]
    fn an_ended_pipe_is_read_to_its_end_and_takes_nothing_more() {
        let pipe = Pipe::new();
        pipe.write(b"last", SOON).unwrap();
        pipe.end();
        assert_eq!(
            pipe.write(b"more", SOON),
            Err(SyncError::Closed(SyncClose::Aborted))
        );
        let mut buf = [0u8; 10];
        assert_eq!(pipe.read(&mut buf, SOON), Ok(4));
        assert_eq!(pipe.read(&mut buf, SOON), Ok(0));
        // Losing the connection after the end changes nothing for the reader.
        pipe.close(SyncClose::Disconnected, false);
        assert_eq!(pipe.read(&mut buf, SOON), Ok(0));
    }

    #[test]
    fn closing_wakes_a_waiting_reader_and_writer_with_the_first_reason() {
        let pipe = Arc::new(Pipe::new());
        let reader = {
            let pipe = pipe.clone();
            thread::spawn(move || pipe.read(&mut [0u8; 1], LONG))
        };
        thread::sleep(SOON);
        pipe.close(SyncClose::NotAllowed, true);
        pipe.close(SyncClose::Disconnected, true);
        assert_eq!(
            reader.join().unwrap(),
            Err(SyncError::Closed(SyncClose::NotAllowed))
        );

        let pipe = Arc::new(Pipe::new());
        pipe.write(&vec![0; PIPE_BYTES], SOON).unwrap();
        let writer = {
            let pipe = pipe.clone();
            thread::spawn(move || pipe.write(&[1], LONG))
        };
        thread::sleep(SOON);
        pipe.close(SyncClose::Busy, true);
        assert_eq!(
            writer.join().unwrap(),
            Err(SyncError::Closed(SyncClose::Busy))
        );
    }

    #[test]
    fn discarding_unread_bytes_does_not_look_like_the_end_of_the_stream() {
        let pipe = Pipe::new();
        pipe.write(b"unread", SOON).unwrap();
        pipe.end();
        pipe.close(SyncClose::NotAllowed, true);
        let mut buf = [0u8; 10];
        assert_eq!(
            pipe.read(&mut buf, SOON),
            Err(SyncError::Closed(SyncClose::NotAllowed))
        );

        // An end the reader had reached stays one.
        let pipe = Pipe::new();
        pipe.end();
        pipe.close(SyncClose::NotAllowed, true);
        assert_eq!(pipe.read(&mut buf, SOON), Ok(0));
    }

    #[test]
    fn a_dropped_pump_disconnects_the_channel() {
        let (channel, pump, _control) = channel("c".into(), "d".into());
        drop(pump);
        let gone = SyncError::Closed(SyncClose::Disconnected);
        assert_eq!(channel.read(&mut [0u8; 1], LONG), Err(gone));
        assert_eq!(channel.write(&[1], LONG), Err(gone));
    }

    /// Two channel ends over a loopback QUIC stream, with short timeouts.
    fn over_quic(timeouts: SyncTimeouts, test: impl FnOnce(SyncChannel, SyncChannel)) {
        let dir = crate::test_directory();
        let identity =
            |name: &str| crate::identity::Identity::load(&dir.path().join(name), None).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (one, two, _keep) = runtime.block_on(async {
            let server = crate::security::endpoint(&identity("server"), 0).unwrap();
            let client = crate::security::endpoint(&identity("client"), 0).unwrap();
            let port = server.local_addr().unwrap().port();
            let connecting = client
                .connect(([127, 0, 0, 1], port).into(), "lava-connect.local")
                .unwrap();
            let (out, incoming) =
                tokio::join!(connecting, async { server.accept().await.unwrap().await });
            let (out, incoming) = (out.unwrap(), incoming.unwrap());
            let (one, mut pump, _) = channel("c".into(), "server".into());
            pump.timeouts = timeouts;
            tokio::spawn(pump.open(out.clone(), "c".into()));
            let (send, mut recv) = incoming.accept_bi().await.unwrap();
            display::read_display(&mut recv).await.unwrap().unwrap();
            let (two, mut pump, _) = channel("c".into(), "client".into());
            pump.timeouts = timeouts;
            tokio::spawn(pump.accept(incoming.clone(), send, recv));
            (one, two, (server, client, out, incoming))
        });
        test(one, two);
    }

    #[test]
    fn an_end_that_arrives_after_a_cancellation_does_not_hide_it() {
        let pipe = Pipe::new();
        assert_eq!(pipe.write(b"unread", SOON), Ok(6));
        pipe.close(SyncClose::NotAllowed, true);
        pipe.end();
        let end = pipe.read(&mut [0u8; 8], SOON);
        assert_eq!(end, Err(SyncError::Closed(SyncClose::NotAllowed)));
    }

    #[test]
    fn an_idle_channel_times_out_on_both_ends() {
        let timeouts = SyncTimeouts {
            idle: Duration::from_millis(300),
            ..Default::default()
        };
        over_quic(timeouts, |one, two| {
            for channel in [&one, &two] {
                let result = channel.read(&mut [0u8; 1], LONG);
                // The end that times out second may see the other's end of stream first.
                assert!(
                    matches!(result, Ok(0) | Err(SyncError::Closed(SyncClose::TimedOut))),
                    "{result:?}"
                );
            }
        });
    }

    #[test]
    fn a_slow_peer_gets_everything_from_a_dropped_channel() {
        let timeouts = SyncTimeouts {
            linger: Duration::from_millis(1200),
            ..Default::default()
        };
        over_quic(timeouts, |one, two| {
            let chunk = vec![0u8; CHUNK_BYTES];
            let mut sent = 0;
            while let Ok(count) = one.write(&chunk, Duration::from_millis(300)) {
                sent += count;
            }
            drop(one);
            let start = Instant::now();
            let mut buf = vec![0u8; CHUNK_BYTES / 2];
            let mut got = 0;
            loop {
                match two.read(&mut buf, LONG) {
                    Ok(0) => break,
                    Ok(count) => got += count,
                    Err(error) => panic!("{error} after {got} of {sent}"),
                }
                // Slow for longer than the limit; what the pipe held has left by then.
                if start.elapsed() < Duration::from_secs(4) {
                    thread::sleep(Duration::from_millis(300));
                }
            }
            assert_eq!(got, sent);
        });
    }

    #[test]
    fn a_dropped_channel_does_not_wait_for_a_slow_peer_without_end() {
        let timeouts = SyncTimeouts {
            settle: Duration::ZERO,
            linger_total: Duration::from_millis(500),
            ..Default::default()
        };
        over_quic(timeouts, |one, two| {
            let chunk = vec![0u8; CHUNK_BYTES];
            while one.write(&chunk, Duration::from_millis(300)).is_ok() {}
            drop(one);
            thread::sleep(Duration::from_secs(1));
            let mut buf = vec![0u8; CHUNK_BYTES];
            let end = loop {
                match two.read(&mut buf, LONG) {
                    Ok(count) => assert_ne!(count, 0, "cut short, not finished"),
                    Err(error) => break error,
                }
            };
            assert_eq!(end, SyncError::Closed(SyncClose::Aborted));
        });
    }

    #[test]
    fn a_slow_application_is_not_an_idle_channel() {
        let (channel, mut pump, _) = channel("c".into(), "d".into());
        pump.timeouts.idle = Duration::from_millis(400);
        assert_eq!(pump.arrive(&[0; 20], SOON), 20);
        let start = Instant::now();
        let reader = thread::spawn(move || {
            for _ in 0..20 {
                assert_eq!(channel.read(&mut [0u8; 1], SOON), Ok(1));
                thread::sleep(SOON);
            }
            channel
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async { pump.idle().await });
        assert!(start.elapsed() >= Duration::from_millis(1200));
        drop(reader.join().unwrap());
    }

    #[test]
    fn a_one_way_transfer_cut_short_does_not_look_complete() {
        let timeouts = SyncTimeouts {
            settle: Duration::from_millis(100),
            linger: Duration::from_millis(300),
            ..Default::default()
        };
        over_quic(timeouts, |one, two| {
            // The peer has said nothing back.
            let chunk = vec![0u8; CHUNK_BYTES];
            while one.write(&chunk, Duration::from_millis(300)).is_ok() {}
            drop(one);
            thread::sleep(Duration::from_millis(800));
            let mut buf = vec![0u8; CHUNK_BYTES];
            loop {
                match two.read(&mut buf, LONG) {
                    Ok(count) => assert_ne!(count, 0, "cut short, not finished"),
                    Err(error) => {
                        assert_eq!(error, SyncError::Closed(SyncClose::Aborted));
                        break;
                    }
                }
            }
        });
    }

    #[test]
    fn a_dropped_channel_gives_up_on_a_peer_that_does_not_read() {
        let timeouts = SyncTimeouts {
            linger: Duration::from_millis(300),
            ..Default::default()
        };
        over_quic(timeouts, |one, two| {
            // The peer has answered, so the end is a reset.
            two.write(&[1], LONG).unwrap();
            one.read(&mut [0u8; 1], LONG).unwrap();
            let chunk = vec![0u8; CHUNK_BYTES];
            while one.write(&chunk, Duration::from_millis(300)).is_ok() {}
            drop(one);
            thread::sleep(Duration::from_millis(800));
            let mut buf = vec![0u8; CHUNK_BYTES];
            let end = loop {
                match two.read(&mut buf, LONG) {
                    Ok(count) => assert_ne!(count, 0, "cut short, not finished"),
                    Err(error) => break error,
                }
            };
            assert_eq!(end, SyncError::Closed(SyncClose::Aborted));
        });
    }
}
