// SPDX-License-Identifier: GPL-3.0-or-later
#![deny(unsafe_op_in_unsafe_fn)]
use base64::{Engine, engine::general_purpose::STANDARD};
use jni::{
    Env, EnvUnowned,
    errors::ErrorPolicy,
    objects::{JByteArray, JByteBuffer, JClass, JString},
    sys::{jboolean, jint, jlong, jstring},
};
use lava_core::{
    Command, CoreConfig, CoreEvent, CoreHandle, DisplayChannel, DisplayRole, InputEvent, InputKind,
    LinkRole, LinkSupport, RecvError,
};
use std::{
    collections::HashMap,
    os::fd::IntoRawFd,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};

static NEXT: AtomicI64 = AtomicI64::new(1);
struct Core {
    handle: CoreHandle,
    /// Channels taken with `syncTake` whose socket has closed since the last `events`.
    ended_syncs: Arc<Mutex<Vec<String>>>,
}
static HANDLES: OnceLock<Mutex<HashMap<i64, Core>>> = OnceLock::new();
fn registry() -> &'static Mutex<HashMap<i64, Core>> {
    HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
}

static DISPLAYS: OnceLock<Mutex<HashMap<i64, Arc<DisplayChannel>>>> = OnceLock::new();
fn displays() -> &'static Mutex<HashMap<i64, Arc<DisplayChannel>>> {
    DISPLAYS.get_or_init(|| Mutex::new(HashMap::new()))
}
/// Clones a display channel out of the registry so blocking calls do not hold its lock.
fn display(id: jlong) -> anyhow::Result<Arc<DisplayChannel>> {
    displays()
        .lock()
        .map_err(|_| anyhow::anyhow!("display registry poisoned"))?
        .get(&id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("invalid display handle"))
}

/// Size of one input record from `DisplayInput.kt`: kind, pointer id, button, padding (one
/// byte each), then x, y, scroll x, scroll y as little-endian f32.
const INPUT_RECORD: usize = 20;
/// Bytes before the frame data in `displayNextFrame`: pts (u64 LE) and flags (bit 0 keyframe).
const FRAME_HEADER: usize = 9;

fn decode_input(bytes: &[u8]) -> anyhow::Result<Vec<InputEvent>> {
    anyhow::ensure!(
        bytes.len().is_multiple_of(INPUT_RECORD) && bytes.len() <= INPUT_RECORD * 256,
        "invalid input batch"
    );
    bytes
        .as_chunks::<INPUT_RECORD>()
        .0
        .iter()
        .map(|r| {
            let float = |at: usize| f32::from_le_bytes(r[at..at + 4].try_into().unwrap());
            let kind = match r[0] {
                1 => InputKind::TouchDown,
                2 => InputKind::TouchMove,
                3 => InputKind::TouchUp,
                4 => InputKind::TouchCancel,
                5 => InputKind::PointerMove,
                6 => InputKind::ButtonDown,
                7 => InputKind::ButtonUp,
                8 => InputKind::Scroll,
                other => anyhow::bail!("unknown input kind {other}"),
            };
            Ok(InputEvent {
                kind,
                pointer_id: r[1] as u32,
                button: r[2] as u32,
                x: float(4),
                y: float(8),
                scroll_x: float(12),
                scroll_y: float(16),
            })
        })
        .collect()
}

fn string(env: &Env<'_>, value: JString<'_>) -> anyhow::Result<String> {
    anyhow::ensure!(!value.is_null(), "JNI string must not be null");
    Ok(value.try_to_string(env)?)
}
fn output(env: &mut Env<'_>, text: String) -> jni::errors::Result<jstring> {
    Ok(env.new_string(text)?.into_raw())
}

