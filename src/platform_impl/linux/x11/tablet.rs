//! XI2 tablet acquisition. Axis numbers are device-local; never assume 2/3/4.
use super::{ffi, mkdid, Device, XConnection};
use crate::{
    dpi::PhysicalPosition,
    event::{ElementState, TabletEvent, TabletPhase},
};
use std::{collections::HashSet, time::Duration};
use x11rb::protocol::{
    xinput::{ConnectionExt as _, XIGetPropertyItems},
    xproto::{AtomEnum, ConnectionExt as _},
};

#[derive(Debug)]
struct Axis {
    number: i32,
    min: f64,
    max: f64,
    value: f64,
}

#[derive(Debug, Default)]
pub(super) struct Tablet {
    pressure: Option<Axis>,
    tilt_x: Option<Axis>,
    tilt_y: Option<Axis>,
    eraser: bool,
    down: bool,
    buttons: HashSet<i32>,
    last: Option<(u32, TabletEvent)>,
    last_time: Option<u32>,
    epoch: u64,
}

fn pen_type(kind: &str) -> Option<bool> {
    match kind.trim_end_matches('\0').to_ascii_lowercase().as_str() {
        "stylus" | "pen" | "airbrush" | "brush" | "pencil" => Some(false),
        "eraser" => Some(true),
        _ => None,
    }
}

fn named_pen(name: &str) -> Option<bool> {
    let tokens: Vec<_> = name.split(|c: char| !c.is_alphabetic()).collect();
    if tokens.iter().any(|t| {
        matches!(
            t.to_ascii_lowercase().as_str(),
            "pad" | "touch" | "touchpad" | "cursor" | "mouse" | "lens"
        )
    }) {
        return None;
    }
    tokens.into_iter().find_map(pen_type)
}

fn tool_type(conn: &XConnection, id: u16) -> Option<String> {
    let xcb = conn.xcb_connection();
    let atom = xcb
        .intern_atom(true, b"Wacom Tool Type")
        .ok()?
        .reply()
        .ok()?
        .atom;
    if atom == 0 {
        return None;
    }
    let reply = xcb
        .xinput_xi_get_property(id, false, atom, AtomEnum::ANY.into(), 0, 64)
        .ok()?
        .reply()
        .ok()?;
    match reply.items {
        XIGetPropertyItems::Data32(items) if reply.type_ == u32::from(AtomEnum::ATOM) => {
            let name = xcb.get_atom_name(*items.first()?).ok()?.reply().ok()?.name;
            String::from_utf8(name).ok()
        }
        XIGetPropertyItems::Data8(items) if reply.type_ == u32::from(AtomEnum::STRING) => {
            String::from_utf8(items).ok()
        }
        _ => None,
    }
}

impl Tablet {
    pub(super) fn discover(
        info: &ffi::XIDeviceInfo,
        conn: &XConnection,
        name: &str,
    ) -> Option<Self> {
        if info.enabled == 0 || !matches!(info._use, ffi::XISlavePointer | ffi::XIFloatingSlave) {
            return None;
        }
        let mut tablet = Self::default();
        for &class in Device::classes(info) {
            let kind = unsafe { (*class)._type };
            // Touchpads, touchscreens and tablet pads can also advertise pressure.
            if kind == ffi::XITouchClass {
                return None;
            }
            if kind != ffi::XIValuatorClass {
                continue;
            }
            let axis = unsafe { &*(class as *const ffi::XIValuatorClassInfo) };
            if axis.label == 0
                || axis.mode != ffi::XIModeAbsolute
                || !axis.min.is_finite()
                || !axis.max.is_finite()
                || axis.max <= axis.min
            {
                continue;
            }
            let label = conn
                .xcb_connection()
                .get_atom_name(axis.label as u32)
                .ok()?
                .reply()
                .ok()?
                .name;
            let slot = match label.as_slice() {
                b"Abs Pressure" => &mut tablet.pressure,
                b"Abs Tilt X" => &mut tablet.tilt_x,
                b"Abs Tilt Y" => &mut tablet.tilt_y,
                _ => continue,
            };
            *slot = Some(Axis {
                number: axis.number,
                min: axis.min,
                max: axis.max,
                value: if axis.value.is_finite() {
                    axis.value
                } else {
                    0.0
                },
            });
        }
        tablet.pressure.as_ref()?;
        tablet.eraser = match tool_type(conn, info.deviceid as u16) {
            Some(kind) => pen_type(&kind)?, // Explicit PAD/TOUCH/CURSOR must never fall back.
            None => named_pen(name)?,
        };
        Some(tablet)
    }

    fn update_axes(&mut self, mask: &[u8], values: &[f64]) {
        let mut values = values.iter();
        for number in 0..mask.len() * 8 {
            if mask[number / 8] & (1 << (number % 8)) == 0 {
                continue;
            }
            let Some(&value) = values.next() else {
                break;
            };
            if !value.is_finite() {
                continue;
            }
            for axis in [&mut self.pressure, &mut self.tilt_x, &mut self.tilt_y]
                .into_iter()
                .flatten()
            {
                if axis.number == number as i32 {
                    axis.value = value;
                }
            }
        }
    }

