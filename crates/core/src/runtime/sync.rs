// SPDX-License-Identifier: GPL-3.0-or-later
//! Data sync: a per-device permission that an application on top of the core uses to sync its
//! own data with a peer, and the channels it does so over. The core decides who may open one and
//! how many; `crate::sync` moves the bytes, which mean nothing here. See docs/protocol.md.
use super::*;
use crate::sync::{self, SyncChannel, SyncClose, SyncControl, SyncPump};
use std::sync::Weak;

/// Capability: this device can carry data sync streams (per-device grant, off by default).
pub const DATA_SYNC: i32 = 8;

/// Channels per peer and direction: one in use, and one still delivering its last bytes.
const MAX_PER_PEER: usize = 2;
/// Channels with all peers together; each may buffer about 1.5 MB.
const MAX_CHANNELS: usize = 8;
/// How long a channel the peer opened waits for `take_sync`.
const TAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the peer's `Ready` may lag behind its `SyncOpen`: they are on different streams. The
/// grant known when the stream arrives may be an older one, about to be withdrawn and given again.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);

/// Shared by the actor and `CoreHandle`: the channels to take, and how many are in use.
#[derive(Clone, Default)]
pub(super) struct SyncRegistry(Arc<Mutex<SyncTable>>);
#[derive(Default)]
struct SyncTable {
    /// Channels nobody took yet.
    waiting: HashMap<String, (SyncChannel, Arc<Slot>)>,
    /// (device ID, opened by this device) of every channel in use.
    slots: Vec<(String, bool)>,
}
/// A channel's place in the limits, given back when its stream has ended and the application dropped
/// the channel: until then it may hold bytes that arrived. Dropping it locks the table.
pub(super) struct Slot {
    /// Weak, because the table holds slots itself.
    table: Weak<Mutex<SyncTable>>,
    key: (String, bool),
}
impl Drop for Slot {
    fn drop(&mut self) {
        let Some(table) = self.table.upgrade() else {
            return;
        };
        let slots = &mut table.lock().unwrap().slots;
        if let Some(index) = slots.iter().position(|key| *key == self.key) {
            slots.swap_remove(index);
        }
    }
}
impl SyncRegistry {
    fn reserve(&self, device_id: &str, outgoing: bool) -> Option<Slot> {
        let key = (device_id.to_owned(), outgoing);
        let slots = &mut self.0.lock().unwrap().slots;
        let used = slots.iter().filter(|other| **other == key).count();
        if used >= MAX_PER_PEER || slots.len() >= MAX_CHANNELS {
            return None;
        }
        slots.push(key.clone());
        Some(Slot {
            table: Arc::downgrade(&self.0),
            key,
        })
    }
    fn take(&self, channel_id: &str) -> Option<SyncChannel> {
        // The lock is released before the slot is dropped.
        let taken = self.0.lock().unwrap().waiting.remove(channel_id);
        taken.map(|(mut channel, slot)| {
            channel.keep(slot);
            channel
        })
    }
}

/// What `open_sync` hands to the actor.
pub(super) struct OpenSync {
    device_id: String,
    channel_id: String,
    pump: SyncPump,
    control: SyncControl,
    slot: Arc<Slot>,
}
/// A channel whose stream is, or was just, in use.
pub(super) struct ActiveSync {
    device_id: String,
    /// The connection it runs on; it does not follow the session to another one.
    serial: uuid::Uuid,
    control: SyncControl,
    task: tokio::task::JoinHandle<()>,
    opened: Instant,
}

impl CoreHandle {
    /// Opens a channel to a peer that is ready for data sync (`Device::data_sync_ready`). Returns
    /// at once, and bytes can be written right away; if the stream cannot be opened, or the peer
    /// refuses it, the channel closes.
    pub fn open_sync(&self, device_id: &str) -> Result<SyncChannel, SyncClose> {
        let ready = self
            .snapshot
            .lock()
            .unwrap()
            .devices
            .iter()
            .any(|d| d.id == device_id && d.data_sync_ready);
        if !ready {
            return Err(SyncClose::NotReady);
        }
        let slot = self.syncs.reserve(device_id, true).ok_or(SyncClose::Busy)?;
        let channel_id = uuid::Uuid::new_v4().to_string();
        let slot = Arc::new(slot);
        let (mut channel, pump, control) = sync::channel(channel_id.clone(), device_id.to_owned());
        channel.keep(slot.clone());
        let request = Request::OpenSync(Box::new(OpenSync {
            device_id: device_id.to_owned(),
            channel_id,
            pump,
            control,
            slot,
        }));
        self.commands.try_send(request).map_err(|e| match e {
            async_mpsc::error::TrySendError::Full(_) => SyncClose::Busy,
            async_mpsc::error::TrySendError::Closed(_) => SyncClose::Disconnected,
        })?;
        Ok(channel)
    }
    /// Takes the channel announced by `CoreEvent::SyncIncoming`; each can be taken once.
    pub fn take_sync(&self, channel_id: &str) -> Option<SyncChannel> {
        self.syncs.take(channel_id)
    }
}

