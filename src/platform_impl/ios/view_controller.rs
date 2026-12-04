use std::cell::Cell;

use block2::RcBlock;
use objc2::encode::{Encode, Encoding};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{declare_class, msg_send, msg_send_id, mutability, ClassType, DeclaredClass};
use objc2_foundation::{
    ns_string, CGFloat, CGPoint, CGSize, MainThreadMarker, NSArray, NSNumber, NSObject, NSString,
};
use objc2_ui_kit::{
    UIDevice, UIInterfaceOrientationMask, UIRectEdge, UIResponder, UIStatusBarStyle,
    UIUserInterfaceIdiom, UIView, UIViewController,
};

use super::app_state::{self};
use crate::platform::ios::{ScreenEdge, StatusBarStyle, ValidOrientations};
use crate::window::WindowAttributes;

pub struct ViewControllerState {
    prefers_status_bar_hidden: Cell<bool>,
    preferred_status_bar_style: Cell<UIStatusBarStyle>,
    prefers_home_indicator_auto_hidden: Cell<bool>,
    supported_orientations: Cell<UIInterfaceOrientationMask>,
    preferred_screen_edges_deferring_system_gestures: Cell<UIRectEdge>,
    keeps_content_fixed_during_rotation: Cell<bool>,
}

declare_class!(
    pub(crate) struct WinitViewController;

    unsafe impl ClassType for WinitViewController {
        #[inherits(UIResponder, NSObject)]
        type Super = UIViewController;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitUIViewController";
    }

    impl DeclaredClass for WinitViewController {
        type Ivars = ViewControllerState;
    }

    unsafe impl WinitViewController {
        #[method(shouldAutorotate)]
        fn should_autorotate(&self) -> bool {
            true
        }

        #[method(prefersStatusBarHidden)]
        fn prefers_status_bar_hidden(&self) -> bool {
            self.ivars().prefers_status_bar_hidden.get()
        }

        #[method(preferredStatusBarStyle)]
        fn preferred_status_bar_style(&self) -> UIStatusBarStyle {
            self.ivars().preferred_status_bar_style.get()
        }

        #[method(prefersHomeIndicatorAutoHidden)]
        fn prefers_home_indicator_auto_hidden(&self) -> bool {
            self.ivars().prefers_home_indicator_auto_hidden.get()
        }

        #[method(supportedInterfaceOrientations)]
        fn supported_orientations(&self) -> UIInterfaceOrientationMask {
            self.ivars().supported_orientations.get()
        }

        // TrackPaint patch: see `WindowExtIOS::set_keeps_content_fixed_during_rotation`.
        #[method(viewWillTransitionToSize:withTransitionCoordinator:)]
        fn view_will_transition_to_size(&self, size: CGSize, coordinator: Option<&AnyObject>) {
            let _: () = unsafe {
                msg_send![super(self), viewWillTransitionToSize: size, withTransitionCoordinator: coordinator]
            };
            if let (true, Some(coordinator), Some(view)) = (
                self.ivars().keeps_content_fixed_during_rotation.get(),
                coordinator,
                self.view(),
            ) {
                counter_rotate_during_transition(&view, coordinator, size);
            }
        }

        // TrackPaint patch: the canvas owns three-finger swipes/scrubs and pinches (Gesture
        // controls), so iPadOS's text-editing gestures (three-finger undo swipe, pinch copy)
        // must not claim them. 0 = UIEditingInteractionConfigurationNone.
        #[method(editingInteractionConfiguration)]
        fn editing_interaction_configuration(&self) -> isize {
            0
        }

        // TrackPaint patch: first responder without a text input, so a hardware keyboard's
        // presses reach the window (see `keyboard.rs`) and no on-screen keyboard appears.
        #[method(canBecomeFirstResponder)]
        fn can_become_first_responder(&self) -> bool {
            true
        }

        #[method(viewDidAppear:)]
        fn view_did_appear(&self, animated: bool) {
            let _: () = unsafe { msg_send![super(self), viewDidAppear: animated] };
            let editing = self.view().is_some_and(|view| unsafe { view.isFirstResponder() });
            if !editing {
                let _: bool = unsafe { msg_send![self, becomeFirstResponder] };
            }
        }

        #[method(preferredScreenEdgesDeferringSystemGestures)]
        fn preferred_screen_edges_deferring_system_gestures(&self) -> UIRectEdge {
            self.ivars()
                .preferred_screen_edges_deferring_system_gestures
                .get()
        }
    }
);

