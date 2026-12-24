// SPDX-License-Identifier: GPL-3.0-or-later
//! A data sync channel as one end of a Unix socket pair, for an application in another process.
//! Two threads move the bytes, one per direction; the directions end independently. An application
//! that closes its end looks like one that only finished writing until `poll` reports a hangup.
use crate::sync::{SyncChannel, SyncError};
use std::{
    io::{self, Read},
    net::Shutdown,
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const CHUNK_BYTES: usize = 64 * 1024;
/// How often a waiting thread looks whether the other direction or the channel is over.
const TICK: Duration = Duration::from_millis(500);
const STACK_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy)]
struct Limits {
    /// How long the application may leave its socket full before the channel is given up.
    stalled: Duration,
    /// How long the peer may take nothing of what an application left behind when it closed. After
    /// the peer finished, the application may also only have finished writing: a hangup does not
    /// tell. The peer's buffers free up in steps of 64 KiB, so less than that counts
    /// as nothing.
    linger: Duration,
    /// How long delivering that may take in all.
    linger_total: Duration,
}
const LIMITS: Limits = Limits {
    stalled: Duration::from_secs(300),
    linger: Duration::from_secs(30),
    // The channel adds as much for what it holds itself.
    linger_total: Duration::from_secs(150),
};

struct Ended(Option<Box<dyn FnOnce() + Send + Sync>>);
impl Drop for Ended {
    fn drop(&mut self) {
        if let Some(ended) = self.0.take() {
            ended();
        }
    }
}

/// Shared by the two threads; the last one to finish drops it. The fields drop in this order.
struct Bridge {
    socket: UnixStream,
    channel: SyncChannel,
    /// Nothing more goes to the application.
    to_app_over: AtomicBool,
    /// The application closed its end.
    app_gone: AtomicBool,
    /// When a hangup was first seen while bytes waited for the peer.
    hung_up_at: Mutex<Option<Instant>>,
    limits: Limits,
    _ended: Ended,
}

impl SyncChannel {
    /// Connects the channel to one end of a new Unix socket pair and returns the other end, which
    /// the application may pass to another process.
    ///
    /// Shutting that end down for writing finishes this direction, and the peer finishing shows as
    /// the end of the stream. Closing it ends the channel after what was written, or once the peer
    /// has taken none of that for 30 s; at the latest after 5 minutes. The
    /// same goes for an application that only finished writing, once the peer has finished too. When the channel ends any other way the socket closes, which
    /// also reads as an end of the stream. An application that reads nothing for 5 minutes while
    /// bytes wait for it loses the channel.
    ///
    /// `ended` runs once this side of the socket is closed and the channel released, also when
    /// this function fails.
    pub fn into_socket(
        self,
        ended: impl FnOnce() + Send + Sync + 'static,
    ) -> io::Result<UnixStream> {
        self.into_socket_with(ended, LIMITS)
    }
    fn into_socket_with(
        self,
        ended: impl FnOnce() + Send + Sync + 'static,
        limits: Limits,
    ) -> io::Result<UnixStream> {
        let ended = Ended(Some(Box::new(ended)));
        let (socket, application) = UnixStream::pair()?;
        socket.set_write_timeout(Some(TICK))?;
        let bridge = Arc::new(Bridge {
            socket,
            channel: self,
            to_app_over: AtomicBool::new(false),
            app_gone: AtomicBool::new(false),
            hung_up_at: Mutex::default(),
            limits,
            _ended: ended,
        });
        for (name, run) in [
            ("sync-to-peer", Bridge::to_peer as fn(&Bridge)),
            ("sync-to-app", Bridge::to_app),
        ] {
            let shared = bridge.clone();
            // If the second one cannot start, dropping `application` ends the first.
            thread::Builder::new()
                .name(name.into())
                .stack_size(STACK_BYTES)
                .spawn(move || run(&shared))
                .inspect_err(|_| bridge.to_app_over.store(true, Ordering::Release))?;
        }
        Ok(application)
    }
}

