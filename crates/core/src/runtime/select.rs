// SPDX-License-Identifier: GPL-3.0-or-later
//! Choosing between the LAN and a Wi-Fi Direct link (docs/link-selection.md). This file holds
//! the decision as a pure function plus the arithmetic of a measurement; the actor in
//! `runtime.rs` gathers the inputs and carries the decisions out.
use super::*;
use serde::{Deserialize, Serialize};

/// A path passes the sufficiency test when it delivers this share of the demand...
const SUFFICIENT_SHARE: f32 = 0.9;
/// ...without the queue growing by more than this.
pub(super) const MAX_QUEUE_GROWTH_MS: u32 = 20;
/// A direct link that does not meet the demand still wins at this multiple of the LAN.
const DIRECT_ADVANTAGE: f32 = 1.5;
/// The second screen asks for this much more than the encoder's average rate (keyframes).
pub(super) const DEMAND_HEADROOM: f32 = 1.2;
/// A measurement sends for this long.
pub(super) const PROBE_DURATION: Duration = Duration::from_secs(1);
/// A remembered verdict is trusted for this long, and kept for `MEMORY_KEEP`.
pub(super) const MEMORY_TRUST: Duration = Duration::from_secs(7 * 24 * 3600);
pub(super) const MEMORY_KEEP: Duration = Duration::from_secs(30 * 24 * 3600);
pub(super) const MAX_PLACES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PathKind {
    Lan,
    Direct,
}

/// One sufficiency test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Sample {
    pub goodput_kbps: u32,
    pub queue_growth_ms: u32,
}
impl Sample {
    fn sufficient(self, demand_kbps: u32) -> bool {
        self.goodput_kbps as f32 >= demand_kbps as f32 * SUFFICIENT_SHARE
            && self.queue_growth_ms < MAX_QUEUE_GROWTH_MS
    }
}

/// What was learned at a place, as stored in the trust store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Lan,
    Direct,
    /// A direct link could not be brought up here.
    Unreachable,
}

#[derive(Clone, Debug)]
pub(super) struct Inputs {
    /// Rate the workload needs; 0 = nothing that needs a fast path.
    pub demand_kbps: u32,
    pub current: PathKind,
    /// A connection of each kind exists (as the current one or on standby).
    pub lan_available: bool,
    pub direct_available: bool,
    /// Measurements from this round.
    pub lan: Option<Sample>,
    pub direct: Option<Sample>,
    /// A direct link cannot be tried now (not allowed, backing off, or just failed).
    pub direct_blocked: bool,
    pub remembered: Option<Verdict>,
    pub prefer_direct: bool,
    /// The round started because the current path stopped keeping up.
    pub degraded: bool,
}

/// Why the selection ended where it did; shown to the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// Nothing needs a fast path.
    NoDemand,
    /// The user prefers Wi-Fi Direct.
    Preferred,
    /// The answer learned here before.
    Remembered,
    /// The LAN carries the workload.
    LanSufficient,
    /// The LAN was too slow and the direct link is better.
    LanSlow,
    /// The direct link was not better than the LAN.
    DirectNotFaster,
    /// A direct link could not be used.
    DirectUnreachable,
    /// The direct link slowed down and the LAN is better.
    DirectSlow,
    /// Staying on the current path.
    Current,
    /// The round took too long; stayed where it was.
    TimedOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Stay(Reason),
    Measure(PathKind),
    BringUpDirect,
    Switch(PathKind, Reason),
    /// Stay on the LAN and drop the direct link.
    ReleaseDirect(Reason),
}