impl Actor {
    /// Whether both sides allow data sync with this connected peer and both announced it.
    pub(super) fn sync_allowed(&self, id: &str, session: &Session) -> bool {
        self.sync_granted(id, session)
            && session.remote_ready
            && session.remote_allowed.contains(&DATA_SYNC)
    }
    /// The part of `sync_allowed` this device decides, or knows since the peer's Hello.
    fn sync_granted(&self, id: &str, session: &Session) -> bool {
        self.config.data_sync
            && self.trust.devices.get(id).is_some_and(|t| t.data_sync)
            && session.pairing.is_none()
            && session.info.capabilities.contains(&DATA_SYNC)
    }
    /// Opens a channel for the application, unless the permission went away since it asked.
    pub(super) fn open_sync(&mut self, request: OpenSync) {
        let OpenSync {
            device_id,
            channel_id,
            pump,
            control,
            slot,
        } = request;
        let Some(session) = self
            .sessions
            .get(&device_id)
            .filter(|s| self.sync_allowed(&device_id, s))
        else {
            control.cancel(SyncClose::NotReady);
            return;
        };
        let connection = session.connection.clone();
        let serial = session.serial;
        let id = channel_id.clone();
        let task = tokio::spawn(async move {
            let _slot = slot;
            pump.open(connection, id).await;
        });
        self.syncs.insert(
            channel_id,
            ActiveSync {
                device_id,
                serial,
                control,
                task,
                opened: Instant::now(),
            },
        );
    }
    /// The peer opened a channel.
    pub(super) fn sync_stream(
        &mut self,
        id: String,
        serial: uuid::Uuid,
        open: proto::SyncOpen,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    ) -> Result<()> {
        let Some(session) = self.sessions.get(&id).filter(|s| s.owns(serial)) else {
            sync::refuse(send, recv, SyncClose::Aborted);
            return Ok(());
        };
        // A trusted peer may have sent this before it heard that the user is pairing it again; that
        // is refused below.
        if !self.trust.devices.contains_key(&id) {
            session.close();
            bail!("unexpected data sync stream");
        }
        let channel_id = open.channel_id;
        if channel_id.len() != 36 || uuid::Uuid::parse_str(&channel_id).is_err() {
            session.close();
            bail!("invalid data sync channel");
        }
        // The permission can change while a stream is on its way: refuse, do not disconnect. The
        // peer's own permission may still be on its way too; `reconcile_syncs` waits for it.
        let refusal = if self.syncs.contains_key(&channel_id) {
            Some(SyncClose::Aborted)
        } else if !self.sync_granted(&id, session) {
            Some(SyncClose::NotAllowed)
        } else {
            None
        };
        if let Some(reason) = refusal {
            sync::refuse(send, recv, reason);
            return Ok(());
        }
        let Some(slot) = self.sync_registry.reserve(&id, false) else {
            sync::refuse(send, recv, SyncClose::Busy);
            return Ok(());
        };
        let connection = session.connection_of(serial).unwrap();
        let (channel, pump, control) = sync::channel(channel_id.clone(), id.clone());
        let slot = Arc::new(slot);
        let waiting = (channel, slot.clone());
        let task = tokio::spawn(async move {
            let _slot = slot;
            pump.accept(connection, send, recv).await;
        });
        self.sync_registry
            .0
            .lock()
            .unwrap()
            .waiting
            .insert(channel_id.clone(), waiting);
        self.syncs.insert(
            channel_id.clone(),
            ActiveSync {
                device_id: id.clone(),
                serial,
                control,
                task,
                opened: Instant::now(),
            },
        );
        self.reliable_event(CoreEvent::SyncIncoming {
            device_id: id,
            channel_id,
        });
        Ok(())
    }
    /// Ends channels that are no longer allowed or that nobody took, and forgets ended ones. A
    /// channel whose connection closed ends by itself.
    pub(super) fn reconcile_syncs(&mut self) {
        let mut syncs = std::mem::take(&mut self.syncs);
        syncs.retain(|channel_id, sync| {
            let waited = sync.opened.elapsed();
            let trusted = self.trust.devices.get(&sync.device_id);
            if !trusted.is_some_and(|t| t.data_sync) {
                // Also what arrived and was not taken yet.
                sync.control.cancel(SyncClose::NotAllowed);
                self.sync_registry.take(channel_id);
            }
            if sync.task.is_finished() {
                // An untaken channel whose peer has gone may still hold bytes; it waits its time.
                if waited > TAKE_TIMEOUT {
                    self.sync_registry.take(channel_id);
                    return false;
                }
                let table = self.sync_registry.0.lock().unwrap();
                return table.waiting.contains_key(channel_id);
            }
            if waited > TAKE_TIMEOUT
                && let Some(channel) = self.sync_registry.take(channel_id)
            {
                tracing::debug!("nobody took a data sync channel");
                channel.abort();
                return true;
            }
            let Some(session) = self
                .sessions
                .get(&sync.device_id)
                .filter(|s| s.owns(sync.serial))
            else {
                return true;
            };
            // A peer that withdraws the permission also ends the channel itself, at once, and says why.
            let allowed = self.sync_allowed(&sync.device_id, session)
                || (self.sync_granted(&sync.device_id, session) && waited < CONFIRM_TIMEOUT);
            if !allowed {
                sync.control.cancel(SyncClose::NotAllowed);
            }
            true
        });
        self.syncs = syncs;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_are_limited_per_peer_and_direction_and_in_total() {
        let registry = SyncRegistry::default();
        let first = registry.reserve("a", true).unwrap();
        let _second = registry.reserve("a", true).unwrap();
        assert!(registry.reserve("a", true).is_none());
        let mut others = vec![registry.reserve("a", false).unwrap()];
        drop(first);
        others.push(registry.reserve("a", true).unwrap());
        for peer in ["b", "c"] {
            others.push(registry.reserve(peer, true).unwrap());
            others.push(registry.reserve(peer, false).unwrap());
        }
        others.push(registry.reserve("d", true).unwrap());
        assert!(registry.reserve("d", false).is_none());
        others.pop();
        assert!(registry.reserve("d", false).is_some());
    }
}
