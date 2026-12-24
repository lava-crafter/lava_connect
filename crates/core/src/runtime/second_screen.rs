// SPDX-License-Identifier: GPL-3.0-or-later
//! Second-screen sessions: requests on the control stream, the video stream, moving it to
//! another connection and ending it. The stream itself is moved by `crate::display`. See
//! docs/second-screen.md.
use super::*;

/// A display request that is not answered (host) or whose stream does not arrive (sink) within
/// this time is abandoned. Creating a KWin virtual output can take several seconds.
pub(super) const DISPLAY_SETUP_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) type DisplayRegistry = Arc<Mutex<HashMap<String, DisplayChannel>>>;

pub(super) struct DisplayState {
    pub session_id: String,
    pub phase: DisplayPhase,
    pub started: Instant,
    /// The task moving the display stream; aborted when the state is dropped.
    pub _task: Option<AbortOnDrop>,
    /// Hands the running session a stream on another connection.
    pub switch: Option<display::StreamSwitch>,
    /// Host: what the session was opened with, to reopen it elsewhere.
    pub open: Option<proto::DisplayOpen>,
    /// Sink: arrival delays, to notice a path that no longer keeps up.
    pub monitor: Option<Arc<display::DelayMonitor>>,
    /// Rate the stream needs, with headroom.
    pub demand_kbps: u32,
}
#[derive(Clone, Copy, PartialEq)]
pub(super) enum DisplayPhase {
    /// Sink: request sent, waiting for the host to open the display stream.
    Requested,
    /// Host: waiting for the application to create the virtual display.
    Pending,
    Active,
}

