//! TrackPaint patch: hardware keyboard presses as `KeyboardInput` and `ModifiersChanged`.
//!
//! Upstream winit reports keys on iOS only through `UIKeyInput` while the view edits text, so
//! shortcuts, modifiers and named keys from a hardware keyboard never arrived. UIKit delivers
//! presses up the responder chain to the window; `WinitUIWindow` hands them here.
use std::cell::Cell;

use objc2_foundation::{MainThreadMarker, NSSet};
use objc2_ui_kit::{UIKeyModifierFlags, UIPress};

use super::app_state::{self, EventWrapper};
use crate::event::{ElementState, Event, KeyEvent, Modifiers, WindowEvent};
use crate::keyboard::{Key, KeyCode, KeyLocation, ModifiersState, NamedKey, PhysicalKey};
use crate::platform_impl::platform::DEVICE_ID;
use crate::platform_impl::KeyEventExtra;
use crate::window::WindowId as RootWindowId;

thread_local! {
    static MODIFIERS: Cell<ModifiersState> = Cell::new(ModifiersState::empty());
}

pub(crate) fn handle_presses(
    mtm: MainThreadMarker,
    window_id: RootWindowId,
    presses: &NSSet<UIPress>,
    state: ElementState,
) {
    let mut events = Vec::new();
    for press in presses {
        let Some(key) = (unsafe { press.key(mtm) }) else {
            continue;
        };
        let flags = unsafe { key.modifierFlags() };
        let mut modifiers = ModifiersState::empty();
        modifiers.set(ModifiersState::SHIFT, flags.contains(UIKeyModifierFlags::UIKeyModifierShift));
        modifiers
            .set(ModifiersState::CONTROL, flags.contains(UIKeyModifierFlags::UIKeyModifierControl));
        modifiers.set(ModifiersState::ALT, flags.contains(UIKeyModifierFlags::UIKeyModifierAlternate));
        modifiers.set(ModifiersState::SUPER, flags.contains(UIKeyModifierFlags::UIKeyModifierCommand));
        let code = key_code(unsafe { key.keyCode() }.0);
        // A modifier key's own release still reports its flag on some keyboards.
        let modifiers = match (state, code.and_then(modifier_of)) {
            (ElementState::Released, Some(modifier)) => modifiers - modifier,
            (ElementState::Pressed, Some(modifier)) => modifiers | modifier,
            _ => modifiers,
        };
        push_modifiers(&mut events, window_id, modifiers);
        let named = code.and_then(named_key);
        let logical_key = match named {
            Some(named) => Key::Named(named),
            None => {
                let characters = unsafe { key.charactersIgnoringModifiers() }.to_string();
                if characters.is_empty() {
                    continue;
                }
                Key::Character(characters.as_str().into())
            },
        };
        let text = (state == ElementState::Pressed
            && !modifiers.intersects(ModifiersState::CONTROL | ModifiersState::SUPER))
        .then(|| unsafe { key.characters() }.to_string())
        .filter(|text| !text.is_empty() && !text.chars().any(char::is_control))
        .map(|text| text.as_str().into());
        let location = match code {
            Some(KeyCode::ShiftLeft | KeyCode::ControlLeft | KeyCode::AltLeft | KeyCode::SuperLeft) => {
                KeyLocation::Left
            },
            Some(
                KeyCode::ShiftRight | KeyCode::ControlRight | KeyCode::AltRight | KeyCode::SuperRight,
            ) => KeyLocation::Right,
            Some(code) if numpad(code) => KeyLocation::Numpad,
            _ => KeyLocation::Standard,
        };
        events.push(EventWrapper::StaticEvent(Event::WindowEvent {
            window_id,
            event: WindowEvent::KeyboardInput {
                device_id: DEVICE_ID,
                event: KeyEvent {
                    physical_key: code.map_or(
                        PhysicalKey::Unidentified(crate::keyboard::NativeKeyCode::Unidentified),
                        PhysicalKey::Code,
                    ),
                    logical_key,
                    text,
                    location,
                    state,
                    repeat: false,
                    platform_specific: KeyEventExtra {},
                },
                is_synthetic: false,
            },
        }));
    }
    if !events.is_empty() {
        app_state::handle_nonuser_events(mtm, events);
    }
}

/// Releases held modifiers when the window stops receiving presses (focus loss).
pub(crate) fn clear_modifiers(mtm: MainThreadMarker, window_id: RootWindowId) {
    let mut events = Vec::new();
    push_modifiers(&mut events, window_id, ModifiersState::empty());
    if !events.is_empty() {
        app_state::handle_nonuser_events(mtm, events);
    }
}

fn push_modifiers(events: &mut Vec<EventWrapper>, window_id: RootWindowId, state: ModifiersState) {
    if MODIFIERS.with(|last| last.replace(state)) != state {
        events.push(EventWrapper::StaticEvent(Event::WindowEvent {
            window_id,
            event: WindowEvent::ModifiersChanged(Modifiers::from(state)),
        }));
    }
}