pub(super) fn decide(i: &Inputs) -> Decision {
    use Decision::*;
    use PathKind::*;
    if i.demand_kbps == 0 {
        return Stay(Reason::NoDemand);
    }
    let ok = |s: Sample| s.sufficient(i.demand_kbps);
    if i.prefer_direct {
        return match (i.current, i.direct_available, i.direct_blocked) {
            (Direct, ..) => Stay(Reason::Preferred),
            (Lan, true, _) => Switch(Direct, Reason::Preferred),
            (Lan, false, true) => Stay(Reason::DirectUnreachable),
            (Lan, false, false) => BringUpDirect,
        };
    }
    match i.current {
        Lan => {
            // A degraded LAN is known to fall short; do not load it further to find out.
            let lan_ok = if i.degraded {
                Some(false)
            } else {
                i.lan.map(ok)
            };
            match lan_ok {
                None => match i.remembered {
                    Some(Verdict::Direct) if !i.direct_blocked || i.direct_available => {
                        match (i.direct_available, i.direct) {
                            (false, _) => BringUpDirect,
                            (true, None) => Measure(Direct),
                            (true, Some(d)) if ok(d) => Switch(Direct, Reason::Remembered),
                            // Not as good as last time: compare with the LAN after all.
                            (true, Some(_)) => Measure(Lan),
                        }
                    }
                    Some(Verdict::Lan | Verdict::Unreachable) if !i.direct_available => {
                        Stay(Reason::Remembered)
                    }
                    _ => Measure(Lan),
                },
                Some(true) if i.direct_available => ReleaseDirect(Reason::LanSufficient),
                Some(true) => Stay(Reason::LanSufficient),
                Some(false) => match (i.direct_available, i.direct) {
                    (false, _) if i.direct_blocked => Stay(Reason::DirectUnreachable),
                    (false, _) => BringUpDirect,
                    (true, None) => Measure(Direct),
                    (true, Some(d)) => {
                        let better = i.lan.is_some_and(|l| {
                            d.goodput_kbps as f32 >= l.goodput_kbps as f32 * DIRECT_ADVANTAGE
                        });
                        if ok(d) || better {
                            Switch(Direct, Reason::LanSlow)
                        } else {
                            ReleaseDirect(Reason::DirectNotFaster)
                        }
                    }
                },
            }
        }
        Direct => {
            if !i.degraded || !i.lan_available {
                return Stay(Reason::Current);
            }
            match i.lan {
                None => Measure(Lan),
                Some(l) if ok(l) => Switch(Lan, Reason::DirectSlow),
                Some(_) => Stay(Reason::Current),
            }
        }
    }
}

/// The verdict a finished round leaves for this place, if it learned one.
pub(super) fn verdict(decision: Decision) -> Option<Verdict> {
    match decision {
        Decision::Switch(PathKind::Direct, _) => Some(Verdict::Direct),
        Decision::Stay(Reason::LanSufficient)
        | Decision::ReleaseDirect(_)
        | Decision::Switch(PathKind::Lan, _) => Some(Verdict::Lan),
        Decision::Stay(Reason::DirectUnreachable) => Some(Verdict::Unreachable),
        _ => None,
    }
}

/// One received chunk of a measurement: arrival since the first chunk, the sender's clock, size.
#[derive(Clone, Copy, Debug)]
pub(super) struct Arrival {
    pub arrival_us: u64,
    pub sent_us: u64,
    pub bytes: u32,
}

/// Turns a measurement's arrivals into a sample. Goodput counts the bytes over the time they
/// took to arrive (at least most of the requested duration, so a short burst does not look
/// fast); queue growth is how much later than the earliest chunk the late ones arrived.
pub(super) fn sample(arrivals: &[Arrival], duration: Duration) -> Sample {
    if arrivals.len() < 2 {
        return Sample {
            goodput_kbps: 0,
            queue_growth_ms: u32::MAX,
        };
    }
    let bits: u64 = arrivals.iter().map(|a| u64::from(a.bytes) * 8).sum();
    let span_us = arrivals.last().unwrap().arrival_us - arrivals[0].arrival_us;
    let span_us = span_us.max(duration.as_micros() as u64 * 9 / 10).max(1);
    let mut delays: Vec<i64> = arrivals
        .iter()
        .map(|a| a.arrival_us as i64 - a.sent_us as i64)
        .collect();
    let floor = *delays.iter().min().unwrap();
    delays.sort_unstable();
    let p90 = delays[(delays.len() * 9 / 10).min(delays.len() - 1)];
    Sample {
        goodput_kbps: (bits * 1000 / span_us) as u32,
        queue_growth_ms: ((p90 - floor) / 1000) as u32,
    }
}

