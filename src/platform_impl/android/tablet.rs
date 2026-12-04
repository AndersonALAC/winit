//! Native pen samples never pass through the finger gesture recognizer.
use crate::{
    dpi::PhysicalPosition,
    event::{DeviceId, TabletEvent, TabletPhase},
};
use android_activity::input::{Axis, MotionAction, MotionEvent, ToolType};
use std::{cell::RefCell, collections::HashSet};

thread_local! {
    static CONTACTS: RefCell<HashSet<(i32, i32)>> = RefCell::new(HashSet::new());
}

#[derive(Clone, Copy, Default)]
struct Axes {
    pressure: bool,
    tilt: bool,
}

fn axes(app: &android_activity::AndroidApp, device: i32, source: i32) -> Axes {
    use jni::{objects::JValue, JavaVM};
    // AndroidApp owns this VM throughout the event-loop callback. Local references are bounded
    // by the JNI local frame, and neither VM nor Java objects are retained beyond it.
    let Ok(vm) = (unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }) else {
        return Axes::default();
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return Axes::default();
    };
    let result: Result<Axes, jni::errors::Error> = env.with_local_frame(8, |env| {
        let device = env
            .call_static_method(
                "android/view/InputDevice",
                "getDevice",
                "(I)Landroid/view/InputDevice;",
                &[JValue::Int(device)],
            )?
            .l()?;
        if device.is_null() {
            return Ok(Axes::default());
        }
        let mut supports = |axis| -> Result<bool, jni::errors::Error> {
            Ok(!env
                .call_method(
                    &device,
                    "getMotionRange",
                    "(II)Landroid/view/InputDevice$MotionRange;",
                    &[JValue::Int(axis), JValue::Int(source)],
                )?
                .l()?
                .is_null())
        };
        Ok(Axes {
            pressure: supports(2)?,
            tilt: supports(25)? && supports(8)?,
        })
    });
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    result.unwrap_or_default()
}

pub(super) fn emit(
    app: &android_activity::AndroidApp,
    event: &MotionEvent<'_>,
    device_id: DeviceId,
    mut send: impl FnMut(TabletEvent),
) {
    if !event
        .pointers()
        .any(|p| matches!(p.tool_type(), ToolType::Stylus | ToolType::Eraser))
    {
        return;
    }
    let axes = axes(app, event.device_id(), u32::from(event.source()) as i32);
    let phase = match event.action() {
        MotionAction::Down | MotionAction::PointerDown => TabletPhase::Down,
        MotionAction::Up | MotionAction::PointerUp => TabletPhase::Up,
        MotionAction::Move => TabletPhase::Move,
        MotionAction::HoverEnter | MotionAction::HoverMove => TabletPhase::Hover,
        MotionAction::HoverExit => TabletPhase::Leave,
        MotionAction::Cancel => TabletPhase::Cancel,
        MotionAction::ButtonPress | MotionAction::ButtonRelease => TabletPhase::Hover,
        _ => return,
    };
    for pointer in event.pointers() {
        if !matches!(pointer.tool_type(), ToolType::Stylus | ToolType::Eraser) {
            continue;
        }
        if matches!(phase, TabletPhase::Down | TabletPhase::Up)
            && pointer.pointer_index() != event.pointer_index()
        {
            continue;
        }
        let phase = CONTACTS.with(|contacts| {
            let mut contacts = contacts.borrow_mut();
            let key = (event.device_id(), pointer.pointer_id());
            if matches!(
                event.action(),
                MotionAction::ButtonPress | MotionAction::ButtonRelease
            ) {
                return if contacts.contains(&key) {
                    TabletPhase::Move
                } else {
                    TabletPhase::Hover
                };
            }
            match phase {
                TabletPhase::Down => {
                    contacts.insert(key);
                }
                TabletPhase::Up | TabletPhase::Cancel | TabletPhase::Leave | TabletPhase::Hover => {
                    contacts.remove(&key);
                }
                TabletPhase::Move => {}
            }
            phase
        });
        let make =
            |time: i64, x: f32, y: f32, pressure: f32, tilt: f32, orientation: f32, phase| {
                TabletEvent {
                    device_id,
                    pointer_id: pointer.pointer_id() as u64,
                    timestamp: std::time::Duration::from_nanos(time.max(0) as u64),
                    phase,
                    location: PhysicalPosition::new(x as f64, y as f64),
                    pressure: (axes.pressure && pressure.is_finite())
                        .then(|| pressure.clamp(0.0, 1.0)),
                    // Android orientation zero points up; positive rotation points right.
                    tilt: (axes.tilt && tilt.is_finite() && orientation.is_finite())
                        .then(|| (tilt * orientation.sin(), -tilt * orientation.cos())),
                    twist: None,
                    eraser: pointer.tool_type() == ToolType::Eraser,
                    barrel_button: event.button_state().stylus_primary()
                        || event.button_state().stylus_secondary(),
                }
            };
        if matches!(
            event.action(),
            MotionAction::Move | MotionAction::Up | MotionAction::PointerUp
        ) {
            for history in pointer.history() {
                send(make(
                    history.event_time(),
                    history.x(),
                    history.y(),
                    history.axis_value(Axis::Pressure),
                    history.axis_value(Axis::Tilt),
                    history.axis_value(Axis::Orientation),
                    TabletPhase::Move,
                ));
            }
        }
        send(make(
            event.event_time(),
            pointer.x(),
            pointer.y(),
            pointer.pressure(),
            pointer.axis_value(Axis::Tilt),
            pointer.orientation(),
            phase,
        ));
    }
}
