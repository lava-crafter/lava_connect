// SPDX-License-Identifier: GPL-3.0-or-later
//! Second screen host: a KWin virtual output per requesting device, encoded with GStreamer and
//! sent through the core's display channel; input from the device is injected into that output.
mod encoder;
mod input;
mod kwin;
mod touchscreen;

use anyhow::{Context, Result, bail};
use lava_core::{
    Command, CoreEvent, DisplayChannel, DisplayRequestParams, Feedback, RecvError, SendError,
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Sends a command to the core from a session thread.
pub type CoreSender = Arc<dyn Fn(Command) + Send + Sync>;

/// Display scale for a screen density: Android's 160 dpi baseline, in steps of 0.25.
pub fn scale_for(density_dpi: u32) -> f64 {
    ((density_dpi as f64 / 160.0 * 4.0).round() / 4.0).clamp(1.0, 3.0)
}

/// The size to request from KWin, in logical pixels, for a stream of `width`×`height`.
pub fn logical_size(width: u32, height: u32, scale: f64) -> (i32, i32) {
    (
        (width as f64 / scale).round() as i32,
        (height as f64 / scale).round() as i32,
    )
}

/// Reasons that are an ordinary end of a session rather than a failure worth reporting.
pub fn normal_stop(reason: &str) -> bool {
    matches!(
        reason,
        "stopped" | "peer stopped" | "stopped by the other device" | "replaced by a new request"
    )
}

/// KWin applies the scale saved for EDID-less outputs in kwinoutputconfig.json instead of the
/// requested one (KDE bug 527401). The picture stays sharp, but desktop elements come out
/// larger or smaller than intended; the user can fix the scale in System Settings → Display.
pub fn scale_hint(requested: (i32, i32), area: input::Rect) -> Option<String> {
    let off = |a: i32, b: f64| (a as f64 - b).abs() > 2.0;
    (off(requested.0, area.width) || off(requested.1, area.height)).then(|| {
        format!(
            "KWin used a saved scale for the virtual display ({}×{} logical instead of {}×{}); \
             change its scale in System Settings → Display if text looks too small or too large",
            area.width, area.height, requested.0, requested.1
        )
    })
}

/// Waits briefly for KWin to report where the new output is.
fn wait_area(output: &kwin::VirtualOutput) -> Option<input::Rect> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        if let Some(area) = output.area() {
            return Some(area);
        }
        thread::sleep(Duration::from_millis(20));
    }
    None
}

/// Creates a uinput touchscreen bound to the virtual output. Fails (and touch falls back to
/// fake_input) without write access to /dev/uinput or if KWin cannot bind it.
fn create_touchscreen(
    output: &kwin::VirtualOutput,
    device_name: &str,
    width: u32,
    height: u32,
    density_dpi: u32,
) -> Result<touchscreen::Touchscreen> {
    let output_name = output
        .output_name()
        .context("KWin did not report the virtual display's name")?;
    // uinput names are limited to 80 bytes.
    let name: String = format!("Lava Connect touchscreen ({device_name})")
        .chars()
        .take(60)
        .collect();
    let touch = touchscreen::Touchscreen::create(&name, width, height, density_dpi)?;
    touchscreen::bind_to_output(&touch.sysname, &output_name)?;
    Ok(touch)
}

/// Touch goes to the uinput touchscreen when there is one; pointer, buttons and scrolling
/// always go through fake_input.
struct Target<'a> {
    touch: Option<&'a touchscreen::Touchscreen>,
    fake: kwin::Injection<'a>,
}

impl input::InputTarget for Target<'_> {
    fn touch_down(&self, id: u32, at: input::Point) {
        match self.touch {
            Some(touch) => touch.down(id, at),
            None => self.fake.touch_down(id, at),
        }
    }
    fn touch_motion(&self, id: u32, at: input::Point) {
        match self.touch {
            Some(touch) => touch.motion(id, at),
            None => self.fake.touch_motion(id, at),
        }
    }
    fn touch_up(&self, id: u32) {
        match self.touch {
            Some(touch) => touch.up(id),
            None => self.fake.touch_up(id),
        }
    }
    fn touch_cancel(&self) {
        match self.touch {
            Some(touch) => touch.cancel(),
            None => self.fake.touch_cancel(),
        }
    }
    fn touch_frame(&self) {
        match self.touch {
            Some(touch) => touch.frame(),
            None => self.fake.touch_frame(),
        }
    }
    fn pointer_absolute(&self, x: f64, y: f64) {
        self.fake.pointer_absolute(x, y);
    }
    fn button(&self, code: u32, pressed: bool) {
        self.fake.button(code, pressed);
    }
    fn axis(&self, axis: u32, value: f64) {
        self.fake.axis(axis, value);
    }
}

