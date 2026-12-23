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
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const CHUNK_BYTES: usize = 64 * 1024;
/// How often a waiting thread looks whether the other direction or the channel is over.
const TICK: Duration = Duration::from_millis(500);
/// How long the application may leave its socket full before the channel is given up.
const STALLED: Duration = Duration::from_secs(300);
const STACK_BYTES: usize = 256 * 1024;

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
    _ended: Ended,
}

impl SyncChannel {
    /// Connects the channel to one end of a new Unix socket pair and returns the other end, which
    /// the application may pass to another process.
    ///
    /// Shutting that end down for writing finishes this direction, and the peer finishing shows as
    /// the end of the stream. Closing it ends the channel after what was written. When the channel
    /// ends any other way the socket closes, which also reads as an end of the stream.
    ///
    /// `ended` runs once this side of the socket is closed and the channel released, also when
    /// this function fails.
    pub fn into_socket(
        self,
        ended: impl FnOnce() + Send + Sync + 'static,
    ) -> io::Result<UnixStream> {
        let ended = Ended(Some(Box::new(ended)));
        let (socket, application) = UnixStream::pair()?;
        socket.set_write_timeout(Some(TICK))?;
        let bridge = Arc::new(Bridge {
            socket,
            channel: self,
            to_app_over: AtomicBool::new(false),
            app_gone: AtomicBool::new(false),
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
            if self.poll(0) & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                self.app_gone.store(true, Ordering::Release);
                return;
            }
        }
    }
    /// Until the application finishes writing or the peer stops listening.
    fn send_to_peer(&self) {
        let mut buf = vec![0u8; CHUNK_BYTES];
        loop {
            if self.poll(libc::POLLIN) == 0 {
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
            let mut data = &buf[..count];
            while !data.is_empty() {
                match self.channel.write(data, TICK) {
                    Ok(count) => data = &data[count..],
                    Err(SyncError::Timeout) => {}
                    Err(SyncError::Closed(_)) => {
                        let _ = self.socket.shutdown(Shutdown::Read);
                        return;
                    }
                }
            }
        }
        // Makes the application's writes fail; what the peer still sends goes on to it.
        let _ = self.socket.shutdown(Shutdown::Read);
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
                    Err(error) if error.kind() == io::ErrorKind::TimedOut => return Shutdown::Both,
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
                continue;
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock if progress.elapsed() < STALLED => {}
                io::ErrorKind::WouldBlock => return Err(io::ErrorKind::TimedOut.into()),
                _ => return Err(error),
            }
        }
        Ok(())
    }

    /// Waits up to `TICK` for `events`, or for a hangup, which is always reported.
    fn poll(&self, events: libc::c_short) -> libc::c_short {
        let mut entry = libc::pollfd {
            fd: self.socket.as_raw_fd(),
            events,
            revents: 0,
        };
        // SAFETY: one valid entry, and the socket is open.
        let ready = unsafe { libc::poll(&mut entry, 1, TICK.as_millis() as libc::c_int) };
        if ready > 0 { entry.revents } else { 0 }
    }
}
