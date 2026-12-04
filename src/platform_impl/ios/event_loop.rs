use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void};
use std::marker::PhantomData;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use std::sync::mpsc::{self, Receiver, Sender};

use core_foundation::base::{CFIndex, CFRelease};
use core_foundation::runloop::{
    CFRunLoopActivity, CFRunLoopAddObserver, CFRunLoopAddSource, CFRunLoopGetMain,
    CFRunLoopObserverCreate, CFRunLoopObserverRef, CFRunLoopSourceContext, CFRunLoopSourceCreate,
    CFRunLoopSourceInvalidate, CFRunLoopSourceRef, CFRunLoopSourceSignal, CFRunLoopWakeUp,
    kCFRunLoopAfterWaiting, kCFRunLoopBeforeSources, kCFRunLoopBeforeTimers,
    kCFRunLoopBeforeWaiting, kCFRunLoopCommonModes, kCFRunLoopDefaultMode, kCFRunLoopExit,
};
use objc2::rc::Retained;
use objc2::{ClassType, msg_send_id};
use objc2_foundation::{MainThreadMarker, NSNotificationCenter, NSObject};
use objc2_ui_kit::{
    UIApplication, UIApplicationDidBecomeActiveNotification,
    UIApplicationDidEnterBackgroundNotification, UIApplicationDidFinishLaunchingNotification,
    UIApplicationDidReceiveMemoryWarningNotification, UIApplicationMain,
    UIApplicationWillEnterForegroundNotification, UIApplicationWillResignActiveNotification,
    UIApplicationWillTerminateNotification, UIDevice, UIScreen, UIUserInterfaceIdiom,
};

use crate::error::EventLoopError;
use crate::event::Event;
use crate::event_loop::{
    ActiveEventLoop as RootActiveEventLoop, ControlFlow, DeviceEvents, EventLoopClosed,
};
use crate::platform::ios::Idiom;
use crate::platform_impl::ios::app_state::{EventLoopHandler, HandlePendingUserEvents};
use crate::window::{CustomCursor, CustomCursorSource, Theme};

use super::app_state::{AppState, EventWrapper, send_occluded_event_for_all_windows};
use super::notification_center::create_observer;
use super::{MonitorHandle, app_state, monitor};

