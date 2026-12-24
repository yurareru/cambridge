//! Minimal EGL: one GLES context, window surfaces for the screen and for the
//! encoder's input surface, and a `glow` loader.

use anyhow::{Result, bail};
use std::ffi::{CString, c_char, c_void};
use std::ptr::null_mut;

type Display = *mut c_void;
type Config = *mut c_void;
type Context = *mut c_void;
pub type Surface = *mut c_void;

#[link(name = "EGL")]
unsafe extern "C" {
    fn eglGetDisplay(id: *mut c_void) -> Display;
    fn eglInitialize(d: Display, major: *mut i32, minor: *mut i32) -> u32;
    fn eglChooseConfig(d: Display, attrs: *const i32, configs: *mut Config, size: i32, n: *mut i32) -> u32;
    fn eglGetConfigAttrib(d: Display, cfg: Config, attr: i32, v: *mut i32) -> u32;
    fn eglCreateContext(d: Display, cfg: Config, share: Context, attrs: *const i32) -> Context;
    fn eglCreateWindowSurface(d: Display, cfg: Config, win: *mut c_void, attrs: *const i32) -> Surface;
    fn eglMakeCurrent(d: Display, draw: Surface, read: Surface, ctx: Context) -> u32;
    fn eglSwapBuffers(d: Display, s: Surface) -> u32;
    fn eglDestroySurface(d: Display, s: Surface) -> u32;
    fn eglDestroyContext(d: Display, c: Context) -> u32;
    fn eglQuerySurface(d: Display, s: Surface, attr: i32, v: *mut i32) -> u32;
    fn eglGetProcAddress(name: *const c_char) -> *mut c_void;
    fn eglGetError() -> i32;
    fn eglReleaseThread() -> u32;
}

const NONE: i32 = 0x3038;
const RED_SIZE: i32 = 0x3024;
const GREEN_SIZE: i32 = 0x3023;
const BLUE_SIZE: i32 = 0x3022;
const ALPHA_SIZE: i32 = 0x3021;
const RENDERABLE_TYPE: i32 = 0x3040;
const SURFACE_TYPE: i32 = 0x3033;
const WINDOW_BIT: i32 = 0x0004;
const OPENGL_ES2_BIT: i32 = 0x0004;
const OPENGL_ES3_BIT: i32 = 0x0040;
const CONTEXT_CLIENT_VERSION: i32 = 0x3098;
/// Lets the surface feed a MediaCodec input surface.
const RECORDABLE_ANDROID: i32 = 0x3142;
const WIDTH: i32 = 0x3057;
const HEIGHT: i32 = 0x3056;
const BAD_NATIVE_WINDOW: i32 = 0x300B;
const BAD_SURFACE: i32 = 0x300D;
const CONTEXT_LOST: i32 = 0x300E;

type PresentationTimeFn = unsafe extern "C" fn(Display, Surface, i64) -> u32;

pub struct Egl {
    display: Display,
    config: Config,
    context: Context,
    presentation_time: Option<PresentationTimeFn>,
}

fn err() -> String {
    format!("0x{:x}", unsafe { eglGetError() })
}

