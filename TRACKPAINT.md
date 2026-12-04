# Local input patch

Based on the crates.io winit 0.30.13 release archive; upstream licenses are retained.

The iOS adapter forwards coalesced UITouch samples with the original contact ID and original
monotonic sample timestamp. Stationary historical samples remain Moves. The public Touch record
adds an optional timestamp; other backends leave it absent. TrackPaint keeps event-loop receipt
time separate for gesture deadlines and uses sample time for velocity-dependent painting.

This replaces the formerly untracked modification of the local Cargo registry copy. There is
one production winit dependency, selected by the workspace patch; no alternate input owner.

## Pressure metadata (stroke start)

`WindowEvent::PointerPressure` carries pressure facts the upstream event set cannot express.
It never starts, moves or ends a pointer; it qualifies the event it names, and the shell handles
it before egui. Patching the views is the only way to reach these values: winit builds
`MouseInput`/`Touch` from the native event and discards them.

* macOS `MouseDown`: queued before every primary-press `MouseInput`. It carries the press's
  pressure only when the `NSEvent` subtype is `NSEventSubtypeTabletPoint` (a tablet reports
  real pen pressure on the press itself), otherwise `None`, so a later mouse press never
  inherits tablet pressure. An ordinary mouse reports a binary pressure, and `stage` may only
  be read on pressure events. Force Touch pressure still arrives via `TouchpadPressure`.
* macOS `TabletDrag`: the pressure of a tablet-point `mouseDragged:` event, queued before its
  `CursorMoved`.
* iOS `TouchForceEstimated`: queued before a Pencil `Touch` whose force is in
  `estimatedPropertiesExpectingUpdates`, with its `estimationUpdateIndex`.
* iOS `TouchForceUpdated`: from `touchesEstimatedPropertiesUpdated:`, the final force for an
  `estimationUpdateIndex` once force no longer expects updates.

## Editing interaction gestures (iOS)

`WinitView` and `WinitViewController` return `UIEditingInteractionConfigurationNone` from
`editingInteractionConfiguration`. The canvas owns three-finger swipes, the three-finger scrub
and pinches through Gesture controls; the iPadOS text-editing gestures (three-finger undo/redo
swipe, three-finger pinch copy/paste) would otherwise claim the same contacts.

## Hardware keyboard (iOS)

Upstream reports keys on iOS only through `UIKeyInput` while `WinitView` edits text, so
hardware-keyboard shortcuts, modifiers and named keys never arrived. `WinitUIWindow` overrides
`pressesBegan/Ended/Cancelled:withEvent:` and `keyboard.rs` turns each `UIKey` into
`ModifiersChanged` (when the flags change) and `KeyboardInput`: the physical key from its HID
usage, the logical key named or from `charactersIgnoringModifiers`, and text without Control or
Command. The window passes presses on to UIKit while the view edits text (UIKit types them
through `UIKeyInput`) or while another controller is presented. `WinitViewController` can become
first responder and does so when it appears and when text editing ends, so presses keep arriving
without an on-screen keyboard. Focus loss releases held modifiers.
