//! Wayland tablet-v2 acquisition on the window's existing connection and dispatch queue.
use crate::platform_impl::wayland::{self, state::WinitState};
use crate::{
    dpi::LogicalPosition,
    event::{TabletEvent, TabletPhase, WindowEvent},
};
use std::{collections::HashSet, sync::Mutex, time::Duration};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{event_created_child, Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2::ZwpTabletManagerV2,
    zwp_tablet_pad_group_v2::{self, ZwpTabletPadGroupV2},
    zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2,
    zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2,
    zwp_tablet_pad_v2::{self, ZwpTabletPadV2},
    zwp_tablet_seat_v2::{self, ZwpTabletSeatV2},
    zwp_tablet_tool_v2::{self, ZwpTabletToolV2},
    zwp_tablet_v2::{self, ZwpTabletV2},
};

#[derive(Default)]
pub(crate) struct ToolState {
    surface: Option<WlSurface>,
    location: (f64, f64),
    pressure: Option<f32>,
    tilt: Option<(f32, f32)>,
    twist: Option<f32>,
    eraser: bool,
    down: bool,
    buttons: HashSet<u32>,
    phases: Vec<TabletPhase>,
    last_time: u32,
    epoch: u64,
}

impl ToolState {
    fn flush(&mut self, state: &mut WinitState, tool: &ZwpTabletToolV2, time: u32) {
        let Some(surface) = &self.surface else {
            return;
        };
        let window_id = wayland::make_wid(surface);
        let scale = match state.windows.get_mut().get(&window_id) {
            Some(window) => window.lock().unwrap().scale_factor(),
            None => return,
        };
        // Wayland's millisecond clock wraps after ~49 days. Preserve that clock's order.
        if time < self.last_time && self.last_time - time > u32::MAX / 2 {
            self.epoch += 1u64 << 32;
        }
        self.last_time = time;
        let fallback = if self.down {
            TabletPhase::Move
        } else {
            TabletPhase::Hover
        };
        if self.phases.is_empty() {
            self.phases.push(fallback);
        }
        for phase in self.phases.drain(..) {
            state.events_sink.push_window_event(
                WindowEvent::Tablet(TabletEvent {
                    device_id: crate::event::DeviceId(crate::platform_impl::DeviceId::Wayland(
                        wayland::DeviceId,
                    )),
                    pointer_id: u64::from(tool.id().protocol_id()),
                    timestamp: Duration::from_millis(self.epoch + u64::from(time)),
                    phase,
                    location: LogicalPosition::new(self.location.0, self.location.1)
                        .to_physical(scale),
                    pressure: self.pressure,
                    tilt: self.tilt,
                    twist: self.twist,
                    eraser: self.eraser,
                    barrel_button: !self.buttons.is_empty(),
                }),
                window_id,
            );
            if matches!(phase, TabletPhase::Leave | TabletPhase::Cancel) {
                self.surface = None;
            }
        }
    }
}

impl Dispatch<ZwpTabletManagerV2, ()> for WinitState {
    fn event(
        _: &mut Self,
        _: &ZwpTabletManagerV2,
        _: <ZwpTabletManagerV2 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<ZwpTabletSeatV2, ()> for WinitState {
    fn event(
        _: &mut Self,
        _: &ZwpTabletSeatV2,
        _: zwp_tablet_seat_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
    event_created_child!(WinitState, ZwpTabletSeatV2, [
        0 => (ZwpTabletV2, ()),
        1 => (ZwpTabletToolV2, Mutex::<ToolState>::default()),
        2 => (ZwpTabletPadV2, ()),
    ]);
}
impl Dispatch<ZwpTabletV2, ()> for WinitState {
    fn event(
        _: &mut Self,
        proxy: &ZwpTabletV2,
        event: zwp_tablet_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, zwp_tablet_v2::Event::Removed) {
            proxy.destroy();
        }
    }
}
impl Dispatch<ZwpTabletToolV2, Mutex<ToolState>> for WinitState {
    fn event(
        state: &mut Self,
        tool: &ZwpTabletToolV2,
        event: zwp_tablet_tool_v2::Event,
        data: &Mutex<ToolState>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_tablet_tool_v2::{ButtonState, Capability, Event, Type};
        let mut data = data.lock().unwrap();
        match event {
            Event::Type {
                tool_type: WEnum::Value(kind),
            } => data.eraser = kind == Type::Eraser,
            Event::Capability {
                capability: WEnum::Value(axis),
            } => match axis {
                Capability::Pressure => data.pressure = Some(0.0),
                Capability::Tilt => data.tilt = Some((0.0, 0.0)),
                Capability::Rotation => data.twist = Some(0.0),
                _ => (),
            },
            Event::ProximityIn { surface, .. } => {
                data.surface = Some(surface);
                data.phases.push(TabletPhase::Hover);
            }
            Event::ProximityOut => {
                let phase = if data.down {
                    TabletPhase::Cancel
                } else {
                    TabletPhase::Leave
                };
                data.down = false;
                data.buttons.clear();
                data.phases.push(phase);
            }
            Event::Down { .. } => {
                data.down = true;
                data.phases.push(TabletPhase::Down);
            }
            Event::Up => {
                data.down = false;
                data.phases.push(TabletPhase::Up);
            }
            Event::Motion { x, y } => data.location = (x, y),
            Event::Pressure { pressure } => {
                data.pressure = Some(pressure.min(65535) as f32 / 65535.0)
            }
            Event::Tilt { tilt_x, tilt_y } => {
                data.tilt = Some(((tilt_x as f32).to_radians(), (tilt_y as f32).to_radians()))
            }
            Event::Rotation { degrees } => data.twist = Some((degrees as f32).to_radians()),
            Event::Button {
                button,
                state: WEnum::Value(button_state),
                ..
            } => {
                if button_state == ButtonState::Pressed {
                    data.buttons.insert(button);
                } else {
                    data.buttons.remove(&button);
                }
            }
            Event::Frame { time } => data.flush(state, tool, time),
            Event::Removed => {
                data.phases.clear();
                data.phases.push(TabletPhase::Cancel);
                let time = data.last_time;
                data.flush(state, tool, time);
                tool.destroy();
            }
            _ => (),
        }
    }
}

// Pads are enumerated to keep protocol dispatch complete, but their shortcut mapping remains
// separate from pen buttons. Destroy removed objects; groups may create rings and strips.
impl Dispatch<ZwpTabletPadV2, ()> for WinitState {
    fn event(
        _: &mut Self,
        proxy: &ZwpTabletPadV2,
        event: zwp_tablet_pad_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, zwp_tablet_pad_v2::Event::Removed) {
            proxy.destroy();
        }
    }
    event_created_child!(WinitState, ZwpTabletPadV2, [0 => (ZwpTabletPadGroupV2, ())]);
}
impl Dispatch<ZwpTabletPadGroupV2, ()> for WinitState {
    fn event(
        _: &mut Self,
        _: &ZwpTabletPadGroupV2,
        _: zwp_tablet_pad_group_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
    event_created_child!(WinitState, ZwpTabletPadGroupV2, [1 => (ZwpTabletPadRingV2, ()), 2 => (ZwpTabletPadStripV2, ())]);
}
wayland_client::delegate_noop!(WinitState: ignore ZwpTabletPadRingV2);
wayland_client::delegate_noop!(WinitState: ignore ZwpTabletPadStripV2);
