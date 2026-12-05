// SPDX-License-Identifier: GPL-3.0-or-later
#![deny(unsafe_op_in_unsafe_fn)]
mod display;
mod identity;
mod runtime;
mod security;
pub use display::{
    CODEC_H264, DISPLAY_HOST, DISPLAY_SINK, DisplayChannel, DisplayRequestParams, DisplayRole,
    Feedback, InputEvent, InputKind, RecvError, SendError, VideoFrame,
};
pub use runtime::{CoreConfig, CoreHandle};

pub const DEFAULT_GROUP_ID: &str = "00000000-0000-0000-0000-000000000000";
/// UDP port the apps listen on unless the user picks another one. `0` means a random port.
pub const DEFAULT_PORT: u16 = 45893;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClipboardGroup {
    pub id: String,
    pub name: String,
    pub members: Vec<String>,
}

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub state: String, // available, connecting, pairing, connected, offline
    pub trusted: bool,
    pub pairing_code: Option<String>,
    pub text_enabled: bool,
    pub image_enabled: bool,
    pub sync_in_group: bool,
    pub group_compatible: bool,
    /// This device and the peer have complementary second-screen roles (known while connected).
    #[serde(default)]
    pub display_supported: bool,
    /// The local user allows second screen with this peer.
    #[serde(default)]
    pub display_enabled: bool,
    /// Both sides allow it and the peer is connected: a session can start now.
    #[serde(default)]
    pub display_ready: bool,
    /// `idle`, `requesting` or `active`.
    #[serde(default)]
    pub display_state: String,
    /// How the peer is reached while connected (`lan`), empty otherwise. Leaves room for
    /// other links such as Wi-Fi Direct.
    #[serde(default)]
    pub link: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub device_id: String,
    pub device_name: String,
    pub running: bool,
    pub devices: Vec<Device>,
    pub error: Option<String>,
    pub active_group_id: String,
    pub groups: Vec<ClipboardGroup>,
    /// UDP port the QUIC endpoint is bound to.
    pub listen_port: u16,
    /// This device's `ip:port` addresses (IPv4 first, then routable IPv6 in brackets), for
    /// entering on another device.
    pub addresses: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoreEvent {
    Changed,
    ClipboardReceived {
        device_id: String,
        group_id: String,
        mime_type: String,
        data: Vec<u8>,
        content_hash: String,
    },
    Error {
        message: String,
    },
    /// Host: a sink asks for a virtual display. Answer with `AcceptDisplay` or `RejectDisplay`.
    DisplayRequested {
        device_id: String,
        session_id: String,
        #[serde(flatten)]
        params: DisplayRequestParams,
    },
    /// The display stream is set up; take it with `CoreHandle::take_display(session_id)`.
    DisplayStarted {
        device_id: String,
        session_id: String,
        role: DisplayRole,
        width: u32,
        height: u32,
        refresh_hz: u32,
        codec: String,
    },
    DisplayStopped {
        device_id: String,
        session_id: String,
        reason: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    CreateGroup {
        name: String,
    },
    JoinGroup {
        group_id: String,
        name: String,
    },
    SelectGroup {
        group_id: String,
    },
    DeleteGroup {
        group_id: String,
    },
    SetGroupMember {
        group_id: String,
        device_id: String,
        enabled: bool,
    },
    MarkClipboardApplied {
        content_hash: String,
    },
    ConnectAddress {
        device_id: String,
        address: String,
    },
    /// Connect to an IPv4 or IPv6 address, with or without a port (`1.2.3.4`, `1.2.3.4:5`,
    /// `2001:db8::1`, `[2001:db8::1]:5`, `fe80::1%wlan0`), and start pairing. The peer's identity
    /// is learned from its TLS certificate; pairing still needs both confirmations.
    AddAddress {
        address: String,
    },
    Pair {
        device_id: String,
    },
    ConfirmPair {
        device_id: String,
        pairing_code: String,
    },
    CancelPair {
        device_id: String,
    },
    Unpair {
        device_id: String,
    },
    SetCapability {
        device_id: String,
        capability: i32,
        enabled: bool,
    },
    SendClipboard {
        mime_type: String,
        data: Vec<u8>,
    },
    /// Sink: ask a connected host for a virtual display matching this screen.
    RequestDisplay {
        device_id: String,
        #[serde(flatten)]
        params: DisplayRequestParams,
    },
    /// Host: the virtual display is ready; the stream will have this size and rate.
    AcceptDisplay {
        device_id: String,
        session_id: String,
        width: u32,
        height: u32,
        refresh_hz: u32,
    },
    /// Host: refuse a request or end an accepted session (e.g. the virtual display could not
    /// be created, or the encoder failed). Only ends `session_id`: a session that has since
    /// replaced it is left alone.
    RejectDisplay {
        device_id: String,
        session_id: String,
        reason: String,
    },
    /// Either side: end the second-screen session with this peer.
    StopDisplay {
        device_id: String,
    },
}

pub fn greeting() -> &'static str {
    "Hello from Lava Connect Core"
}

#[cfg(test)]
pub(crate) fn test_directory() -> tempfile::TempDir {
    let preferred = std::path::Path::new("/tmp/opencode");
    if preferred.is_dir() {
        tempfile::tempdir_in(preferred)
    } else {
        tempfile::tempdir()
    }
    .unwrap()
}