/// A round of choosing a path for one peer, run by the device that starts the heavy workload
/// (for the second screen, the device showing it).
pub(super) struct Selection {
    pub demand_kbps: u32,
    pub degraded: bool,
    pub lan: Option<Sample>,
    pub direct: Option<Sample>,
    /// A measurement in flight (its ID), or a link being brought up.
    pub measuring: Option<(PathKind, uuid::Uuid)>,
    pub waiting_link: bool,
    pub direct_failed: bool,
    /// A second-screen request to send once the path is chosen.
    pub display: Option<(String, DisplayRequestParams)>,
    pub started: Instant,
}

/// Where the last round ended, for the user.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Outcome {
    pub reason: Option<Reason>,
    pub lan_kbps: u32,
    pub direct_kbps: u32,
}

/// A round that has not finished in this time ends where it is.
pub(super) const ROUND_TIMEOUT: Duration = Duration::from_secs(45);
/// No new round (and no switch) this soon after the last one.
pub(super) const SETTLE: Duration = Duration::from_secs(60);
/// The second screen's arrival delay over its best, or the connection's RTT, beyond which a
/// tick counts as degraded; this many degraded ticks in a row start a round.
pub(super) const DEGRADED_EXCESS_MS: u32 = 40;
pub(super) const DEGRADED_RTT: Duration = Duration::from_millis(50);
pub(super) const DEGRADED_TICKS: u32 = 3;

