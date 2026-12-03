// SPDX-License-Identifier: GPL-3.0-or-later
//! A uinput multi-touch screen bound to the virtual output. Unlike fake_input, libinput and
//! KWin see a real touchscreen: it appears in System Settings → Touchscreen and lets Plasma
//! switch to touch mode. KWin does not map virtual devices to a screen by itself (KDE bug
//! 450874), so the device is bound to the output over D-Bus and only used once that worked.
use super::input::Point;
use anyhow::{Context, Result, bail};
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, BusType, EventType, InputEvent, InputId, KeyCode,
    PropType, UinputAbsSetup, uinput::VirtualDevice,
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    time::{Duration, Instant},
};

/// Touch slots; the host accepts pointer IDs 0–15.
const SLOTS: i32 = 16;

pub struct Touchscreen {
    device: RefCell<VirtualDevice>,
    pending: RefCell<Vec<InputEvent>>,
    /// Slot → tracking ID of the contacts that are down.
    contacts: RefCell<BTreeMap<u32, i32>>,
    next_tracking_id: Cell<i32>,
    max_x: i32,
    max_y: i32,
    /// `eventN`, as KWin names the device on D-Bus.
    pub sysname: String,
}

fn abs(event: AbsoluteAxisCode, value: i32) -> InputEvent {
    InputEvent::new(EventType::ABSOLUTE.0, event.0, value)
}

impl Touchscreen {
    /// Creates a touchscreen with one unit per stream pixel. `density_dpi` sets the physical
    /// size libinput reports.
    pub fn create(name: &str, width: u32, height: u32, density_dpi: u32) -> Result<Self> {
        let (max_x, max_y) = (width.max(2) as i32 - 1, height.max(2) as i32 - 1);
        let resolution = ((density_dpi as f64 / 25.4).round() as i32).max(1);
        let axis = |code, max| UinputAbsSetup::new(code, AbsInfo::new(0, 0, max, 0, 0, resolution));
        let mut keys = AttributeSet::<KeyCode>::new();
        keys.insert(KeyCode::BTN_TOUCH);
        let mut properties = AttributeSet::<PropType>::new();
        properties.insert(PropType::DIRECT);
        let mut device = VirtualDevice::builder()
            .context("cannot open /dev/uinput")?
            .name(name)
            .input_id(InputId::new(BusType::BUS_VIRTUAL, 0x1209, 0x4c43, 1))
            .with_keys(&keys)?
            .with_properties(&properties)?
            .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_X, max_x))?
            .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_Y, max_y))?
            .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_MT_POSITION_X, max_x))?
            .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_MT_POSITION_Y, max_y))?
            .with_absolute_axis(&UinputAbsSetup::new(
                AbsoluteAxisCode::ABS_MT_SLOT,
                AbsInfo::new(0, 0, SLOTS - 1, 0, 0, 0),
            ))?
            .with_absolute_axis(&UinputAbsSetup::new(
                AbsoluteAxisCode::ABS_MT_TRACKING_ID,
                AbsInfo::new(0, 0, 65535, 0, 0, 0),
            ))?
            .build()
            .context("cannot create the virtual touchscreen")?;
        // The event node appears shortly after creation.
        let start = Instant::now();
        let sysname = loop {
            let node = device
                .enumerate_dev_nodes_blocking()?
                .filter_map(|path| path.ok())
                .find_map(|path| {
                    let name = path.file_name()?.to_str()?.to_owned();
                    name.starts_with("event").then_some(name)
                });
            match node {
                Some(name) => break name,
                None if start.elapsed() < Duration::from_secs(2) => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                None => bail!("the virtual touchscreen has no event node"),
            }
        };
        Ok(Self {
            device: RefCell::new(device),
            pending: RefCell::default(),
            contacts: RefCell::default(),
            next_tracking_id: Cell::new(0),
            max_x,
            max_y,
            sysname,
        })
    }

    fn position(&self, slot: u32, at: Point) {
        let x = (at.unit.0 * self.max_x as f64).round() as i32;
        let y = (at.unit.1 * self.max_y as f64).round() as i32;
        self.pending.borrow_mut().extend([
            abs(AbsoluteAxisCode::ABS_MT_SLOT, slot as i32),
            abs(AbsoluteAxisCode::ABS_MT_POSITION_X, x),
            abs(AbsoluteAxisCode::ABS_MT_POSITION_Y, y),
            abs(AbsoluteAxisCode::ABS_X, x),
            abs(AbsoluteAxisCode::ABS_Y, y),
        ]);
    }

    fn touch_key(&self, down: bool) {
        self.pending.borrow_mut().push(InputEvent::new(
            EventType::KEY.0,
            KeyCode::BTN_TOUCH.0,
            down as i32,
        ));
    }

    pub fn down(&self, slot: u32, at: Point) {
        let slot = slot % SLOTS as u32;
        if self.contacts.borrow().contains_key(&slot) {
            return;
        }
        let first = self.contacts.borrow().is_empty();
        let id = self.next_tracking_id.get();
        self.next_tracking_id.set((id + 1) % 65536);
        self.contacts.borrow_mut().insert(slot, id);
        self.pending.borrow_mut().extend([
            abs(AbsoluteAxisCode::ABS_MT_SLOT, slot as i32),
            abs(AbsoluteAxisCode::ABS_MT_TRACKING_ID, id),
        ]);
        self.position(slot, at);
        if first {
            self.touch_key(true);
        }
    }

    pub fn motion(&self, slot: u32, at: Point) {
        let slot = slot % SLOTS as u32;
        if self.contacts.borrow().contains_key(&slot) {
            self.position(slot, at);
        }
    }

    pub fn up(&self, slot: u32) {
        let slot = slot % SLOTS as u32;
        if self.contacts.borrow_mut().remove(&slot).is_none() {
            return;
        }
        self.pending.borrow_mut().extend([
            abs(AbsoluteAxisCode::ABS_MT_SLOT, slot as i32),
            abs(AbsoluteAxisCode::ABS_MT_TRACKING_ID, -1),
        ]);
        if self.contacts.borrow().is_empty() {
            self.touch_key(false);
        }
    }

    /// Lifts every contact.
    pub fn cancel(&self) {
        let slots: Vec<u32> = self.contacts.borrow().keys().copied().collect();
        for slot in slots {
            self.up(slot);
        }
        self.frame();
    }

    /// Sends the pending events as one frame (SYN_REPORT).
    pub fn frame(&self) {
        let events = std::mem::take(&mut *self.pending.borrow_mut());
        if !events.is_empty()
            && let Err(error) = self.device.borrow_mut().emit(&events)
        {
            tracing::warn!(%error, "virtual touchscreen write failed");
        }
    }
}

