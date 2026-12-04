//! TrackPaint patch: hands the screen over from the pre-rotation frame to the first frame
//! rendered for the new interface orientation, without a frame in which either is shown under
//! the other's geometry.
//!
//! The geometry of a rotation (the system's scene turn, the view's new bounds and the
//! counter-rotation set in `viewWillTransitionToSize:`) reaches the screen with main-thread Core
//! Animation commits, while drawables come from the surface owner thread on their own schedule.
//! Swapping drawable contents and layer properties in one step proved impossible to make
//! atomic on device (even transactional presents showed the new layer state over the old
//! contents for one frame). So no layer property changes at the hand-over:
//!
//! 1. `begin` (main thread, `viewWillTransitionToSize:`) covers the view with a snapshot of the
//!    frame on screen, turned by the inverse of the interface turn so it keeps its physical
//!    place under the new geometry. It covers the Metal layer, whatever that shows meanwhile.
//! 2. The app calls `arm()` before presenting its first frame drawn for the new orientation.
//! 3. `present` (surface owner thread) presents ordinarily; for the armed frame it waits for the
//!    frame's GPU work and then removes the snapshot a few display frames later, once the new
//!    drawable is on screen underneath. Both layers show the artwork at the same physical place,
//!    so their overlap is invisible and no ordering between them matters.
//!
//! While `commit_pending()` (from `begin` until Core Animation has committed that pass) the app
//! defers its frame, so a slow first frame cannot hold back the commit carrying the snapshot.
//! Outside a rotation, `present` only checks one flag and presents unchanged.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI8, Ordering};
use std::sync::Mutex;

use core_foundation::base::{CFIndex, CFRelease};
use core_foundation::runloop::{
    kCFRunLoopBeforeWaiting, kCFRunLoopCommonModes, CFRunLoopActivity, CFRunLoopAddObserver,
    CFRunLoopGetMain, CFRunLoopObserverCreate, CFRunLoopObserverRef, CFRunLoopWakeUp,
};
use objc2::encode::{Encode, Encoding};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{msg_send, msg_send_id};
use objc2_foundation::{ns_string, CGFloat, CGRect, MainThreadMarker, NSArray, NSString};

static OCCLUDED: AtomicBool = AtomicBool::new(false);

static ARMED: AtomicBool = AtomicBool::new(false);
/// Whether the app keeps its content fixed to the device (set by the view controller).
pub(crate) static KEEPS_CONTENT_FIXED: AtomicBool = AtomicBool::new(false);
/// Interface quarter turns (clockwise from portrait) at the last layout, or -1.
static LAST_LAYOUT_TURN: AtomicI8 = AtomicI8::new(-1);
/// The current window was begun from layout; `viewWillTransitionToSize:` must not add another.
static BEGUN_FROM_LAYOUT: AtomicBool = AtomicBool::new(false);
/// The hand-over frame is on screen (its GPU work done, plus a few refreshes).
static HANDED_OVER: AtomicBool = AtomicBool::new(false);
/// The system turn of the current window has completed.
static TURN_COMPLETED: AtomicBool = AtomicBool::new(false);
/// When the current window began.
static WINDOW_SINCE: Mutex<Option<std::time::Instant>> = Mutex::new(None);
const TURN_LIMIT: std::time::Duration = std::time::Duration::from_millis(1500);
/// Set by `begin`, cleared right after Core Animation commits that run-loop pass.
static COMMIT_PENDING: AtomicBool = AtomicBool::new(false);
/// Core Animation's commit observer order (see `event_loop.rs`); ours runs right after it.
const AFTER_CORE_ANIMATION_COMMIT: CFIndex = 0x1e8480 + 1;
/// Mirrors `WINDOW.is_some()` for the surface owner's per-present check.
static WINDOW_OPEN: AtomicBool = AtomicBool::new(false);
static WINDOW: Mutex<Option<RotationWindow>> = Mutex::new(None);
static EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// How long the snapshot stays after the hand-over frame's GPU work completed: two to three
/// display refreshes for the compositor to latch the new drawable.
const SNAPSHOT_LINGER_NS: i64 = 40_000_000;

