//! Minimal v4l2loopback writer: set an I420 output format, then write() frames.
//!
//! The picture size can change at any time. The device follows it unless
//! another app holds it (v4l2loopback then keeps the format locked), in which
//! case the picture is letterboxed into the locked size.

use crate::yuv::fit_i420;
use anyhow::{Context, Result, bail};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How often to check whether a held device has been released.
const RETRY: Duration = Duration::from_secs(1);

const V4L2_BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
const V4L2_CAP_VIDEO_OUTPUT: u32 = 0x0000_0002;
const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;
const V4L2_FIELD_NONE: u32 = 1;
const V4L2_COLORSPACE_REC709: u32 = 3;
const V4L2_PIX_FMT_YUV420: u32 = u32::from_le_bytes(*b"YU12");

#[repr(C)]
struct Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Default)]
struct PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    priv_: u32,
    flags: u32,
    ycbcr_enc: u32,
    quantization: u32,
    xfer_func: u32,
}

/// `struct v4l2_format`: the union holds pointers, so it is 8-aligned on
/// 64-bit and the payload starts at offset 8.
#[repr(C)]
struct Format {
    type_: u32,
    _pad: u32,
    pix: PixFormat,
    _rest: [u8; 200 - size_of::<PixFormat>()],
}

const _: () = assert!(size_of::<Capability>() == 104);
const _: () = assert!(size_of::<Format>() == 208);

const fn iowr(nr: u32, size: usize) -> u64 {
    ((3u64) << 30) | ((size as u64) << 16) | ((b'V' as u64) << 8) | nr as u64
}
const fn ior(nr: u32, size: usize) -> u64 {
    ((2u64) << 30) | ((size as u64) << 16) | ((b'V' as u64) << 8) | nr as u64
}
const VIDIOC_QUERYCAP: u64 = ior(0, size_of::<Capability>());
const VIDIOC_S_FMT: u64 = iowr(5, size_of::<Format>());
const VIDIOC_TRY_FMT: u64 = iowr(64, size_of::<Format>());

fn open_rw(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("open {} (is v4l2loopback loaded?)", path.display()))
}

pub struct Loopback {
    file: File,
    path: PathBuf,
    /// Format set on `file`.
    dims: Option<(u32, u32)>,
    /// Size of the last frame passed to `write_frame`.
    src: Option<(u32, u32)>,
    /// Last attempt to make the device match `src`.
    tried: Instant,
    fitted: Vec<u8>,
    pub card: String,
}

impl Loopback {
    pub fn open(path: &Path) -> Result<Self> {
        let file = open_rw(path)?;
        let mut cap: Capability = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_QUERYCAP as _, &mut cap) } < 0 {
            bail!("{}: VIDIOC_QUERYCAP: {}", path.display(), std::io::Error::last_os_error());
        }
        let caps = if cap.capabilities & V4L2_CAP_DEVICE_CAPS != 0 { cap.device_caps } else { cap.capabilities };
        let cstr = |b: &[u8]| String::from_utf8_lossy(b.split(|&c| c == 0).next().unwrap_or_default()).into_owned();
        let driver = cstr(&cap.driver);
        // With exclusive_caps=1 a loopback that already has a format and a
        // reader (e.g. a browser kept open across a client restart) only
        // advertises CAPTURE, yet still accepts a writer; S_FMT decides.
        if caps & V4L2_CAP_VIDEO_OUTPUT == 0 && driver != "v4l2 loopback" {
            bail!("{} ({driver}) is not a v4l2loopback device", path.display());
        }
        Ok(Self {
            file,
            path: path.to_owned(),
            dims: None,
            src: None,
            tried: Instant::now(),
            fitted: Vec::new(),
            card: cstr(&cap.card),
        })
    }

    /// `VIDIOC_S_FMT` or `VIDIOC_TRY_FMT` for a `w`x`h` I420 output. Returns
    /// the driver's answer, which is the current format if it is locked.
    fn format(&self, request: u64, w: u32, h: u32) -> std::io::Result<PixFormat> {
        let mut fmt: Format = unsafe { std::mem::zeroed() };
        fmt.type_ = V4L2_BUF_TYPE_VIDEO_OUTPUT;
        fmt.pix = PixFormat {
            width: w,
            height: h,
            pixelformat: V4L2_PIX_FMT_YUV420,
            field: V4L2_FIELD_NONE,
            bytesperline: w,
            sizeimage: w * h * 3 / 2,
            colorspace: V4L2_COLORSPACE_REC709,
            ..Default::default()
        };
        if unsafe { libc::ioctl(self.file.as_raw_fd(), request as _, &mut fmt) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(fmt.pix)
    }

    /// Switches the device to `w`x`h`, or leaves it at the size another app
    /// has it locked to. `self.dims` holds the outcome.
    fn set_format(&mut self, w: u32, h: u32) -> Result<()> {
        // TRY_FMT first: it tells whether the format is locked without
        // disturbing the reader that locked it.
        let failed = || format!("set {} to {w}x{h}", self.path.display());
        let cur = self.format(VIDIOC_TRY_FMT, w, h).with_context(failed)?;
        if self.dims == Some((cur.width, cur.height)) {
            return Ok(());
        }
        // Once written to, a descriptor owns buffers and S_FMT on it always
        // fails with EBUSY, so switching takes a fresh one.
        if self.dims.is_some() {
            self.file = open_rw(&self.path)?;
            self.dims = None;
        }
        let pix = match self.format(VIDIOC_S_FMT, w, h) {
            // A reader that takes the device during the ioctl makes it fail;
            // the next one reports the format it is now locked to.
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => self.format(VIDIOC_S_FMT, w, h),
            r => r,
        }
        .with_context(failed)?;
        let (dw, dh) = (pix.width, pix.height);
        if pix.pixelformat != V4L2_PIX_FMT_YUV420 || dw % 2 != 0 || dh % 2 != 0 {
            bail!("{} is locked to a non-I420 format by another app", self.path.display());
        }
        // write() is truncated to the driver's buffer size; a shorter buffer
        // would make write_all split one frame across two.
        if pix.sizeimage < dw * dh * 3 / 2 {
            bail!("loopback buffer {} B is smaller than a {dw}x{dh} I420 frame", pix.sizeimage);
        }
        self.dims = Some((dw, dh));
        Ok(())
    }

    /// Writes one packed I420 frame, switching the device format or scaling
    /// the frame if the size differs from the device's.
    pub fn write_frame(&mut self, w: u32, h: u32, i420: &[u8]) -> Result<()> {
        let changed = self.src != Some((w, h));
        if changed || (self.dims != Some((w, h)) && self.tried.elapsed() >= RETRY) {
            let before = self.dims;
            self.set_format(w, h)?;
            self.src = Some((w, h));
            self.tried = Instant::now();
            let path = self.path.display();
            match self.dims {
                Some(d) if d == (w, h) && before != self.dims => eprintln!("switched {path} to {w}x{h}"),
                Some(d) if d == (w, h) => eprintln!("{path} is already {w}x{h}"),
                Some((dw, dh)) if changed => {
                    eprintln!("{path} is held at {dw}x{dh} by another app; letterboxing {w}x{h} into it");
                }
                _ => {}
            }
        }
        let (dw, dh) = self.dims.context("loopback format not set")?;
        let frame = if (dw, dh) == (w, h) {
            i420
        } else {
            fit_i420(i420, w as usize, h as usize, &mut self.fitted, dw as usize, dh as usize);
            &self.fitted
        };
        self.file.write_all(frame).context("write frame to loopback")
    }
}