impl Actor {
    /// Sink: asks the peer to host a second screen, choosing the path first when it can.
    pub(super) fn request_display(
        &mut self,
        device_id: String,
        params: DisplayRequestParams,
    ) -> Result<()> {
        ensure!(
            self.display_role == DISPLAY_SINK,
            "this device cannot show a second screen"
        );
        params.validate()?;
        let session = self
            .sessions
            .get(&device_id)
            .context("device is not connected")?;
        ensure!(
            self.display_allowed(&device_id, session),
            "second screen is not allowed with this device"
        );
        if self.display_owners.contains_key(&device_id) {
            self.end_display(&device_id, "replaced by a new request", true);
        }
        let session_id = uuid::Uuid::new_v4().to_string();
        self.display_owners
            .insert(device_id.clone(), session_id.clone());
        // Choose the path before the screen starts (docs/link-selection.md): moving
        // a running screen costs a keyframe.
        if self.selectable(&device_id) {
            let (width, height, refresh) = params.fit();
            let demand = display_demand(width, height, refresh);
            self.begin_selection(&device_id, demand, false, Some((session_id, params)));
        } else {
            self.send_display_request(&device_id, session_id, params);
        }
        Ok(())
    }
    /// The primary connection changed: the host reopens a running second screen on it.
    pub(super) fn display_follow_connection(&self, id: &str) {
        let Some(session) = self.sessions.get(id) else {
            return;
        };
        // The host reopens the stream; the sink waits for it.
        if let Some(state) = &session.display
            && state.phase == DisplayPhase::Active
            && let (Some(switch), Some(open)) = (state.switch.clone(), state.open.clone())
        {
            let connection = session.connection.clone();
            tokio::spawn(async move {
                let result = async {
                    let (mut send, recv) = connection.open_bi().await?;
                    let _ = send.set_priority(0);
                    display::write_display(
                        &mut send,
                        proto::display_message::Body::Open(proto::DisplayOpen {
                            resume: true,
                            ..open
                        }),
                    )
                    .await?;
                    switch
                        .send((connection, send, recv))
                        .await
                        .map_err(|_| anyhow::anyhow!("second screen ended"))
                }
                .await;
                if let Err(error) = result {
                    tracing::debug!(%error, "second screen could not follow the connection");
                }
            });
        }
    }
    /// Ends second-screen requests that were not set up in time.
    pub(super) fn expire_display_setups(&mut self) {
        let stalled: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, s)| {
                s.display.as_ref().is_some_and(|d| {
                    d.phase != DisplayPhase::Active && d.started.elapsed() > DISPLAY_SETUP_TIMEOUT
                })
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stalled {
            self.end_display(&id, "second screen setup timed out", true);
        }
    }
    /// Sink: sends a second-screen request over the current connection, unless the application
    /// stopped it meanwhile. A request that cannot be sent ends with `DisplayStopped`.
    pub(super) fn send_display_request(
        &mut self,
        id: &str,
        session_id: String,
        params: DisplayRequestParams,
    ) {
        if self.display_owners.get(id) != Some(&session_id) {
            return;
        }
        let sent = match self.sessions.get(id) {
            Some(session) if self.display_allowed(id, session) => session
                .send(Body::DisplayRequest(proto::DisplayRequest {
                    session_id: session_id.clone(),
                    width: params.width,
                    height: params.height,
                    density_dpi: params.density_dpi,
                    refresh_hz: params.refresh_hz,
                    codecs: vec![CODEC_H264.into()],
                    max_width: params.max_width,
                    max_height: params.max_height,
                    max_refresh_hz: params.max_refresh_hz,
                }))
                .map_err(|error| error.to_string()),
            Some(_) => Err("second screen is not allowed with this device".into()),
            None => Err("disconnected".into()),
        };
        match sent {
            Ok(()) => {
                self.sessions.get_mut(id).unwrap().display = Some(DisplayState {
                    session_id,
                    phase: DisplayPhase::Requested,
                    started: Instant::now(),
                    _task: None,
                    switch: None,
                    open: None,
                    monitor: None,
                    demand_kbps: 0,
                });
            }
            Err(reason) => self.display_stopped(id, &reason),
        }
    }
    /// Whether a second-screen session with this connected peer is allowed by both sides.
    pub(super) fn display_allowed(&self, id: &str, session: &Session) -> bool {
        let peer = peer_display_role(self.display_role);
        self.trust
            .devices
            .get(id)
            .is_some_and(|t| t.allowed.contains(&self.display_role))
            && session.remote_ready
            && session.pairing.is_none()
            && session.info.capabilities.contains(&peer)
            && session.remote_allowed.contains(&peer)
    }
    pub(super) fn display_session(&self, id: &str) -> Option<&str> {
        self.sessions
            .get(id)
            .and_then(|s| s.display.as_ref())
            .map(|d| d.session_id.as_str())
    }
    pub(super) fn accept_display(
        &mut self,
        device_id: String,
        session_id: String,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<()> {
        ensure!(
            self.display_role == DISPLAY_HOST,
            "this device cannot host a second screen"
        );
        ensure!(
            (2..=8192).contains(&width)
                && (2..=8192).contains(&height)
                && (1..=240).contains(&refresh_hz),
            "invalid display size"
        );
        let session = self
            .sessions
            .get(&device_id)
            .context("device disconnected")?;
        ensure!(
            session
                .display
                .as_ref()
                .is_some_and(|d| d.session_id == session_id && d.phase == DisplayPhase::Pending),
            "the display request is no longer pending"
        );
        ensure!(
            self.display_allowed(&device_id, session),
            "second screen is not allowed with this device"
        );
        let (channel, pump) = display::channel(session_id.clone(), DisplayRole::Host);
        let connection = session.connection.clone();
        let open = proto::DisplayOpen {
            session_id: session_id.clone(),
            width,
            height,
            refresh_hz,
            codec: CODEC_H264.into(),
            resume: false,
        };
        let (switch, switches) = async_mpsc::channel(2);
        let task = {
            let tx = self.network_tx.clone();
            let id = device_id.clone();
            let session_id = session_id.clone();
            let open = open.clone();
            tokio::spawn(async move {
                let result = async {
                    let (mut send, recv) = connection.open_bi().await?;
                    let _ = send.set_priority(0);
                    display::write_display(&mut send, proto::display_message::Body::Open(open))
                        .await?;
                    pump.drive((connection, send, recv), switches).await
                }
                .await;
                let reason = match result {
                    Ok(reason) => reason.to_string(),
                    Err(error) => format!("{error:#}"),
                };
                let _ = tx
                    .send(NetworkEvent::DisplayEnded {
                        id,
                        session_id,
                        reason,
                    })
                    .await;
            })
        };
        let state = self
            .sessions
            .get_mut(&device_id)
            .and_then(|s| s.display.as_mut())
            .unwrap();
        state.phase = DisplayPhase::Active;
        state._task = Some(AbortOnDrop(task.abort_handle()));
        state.switch = Some(switch);
        state.open = Some(open);
        state.demand_kbps = display_demand(width, height, refresh_hz);
        self.displays
            .lock()
            .unwrap()
            .insert(session_id.clone(), channel);
        self.reliable_event(CoreEvent::DisplayStarted {
            device_id,
            session_id,
            role: DisplayRole::Host,
            width,
            height,
            refresh_hz,
            codec: CODEC_H264.into(),
        });
        Ok(())
    }
    /// Ends the display session with a peer (if any) and tells the application.
    pub(super) fn end_display(&mut self, id: &str, reason: &str, notify_peer: bool) {
        if let Some(selection) = self.selections.get_mut(id) {
            selection.display = None;
        }
        if let Some(session) = self.sessions.get_mut(id)
            && let Some(state) = session.display.take()
            && notify_peer
        {
            let _ = session.send(Body::DisplayStop(proto::DisplayStop {
                session_id: state.session_id.clone(),
                reason: reason.chars().take(200).collect(),
            }));
        }
        self.display_stopped(id, reason);
    }
    fn display_stopped(&mut self, id: &str, reason: &str) {
        if let Some(session_id) = self.display_owners.remove(id) {
            self.displays.lock().unwrap().remove(&session_id);
            self.recent_displays.push_back(session_id.clone());
            while self.recent_displays.len() > 16 {
                self.recent_displays.pop_front();
            }
            self.reliable_event(CoreEvent::DisplayStopped {
                device_id: id.to_owned(),
                session_id,
                reason: reason.to_owned(),
            });
        }
    }
    /// Ends display sessions whose permission was revoked or whose connection is gone.
    pub(super) fn reconcile_displays(&mut self) {
        let revoked: Vec<String> = self
            .sessions
            .iter()
            .filter(|(id, s)| s.display.is_some() && !self.display_allowed(id, s))
            .map(|(id, _)| id.clone())
            .collect();
        for id in revoked {
            self.end_display(&id, "second screen is no longer allowed", true);
        }
        let gone: Vec<String> =
            self.display_owners
                .iter()
                .filter(|(id, session_id)| {
                    self.display_session(id) != Some(session_id.as_str())
                        && !self.selections.get(*id).is_some_and(|s| {
                            s.display.as_ref().is_some_and(|(s, _)| s == *session_id)
                        })
                })
                .map(|(id, _)| id.clone())
                .collect();
        for id in gone {
            self.display_stopped(&id, "disconnected");
        }
    }
    /// Display messages on the control stream.
    pub(super) fn display_wire(&mut self, id: &str, body: Body) -> Result<()> {
        let allowed = self.display_allowed(id, &self.sessions[id]);
        match body {
            Body::DisplayRequest(request) => {
                ensure!(
                    self.display_role == DISPLAY_HOST,
                    "unexpected display request"
                );
                ensure!(
                    uuid::Uuid::parse_str(&request.session_id).is_ok() && request.codecs.len() <= 8,
                    "invalid display request"
                );
                let params = DisplayRequestParams {
                    width: request.width,
                    height: request.height,
                    density_dpi: request.density_dpi,
                    refresh_hz: request.refresh_hz,
                    max_width: request.max_width,
                    max_height: request.max_height,
                    max_refresh_hz: request.max_refresh_hz,
                };
                params.validate()?;
                let refusal = if !allowed {
                    Some("second screen is not allowed on the host")
                } else if !request.codecs.iter().any(|c| c == CODEC_H264) {
                    Some("no common video codec")
                } else {
                    None
                };
                if let Some(reason) = refusal {
                    // Permissions can change while a request is in flight: refuse, do not disconnect.
                    self.sessions[id].send(Body::DisplayStop(proto::DisplayStop {
                        session_id: request.session_id,
                        reason: reason.into(),
                    }))?;
                    return Ok(());
                }
                if self.sessions[id].display.is_some() {
                    // The sink restarted its screen; the old session is obsolete.
                    self.end_display(id, "replaced by a new request", false);
                }
                self.sessions.get_mut(id).unwrap().display = Some(DisplayState {
                    session_id: request.session_id.clone(),
                    phase: DisplayPhase::Pending,
                    started: Instant::now(),
                    _task: None,
                    switch: None,
                    open: None,
                    monitor: None,
                    demand_kbps: 0,
                });
                self.display_owners
                    .insert(id.to_owned(), request.session_id.clone());
                self.reliable_event(CoreEvent::DisplayRequested {
                    device_id: id.to_owned(),
                    session_id: request.session_id,
                    params,
                });
            }
            Body::DisplayStop(stop) => {
                if self.display_session(id) == Some(stop.session_id.as_str()) {
                    let reason: String = stop.reason.chars().take(200).collect();
                    let reason = if reason.is_empty() {
                        "stopped by the other device".to_owned()
                    } else {
                        reason
                    };
                    self.end_display(id, &reason, false);
                }
            }
            _ => bail!("not a display message"),
        }
        Ok(())
    }
    /// Sink: the host accepted a request by opening the display stream.
    pub(super) fn display_stream(
        &mut self,
        id: String,
        serial: uuid::Uuid,
        open: proto::DisplayOpen,
        mut send: quinn::SendStream,
        mut recv: quinn::RecvStream,
    ) -> Result<()> {
        let Some(session) = self.sessions.get(&id).filter(|s| s.owns(serial)) else {
            return Ok(());
        };
        let proto::DisplayOpen {
            session_id,
            width,
            height,
            refresh_hz,
            codec,
            resume,
        } = open;
        if resume {
            // The host moved a running session to another connection.
            let target = session
                .display
                .as_ref()
                .filter(|d| d.session_id == session_id && d.phase == DisplayPhase::Active)
                .and_then(|d| d.switch.clone());
            match (target, session.connection_of(serial)) {
                (Some(switch), Some(connection)) if self.display_role == DISPLAY_SINK => {
                    if let Err(error) = switch.try_send((connection, send, recv)) {
                        tracing::debug!(%error, "second screen ended before it could move");
                    }
                }
                _ => {
                    let _ = send.reset(0u32.into());
                    let _ = recv.stop(0u32.into());
                }
            }
            return Ok(());
        }
        let requested = self.display_role == DISPLAY_SINK
            && session
                .display
                .as_ref()
                .is_some_and(|d| d.session_id == session_id && d.phase == DisplayPhase::Requested);
        if requested
            && !(codec == CODEC_H264
                && (2..=8192).contains(&width)
                && (2..=8192).contains(&height)
                && (1..=240).contains(&refresh_hz))
        {
            session.close();
            bail!("invalid display stream parameters");
        }
        if !requested {
            if self.recent_displays.contains(&session_id) || session.display.is_some() {
                // Raced with a stop or a new request on either side: refuse only this stream.
                let _ = send.reset(0u32.into());
                let _ = recv.stop(0u32.into());
                return Ok(());
            }
            session.close();
            bail!("unexpected display stream");
        }
        if !self.display_allowed(&id, session) {
            let _ = send.reset(0u32.into());
            let _ = recv.stop(0u32.into());
            return Ok(());
        }
        let _ = send.set_priority(0);
        let connection = session.connection_of(serial).unwrap();
        let (channel, pump) = display::channel(session_id.clone(), DisplayRole::Sink);
        let monitor = pump.monitor();
        let (switch, switches) = async_mpsc::channel(2);
        let task = {
            let tx = self.network_tx.clone();
            let id = id.clone();
            let session_id = session_id.clone();
            tokio::spawn(async move {
                let reason = match pump.drive((connection, send, recv), switches).await {
                    Ok(reason) => reason.to_string(),
                    Err(error) => format!("{error:#}"),
                };
                let _ = tx
                    .send(NetworkEvent::DisplayEnded {
                        id,
                        session_id,
                        reason,
                    })
                    .await;
            })
        };
        let state = self
            .sessions
            .get_mut(&id)
            .and_then(|s| s.display.as_mut())
            .unwrap();
        state.phase = DisplayPhase::Active;
        state._task = Some(AbortOnDrop(task.abort_handle()));
        state.switch = Some(switch);
        state.monitor = monitor;
        state.demand_kbps = display_demand(width, height, refresh_hz);
        self.displays
            .lock()
            .unwrap()
            .insert(session_id.clone(), channel);
        self.reliable_event(CoreEvent::DisplayStarted {
            device_id: id,
            session_id,
            role: DisplayRole::Sink,
            width,
            height,
            refresh_hz,
            codec: CODEC_H264.into(),
        });
        Ok(())
    }
}

/// Rate a second screen of this size needs from the path, with headroom for keyframes.
pub(super) fn display_demand(width: u32, height: u32, refresh_hz: u32) -> u32 {
    (display::bitrate_kbps(width, height, refresh_hz) as f32 * select::DEMAND_HEADROOM) as u32
}

pub(super) fn peer_display_role(role: i32) -> i32 {
    if role == DISPLAY_HOST {
        DISPLAY_SINK
    } else {
        DISPLAY_HOST
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn untrusted_peer_cannot_open_a_display_stream() {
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
        let identity = Identity::load(&dir.path().join("attacker"), None).unwrap();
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
                name: "Attacker".into(),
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
            let (mut video, _) = connection.open_bi().await.unwrap();
            display::write_display(
                &mut video,
                proto::display_message::Body::Open(proto::DisplayOpen {
                    session_id: uuid::Uuid::new_v4().to_string(),
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    codec: CODEC_H264.into(),
                    resume: false,
                }),
            )
            .await
            .unwrap();
            display::write_display(
                &mut video,
                proto::display_message::Body::Frame(proto::DisplayFrame {
                    pts_us: 0,
                    keyframe: true,
                    data: vec![0, 0, 0, 1],
                }),
            )
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(3), connection.closed())
                .await
                .unwrap();
            assert!(
                !victim
                    .drain_events()
                    .iter()
                    .any(|event| matches!(event, CoreEvent::DisplayStarted { .. }))
            );
            endpoint.close(0u8.into(), b"test done");
        });
    }
}
