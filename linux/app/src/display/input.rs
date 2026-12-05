// SPDX-License-Identifier: GPL-3.0-or-later
//! Maps second-screen input (normalized to the virtual display) to global compositor
//! coordinates, clamped inside the virtual output so a remote device can never act on the
//! other screens.
use lava_core::{InputEvent, InputKind};
use std::collections::BTreeSet;

/// Linux evdev button codes.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
/// Compositor scroll units per wheel step (libinput reports 15 per detent).
const SCROLL_STEP: f64 = 15.0;

/// The virtual output in global logical coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    /// A point strictly inside the rectangle: the right and bottom edges belong to the
    /// neighbouring output.
    pub fn map(&self, x: f32, y: f32) -> (f64, f64) {
        let inside = |origin: f64, size: f64, v: f32| {
            let v = if v.is_finite() { v as f64 } else { 0.0 };
            origin + (v.clamp(0.0, 1.0) * size).min((size - 0.01).max(0.0))
        };
        (
            inside(self.x, self.width, x),
            inside(self.y, self.height, y),
        )
    }
}

/// A touch position: global compositor coordinates (for fake_input) and the same point
/// normalized to the output (0..1, for a touchscreen device that KWin maps to the output).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub global: (f64, f64),
    pub unit: (f64, f64),
}