fn modifier_of(code: KeyCode) -> Option<ModifiersState> {
    Some(match code {
        KeyCode::ShiftLeft | KeyCode::ShiftRight => ModifiersState::SHIFT,
        KeyCode::ControlLeft | KeyCode::ControlRight => ModifiersState::CONTROL,
        KeyCode::AltLeft | KeyCode::AltRight => ModifiersState::ALT,
        KeyCode::SuperLeft | KeyCode::SuperRight => ModifiersState::SUPER,
        _ => return None,
    })
}

fn numpad(code: KeyCode) -> bool {
    use KeyCode::*;
    matches!(
        code,
        NumLock
            | NumpadDivide
            | NumpadMultiply
            | NumpadSubtract
            | NumpadAdd
            | NumpadEnter
            | Numpad0
            | Numpad1
            | Numpad2
            | Numpad3
            | Numpad4
            | Numpad5
            | Numpad6
            | Numpad7
            | Numpad8
            | Numpad9
            | NumpadDecimal
            | NumpadEqual
    )
}

/// The keys whose logical value is a name rather than the characters they type.
fn named_key(code: KeyCode) -> Option<NamedKey> {
    use KeyCode::*;
    Some(match code {
        Enter | NumpadEnter => NamedKey::Enter,
        Escape => NamedKey::Escape,
        Backspace => NamedKey::Backspace,
        Tab => NamedKey::Tab,
        Space => NamedKey::Space,
        CapsLock => NamedKey::CapsLock,
        F1 => NamedKey::F1,
        F2 => NamedKey::F2,
        F3 => NamedKey::F3,
        F4 => NamedKey::F4,
        F5 => NamedKey::F5,
        F6 => NamedKey::F6,
        F7 => NamedKey::F7,
        F8 => NamedKey::F8,
        F9 => NamedKey::F9,
        F10 => NamedKey::F10,
        F11 => NamedKey::F11,
        F12 => NamedKey::F12,
        Insert => NamedKey::Insert,
        Home => NamedKey::Home,
        PageUp => NamedKey::PageUp,
        Delete => NamedKey::Delete,
        End => NamedKey::End,
        PageDown => NamedKey::PageDown,
        ArrowRight => NamedKey::ArrowRight,
        ArrowLeft => NamedKey::ArrowLeft,
        ArrowDown => NamedKey::ArrowDown,
        ArrowUp => NamedKey::ArrowUp,
        NumLock => NamedKey::NumLock,
        ShiftLeft | ShiftRight => NamedKey::Shift,
        ControlLeft | ControlRight => NamedKey::Control,
        AltLeft | AltRight => NamedKey::Alt,
        SuperLeft | SuperRight => NamedKey::Super,
        _ => return None,
    })
}

/// USB HID keyboard usage (`UIKeyboardHIDUsage`) to the physical key.
fn key_code(usage: i64) -> Option<KeyCode> {
    use KeyCode::*;
    const LETTERS: [KeyCode; 26] = [
        KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM, KeyN, KeyO,
        KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ,
    ];
    const DIGITS: [KeyCode; 10] =
        [Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9, Digit0];
    const F_KEYS: [KeyCode; 12] = [F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12];
    const NUMPAD: [KeyCode; 10] = [
        Numpad1, Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8, Numpad9, Numpad0,
    ];
    Some(match usage {
        0x04..=0x1D => LETTERS[(usage - 0x04) as usize],
        0x1E..=0x27 => DIGITS[(usage - 0x1E) as usize],
        0x28 => Enter,
        0x29 => Escape,
        0x2A => Backspace,
        0x2B => Tab,
        0x2C => Space,
        0x2D => Minus,
        0x2E => Equal,
        0x2F => BracketLeft,
        0x30 => BracketRight,
        0x31 | 0x32 => Backslash,
        0x33 => Semicolon,
        0x34 => Quote,
        0x35 => Backquote,
        0x36 => Comma,
        0x37 => Period,
        0x38 => Slash,
        0x39 => CapsLock,
        0x3A..=0x45 => F_KEYS[(usage - 0x3A) as usize],
        0x46 => PrintScreen,
        0x47 => ScrollLock,
        0x48 => Pause,
        0x49 => Insert,
        0x4A => Home,
        0x4B => PageUp,
        0x4C => Delete,
        0x4D => End,
        0x4E => PageDown,
        0x4F => ArrowRight,
        0x50 => ArrowLeft,
        0x51 => ArrowDown,
        0x52 => ArrowUp,
        0x53 => NumLock,
        0x54 => NumpadDivide,
        0x55 => NumpadMultiply,
        0x56 => NumpadSubtract,
        0x57 => NumpadAdd,
        0x58 => NumpadEnter,
        0x59..=0x62 => NUMPAD[(usage - 0x59) as usize],
        0x63 => NumpadDecimal,
        0x64 => IntlBackslash,
        0x67 => NumpadEqual,
        0xE0 => ControlLeft,
        0xE1 => ShiftLeft,
        0xE2 => AltLeft,
        0xE3 => SuperLeft,
        0xE4 => ControlRight,
        0xE5 => ShiftRight,
        0xE6 => AltRight,
        0xE7 => SuperRight,
        _ => return None,
    })
}
