//! Pure geometry (host-testable): output size, capture size choice, and the
//! texture transform that rotates/crops/mirrors the camera picture.
//!
//! Coordinates are normalized `(s, t)` in `[0, 1]`, `s` to the right and `t`
//! up (GL texture convention, origin bottom-left).

use cambridge_proto::{Aspect, frame_size};
use std::cmp::Reverse;

/// `(x, y) -> (a*x + b*y + c, d*x + e*y + f)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Affine(pub [f32; 6]);

impl Affine {
    pub const IDENTITY: Affine = Affine([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);

    pub fn apply(&self, (x, y): (f32, f32)) -> (f32, f32) {
        let [a, b, c, d, e, f] = self.0;
        (a * x + b * y + c, d * x + e * y + f)
    }

    /// `self` after `inner`: `p -> self(inner(p))`.
    pub fn after(&self, inner: &Affine) -> Affine {
        let [a, b, c, d, e, f] = self.0;
        let [a2, b2, c2, d2, e2, f2] = inner.0;
        Affine([
            a * a2 + b * d2,
            a * b2 + b * e2,
            a * c2 + b * f2 + c,
            d * a2 + e * d2,
            d * b2 + e * e2,
            d * c2 + e * f2 + f,
        ])
    }

    /// The 2D part of a column-major 4x4 texture matrix (as returned by
    /// `SurfaceTexture.getTransformMatrix`).
    pub fn from_tex_matrix(m: &[f32; 16]) -> Affine {
        Affine([m[0], m[4], m[12], m[1], m[5], m[13]])
    }

    /// `s -> 1 - s`.
    pub fn flip_s() -> Affine {
        Affine([-1.0, 0.0, 1.0, 0.0, 1.0, 0.0])
    }

    /// Scales about the center.
    pub fn scale_center(kx: f32, ky: f32) -> Affine {
        Affine([kx, 0.0, 0.5 - 0.5 * kx, 0.0, ky, 0.5 - 0.5 * ky])
    }

    /// Rotates sample positions clockwise by `deg` about the center, which
    /// shows the picture rotated counter-clockwise by `deg`.
    pub fn rotate_cw(deg: u32) -> Affine {
        let (sin, cos) = match deg % 360 {
            0 => (0.0, 1.0),
            90 => (1.0, 0.0),
            180 => (0.0, -1.0),
            270 => (-1.0, 0.0),
            d => (d as f32).to_radians().sin_cos(),
        };
        // x' = cos*dx + sin*dy, y' = -sin*dx + cos*dy, about (0.5, 0.5)
        Affine([cos, sin, 0.5 - 0.5 * cos - 0.5 * sin, -sin, cos, 0.5 + 0.5 * sin - 0.5 * cos])
    }
}

/// Size of the camera picture after Android's buffer transform, i.e. upright
/// in the device's natural orientation (portrait on phones).
pub fn natural_dims(cap: (i32, i32), sensor_orientation: i32) -> (f32, f32) {
    if sensor_orientation.rem_euclid(180) == 90 {
        (cap.1 as f32, cap.0 as f32)
    } else {
        (cap.0 as f32, cap.1 as f32)
    }
}

/// Camera picture as displayed: natural picture rotated by the display
/// rotation (`Display.getRotation()` in degrees).
pub fn displayed_dims(cap: (i32, i32), sensor_orientation: i32, rotation: u32) -> (f32, f32) {
    let (w, h) = natural_dims(cap, sensor_orientation);
    if rotation % 180 == 90 { (h, w) } else { (w, h) }
}

/// Encoded size for the current display: landscape when the displayed camera
/// picture is landscape (= the phone's screen is), portrait otherwise.
pub fn output_size(aspect: Aspect, res: u32, landscape: bool) -> (u32, u32) {
    let (w, h) = frame_size(aspect, res);
    if landscape { (w, h) } else { (h, w) }
}

/// How the output frame samples the camera picture.
#[derive(Clone, Copy, Debug)]
pub struct View {
    pub cap: (i32, i32),
    pub sensor_orientation: i32,
    pub front: bool,
    /// Display rotation in degrees (0/90/180/270).
    pub rotation: u32,
    pub out: (u32, u32),
    /// User mirror toggle (horizontal flip of the output).
    pub mirror: bool,
}

/// Android mirrors front-camera buffers (selfie view); the stream undoes that
/// so it shows the true picture, and leaves mirroring to the user's toggle.
/// Flip if a device shows the front camera mirrored by default.
pub const UNMIRROR_FRONT: bool = true;

impl View {
    /// Center-crop factors applied to the displayed picture so it fills the
    /// output aspect.
    pub fn crop(&self) -> (f32, f32) {
        let (rw, rh) = displayed_dims(self.cap, self.sensor_orientation, self.rotation);
        let ar = rw / rh;
        let ao = self.out.0 as f32 / self.out.1 as f32;
        if ar > ao { (ao / ar, 1.0) } else { (1.0, ar / ao) }
    }