/// Attribute long native callback gaps without emitting a row for every run-loop turn.
/// This observer never dispatches work or changes the event loop's scheduling.
pub(super) fn trace_native_phase(phase: &'static str) {
    static FRAME_PHASES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static MAIN_STALLS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let frame_phases = *FRAME_PHASES.get_or_init(|| std::env::var_os("TRACKPAINT_TRACE_FRAME_PHASES").is_some());
    if !frame_phases
        && !*MAIN_STALLS.get_or_init(|| std::env::var_os("TRACKPAINT_TRACE_MAIN_STALLS").is_some())
    {
        return;
    }
    thread_local! {
        static PREVIOUS: std::cell::Cell<Option<(std::time::Instant, &'static str)>> =
            const { std::cell::Cell::new(None) };
    }
    let now = std::time::Instant::now();
    // Standalone stall sampling leaves the optional native-batch trace and
    // per-phase emission off. Full tracing otherwise changes this workload's
    // recording/formatting cost enough to obscure a short GPU queue tail.
    if frame_phases {
        super::native_batch::observe_run_loop_phase(phase);
    }
    main_stall_sampler::stamp(phase, now);
    if !frame_phases {
        return;
    }
    PREVIOUS.with(|previous| {
        if let Some((started, previous_phase)) = previous.replace(Some((now, phase))) {
            let elapsed_ms = now.duration_since(started).as_secs_f64() * 1000.0;
            if elapsed_ms >= 3.0 {
                tracing::info!(target: "trackpaint::ux_diag", event = "ios-native-phase-gap",
                    previous_phase, phase, elapsed_ms);
            }
        }
    });
}

/// Opt-in attribution of main-thread callbacks that keep the run loop away from its next
/// phase. A sampler thread briefly suspends the main thread, copies its frame-pointer chain,
/// resumes it, then logs image offsets for offline symbolication. Diagnostic only: it changes
/// no dispatch, priority or rendering, and is inert unless `TRACKPAINT_TRACE_MAIN_STALLS`
/// is set. Full per-phase tracing is independently optional.
mod main_stall_sampler {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    const PHASES: &[&str] = &[
        "unknown", "native-dispatch-entry", "native-dispatch-exit", "proxy-source-entry",
        "proxy-source-exit", "before-timers", "before-sources", "after-waiting-entry",
        "after-waiting-exit", "main-end-entry", "main-end-exit", "end-entry", "end-exit",
    ];
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    static STAMP_NS: AtomicU64 = AtomicU64::new(0);
    static PHASE: AtomicUsize = AtomicUsize::new(0);
    static ENABLED: OnceLock<bool> = OnceLock::new();

    pub(super) fn stamp(phase: &'static str, now: Instant) {
        if !*ENABLED.get_or_init(start) {
            return;
        }
        let origin = *ORIGIN.get().unwrap();
        PHASE.store(PHASES.iter().position(|p| *p == phase).unwrap_or(0), Ordering::Relaxed);
        STAMP_NS.store(now.duration_since(origin).as_nanos() as u64, Ordering::Release);
    }

    #[repr(C)]
    #[derive(Default)]
    struct ArmThreadState64 {
        x: [u64; 29],
        fp: u64,
        lr: u64,
        sp: u64,
        pc: u64,
        cpsr: u32,
        pad: u32,
    }
    #[repr(C)]
    struct DlInfo {
        fname: *const std::ffi::c_char,
        fbase: *mut std::ffi::c_void,
        sname: *const std::ffi::c_char,
        saddr: *mut std::ffi::c_void,
    }
    extern "C" {
        fn mach_thread_self() -> u32;
        fn thread_suspend(thread: u32) -> i32;
        fn thread_resume(thread: u32) -> i32;
        fn thread_get_state(thread: u32, flavor: i32, state: *mut u32, count: *mut u32) -> i32;
        fn pthread_self() -> *mut std::ffi::c_void;
        fn pthread_get_stackaddr_np(thread: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        fn pthread_get_stacksize_np(thread: *mut std::ffi::c_void) -> usize;
        fn dladdr(addr: *const std::ffi::c_void, info: *mut DlInfo) -> i32;
    }
    const ARM_THREAD_STATE64: i32 = 6;
    const STRIP: u64 = 0x0000_000F_FFFF_FFFF;
    const MAX_FRAMES: usize = 48;

    fn start() -> bool {
        if std::env::var_os("TRACKPAINT_TRACE_MAIN_STALLS").is_none() {
            return false;
        }
        ORIGIN.get_or_init(Instant::now);
        // Called first from a run-loop observer on the main thread.
        let (port, top, bottom) = unsafe {
            let me = pthread_self();
            let top = pthread_get_stackaddr_np(me) as u64;
            (mach_thread_self(), top, top - pthread_get_stacksize_np(me) as u64)
        };
        let threshold_ms: u64 = std::env::var("TRACKPAINT_TRACE_MAIN_STALLS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|v| *v >= 2)
            .unwrap_or(4);
        std::thread::Builder::new()
            .name("trackpaint-main-stall-sampler".into())
            .spawn(move || sample_loop(port, top, bottom, threshold_ms))
            .is_ok()
    }

    fn sample_loop(port: u32, top: u64, bottom: u64, threshold_ms: u64) {
        let origin = *ORIGIN.get().unwrap();
        let mut current_stamp = 0u64;
        let mut samples = 0u32;
        let mut frames = [0u64; MAX_FRAMES];
        loop {
            std::thread::sleep(Duration::from_millis(2));
            let stamp = STAMP_NS.load(Ordering::Acquire);
            let phase = PHASES[PHASE.load(Ordering::Relaxed)];
            let now = Instant::now().duration_since(origin).as_nanos() as u64;
            let stalled_ms = now.saturating_sub(stamp) as f64 / 1e6;
            if stamp == 0 || phase == "end-exit" || stalled_ms < threshold_ms as f64 {
                continue;
            }
            if stamp != current_stamp {
                current_stamp = stamp;
                samples = 0;
            }
            if samples >= 60 {
                continue;
            }
            samples += 1;
            let count = unsafe { capture(port, top, bottom, &mut frames) };
            if count == 0 {
                continue;
            }
            let stack = frames[..count]
                .iter()
                .map(|&pc| describe(pc))
                .collect::<Vec<_>>()
                .join(" | ");
            tracing::info!(target: "trackpaint::ux_diag", event = "ios-main-stall-sample",
                phase, stalled_ms, sample = samples, stall_stamp_ns = stamp, stack = %stack);
        }
    }

    /// Only stack reads occur while the main thread is suspended; no allocation or lock.
    unsafe fn capture(port: u32, top: u64, bottom: u64, frames: &mut [u64; MAX_FRAMES]) -> usize {
        unsafe {
            if thread_suspend(port) != 0 {
                return 0;
            }
            let mut state = ArmThreadState64::default();
            let mut count = (std::mem::size_of::<ArmThreadState64>() / 4) as u32;
            let ok = thread_get_state(port, ARM_THREAD_STATE64,
                (&mut state as *mut ArmThreadState64).cast(), &mut count) == 0;
            let mut n = 0;
            if ok {
                frames[0] = state.pc & STRIP;
                frames[1] = state.lr & STRIP;
                n = 2;
                let mut fp = state.fp & STRIP;
                while n < MAX_FRAMES && fp >= bottom && fp + 16 <= top && fp % 8 == 0 {
                    let next = *(fp as *const u64) & STRIP;
                    let ret = *((fp + 8) as *const u64) & STRIP;
                    if ret == 0 {
                        break;
                    }
                    frames[n] = ret;
                    n += 1;
                    if next <= fp {
                        break;
                    }
                    fp = next;
                }
            }
            thread_resume(port);
            n
        }
    }

    fn describe(pc: u64) -> String {
        let mut info = DlInfo {
            fname: std::ptr::null(),
            fbase: std::ptr::null_mut(),
            sname: std::ptr::null(),
            saddr: std::ptr::null_mut(),
        };
        if unsafe { dladdr(pc as *const _, &mut info) } == 0 || info.fname.is_null() {
            return format!("?0x{pc:x}");
        }
        let path = unsafe { std::ffi::CStr::from_ptr(info.fname) }.to_string_lossy();
        let image = path.rsplit('/').next().unwrap_or(&path).to_owned();
        let symbol = if info.sname.is_null() {
            String::new()
        } else {
            unsafe { std::ffi::CStr::from_ptr(info.sname) }.to_string_lossy().into_owned()
        };
        format!("{image}+0x{:x}:{symbol}+0x{:x}", pc - info.fbase as u64,
            pc.saturating_sub(info.saddr as u64))
    }
}

#[derive(Debug)]
pub struct ActiveEventLoop {
    pub(super) mtm: MainThreadMarker,
}

impl ActiveEventLoop {
    pub fn create_custom_cursor(&self, source: CustomCursorSource) -> CustomCursor {
        let _ = source.inner;
        CustomCursor { inner: super::PlatformCustomCursor }
    }

    pub fn available_monitors(&self) -> VecDeque<MonitorHandle> {
        monitor::uiscreens(self.mtm)
    }

    pub fn primary_monitor(&self) -> Option<MonitorHandle> {
        #[allow(deprecated)]
        Some(MonitorHandle::new(UIScreen::mainScreen(self.mtm)))
    }

    #[inline]
    pub fn listen_device_events(&self, _allowed: DeviceEvents) {}

    #[cfg(feature = "rwh_05")]
    #[inline]
    pub fn raw_display_handle_rwh_05(&self) -> rwh_05::RawDisplayHandle {
        rwh_05::RawDisplayHandle::UiKit(rwh_05::UiKitDisplayHandle::empty())
    }

    #[inline]
    pub fn system_theme(&self) -> Option<Theme> {
        None
    }

    #[cfg(feature = "rwh_06")]
    #[inline]
    pub fn raw_display_handle_rwh_06(
        &self,
    ) -> Result<rwh_06::RawDisplayHandle, rwh_06::HandleError> {
        Ok(rwh_06::RawDisplayHandle::UiKit(rwh_06::UiKitDisplayHandle::new()))
    }

    pub(crate) fn set_control_flow(&self, control_flow: ControlFlow) {
        AppState::get_mut(self.mtm).set_control_flow(control_flow)
    }

    pub(crate) fn control_flow(&self) -> ControlFlow {
        AppState::get_mut(self.mtm).control_flow()
    }

    pub(crate) fn exit(&self) {
        // https://developer.apple.com/library/archive/qa/qa1561/_index.html
        // it is not possible to quit an iOS app gracefully and programmatically
        tracing::warn!("`ControlFlow::Exit` ignored on iOS");
    }

    pub(crate) fn exiting(&self) -> bool {
        false
    }

    pub(crate) fn owned_display_handle(&self) -> OwnedDisplayHandle {
        OwnedDisplayHandle
    }
}

#[derive(Clone)]
pub(crate) struct OwnedDisplayHandle;

impl OwnedDisplayHandle {
    #[cfg(feature = "rwh_05")]
    #[inline]
    pub fn raw_display_handle_rwh_05(&self) -> rwh_05::RawDisplayHandle {
        rwh_05::UiKitDisplayHandle::empty().into()
    }

    #[cfg(feature = "rwh_06")]
    #[inline]
    pub fn raw_display_handle_rwh_06(
        &self,
    ) -> Result<rwh_06::RawDisplayHandle, rwh_06::HandleError> {
        Ok(rwh_06::UiKitDisplayHandle::new().into())
    }
}

// User events and the batch boundary share exactly one FIFO. Serializing the enqueue
// and sequence assignment also makes the watermark race explicit for concurrent producers.
enum ProxyMessage<T> {
    Event { sequence: u64, event: T },
    Boundary { batch: u64 },
}

struct ProxySender<T> {
    sender: Sender<ProxyMessage<T>>,
    accepted: u64,
}

fn map_user_event<T: 'static>(
    mut handler: impl FnMut(Event<T>, &RootActiveEventLoop),
    receiver: Receiver<ProxyMessage<T>>,
    proxy: EventLoopProxy<T>,
) -> impl FnMut(Event<HandlePendingUserEvents>, &RootActiveEventLoop) {
    let mut finished_batch = 0;
    let mut consumed = 0;
    move |event, window_target| match event.map_nonuser_event() {
        Ok(event) => {
            let started = Instant::now();
            (handler)(event, window_target);
            super::native_batch::callback(started);
        },
        Err(_) => {
            let batch = super::native_batch::NativeBatch::enter();
            let id = batch.id();
            if finished_batch == id { return; }
            let watermark = {
                let sender = proxy.sender.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                // The receiver is owned by this closure and alive. No producer callback or
                // native dispatch runs while the enqueue lock is held.
                sender.sender.send(ProxyMessage::Boundary { batch: id }).ok().unwrap();
                sender.accepted
            };
            super::native_batch::watermark(watermark);
            loop {
                match receiver.try_recv().expect("the queued native boundary is reachable") {
                    ProxyMessage::Event { sequence, event } => {
                        assert_eq!(sequence, consumed + 1, "native FIFO must deliver each event once in order");
                        assert!(sequence <= watermark, "native dispatch crossed its outer watermark");
                        consumed = sequence;
                        super::native_batch::consumed(sequence);
                        let started = Instant::now();
                        (handler)(Event::UserEvent(event), window_target);
                        super::native_batch::callback(started);
                    },
                    ProxyMessage::Boundary { batch } => {
                        assert_eq!(batch, id, "nested native sends share the outer boundary");
                        break;
                    },
                }
            }
            finished_batch = id;
            let accepted = proxy.sender.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner).accepted;
            super::native_batch::retained(accepted, consumed);
            // CF clears the source before invoking us. Re-signal retained events after the
            // marker. If a producer sends after this snapshot, its normal send signals the
            // same source instead. We never clear a signal here: empty/send/return cannot
            // strand an event, and CPU-only work needs no later GPU or input wake.
            if accepted > consumed { proxy.source.signal(); }
        },
    }
}

pub struct EventLoop<T: 'static> {
    mtm: MainThreadMarker,
    proxy: EventLoopProxy<T>,
    receiver: Receiver<ProxyMessage<T>>,
    window_target: RootActiveEventLoop,

    // Since iOS 9.0, we no longer need to remove the observers before they are deallocated; the
    // system instead cleans it up next time it would have posted a notification to it.
    //
    // Though we do still need to keep the observers around to prevent them from being deallocated.
    _did_finish_launching_observer: Retained<NSObject>,
    _did_become_active_observer: Retained<NSObject>,
    _will_resign_active_observer: Retained<NSObject>,
    _will_enter_foreground_observer: Retained<NSObject>,
    _did_enter_background_observer: Retained<NSObject>,
    _will_terminate_observer: Retained<NSObject>,
    _did_receive_memory_warning_observer: Retained<NSObject>,
}

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PlatformSpecificEventLoopAttributes {}

