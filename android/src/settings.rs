//! User settings (host-testable): what the phone UI edits, persisted as
//! `key=value` lines in the app's internal storage.

use crate::geom::pick_capture_size;
use cambridge_proto::{Aspect, Orientation, RESOLUTIONS, StreamRequest};
use std::fmt::Write as _;

/// Auto white balance mode (`ACAMERA_CONTROL_AWB_MODE_AUTO`).
pub const WB_AUTO: u8 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Camera id, or `back`/`front`/`external` until resolved.
    pub camera: String,
    pub aspect: Aspect,
    /// Short side, one of [`RESOLUTIONS`].
    pub res: u32,
    pub fps: u32,
    /// bit/s
    pub bitrate: u32,
    pub orientation: Orientation,
    pub mirror: bool,
    /// Rule-of-thirds lines over the preview.
    pub grid: bool,
    /// Camera2 AWB mode number.
    pub wb: u8,
    /// Exposure compensation in tenths of an EV.
    pub ev: i32,
    /// Focus once and hold, instead of continuously.
    pub af_hold: bool,
    /// Percent: 100 = 1.0x.
    pub zoom: u32,
    /// Not saved: the light should never come on by itself at launch.
    pub torch: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            camera: "back".into(),
            aspect: Aspect::R16x9,
            res: 1080,
            fps: 30,
            bitrate: 8_000_000,
            orientation: Orientation::Landscape,
            mirror: false,
            grid: true,
            wb: WB_AUTO,
            ev: 0,
            af_hold: false,
            zoom: 100,
            torch: false,
        }
    }
}

pub const MIN_BITRATE: u32 = 1_000_000;
pub const MAX_BITRATE: u32 = 30_000_000;

impl Settings {
    pub fn to_text(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "camera={}", self.camera);
        let _ = writeln!(s, "aspect={}", self.aspect);
        let _ = writeln!(s, "res={}", self.res);
        let _ = writeln!(s, "fps={}", self.fps);
        let _ = writeln!(s, "bitrate={}", self.bitrate);
        let _ = writeln!(s, "orientation={}", self.orientation);
        let _ = writeln!(s, "mirror={}", u8::from(self.mirror));
        let _ = writeln!(s, "grid={}", u8::from(self.grid));
        let _ = writeln!(s, "wb={}", self.wb);
        let _ = writeln!(s, "ev={}", self.ev);
        let _ = writeln!(s, "af_hold={}", u8::from(self.af_hold));
        let _ = writeln!(s, "zoom={}", self.zoom);
        s
    }

    /// Lenient: unknown keys and bad values keep the defaults.
    pub fn from_text(text: &str) -> Self {
        let mut s = Self::default();
        for line in text.lines() {
            let Some((k, v)) = line.trim().split_once('=') else { continue };
            match k {
                "camera" if !v.is_empty() => s.camera = v.to_owned(),
                "aspect" => s.aspect = v.parse().unwrap_or(s.aspect),
                "res" => s.res = v.parse().ok().filter(|r| RESOLUTIONS.contains(r)).unwrap_or(s.res),
                "fps" => s.fps = v.parse().ok().filter(|&f| f > 0).unwrap_or(s.fps),
                "bitrate" => s.bitrate = v.parse().map_or(s.bitrate, |b: u32| b.clamp(MIN_BITRATE, MAX_BITRATE)),
                "orientation" if v == "lock" => s.orientation = Orientation::Auto,
                "orientation" => s.orientation = v.parse().unwrap_or(s.orientation),
                "mirror" => s.mirror = v == "1",
                "grid" => s.grid = v == "1",
                "wb" => s.wb = v.parse().unwrap_or(s.wb),
                "ev" => s.ev = v.parse().unwrap_or(s.ev),
                "af_hold" => s.af_hold = v == "1",
                "zoom" => s.zoom = v.parse().unwrap_or(s.zoom),
                _ => {}
            }
        }
        s
    }
}

/// Picture controls a camera has. The default is none of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PictureCaps {
    pub torch: bool,
    /// Can both focus continuously and focus once.
    pub af: bool,
    /// AWB mode numbers.
    pub wb: Vec<u8>,
    /// Exposure compensation range in tenths of an EV; `(0, 0)` if fixed.
    pub ev: (i32, i32),
    /// Percent; 100 or less if the camera can't zoom.
    pub max_zoom: u32,
}