    /// Output `(s, t)` -> natural upright picture `(s, t)` (as the
    /// SurfaceTexture shows it). Compose with the SurfaceTexture matrix to
    /// get texture coordinates.
    ///
    /// Chain, applied to the output position: mirror -> center crop ->
    /// display rotation. The front camera's buffers are already mirrored, and
    /// in that mirrored space the display rotation is corrected the same way
    /// as for the back camera (Camera2Basic uses one preview transform for
    /// both), so undoing the mirror belongs in output space with the user's
    /// toggle. Undoing it after the rotation would turn the picture upside
    /// down at 90°/270°.
    pub fn output_to_natural(&self) -> Affine {
        let flip = self.mirror ^ (self.front && UNMIRROR_FRONT);
        let mut t = if flip { Affine::flip_s() } else { Affine::IDENTITY };
        let (kx, ky) = self.crop();
        t = Affine::scale_center(kx, ky).after(&t);
        // The display rotation is how far the drawn graphics are turned
        // clockwise from natural; the camera picture must turn the opposite
        // way (counter-clockwise) to stay upright on screen.
        Affine::rotate_cw(self.rotation).after(&t)
    }

    pub fn tex_transform(&self, tex_matrix: &[f32; 16]) -> Affine {
        Affine::from_tex_matrix(tex_matrix).after(&self.output_to_natural())
    }
}

/// Picks the camera stream size to crop `aspect`/`res` from, out of `sizes`
/// (landscape `(w, h)` the camera can deliver at the wanted fps).
///
/// Among sizes big enough after cropping, prefers the widest view, then the
/// fewest pixels. Every mode is itself a centre crop of the 4:3 sensor, so
/// 16:10 comes from a 4:3 mode rather than a 16:9 one, while 1:1 gains nothing
/// from a square mode over a (usually much smaller) 4:3 one.
pub fn pick_capture_size(sizes: &[(i32, i32)], aspect: Aspect, res: u32) -> Option<(i32, i32)> {
    let (lw, lh) = frame_size(aspect, res);
    let (n, d) = aspect.ratio();
    let a = n as f64 / d as f64;
    sizes
        .iter()
        .copied()
        .filter(|&(w, h)| w >= h && h > 0)
        .filter(|&(w, h)| {
            let cw = (w as f64).min(h as f64 * a);
            let ch = (h as f64).min(w as f64 / a);
            // 1% slack: 1080 vs 1088-high sensor modes and rounding.
            cw >= lw as f64 * 0.99 && ch >= lh as f64 * 0.99
        })
        .min_by_key(|&(w, h)| {
            const SENSOR: f64 = 4.0 / 3.0;
            let r = w as f64 / h as f64;
            let view_w = (r / SENSOR).min(1.0) * (a / r).min(1.0);
            let view_h = (SENSOR / r).min(1.0) * (r / a).min(1.0);
            (Reverse((view_w * view_h * 1000.0).round() as i64), w as i64 * h as i64)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: (f32, f32), b: (f32, f32)) -> bool {
        (a.0 - b.0).abs() < 1e-5 && (a.1 - b.1).abs() < 1e-5
    }

    #[test]
    fn affine_compose() {
        let r = Affine::rotate_cw(90);
        // sample top-middle of the view -> right-middle of the source
        assert!(close(r.apply((0.5, 1.0)), (1.0, 0.5)));
        assert!(close(r.apply((0.0, 0.5)), (0.5, 1.0)));
        let full = Affine::rotate_cw(90).after(&Affine::rotate_cw(270));
        assert!(close(full.apply((0.2, 0.7)), (0.2, 0.7)));
        let f = Affine::flip_s().after(&Affine::flip_s());
        assert!(close(f.apply((0.3, 0.4)), (0.3, 0.4)));
        let m = [0.0, -1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 1.0];
        let t = Affine::from_tex_matrix(&m);
        assert!(close(t.apply((0.0, 0.0)), (0.0, 1.0)));
        assert!(close(t.apply((1.0, 0.0)), (0.0, 0.0)));
    }

    #[test]
    fn crop_and_dims() {
        // Back camera, 1920x1080 buffers, sensor 90: natural picture 1080x1920.
        let mut v = View {
            cap: (1920, 1080),
            sensor_orientation: 90,
            front: false,
            rotation: 0,
            out: (1080, 1920),
            mirror: false,
        };
        assert_eq!(natural_dims(v.cap, 90), (1080.0, 1920.0));
        assert_eq!(v.crop(), (1.0, 1.0));
        assert!(close(v.output_to_natural().apply((0.25, 0.75)), (0.25, 0.75)));
        // Landscape: display rotated 90, output 1920x1080, no crop.
        v.rotation = 90;
        v.out = (1920, 1080);
        assert_eq!(v.crop(), (1.0, 1.0));
        // Output top-middle comes from the natural picture's right-middle.
        assert!(close(v.output_to_natural().apply((0.5, 1.0)), (1.0, 0.5)));
        // 16:10 from a 4:3 capture in landscape: crop top/bottom.
        v.cap = (1920, 1440);
        v.out = (1728, 1080);
        let (kx, ky) = v.crop();
        assert!((kx - 1.0).abs() < 1e-6 && (ky - (4.0 / 3.0) / 1.6).abs() < 1e-5);
        // Mirror flips output horizontally before anything else.
        v.mirror = true;
        v.cap = (1920, 1080);
        v.out = (1920, 1080);
        assert!(close(v.output_to_natural().apply((0.0, 0.5)), v_no_mirror(&v).apply((1.0, 0.5))));
    }

    /// The front camera (mirrored buffers, un-mirrored by us) must sample
    /// like a mirrored back camera at every display rotation.
    #[test]
    fn front_matches_mirrored_back() {
        for rot in [0, 90, 180, 270] {
            let out = if rot % 180 == 90 { (1920, 1080) } else { (1080, 1920) };
            let back = View { cap: (1920, 1080), sensor_orientation: 90, front: false, rotation: rot, out, mirror: true };
            let front = View { front: true, mirror: false, ..back };
            for p in [(0.1, 0.2), (0.5, 1.0), (0.9, 0.3)] {
                let (a, b) = (front.output_to_natural().apply(p), back.output_to_natural().apply(p));
                assert!(close(a, b), "rot {rot}: {a:?} vs {b:?}");
            }
        }
    }

    fn v_no_mirror(v: &View) -> Affine {
        View { mirror: false, ..*v }.output_to_natural()
    }

    #[test]
    fn capture_size_choice() {
        let sizes = [
            (4000, 3000),
            (1920, 1440),
            (1920, 1080),
            (1440, 1080),
            (1280, 720),
            (1080, 1080),
            (720, 720),
            (640, 480),
        ];
        let p = |a, r| pick_capture_size(&sizes, a, r);
        assert_eq!(p(Aspect::R16x9, 1080), Some((1920, 1080)));
        assert_eq!(p(Aspect::R16x9, 720), Some((1280, 720)));
        assert_eq!(p(Aspect::R4x3, 1080), Some((1440, 1080)));
        assert_eq!(p(Aspect::R1x1, 1080), Some((1080, 1080)));
        assert_eq!(p(Aspect::R1x1, 1440), Some((1920, 1440)));
        assert_eq!(p(Aspect::R16x10, 1080), Some((1920, 1440)));
        assert_eq!(p(Aspect::R16x9, 1440), Some((4000, 3000)));
        assert_eq!(p(Aspect::R16x9, 480), Some((1280, 720)));
        assert_eq!(pick_capture_size(&[(1280, 720)], Aspect::R16x9, 1080), None);
        // The phone's only square mode is a full-sensor one.
        let vivo = [(3072, 3072), (2560, 1920), (1920, 1440), (1920, 1088), (1920, 1080), (1440, 1080)];
        assert_eq!(pick_capture_size(&vivo, Aspect::R1x1, 1080), Some((1440, 1080)));
    }
}
