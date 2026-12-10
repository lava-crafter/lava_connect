// SPDX-License-Identifier: GPL-3.0-or-later
//! Wi-Fi Direct links: moving a connection with a trusted peer from the LAN onto a direct
//! radio link. The core decides and negotiates; the platform creates or joins the group.
//! See docs/wifi-direct.md.
use super::*;
use rand::{TryRng, rngs::SysRng};
use serde::{Deserialize, Serialize};

/// Capability: this device can bring up a Wi-Fi Direct link (per-device grant, off by default).
pub const WIFI_DIRECT: i32 = 7;
/// `LinkRole` wire values in `DeviceInfo.link_roles`.
const ROLE_HOST: i32 = 1;
const ROLE_JOIN: i32 = 2;
/// A link that is not carrying the connection within this time is abandoned.
pub(super) const LINK_SETUP_TIMEOUT: Duration = Duration::from_secs(30);
/// After an automatic attempt fails, the second screen uses the LAN for this long.
const LINK_BACKOFF: Duration = Duration::from_secs(600);
/// A link brought up for the second screen is released this long after the screen stops.
pub(super) const LINK_IDLE: Duration = Duration::from_secs(120);

/// What this device's platform layer can do; set in `CoreConfig`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkSupport {
    /// Create a group with a given network name and passphrase (Android 10+).
    pub host: bool,
    /// Join a group given its network name and passphrase.
    pub join: bool,
}
impl LinkSupport {
    pub fn any(self) -> bool {
        self.host || self.join
    }
    pub(super) fn roles(self) -> Vec<i32> {
        let mut roles = Vec::new();
        if self.host {
            roles.push(ROLE_HOST);
        }
        if self.join {
            roles.push(ROLE_JOIN);
        }
        roles
    }
}

/// This device's part in a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkRole {
    Host,
    Join,
}