impl WinitViewController {
    pub(crate) fn set_keeps_content_fixed_during_rotation(&self, val: bool) {
        self.ivars().keeps_content_fixed_during_rotation.set(val);
        super::rotation_switch::KEEPS_CONTENT_FIXED.store(val, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn set_prefers_status_bar_hidden(&self, val: bool) {
        self.ivars().prefers_status_bar_hidden.set(val);
        self.setNeedsStatusBarAppearanceUpdate();
    }

    pub(crate) fn set_preferred_status_bar_style(&self, val: StatusBarStyle) {
        let val = match val {
            StatusBarStyle::Default => UIStatusBarStyle::Default,
            StatusBarStyle::LightContent => UIStatusBarStyle::LightContent,
            StatusBarStyle::DarkContent => UIStatusBarStyle::DarkContent,
        };
        self.ivars().preferred_status_bar_style.set(val);
        self.setNeedsStatusBarAppearanceUpdate();
    }

    pub(crate) fn set_prefers_home_indicator_auto_hidden(&self, val: bool) {
        self.ivars().prefers_home_indicator_auto_hidden.set(val);
        let os_capabilities = app_state::os_capabilities();
        if os_capabilities.home_indicator_hidden {
            self.setNeedsUpdateOfHomeIndicatorAutoHidden();
        } else {
            os_capabilities.home_indicator_hidden_err_msg("ignoring")
        }
    }

    pub(crate) fn set_preferred_screen_edges_deferring_system_gestures(&self, val: ScreenEdge) {
        let val = {
            assert_eq!(val.bits() & !ScreenEdge::ALL.bits(), 0, "invalid `ScreenEdge`");
            UIRectEdge(val.bits().into())
        };
        self.ivars().preferred_screen_edges_deferring_system_gestures.set(val);
        let os_capabilities = app_state::os_capabilities();
        if os_capabilities.defer_system_gestures {
            self.setNeedsUpdateOfScreenEdgesDeferringSystemGestures();
        } else {
            os_capabilities.defer_system_gestures_err_msg("ignoring")
        }
    }

    pub(crate) fn set_supported_interface_orientations(
        &self,
        mtm: MainThreadMarker,
        valid_orientations: ValidOrientations,
    ) {
        let mask = match (valid_orientations, UIDevice::currentDevice(mtm).userInterfaceIdiom()) {
            (ValidOrientations::LandscapeAndPortrait, UIUserInterfaceIdiom::Phone) => {
                UIInterfaceOrientationMask::AllButUpsideDown
            },
            (ValidOrientations::LandscapeAndPortrait, _) => UIInterfaceOrientationMask::All,
            (ValidOrientations::Landscape, _) => UIInterfaceOrientationMask::Landscape,
            (ValidOrientations::Portrait, UIUserInterfaceIdiom::Phone) => {
                UIInterfaceOrientationMask::Portrait
            },
            (ValidOrientations::Portrait, _) => {
                UIInterfaceOrientationMask::Portrait
                    | UIInterfaceOrientationMask::PortraitUpsideDown
            },
        };
        self.ivars().supported_orientations.set(mask);
        #[allow(deprecated)]
        UIViewController::attemptRotationToDeviceOrientation(mtm);
    }

    pub(crate) fn new(
        mtm: MainThreadMarker,
        window_attributes: &WindowAttributes,
        view: &UIView,
    ) -> Retained<Self> {
        // These are set properly below, we just to set them to something in the meantime.
        let this = mtm.alloc().set_ivars(ViewControllerState {
            prefers_status_bar_hidden: Cell::new(false),
            preferred_status_bar_style: Cell::new(UIStatusBarStyle::Default),
            prefers_home_indicator_auto_hidden: Cell::new(false),
            supported_orientations: Cell::new(UIInterfaceOrientationMask::All),
            preferred_screen_edges_deferring_system_gestures: Cell::new(UIRectEdge::empty()),
            keeps_content_fixed_during_rotation: Cell::new(false),
        });
        let this: Retained<Self> = unsafe { msg_send_id![super(this), init] };

        this.set_prefers_status_bar_hidden(
            window_attributes.platform_specific.prefers_status_bar_hidden,
        );

        this.set_preferred_status_bar_style(
            window_attributes.platform_specific.preferred_status_bar_style,
        );

        this.set_supported_interface_orientations(
            mtm,
            window_attributes.platform_specific.valid_orientations,
        );

        this.set_prefers_home_indicator_auto_hidden(
            window_attributes.platform_specific.prefers_home_indicator_hidden,
        );

        this.set_preferred_screen_edges_deferring_system_gestures(
            window_attributes.platform_specific.preferred_screen_edges_deferring_system_gestures,
        );

        this.setView(Some(view));

        this
    }
}

/// `CGAffineTransform`, for reading `-[UIViewControllerTransitionCoordinator targetTransform]`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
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

/// The system animates an interface rotation by turning the whole scene, Metal content included,
/// from the old orientation to the new one (outside the app's layer tree), while it morphs the
/// view's bounds between the two window shapes. An app that keeps its content fixed to the device
/// has already drawn the new layout with a compensating camera, so that turn would visibly spin
/// it. For the transition, turn the view's sublayers (the Metal layer) the opposite way with the
/// same duration and curve, keep them centred on the morphing bounds, and show the drawable pixel
/// for pixel instead of stretching it. `sublayerTransform` and the sublayers' own presentation
/// leave the view's geometry, layout and reported size untouched.
fn counter_rotate_during_transition(view: &UIView, coordinator: &AnyObject, new_size: CGSize) {
    if super::rotation_switch::is_occluded() {
        return;
    }
    let target: AffineTransform = unsafe { msg_send![coordinator, targetTransform] };
    let angle = target.b.atan2(target.a) as f64;
    if angle.abs() < 1e-3 {
        return;
    }
    let duration: f64 = unsafe { msg_send![coordinator, transitionDuration] };
    let old_size = view.bounds().size;
    let layer: Retained<AnyObject> = unsafe { msg_send_id![view, layer] };
    let (Some(transaction), Some(animation_class), Some(timing_class), Some(value_class)) = (
        AnyClass::get("CATransaction"),
        AnyClass::get("CABasicAnimation"),
        AnyClass::get("CAMediaTimingFunction"),
        AnyClass::get("NSValue"),
    ) else {
        return;
    };
    let rotation: &'static NSString = ns_string!("sublayerTransform.rotation.z");
    let position: &'static NSString = ns_string!("position");
    let without_actions = move |change: &dyn Fn()| unsafe {
        let _: () = msg_send![transaction, begin];
        let _: () = msg_send![transaction, setDisableActions: true];
        change();
        let _: () = msg_send![transaction, commit];
    };
    let animation = move |key_path: &NSString, from: &AnyObject, to: &AnyObject| unsafe {
        let animation: Retained<AnyObject> =
            msg_send_id![animation_class, animationWithKeyPath: key_path];
        let _: () = msg_send![&animation, setFromValue: from];
        let _: () = msg_send![&animation, setToValue: to];
        let _: () = msg_send![&animation, setDuration: duration];
        let name: &NSString = ns_string!("easeInEaseOut");
        let timing: Retained<AnyObject> = msg_send_id![timing_class, functionWithName: name];
        let _: () = msg_send![&animation, setTimingFunction: &*timing];
        animation
    };
    let point = move |size: CGSize| -> Retained<AnyObject> {
        let centre = CGPoint::new(size.width / 2.0, size.height / 2.0);
        unsafe { msg_send_id![value_class, valueWithCGPoint: centre] }
    };
    let sublayers: Vec<(Retained<AnyObject>, Retained<NSString>)> = unsafe {
        let array: Option<Retained<NSArray<AnyObject>>> = msg_send_id![&layer, sublayers];
        array
            .map(|array| {
                array
                    .iter()
                    .filter_map(|sublayer| {
                        let gravity: Retained<NSString> = msg_send_id![sublayer, contentsGravity];
                        let sublayer =
                            Retained::retain(sublayer as *const AnyObject as *mut AnyObject)?;
                        Some((sublayer, gravity))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    // At the start of the system turn the scene is still shown in the old orientation: hold the
    // content turned by the target transform until the alongside animation takes over.
    without_actions(&|| unsafe {
        let number = NSNumber::new_f64(angle);
        let _: () = msg_send![&layer, setValue: &*number, forKeyPath: rotation];
        for (sublayer, _) in &sublayers {
            let _: () = msg_send![sublayer, setContentsGravity: ns_string!("center")];
        }
    });
    // Until the app's first new-orientation drawable is on screen, a turned snapshot of the
    // pre-rotation frame covers the view (see `rotation_switch`).
    super::rotation_switch::begin(view, &layer, sublayers.clone(), angle, false);
    let animated = sublayers.clone();
    let animate = RcBlock::new(move |_context: *mut AnyObject| unsafe {
        let (from, to) = (NSNumber::new_f64(angle), NSNumber::new_f64(0.0));
        let turn = animation(rotation, &from, &to);
        without_actions(&|| {
            let zero = NSNumber::new_f64(0.0);
            let _: () = msg_send![&layer, setValue: &*zero, forKeyPath: rotation];
        });
        let _: () = msg_send![&layer, addAnimation: &*turn, forKey: rotation];
        let (from, to) = (point(old_size), point(new_size));
        for (sublayer, _) in &animated {
            let centre = animation(position, &from, &to);
            let _: () = msg_send![sublayer, addAnimation: &*centre, forKey: position];
        }
    });
    // The original contents gravity comes back when the hand-over snapshot is removed (in
    // `rotation_switch`), once the new drawable is on screen.
    drop(sublayers);
    let restore = RcBlock::new(move |_context: *mut AnyObject| {
        super::rotation_switch::animation_completed();
    });
    let _: bool = unsafe {
        msg_send![coordinator, animateAlongsideTransition: &*animate, completion: &*restore]
    };
}
