//! Thin RAII wrappers over the NDK Camera2 API (libcamera2ndk).

use crate::settings::{PictureCaps, Settings};
use anyhow::{Result, anyhow, bail};
use ndk_sys as sys;
use std::ffi::{CStr, CString, c_int, c_void};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicI32, Ordering};

// ndk-sys has the bindings but does not link the library.
#[link(name = "camera2ndk")]
unsafe extern "C" {}

const AIMAGE_FORMAT_PRIVATE: i32 = sys::AIMAGE_FORMATS::AIMAGE_FORMAT_PRIVATE.0 as i32;
const STREAM_CONFIG_OUTPUT: i32 = 0;

type Tag = sys::acamera_metadata_tag;

// Metadata values (ACAMERA_* enums).
const AE_MODE_ON: u8 = 1;
const AF_MODE_AUTO: u8 = 1;
const AF_MODE_CONTINUOUS_VIDEO: u8 = 3;
const AF_TRIGGER_IDLE: u8 = 0;
const AF_TRIGGER_START: u8 = 1;
const FLASH_MODE_OFF: u8 = 0;
const FLASH_MODE_TORCH: u8 = 2;

fn status_name(code: i32) -> &'static str {
    match code {
        -10001 => "invalid parameter",
        -10002 => "camera disconnected",
        -10003 => "out of memory",
        -10004 => "metadata not found",
        -10005 => "camera device error",
        -10006 => "camera service error",
        -10007 => "session closed",
        -10008 => "invalid operation",
        -10009 => "stream configuration failed",
        -10010 => "camera in use by another app",
        -10011 => "too many cameras in use",
        -10012 => "camera disabled by policy",
        -10013 => "camera permission denied",
        -10014 => "unsupported operation",
        _ => "unknown error",
    }
}

fn ck(st: sys::camera_status_t, what: &str) -> Result<()> {
    if st == sys::camera_status_t::ACAMERA_OK {
        Ok(())
    } else {
        Err(anyhow!("{what}: {} ({})", status_name(st.0), st.0))
    }
}

pub struct Manager(*mut sys::ACameraManager);

#[derive(Debug, Clone)]
pub struct CameraInfo {
    pub id: String,
    pub facing: &'static str,
    pub orientation: i32,
    pub hw_level: &'static str,
    /// Output sizes for PRIVATE (GPU/encoder surface) streams, largest first.
    pub sizes: Vec<(i32, i32)>,
    pub fps_ranges: Vec<(i32, i32)>,
    /// `(w, h, ns)`: shortest frame duration per PRIVATE output size.
    pub min_durations: Vec<(i32, i32, i64)>,
    pub picture: PictureCaps,
    /// Exposure compensation step in EV, and the range counted in steps.
    ev_step: f64,
    ev_range: (i32, i32),
    /// `(width, height)` of the active pixel array.
    array: (i32, i32),
}

/// The live picture settings in the camera's own units. `None` leaves a
/// control the camera doesn't have untouched.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Picture {
    torch: Option<bool>,
    pub af_hold: Option<bool>,
    wb: u8,
    ev_steps: i32,
    /// `x, y, width, height` on the active array. Digital zoom by crop
    /// region: the zoom-ratio control needs API 30.
    crop: Option<[i32; 4]>,
}

impl CameraInfo {
    /// Prefers a fixed `[fps, fps]` range (steady frame rate), then the
    /// variable range with the highest floor that still tops out at `fps`.
    pub fn pick_fps_range(&self, fps: i32) -> Option<(i32, i32)> {
        self.fps_ranges.iter().copied().filter(|r| r.1 == fps).max_by_key(|r| r.0)
    }

    pub fn picture(&self, s: &Settings) -> Picture {
        let (aw, ah) = self.array;
        Picture {
            torch: self.picture.torch.then_some(s.torch),
            af_hold: self.picture.af.then_some(s.af_hold),
            wb: s.wb,
            ev_steps: ((s.ev as f64 / 10.0 / self.ev_step).round() as i32).clamp(self.ev_range.0, self.ev_range.1),
            crop: (aw > 0 && ah > 0 && self.picture.max_zoom > 100).then(|| {
                let (w, h) = (aw * 100 / s.zoom as i32, ah * 100 / s.zoom as i32);
                [(aw - w) / 2, (ah - h) / 2, w, h]
            }),
        }
    }

