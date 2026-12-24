//! Pack strided decoder output into a contiguous I420 buffer, applying an
//! optional clockwise rotation and horizontal mirror in the same pass, and
//! scale packed frames into a fixed-size output.

/// Output dimensions after rotating a `w`x`h` frame by `rot` degrees.
pub fn rotated_dims(w: usize, h: usize, rot: u32) -> (usize, usize) {
    if rot % 180 == 90 { (h, w) } else { (w, h) }
}

/// Copies one plane of `w`x`h` samples (row stride `stride`) into `dst`
/// (tightly packed, rotated dims). `mirror` flips the *output* horizontally.
fn plane(src: &[u8], stride: usize, w: usize, h: usize, rot: u32, mirror: bool, dst: &mut [u8]) {
    let (ow, _oh) = rotated_dims(w, h, rot);
    match (rot, mirror) {
        (0, false) => {
            for y in 0..h {
                dst[y * w..][..w].copy_from_slice(&src[y * stride..][..w]);
            }
        }
        (180, true) => {
            // Mirror of a 180° turn is a vertical flip.
            for y in 0..h {
                dst[(h - 1 - y) * w..][..w].copy_from_slice(&src[y * stride..][..w]);
            }
        }
        (0, true) | (180, false) => {
            for y in 0..h {
                let oy = if rot == 0 { y } else { h - 1 - y };
                let out = &mut dst[oy * w..][..w];
                out.copy_from_slice(&src[y * stride..][..w]);
                out.reverse();
            }
        }
        _ => {
            // 90 / 270: dst(row=x, col=h-1-y) for 90, dst(row=w-1-x, col=y) for 270.
            for y in 0..h {
                let row = &src[y * stride..][..w];
                let mut col = if rot == 90 { h - 1 - y } else { y };
                if mirror {
                    col = ow - 1 - col;
                }
                for (x, &px) in row.iter().enumerate() {
                    let orow = if rot == 90 { x } else { w - 1 - x };
                    dst[orow * ow + col] = px;
                }
            }
        }
    }
}

/// Planes: (data, stride) for Y, U, V of a `w`x`h` 4:2:0 frame.
pub fn pack_i420(
    planes: [(&[u8], usize); 3],
    w: usize,
    h: usize,
    rot: u32,
    mirror: bool,
    out: &mut Vec<u8>,
) -> (usize, usize) {
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let ysz = w * h;
    let csz = cw * ch;
    out.resize(ysz + 2 * csz, 0);
    let (y_out, rest) = out.split_at_mut(ysz);
    let (u_out, v_out) = rest.split_at_mut(csz);
    plane(planes[0].0, planes[0].1, w, h, rot, mirror, y_out);
    plane(planes[1].0, planes[1].1, cw, ch, rot, mirror, u_out);
    plane(planes[2].0, planes[2].1, cw, ch, rot, mirror, v_out);
    rotated_dims(w, h, rot)
}

/// Source indices and 8-bit weight of the second one, for output sample `i`
/// of `n` scaled from `len` samples (pixel centres aligned).
fn tap(i: usize, n: usize, len: usize) -> (usize, usize, u16) {
    let step = (len << 16) / n;
    let pos = (i * step + step / 2).saturating_sub(1 << 15).min((len - 1) << 16);
    let a = pos >> 16;
    (a, (a + 1).min(len - 1), (pos >> 8) as u16 & 0xff)
}

/// Bilinear-scales the `sw`x`sh` plane into the `rw`x`rh` rectangle that
/// starts at `dst[0]`, with `stride` bytes per output row.
fn scale_plane(src: &[u8], sw: usize, sh: usize, dst: &mut [u8], stride: usize, rw: usize, rh: usize) {
    let xs: Vec<_> = (0..rw).map(|x| tap(x, rw, sw)).collect();
    let mut row = vec![0u16; sw];
    for y in 0..rh {
        let (y0, y1, fy) = tap(y, rh, sh);
        let (top, bottom) = (&src[y0 * sw..][..sw], &src[y1 * sw..][..sw]);
        for ((r, &a), &b) in row.iter_mut().zip(top).zip(bottom) {
            *r = u16::from(a) * (256 - fy) + u16::from(b) * fy;
        }
        for (out, &(x0, x1, fx)) in dst[y * stride..][..rw].iter_mut().zip(&xs) {
            let v = u32::from(row[x0]) * u32::from(256 - fx) + u32::from(row[x1]) * u32::from(fx);
            *out = ((v + (1 << 15)) >> 16) as u8;
        }
    }
}

/// Largest even-sized rectangle of `sw`x`sh`'s aspect ratio that fits in
/// `dw`x`dh`, centred: `(x, y, width, height)`, all even.
fn fit_rect(sw: usize, sh: usize, dw: usize, dh: usize) -> (usize, usize, usize, usize) {
    let even = |num: usize, den: usize, max: usize| (((num + den) / (2 * den)) * 2).clamp(2, max);
    let (w, h) =
        if sw * dh >= sh * dw { (dw, even(sh * dw, sw, dh)) } else { (even(sw * dh, sh, dw), dh) };
    ((dw - w) / 4 * 2, (dh - h) / 4 * 2, w, h)
}