/// What the settings need to know about one camera.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CamCaps {
    pub id: String,
    pub facing: &'static str,
    /// Frame rates the camera can hold steadily (max of an AE fps range).
    pub fps: Vec<u32>,
    /// Landscape stream sizes usable at each of `fps` (same order).
    pub sizes_at_fps: Vec<Vec<(i32, i32)>>,
    pub picture: PictureCaps,
}

impl CamCaps {
    pub fn sizes(&self, fps: u32) -> &[(i32, i32)] {
        self.fps.iter().position(|&f| f == fps).map_or(&[], |i| &self.sizes_at_fps[i])
    }

    pub fn resolutions(&self, aspect: Aspect, fps: u32) -> Vec<u32> {
        let sizes = self.sizes(fps);
        RESOLUTIONS.into_iter().filter(|&r| pick_capture_size(sizes, aspect, r).is_some()).collect()
    }
}

/// Camera id `want` refers to: an exact id, else the first camera with that
/// facing (the primary lens on most phones).
pub fn resolve_camera<'a>(cams: &'a [CamCaps], want: &str) -> Option<&'a CamCaps> {
    cams.iter().find(|c| c.id == want).or_else(|| cams.iter().find(|c| c.facing == want))
}

/// A request the phone cannot satisfy as asked.
#[derive(Debug, PartialEq, Eq)]
pub struct Unsupported(pub String);

impl Settings {
    /// Makes the settings valid for `cams`: an existing camera id, a
    /// supported fps, and a resolution available at the aspect (the nearest
    /// lower one, else the lowest). Returns true if anything changed.
    pub fn normalize(&mut self, cams: &[CamCaps]) -> bool {
        let before = self.clone();
        let Some(cam) = resolve_camera(cams, &self.camera).or_else(|| resolve_camera(cams, "back")).or(cams.first())
        else {
            return false;
        };
        self.camera = cam.id.clone();
        if !cam.fps.contains(&self.fps) {
            // Nearest supported rate, preferring the lower one.
            if let Some(&f) = cam.fps.iter().filter(|&&f| f <= self.fps).max().or_else(|| cam.fps.iter().min()) {
                self.fps = f;
            }
        }
        let res = cam.resolutions(self.aspect, self.fps);
        if !res.contains(&self.res)
            && let Some(&r) = res.iter().filter(|&&r| r <= self.res).max().or(res.first())
        {
            self.res = r;
        }
        self.bitrate = self.bitrate.clamp(MIN_BITRATE, MAX_BITRATE);
        let p = &cam.picture;
        self.torch &= p.torch;
        self.af_hold &= p.af;
        if !p.wb.contains(&self.wb) {
            self.wb = WB_AUTO;
        }
        self.ev = self.ev.clamp(p.ev.0, p.ev.1.max(p.ev.0));
        self.zoom = self.zoom.clamp(100, p.max_zoom.max(100));
        *self != before
    }