    /// Frame rates and the landscape sizes usable at each, for the UI and
    /// settings validation.
    pub fn caps(&self) -> crate::settings::CamCaps {
        let mut fps: Vec<u32> = self.fps_ranges.iter().map(|r| r.1).filter(|&f| f >= 5).map(|f| f as u32).collect();
        fps.sort_unstable();
        fps.dedup();
        let sizes_at_fps = fps
            .iter()
            .map(|&f| {
                let budget = 1_000_000_000i64 / f as i64 + 100_000; // 0.1 ms slack
                self.sizes
                    .iter()
                    .copied()
                    .filter(|&(w, h)| w >= h)
                    .filter(|&(w, h)| {
                        self.min_durations
                            .iter()
                            .find(|d| d.0 == w && d.1 == h)
                            .is_none_or(|d| d.2 <= budget)
                    })
                    .collect()
            })
            .collect();
        crate::settings::CamCaps { id: self.id.clone(), facing: self.facing, fps, sizes_at_fps, picture: self.picture.clone() }
    }
}

impl Manager {
    pub fn new() -> Result<Self> {
        let p = unsafe { sys::ACameraManager_create() };
        if p.is_null() {
            bail!("ACameraManager_create failed");
        }
        Ok(Self(p))
    }

    pub fn ids(&self) -> Result<Vec<String>> {
        let mut list: *mut sys::ACameraIdList = null_mut();
        ck(unsafe { sys::ACameraManager_getCameraIdList(self.0, &mut list) }, "getCameraIdList")?;
        let ids = unsafe {
            let l = &*list;
            (0..l.numCameras as usize)
                .map(|i| CStr::from_ptr(*l.cameraIds.add(i)).to_string_lossy().into_owned())
                .collect()
        };
        unsafe { sys::ACameraManager_deleteCameraIdList(list) };
        Ok(ids)
    }