fn throw_illegal_state(env: &mut Env<'_>, message: impl AsRef<str>) -> jni::errors::Result<()> {
    if env.exception_check() {
        return Ok(());
    }
    match env.throw_new(
        jni::jni_str!("java/lang/IllegalStateException"),
        jni::strings::JNIString::new(message),
    ) {
        Ok(()) | Err(jni::errors::Error::JavaException) => Ok(()),
        Err(error) => Err(error),
    }
}

struct IllegalState;
impl<T: Default, E: std::fmt::Display> ErrorPolicy<T, E> for IllegalState {
    type Captures<'a: 'b, 'b> = ();
    fn on_error<'a: 'b, 'b>(env: &mut Env<'a>, _: &mut (), err: E) -> jni::errors::Result<T> {
        throw_illegal_state(env, err.to_string())?;
        Ok(T::default())
    }
    fn on_panic<'a: 'b, 'b>(
        env: &mut Env<'a>,
        _: &mut (),
        _: Box<dyn std::any::Any + Send>,
    ) -> jni::errors::Result<T> {
        throw_illegal_state(env, "native operation panicked")?;
        Ok(T::default())
    }
}

#[derive(serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AndroidEvent {
    Changed,
    Error {
        message: String,
    },
    ClipboardReceived {
        device_id: String,
        group_id: String,
        mime_type: String,
        data: String,
        content_hash: String,
    },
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
    LinkRequested {
        device_id: String,
        link_id: String,
        role: LinkRole,
        ssid: String,
        passphrase: String,
        frequency_mhz: u32,
    },
    LinkReleased {
        device_id: String,
        link_id: String,
        reason: String,
    },
    /// A peer opened a data sync channel; `syncTake` within 30 s.
    SyncIncoming {
        device_id: String,
        channel_id: String,
    },
    /// The core closed its end of a channel taken with `syncTake`.
    SyncEnded {
        channel_id: String,
    },
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lavacrafter_connect_nativecore_NativeCore_greeting<'local>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
) -> jstring {
    unowned
        .with_env(|env| output(env, lava_core::greeting().to_owned()))
        .resolve::<IllegalState>()
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lavacrafter_connect_nativecore_NativeCore_create<'local>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    dir: JString<'local>,
    name: JString<'local>,
    key: JString<'local>,
    port: jint,
    wifi_direct: jint,
    data_sync: jboolean,
) -> jlong {
    unowned
        .with_env(|env| -> anyhow::Result<jlong> {
            let config = CoreConfig {
                storage_dir: PathBuf::from(string(env, dir)?),
                device_name: string(env, name)?,
                platform: "android".into(),
                listen_port: u16::try_from(port)
                    .map_err(|_| anyhow::anyhow!("listen port must be 0–65535"))?,
                storage_key: Some(string(env, key)?),
                discovery: true,
                // Bits from WifiDirectLink: 1 = can create a group, 2 = can join one.
                wifi_direct: LinkSupport {
                    host: wifi_direct & 1 != 0,
                    join: wifi_direct & 2 != 0,
                },
                data_sync,
            };
            let core = Core {
                handle: CoreHandle::start(config)?,
                ended_syncs: Arc::default(),
            };
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            registry()
                .lock()
                .map_err(|_| anyhow::anyhow!("native handle registry poisoned"))?
                .insert(id, core);
            Ok(id)
        })
        .resolve::<IllegalState>()
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lavacrafter_connect_nativecore_NativeCore_stop<'local>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    id: jlong,
) {
    unowned
        .with_env(|_| -> anyhow::Result<()> {
            // Stopping waits for the core's thread; other calls must not wait for the lock meanwhile.
            let core = registry().lock().ok().and_then(|mut map| map.remove(&id));
            if let Some(mut core) = core {
                core.handle.stop();
            }
            Ok(())
        })
        .resolve::<IllegalState>();
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lavacrafter_connect_nativecore_NativeCore_command<'local>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    id: jlong,
    json: JString<'local>,
) {
    unowned
        .with_env(|env| -> anyhow::Result<()> {
            let json = string(env, json)?;
            anyhow::ensure!(
                json.len() <= 12 * 1024 * 1024,
                "JNI command exceeds size limit"
            );
            let value: serde_json::Value = serde_json::from_str(&json)?;
            let command = if value["type"] == "send_clipboard" {
                Command::SendClipboard {
                    mime_type: value["mime_type"]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("missing MIME"))?
                        .into(),
                    data: STANDARD.decode(
                        value["data"]
                            .as_str()
                            .ok_or_else(|| anyhow::anyhow!("expected base64 clipboard bytes"))?,
                    )?,
                }
            } else {
                serde_json::from_value(value)?
            };
            registry()
                .lock()
                .map_err(|_| anyhow::anyhow!("native handle registry poisoned"))?
                .get(&id)
                .ok_or_else(|| anyhow::anyhow!("invalid native handle"))?
                .handle
                .command(command)?;
            Ok(())
        })
        .resolve::<IllegalState>();
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lavacrafter_connect_nativecore_NativeCore_snapshot<'local>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    id: jlong,
) -> jstring {
    unowned
        .with_env(|env| -> anyhow::Result<jstring> {
            let mut map = registry()
                .lock()
                .map_err(|_| anyhow::anyhow!("native handle registry poisoned"))?;
            let core = map
                .get_mut(&id)
                .ok_or_else(|| anyhow::anyhow!("invalid native handle"))?;
            let snapshot = core.handle.snapshot();
            drop(map);
            Ok(output(env, serde_json::to_string(&snapshot)?)?)
        })
        .resolve::<IllegalState>()
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lavacrafter_connect_nativecore_NativeCore_events<'local>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    id: jlong,
) -> jstring {
    unowned
        .with_env(|env| -> anyhow::Result<jstring> {
            let map = registry()
                .lock()
                .map_err(|_| anyhow::anyhow!("native handle registry poisoned"))?;
            let core = map
                .get(&id)
                .ok_or_else(|| anyhow::anyhow!("invalid native handle"))?;
            let mut events = Vec::new();
            while let Some(event) = core.handle.next_event() {
                let clipboard = matches!(event, CoreEvent::ClipboardReceived { .. });
                events.push(event);
                if clipboard || events.len() == 8 {
                    break;
                }
            }
            let ended = std::mem::take(
                &mut *core
                    .ended_syncs
                    .lock()
                    .map_err(|_| anyhow::anyhow!("sync registry poisoned"))?,
            );
            drop(map);
            let events: Vec<_> = events
                .into_iter()
                .filter_map(|event| {
                    Some(match event {
                        CoreEvent::Changed => AndroidEvent::Changed,
                        CoreEvent::Error { message } => AndroidEvent::Error { message },
                        // Android only shows a second screen; it never hosts one.
                        CoreEvent::DisplayRequested { .. } => return None,
                        CoreEvent::SyncIncoming {
                            device_id,
                            channel_id,
                        } => AndroidEvent::SyncIncoming {
                            device_id,
                            channel_id,
                        },
                        CoreEvent::DisplayStarted {
                            device_id,
                            session_id,
                            role,
                            width,
                            height,
                            refresh_hz,
                            codec,
                        } => AndroidEvent::DisplayStarted {
                            device_id,
                            session_id,
                            role,
                            width,
                            height,
                            refresh_hz,
                            codec,
                        },
                        CoreEvent::DisplayStopped {
                            device_id,
                            session_id,
                            reason,
                        } => AndroidEvent::DisplayStopped {
                            device_id,
                            session_id,
                            reason,
                        },
                        CoreEvent::LinkRequested {
                            device_id,
                            link_id,
                            role,
                            ssid,
                            passphrase,
                            frequency_mhz,
                        } => AndroidEvent::LinkRequested {
                            device_id,
                            link_id,
                            role,
                            ssid,
                            passphrase,
                            frequency_mhz,
                        },
                        CoreEvent::LinkReleased {
                            device_id,
                            link_id,
                            reason,
                        } => AndroidEvent::LinkReleased {
                            device_id,
                            link_id,
                            reason,
                        },
                        CoreEvent::ClipboardReceived {
                            device_id,
                            group_id,
                            mime_type,
                            data,
                            content_hash,
                        } => AndroidEvent::ClipboardReceived {
                            device_id,
                            group_id,
                            mime_type,
                            data: STANDARD.encode(data),
                            content_hash,
                        },
                    })
                })
                .chain(
                    ended
                        .into_iter()
                        .map(|channel_id| AndroidEvent::SyncEnded { channel_id }),
                )
                .collect();
            Ok(output(env, serde_json::to_string(&events)?)?)
        })
        .resolve::<IllegalState>()
}