    pub(super) fn sample(
        &mut self,
        event: &ffi::XIDeviceEvent,
        button: Option<ElementState>,
    ) -> TabletEvent {
        // XI2 packs values only for set mask bits, including axes we do not consume.
        if event.valuators.mask_len > 0 && !event.valuators.mask.is_null() {
            let mask = unsafe {
                std::slice::from_raw_parts(event.valuators.mask, event.valuators.mask_len as usize)
            };
            let count = mask.iter().map(|byte| byte.count_ones() as usize).sum();
            if count > 0 && !event.valuators.values.is_null() {
                self.update_axes(mask, unsafe {
                    std::slice::from_raw_parts(event.valuators.values, count)
                });
            }
        }
        let phase = match (button, event.detail) {
            (Some(ElementState::Pressed), 1) => {
                self.down = true;
                TabletPhase::Down
            }
            (Some(ElementState::Released), 1) => {
                self.down = false;
                TabletPhase::Up
            }
            (edge, detail) => {
                match edge {
                    Some(ElementState::Pressed) => {
                        self.buttons.insert(detail);
                    }
                    Some(ElementState::Released) => {
                        self.buttons.remove(&detail);
                    }
                    None => (),
                }
                if self.down {
                    TabletPhase::Move
                } else {
                    TabletPhase::Hover
                }
            }
        };
        let time = event.time as u32;
        if let Some(previous) = self.last_time {
            if time < previous && previous - time > u32::MAX / 2 {
                self.epoch += 1u64 << 32;
            }
        }
        self.last_time = Some(time);
        let sample = TabletEvent {
            device_id: mkdid(event.sourceid as u16),
            pointer_id: event.sourceid as u64,
            timestamp: Duration::from_millis(self.epoch + u64::from(time)),
            phase,
            // event_x/y already include X server mapping to the target window.
            location: PhysicalPosition::new(event.event_x, event.event_y),
            pressure: self
                .pressure
                .as_ref()
                .map(|a| ((a.value - a.min) / (a.max - a.min)).clamp(0.0, 1.0) as f32),
            tilt: self
                .tilt_x
                .as_ref()
                .zip(self.tilt_y.as_ref())
                .map(|(x, y)| ((x.value as f32).to_radians(), (y.value as f32).to_radians())),
            twist: None,
            eraser: self.eraser,
            barrel_button: !self.buttons.is_empty(),
        };
        self.last = Some((event.event as u32, sample));
        sample
    }

    pub(super) fn cancel(&mut self) -> Option<(u32, TabletEvent)> {
        self.down = false;
        self.buttons.clear();
        self.last.take().map(|(window, mut sample)| {
            sample.phase = TabletPhase::Cancel;
            sample.barrel_button = false;
            (window, sample)
        })
    }

    pub(super) fn cancel_window(&mut self, window: u32) -> Option<(u32, TabletEvent)> {
        if self
            .last
            .as_ref()
            .is_some_and(|(last_window, _)| *last_window == window)
        {
            self.cancel()
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fast_regression_xi2_sparse_pressure_and_stationary_button_edges() {
        let mut tablet = Tablet {
            pressure: Some(Axis {
                number: 9,
                min: 10.0,
                max: 110.0,
                value: 10.0,
            }),
            eraser: true,
            ..Tablet::default()
        };
        let mut event: ffi::XIDeviceEvent = unsafe { std::mem::zeroed() };
        event.sourceid = 12;
        event.deviceid = 2;
        event.event = 42;
        event.detail = 1;
        event.time = u32::MAX as _;
        let mut mask = [1u8, 2];
        let mut values = [900.0, 60.0];
        event.valuators.mask_len = 2;
        event.valuators.mask = mask.as_mut_ptr();
        event.valuators.values = values.as_mut_ptr();
        let down = tablet.sample(&event, Some(ElementState::Pressed));
        assert_eq!(down.pressure, Some(0.5));
        assert!(down.eraser);
        assert_eq!(down.phase, TabletPhase::Down);
        assert_eq!(down.device_id, mkdid(12));
        values[1] = 110.0;
        event.time = 2;
        event.detail = 2;
        let barrel = tablet.sample(&event, Some(ElementState::Pressed));
        assert_eq!(barrel.pressure, Some(1.0));
        assert_eq!(barrel.phase, TabletPhase::Move);
        assert!(barrel.barrel_button);
        assert!(barrel.timestamp > down.timestamp);
        assert!(tablet.cancel_window(43).is_none());
        // Absent or nonfinite axes retain their last known value.
        values[1] = f64::NAN;
        event.valuators.values = values.as_mut_ptr();
        assert_eq!(tablet.sample(&event, None).pressure, Some(1.0));
        event.valuators.mask_len = 0;
        event.valuators.mask = std::ptr::null_mut();
        event.detail = 1;
        assert_eq!(
            tablet.sample(&event, Some(ElementState::Released)).phase,
            TabletPhase::Up
        );
        let (window, cancel) = tablet.cancel().unwrap();
        assert_eq!(window, 42);
        assert_eq!(cancel.phase, TabletPhase::Cancel);
        assert!(!cancel.barrel_button);
        assert!(tablet.cancel().is_none());
        event.time = 3;
        let hover = tablet.sample(&event, None);
        assert_eq!(hover.phase, TabletPhase::Hover);
        assert!(!hover.barrel_button);
        assert!(hover.timestamp > barrel.timestamp);
    }
    #[test]
    fn fast_regression_xi2_tool_type_excludes_pressure_pads_and_touch() {
        for kind in ["PAD", "TOUCH", "CURSOR", "mouse", "touchpad"] {
            assert_eq!(pen_type(kind), None);
        }
        assert_eq!(pen_type("STYLUS"), Some(false));
        assert_eq!(pen_type("ERASER"), Some(true));
        assert_eq!(named_pen("Vendor Pen and Touch Pad"), None);
        assert_eq!(named_pen("Vendor Pen (0x12)"), Some(false));
    }
}