enum Control {
    Channel(DisplayChannel),
    Stop,
}

struct Session {
    session_id: String,
    control: mpsc::Sender<Control>,
    thread: thread::JoinHandle<()>,
}

/// Runs one session thread per device; driven by core events from the controller loop.
pub struct DisplayManager {
    core: CoreSender,
    sessions: HashMap<String, Session>,
    /// Ended sessions whose threads may still be removing their output, per device.
    retiring: HashMap<String, thread::JoinHandle<()>>,
}

impl DisplayManager {
    pub fn new(core: CoreSender) -> Self {
        Self {
            core,
            sessions: HashMap::new(),
            retiring: HashMap::new(),
        }
    }

    /// Handles display events. `take` takes a started session's channel from the core;
    /// `device_name` looks up a peer's name for the output description.
    pub fn handle(
        &mut self,
        event: &CoreEvent,
        take: impl FnOnce(&str) -> Option<DisplayChannel>,
        device_name: impl FnOnce(&str) -> Option<String>,
    ) {
        self.sessions.retain(|_, s| !s.thread.is_finished());
        self.retiring.retain(|_, t| !t.is_finished());
        match event {
            CoreEvent::DisplayRequested {
                device_id,
                session_id,
                params,
            } => {
                // A device asks again when its window rotates or resizes. Its new output gets
                // the same name, so the old one must be gone first or input and position
                // tracking could latch onto it.
                if let Some(old) = self.sessions.remove(device_id) {
                    let _ = old.control.send(Control::Stop);
                    self.retiring.insert(device_id.clone(), old.thread);
                }
                let previous = self.retiring.remove(device_id);
                let (control, rx) = mpsc::channel();
                let core = self.core.clone();
                let name = device_name(device_id).unwrap_or_else(|| "Device".into());
                let (device, session) = (device_id.clone(), session_id.clone());
                let params = *params;
                let thread = thread::Builder::new()
                    .name("lava-display".into())
                    .spawn(move || {
                        if let Some(previous) = previous {
                            let _ = previous.join();
                        }
                        run(core, device, session, name, params, rx)
                    });
                match thread {
                    Ok(thread) => {
                        self.sessions.insert(
                            device_id.clone(),
                            Session {
                                session_id: session_id.clone(),
                                control,
                                thread,
                            },
                        );
                    }
                    Err(error) => (self.core)(Command::RejectDisplay {
                        device_id: device_id.clone(),
                        session_id: session_id.clone(),
                        reason: error.to_string(),
                    }),
                }
            }
            CoreEvent::DisplayStarted {
                device_id,
                session_id,
                ..
            } => {
                let channel = take(session_id);
                match (self.sessions.get(device_id), channel) {
                    (Some(session), Some(channel)) if session.session_id == *session_id => {
                        let _ = session.control.send(Control::Channel(channel));
                    }
                    // Not ours (or already gone): dropping the channel ends the session.
                    _ => {}
                }
            }
            CoreEvent::DisplayStopped {
                device_id,
                session_id,
                ..
            } if self
                .sessions
                .get(device_id)
                .is_some_and(|s| s.session_id == *session_id) =>
            {
                let session = self.sessions.remove(device_id).unwrap();
                let _ = session.control.send(Control::Stop);
                self.retiring.insert(device_id.clone(), session.thread);
            }
            _ => {}
        }
    }

    pub fn stop_all(&mut self) {
        for (_, session) in self.sessions.drain() {
            let _ = session.control.send(Control::Stop);
            let _ = session.thread.join();
        }
        for (_, thread) in self.retiring.drain() {
            let _ = thread.join();
        }
    }
}

impl Drop for DisplayManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn run(
    core: CoreSender,
    device_id: String,
    session_id: String,
    device_name: String,
    params: DisplayRequestParams,
    control: mpsc::Receiver<Control>,
) {
    let mut accepted = false;
    let result = serve(
        &core,
        &device_id,
        &session_id,
        &device_name,
        params,
        &control,
        &mut accepted,
    );
    let reason = match result {
        Ok(()) => return,
        Err(error) => format!("{error:#}"),
    };
    tracing::warn!(%reason, "second screen ended");
    core(if accepted {
        Command::StopDisplay { device_id }
    } else {
        Command::RejectDisplay {
            device_id,
            session_id,
            reason,
        }
    });
}

