//! Hardware H.264 encoder (AMediaCodec) fed by its own input surface, so
//! camera frames never touch the CPU.

use anyhow::{Result, anyhow, bail};
use ndk_sys as sys;
use std::ffi::CStr;
use std::ptr::null_mut;

const COLOR_FORMAT_SURFACE: i32 = 0x7F00_0789;
const CONFIGURE_FLAG_ENCODE: u32 = 1;
const PROFILE_BASELINE: i32 = 1;
const BITRATE_MODE_CBR: i32 = 2;
pub const BUFFER_FLAG_KEY_FRAME: u32 = 1;
pub const BUFFER_FLAG_CODEC_CONFIG: u32 = 2;
const INFO_TRY_AGAIN_LATER: isize = -1;
const INFO_OUTPUT_FORMAT_CHANGED: isize = -2;
const INFO_OUTPUT_BUFFERS_CHANGED: isize = -3;

/// Smallest H.264 level whose MaxMBPS/MaxFS fit, never below 4.1 so 1080p
/// gets the 50 Mbit/s ceiling instead of level 4's 20.
fn avc_level(w: i32, h: i32, fps: i32) -> i32 {
    let fs = ((w + 15) / 16) * ((h + 15) / 16);
    let mbps = fs * fps;
    const LEVELS: [(i32, i32, i32); 4] = [
        // (MaxMBPS, MaxFS, MediaCodecInfo.CodecProfileLevel constant)
        (245_760, 8_192, 0x1000),     // 4.1
        (522_240, 8_704, 0x2000),     // 4.2
        (589_824, 22_080, 0x4000),    // 5
        (983_040, 36_864, 0x8000),    // 5.1
    ];
    LEVELS.iter().find(|l| mbps <= l.0 && fs <= l.1).map_or(0x10000, |l| l.2) // else 5.2
}

/// Receives `(access unit, pts_us, MediaCodec buffer flags)`.
pub type Sink<'a> = dyn FnMut(&[u8], i64, u32) -> std::io::Result<()> + 'a;

pub struct Encoder {
    codec: *mut sys::AMediaCodec,
    surface: *mut sys::ANativeWindow,
    started: bool,
}

unsafe impl Send for Encoder {}

fn ok(st: sys::media_status_t, what: &str) -> Result<()> {
    if st == sys::media_status_t::AMEDIA_OK { Ok(()) } else { Err(anyhow!("{what}: media_status {}", st.0)) }
}

impl Encoder {
    pub fn new(w: i32, h: i32, fps: i32, bitrate: i32) -> Result<Self> {
        match Self::create(w, h, fps, bitrate, true) {
            Ok(e) => Ok(e),
            Err(e) => {
                log::warn!("encoder rejected tuned config ({e:#}); retrying with defaults");
                Self::create(w, h, fps, bitrate, false)
            }
        }
    }

    fn create(w: i32, h: i32, fps: i32, bitrate: i32, tuned: bool) -> Result<Self> {
        let codec = unsafe { sys::AMediaCodec_createEncoderByType(c"video/avc".as_ptr()) };
        if codec.is_null() {
            bail!("no H.264 encoder on this device");
        }
        let mut enc = Self { codec, surface: null_mut(), started: false };
        unsafe {
            let f = sys::AMediaFormat_new();
            let set = |k: &CStr, v: i32| sys::AMediaFormat_setInt32(f, k.as_ptr(), v);
            sys::AMediaFormat_setString(f, c"mime".as_ptr(), c"video/avc".as_ptr());
            set(c"width", w);
            set(c"height", h);
            set(c"color-format", COLOR_FORMAT_SURFACE);
            set(c"bitrate", bitrate);
            set(c"frame-rate", fps);
            set(c"i-frame-interval", 2); // seconds; bounds recovery after a decode error
            if tuned {
                // Baseline: no B-frames/CABAC, so any software decoder copes
                // and nothing is reordered (lower latency).
                set(c"profile", PROFILE_BASELINE);
                set(c"level", avc_level(w, h, fps));
                set(c"bitrate-mode", BITRATE_MODE_CBR);
                set(c"max-bframes", 0);
                set(c"priority", 0); // realtime
                set(c"latency", 1);
                // Deliberately NOT "prepend-sps-pps-to-idr-frames": on a vivo
                // (Android 16, Codec2) it swallowed the CODEC_CONFIG buffer and
                // the first IDR went out without SPS/PPS, so the client lost
                // the first GOP. The client keeps SPS/PPS for the session.
            }
            let r = sys::AMediaCodec_configure(codec, f, null_mut(), null_mut(), CONFIGURE_FLAG_ENCODE);
            sys::AMediaFormat_delete(f);
            ok(r, "configure encoder")?;
            ok(sys::AMediaCodec_createInputSurface(codec, &mut enc.surface), "createInputSurface")?;
            ok(sys::AMediaCodec_start(codec), "start encoder")?;
        }
        enc.started = true;
        Ok(enc)
    }

