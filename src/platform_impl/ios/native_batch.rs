//! The outer native callback's FIFO watermark and diagnostic receipts. This owns neither
//! events nor scheduling: events remain in EventLoopProxy's channel and use its CF source.

use std::cell::{Cell, RefCell};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

thread_local! {
    static NEXT_DELIVERY: Cell<u64> = const { Cell::new(0) };
    static NEXT_ID: Cell<u64> = const { Cell::new(0) };
    static CURRENT: RefCell<Option<Batch>> = const { RefCell::new(None) };
    static RUN_LOOP_PASS: Cell<u64> = const { Cell::new(0) };
}

// Multiple UIKit callbacks may share the same outer run-loop batch.
pub(super) fn next_touch_delivery() -> u64 {
    NEXT_DELIVERY.with(|next| {
        let id = next.get().wrapping_add(1);
        next.set(id);
        id
    })
}

struct Batch {
    id: u64,
    started: Instant,
    entry_unix_ns: u64,
    watermark: u64,
    consumed: u64,
    callbacks: u64,
    longest_callback_ns: u64,
    last_consumed: u64,
    accepted: u64,
}

pub(super) fn tracing_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("TRACKPAINT_TRACE_FRAME_PHASES").is_some())
}

fn unix_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("native receipt clock").as_nanos() as u64
}

pub(super) fn observe_run_loop_phase(phase: &str) {
    if phase == "before-timers" {
        RUN_LOOP_PASS.with(|pass| pass.set(pass.get() + 1));
    }
}

/// Nested native sends share the outer batch; they cannot start a new watermark or reset
/// its duration. AppState's existing callback guard remains the reentrancy authority.
pub(super) struct NativeBatch(bool);

impl NativeBatch {
    pub(super) fn enter() -> Self {
        let outer = CURRENT.with(|current| {
            if current.borrow().is_some() { return false; }
            let id = NEXT_ID.with(|next| { next.set(next.get() + 1); next.get() });
            let batch = Batch {
                id, started: Instant::now(), entry_unix_ns: unix_ns(), watermark: 0,
                consumed: 0, callbacks: 0, longest_callback_ns: 0, last_consumed: 0, accepted: 0,
            };
            if tracing_enabled() {
                tracing::info!(target: "trackpaint::ux_diag", event = "ios-native-batch-entry",
                    batch = id, entry_unix_ns = batch.entry_unix_ns,
                    run_loop_pass = RUN_LOOP_PASS.with(Cell::get));
            }
            *current.borrow_mut() = Some(batch);
            true
        });
        if outer { super::event_loop::trace_native_phase("native-dispatch-entry"); }
        Self(outer)
    }

    pub(super) fn id(&self) -> u64 {
        CURRENT.with(|current| current.borrow().as_ref().expect("native batch").id)
    }
}

impl Drop for NativeBatch {
    fn drop(&mut self) {
        if !self.0 { return; }
        let batch = CURRENT.with(|current| current.borrow_mut().take().expect("native batch"));
        let wall_ns = batch.started.elapsed().as_nanos() as u64;
        if tracing_enabled() {
            tracing::info!(target: "trackpaint::ux_diag", event = "ios-native-batch-exit",
                batch = batch.id, entry_unix_ns = batch.entry_unix_ns, exit_unix_ns = unix_ns(),
                wall_ns, longest_callback_ns = batch.longest_callback_ns,
                callbacks = batch.callbacks, consumed = batch.consumed,
                watermark = batch.watermark, last_consumed = batch.last_consumed,
                accepted = batch.accepted, run_loop_pass = RUN_LOOP_PASS.with(Cell::get));
        }
        super::event_loop::trace_native_phase("native-dispatch-exit");
    }
}

pub(super) fn watermark(sequence: u64) {
    CURRENT.with(|current| current.borrow_mut().as_mut().expect("native batch").watermark = sequence);
}

pub(super) fn consumed(sequence: u64) {
    CURRENT.with(|current| {
        let mut current = current.borrow_mut();
        let batch = current.as_mut().expect("native batch");
        batch.consumed += 1;
        batch.last_consumed = sequence;
        if tracing_enabled() {
            tracing::info!(target: "trackpaint::ux_diag", event = "ios-native-fifo-consumed",
                batch = batch.id, sequence, watermark = batch.watermark);
        }
    });
}

pub(super) fn retained(accepted: u64, last_consumed: u64) {
    CURRENT.with(|current| {
        let mut current = current.borrow_mut();
        let batch = current.as_mut().expect("native batch");
        batch.accepted = accepted;
        batch.last_consumed = last_consumed;
    });
}

pub(super) fn callback(started: Instant) {
    CURRENT.with(|current| {
        if let Some(batch) = current.borrow_mut().as_mut() {
            batch.callbacks += 1;
            batch.longest_callback_ns = batch.longest_callback_ns.max(started.elapsed().as_nanos() as u64);
        }
    });
}

pub(super) fn trace_touch(phase: &'static str, native_timestamp: f64) {
    if tracing_enabled() {
        tracing::info!(target: "trackpaint::ux_diag", event = "ios-native-touch-callback",
            phase, native_timestamp, received_unix_ns = unix_ns(),
            batch = CURRENT.with(|current| current.borrow().as_ref().map_or(0, |batch| batch.id)),
            run_loop_pass = RUN_LOOP_PASS.with(Cell::get));
    }
}