/// What a pending hand-over restores.
struct RotationWindow {
    host: Retained<AnyObject>,
    snapshot: Option<Retained<AnyObject>>,
    /// Every sublayer whose contents gravity the transition changed, with its original value.
    gravities: Vec<(Retained<AnyObject>, Retained<NSString>)>,
}
// SAFETY: created, used and dropped only on the main thread; the mutex makes the static legal.
unsafe impl Send for RotationWindow {}

#[repr(C)]
#[derive(Clone, Copy)]
struct AffineTransform {
    a: CGFloat,
    b: CGFloat,
    c: CGFloat,
    d: CGFloat,
    tx: CGFloat,
    ty: CGFloat,
}

unsafe impl Encode for AffineTransform {
    const ENCODING: Encoding = Encoding::Struct("CGAffineTransform", &[CGFloat::ENCODING; 6]);
}

/// Read-only hand-over trace (epoch milliseconds) for the rotation journey's evidence.
pub fn record(event: impl FnOnce() -> String) {
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0);
    let mut events = EVENTS.lock().unwrap();
    if events.len() >= 96 {
        events.remove(0);
    }
    events.push(format!("{at:.1} {}", event()));
}

pub fn events() -> Vec<String> {
    EVENTS.lock().unwrap().clone()
}

/// Hidden scene geometry is not a visible rotation. UIKit can lay it out without a
/// transition completion callback, so a cover created there has no hand-over owner.
/// Retire only this owner's cover at the lifecycle boundary; document/render state survives.
pub(crate) fn set_occluded(occluded: bool) {
    OCCLUDED.store(occluded, Ordering::Release);
    LAST_LAYOUT_TURN.store(-1, Ordering::Release);
    BEGUN_FROM_LAYOUT.store(false, Ordering::Release);
    ARMED.store(false, Ordering::Release);
    COMMIT_PENDING.store(false, Ordering::Release);
    remove_cover_on_main();
    record(|| format!("scene occluded={occluded}"));
}

pub(crate) fn is_occluded() -> bool {
    OCCLUDED.load(Ordering::Acquire)
}

/// Step 1, main thread, inside `viewWillTransitionToSize:`. `view` is the Metal view, `host` its
/// layer, and `interface_turn` the angle of the coordinator's target transform.
pub(crate) fn begin(
    view: &AnyObject,
    host: &AnyObject,
    gravities: Vec<(Retained<AnyObject>, Retained<NSString>)>,
    interface_turn: f64,
    bounds_already_turned: bool,
) {
    let Some(host) = (unsafe { Retained::retain(host as *const AnyObject as *mut AnyObject) })
    else {
        return;
    };
    if BEGUN_FROM_LAYOUT.swap(false, Ordering::AcqRel) && WINDOW_OPEN.load(Ordering::Acquire) {
        record(|| format!("begin turn={interface_turn:.3} (covered at layout)"));
        return;
    }
    let mut window = WINDOW.lock().unwrap();
    let snapshot = unsafe {
        // The frame on screen now, as the render server shows it (Metal contents included).
        let snapshot: Option<Retained<AnyObject>> =
            msg_send_id![view, snapshotViewAfterScreenUpdates: false];
        snapshot.map(|snapshot| {
            let mut bounds: CGRect = msg_send![view, bounds];
            if bounds_already_turned && (interface_turn.abs() - std::f64::consts::FRAC_PI_2).abs() < 0.01 {
                // Laid out already: the snapshot shows the pre-rotation (swapped) shape, centred.
                let (w, h) = (bounds.size.width, bounds.size.height);
                bounds.origin.x += (w - h) / 2.0;
                bounds.origin.y += (h - w) / 2.0;
                bounds.size.width = h;
                bounds.size.height = w;
            }
            let _: () = msg_send![&snapshot, setFrame: bounds];
            let _: () = msg_send![&snapshot, setUserInteractionEnabled: false];
            // Flexible margins keep it centred while the view's bounds change shape.
            let _: () = msg_send![&snapshot, setAutoresizingMask: 0b101101_usize];
            let (sin, cos) = (-interface_turn).sin_cos();
            let turn = AffineTransform { a: cos, b: sin, c: -sin, d: cos, tx: 0.0, ty: 0.0 };
            let _: () = msg_send![&snapshot, setTransform: turn];
            let _: () = msg_send![view, addSubview: &*snapshot];
            snapshot
        })
    };
    record(|| format!("begin turn={interface_turn:.3} snapshot={}", snapshot.is_some()));
    match window.as_mut() {
        // Overlapping rotations: the older snapshot already shows the pre-rotation frame; keep
        // it, turned on, and drop the new snapshot of an in-between state.
        Some(pending) => {
            if let Some(snapshot) = snapshot {
                let _: () = unsafe { msg_send![&snapshot, removeFromSuperview] };
            }
            if let Some(older) = pending.snapshot.as_ref() {
                unsafe {
                    let current: AffineTransform = msg_send![older, transform];
                    let (sin, cos) = (-interface_turn).sin_cos();
                    let turned = AffineTransform {
                        a: current.a * cos + current.b * -sin,
                        b: current.a * sin + current.b * cos,
                        c: current.c * cos + current.d * -sin,
                        d: current.c * sin + current.d * cos,
                        tx: 0.0,
                        ty: 0.0,
                    };
                    let _: () = msg_send![older, setTransform: turned];
                }
            }
        },
        None => *window = Some(RotationWindow { host, snapshot, gravities }),
    }
    WINDOW_OPEN.store(true, Ordering::Release);
    ARMED.store(false, Ordering::Release);
    HANDED_OVER.store(false, Ordering::Release);
    TURN_COMPLETED.store(false, Ordering::Release);
    *WINDOW_SINCE.lock().unwrap() = Some(std::time::Instant::now());
    if !COMMIT_PENDING.swap(true, Ordering::AcqRel) {
        observe_commit();
    }
}