impl Egl {
    pub fn new() -> Result<Self> {
        unsafe {
            let display = eglGetDisplay(null_mut());
            if display.is_null() || eglInitialize(display, null_mut(), null_mut()) == 0 {
                bail!("eglInitialize: {}", err());
            }
            // ES3 first, ES2 as a fallback; always recordable so the same
            // config works for the encoder surface.
            for (bit, version) in [(OPENGL_ES3_BIT, 3), (OPENGL_ES2_BIT, 2)] {
                let attrs = [
                    RED_SIZE, 8, GREEN_SIZE, 8, BLUE_SIZE, 8, ALPHA_SIZE, 8,
                    RENDERABLE_TYPE, bit, SURFACE_TYPE, WINDOW_BIT, RECORDABLE_ANDROID, 1, NONE,
                ];
                // The sizes are minimums and deeper configs sort first, so
                // pick the exact RGBA8888 one out of the matches.
                let (mut configs, mut n) = ([null_mut(); 64], 0);
                if eglChooseConfig(display, attrs.as_ptr(), configs.as_mut_ptr(), configs.len() as i32, &mut n) == 0 {
                    continue;
                }
                let exact = |c: Config| {
                    [RED_SIZE, GREEN_SIZE, BLUE_SIZE, ALPHA_SIZE].iter().all(|&a| {
                        let mut v = 0;
                        eglGetConfigAttrib(display, c, a, &mut v) != 0 && v == 8
                    })
                };
                let Some(config) = configs[..n.max(0) as usize].iter().copied().find(|&c| exact(c)) else { continue };
                let ctx_attrs = [CONTEXT_CLIENT_VERSION, version, NONE];
                let context = eglCreateContext(display, config, null_mut(), ctx_attrs.as_ptr());
                if context.is_null() {
                    continue;
                }
                let p = eglGetProcAddress(c"eglPresentationTimeANDROID".as_ptr());
                let presentation_time =
                    (!p.is_null()).then(|| std::mem::transmute::<*mut c_void, PresentationTimeFn>(p));
                log::info!("EGL: GLES {version} context");
                return Ok(Self { display, config, context, presentation_time });
            }
            bail!("no recordable RGBA8888 GLES config: {}", err())
        }
    }

    pub fn create_surface(&self, window: *mut ndk_sys::ANativeWindow) -> Result<Surface> {
        let attrs = [NONE];
        let s = unsafe { eglCreateWindowSurface(self.display, self.config, window.cast(), attrs.as_ptr()) };
        if s.is_null() {
            bail!("eglCreateWindowSurface: {}", err());
        }
        Ok(s)
    }

    pub fn destroy_surface(&self, s: Surface) {
        unsafe {
            eglMakeCurrent(self.display, null_mut(), null_mut(), null_mut());
            eglDestroySurface(self.display, s);
        }
    }

    pub fn make_current(&self, s: Surface) -> Result<()> {
        if unsafe { eglMakeCurrent(self.display, s, s, self.context) } == 0 {
            bail!("eglMakeCurrent: {}", err());
        }
        Ok(())
    }

    /// `Err` means the surface is gone (window destroyed) or the context lost.
    pub fn swap(&self, s: Surface) -> Result<()> {
        if unsafe { eglSwapBuffers(self.display, s) } == 0 {
            let e = unsafe { eglGetError() };
            if matches!(e, BAD_NATIVE_WINDOW | BAD_SURFACE | CONTEXT_LOST) {
                bail!("eglSwapBuffers: surface lost (0x{e:x})");
            }
            log::warn!("eglSwapBuffers: 0x{e:x}");
        }
        Ok(())
    }

    /// Timestamp (ns) for the next frame swapped into an encoder surface.
    pub fn set_presentation_time(&self, s: Surface, ns: i64) {
        if let Some(f) = self.presentation_time {
            unsafe { f(self.display, s, ns) };
        }
    }

    pub fn surface_size(&self, s: Surface) -> (i32, i32) {
        let (mut w, mut h) = (0, 0);
        unsafe {
            eglQuerySurface(self.display, s, WIDTH, &mut w);
            eglQuerySurface(self.display, s, HEIGHT, &mut h);
        }
        (w, h)
    }

    /// GL entry points: core functions from libGLESv3 (Android's
    /// eglGetProcAddress is only guaranteed for extensions), the rest via EGL.
    pub fn load_gl(&self) -> glow::Context {
        let lib = unsafe {
            let l = libc::dlopen(c"libGLESv3.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if l.is_null() { libc::dlopen(c"libGLESv2.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) } else { l }
        };
        unsafe {
            glow::Context::from_loader_function(|name| {
                let Ok(c) = CString::new(name) else { return std::ptr::null() };
                let mut p = if lib.is_null() { null_mut() } else { libc::dlsym(lib, c.as_ptr()) };
                if p.is_null() {
                    p = eglGetProcAddress(c.as_ptr());
                }
                p as *const c_void
            })
        }
    }
}

impl Drop for Egl {
    fn drop(&mut self) {
        // No eglTerminate: the display is process-wide and a newer activity
        // instance may already be using it.
        unsafe {
            eglMakeCurrent(self.display, null_mut(), null_mut(), null_mut());
            eglDestroyContext(self.display, self.context);
            eglReleaseThread();
        }
    }
}