/// Scales a packed `sw`x`sh` I420 frame into a packed `dw`x`dh` one, keeping
/// the aspect ratio, with black (limited range) bars. All dims must be even.
pub fn fit_i420(src: &[u8], sw: usize, sh: usize, dst: &mut Vec<u8>, dw: usize, dh: usize) {
    let (x, y, w, h) = fit_rect(sw, sh, dw, dh);
    let (s_luma, d_luma) = (sw * sh, dw * dh);
    let (s_chroma, d_chroma) = (s_luma / 4, d_luma / 4);
    dst.clear();
    dst.resize(d_luma, 16);
    dst.resize(d_luma + 2 * d_chroma, 128);
    scale_plane(&src[..s_luma], sw, sh, &mut dst[y * dw + x..], dw, w, h);
    for plane in 0..2 {
        let from = &src[s_luma + plane * s_chroma..][..s_chroma];
        let to = &mut dst[d_luma + plane * d_chroma + y / 2 * (dw / 2) + x / 2..];
        scale_plane(from, sw / 2, sh / 2, to, dw / 2, w / 2, h / 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 3x2 plane, stride 4 (one byte of padding per row).
    const SRC: [u8; 8] = [1, 2, 3, 0, 4, 5, 6, 0];

    fn run(rot: u32, mirror: bool) -> Vec<u8> {
        let (ow, oh) = rotated_dims(3, 2, rot);
        let mut d = vec![0; ow * oh];
        plane(&SRC, 4, 3, 2, rot, mirror, &mut d);
        d
    }

    #[test]
    fn rotations() {
        // 1 2 3
        // 4 5 6
        assert_eq!(run(0, false), [1, 2, 3, 4, 5, 6]);
        assert_eq!(run(180, false), [6, 5, 4, 3, 2, 1]);
        assert_eq!(run(90, false), [4, 1, 5, 2, 6, 3]); // CW
        assert_eq!(run(270, false), [3, 6, 2, 5, 1, 4]);
    }

    #[test]
    fn mirrors() {
        assert_eq!(run(0, true), [3, 2, 1, 6, 5, 4]);
        assert_eq!(run(180, true), [4, 5, 6, 1, 2, 3]);
        assert_eq!(run(90, true), [1, 4, 2, 5, 3, 6]);
        assert_eq!(run(270, true), [6, 3, 5, 2, 4, 1]);
    }

    /// Packed I420 frame with every Y sample `y` and U/V samples `u`, `v`.
    fn flat(w: usize, h: usize, y: u8, u: u8, v: u8) -> Vec<u8> {
        let mut f = vec![y; w * h];
        f.resize(w * h * 5 / 4, u);
        f.resize(w * h * 3 / 2, v);
        f
    }

    #[test]
    fn fit_same_size_is_identity() {
        let src: Vec<u8> = (0..16 * 8 * 3 / 2).map(|i| (i * 7 % 251) as u8).collect();
        let mut dst = Vec::new();
        fit_i420(&src, 16, 8, &mut dst, 16, 8);
        assert_eq!(dst, src);
    }

    #[test]
    fn fit_portrait_into_landscape_pillarboxes() {
        assert_eq!(fit_rect(1080, 1920, 1920, 1080), (656, 0, 608, 1080));
        let mut dst = Vec::new();
        fit_i420(&flat(1080, 1920, 200, 90, 240), 1080, 1920, &mut dst, 1920, 1080);
        assert_eq!(dst.len(), 1920 * 1080 * 3 / 2);
        for row in [0, 540, 1079] {
            let line = &dst[row * 1920..][..1920];
            assert!(line[..656].iter().chain(&line[1264..]).all(|&p| p == 16));
            assert!(line[656..1264].iter().all(|&p| p == 200));
        }
        for (plane, value) in [(0, 90), (1, 240)] {
            let line = &dst[1920 * 1080 + plane * 960 * 540 + 270 * 960..][..960];
            assert!(line[..328].iter().chain(&line[632..]).all(|&p| p == 128));
            assert!(line[328..632].iter().all(|&p| p == value));
        }
    }

    #[test]
    fn fit_landscape_into_portrait_letterboxes() {
        assert_eq!(fit_rect(1920, 1080, 1080, 1920), (0, 656, 1080, 608));
        let mut dst = Vec::new();
        fit_i420(&flat(64, 32, 200, 90, 240), 64, 32, &mut dst, 32, 64);
        assert_eq!(dst.len(), 32 * 64 * 3 / 2);
        assert_eq!((dst[0], dst[32 * 32], dst[32 * 64 - 1]), (16, 200, 16));
    }

    #[test]
    fn fit_interpolates() {
        // Halving averages each 2x2 block.
        let mut src = flat(4, 4, 0, 128, 128);
        src[..16].copy_from_slice(&[0, 100, 8, 8, 100, 200, 8, 8, 50, 50, 1, 3, 50, 50, 5, 7]);
        let mut dst = Vec::new();
        fit_i420(&src, 4, 4, &mut dst, 2, 2);
        assert_eq!(dst, [100, 8, 50, 4, 128, 128]);
    }
}