impl<T: 'static> EventLoop<T> {
    pub(crate) fn new(
        _: &PlatformSpecificEventLoopAttributes,
    ) -> Result<EventLoop<T>, EventLoopError> {
        let mtm = MainThreadMarker::new()
            .expect("On iOS, `EventLoop` must be created on the main thread");

        static mut SINGLETON_INIT: bool = false;
        unsafe {
            assert!(
                !SINGLETON_INIT,
                "Only one `EventLoop` is supported on iOS. `EventLoopProxy` might be helpful"
            );
            SINGLETON_INIT = true;
        }

        let (sender, receiver) = mpsc::channel();

        // this line sets up the main run loop before `UIApplicationMain`
        setup_control_flow_observers();

        let center = unsafe { NSNotificationCenter::defaultCenter() };

        let _did_finish_launching_observer = create_observer(
            &center,
            // `application:didFinishLaunchingWithOptions:`
            unsafe { UIApplicationDidFinishLaunchingNotification },
            move |_| {
                app_state::did_finish_launching(mtm);
            },
        );
        let _did_become_active_observer = create_observer(
            &center,
            // `applicationDidBecomeActive:`
            unsafe { UIApplicationDidBecomeActiveNotification },
            move |_| {
                app_state::handle_nonuser_event(mtm, EventWrapper::StaticEvent(Event::Resumed));
            },
        );
        let _will_resign_active_observer = create_observer(
            &center,
            // `applicationWillResignActive:`
            unsafe { UIApplicationWillResignActiveNotification },
            move |_| {
                app_state::handle_nonuser_event(mtm, EventWrapper::StaticEvent(Event::Suspended));
            },
        );
        let _will_enter_foreground_observer = create_observer(
            &center,
            // `applicationWillEnterForeground:`
            unsafe { UIApplicationWillEnterForegroundNotification },
            move |notification| {
                let app = unsafe { notification.object() }.expect(
                    "UIApplicationWillEnterForegroundNotification to have application object",
                );
                // SAFETY: The `object` in `UIApplicationWillEnterForegroundNotification` is
                // documented to be `UIApplication`.
                let app: Retained<UIApplication> = unsafe { Retained::cast(app) };
                send_occluded_event_for_all_windows(&app, false);
            },
        );
        let _did_enter_background_observer = create_observer(
            &center,
            // `applicationDidEnterBackground:`
            unsafe { UIApplicationDidEnterBackgroundNotification },
            move |notification| {
                let app = unsafe { notification.object() }.expect(
                    "UIApplicationDidEnterBackgroundNotification to have application object",
                );
                // SAFETY: The `object` in `UIApplicationDidEnterBackgroundNotification` is
                // documented to be `UIApplication`.
                let app: Retained<UIApplication> = unsafe { Retained::cast(app) };
                send_occluded_event_for_all_windows(&app, true);
            },
        );
        let _will_terminate_observer = create_observer(
            &center,
            // `applicationWillTerminate:`
            unsafe { UIApplicationWillTerminateNotification },
            move |notification| {
                let app = unsafe { notification.object() }
                    .expect("UIApplicationWillTerminateNotification to have application object");
                // SAFETY: The `object` in `UIApplicationWillTerminateNotification` is
                // (somewhat) documented to be `UIApplication`.
                let app: Retained<UIApplication> = unsafe { Retained::cast(app) };
                app_state::terminated(&app);
            },
        );
        let _did_receive_memory_warning_observer = create_observer(
            &center,
            // `applicationDidReceiveMemoryWarning:`
            unsafe { UIApplicationDidReceiveMemoryWarningNotification },
            move |_| {
                app_state::handle_nonuser_event(
                    mtm,
                    EventWrapper::StaticEvent(Event::MemoryWarning),
                );
            },
        );

        Ok(EventLoop {
            mtm,
            proxy: EventLoopProxy::new(sender),
            receiver,
            window_target: RootActiveEventLoop { p: ActiveEventLoop { mtm }, _marker: PhantomData },
            _did_finish_launching_observer,
            _did_become_active_observer,
            _will_resign_active_observer,
            _will_enter_foreground_observer,
            _did_enter_background_observer,
            _will_terminate_observer,
            _did_receive_memory_warning_observer,
        })
    }

    pub fn run<F>(self, handler: F) -> !
    where
        F: FnMut(Event<T>, &RootActiveEventLoop),
    {
        let application: Option<Retained<UIApplication>> =
            unsafe { msg_send_id![UIApplication::class(), sharedApplication] };
        assert!(
            application.is_none(),
            "\
                `EventLoop` cannot be `run` after a call to `UIApplicationMain` on iOS\nNote: \
             `EventLoop::run_app` calls `UIApplicationMain` on iOS",
        );

        let handler = map_user_event(handler, self.receiver, self.proxy.clone());

        let handler = unsafe {
            std::mem::transmute::<
                Box<dyn FnMut(Event<HandlePendingUserEvents>, &RootActiveEventLoop)>,
                Box<dyn FnMut(Event<HandlePendingUserEvents>, &RootActiveEventLoop)>,
            >(Box::new(handler))
        };

        let handler = EventLoopHandler { handler, event_loop: self.window_target };

        app_state::will_launch(self.mtm, handler);

        extern "C" {
            // These functions are in crt_externs.h.
            fn _NSGetArgc() -> *mut c_int;
            fn _NSGetArgv() -> *mut *mut *mut c_char;
        }

        unsafe {
            UIApplicationMain(
                *_NSGetArgc(),
                NonNull::new(*_NSGetArgv()).unwrap(),
                // We intentionally override neither the application nor the delegate, to allow the
                // user to do so themselves!
                None,
                None,
            )
        };
        unreachable!()
    }

    pub fn create_proxy(&self) -> EventLoopProxy<T> {
        self.proxy.clone()
    }

    pub fn window_target(&self) -> &RootActiveEventLoop {
        &self.window_target
    }
}

