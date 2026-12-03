// SPDX-License-Identifier: GPL-3.0-or-later
//! KWin virtual output (`zkde_screencast_unstable_v1`) and input injection
//! (`org_kde_kwin_fake_input`). Both are restricted interfaces: KWin only offers them to
//! programs whose desktop file lists them in `X-KDE-Wayland-Interfaces`.
use super::input::{InputTarget, Point, Rect};
use anyhow::{Context, Result, anyhow, bail};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_callback::WlCallback, wl_output::WlOutput, wl_registry},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols_plasma::{
    fake_input::client::org_kde_kwin_fake_input::OrgKdeKwinFakeInput,
    screencast::v1::client::{
        zkde_screencast_stream_unstable_v1::{self, ZkdeScreencastStreamUnstableV1},
        zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1,
    },
};

/// Shown when KWin does not offer the restricted interfaces to this program.
pub const PERMISSION_HINT: &str = "KWin did not grant the screen-casting and input interfaces. \
Install the Lava Connect desktop file (packaging or scripts/install-dev-desktop.sh) so that it \
points to this executable, then log out and back in.";
/// `zkde_screencast_unstable_v1` pointer mode: draw the cursor into the stream.
const POINTER_EMBEDDED: u32 = 2;

#[derive(Clone, Debug, Default)]
struct OutputInfo {
    name: String,
    description: String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Default)]
struct Shared {
    node: Option<u32>,
    failed: Option<String>,
    closed: bool,
    /// Registry name → output.
    outputs: HashMap<u32, OutputInfo>,
}

struct State {
    shared: Arc<Mutex<Shared>>,
    xdg: ZxdgOutputManagerV1,
}

impl State {
    fn add_output(
        &self,
        registry: &wl_registry::WlRegistry,
        name: u32,
        version: u32,
        qh: &QueueHandle<Self>,
    ) {
        let output: WlOutput = registry.bind(name, version.min(4), qh, name);
        self.xdg.get_xdg_output(&output, qh, name);
        self.shared
            .lock()
            .unwrap()
            .outputs
            .insert(name, OutputInfo::default());
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == WlOutput::interface().name => {
                state.add_output(registry, name, version, qh);
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.shared.lock().unwrap().outputs.remove(&name);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for State {
    fn event(
        _: &mut Self,
        _: &WlOutput,
        _: <WlOutput as Proxy>::Event,
        _: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut shared = state.shared.lock().unwrap();
        let Some(output) = shared.outputs.get_mut(name) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => (output.x, output.y) = (x, y),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                (output.width, output.height) = (width, height)
            }
            zxdg_output_v1::Event::Name { name } => output.name = name,
            zxdg_output_v1::Event::Description { description } => output.description = description,
            _ => {}
        }
    }
}

impl Dispatch<ZkdeScreencastStreamUnstableV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZkdeScreencastStreamUnstableV1,
        event: zkde_screencast_stream_unstable_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut shared = state.shared.lock().unwrap();
        match event {
            zkde_screencast_stream_unstable_v1::Event::Created { node } => shared.node = Some(node),
            zkde_screencast_stream_unstable_v1::Event::Failed { error } => {
                shared.failed = Some(error)
            }
            zkde_screencast_stream_unstable_v1::Event::Closed => shared.closed = true,
            _ => {}
        }
    }
}

delegate_noop!(State: ignore ZkdeScreencastUnstableV1);
delegate_noop!(State: ignore ZxdgOutputManagerV1);
delegate_noop!(State: ignore OrgKdeKwinFakeInput);
delegate_noop!(State: ignore WlCallback);

/// A KWin virtual output streamed through PipeWire. Dropping it removes the output.
pub struct VirtualOutput {
    connection: Connection,
    qh: QueueHandle<State>,
    shared: Arc<Mutex<Shared>>,
    stream: ZkdeScreencastStreamUnstableV1,
    fake: OrgKdeKwinFakeInput,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    name: String,
    description: String,
}