impl Drop for Touchscreen {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Binds KWin input device `sysname` to output `output` and verifies it. Without this KWin
/// would map the touchscreen to some other screen.
pub fn bind_to_output(sysname: &str, output: &str) -> Result<()> {
    let connection = zbus::blocking::Connection::session().context("no D-Bus session")?;
    let path = format!("/org/kde/KWin/InputDevice/{sysname}");
    let start = Instant::now();
    // KWin registers the device after libinput reports it.
    let proxy = loop {
        // No property cache: KWin does not always signal changes, and the read-back below
        // must see what KWin actually stored.
        let proxy = zbus::blocking::proxy::Builder::<zbus::blocking::Proxy>::new(&connection)
            .destination("org.kde.KWin")?
            .path(path.as_str())?
            .interface("org.kde.KWin.InputDevice")?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()?;
        match proxy.get_property::<String>("name") {
            Ok(_) => break proxy,
            Err(_) if start.elapsed() < Duration::from_secs(3) => {
                std::thread::sleep(Duration::from_millis(50))
            }
            Err(error) => bail!("KWin did not register the virtual touchscreen: {error}"),
        }
    };
    proxy
        .set_property("outputName", output)
        .context("KWin refused to bind the touchscreen to the virtual display")?;
    // Map to that output only, not the whole workspace (property exists on recent KWin).
    let _ = proxy.set_property("mapToWorkspace", false);
    let bound: String = proxy.get_property("outputName")?;
    if bound != output {
        bail!("KWin bound the touchscreen to {bound:?} instead of {output:?}");
    }
    Ok(())
}

/// Whether Plasma can switch to touch mode (it needs a touchscreen it recognizes).
pub fn tablet_mode_available() -> Option<bool> {
    let connection = zbus::blocking::Connection::session().ok()?;
    zbus::blocking::Proxy::new(
        &connection,
        "org.kde.KWin",
        "/org/kde/KWin",
        "org.kde.KWin.TabletModeManager",
    )
    .ok()?
    .get_property("tabletModeAvailable")
    .ok()
}
