// SPDX-License-Identifier: GPL-3.0-or-later
//! Extra streams: every bidirectional stream after the control stream belongs to one service,
//! named by its first message (a `DisplayMessage`). `ExtraStream::open` is the dispatch table
//! and `Actor::extra_stream` hands each kind to its service. A new kind of stream is a new
//! variant, one line in each of the two.
use super::*;

/// How long the peer has to send an extra stream's first message.
const FIRST_MESSAGE_TIMEOUT: Duration = Duration::from_secs(5);
/// Extra streams a peer may abandon before their first message within
/// `ABANDONED_STREAM_WINDOW` (a request replaced mid-setup); more is misbehaviour.
const MAX_ABANDONED_STREAMS: usize = 8;
const ABANDONED_STREAM_WINDOW: Duration = Duration::from_secs(60);

/// An extra stream, by what its first message asks for.
pub(super) enum ExtraStream {
    /// The host opens (or moves) a second screen's video stream (docs/second-screen.md).
    Display(proto::DisplayOpen),
    /// The peer asks this device to send for a path measurement (docs/link-selection.md).
    Probe(proto::ProbeRequest),
    /// The peer opens a data sync channel (docs/protocol.md).
    Sync(proto::SyncOpen),
}

impl ExtraStream {
    /// The dispatch table: the first messages that open a stream. Any other first message is a
    /// protocol violation and closes the connection.
    fn open(first: proto::display_message::Body) -> Option<Self> {
        match first {
            proto::display_message::Body::Open(open) => Some(Self::Display(open)),
            proto::display_message::Body::ProbeRequest(request) => Some(Self::Probe(request)),
            proto::display_message::Body::SyncOpen(open) => Some(Self::Sync(open)),
            _ => None,
        }
    }
}

/// Accepts the peer's extra streams on one connection of a session and passes each to the
/// actor. Returns an error, which ends the connection, when the peer breaks the protocol.
pub(super) async fn accept_streams(
    connection: &quinn::Connection,
    id: &str,
    serial: uuid::Uuid,
    tx: &async_mpsc::Sender<NetworkEvent>,
) -> Result<()> {
    let mut abandoned: VecDeque<Instant> = VecDeque::new();
    loop {
        let (mut send, mut recv) = connection.accept_bi().await?;
        let first =
            tokio::time::timeout(FIRST_MESSAGE_TIMEOUT, display::read_display(&mut recv)).await;
        let stream = match first {
            Ok(Ok(Some(first))) => match ExtraStream::open(first) {
                Some(stream) => stream,
                // A malformed stream is a protocol violation; see docs/second-screen.md.
                None => bail!("extra stream starts with an unexpected message"),
            },
            Ok(Err(error)) if !display::is_stream_error(&error) => return Err(error),
            // Finished, reset or stalled before its first message: the peer abandoned this
            // stream (e.g. its request was replaced). Drop only the stream; the control
            // stream and clipboard stay up.
            Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {
                let _ = send.reset(0u32.into());
                let _ = recv.stop(0u32.into());
                abandoned.retain(|at| at.elapsed() < ABANDONED_STREAM_WINDOW);
                abandoned.push_back(Instant::now());
                ensure!(
                    abandoned.len() <= MAX_ABANDONED_STREAMS,
                    "too many abandoned extra streams"
                );
                tracing::debug!("extra stream abandoned before its first message");
                continue;
            }
        };
        tx.send(NetworkEvent::Stream {
            id: id.to_owned(),
            serial,
            stream,
            send,
            recv,
        })
        .await?;
    }
}

impl Actor {
    /// Hands an extra stream the peer opened to its service.
    pub(super) fn extra_stream(
        &mut self,
        id: String,
        serial: uuid::Uuid,
        stream: ExtraStream,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    ) -> Result<()> {
        match stream {
            ExtraStream::Display(open) => self.display_stream(id, serial, open, send, recv),
            ExtraStream::Sync(open) => self.sync_stream(id, serial, open, send, recv),
            ExtraStream::Probe(request) => {
                self.serve_probe(id, serial, request, send, recv);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            data_sync: false,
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
            // The same once the victim has read the length and waits for the body.
            for reset in [true, false] {
                let (mut video, _) = connection.open_bi().await.unwrap();
                video.write_u32(40).await.unwrap();
                tokio::time::sleep(Duration::from_millis(300)).await;
                if reset {
                    let _ = video.reset(0u32.into());
                } else {
                    let _ = video.finish();
                }
            }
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
}