/// Takes the channel of a started display session; returns 0 if it is gone.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lavacrafter_connect_nativecore_NativeCore_displayOpen<'local>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    id: jlong,
    session_id: JString<'local>,
) -> jlong {
    unowned
        .with_env(|env| -> anyhow::Result<jlong> {
            let session_id = string(env, session_id)?;
            let channel = registry()
                .lock()
                .map_err(|_| anyhow::anyhow!("native handle registry poisoned"))?
                .get(&id)
                .ok_or_else(|| anyhow::anyhow!("invalid native handle"))?
                .handle
                .take_display(&session_id);
            let Some(channel) = channel else {
                return Ok(0);
            };
            let handle = NEXT.fetch_add(1, Ordering::Relaxed);
            displays()
                .lock()
                .map_err(|_| anyhow::anyhow!("display registry poisoned"))?
                .insert(handle, Arc::new(channel));
            Ok(handle)
        })
        .resolve::<IllegalState>()
}

/// Writes the next frame into the direct `buffer`: 9 header bytes (pts u64 LE, flags) then
/// Annex-B data. Returns the length, 0 on timeout, -1 when the session ended, -2 when the
/// frame did not fit (it is dropped and a keyframe requested).
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lavacrafter_connect_nativecore_NativeCore_displayNextFrame<
    'local,
