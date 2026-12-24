//! Calls into the Java side of the activity through JNI (no Java code of our
//! own): permissions, requested orientation, display rotation, insets.

use android_activity::AndroidApp;
use jni::objects::{JObject, JValue};
use jni::{JNIEnv, JavaVM};
use cambridge_proto::Orientation;

const CAMERA_PERMISSION: &str = "android.permission.CAMERA";

pub struct Platform {
    vm: JavaVM,
    /// Global ref owned by NativeActivity, valid for this instance.
    activity: jni::sys::jobject,
    sdk: i32,
}

impl Platform {
    pub fn new(app: &AndroidApp) -> Result<Self, String> {
        let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }.map_err(|e| e.to_string())?;
        Ok(Self { vm, activity: app.activity_as_ptr().cast(), sdk: AndroidApp::sdk_version() })
    }

    pub fn vm_ptr(&self) -> *mut jni::sys::JavaVM {
        self.vm.get_java_vm_pointer()
    }

    /// Runs `f` inside a local frame (this thread stays attached, so local
    /// refs would otherwise pile up) and clears any pending Java exception.
    pub fn with<T>(&self, f: impl FnOnce(&mut JNIEnv, &JObject) -> jni::errors::Result<T>) -> Result<T, String> {
        let mut env = self.vm.attach_current_thread_permanently().map_err(|e| e.to_string())?;
        let activity = unsafe { JObject::from_raw(self.activity) };
        let r = env.with_local_frame(32, |env| f(env, &activity));
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_describe();
            let _ = env.exception_clear();
        }
        r.map_err(|e| e.to_string())
    }

    pub fn camera_permission_granted(&self) -> Result<bool, String> {
        self.with(|env, act| {
            let p = env.new_string(CAMERA_PERMISSION)?;
            let r = env.call_method(act, "checkSelfPermission", "(Ljava/lang/String;)I", &[JValue::Object(&p)])?;
            Ok(r.i()? == 0) // PERMISSION_GRANTED
        })
    }

    pub fn request_camera_permission(&self) -> Result<(), String> {
        self.with(|env, act| {
            let p = env.new_string(CAMERA_PERMISSION)?;
            let arr = env.new_object_array(1, "java/lang/String", &p)?;
            env.call_method(act, "requestPermissions", "([Ljava/lang/String;I)V", &[JValue::Object(&arr), JValue::Int(1)])?;
            Ok(())
        })
    }

    pub fn orientation_request(o: Orientation) -> i32 {
        match o {
            Orientation::Auto => 10,     // FULL_SENSOR: all four ways, ignoring the system rotation lock
            Orientation::Portrait => 7,  // SENSOR_PORTRAIT: either way up
            Orientation::Landscape => 6, // SENSOR_LANDSCAPE: either way up
        }
    }

    pub fn set_requested_orientation(&self, v: i32) -> Result<(), String> {
        self.with(|env, act| {
            env.call_method(act, "setRequestedOrientation", "(I)V", &[JValue::Int(v)])?;
            Ok(())
        })
    }

    /// `Display.getRotation()` in degrees: how far the drawn graphics are
    /// turned clockwise from the natural orientation.
    pub fn display_rotation(&self) -> Result<u32, String> {
        self.with(|env, act| {
            let wm = env.call_method(act, "getWindowManager", "()Landroid/view/WindowManager;", &[])?.l()?;
            let d = env.call_method(&wm, "getDefaultDisplay", "()Landroid/view/Display;", &[])?.l()?;
            let r = env.call_method(&d, "getRotation", "()I", &[])?.i()?;
            Ok((r.rem_euclid(4) * 90) as u32)
        })
    }

    /// Hides the status and navigation bars; a swipe from the edge shows them
    /// for a moment. Views may only be touched on the Java UI thread.
    pub fn hide_system_bars(app: &AndroidApp) {
        let a = app.clone();
        app.run_on_java_main_thread(Box::new(move || {
            let r = Platform::new(&a).and_then(|p| {
                p.with(|env, act| {
                    let win = env.call_method(act, "getWindow", "()Landroid/view/Window;", &[])?.l()?;
                    if p.sdk < 30 {
                        let decor = env.call_method(&win, "getDecorView", "()Landroid/view/View;", &[])?.l()?;
                        // IMMERSIVE_STICKY | LAYOUT_{STABLE,HIDE_NAVIGATION,FULLSCREEN} | HIDE_NAVIGATION | FULLSCREEN
                        env.call_method(&decor, "setSystemUiVisibility", "(I)V", &[JValue::Int(0x1706)])?;
                        return Ok(());
                    }
                    let sig = "()Landroid/view/WindowInsetsController;";
                    let ctl = env.call_method(&win, "getInsetsController", sig, &[])?.l()?;
                    if ctl.is_null() {
                        return Ok(()); // not attached yet; asked again on focus
                    }
                    let bars = env.call_static_method("android/view/WindowInsets$Type", "systemBars", "()I", &[])?.i()?;
                    // BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
                    env.call_method(&ctl, "setSystemBarsBehavior", "(I)V", &[JValue::Int(2)])?;
                    env.call_method(&ctl, "hide", "(I)V", &[JValue::Int(bars)])?;
                    Ok(())
                })
            });
            if let Err(e) = r {
                log::warn!("hide system bars: {e}");
            }
        }));
    }

    /// System bar + display cutout insets in pixels `[left, top, right,
    /// bottom]` (API 30+; zero before, or before the window is attached).
    pub fn insets(&self) -> Result<[i32; 4], String> {
        if self.sdk < 30 {
            return Ok([0; 4]);
        }
        self.with(|env, act| {
            let win = env.call_method(act, "getWindow", "()Landroid/view/Window;", &[])?.l()?;
            let decor = env.call_method(&win, "getDecorView", "()Landroid/view/View;", &[])?.l()?;
            let wi = env.call_method(&decor, "getRootWindowInsets", "()Landroid/view/WindowInsets;", &[])?.l()?;
            if wi.is_null() {
                return Ok([0; 4]);
            }
            let ty = "android/view/WindowInsets$Type";
            let bars = env.call_static_method(ty, "systemBars", "()I", &[])?.i()?;
            let cutout = env.call_static_method(ty, "displayCutout", "()I", &[])?.i()?;
            let ins = env
                .call_method(&wi, "getInsets", "(I)Landroid/graphics/Insets;", &[JValue::Int(bars | cutout)])?
                .l()?;
            let mut out = [0; 4];
            for (o, f) in out.iter_mut().zip(["left", "top", "right", "bottom"]) {
                *o = env.get_field(&ins, f, "I")?.i()?;
            }
            Ok(out)
        })
    }
}