impl Actor {
    /// Whether choosing a path makes sense with this peer at all.
    pub(super) fn selectable(&self, id: &str) -> bool {
        self.sessions
            .get(id)
            .is_some_and(|s| s.has_direct() || self.link_allowed(id, s))
    }
    /// Starts a round (or adds a second-screen request to the running one).
    pub(super) fn begin_selection(
        &mut self,
        id: &str,
        demand_kbps: u32,
        degraded: bool,
        display: Option<(String, DisplayRequestParams)>,
    ) {
        if let Some(selection) = self.selections.get_mut(id) {
            if display.is_some() {
                selection.display = display;
            }
            selection.demand_kbps = selection.demand_kbps.max(demand_kbps);
            return;
        }
        self.selections.insert(
            id.to_owned(),
            Selection {
                demand_kbps,
                degraded,
                lan: None,
                direct: None,
                measuring: None,
                waiting_link: false,
                direct_failed: false,
                display,
                started: Instant::now(),
            },
        );
        self.step_selection(id);
    }
    /// The verdict remembered for the peer at the current place, if recent enough.
    fn remembered(&self, id: &str, session: &Session) -> Option<Verdict> {
        let place = place_key(session)?;
        let now = unix_now();
        self.trust
            .devices
            .get(id)?
            .places
            .iter()
            .find(|p| p.place == place && now.saturating_sub(p.at) < MEMORY_TRUST.as_secs())
            .and_then(|p| match p.verdict.as_str() {
                "lan" => Some(Verdict::Lan),
                "direct" => Some(Verdict::Direct),
                "unreachable" => Some(Verdict::Unreachable),
                _ => None,
            })
    }
    fn inputs(&self, id: &str, selection: &Selection) -> Option<Inputs> {
        let session = self.sessions.get(id)?;
        let direct_up = self.links.get(id).is_some_and(|l| l.phase == LinkPhase::Up);
        Some(Inputs {
            demand_kbps: selection.demand_kbps,
            current: session.kind(),
            lan_available: session.path(PathKind::Lan).is_some(),
            direct_available: session.has_direct() && direct_up,
            lan: selection.lan,
            direct: selection.direct,
            direct_blocked: selection.direct_failed
                || self.link_backing_off(id)
                || !self.link_allowed(id, session),
            remembered: self.remembered(id, session),
            prefer_direct: self.trust.devices.get(id).is_some_and(|t| t.prefer_direct),
            degraded: selection.degraded,
        })
    }
    /// Runs the round until it waits for a measurement or a link, or ends.
    pub(super) fn step_selection(&mut self, id: &str) {
        for _ in 0..8 {
            let Some(selection) = self.selections.get(id) else {
                return;
            };
            if selection.measuring.is_some() || selection.waiting_link {
                return;
            }
            let Some(inputs) = self.inputs(id, selection) else {
                self.finish_selection(id, Decision::Stay(Reason::Current));
                return;
            };
            let decision = decide(&inputs);
            tracing::debug!(?decision, "path selection");
            match decision {
                Decision::Measure(kind) => match self.start_probe(id, kind) {
                    Ok(probe) => {
                        self.selections.get_mut(id).unwrap().measuring = Some((kind, probe));
                        return;
                    }
                    Err(error) => {
                        tracing::debug!(%error, "cannot measure");
                        self.record_sample(id, kind, FAILED_SAMPLE);
                    }
                },
                Decision::BringUpDirect => match self.start_link(id, false) {
                    Ok(()) => {
                        self.selections.get_mut(id).unwrap().waiting_link = true;
                        return;
                    }
                    Err(error) => {
                        tracing::debug!(%error, "Wi-Fi Direct not started");
                        self.selections.get_mut(id).unwrap().direct_failed = true;
                    }
                },
                Decision::Switch(kind, _) => {
                    self.select_path(id, kind, true);
                    self.finish_selection(id, decision);
                    return;
                }
                Decision::ReleaseDirect(_) => {
                    self.finish_selection(id, decision);
                    self.end_link(id, "the LAN is fast enough", true, false);
                    return;
                }
                Decision::Stay(_) => {
                    self.finish_selection(id, decision);
                    return;
                }
            }
        }
        self.finish_selection(id, Decision::Stay(Reason::Current));
    }
    fn record_sample(&mut self, id: &str, kind: PathKind, sample: Sample) {
        if let Some(selection) = self.selections.get_mut(id) {
            match kind {
                PathKind::Lan => selection.lan = Some(sample),
                PathKind::Direct => selection.direct = Some(sample),
            }
        }
    }
    /// A measurement finished.
    pub(super) fn probe_done(&mut self, id: &str, probe: uuid::Uuid, sample: Sample) {
        let Some(selection) = self.selections.get_mut(id) else {
            return;
        };
        let Some((kind, expected)) = selection.measuring else {
            return;
        };
        if expected != probe {
            return;
        }
        selection.measuring = None;
        tracing::info!(?kind, ?sample, "path measured");
        self.record_sample(id, kind, sample);
        self.step_selection(id);
    }
    /// The link the round asked for came up or failed.
    pub(super) fn selection_link_done(&mut self, id: &str, up: bool) {
        let Some(selection) = self.selections.get_mut(id) else {
            return;
        };
        if !selection.waiting_link {
            return;
        }
        selection.waiting_link = false;
        selection.direct_failed |= !up;
        self.step_selection(id);
    }
    pub(super) fn finish_selection(&mut self, id: &str, decision: Decision) {
        let Some(selection) = self.selections.remove(id) else {
            return;
        };
        let reason = match decision {
            Decision::Stay(reason)
            | Decision::Switch(_, reason)
            | Decision::ReleaseDirect(reason) => Some(reason),
            _ => None,
        };
        let outcome = self.outcomes.entry(id.to_owned()).or_default();
        outcome.reason = reason.or(outcome.reason);
        if let Some(s) = selection.lan {
            outcome.lan_kbps = s.goodput_kbps;
        }
        if let Some(s) = selection.direct {
            outcome.direct_kbps = s.goodput_kbps;
        }
        let outcome = *outcome;
        self.last_round.insert(id.to_owned(), Instant::now());
        if reason != Some(Reason::Remembered)
            && let Some(verdict) = verdict(decision)
            && let Err(error) = self.remember_place(id, verdict, outcome)
        {
            tracing::warn!(%error, "cannot save the path verdict");
        }
        if let Some((session_id, params)) = selection.display {
            self.send_display_request(id, session_id, params);
        }
    }
    fn remember_place(&mut self, id: &str, verdict: Verdict, outcome: Outcome) -> Result<()> {
        let Some(place) = self.sessions.get(id).and_then(place_key) else {
            return Ok(());
        };
        let Some(trusted) = self.trust.devices.get(id) else {
            return Ok(());
        };
        let now = unix_now();
        let mut places: Vec<PlaceMemory> = trusted
            .places
            .iter()
            .filter(|p| p.place != place && now.saturating_sub(p.at) < MEMORY_KEEP.as_secs())
            .cloned()
            .collect();
        places.insert(
            0,
            PlaceMemory {
                place,
                verdict: match verdict {
                    Verdict::Lan => "lan",
                    Verdict::Direct => "direct",
                    Verdict::Unreachable => "unreachable",
                }
                .into(),
                lan_kbps: outcome.lan_kbps,
                direct_kbps: outcome.direct_kbps,
                at: now,
            },
        );
        places.truncate(MAX_PLACES);
        let old = self.trust.clone();
        self.trust.devices.get_mut(id).unwrap().places = places;
        if let Err(error) = self.trust.save(&self.config.storage_dir) {
            self.trust = old;
            return Err(error);
        }
        Ok(())
    }
    /// Measures a path: asks the peer to send at the round's demand for a second.
    fn start_probe(&mut self, id: &str, kind: PathKind) -> Result<uuid::Uuid> {
        let session = self.sessions.get(id).context("device disconnected")?;
        ensure!(
            session.info.capabilities.contains(&WIFI_DIRECT),
            "the device cannot be measured"
        );
        let connection = session.path(kind).context("no such connection")?.clone();
        let demand = self.selections.get(id).map_or(0, |s| s.demand_kbps);
        let probe = uuid::Uuid::new_v4();
        let tx = self.network_tx.clone();
        let id = id.to_owned();
        tokio::spawn(async move {
            let sample = measure(connection, demand).await.unwrap_or_else(|error| {
                tracing::debug!(error = %format!("{error:#}"), "measurement failed");
                FAILED_SAMPLE
            });
            let _ = tx.send(NetworkEvent::ProbeDone { id, probe, sample }).await;
        });
        Ok(probe)
    }
    /// Answers a peer's measurement request on `send`.
    pub(super) fn serve_probe(
        &mut self,
        id: String,
        serial: uuid::Uuid,
        request: proto::ProbeRequest,
        mut send: quinn::SendStream,
        mut recv: quinn::RecvStream,
    ) {
        let allowed = self
            .sessions
            .get_mut(&id)
            .filter(|s| s.owns(serial))
            .is_some_and(|s| {
                let fresh = s
                    .probe_served
                    .is_none_or(|at| at.elapsed() >= MIN_PROBE_INTERVAL);
                let ok = fresh
                    && s.remote_ready
                    && s.pairing.is_none()
                    && self.link_support.any()
                    && self.trust.devices.contains_key(&id)
                    && (1..=MAX_PROBE_KBPS).contains(&request.rate_kbps)
                    && (1..=MAX_PROBE_MS).contains(&request.duration_ms);
                if ok {
                    s.probe_served = Some(Instant::now());
                }
                ok
            });
        if !allowed {
            let _ = send.reset(0u32.into());
            let _ = recv.stop(0u32.into());
            return;
        }
        tokio::spawn(async move {
            let duration = Duration::from_millis(request.duration_ms.into());
            let result = tokio::time::timeout(
                duration + Duration::from_secs(5),
                send_probe(&mut send, request.rate_kbps, duration),
            )
            .await;
            if !matches!(result, Ok(Ok(()))) {
                let _ = send.reset(0u32.into());
            }
        });
    }
    /// Ends path selection rounds that take too long, and starts one when a running second
    /// screen stops keeping up with its path (docs/link-selection.md).
    pub(super) fn watch_paths(&mut self) {
        let expired: Vec<String> = self
            .selections
            .iter()
            .filter(|(_, s)| s.started.elapsed() > select::ROUND_TIMEOUT)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            self.finish_selection(&id, select::Decision::Stay(LinkReason::TimedOut));
        }
        let mut degraded = Vec::new();
        for (id, session) in &self.sessions {
            let Some(state) = session.display.as_ref() else {
                self.degraded_ticks.remove(id);
                continue;
            };
            let Some(monitor) = state
                .monitor
                .as_ref()
                .filter(|_| state.phase == DisplayPhase::Active)
            else {
                continue;
            };
            let behind = monitor
                .excess_ms()
                .is_some_and(|ms| ms > select::DEGRADED_EXCESS_MS)
                || session.connection.rtt() > select::DEGRADED_RTT;
            let ticks = self.degraded_ticks.entry(id.clone()).or_default();
            *ticks = if behind { *ticks + 1 } else { 0 };
            let settled = |at: Option<&Instant>| at.is_none_or(|at| at.elapsed() > select::SETTLE);
            if *ticks >= select::DEGRADED_TICKS
                && !self.selections.contains_key(id)
                && settled(self.last_round.get(id))
                && settled(self.last_switch.get(id))
            {
                degraded.push((id.clone(), state.demand_kbps));
            }
        }
        for (id, demand) in degraded {
            self.degraded_ticks.remove(&id);
            if self.selectable(&id) {
                tracing::info!("second screen is falling behind; checking the other path");
                self.begin_selection(&id, demand, true, None);
            }
        }
    }
}