// EventLoopExtIOS
impl<T: 'static> EventLoop<T> {
    pub fn idiom(&self) -> Idiom {
        match UIDevice::currentDevice(self.mtm).userInterfaceIdiom() {
            UIUserInterfaceIdiom::Unspecified => Idiom::Unspecified,
            UIUserInterfaceIdiom::Phone => Idiom::Phone,
            UIUserInterfaceIdiom::Pad => Idiom::Pad,
            UIUserInterfaceIdiom::TV => Idiom::TV,
            UIUserInterfaceIdiom::CarPlay => Idiom::CarPlay,
            _ => Idiom::Unspecified,
        }
    }
}

pub struct EventLoopProxy<T> {
    sender: Arc<Mutex<ProxySender<T>>>,
    source: Arc<ProxySource>,
}

// Core Foundation compares source contexts, not source pointers. Creating identical
// sources for clones makes AddSource retain only one while the clones signal other
// objects. Own one registered source for the event queue and share it across proxies.
struct ProxySource(CFRunLoopSourceRef);

impl ProxySource {
    fn signal(&self) {
        unsafe {
            CFRunLoopSourceSignal(self.0);
            CFRunLoopWakeUp(CFRunLoopGetMain());
        }
    }
}

unsafe impl Send for ProxySource {}
unsafe impl Sync for ProxySource {}