impl Bridge {
    fn to_peer(&self) {
        self.send_to_peer();
        self.channel.finish();
        // The application may still be reading, or be gone without another byte from the peer.
        while !self.to_app_over.load(Ordering::Acquire) {
            if self.hung_up(TICK) {
                self.app_gone.store(true, Ordering::Release);
                return;
            }
        }
    }
    /// Until the application finishes writing or the peer stops listening.
    fn send_to_peer(&self) {
        let mut buf = vec![0u8; CHUNK_BYTES];
        loop {
            if self.poll(libc::POLLIN, TICK) == 0 {
                // An empty write only tells whether the channel still takes bytes.
                if let Err(SyncError::Closed(_)) = self.channel.write(&[], Duration::ZERO) {
                    break;
                }
                continue;
            }
            let count = match (&self.socket).read(&mut buf) {
                Ok(0) => return,
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                // Closed with bytes it never read.
                Err(_) => return,
            };
            if !self.write_to_peer(&buf[..count]) {
                break;
            }
        }
        // Makes the application's writes fail; what the peer still sends goes on to it.
        let _ = self.socket.shutdown(Shutdown::Read);
        // Closing a socket with unread bytes would give the application an error, not an end.
        while matches!((&self.socket).read(&mut buf), Ok(1..)) {}
    }
    /// False once the channel takes no more.
    fn write_to_peer(&self, mut data: &[u8]) -> bool {
        // Since when the application is gone and the peer has taken nothing.
        let mut left_behind = None;
        while !data.is_empty() {
            match self.channel.write(data, TICK) {
                Ok(count) => {
                    data = &data[count..];
                    left_behind = None;
                }
                Err(SyncError::Timeout) => {
                    left_behind.get_or_insert_with(Instant::now);
                }
                Err(SyncError::Closed(_)) => return false,
            }
            if data.is_empty() {
                break;
            }
            if !self.hung_up(Duration::ZERO) {
                left_behind = None;
                continue;
            }
            let first = *self
                .hung_up_at
                .lock()
                .unwrap()
                .get_or_insert_with(Instant::now);
            if first.elapsed() >= self.limits.linger_total
                || left_behind.is_some_and(|since| since.elapsed() >= self.limits.linger)
            {
                // Not `finish`: the peer must not take what it got for everything.
                self.channel.abort();
                return false;
            }
        }
        true
    }
    fn to_app(&self) {
        let end = self.send_to_app();
        let _ = self.socket.shutdown(end);
        self.to_app_over.store(true, Ordering::Release);
    }
    /// Until the peer finishes, the channel closes or the application is gone; returns which
    /// directions of the socket are over.
    fn send_to_app(&self) -> Shutdown {
        let mut buf = vec![0u8; CHUNK_BYTES];
        let mut reading = true;
        while !self.app_gone.load(Ordering::Acquire) {
            match self.channel.read(&mut buf, TICK) {
                Ok(0) => return Shutdown::Write,
                // An application that only stopped reading may still be writing.
                Ok(count) if reading => match self.write_to_app(&buf[..count]) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                        // Not `finish`: the application may have been in the middle of writing.
                        self.channel.abort();
                        return Shutdown::Both;
                    }
                    Err(error) if error.kind() == io::ErrorKind::ConnectionAborted => {
                        return Shutdown::Both;
                    }
                    Err(_) => reading = false,
                },
                Ok(_) | Err(SyncError::Timeout) => {}
                Err(SyncError::Closed(_)) => return Shutdown::Both,
            }
        }
        Shutdown::Both
    }
    fn write_to_app(&self, mut data: &[u8]) -> io::Result<()> {
        let mut progress = Instant::now();
        while !data.is_empty() {
            // SAFETY: `data` is valid for reads of its length, and the socket is open.
            let sent = unsafe {
                libc::send(
                    self.socket.as_raw_fd(),
                    data.as_ptr().cast(),
                    data.len(),
                    // Not every process ignores SIGPIPE.
                    libc::MSG_NOSIGNAL,
                )
            };
            if let Ok(sent) = usize::try_from(sent) {
                data = &data[sent..];
                progress = Instant::now();
                self.channel.delivering();
                continue;
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => {}
                // The rest will never come, so there is no point in waiting to deliver this.
                io::ErrorKind::WouldBlock if self.channel.cut_short() => {
                    return Err(io::ErrorKind::ConnectionAborted.into());
                }
                io::ErrorKind::WouldBlock if progress.elapsed() < self.limits.stalled => {}
                io::ErrorKind::WouldBlock => return Err(io::ErrorKind::TimedOut.into()),
                _ => return Err(error),
            }
        }
        Ok(())
    }

    /// Whether the application closed its end, or does within `timeout`.
    fn hung_up(&self, timeout: Duration) -> bool {
        self.poll(0, timeout) & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
    }
    /// Waits up to `timeout` for `events`, or for a hangup, which is always reported.
    fn poll(&self, events: libc::c_short, timeout: Duration) -> libc::c_short {
        let mut entry = libc::pollfd {
            fd: self.socket.as_raw_fd(),
            events,
            revents: 0,
        };
        // SAFETY: one valid entry, and the socket is open.
        let ready = unsafe { libc::poll(&mut entry, 1, timeout.as_millis() as libc::c_int) };
        if ready > 0 { entry.revents } else { 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{SyncClose, SyncControl, SyncPump, channel};
    use std::io::Write;

    const SHORT: Limits = Limits {
        stalled: Duration::from_secs(2),
        linger: Duration::from_secs(1),
        linger_total: Duration::from_secs(4),
    };

    /// A channel whose peer does only what the test does through the pump.
    struct Fixture {
        socket: UnixStream,
        pump: SyncPump,
        control: SyncControl,
        ended: Arc<AtomicBool>,
    }
    fn fixture(limits: Limits) -> Fixture {
        let (channel, pump, control) = channel("c".into(), "d".into());
        let ended = Arc::new(AtomicBool::new(false));
        let shared = ended.clone();
        let socket = channel
            .into_socket_with(move || shared.store(true, Ordering::SeqCst), limits)
            .unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Fixture {
            socket,
            pump,
            control,
            ended,
        }
    }
    impl Fixture {
        /// Writes until nothing more fits anywhere on the way to the peer.
        /// Returns how much it wrote.
        fn fill_to_peer(&mut self) -> usize {
            self.socket.set_write_timeout(Some(TICK)).unwrap();
            let mut written = 0;
            while let Ok(count) = self.socket.write(&[7; CHUNK_BYTES]) {
                written += count;
            }
            written
        }
        /// Sends as the peer until the application's socket is full and more is waiting.
        /// Returns how much it sent.
        fn fill_to_app(&self) -> usize {
            let mut sent = 0;
            loop {
                match self.pump.arrive(&[8; CHUNK_BYTES], TICK) {
                    0 => return sent,
                    count => sent += count,
                }
            }
        }
        fn ends_within(&self, limit: Duration) {
            let start = Instant::now();
            while !self.ended.load(Ordering::SeqCst) {
                assert!(start.elapsed() < limit, "the channel is still there");
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
    fn read_all(mut socket: &UnixStream) -> Vec<u8> {
        let mut all = Vec::new();
        socket.read_to_end(&mut all).unwrap();
        all
    }

    #[test]
    fn a_closed_socket_frees_the_channel_although_the_peer_does_not_read() {
        let mut f = fixture(SHORT);
        f.fill_to_peer();
        let Fixture {
            socket,
            pump,
            control: _control,
            ended,
        } = f;
        drop(socket);
        let start = Instant::now();
        while !ended.load(Ordering::SeqCst) {
            // A peer that keeps sending must not keep the channel.
            pump.arrive(b"more", Duration::ZERO);
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(pump.closed(), Some(SyncClose::Aborted));
    }

    #[test]
    fn an_application_that_finished_writing_keeps_a_slow_peer_after_that_finished_too() {
        let mut f = fixture(SHORT);
        let written = f.fill_to_peer();
        f.socket.shutdown(Shutdown::Write).unwrap();
        f.pump.finish_arriving();
        assert_eq!(read_all(&f.socket), b"");
        let start = Instant::now();
        let mut taken = 0;
        // Slow, for longer than the limit.
        for _ in 0..5 {
            thread::sleep(SHORT.linger / 2);
            taken += f.pump.depart();
        }
        assert_eq!(f.pump.closed(), None);
        while taken < written && start.elapsed() < Duration::from_secs(8) {
            taken += f.pump.depart();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(taken, written);
        assert_eq!(f.pump.closed(), None);
    }

    #[test]
    fn a_closed_socket_frees_the_channel_although_the_peer_is_slow() {
        let mut f = fixture(SHORT);
        f.fill_to_peer();
        drop(f.socket);
        let start = Instant::now();
        while f.pump.closed().is_none() {
            assert!(start.elapsed() < SHORT.linger_total * 2);
            // A little each time: a whole pipe at once would soon be all.
            f.pump.depart_some(1000);
            thread::sleep(SHORT.linger / 4);
        }
        assert_eq!(f.pump.closed(), Some(SyncClose::Aborted));
    }

    #[test]
    fn a_closed_channel_reads_as_an_end_although_bytes_were_not_taken() {
        let mut f = fixture(LIMITS);
        f.fill_to_peer();
        assert_eq!(f.pump.arrive(b"answer", TICK), 6);
        let mut answer = [0; 6];
        f.socket.read_exact(&mut answer).unwrap();
        assert_eq!(&answer, b"answer");
        f.control.cancel(SyncClose::Aborted);
        f.ends_within(Duration::from_secs(5));
        assert_eq!(read_all(&f.socket), b"");
    }

    #[test]
    fn a_closed_channel_does_not_wait_for_an_application_that_does_not_read() {
        let f = fixture(LIMITS);
        f.fill_to_app();
        f.control.cancel(SyncClose::Aborted);
        f.ends_within(Duration::from_secs(5));
        assert!(!read_all(&f.socket).is_empty());
    }

    #[test]
    fn what_a_finished_peer_sent_waits_for_a_slow_application() {
        let f = fixture(LIMITS);
        let sent = f.fill_to_app();
        f.pump.finish_arriving();
        // The pump ends once both directions did.
        f.socket.shutdown(Shutdown::Write).unwrap();
        drop(f.pump);
        thread::sleep(TICK * 3);
        assert!(!f.ended.load(Ordering::SeqCst));
        assert_eq!(read_all(&f.socket).len(), sent);
    }

    #[test]
    fn giving_up_on_an_application_does_not_look_like_a_finished_upload() {
        let mut f = fixture(SHORT);
        f.socket.write_all(b"the first half").unwrap();
        f.fill_to_app();
        f.ends_within(Duration::from_secs(8));
        assert_eq!(f.pump.closed(), Some(SyncClose::Aborted));
    }
}