fn observe_commit() {
    extern "C" fn committed(_: CFRunLoopObserverRef, _: CFRunLoopActivity, _: *mut c_void) {
        COMMIT_PENDING.store(false, Ordering::Release);
        record(|| "committed".to_owned());
        // The app deferred its redraw while the view was being displayed, and a display request
        // made during display is dropped (device evidence: no frame for ~430 ms, until the
        // transition's end laid the view out again). Ask for display again now that the commit
        // is out, and run another loop pass to deliver it.
        if let Some(window) = WINDOW.lock().unwrap().as_ref() {
            let _: () = unsafe { msg_send![&window.host, setNeedsDisplay] };
        }
        unsafe { CFRunLoopWakeUp(CFRunLoopGetMain()) };
    }
    unsafe {
        let observer = CFRunLoopObserverCreate(
            std::ptr::null_mut(),
            kCFRunLoopBeforeWaiting,
            0, // one-shot
            AFTER_CORE_ANIMATION_COMMIT,
            committed,
            std::ptr::null_mut(),
        );
        CFRunLoopAddObserver(CFRunLoopGetMain(), observer, kCFRunLoopCommonModes);
        CFRelease(observer as *const c_void);
    }
}

/// Main thread, in the view's `layoutSubviews`. The new interface bounds can reach a commit
/// before `viewWillTransitionToSize:` runs (device evidence: the first frame of a turn showed the
/// pre-rotation drawable stretched into the new bounds, with neither cover nor gravity yet).
/// Cover the view here, in the same commit as the bounds, when the interface turned and no
/// rotation window is open yet.
pub(crate) fn note_layout(view: &AnyObject, host: &AnyObject, interface_orientation: isize) {
    let turn: i8 = match interface_orientation {
        1 => 0,
        3 => 1,
        2 => 2,
        4 => 3,
        _ => return,
    };
    let last = LAST_LAYOUT_TURN.swap(turn, Ordering::AcqRel);
    if is_occluded()
        || last < 0
        || last == turn
        || !KEEPS_CONTENT_FIXED.load(Ordering::Acquire)
        || WINDOW_OPEN.load(Ordering::Acquire)
    {
        return;
    }
    // UIKit's target transform for one interface quarter turn clockwise is +90°.
    let angle = match (turn - last).rem_euclid(4) {
        1 => std::f64::consts::FRAC_PI_2,
        2 => std::f64::consts::PI,
        _ => -std::f64::consts::FRAC_PI_2,
    };
    let gravities: Vec<(Retained<AnyObject>, Retained<NSString>)> = unsafe {
        let sublayers: Option<Retained<NSArray<AnyObject>>> = msg_send_id![host, sublayers];
        sublayers
            .map(|array| {
                array
                    .iter()
                    .filter_map(|layer| {
                        let gravity: Retained<NSString> = msg_send_id![layer, contentsGravity];
                        let _: () = msg_send![layer, setContentsGravity: ns_string!("center")];
                        Retained::retain(layer as *const AnyObject as *mut AnyObject)
                            .map(|layer| (layer, gravity))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    record(|| format!("layout turned {last}->{turn}"));
    begin(view, host, gravities, angle, true);
    BEGUN_FROM_LAYOUT.store(true, Ordering::Release);
}

/// Main thread: whether the app must not present a frame for the new orientation yet.
///
/// That is the case until the system turn has completed: the commits that carry the cover and
/// the new geometry are held back by the system until it starts the turn, while drawables are
/// presented outside that ordering, so a new-layout drawable presented earlier could reach the
/// screen before both (device evidence: the new layout, unturned and stretched, for one frame at
/// the start of the turn). The cover keeps the artwork in place meanwhile. A turn that never
/// reports completion stops deferring after `TURN_LIMIT`.
pub fn commit_pending() -> bool {
    if COMMIT_PENDING.load(Ordering::Acquire) {
        return true;
    }
    WINDOW_OPEN.load(Ordering::Acquire)
        && !TURN_COMPLETED.load(Ordering::Acquire)
        && WINDOW_SINCE.lock().unwrap().is_some_and(|since| since.elapsed() < TURN_LIMIT)
}

/// Step 2: the next main-surface present carries the first frame drawn for the new orientation.
pub fn arm() {
    let pending = WINDOW_OPEN.load(Ordering::Acquire);
    record(|| format!("arm hand-over={pending}"));
    if pending {
        ARMED.store(true, Ordering::Release);
    }
}

/// Main thread, at the end of the system turn (diagnostic only).
pub(crate) fn animation_completed() {
    record(|| "transition-completed".to_owned());
    TURN_COMPLETED.store(true, Ordering::Release);
    // The app deferred its first new-orientation frame until now; ask for it.
    if let Some(window) = WINDOW.lock().unwrap().as_ref() {
        let _: () = unsafe { msg_send![&window.host, setNeedsDisplay] };
    }
    unsafe { CFRunLoopWakeUp(CFRunLoopGetMain()) };
    finish_on_main();
}

/// Step 3, surface owner thread: presents the main drawable unchanged; after the armed one,
/// schedules the snapshot's removal.
pub fn present(present: &mut dyn FnMut(), wait_for_gpu: &dyn Fn()) {
    present();
    if !WINDOW_OPEN.load(Ordering::Acquire) || !ARMED.swap(false, Ordering::AcqRel) {
        return;
    }
    wait_for_gpu();
    record(|| "hand-over presented".to_owned());
    extern "C" fn remove(_: *mut c_void) {
        HANDED_OVER.store(true, Ordering::Release);
        finish_on_main();
    }
    unsafe {
        let when = dispatch_time(0, SNAPSHOT_LINGER_NS);
        dispatch_after_f(when, &_dispatch_main_q as *const c_void, std::ptr::null_mut(), remove);
    }
}

/// Removes the cover once the new frame is on screen and the system turn has ended: the turn's
/// own geometry (bounds morph, position) differs slightly between the UIKit-animated snapshot
/// and the Metal layer, so swapping layers mid-turn showed the artwork shifted by up to ~45 pt.
fn finish_on_main() {
    if MainThreadMarker::new().is_none()
        || !HANDED_OVER.load(Ordering::Acquire)
        || !TURN_COMPLETED.load(Ordering::Acquire)
    {
        return;
    }
    remove_cover_on_main();
}

fn remove_cover_on_main() {
    let Some(window) = WINDOW.lock().unwrap().take() else { return };
    WINDOW_OPEN.store(false, Ordering::Release);
    unsafe {
        for (layer, gravity) in &window.gravities {
            let _: () = msg_send![layer, setContentsGravity: &**gravity];
        }
        if let Some(snapshot) = window.snapshot.as_ref() {
            let _: () = msg_send![snapshot, removeFromSuperview];
        }
    }
    record(|| "snapshot removed".to_owned());
}

extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_time(when: u64, delta: i64) -> u64;
    fn dispatch_after_f(
        when: u64,
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}