unsafe impl<T: Send> Send for EventLoopProxy<T> {}
unsafe impl<T: Send> Sync for EventLoopProxy<T> {}

impl<T> Clone for EventLoopProxy<T> {
    fn clone(&self) -> EventLoopProxy<T> {
        EventLoopProxy {
            sender: self.sender.clone(),
            source: Arc::clone(&self.source),
        }
    }
}

impl Drop for ProxySource {
    fn drop(&mut self) {
        unsafe {
            CFRunLoopSourceInvalidate(self.0);
            CFRelease(self.0 as _);
        }
    }
}

impl<T> EventLoopProxy<T> {
    fn new(sender: Sender<ProxyMessage<T>>) -> EventLoopProxy<T> {
        unsafe {
            // A producer reply is ready at this source callback. Drain the existing queue
            // here instead of waiting for UIKit's remaining work before BeforeWaiting.
            extern "C" fn event_loop_proxy_handler(_: *const c_void) {
                trace_native_phase("proxy-source-entry");
                if std::env::var_os("TRACKPAINT_TRACE_FRAME_PHASES").is_some() {
                    tracing::info!(target: "trackpaint::ux_diag", event = "ios-proxy-source-ready");
                }
                app_state::dispatch_native_proxy(MainThreadMarker::new().unwrap());
                trace_native_phase("proxy-source-exit");
            }

            // adding a Source to the main CFRunLoop lets us wake it up and
            // process user events through the normal OS EventLoop mechanisms.
            let rl = CFRunLoopGetMain();
            let mut context = CFRunLoopSourceContext {
                version: 0,
                info: ptr::null_mut(),
                retain: None,
                release: None,
                copyDescription: None,
                equal: None,
                hash: None,
                schedule: None,
                cancel: None,
                perform: event_loop_proxy_handler,
            };
            // The queue now delivers ready producer/presentation work, not merely a late
            // wake hint. Neko Text traces show 85–97 ms from BeforeSources to this callback
            // with coverage and band dispatch already ready in 7–15 ms. Service this source
            // before ordinary source handlers; the existing dispatcher still enforces the
            // native callback/reentrancy boundary and the application's bounded work turns.
            let source = CFRunLoopSourceCreate(ptr::null_mut(), CFIndex::MIN, &mut context);
            CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
            CFRunLoopWakeUp(rl);

            EventLoopProxy {
                sender: Arc::new(Mutex::new(ProxySender { sender, accepted: 0 })),
                source: Arc::new(ProxySource(source)),
            }
        }
    }