    pub fn surface(&self) -> *mut sys::ANativeWindow {
        self.surface
    }

    /// Asks for an IDR frame as soon as possible (API 26 `request-sync`).
    pub fn request_keyframe(&self) {
        unsafe {
            let f = sys::AMediaFormat_new();
            sys::AMediaFormat_setInt32(f, c"request-sync".as_ptr(), 0);
            sys::AMediaCodec_setParameters(self.codec, f);
            sys::AMediaFormat_delete(f);
        }
    }

    /// Changes the target bitrate on the fly (API 26 `video-bitrate`).
    pub fn set_bitrate(&self, bps: i32) {
        unsafe {
            let f = sys::AMediaFormat_new();
            sys::AMediaFormat_setInt32(f, c"video-bitrate".as_ptr(), bps);
            sys::AMediaCodec_setParameters(self.codec, f);
            sys::AMediaFormat_delete(f);
        }
    }

    /// SPS (csd-0) + PPS (csd-1) from the current output format, Annex-B.
    fn output_csd(&self) -> Vec<u8> {
        let mut out = Vec::new();
        unsafe {
            let fmt = sys::AMediaCodec_getOutputFormat(self.codec);
            if fmt.is_null() {
                return out;
            }
            for key in [c"csd-0", c"csd-1"] {
                let (mut p, mut n) = (null_mut(), 0usize);
                if sys::AMediaFormat_getBuffer(fmt, key.as_ptr(), &mut p, &mut n) && !p.is_null() && n > 0 {
                    let b = std::slice::from_raw_parts(p as *const u8, n);
                    if !(b.starts_with(&[0, 0, 0, 1]) || b.starts_with(&[0, 0, 1])) {
                        out.extend_from_slice(&[0, 0, 0, 1]);
                    }
                    out.extend_from_slice(b);
                }
            }
            sys::AMediaFormat_delete(fmt);
        }
        out
    }

    /// Waits up to `timeout_us` for one encoded access unit and hands it to
    /// `sink(data, pts_us, flags)`. Returns `Ok(false)` if nothing was ready.
    pub fn poll(
        &mut self,
        timeout_us: i64,
        sink: &mut Sink<'_>,
    ) -> Result<bool> {
        let mut info = sys::AMediaCodecBufferInfo { offset: 0, size: 0, presentationTimeUs: 0, flags: 0 };
        let idx = unsafe { sys::AMediaCodec_dequeueOutputBuffer(self.codec, &mut info, timeout_us) };
        match idx {
            INFO_OUTPUT_FORMAT_CHANGED => {
                // Forward SPS/PPS from csd-0/csd-1 in case an encoder never
                // emits a CODEC_CONFIG buffer. Duplicates are harmless.
                let csd = self.output_csd();
                if !csd.is_empty() {
                    sink(&csd, 0, BUFFER_FLAG_CODEC_CONFIG)?;
                }
                return Ok(true);
            }
            INFO_TRY_AGAIN_LATER | INFO_OUTPUT_BUFFERS_CHANGED => return Ok(false),
            i if i < 0 => bail!("encoder failed: dequeueOutputBuffer {i}"),
            _ => {}
        }
        let idx = idx as usize;
        let res = unsafe {
            let mut cap = 0usize;
            let base = sys::AMediaCodec_getOutputBuffer(self.codec, idx, &mut cap);
            if base.is_null() || info.size <= 0 {
                Ok(())
            } else {
                let data = std::slice::from_raw_parts(base.add(info.offset as usize), info.size as usize);
                sink(data, info.presentationTimeUs, info.flags)
            }
        };
        unsafe { sys::AMediaCodec_releaseOutputBuffer(self.codec, idx, false) };
        res?;
        Ok(true)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            if self.started {
                sys::AMediaCodec_stop(self.codec);
            }
            sys::AMediaCodec_delete(self.codec);
            if !self.surface.is_null() {
                sys::ANativeWindow_release(self.surface);
            }
        }
    }
}