const FAILED_SAMPLE: Sample = Sample {
    goodput_kbps: 0,
    queue_growth_ms: u32::MAX,
};
/// Limits on measurements a peer may ask this device to send.
const MAX_PROBE_KBPS: u32 = 100_000;
const MAX_PROBE_MS: u32 = 2_000;
const MIN_PROBE_INTERVAL: Duration = Duration::from_secs(2);
const PROBE_CHUNK: usize = 16 * 1024;

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
/// The place this peer is at: what either side's Hello said about the LAN connection.
fn place_key(session: &Session) -> Option<String> {
    [&session.local_place, &session.info.place]
        .into_iter()
        .find(|p| !p.is_empty())
        .map(hex::encode)
}

/// Opens a measurement stream on `connection`, receives the peer's data and judges it.
async fn measure(connection: quinn::Connection, rate_kbps: u32) -> Result<Sample> {
    let (mut send, mut recv) = connection.open_bi().await?;
    display::write_display(
        &mut send,
        proto::display_message::Body::ProbeRequest(proto::ProbeRequest {
            rate_kbps: rate_kbps.clamp(1, MAX_PROBE_KBPS),
            duration_ms: PROBE_DURATION.as_millis() as u32,
        }),
    )
    .await?;
    let _ = send.finish();
    let deadline = tokio::time::Instant::now() + PROBE_DURATION + Duration::from_secs(3);
    let mut first: Option<Instant> = None;
    let mut arrivals = Vec::new();
    loop {
        let message =
            match tokio::time::timeout_at(deadline, display::read_display(&mut recv)).await {
                // A path that cannot keep up is judged on what arrived in time.
                Err(_) => break,
                Ok(message) => message?,
            };
        let Some(message) = message else { break };
        let proto::display_message::Body::ProbeData(data) = message else {
            bail!("unexpected message on a measurement stream");
        };
        let now = Instant::now();
        let origin = *first.get_or_insert(now);
        arrivals.push(Arrival {
            arrival_us: (now - origin).as_micros() as u64,
            sent_us: data.sent_us,
            bytes: data.padding.len() as u32 + 16,
        });
    }
    let _ = recv.stop(0u32.into());
    Ok(sample(&arrivals, PROBE_DURATION))
}

