// SPDX-License-Identifier: GPL-3.0-or-later
//! Clipboard sharing: sending and receiving text and PNG items, echo suppression, and the
//! clipboard groups that decide which peers share them. See docs/groups.md.
use super::*;

impl Actor {
    pub(super) fn add_group(&mut self, group_id: String, name: String) -> Result<()> {
        validate_group_id(&group_id)?;
        validate_group_name(&name)?;
        ensure!(self.trust.groups.len() < 16, "too many groups (maximum 16)");
        ensure!(
            !self.trust.groups.iter().any(|g| g.id == group_id),
            "group already exists; select it instead"
        );
        let old = self.trust.clone();
        self.trust.groups.push(ClipboardGroup {
            id: group_id.clone(),
            name,
            members: Vec::new(),
        });
        self.trust.active_group_id = group_id;
        self.save_groups(old)
    }

    fn save_groups(&mut self, old: TrustStore) -> Result<()> {
        if let Err(error) = self.trust.save(&self.config.storage_dir) {
            self.trust = old;
            return Err(error);
        }
        // Suppression history remains across switches: never echo the old group's
        // system clipboard into a newly selected group.
        for (id, session) in &self.sessions {
            if self.trust.devices.contains_key(id) {
                // Close on failure so the peer cannot retain obsolete grants.
                if session
                    .send(Body::Ready(ready_for(
                        &self.trust,
                        id,
                        &session.info,
                        self.config.data_sync,
                    )))
                    .is_err()
                {
                    session.close();
                }
            }
        }
        Ok(())
    }

    pub(super) fn select_group(&mut self, group_id: String) -> Result<()> {
        ensure!(
            self.trust.groups.iter().any(|g| g.id == group_id),
            "unknown group"
        );
        let old = self.trust.clone();
        self.trust.active_group_id = group_id;
        self.save_groups(old)
    }

    pub(super) fn delete_group(&mut self, group_id: String) -> Result<()> {
        ensure!(group_id != DEFAULT_GROUP_ID, "cannot delete default group");
        ensure!(
            self.trust.groups.iter().any(|g| g.id == group_id),
            "unknown group"
        );
        let old = self.trust.clone();
        self.trust.groups.retain(|g| g.id != group_id);
        if self.trust.active_group_id == group_id {
            self.trust.active_group_id = DEFAULT_GROUP_ID.into();
        }
        self.save_groups(old)
    }

    pub(super) fn set_group_member(
        &mut self,
        group_id: String,
        device_id: String,
        enabled: bool,
    ) -> Result<()> {
        ensure!(
            self.trust.devices.contains_key(&device_id),
            "device is not trusted"
        );
        let old = self.trust.clone();
        let group = self
            .trust
            .groups
            .iter_mut()
            .find(|g| g.id == group_id)
            .context("unknown group")?;
        group.members.retain(|id| id != &device_id);
        if enabled {
            group.members.push(device_id);
        }
        self.save_groups(old)
    }

    pub(super) fn mark_clipboard_applied(&mut self, content_hash: String) -> Result<()> {
        let hash = hex::decode(content_hash)?;
        ensure!(hash.len() == 32, "invalid clipboard hash");
        // Android may apply an event hours after receipt. Refresh echo
        // suppression at actual platform application, not just arrival.
        self.hashes.retain(|(old, _)| *old != hash);
        self.hashes.push_back((hash, Instant::now()));
        while self.hashes.len() > 256 {
            self.hashes.pop_front();
        }
        Ok(())
    }

    pub(super) fn send_clipboard(&mut self, mime_type: String, data: Vec<u8>) -> Result<()> {
        let capability = validate_clipboard(&mime_type, &data)?;
        let hash = clipboard_hash(&mime_type, &data);
        if self
            .hashes
            .iter()
            .any(|(h, seen)| *h == hash && seen.elapsed() < Duration::from_secs(30))
        {
            return Ok(());
        }
        let payload = proto::ClipboardPayload {
            id: uuid::Uuid::new_v4().to_string(),
            origin_device_id: self.id.clone(),
            content_hash: hash.clone(),
            mime_type,
            data,
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_millis() as i64,
            group_id: if self.trust.active_group_id == DEFAULT_GROUP_ID {
                String::new()
            } else {
                self.trust.active_group_id.clone()
            },
        };
        let mut sent = false;
        let mut failures = 0;
        for (id, session) in &self.sessions {
            if self
                .trust
                .devices
                .get(id)
                .is_some_and(|t| t.allowed.contains(&capability))
                && session.remote_ready
                && session.pairing.is_none()
                && session.info.capabilities.contains(&capability)
                && session.remote_allowed.contains(&capability)
                && self.trust.member(id)
                && group_compatible(session, &self.trust.active_group_id)
            {
                // A slow/offline peer must not prevent delivery to healthy members.
                match session.send(Body::Clipboard(payload.clone())) {
                    Ok(()) => sent = true,
                    Err(_) => failures += 1,
                }
            }
        }
        if sent {
            self.remember(hash, payload.id);
        }
        ensure!(
            failures == 0,
            "clipboard delivery failed for {failures} peer(s)"
        );
        Ok(())
    }