>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    handle: jlong,
    buffer: JByteBuffer<'local>,
    timeout_ms: jint,
) -> jint {
    unowned
        .with_env(|env| -> anyhow::Result<jint> {
            let Ok(channel) = display(handle) else {
                return Ok(-1);
            };
            let timeout = Duration::from_millis(timeout_ms.clamp(0, 10_000) as u64);
            let frame = match channel.next_frame(timeout) {
                Ok(frame) => frame,
                Err(RecvError::Timeout) => return Ok(0),
                Err(RecvError::Closed) => return Ok(-1),
            };
            let capacity = env.get_direct_buffer_capacity(&buffer)?;
            let length = FRAME_HEADER + frame.data.len();
            if length > capacity || length > i32::MAX as usize {
                let _ = channel.request_keyframe();
                return Ok(-2);
            }
            let address = env.get_direct_buffer_address(&buffer)?;
            // SAFETY: `buffer` is a live direct ByteBuffer of `capacity` bytes for this call and
            // `length <= capacity`; Kotlin does not touch it until this call returns.
            let out = unsafe { std::slice::from_raw_parts_mut(address, length) };
            out[..8].copy_from_slice(&frame.pts_us.to_le_bytes());
            out[8] = frame.keyframe as u8;
            out[FRAME_HEADER..].copy_from_slice(&frame.data);
            Ok(length as jint)
        })
        .resolve::<IllegalState>()
}

/// Sends input records (see `INPUT_RECORD`) to the host.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lavacrafter_connect_nativecore_NativeCore_displaySendInput<
    'local,
