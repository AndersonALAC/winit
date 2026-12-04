//! NativeActivity's content rectangle does not include edge-to-edge system bars on API 35.
//! Query the unconsumed root WindowInsets, including cutouts and the software keyboard.
use android_activity::{AndroidApp, Rect};
use jni::{
    objects::{JObject, JValue},
    JavaVM,
};

pub(super) fn content_rect(app: &AndroidApp) -> Option<Rect> {
    let window = app.native_window()?;
    // AndroidApp retains both global references for this call. JObject is borrowed here;
    // it is deliberately not put in AutoLocal/GlobalRef, which would delete the Activity.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }.ok()?;
    let mut env = vm.attach_current_thread().ok()?;
    let result: Result<Rect, jni::errors::Error> = env.with_local_frame(16, |env| {
        let activity = unsafe { JObject::from_raw(app.activity_as_ptr().cast()) };
        let java_window = env
            .call_method(&activity, "getWindow", "()Landroid/view/Window;", &[])?
            .l()?;
        let decor = env
            .call_method(java_window, "getDecorView", "()Landroid/view/View;", &[])?
            .l()?;
        let insets = env
            .call_method(
                decor,
                "getRootWindowInsets",
                "()Landroid/view/WindowInsets;",
                &[],
            )?
            .l()?;
        let sdk = env
            .get_static_field("android/os/Build$VERSION", "SDK_INT", "I")?
            .i()?;
        let edges = if sdk >= 30 {
            let mut types = 0;
            for name in ["systemBars", "displayCutout", "ime"] {
                types |= env
                    .call_static_method("android/view/WindowInsets$Type", name, "()I", &[])?
                    .i()?;
            }
            let edges = env
                .call_method(
                    &insets,
                    "getInsets",
                    "(I)Landroid/graphics/Insets;",
                    &[JValue::Int(types)],
                )?
                .l()?;
            [
                env.get_field(&edges, "left", "I")?.i()?,
                env.get_field(&edges, "top", "I")?.i()?,
                env.get_field(&edges, "right", "I")?.i()?,
                env.get_field(&edges, "bottom", "I")?.i()?,
            ]
        } else {
            [
                env.call_method(&insets, "getSystemWindowInsetLeft", "()I", &[])?
                    .i()?,
                env.call_method(&insets, "getSystemWindowInsetTop", "()I", &[])?
                    .i()?,
                env.call_method(&insets, "getSystemWindowInsetRight", "()I", &[])?
                    .i()?,
                env.call_method(&insets, "getSystemWindowInsetBottom", "()I", &[])?
                    .i()?,
            ]
        };
        Ok(Rect {
            left: edges[0],
            top: edges[1],
            right: window.width() - edges[2],
            bottom: window.height() - edges[3],
        })
    });
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    result.ok()
}
