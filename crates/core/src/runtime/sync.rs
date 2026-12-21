// SPDX-License-Identifier: GPL-3.0-or-later
//! Data sync: a per-device permission that an application on top of the core uses to sync its
//! own data with a peer. The core only negotiates who may sync; see docs/protocol.md.
use super::*;

/// Capability: this device can carry data sync streams (per-device grant, off by default).
pub const DATA_SYNC: i32 = 8;

impl Actor {
    /// Whether both sides allow data sync with this connected peer and both announced it.
    pub(super) fn sync_allowed(&self, id: &str, session: &Session) -> bool {
        self.config.data_sync
            && self.trust.devices.get(id).is_some_and(|t| t.data_sync)
            && session.remote_ready
            && !session.pairing
            && session.info.capabilities.contains(&DATA_SYNC)
            && session.remote_allowed.contains(&DATA_SYNC)
    }
}