    /// A clipboard item from a peer on the control stream. An error closes the session.
    pub(super) fn receive_clipboard(
        &mut self,
        id: &str,
        payload: proto::ClipboardPayload,
    ) -> Result<()> {
        let session = &self.sessions[id];
        let capability = validate_clipboard(&payload.mime_type, &payload.data)?;
        ensure!(
            self.trust
                .devices
                .get(id)
                .is_some_and(|t| t.allowed.contains(&capability))
                && session.remote_ready
                && session.pairing.is_none()
                && session.info.capabilities.contains(&capability),
            "unauthorized clipboard message"
        );
        let group_id = if payload.group_id.is_empty() {
            DEFAULT_GROUP_ID
        } else {
            payload.group_id.as_str()
        };
        validate_group_id(group_id)?;
        // Normal config changes can race in-flight frames. Drop
        // those without changing trust or remembering their hash.
        if group_id != self.trust.active_group_id
            || !self.trust.member(id)
            || !group_compatible(session, group_id)
        {
            return Ok(());
        }
        ensure!(payload.origin_device_id == id, "invalid clipboard origin");
        ensure!(
            uuid::Uuid::parse_str(&payload.id).is_ok(),
            "invalid clipboard ID"
        );
        ensure!(
            payload.content_hash == clipboard_hash(&payload.mime_type, &payload.data),
            "clipboard checksum mismatch"
        );
        if !self.ids.contains(&payload.id)
            && !self.hashes.iter().any(|(h, seen)| {
                *h == payload.content_hash && seen.elapsed() < Duration::from_secs(30)
            })
        {
            self.events
                .try_send(CoreEvent::ClipboardReceived {
                    device_id: id.to_owned(),
                    group_id: group_id.to_owned(),
                    mime_type: payload.mime_type,
                    data: payload.data,
                    content_hash: hex::encode(&payload.content_hash),
                })
                .map_err(|_| anyhow::anyhow!("clipboard receiver is busy"))?;
            self.hashes
                .push_back((payload.content_hash, Instant::now()));
            self.ids.push_back(payload.id);
            while self.hashes.len() > 256 {
                self.hashes.pop_front();
            }
            while self.ids.len() > 256 {
                self.ids.pop_front();
            }
        }
        Ok(())
    }

    fn remember(&mut self, hash: Vec<u8>, id: String) {
        self.hashes.push_back((hash, Instant::now()));
        self.ids.push_back(id);
        while self.hashes.len() > 256 {
            self.hashes.pop_front();
        }
        while self.ids.len() > 256 {
            self.ids.pop_front();
        }
    }
}

pub(super) fn group_compatible(session: &Session, group_id: &str) -> bool {
    session.remote_ready
        && remote_group_matches(
            session.remote_groups_supported,
            &session.remote_groups,
            group_id,
        )
}

fn remote_group_matches(supported: bool, groups: &[String], group_id: &str) -> bool {
    if supported {
        groups.iter().any(|id| id == group_id)
    } else {
        group_id == DEFAULT_GROUP_ID
    }
}