pub(super) struct LinkState {
    pub link_id: String,
    pub role: LinkRole,
    pub phase: LinkPhase,
    pub ssid: String,
    pub passphrase: String,
    pub started: Instant,
    /// Started by the user: kept until `StopLink` instead of released when idle.
    pub keep: bool,
    /// The platform got `LinkRequested` and must get `LinkReleased`.
    pub platform: bool,
    /// Host: the token the joiner must present. Joiner: the token to present.
    pub token: Option<String>,
    pub frequency_mhz: u32,
    /// Joiner: where the host listens on the link.
    pub host_address: Option<SocketAddr>,
    /// A second-screen request (session ID, parameters) waiting for the link.
    pub display: Option<(String, DisplayRequestParams)>,
    /// Since when the link has carried nothing that needs it.
    pub idle_since: Option<Instant>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LinkPhase {
    /// Proposer: waiting for `LinkAccept`.
    Proposed,
    /// Host: waiting for the platform's `LinkPrepared`. Joiner: waiting for `LinkHostReady`.
    Preparing,
    /// Joiner: waiting for the platform's `LinkJoined`.
    Joining,
    /// Joiner: dialing over the link. Host: waiting for that connection.
    Connecting,
    /// The connection runs over the link.
    Up,
}

/// What to do with a new connection that presented a link token.
pub(super) enum LinkSession {
    /// No token: an ordinary connection.
    Plain,
    /// The connection the link was brought up for: it replaces the current one.
    Link,
    /// A token for no link in progress (stale or forged).
    Stale,
}

impl Actor {
    /// The role this device takes in a link with `session`'s peer, if the two can make one.
    /// Both sides compute the same answer: a device that can do both hosts if its ID is lower.
    pub(super) fn link_role(&self, id: &str, session: &Session) -> Option<LinkRole> {
        let roles = &session.info.link_roles;
        let local_hosts = self.link_support.host && roles.contains(&ROLE_JOIN);
        let remote_hosts = self.link_support.join && roles.contains(&ROLE_HOST);
        match (local_hosts, remote_hosts) {
            (true, true) if self.id.as_str() < id => Some(LinkRole::Host),
            (true, true) | (false, true) => Some(LinkRole::Join),
            (true, false) => Some(LinkRole::Host),
            (false, false) => None,
        }
    }
    /// Whether both sides allow a Wi-Fi Direct link with this connected peer.
    pub(super) fn link_allowed(&self, id: &str, session: &Session) -> bool {
        self.trust
            .devices
            .get(id)
            .is_some_and(|t| t.allowed.contains(&WIFI_DIRECT))
            && session.remote_ready
            && !session.pairing
            && session.info.capabilities.contains(&WIFI_DIRECT)
            && session.remote_allowed.contains(&WIFI_DIRECT)
            && self.link_role(id, session).is_some()
    }
    /// A second-screen request should first move the connection onto a direct link.
    pub(super) fn link_wanted_for_display(&self, id: &str) -> bool {
        let Some(session) = self.sessions.get(id) else {
            return false;
        };
        !session.direct
            && self.link_allowed(id, session)
            && !self.links.contains_key(id)
            && self
                .link_backoff
                .get(id)
                .is_none_or(|until| *until <= Instant::now())
    }
    /// Proposes a link to a connected peer. `keep`: the user asked for it.
    pub(super) fn start_link(
        &mut self,
        id: &str,
        keep: bool,
        display: Option<(String, DisplayRequestParams)>,
    ) -> Result<()> {
        let session = self.sessions.get(id).context("device is not connected")?;
        ensure!(
            self.link_allowed(id, session),
            "Wi-Fi Direct is not allowed with this device"
        );
        if let Some(link) = self.links.get_mut(id) {
            link.keep |= keep;
            if display.is_some() {
                link.display = display;
            }
            return Ok(());
        }
        if session.direct {
            return Ok(());
        }
        let role = self.link_role(id, session).unwrap();
        let link_id = uuid::Uuid::new_v4().to_string();
        let (ssid, passphrase) = credentials()?;
        session.send(Body::LinkPropose(proto::LinkPropose {
            link_id: link_id.clone(),
            ssid: ssid.clone(),
            passphrase: passphrase.clone(),
            proposer_hosts: role == LinkRole::Host,
        }))?;
        self.links.insert(
            id.to_owned(),
            LinkState {
                link_id,
                role,
                phase: LinkPhase::Proposed,
                ssid,
                passphrase,
                started: Instant::now(),
                keep,
                platform: false,
                token: None,
                frequency_mhz: 0,
                host_address: None,
                display,
                idle_since: None,
            },
        );
        Ok(())
    }
    /// Link messages on the control stream.
    pub(super) fn link_wire(&mut self, id: &str, body: Body) -> Result<()> {
        let session = &self.sessions[id];
        match body {
            Body::LinkPropose(propose) => {
                ensure!(
                    uuid::Uuid::parse_str(&propose.link_id).is_ok()
                        && valid_ssid(&propose.ssid)
                        && valid_passphrase(&propose.passphrase),
                    "invalid link proposal"
                );
                let role = self.link_role(id, session);
                let expected = if propose.proposer_hosts {
                    LinkRole::Join
                } else {
                    LinkRole::Host
                };
                let refusal = if !self.link_allowed(id, session) {
                    Some("Wi-Fi Direct is not allowed on the other device")
                } else if role != Some(expected) {
                    Some("the devices disagree on who creates the group")
                } else if session.direct {
                    Some("already on a direct link")
                } else {
                    match self.links.get(id) {
                        None => None,
                        // Both proposed at once: the lower device ID's proposal wins. Ours
                        // reaches the peer too, and it gives way to it.
                        Some(link)
                            if link.phase == LinkPhase::Proposed && id < self.id.as_str() =>
                        {
                            None
                        }
                        Some(link) if link.phase == LinkPhase::Proposed => return Ok(()),
                        Some(_) => Some("a link is already being set up"),
                    }
                };
                if let Some(reason) = refusal {
                    // Permissions can change while a proposal is in flight: refuse, do not
                    // disconnect.
                    session.send(Body::LinkClose(proto::LinkClose {
                        link_id: propose.link_id,
                        reason: reason.into(),
                    }))?;
                    return Ok(());
                }
                // Our own proposal (if any) gives way; keep what it was for.
                let (keep, display) = self
                    .links
                    .remove(id)
                    .map(|own| (own.keep, own.display))
                    .unwrap_or_default();
                session.send(Body::LinkAccept(proto::LinkAccept {
                    link_id: propose.link_id.clone(),
                }))?;
                self.links.insert(
                    id.to_owned(),
                    LinkState {
                        link_id: propose.link_id,
                        role: expected,
                        phase: LinkPhase::Preparing,
                        ssid: propose.ssid,
                        passphrase: propose.passphrase,
                        started: Instant::now(),
                        keep,
                        platform: false,
                        token: None,
                        frequency_mhz: 0,
                        host_address: None,
                        display,
                        idle_since: None,
                    },
                );
                if expected == LinkRole::Host {
                    self.request_platform(id);
                }
            }
            Body::LinkAccept(accept) => {
                let Some(link) = self.links.get_mut(id) else {
                    return Ok(());
                };
                if link.link_id != accept.link_id || link.phase != LinkPhase::Proposed {
                    return Ok(());
                }
                link.phase = LinkPhase::Preparing;
                if link.role == LinkRole::Host {
                    self.request_platform(id);
                }
            }
            Body::LinkHostReady(ready) => {
                let Some(link) = self.links.get_mut(id) else {
                    return Ok(());
                };
                if link.link_id != ready.link_id {
                    return Ok(());
                }
                ensure!(
                    link.role == LinkRole::Join && link.phase == LinkPhase::Preparing,
                    "unexpected link host message"
                );
                let ip: IpAddr = ready.address.parse().context("invalid link address")?;
                let ip = ip.to_canonical();
                ensure!(
                    !ip.is_unspecified()
                        && !ip.is_multicast()
                        && !matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local()),
                    "invalid link address"
                );
                let port = u16::try_from(ready.port)
                    .ok()
                    .filter(|p| *p != 0)
                    .context("invalid link port")?;
                ensure!(valid_token(&ready.token), "invalid link token");
                ensure!(ready.frequency_mhz <= 100_000, "invalid link frequency");
                link.host_address = Some(SocketAddr::new(ip, port));
                link.token = Some(ready.token);
                link.frequency_mhz = ready.frequency_mhz;
                link.phase = LinkPhase::Joining;
                self.request_platform(id);
            }
            Body::LinkClose(close) => {
                if self
                    .links
                    .get(id)
                    .is_some_and(|l| l.link_id == close.link_id)
                {
                    let reason: String = close.reason.chars().take(200).collect();
                    let reason = if reason.is_empty() {
                        "stopped by the other device".to_owned()
                    } else {
                        reason
                    };
                    self.end_link(id, &reason, false, true);
                }
            }
            _ => bail!("not a link message"),
        }
        Ok(())
    }
    /// Asks the platform to bring up its side of the link.
    fn request_platform(&mut self, id: &str) {
        let link = self.links.get_mut(id).unwrap();
        link.platform = true;
        let event = CoreEvent::LinkRequested {
            device_id: id.to_owned(),
            link_id: link.link_id.clone(),
            role: link.role,
            ssid: link.ssid.clone(),
            passphrase: link.passphrase.clone(),
            frequency_mhz: link.frequency_mhz,
        };
        self.reliable_event(event);
    }
    fn link_by_id(&self, link_id: &str) -> Option<String> {
        self.links
            .iter()
            .find(|(_, l)| l.link_id == link_id)
            .map(|(id, _)| id.clone())
    }
    /// Host platform: the group is up.
    pub(super) fn link_prepared(
        &mut self,
        link_id: &str,
        address: &str,
        frequency_mhz: u32,
    ) -> Result<()> {
        let id = self.link_by_id(link_id).context("unknown link")?;
        let link = &self.links[&id];
        ensure!(
            link.role == LinkRole::Host && link.phase == LinkPhase::Preparing,
            "the link is not waiting for a group"
        );
        let ip: IpAddr = address
            .parse()
            .context("link address must be an IP address")?;
        let token = random_token()?;
        let port = self.endpoint.local_addr()?.port();
        let message = Body::LinkHostReady(proto::LinkHostReady {
            link_id: link_id.to_owned(),
            address: ip.to_canonical().to_string(),
            port: port.into(),
            frequency_mhz,
            token: token.clone(),
        });
        if let Err(error) = self
            .sessions
            .get(&id)
            .context("device disconnected")
            .and_then(|s| s.send(message))
        {
            self.end_link(&id, &format!("{error:#}"), true, true);
            return Ok(());
        }
        let link = self.links.get_mut(&id).unwrap();
        link.token = Some(token);
        link.frequency_mhz = frequency_mhz;
        link.phase = LinkPhase::Connecting;
        Ok(())
    }
    /// Joining platform: this device is in the group; dial the host over it.
    pub(super) fn link_joined(&mut self, link_id: &str) -> Result<()> {
        let id = self.link_by_id(link_id).context("unknown link")?;
        let link = &self.links[&id];
        ensure!(
            link.role == LinkRole::Join && link.phase == LinkPhase::Joining,
            "the link is not waiting to join"
        );
        let address = link.host_address.unwrap();
        let token = link.token.clone().unwrap();
        let connecting = match self.endpoint.connect(address, "lava-connect.local") {
            Ok(connecting) => connecting,
            Err(error) => {
                self.end_link(
                    &id,
                    &format!("cannot dial over the link: {error}"),
                    true,
                    true,
                );
                return Ok(());
            }
        };
        self.links.get_mut(&id).unwrap().phase = LinkPhase::Connecting;
        let hello = proto::DeviceInfo {
            link_token: token.clone(),
            ..self.hello.clone()
        };
        let tx = self.network_tx.clone();
        let link_id = link_id.to_owned();
        tokio::spawn(async move {
            let result = async {
                let connection = tokio::time::timeout(Duration::from_secs(10), connecting)
                    .await
                    .context("connection over the link timed out")??;
                serve_connection(
                    connection,
                    hello,
                    Some(id.clone()),
                    true,
                    None,
                    Some(token),
                    tx.clone(),
                )
                .await
            }
            .await;
            if let Err(error) = result {
                let _ = tx
                    .send(NetworkEvent::LinkDialFailed {
                        id,
                        link_id,
                        error: format!("{error:#}"),
                    })
                    .await;
            }
        });
        Ok(())
    }
    /// Platform: the link failed or went down.
    pub(super) fn link_failed(&mut self, link_id: &str, reason: &str) {
        if let Some(id) = self.link_by_id(link_id) {
            let reason: String = reason.chars().take(200).collect();
            self.end_link(&id, &reason, true, true);
        }
    }
    /// Classifies a new connection by the link token it presented.
    pub(super) fn link_session(&self, session: &Session) -> LinkSession {
        let Some(token) = &session.link_token else {
            return LinkSession::Plain;
        };
        match self.links.get(&session.id) {
            Some(link)
                if link.phase == LinkPhase::Connecting && link.token.as_ref() == Some(token) =>
            {
                LinkSession::Link
            }
            _ => LinkSession::Stale,
        }
    }
    /// The connection over the link replaced the LAN one.
    pub(super) fn link_up(&mut self, id: &str) {
        let Some(link) = self.links.get_mut(id) else {
            return;
        };
        link.phase = LinkPhase::Up;
        link.token = None;
        link.idle_since = None;
        // mDNS may also find the peer at its address on the link; never redial that later.
        if let Some(session) = self.sessions.get(id) {
            let ip = session.connection.remote_address().ip().to_canonical();
            if !self.link_ips.contains(&ip) {
                self.link_ips.push_back(ip);
                while self.link_ips.len() > 32 {
                    self.link_ips.pop_front();
                }
            }
        }
    }
    /// Ends the link with `id`. `notify_peer`: tell the peer over the current connection.
    /// `failed`: an automatic attempt failed (backs off) or a user-started one did (reported).
    pub(super) fn end_link(&mut self, id: &str, reason: &str, notify_peer: bool, failed: bool) {
        let Some(link) = self.links.remove(id) else {
            return;
        };
        tracing::info!(%reason, "Wi-Fi Direct link ended");
        if notify_peer && let Some(session) = self.sessions.get(id) {
            let _ = session.send(Body::LinkClose(proto::LinkClose {
                link_id: link.link_id.clone(),
                reason: reason.chars().take(200).collect(),
            }));
        }
        if link.platform {
            self.reliable_event(CoreEvent::LinkReleased {
                device_id: id.to_owned(),
                link_id: link.link_id.clone(),
                reason: reason.to_owned(),
            });
        }
        if failed && link.phase != LinkPhase::Up {
            if link.keep {
                self.error(format!("Wi-Fi Direct failed: {reason}"));
            } else {
                self.link_backoff
                    .insert(id.to_owned(), Instant::now() + LINK_BACKOFF);
            }
        }
        // The connection over the link goes with it; the usual reconnect finds the LAN.
        if link.phase == LinkPhase::Up
            && self.sessions.get(id).is_some_and(|s| s.direct)
            && let Some(session) = self.sessions.remove(id)
        {
            if notify_peer {
                // Let the LinkClose reach the peer before the connection goes.
                Box::new(session).close_soon();
            } else {
                session.close();
            }
        }
        // A second-screen request that waited for the link goes over the LAN instead.
        if let Some((session_id, params)) = link.display {
            self.send_display_request(id, session_id, params);
        }
    }
    /// Timeouts, revoked permissions, idle links and second-screen requests waiting for one.
    pub(super) fn reconcile_links(&mut self) {
        let now = Instant::now();
        let mut ended = Vec::new();
        let mut ready_displays = Vec::new();
        for (id, link) in &mut self.links {
            let session = self.sessions.get(id);
            let allowed = self
                .trust
                .devices
                .get(id)
                .is_some_and(|t| t.allowed.contains(&WIFI_DIRECT));
            if !allowed {
                ended.push((id.clone(), "Wi-Fi Direct is no longer allowed", false));
            } else if link.phase != LinkPhase::Up && now - link.started > LINK_SETUP_TIMEOUT {
                ended.push((id.clone(), "Wi-Fi Direct setup timed out", true));
            } else if session.is_none() && link.phase != LinkPhase::Connecting {
                // The connection the link was negotiated over (or the link itself) is gone.
                ended.push((id.clone(), "disconnected", link.phase != LinkPhase::Up));
            } else if link.phase == LinkPhase::Up
                && let Some(session) = session
            {
                if link.display.is_some() && session.remote_ready {
                    ready_displays.push(id.clone());
                }
                let busy = link.keep || link.display.is_some() || session.display.is_some();
                if busy {
                    link.idle_since = None;
                } else if now - *link.idle_since.get_or_insert(now) > LINK_IDLE {
                    ended.push((id.clone(), "idle", false));
                }
            }
        }
        for (id, reason, failed) in ended {
            self.end_link(&id, reason, true, failed);
        }
        for id in ready_displays {
            if let Some((session_id, params)) =
                self.links.get_mut(&id).and_then(|l| l.display.take())
            {
                self.send_display_request(&id, session_id, params);
            }
        }
    }
    /// Releases every platform link, e.g. when the core stops.
    pub(super) fn release_links(&mut self) {
        let ids: Vec<String> = self.links.keys().cloned().collect();
        for id in ids {
            self.end_link(&id, "service stopped", true, false);
        }
    }
}