impl Point {
    fn new(area: Rect, x: f32, y: f32) -> Self {
        let global = area.map(x, y);
        let unit = |v: f64, origin: f64, size: f64| {
            if size > 0.0 {
                ((v - origin) / size).clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        Point {
            global,
            unit: (
                unit(global.0, area.x, area.width),
                unit(global.1, area.y, area.height),
            ),
        }
    }
}

/// The compositor requests needed for injection (`org_kde_kwin_fake_input`).
pub trait InputTarget {
    fn touch_down(&self, id: u32, at: Point);
    fn touch_motion(&self, id: u32, at: Point);
    fn touch_up(&self, id: u32);
    fn touch_cancel(&self);
    fn touch_frame(&self);
    fn pointer_absolute(&self, x: f64, y: f64);
    fn button(&self, code: u32, pressed: bool);
    /// `axis` 0 = vertical, 1 = horizontal.
    fn axis(&self, axis: u32, value: f64);
}

/// Tracks pressed touches and buttons so a session that ends mid-gesture releases them.
#[derive(Default)]
pub struct Injector {
    touches: BTreeSet<u32>,
    buttons: BTreeSet<u32>,
}

impl Injector {
    pub fn apply(&mut self, target: &impl InputTarget, area: Rect, events: &[InputEvent]) {
        let mut touched = false;
        for event in events {
            let point = Point::new(area, event.x, event.y);
            let (x, y) = point.global;
            match event.kind {
                InputKind::TouchDown => {
                    if !self.touches.insert(event.pointer_id) {
                        // Its TouchUp was lost (input is dropped under load): lift it first,
                        // or this and every later tap with the finger would be a drag.
                        target.touch_up(event.pointer_id);
                        target.touch_frame();
                    }
                    target.touch_down(event.pointer_id, point);
                    touched = true;
                }
                InputKind::TouchMove => {
                    if self.touches.contains(&event.pointer_id) {
                        target.touch_motion(event.pointer_id, point);
                        touched = true;
                    }
                }
                InputKind::TouchUp => {
                    if self.touches.remove(&event.pointer_id) {
                        target.touch_up(event.pointer_id);
                        touched = true;
                    }
                }
                InputKind::TouchCancel => {
                    if !self.touches.is_empty() {
                        self.touches.clear();
                        target.touch_cancel();
                    }
                }
                InputKind::PointerMove => target.pointer_absolute(x, y),
                InputKind::ButtonDown | InputKind::ButtonUp => {
                    let Some(code) = button_code(event.button) else {
                        continue;
                    };
                    let pressed = event.kind == InputKind::ButtonDown;
                    // Press where the pointer is: the sink sends the position with the button.
                    target.pointer_absolute(x, y);
                    if pressed {
                        if !self.buttons.insert(code) {
                            // Its release was lost; without one the click would be a drag.
                            target.button(code, false);
                        }
                        target.button(code, true);
                    } else if self.buttons.remove(&code) {
                        target.button(code, false);
                    }
                }
                InputKind::Scroll => {
                    target.pointer_absolute(x, y);
                    if event.scroll_y != 0.0 {
                        target.axis(0, event.scroll_y as f64 * SCROLL_STEP);
                    }
                    if event.scroll_x != 0.0 {
                        target.axis(1, event.scroll_x as f64 * SCROLL_STEP);
                    }
                }
            }
        }
        if touched {
            target.touch_frame();
        }
    }

    /// Releases everything still pressed.
    pub fn release(&mut self, target: &impl InputTarget) {
        if !self.touches.is_empty() {
            self.touches.clear();
            target.touch_cancel();
        }
        for code in std::mem::take(&mut self.buttons) {
            target.button(code, false);
        }
    }
}

fn button_code(button: u32) -> Option<u32> {
    match button {
        1 => Some(BTN_LEFT),
        2 => Some(BTN_RIGHT),
        3 => Some(BTN_MIDDLE),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Recorder(RefCell<Vec<String>>);
    impl InputTarget for Recorder {
        fn touch_down(&self, id: u32, at: Point) {
            let ((x, y), (u, v)) = (at.global, at.unit);
            self.0
                .borrow_mut()
                .push(format!("down {id} {x} {y} {u} {v}"));
        }
        fn touch_motion(&self, id: u32, at: Point) {
            let ((x, y), (u, v)) = (at.global, at.unit);
            self.0
                .borrow_mut()
                .push(format!("move {id} {x} {y} {u} {v}"));
        }
        fn touch_up(&self, id: u32) {
            self.0.borrow_mut().push(format!("up {id}"));
        }
        fn touch_cancel(&self) {
            self.0.borrow_mut().push("cancel".into());
        }
        fn touch_frame(&self) {
            self.0.borrow_mut().push("frame".into());
        }
        fn pointer_absolute(&self, x: f64, y: f64) {
            self.0.borrow_mut().push(format!("pointer {x} {y}"));
        }
        fn button(&self, code: u32, pressed: bool) {
            self.0
                .borrow_mut()
                .push(format!("button {code:#x} {pressed}"));
        }
        fn axis(&self, axis: u32, value: f64) {
            self.0.borrow_mut().push(format!("axis {axis} {value}"));
        }
    }

    const AREA: Rect = Rect {
        x: 1920.0,
        y: 100.0,
        width: 1000.0,
        height: 500.0,
    };

    fn event(kind: InputKind, x: f32, y: f32) -> InputEvent {
        InputEvent {
            kind,
            pointer_id: 0,
            x,
            y,
            button: 1,
            scroll_x: 0.0,
            scroll_y: 0.0,
        }
    }

    #[test]
    fn coordinates_stay_inside_the_virtual_output() {
        assert_eq!(AREA.map(0.0, 0.0), (1920.0, 100.0));
        assert_eq!(AREA.map(0.5, 0.5), (2420.0, 350.0));
        let (x, y) = AREA.map(1.0, 1.0);
        assert!(x < 2920.0 && x > 2919.9 && y < 600.0 && y > 599.9);
        assert_eq!(AREA.map(-5.0, f32::NAN), (1920.0, 100.0));
    }

    #[test]
    fn touches_are_framed_and_released_when_the_session_ends() {
        let target = Recorder::default();
        let mut injector = Injector::default();
        injector.apply(
            &target,
            AREA,
            &[
                event(InputKind::TouchDown, 0.0, 0.0),
                event(InputKind::TouchDown, 0.0, 0.0),
                event(InputKind::TouchMove, 0.5, 0.5),
            ],
        );
        // Moves for a touch that never went down are ignored.
        injector.apply(
            &target,
            AREA,
            &[InputEvent {
                pointer_id: 3,
                ..event(InputKind::TouchMove, 0.1, 0.1)
            }],
        );
        injector.apply(&target, AREA, &[event(InputKind::ButtonDown, 0.0, 0.0)]);
        injector.release(&target);
        assert_eq!(
            *target.0.borrow(),
            [
                "down 0 1920 100 0 0",
                // A second down for a held finger means its up was lost.
                "up 0",
                "frame",
                "down 0 1920 100 0 0",
                "move 0 2420 350 0.5 0.5",
                "frame",
                "pointer 1920 100",
                "button 0x110 true",
                "cancel",
                "button 0x110 false",
            ]
        );
    }

    #[test]
    fn a_lost_release_does_not_turn_later_taps_into_drags() {
        let target = Recorder::default();
        let mut injector = Injector::default();
        // The batch with TouchUp and ButtonUp never arrived.
        injector.apply(&target, AREA, &[event(InputKind::TouchDown, 0.0, 0.0)]);
        injector.apply(&target, AREA, &[event(InputKind::ButtonDown, 0.0, 0.0)]);
        target.0.borrow_mut().clear();
        injector.apply(
            &target,
            AREA,
            &[
                event(InputKind::TouchDown, 0.5, 0.5),
                event(InputKind::TouchUp, 0.5, 0.5),
            ],
        );
        injector.apply(
            &target,
            AREA,
            &[
                event(InputKind::ButtonDown, 0.5, 0.5),
                event(InputKind::ButtonUp, 0.5, 0.5),
            ],
        );
        assert_eq!(
            *target.0.borrow(),
            [
                "up 0",
                "frame",
                "down 0 2420 350 0.5 0.5",
                "up 0",
                "frame",
                "pointer 2420 350",
                "button 0x110 false",
                "button 0x110 true",
                "pointer 2420 350",
                "button 0x110 false",
            ]
        );
        // Nothing is left pressed.
        target.0.borrow_mut().clear();
        injector.release(&target);
        assert!(target.0.borrow().is_empty());
    }

    #[test]
    fn scroll_and_unknown_buttons() {
        let target = Recorder::default();
        let mut injector = Injector::default();
        injector.apply(
            &target,
            AREA,
            &[
                InputEvent {
                    scroll_y: 2.0,
                    ..event(InputKind::Scroll, 0.0, 0.0)
                },
                InputEvent {
                    button: 7,
                    ..event(InputKind::ButtonDown, 0.0, 0.0)
                },
            ],
        );
        assert_eq!(*target.0.borrow(), ["pointer 1920 100", "axis 0 30"]);
    }
}