pub fn clipboard_hash(mime: &str, data: &[u8]) -> Vec<u8> {
    let mut hash = Sha256::new();
    hash.update(mime.as_bytes());
    hash.update([0]);
    hash.update(data);
    hash.finalize().to_vec()
}
fn validate_clipboard(mime: &str, data: &[u8]) -> Result<i32> {
    ensure!(
        data.len() <= proto::MAX_CLIPBOARD_BYTES,
        "clipboard exceeds 8 MiB limit"
    );
    match mime {
        "text/plain" => {
            std::str::from_utf8(data).context("clipboard is not UTF-8")?;
            Ok(1)
        }
        "image/png" => {
            ensure!(
                data.len() >= 45 && data.starts_with(b"\x89PNG\r\n\x1a\n"),
                "clipboard is not PNG"
            );
            ensure!(
                data[8..12] == 13u32.to_be_bytes() && &data[12..16] == b"IHDR",
                "invalid PNG header"
            );
            let width = u32::from_be_bytes(data[16..20].try_into()?);
            let height = u32::from_be_bytes(data[20..24].try_into()?);
            ensure!(
                width > 0 && height > 0 && u64::from(width) * u64::from(height) <= 16_000_000,
                "PNG exceeds 16 megapixels"
            );
            ensure!(
                &data[data.len() - 12..] == b"\x00\x00\x00\x00IEND\xae\x42\x60\x82",
                "incomplete PNG"
            );
            Ok(2)
        }
        _ => bail!("unsupported clipboard MIME type"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_peers_only_match_default_and_new_peers_require_explicit_group() {
        let custom = uuid::Uuid::new_v4().to_string();
        assert!(remote_group_matches(false, &[], DEFAULT_GROUP_ID));
        assert!(!remote_group_matches(false, &[], &custom));
        assert!(!remote_group_matches(true, &[], DEFAULT_GROUP_ID));
        assert!(!remote_group_matches(
            true,
            &[DEFAULT_GROUP_ID.into()],
            &custom
        ));
        assert!(remote_group_matches(
            true,
            std::slice::from_ref(&custom),
            &custom
        ));
    }
    #[test]
    fn applying_delayed_clipboard_refreshes_echo_window() {
        let dir = crate::test_directory();
        let identity = Identity::load(dir.path(), None).unwrap();
        let config = CoreConfig {
            storage_dir: dir.path().into(),
            device_name: "Delayed clipboard test".into(),
            platform: "linux".into(),
            listen_port: 0,
            storage_key: None,
            discovery: false,
            wifi_direct: Default::default(),
            data_sync: false,
        };
        let (events, _rx) = mpsc::sync_channel(8);
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut actor = Actor::new(
                config,
                identity,
                TrustStore::default(),
                Arc::new(Mutex::new(Snapshot::default())),
                events,
                DisplayRegistry::default(),
                SyncRegistry::default(),
            )
            .unwrap();
            let hash = clipboard_hash("text/plain", b"queued while Android is backgrounded");
            actor
                .hashes
                .push_back((hash.clone(), Instant::now() - Duration::from_secs(60)));
            assert!(actor.hashes[0].1.elapsed() > Duration::from_secs(30));
            actor
                .command(Command::MarkClipboardApplied {
                    content_hash: hex::encode(&hash),
                })
                .unwrap();
            assert_eq!(actor.hashes.len(), 1);
            assert_eq!(actor.hashes[0].0, hash);
            assert!(actor.hashes[0].1.elapsed() < Duration::from_secs(1));
            assert!(
                actor
                    .command(Command::MarkClipboardApplied {
                        content_hash: "ab".into()
                    })
                    .is_err()
            );
        });
    }
    #[test]
    fn untrusted_tls_peer_cannot_send_clipboard_even_after_claiming_ready() {
        let dir = crate::test_directory();
        let victim = CoreHandle::start(CoreConfig {
            storage_dir: dir.path().join("victim"),
            device_name: "Victim".into(),
            platform: "linux".into(),
            listen_port: 0,
            storage_key: None,
            discovery: false,
            wifi_direct: Default::default(),
            data_sync: false,
        })
        .unwrap();
        let identity = Identity::load(&dir.path().join("attacker"), None).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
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
                capabilities: vec![1, 2],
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
            write_frame(
                &mut send,
                &proto::Envelope {
                    body: Some(Body::Ready(proto::Ready {
                        allowed: vec![1, 2],
                        ..Default::default()
                    })),
                },
            )
            .await
            .unwrap();
            let data = b"must never be delivered".to_vec();
            let payload = proto::ClipboardPayload {
                id: uuid::Uuid::new_v4().to_string(),
                origin_device_id: identity.id(),
                content_hash: clipboard_hash("text/plain", &data),
                mime_type: "text/plain".into(),
                data,
                timestamp: 0,
                group_id: String::new(),
            };
            write_frame(
                &mut send,
                &proto::Envelope {
                    body: Some(Body::Clipboard(payload)),
                },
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
                    .any(|event| matches!(event, CoreEvent::ClipboardReceived { .. }))
            );
            assert!(victim.snapshot().devices.iter().all(|d| !d.trusted));
            endpoint.close(0u8.into(), b"test done");
        });
    }

    #[test]
    fn payload_validation_and_domain_separated_hash() {
        assert!(validate_clipboard("text/plain", b"hello").is_ok());
        assert!(validate_clipboard("text/plain", &[255]).is_err());
        assert!(validate_clipboard("image/png", b"not png").is_err());
        assert!(validate_clipboard("text/html", b"hello").is_err());
        assert!(
            validate_clipboard("text/plain", &vec![0; proto::MAX_CLIPBOARD_BYTES + 1]).is_err()
        );
        assert_ne!(
            clipboard_hash("text/plain", b"same"),
            clipboard_hash("image/png", b"same")
        );
    }
}