/// Frames produced before the channel exists, or dropped on backpressure, need a keyframe.
struct FrameSink {
    channel: Mutex<Option<Arc<DisplayChannel>>>,
    want_keyframe: AtomicBool,
}

impl FrameSink {
    fn push(&self, frame: lava_core::VideoFrame) {
        let channel = self.channel.lock().unwrap().clone();
        match channel.map(|c| c.send_frame(frame)) {
            Some(Ok(())) | Some(Err(SendError::Closed)) => {}
            Some(Err(SendError::Full)) | None => {
                self.want_keyframe.store(true, Ordering::Relaxed);
            }
        }
    }
}

fn serve(
    core: &CoreSender,
    device_id: &str,
    session_id: &str,
    device_name: &str,
    params: DisplayRequestParams,
    control: &mpsc::Receiver<Control>,
    accepted: &mut bool,
) -> Result<()> {
    let (width, height, refresh_hz) = params.fit();
    let scale = scale_for(params.density_dpi);
    let (logical_width, logical_height) = logical_size(width, height, scale);
    let name = format!("Lava-{}", &device_id[..8.min(device_id.len())]);
    let description = format!("Lava Connect – {device_name}");
    let output =
        kwin::VirtualOutput::create(&name, &description, logical_width, logical_height, scale)?;
    let node = output.wait_node(Duration::from_secs(10))?;
    if let Some(hint) =
        wait_area(&output).and_then(|a| scale_hint((logical_width, logical_height), a))
    {
        tracing::warn!("{hint}");
    }
    let touch = match create_touchscreen(&output, device_name, width, height, params.density_dpi) {
        Ok(touch) => {
            tracing::info!(
                device = touch.sysname,
                "virtual touchscreen bound to the display"
            );
            Some(touch)
        }
        Err(error) => {
            tracing::info!("using fake_input for touch: {error:#}");
            None
        }
    };
    let sink = Arc::new(FrameSink {
        channel: Mutex::new(None),
        want_keyframe: AtomicBool::new(true),
    });
    let encoder = {
        let sink = sink.clone();
        encoder::Encoder::start(node, width, height, refresh_hz, move |frame| {
            sink.push(frame)
        })?
    };
    tracing::info!(
        encoder = encoder.name,
        width,
        height,
        refresh_hz,
        scale,
        "second screen ready"
    );
    core(Command::AcceptDisplay {
        device_id: device_id.into(),
        session_id: session_id.into(),
        width,
        height,
        refresh_hz,
    });
    *accepted = true;
    let channel = match control.recv_timeout(Duration::from_secs(15)) {
        Ok(Control::Channel(channel)) => Arc::new(channel),
        Ok(Control::Stop) => return Ok(()),
        Err(_) => bail!("the display stream did not start"),
    };
    *sink.channel.lock().unwrap() = Some(channel.clone());
    let mut injector = input::Injector::default();
    let mut last_keyframe = Instant::now() - Duration::from_secs(1);
    let result = (|| -> Result<()> {
        loop {
            match control.try_recv() {
                Ok(Control::Stop) | Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                _ => {}
            }
            if output.closed() {
                bail!("KWin removed the virtual display");
            }
            if let Some(error) = encoder.error() {
                bail!("encoder failed: {error}");
            }
            if sink.want_keyframe.load(Ordering::Relaxed)
                && last_keyframe.elapsed() > Duration::from_millis(250)
            {
                sink.want_keyframe.store(false, Ordering::Relaxed);
                last_keyframe = Instant::now();
                encoder.force_keyframe();
            }
            match channel.next_feedback(Duration::from_millis(10)) {
                Ok(Feedback::Input(events)) => {
                    // Input before KWin reports where the output is cannot be placed safely.
                    if let Some(area) = output.area() {
                        let target = Target {
                            touch: touch.as_ref(),
                            fake: output.input(),
                        };
                        injector.apply(&target, area, &events);
                        target.fake.flush();
                    }
                }
                Ok(Feedback::KeyframeRequest) => {
                    sink.want_keyframe.store(true, Ordering::Relaxed);
                }
                Err(RecvError::Timeout) => {}
                Err(RecvError::Closed) => return Ok(()),
            }
        }
    })();
    let target = Target {
        touch: touch.as_ref(),
        fake: output.input(),
    };
    injector.release(&target);
    target.fake.flush();
    *sink.channel.lock().unwrap() = None;
    drop(touch);
    drop(encoder);
    drop(output);
    result.context("second screen stopped")
}