    /// Applies a PC's overrides, refusing ones this phone cannot do.
    pub fn apply_request(&mut self, req: &StreamRequest, cams: &[CamCaps]) -> Result<(), Unsupported> {
        let mut s = self.clone();
        if let Some(c) = &req.camera {
            let Some(cam) = resolve_camera(cams, c) else {
                let ids: Vec<_> = cams.iter().map(|c| format!("{} ({})", c.id, c.facing)).collect();
                return Err(Unsupported(format!("no camera {c:?}; cameras: {}", ids.join(", "))));
            };
            s.camera = cam.id.clone();
        }
        let cam = resolve_camera(cams, &s.camera).ok_or_else(|| Unsupported("no cameras available".into()))?;
        if let Some(a) = req.aspect {
            s.aspect = a;
        }
        if let Some(f) = req.fps {
            if !cam.fps.contains(&f) {
                return Err(Unsupported(format!("camera {} cannot do {f} fps; supported: {:?}", cam.id, cam.fps)));
            }
            s.fps = f;
        } else if !cam.fps.contains(&s.fps) {
            s.normalize(cams);
        }
        let avail = cam.resolutions(s.aspect, s.fps);
        if let Some(r) = req.res {
            if !avail.contains(&r) {
                return Err(Unsupported(format!(
                    "camera {} has no {r}p at {} and {} fps; available: {avail:?}",
                    cam.id, s.aspect, s.fps
                )));
            }
            s.res = r;
        }
        if let Some(b) = req.bitrate {
            s.bitrate = b.clamp(MIN_BITRATE, MAX_BITRATE);
        }
        if let Some(o) = req.orientation {
            s.orientation = o;
        }
        if let Some(m) = req.mirror {
            s.mirror = m;
        }
        s.normalize(cams);
        *self = s;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cams() -> Vec<CamCaps> {
        let back = vec![(1920, 1440), (1920, 1080), (1440, 1080), (1280, 720), (1080, 1080), (640, 480)];
        let front = vec![(1280, 720), (960, 720), (720, 720), (640, 480)];
        let picture = PictureCaps { torch: true, af: true, wb: vec![1, 5], ev: (-20, 20), max_zoom: 1000 };
        vec![
            CamCaps {
                id: "0".into(),
                facing: "back",
                fps: vec![15, 24, 30],
                sizes_at_fps: vec![back.clone(); 3],
                picture: picture.clone(),
            },
            CamCaps {
                id: "1".into(),
                facing: "front",
                fps: vec![15, 30],
                sizes_at_fps: vec![front.clone(); 2],
                picture: PictureCaps { torch: false, af: false, max_zoom: 400, ..picture },
            },
        ]
    }

    #[test]
    fn text_roundtrip() {
        let s = Settings {
            camera: "1".into(),
            aspect: Aspect::R16x10,
            res: 720,
            fps: 24,
            bitrate: 12_000_000,
            orientation: Orientation::Portrait,
            mirror: true,
            grid: false,
            wb: 5,
            ev: -7,
            af_hold: true,
            zoom: 250,
            torch: false,
        };
        assert_eq!(Settings::from_text(&s.to_text()), s);
        let lit = Settings { torch: true, ..s.clone() };
        assert_eq!(Settings::from_text(&lit.to_text()), s, "torch must not survive a restart");
        assert_eq!(Settings::from_text("orientation=lock\nlocked=270").orientation, Orientation::Auto);
        assert_eq!(Settings::from_text("garbage\nres=999\nfps=x"), Settings::default());
    }

    #[test]
    fn normalize_clamps() {
        let c = cams();
        let mut s = Settings { camera: "front".into(), res: 1080, ..Default::default() };
        assert!(s.normalize(&c));
        assert_eq!((s.camera.as_str(), s.res), ("1", 720));
        let mut s = Settings { camera: "9".into(), fps: 60, ..Default::default() };
        s.normalize(&c);
        assert_eq!((s.camera.as_str(), s.fps, s.res), ("0", 30, 1080));
        let mut ok = Settings { camera: "0".into(), ..Default::default() };
        assert!(!ok.normalize(&c));
    }

    #[test]
    fn picture_controls_follow_the_camera() {
        let c = cams();
        let all = Settings { wb: 5, ev: 15, af_hold: true, zoom: 800, torch: true, ..Default::default() };
        let mut back = Settings { camera: "0".into(), ..all.clone() };
        assert!(!back.normalize(&c), "{back:?}");
        let mut front = Settings { camera: "1".into(), res: 720, ..all };
        front.normalize(&c);
        assert_eq!((front.torch, front.af_hold, front.zoom, front.wb, front.ev), (false, false, 400, 5, 15));
        let mut bad = Settings { camera: "0".into(), wb: 7, ev: 99, zoom: 0, ..Default::default() };
        bad.normalize(&c);
        assert_eq!((bad.wb, bad.ev, bad.zoom), (WB_AUTO, 20, 100));
    }

    #[test]
    fn requests() {
        let c = cams();
        let mut s = Settings { camera: "0".into(), ..Default::default() };
        let req = StreamRequest { camera: Some("front".into()), res: Some(720), ..Default::default() };
        s.apply_request(&req, &c).unwrap();
        assert_eq!((s.camera.as_str(), s.res), ("1", 720));
        let bad = StreamRequest { res: Some(1080), ..Default::default() };
        assert!(s.apply_request(&bad, &c).is_err());
        assert_eq!(s.res, 720, "failed request must not change settings");
        assert!(s.apply_request(&StreamRequest { camera: Some("7".into()), ..Default::default() }, &c).is_err());
        assert!(s.apply_request(&StreamRequest { fps: Some(60), ..Default::default() }, &c).is_err());
        let a = StreamRequest { camera: Some("back".into()), aspect: Some(Aspect::R16x10), ..Default::default() };
        s.apply_request(&a, &c).unwrap();
        assert_eq!((s.camera.as_str(), s.aspect, s.res), ("0", Aspect::R16x10, 720));
    }
}