/// Network name and passphrase for a new group. Android requires `DIRECT-xy` names.
fn credentials() -> Result<(String, String)> {
    Ok((
        format!("DIRECT-{}-{}", random_text(2)?, random_text(8)?),
        random_text(20)?,
    ))
}
fn random_token() -> Result<String> {
    let mut bytes = [0u8; 16];
    SysRng
        .try_fill_bytes(&mut bytes)
        .context("cannot generate link token")?;
    Ok(hex::encode(bytes))
}
/// `len` characters from a 32-letter alphabet (5 bits each, no ambiguous letters).
fn random_text(len: usize) -> Result<String> {
    const ALPHABET: &[u8; 32] = b"abcdefghjkmnpqrstuvwxyz23456789A";
    let mut bytes = vec![0u8; len];
    SysRng
        .try_fill_bytes(&mut bytes)
        .context("cannot generate link credentials")?;
    Ok(bytes
        .iter()
        .map(|b| ALPHABET[usize::from(b & 31)] as char)
        .collect())
}
/// Android accepts `DIRECT-` plus two letters or digits, at most 32 bytes in all.
pub(super) fn valid_ssid(ssid: &str) -> bool {
    let bytes = ssid.as_bytes();
    bytes.len() <= 32
        && bytes.len() >= 9
        && ssid.starts_with("DIRECT-")
        && bytes[7..9].iter().all(u8::is_ascii_alphanumeric)
        && bytes.iter().all(|b| b.is_ascii_graphic())
}
/// WPA2 passphrase: 8–63 printable ASCII characters.
pub(super) fn valid_passphrase(passphrase: &str) -> bool {
    (8..=63).contains(&passphrase.len()) && passphrase.bytes().all(|b| (0x20..=0x7e).contains(&b))
}
pub(super) fn valid_token(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_credentials_are_valid_for_android_and_wpa2() {
        for _ in 0..64 {
            let (ssid, passphrase) = credentials().unwrap();
            assert!(valid_ssid(&ssid), "{ssid}");
            assert!(valid_passphrase(&passphrase), "{passphrase}");
            assert!(valid_token(&random_token().unwrap()));
        }
        assert_ne!(credentials().unwrap(), credentials().unwrap());
    }

    #[test]
    fn link_credentials_are_validated() {
        assert!(valid_ssid("DIRECT-ab"));
        assert!(valid_ssid("DIRECT-a2-xyz"));
        assert!(!valid_ssid("DIRECT-a"));
        assert!(!valid_ssid("DIRECT--b-xyz"));
        assert!(!valid_ssid("direct-ab-xyz"));
        assert!(!valid_ssid("DIRECT-ab-has space"));
        assert!(!valid_ssid(&format!("DIRECT-ab-{}", "x".repeat(30))));
        assert!(valid_passphrase("12345678"));
        assert!(!valid_passphrase("1234567"));
        assert!(!valid_passphrase(&"x".repeat(64)));
        assert!(!valid_passphrase("tab\there!"));
        assert!(!valid_token("ABCDEF0123456789abcdef0123456789"));
        assert!(!valid_token("abc"));
    }
}