    pub fn info(&self, id: &str) -> Result<CameraInfo> {
        let cid = CString::new(id)?;
        let mut meta: *mut sys::ACameraMetadata = null_mut();
        ck(
            unsafe { sys::ACameraManager_getCameraCharacteristics(self.0, cid.as_ptr(), &mut meta) },
            "getCameraCharacteristics",
        )?;
        let entry = |tag: sys::acamera_metadata_tag| unsafe {
            let mut e: sys::ACameraMetadata_const_entry = std::mem::zeroed();
            (sys::ACameraMetadata_getConstEntry(meta, tag.0, &mut e) == sys::camera_status_t::ACAMERA_OK)
                .then_some(e)
        };
        let u8s = |tag| entry(tag).map_or(&[][..], |e| unsafe { std::slice::from_raw_parts(e.data.u8_, e.count as usize) });
        let i32s = |tag| entry(tag).map_or(&[][..], |e| unsafe { std::slice::from_raw_parts(e.data.i32_, e.count as usize) });
        type T = Tag;

        let facing = match u8s(T::ACAMERA_LENS_FACING).first() {
            Some(0) => "front",
            Some(1) => "back",
            Some(2) => "external",
            _ => "unknown",
        };
        let hw_level = match u8s(T::ACAMERA_INFO_SUPPORTED_HARDWARE_LEVEL).first() {
            Some(0) => "limited",
            Some(1) => "full",
            Some(2) => "legacy",
            Some(3) => "level3",
            Some(4) => "external",
            _ => "unknown",
        };
        let orientation = i32s(T::ACAMERA_SENSOR_ORIENTATION).first().copied().unwrap_or(0);
        let mut sizes: Vec<(i32, i32)> = i32s(T::ACAMERA_SCALER_AVAILABLE_STREAM_CONFIGURATIONS)
            .chunks_exact(4)
            .filter(|c| c[0] == AIMAGE_FORMAT_PRIVATE && c[3] == STREAM_CONFIG_OUTPUT)
            .map(|c| (c[1], c[2]))
            .collect();
        sizes.sort_by_key(|&(w, h)| std::cmp::Reverse(w * h));
        sizes.dedup();
        let fps_ranges = i32s(T::ACAMERA_CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
            .chunks_exact(2)
            .map(|c| (c[0], c[1]))
            .collect();
        let min_durations = entry(T::ACAMERA_SCALER_AVAILABLE_MIN_FRAME_DURATIONS)
            .map_or(&[][..], |e| unsafe { std::slice::from_raw_parts(e.data.i64_, e.count as usize) })
            .chunks_exact(4)
            .filter(|c| c[0] == AIMAGE_FORMAT_PRIVATE as i64)
            .map(|c| (c[1] as i32, c[2] as i32, c[3]))
            .collect();
        let ev_range = match i32s(T::ACAMERA_CONTROL_AE_COMPENSATION_RANGE) {
            &[lo, hi] => (lo, hi),
            _ => (0, 0),
        };
        let ev_step = entry(T::ACAMERA_CONTROL_AE_COMPENSATION_STEP)
            .filter(|e| e.count > 0)
            .map(|e| unsafe { *e.data.r })
            .filter(|r| r.numerator > 0 && r.denominator > 0)
            .map_or(1.0, |r| r.numerator as f64 / r.denominator as f64);
        let max_zoom = entry(T::ACAMERA_SCALER_AVAILABLE_MAX_DIGITAL_ZOOM)
            .filter(|e| e.count > 0)
            .map_or(1.0, |e| unsafe { *e.data.f });
        let array = match i32s(T::ACAMERA_SENSOR_INFO_ACTIVE_ARRAY_SIZE) {
            &[_, _, w, h] => (w, h),
            _ => (0, 0),
        };
        let af_modes = u8s(T::ACAMERA_CONTROL_AF_AVAILABLE_MODES);
        let picture = PictureCaps {
            torch: u8s(T::ACAMERA_FLASH_INFO_AVAILABLE).first() == Some(&1),
            af: af_modes.contains(&AF_MODE_AUTO) && af_modes.contains(&AF_MODE_CONTINUOUS_VIDEO),
            wb: u8s(T::ACAMERA_CONTROL_AWB_AVAILABLE_MODES).to_vec(),
            ev: ((ev_range.0 as f64 * ev_step * 10.0) as i32, (ev_range.1 as f64 * ev_step * 10.0) as i32),
            max_zoom: (max_zoom * 100.0) as u32,
        };
        unsafe { sys::ACameraMetadata_free(meta) };
        Ok(CameraInfo {
            id: id.to_owned(),
            facing,
            orientation,
            hw_level,
            sizes,
            fps_ranges,
            min_durations,
            picture,
            ev_step,
            ev_range,
            array,
        })
    }

    pub fn open(&self, id: &str) -> Result<Device> {
        let cid = CString::new(id)?;
        let state = Box::new(AtomicI32::new(0));
        let mut cbs = sys::ACameraDevice_StateCallbacks {
            context: &*state as *const AtomicI32 as *mut c_void,
            onDisconnected: Some(on_disconnected),
            onError: Some(on_error),
        };
        let mut dev = null_mut();
        ck(unsafe { sys::ACameraManager_openCamera(self.0, cid.as_ptr(), &mut cbs, &mut dev) }, "openCamera")?;
        Ok(Device { dev, state })
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        unsafe { sys::ACameraManager_delete(self.0) }
    }
}

unsafe extern "C" fn on_disconnected(ctx: *mut c_void, _: *mut sys::ACameraDevice) {
    unsafe { (*(ctx as *const AtomicI32)).store(-1, Ordering::Release) }
}

unsafe extern "C" fn on_error(ctx: *mut c_void, _: *mut sys::ACameraDevice, err: c_int) {
    unsafe { (*(ctx as *const AtomicI32)).store(err.max(1), Ordering::Release) }
}

unsafe extern "C" fn session_noop(_: *mut c_void, _: *mut sys::ACameraCaptureSession) {}

pub struct Device {
    dev: *mut sys::ACameraDevice,
    /// 0 = fine, -1 = disconnected (e.g. another app took the camera), >0 = ERROR_CAMERA_* code.
    /// Boxed: the camera service holds a raw pointer to it until close.
    state: Box<AtomicI32>,
}

impl Device {
    pub fn check(&self) -> Result<()> {
        match self.state.load(Ordering::Acquire) {
            0 => Ok(()),
            -1 => bail!("camera disconnected (taken by another app or app backgrounded)"),
            1 => bail!("camera in use by another app"),
            2 => bail!("too many cameras open"),
            3 => bail!("camera disabled by policy"),
            e => bail!("fatal camera error {e}"),
        }
    }