impl VirtualOutput {
    /// Asks KWin for an output of `width`×`height` logical pixels at `scale`.
    pub fn create(
        name: &str,
        description: &str,
        width: i32,
        height: i32,
        scale: f64,
    ) -> Result<Self> {
        let connection = Connection::connect_to_env()
            .context("second screen needs a KDE Plasma Wayland session")?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
        let qh = queue.handle();
        let screencast: ZkdeScreencastUnstableV1 = globals
            .bind(&qh, 2..=4, ())
            .map_err(|_| anyhow!(PERMISSION_HINT))?;
        // Touch needs version 2, absolute pointer motion version 3.
        let fake: OrgKdeKwinFakeInput = globals
            .bind(&qh, 3..=5, ())
            .map_err(|_| anyhow!(PERMISSION_HINT))?;
        let xdg: ZxdgOutputManagerV1 = globals
            .bind(&qh, 2..=3, ())
            .context("the compositor does not support xdg-output")?;
        fake.authenticate(
            "Lava Connect".into(),
            "Touch and pointer input from a second-screen device".into(),
        );
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut state = State {
            shared: shared.clone(),
            xdg,
        };
        for global in globals.contents().clone_list() {
            if global.interface == WlOutput::interface().name {
                state.add_output(globals.registry(), global.name, global.version, &qh);
            }
        }
        let stream = if screencast.version() >= 4 {
            screencast.stream_virtual_output_with_description(
                name.into(),
                description.into(),
                width,
                height,
                scale,
                POINTER_EMBEDDED,
                &qh,
                (),
            )
        } else {
            screencast.stream_virtual_output(
                name.into(),
                width,
                height,
                scale,
                POINTER_EMBEDDED,
                &qh,
                (),
            )
        };
        queue.roundtrip(&mut state)?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            let shared = shared.clone();
            thread::Builder::new()
                .name("lava-kwin".into())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        if let Err(error) = queue.blocking_dispatch(&mut state) {
                            tracing::warn!(%error, "Wayland connection failed");
                            shared.lock().unwrap().closed = true;
                            break;
                        }
                    }
                })?
        };
        Ok(Self {
            connection,
            qh,
            shared,
            stream,
            fake,
            stop,
            thread: Some(thread),
            name: name.into(),
            description: description.into(),
        })
    }

    /// Waits for the PipeWire node of the new output.
    pub fn wait_node(&self, timeout: Duration) -> Result<u32> {
        let start = Instant::now();
        loop {
            {
                let shared = self.shared.lock().unwrap();
                if let Some(node) = shared.node {
                    return Ok(node);
                }
                if let Some(error) = &shared.failed {
                    bail!("KWin could not create the virtual display: {error}");
                }
                if shared.closed {
                    bail!("KWin closed the virtual display");
                }
            }
            if start.elapsed() > timeout {
                bail!(
                    "KWin did not create the virtual display in time. If an old entry for a \
                     virtual output is disabled in ~/.config/kwinoutputconfig.json, remove it \
                     (KDE bug 527401)."
                );
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The connector name KWin gave the output (e.g. `Virtual-Lava-1234abcd`).
    pub fn output_name(&self) -> Option<String> {
        let shared = self.shared.lock().unwrap();
        shared
            .outputs
            .values()
            .find(|o| self.matches(o))
            .map(|o| o.name.clone())
            .filter(|name| !name.is_empty())
    }

    fn matches(&self, o: &OutputInfo) -> bool {
        // KWin prefixes the requested name (e.g. "Virtual-<name>").
        o.name == self.name
            || o.name.ends_with(&self.name)
            || o.description.contains(&self.description)
    }

    /// The output's place on the desktop, in global logical coordinates. It changes when the
    /// user rearranges screens in System Settings.
    pub fn area(&self) -> Option<Rect> {
        let shared = self.shared.lock().unwrap();
        shared
            .outputs
            .values()
            .find(|o| self.matches(o) && o.width > 0 && o.height > 0)
            .map(|o| Rect {
                x: o.x as f64,
                y: o.y as f64,
                width: o.width as f64,
                height: o.height as f64,
            })
    }

    pub fn closed(&self) -> bool {
        self.shared.lock().unwrap().closed
    }

    pub fn input(&self) -> Injection<'_> {
        Injection(self)
    }
}

impl Drop for VirtualOutput {
    fn drop(&mut self) {
        // Closing the stream removes the virtual output.
        self.stream.close();
        if self.fake.version() >= 5 {
            self.fake.destroy();
        }
        self.stop.store(true, Ordering::Relaxed);
        // Wake the dispatch thread so it sees `stop`.
        self.connection.display().sync(&self.qh, ());
        let _ = self.connection.flush();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Input injection through `org_kde_kwin_fake_input`. Call `flush` after a batch.
pub struct Injection<'a>(&'a VirtualOutput);

impl Injection<'_> {
    pub fn flush(&self) {
        let _ = self.0.connection.flush();
    }
}

impl InputTarget for Injection<'_> {
    fn touch_down(&self, id: u32, at: Point) {
        self.0.fake.touch_down(id, at.global.0, at.global.1);
    }
    fn touch_motion(&self, id: u32, at: Point) {
        self.0.fake.touch_motion(id, at.global.0, at.global.1);
    }
    fn touch_up(&self, id: u32) {
        self.0.fake.touch_up(id);
    }
    fn touch_cancel(&self) {
        self.0.fake.touch_cancel();
    }
    fn touch_frame(&self) {
        self.0.fake.touch_frame();
    }
    fn pointer_absolute(&self, x: f64, y: f64) {
        self.0.fake.pointer_motion_absolute(x, y);
    }
    fn button(&self, code: u32, pressed: bool) {
        self.0.fake.button(code, pressed as u32);
    }
    fn axis(&self, axis: u32, value: f64) {
        self.0.fake.axis(axis, value);
    }
}