/// Sends padding at `rate_kbps` for `duration`, then finishes the stream.
async fn send_probe(
    send: &mut quinn::SendStream,
    rate_kbps: u32,
    duration: Duration,
) -> Result<()> {
    let _ = send.set_priority(0);
    let start = Instant::now();
    let padding = vec![0u8; PROBE_CHUNK];
    let bytes_per_second = u64::from(rate_kbps) * 1000 / 8;
    let mut sent = 0u64;
    loop {
        let elapsed = start.elapsed();
        if elapsed >= duration {
            break;
        }
        let allowed = (bytes_per_second as f64 * elapsed.as_secs_f64()) as u64 + PROBE_CHUNK as u64;
        while sent < allowed {
            display::write_display(
                send,
                proto::display_message::Body::ProbeData(proto::ProbeData {
                    sent_us: start.elapsed().as_micros() as u64,
                    padding: padding.clone(),
                }),
            )
            .await?;
            sent += PROBE_CHUNK as u64;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    send.finish()?;
    // Let the data drain before the stream is dropped.
    let _ = tokio::time::timeout(Duration::from_secs(3), send.stopped()).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Decision::*;
    use PathKind::*;

    /// A 1920×1200@60 second screen: about 9.7 Mbit/s, ×1.2.
    const DEMAND: u32 = 11_600;
    fn good(kbps: u32) -> Option<Sample> {
        Some(Sample {
            goodput_kbps: kbps,
            queue_growth_ms: 2,
        })
    }
    fn bad(kbps: u32) -> Option<Sample> {
        Some(Sample {
            goodput_kbps: kbps,
            queue_growth_ms: 300,
        })
    }
    fn start() -> Inputs {
        Inputs {
            demand_kbps: DEMAND,
            current: Lan,
            lan_available: true,
            direct_available: false,
            lan: None,
            direct: None,
            direct_blocked: false,
            remembered: None,
            prefer_direct: false,
            degraded: false,
        }
    }

    #[test]
    fn nothing_heavy_never_touches_the_radio() {
        let i = Inputs {
            demand_kbps: 0,
            ..start()
        };
        assert_eq!(decide(&i), Stay(Reason::NoDemand));
    }

    #[test]
    fn wired_desktop_at_home_stays_on_the_lan() {
        let mut i = start();
        assert_eq!(decide(&i), Measure(Lan));
        i.lan = good(60_000);
        assert_eq!(decide(&i), Stay(Reason::LanSufficient));
        assert_eq!(verdict(decide(&i)), Some(Verdict::Lan));
    }

    #[test]
    fn slow_school_wifi_moves_to_the_direct_link() {
        let mut i = start();
        i.lan = bad(5_000);
        assert_eq!(decide(&i), BringUpDirect);
        i.direct_available = true;
        assert_eq!(decide(&i), Measure(Direct));
        i.direct = good(30_000);
        assert_eq!(decide(&i), Switch(Direct, Reason::LanSlow));
        assert_eq!(verdict(decide(&i)), Some(Verdict::Direct));
    }

    #[test]
    fn far_apart_devices_stay_on_the_lan() {
        let mut i = start();
        i.lan = bad(6_000);
        // Bringing the link up failed (the group's network never appeared).
        i.direct_blocked = true;
        assert_eq!(decide(&i), Stay(Reason::DirectUnreachable));
        assert_eq!(verdict(decide(&i)), Some(Verdict::Unreachable));
        // Or it came up but is weak: not better than the LAN.
        i.direct_blocked = false;
        i.direct_available = true;
        i.direct = bad(7_000);
        assert_eq!(decide(&i), ReleaseDirect(Reason::DirectNotFaster));
    }

    #[test]
    fn a_much_faster_direct_link_wins_even_if_short_of_the_demand() {
        let mut i = start();
        i.lan = bad(3_000);
        i.direct_available = true;
        i.direct = bad(8_000);
        assert_eq!(decide(&i), Switch(Direct, Reason::LanSlow));
    }

    #[test]
    fn a_link_left_over_is_released_when_the_lan_suffices() {
        let mut i = start();
        i.direct_available = true;
        i.lan = good(50_000);
        assert_eq!(decide(&i), ReleaseDirect(Reason::LanSufficient));
    }

    #[test]
    fn remembered_verdicts_skip_measuring() {
        let mut i = start();
        i.remembered = Some(Verdict::Lan);
        assert_eq!(decide(&i), Stay(Reason::Remembered));
        i.remembered = Some(Verdict::Unreachable);
        assert_eq!(decide(&i), Stay(Reason::Remembered));
        i.remembered = Some(Verdict::Direct);
        assert_eq!(decide(&i), BringUpDirect);
        i.direct_available = true;
        assert_eq!(decide(&i), Measure(Direct));
        i.direct = good(20_000);
        assert_eq!(decide(&i), Switch(Direct, Reason::Remembered));
        // Worse than last time: measure the LAN and compare.
        i.direct = bad(2_000);
        assert_eq!(decide(&i), Measure(Lan));
        i.lan = good(40_000);
        assert_eq!(decide(&i), ReleaseDirect(Reason::LanSufficient));
    }

    #[test]
    fn a_degraded_lan_is_not_measured_again() {
        let mut i = start();
        i.degraded = true;
        i.remembered = Some(Verdict::Lan);
        assert_eq!(decide(&i), BringUpDirect);
        i.direct_available = true;
        i.direct = good(25_000);
        assert_eq!(decide(&i), Switch(Direct, Reason::LanSlow));
        i.direct = bad(4_000);
        assert_eq!(decide(&i), ReleaseDirect(Reason::DirectNotFaster));
    }

    #[test]
    fn a_degraded_direct_link_returns_to_a_good_lan() {
        let mut i = Inputs {
            current: Direct,
            direct_available: true,
            ..start()
        };
        assert_eq!(decide(&i), Stay(Reason::Current));
        i.degraded = true;
        assert_eq!(decide(&i), Measure(Lan));
        i.lan = good(30_000);
        assert_eq!(decide(&i), Switch(Lan, Reason::DirectSlow));
        i.lan = bad(3_000);
        assert_eq!(decide(&i), Stay(Reason::Current));
        // Without a LAN connection there is nothing to go back to.
        i.lan_available = false;
        assert_eq!(decide(&i), Stay(Reason::Current));
    }

    #[test]
    fn preferring_direct_skips_measuring() {
        let mut i = Inputs {
            prefer_direct: true,
            ..start()
        };
        assert_eq!(decide(&i), BringUpDirect);
        i.direct_available = true;
        assert_eq!(decide(&i), Switch(Direct, Reason::Preferred));
        i.direct_available = false;
        i.direct_blocked = true;
        assert_eq!(decide(&i), Stay(Reason::DirectUnreachable));
    }

    #[test]
    fn samples_measure_goodput_and_queue_growth() {
        // 100 chunks of 12.5 kB over one second: 10 Mbit/s, no queueing.
        let steady: Vec<Arrival> = (0..100)
            .map(|n| Arrival {
                arrival_us: n * 10_000,
                sent_us: n * 10_000,
                bytes: 12_500,
            })
            .collect();
        let s = sample(&steady, PROBE_DURATION);
        assert!((10_000..=11_200).contains(&s.goodput_kbps), "{s:?}");
        assert_eq!(s.queue_growth_ms, 0);
        // The same data squeezed through a path at half the rate: arrivals spread over two
        // seconds and lag further and further behind.
        let slow: Vec<Arrival> = (0..100)
            .map(|n| Arrival {
                arrival_us: n * 20_000,
                sent_us: n * 10_000,
                bytes: 12_500,
            })
            .collect();
        let s = sample(&slow, PROBE_DURATION);
        assert!((4_900..=5_100).contains(&s.goodput_kbps), "{s:?}");
        assert!(s.queue_growth_ms > 800, "{s:?}");
        assert!(!s.sufficient(DEMAND));
        assert_eq!(sample(&steady[..1], PROBE_DURATION).goodput_kbps, 0);
    }
}