/// `--second-screen-test`: creates a virtual output and encodes it for `seconds` without a
/// peer, to check KWin permissions and the GStreamer setup on this machine.
pub fn self_test(width: u32, height: u32, density_dpi: u32, seconds: u64) -> Result<()> {
    let scale = scale_for(density_dpi);
    let (logical_width, logical_height) = logical_size(width, height, scale);
    let output = kwin::VirtualOutput::create(
        "Lava-selftest",
        "Lava Connect – self test",
        logical_width,
        logical_height,
        scale,
    )?;
    let node = output.wait_node(Duration::from_secs(10))?;
    let touch = match wait_area(&output)
        .context("KWin did not report where the virtual output is")
        .and_then(|_| create_touchscreen(&output, "self test", width, height, density_dpi))
    {
        Ok(touch) => {
            println!(
                "Touchscreen {} bound to {}",
                touch.sysname,
                output.output_name().unwrap_or_default()
            );
            Some(touch)
        }
        Err(error) => {
            println!("No virtual touchscreen ({error:#}); touch would use fake_input");
            None
        }
    };
    println!(
        "Virtual output created: PipeWire node {node}, {logical_width}×{logical_height} logical at scale {scale}"
    );
    #[derive(Default)]
    struct Stats {
        frames: u32,
        keyframes: u32,
        bytes: usize,
        first_is_keyframe: Option<bool>,
    }
    let stats = Arc::new(Mutex::new(Stats::default()));
    let encoder = {
        let stats = stats.clone();
        encoder::Encoder::start(node, width, height, 60, move |frame| {
            let mut stats = stats.lock().unwrap();
            stats.first_is_keyframe.get_or_insert(frame.keyframe);
            stats.frames += 1;
            stats.keyframes += frame.keyframe as u32;
            stats.bytes += frame.data.len();
        })?
    };
    println!(
        "Encoding {width}×{height} with {} for {seconds} s…",
        encoder.name
    );
    let start = Instant::now();
    let mut placed = false;
    while start.elapsed() < Duration::from_secs(seconds) {
        if let Some(error) = encoder.error() {
            bail!("encoder failed: {error}");
        }
        if output.closed() {
            bail!("KWin removed the virtual output");
        }
        if !placed && let Some(area) = output.area() {
            placed = true;
            println!(
                "Output placed at {},{} size {}×{} (logical)",
                area.x, area.y, area.width, area.height
            );
            if let Some(hint) = scale_hint((logical_width, logical_height), area) {
                println!("Note: {hint}");
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    if touch.is_some() {
        println!(
            "Plasma touch mode available: {:?}",
            touchscreen::tablet_mode_available()
        );
    }
    drop(touch);
    let elapsed = start.elapsed().as_secs_f64();
    let stats = stats.lock().unwrap();
    println!(
        "{} frames ({:.1} fps, {} keyframes), {:.2} Mbit/s, first frame keyframe: {:?}",
        stats.frames,
        stats.frames as f64 / elapsed,
        stats.keyframes,
        stats.bytes as f64 * 8.0 / elapsed / 1e6,
        stats.first_is_keyframe
    );
    if !placed {
        bail!("KWin did not report where the virtual output is (xdg-output)");
    }
    if stats.frames == 0 {
        bail!("no frames were encoded");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_follows_density_in_quarter_steps() {
        assert_eq!(scale_for(160), 1.0);
        assert_eq!(scale_for(120), 1.0);
        assert_eq!(scale_for(240), 1.5);
        assert_eq!(scale_for(274), 1.75);
        assert_eq!(scale_for(320), 2.0);
        assert_eq!(scale_for(640), 3.0);
    }

    #[test]
    fn scale_hint_only_when_kwin_changed_the_size() {
        let area = |width, height| input::Rect {
            x: 0.0,
            y: 0.0,
            width,
            height,
        };
        assert!(scale_hint((960, 600), area(960.0, 600.0)).is_none());
        assert!(scale_hint((1463, 914), area(1462.0, 914.0)).is_none());
        assert!(scale_hint((960, 600), area(1920.0, 1200.0)).is_some());
    }

    #[test]
    fn logical_size_divides_by_scale() {
        assert_eq!(logical_size(2560, 1600, 2.0), (1280, 800));
        assert_eq!(logical_size(2560, 1600, 1.75), (1463, 914));
    }
}