    /// Starts a repeating TEMPLATE_RECORD request into all `windows`.
    pub fn start(&self, windows: &[*mut sys::ANativeWindow], fps_range: (i32, i32), pic: &Picture) -> Result<Session> {
        let mut s = Session {
            session: null_mut(),
            request: null_mut(),
            container: null_mut(),
            outputs: Vec::new(),
            targets: Vec::new(),
        };
        unsafe {
            ck(
                sys::ACameraDevice_createCaptureRequest(self.dev, sys::ACameraDevice_request_template::TEMPLATE_RECORD, &mut s.request),
                "createCaptureRequest",
            )?;
            s.set_i32(Tag::ACAMERA_CONTROL_AE_TARGET_FPS_RANGE, &[fps_range.0, fps_range.1])?;
            ck(sys::ACaptureSessionOutputContainer_create(&mut s.container), "createOutputContainer")?;
            for &w in windows {
                let mut out = null_mut();
                ck(sys::ACaptureSessionOutput_create(w, &mut out), "createSessionOutput")?;
                s.outputs.push(out);
                ck(sys::ACaptureSessionOutputContainer_add(s.container, out), "addOutput")?;
                let mut tgt = null_mut();
                ck(sys::ACameraOutputTarget_create(w, &mut tgt), "createOutputTarget")?;
                s.targets.push(tgt);
                ck(sys::ACaptureRequest_addTarget(s.request, tgt), "addTarget")?;
            }
            let cbs = sys::ACameraCaptureSession_stateCallbacks {
                context: null_mut(),
                onClosed: Some(session_noop),
                onReady: Some(session_noop),
                onActive: Some(session_noop),
            };
            ck(sys::ACameraDevice_createCaptureSession(self.dev, s.container, &cbs, &mut s.session), "createCaptureSession")?;
        }
        s.apply(pic)?;
        Ok(s)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // Synchronous: once this returns the camera no longer writes to any of
        // the session's surfaces, so they can be released.
        unsafe { sys::ACameraDevice_close(self.dev) };
    }
}

pub struct Session {
    session: *mut sys::ACameraCaptureSession,
    request: *mut sys::ACaptureRequest,
    container: *mut sys::ACaptureSessionOutputContainer,
    outputs: Vec<*mut sys::ACaptureSessionOutput>,
    targets: Vec<*mut sys::ACameraOutputTarget>,
}

impl Session {
    fn set_u8(&self, tag: Tag, v: u8) -> Result<()> {
        ck(unsafe { sys::ACaptureRequest_setEntry_u8(self.request, tag.0, 1, &v) }, "setEntry")
    }

    fn set_i32(&self, tag: Tag, v: &[i32]) -> Result<()> {
        ck(unsafe { sys::ACaptureRequest_setEntry_i32(self.request, tag.0, v.len() as u32, v.as_ptr()) }, "setEntry")
    }

    /// (Re)issues the repeating request with these picture settings; takes
    /// effect within a few frames, without restarting the camera.
    pub fn apply(&mut self, p: &Picture) -> Result<()> {
        if let Some(on) = p.torch {
            // Torch only works with an AE mode that leaves the flash alone.
            self.set_u8(Tag::ACAMERA_CONTROL_AE_MODE, AE_MODE_ON)?;
            self.set_u8(Tag::ACAMERA_FLASH_MODE, if on { FLASH_MODE_TORCH } else { FLASH_MODE_OFF })?;
        }
        if let Some(hold) = p.af_hold {
            self.set_u8(Tag::ACAMERA_CONTROL_AF_MODE, if hold { AF_MODE_AUTO } else { AF_MODE_CONTINUOUS_VIDEO })?;
        }
        self.set_u8(Tag::ACAMERA_CONTROL_AWB_MODE, p.wb)?;
        self.set_i32(Tag::ACAMERA_CONTROL_AE_EXPOSURE_COMPENSATION, &[p.ev_steps])?;
        if let Some(crop) = &p.crop {
            self.set_i32(Tag::ACAMERA_SCALER_CROP_REGION, crop)?;
        }
        ck(
            unsafe {
                sys::ACameraCaptureSession_setRepeatingRequest(self.session, null_mut(), 1, &mut self.request, null_mut())
            },
            "setRepeatingRequest",
        )
    }

    /// One autofocus scan; in `AF_MODE_AUTO` the lens then stays put.
    pub fn focus(&mut self) -> Result<()> {
        // The trigger goes into a single request: repeating it would restart
        // the scan on every frame.
        self.set_u8(Tag::ACAMERA_CONTROL_AF_TRIGGER, AF_TRIGGER_START)?;
        let r = ck(
            unsafe { sys::ACameraCaptureSession_capture(self.session, null_mut(), 1, &mut self.request, null_mut()) },
            "capture",
        );
        self.set_u8(Tag::ACAMERA_CONTROL_AF_TRIGGER, AF_TRIGGER_IDLE)?;
        r
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            if !self.session.is_null() {
                sys::ACameraCaptureSession_close(self.session);
            }
            if !self.request.is_null() {
                sys::ACaptureRequest_free(self.request);
            }
            for &t in &self.targets {
                sys::ACameraOutputTarget_free(t);
            }
            if !self.container.is_null() {
                sys::ACaptureSessionOutputContainer_free(self.container);
            }
            for &o in &self.outputs {
                sys::ACaptureSessionOutput_free(o);
            }
        }
    }
}