>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    handle: jlong,
    records: JByteArray<'local>,
) {
    unowned
        .with_env(|env| -> anyhow::Result<()> {
            let bytes = env.convert_byte_array(&records)?;
            let events = decode_input(&bytes)?;
            if let Ok(channel) = display(handle) {
                // A full queue drops input rather than blocking the UI thread.
                let _ = channel.send_input(events);
            }
            Ok(())
        })
        .resolve::<IllegalState>();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lavacrafter_connect_nativecore_NativeCore_displayRequestKeyframe<
    'local,
>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    handle: jlong,
) {
    unowned
        .with_env(|_| -> anyhow::Result<()> {
            if let Ok(channel) = display(handle) {
                let _ = channel.request_keyframe();
            }
            Ok(())
        })
        .resolve::<IllegalState>();
}

/// Releases the channel; the session ends once no call is using it.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lavacrafter_connect_nativecore_NativeCore_displayClose<'local>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    handle: jlong,
) {
    unowned
        .with_env(|_| -> anyhow::Result<()> {
            if let Ok(mut map) = displays().lock() {
                map.remove(&handle);
            }
            Ok(())
        })
        .resolve::<IllegalState>();
}

/// Opens a data sync channel to a device. Returns a socket descriptor the caller owns, or -1 when
/// no channel can be opened now.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lavacrafter_connect_nativecore_NativeCore_syncOpen<'local>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    id: jlong,
    device_id: JString<'local>,
) -> jint {
    unowned
        .with_env(|env| -> anyhow::Result<jint> {
            let device_id = string(env, device_id)?;
            let channel = registry()
                .lock()
                .map_err(|_| anyhow::anyhow!("native handle registry poisoned"))?
                .get(&id)
                .ok_or_else(|| anyhow::anyhow!("invalid native handle"))?
                .handle
                .open_sync(&device_id);
            match channel {
                Ok(channel) => Ok(channel.into_socket(|| {})?.into_raw_fd()),
                Err(_) => Ok(-1),
            }
        })
        .resolve::<IllegalState>()
}

/// Takes the channel a `sync_incoming` event announced. Returns a socket descriptor the caller
/// owns, or -1 if the channel is gone. A `sync_ended` event follows once the core is done with it.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lavacrafter_connect_nativecore_NativeCore_syncTake<'local>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    id: jlong,
    channel_id: JString<'local>,
) -> jint {
    unowned
        .with_env(|env| -> anyhow::Result<jint> {
            let channel_id = string(env, channel_id)?;
            let (channel, ended) = {
                let map = registry()
                    .lock()
                    .map_err(|_| anyhow::anyhow!("native handle registry poisoned"))?;
                let core = map
                    .get(&id)
                    .ok_or_else(|| anyhow::anyhow!("invalid native handle"))?;
                (core.handle.take_sync(&channel_id), core.ended_syncs.clone())
            };
            let Some(channel) = channel else {
                return Ok(-1);
            };
            let socket = channel.into_socket(move || {
                if let Ok(mut ended) = ended.lock() {
                    ended.push(channel_id);
                }
            })?;
            Ok(socket.into_raw_fd())
        })
        .resolve::<IllegalState>()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(kind: u8, x: f32, y: f32) -> Vec<u8> {
        let mut r = vec![kind, 2, 1, 0];
        for v in [x, y, 0.0, -1.5] {
            r.extend(v.to_le_bytes());
        }
        r
    }

    #[test]
    fn input_records_decode() {
        let mut bytes = record(1, 0.25, 0.5);
        bytes.extend(record(8, 1.0, 0.0));
        let events = decode_input(&bytes).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, InputKind::TouchDown);
        assert_eq!((events[0].pointer_id, events[0].button), (2, 1));
        assert_eq!((events[0].x, events[0].y), (0.25, 0.5));
        assert_eq!(events[1].kind, InputKind::Scroll);
        assert_eq!(events[1].scroll_y, -1.5);
        assert!(decode_input(&bytes[..19]).is_err());
        assert!(decode_input(&record(9, 0.0, 0.0)).is_err());
    }
}