    pub fn send_native_event(&self, event: T) -> Result<(), EventLoopClosed<T>> {
        let mtm = MainThreadMarker::new().expect("native input must run on the main thread");
        self.send_event(event)?;
        // Called after the outer native input mutation, never from its intermediate
        // TextKit delegates. The ordinary native dispatcher preserves callback reentrancy.
        app_state::dispatch_native_proxy(mtm);
        Ok(())
    }

    pub fn send_event(&self, event: T) -> Result<(), EventLoopClosed<T>> {
        {
            let mut sender = self.sender.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let sequence = sender.accepted + 1;
            if let Err(mpsc::SendError(message)) = sender.sender.send(ProxyMessage::Event { sequence, event }) {
                let ProxyMessage::Event { event, .. } = message else { unreachable!() };
                return Err(EventLoopClosed(event));
            }
            sender.accepted = sequence;
        }
        self.source.signal();
        Ok(())
    }

}

fn setup_control_flow_observers() {
    unsafe {
        // begin is queued with the highest priority to ensure it is processed before other
        // observers
        extern "C" fn control_flow_begin_handler(
            _: CFRunLoopObserverRef,
            activity: CFRunLoopActivity,
            _: *mut c_void,
        ) {
            trace_native_phase("after-waiting-entry");
            let mtm = MainThreadMarker::new().unwrap();
            #[allow(non_upper_case_globals)]
            match activity {
                kCFRunLoopAfterWaiting => app_state::handle_wakeup_transition(mtm),
                _ => unreachable!(),
            }
            trace_native_phase("after-waiting-exit");
        }

        // Core Animation registers its `CFRunLoopObserver` that performs drawing operations in
        // `CA::Transaction::ensure_implicit` with a priority of `0x1e8480`. We set the main_end
        // priority to be 0, in order to send AboutToWait before RedrawRequested. This value was
        // chosen conservatively to guard against apple using different priorities for their redraw
        // observers in different OS's or on different devices. If it so happens that it's too
        // conservative, the main symptom would be non-redraw events coming in after `AboutToWait`.
        //
        // The value of `0x1e8480` was determined by inspecting stack traces and the associated
        // registers for every `CFRunLoopAddObserver` call on an iPad Air 2 running iOS 11.4.
        //
        // Also tested to be `0x1e8480` on iPhone 8, iOS 13 beta 4.
        extern "C" fn control_flow_main_end_handler(
            _: CFRunLoopObserverRef,
            activity: CFRunLoopActivity,
            _: *mut c_void,
        ) {
            trace_native_phase("main-end-entry");
            let mtm = MainThreadMarker::new().unwrap();
            #[allow(non_upper_case_globals)]
            match activity {
                kCFRunLoopBeforeWaiting => app_state::handle_main_events_cleared(mtm),
                kCFRunLoopExit => {} // may happen when running on macOS
                _ => unreachable!(),
            }
            trace_native_phase("main-end-exit");
        }

        // end is queued with the lowest priority to ensure it is processed after other observers
        extern "C" fn control_flow_end_handler(
            _: CFRunLoopObserverRef,
            activity: CFRunLoopActivity,
            _: *mut c_void,
        ) {
            trace_native_phase("end-entry");
            let mtm = MainThreadMarker::new().unwrap();
            #[allow(non_upper_case_globals)]
            match activity {
                kCFRunLoopBeforeWaiting => app_state::handle_events_cleared(mtm),
                kCFRunLoopExit => {} // may happen when running on macOS
                _ => unreachable!(),
            }
            trace_native_phase("end-exit");
        }

        let main_loop = CFRunLoopGetMain();

        if std::env::var_os("TRACKPAINT_TRACE_FRAME_PHASES").is_some() {
            extern "C" fn trace_sources(
                _: CFRunLoopObserverRef,
                activity: CFRunLoopActivity,
                _: *mut c_void,
            ) {
                if activity == kCFRunLoopBeforeTimers {
                    trace_native_phase("before-timers");
                } else {
                    trace_native_phase("before-sources");
                }
            }
            let observer = CFRunLoopObserverCreate(
                ptr::null_mut(),
                kCFRunLoopBeforeTimers | kCFRunLoopBeforeSources,
                1,
                CFIndex::MIN,
                trace_sources,
                ptr::null_mut(),
            );
            CFRunLoopAddObserver(main_loop, observer, kCFRunLoopCommonModes);
            CFRelease(observer as _);
        }

        let begin_observer = CFRunLoopObserverCreate(
            ptr::null_mut(),
            kCFRunLoopAfterWaiting,
            1, // repeat = true
            CFIndex::MIN,
            control_flow_begin_handler,
            ptr::null_mut(),
        );
        CFRunLoopAddObserver(main_loop, begin_observer, kCFRunLoopDefaultMode);

        let main_end_observer = CFRunLoopObserverCreate(
            ptr::null_mut(),
            kCFRunLoopExit | kCFRunLoopBeforeWaiting,
            1, // repeat = true
            0, // see comment on `control_flow_main_end_handler`
            control_flow_main_end_handler,
            ptr::null_mut(),
        );
        CFRunLoopAddObserver(main_loop, main_end_observer, kCFRunLoopDefaultMode);

        let end_observer = CFRunLoopObserverCreate(
            ptr::null_mut(),
            kCFRunLoopExit | kCFRunLoopBeforeWaiting,
            1, // repeat = true
            CFIndex::MAX,
            control_flow_end_handler,
            ptr::null_mut(),
        );
        CFRunLoopAddObserver(main_loop, end_observer, kCFRunLoopDefaultMode);
    }
}
