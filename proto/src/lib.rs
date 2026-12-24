//! Wire protocol between the phone (server) and the Linux client.
//!
//! The phone listens on TCP [`PORT`] (not DroidCam's 4747, so both apps can
//! be installed side by side). Over USB the client reaches it through
//! `adb forward`; over Wi-Fi it connects to the phone's IP, which it learns
//! from the UDP beacon the phone broadcasts to [`BEACON_PORT`].
//!
//! The phone's own settings (picked in its UI) are the source of truth. A
//! `stream` request may override any of them; omitted keys keep the phone's
//! value. Handshake is one text line each way, then binary frames:
//!
//! ```text
//! client -> phone   PCAM2 stream [camera=back|front|external|<id>] [aspect=1:1|4:3|16:9|16:10]
//!                                [res=480|720|1080|1440] [fps=30] [bitrate=8000000]
//!                                [orientation=auto|portrait|landscape] [mirror=0|1]
//!                   PCAM2 list
//! phone  -> client  OK width=1920 height=1080 fps=30 camera=0 facing=back
//!                   ERR <message>    (transient: busy, app not in front, ...; retry)
//!                   FAIL <message>   (the request itself can't work: bad camera, size, fps)
//! frames            [u32 BE len][i64 BE pts_us][u8 flags][len bytes of Annex-B H.264]
//! ```
//!
//! The picture arrives already rotated, cropped and mirrored as shown on the
//! phone. Its size can change mid-stream (rotation, or settings changed on
//! the phone): a [`FLAG_CONFIG`] frame with the new SPS/PPS precedes the
//! first frame at the new size, and the `OK` line only gives the initial one.
//!
//! `list` replies with free-form text lines and closes the connection.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::str::FromStr;

pub const PORT: u16 = 4757;
pub const BEACON_PORT: u16 = 4758;
pub const MAGIC: &str = "PCAM2";

/// Frame carries SPS/PPS only.
pub const FLAG_CONFIG: u8 = 1 << 0;
/// Frame is an IDR picture.
pub const FLAG_KEY: u8 = 1 << 1;

/// Larger than any sane 4K access unit; protects the client from garbage lengths.
pub const MAX_FRAME: u32 = 16 << 20;

/// `key=value` pairs after the first `skip` words of a line.
pub fn kv(line: &str, skip: usize) -> HashMap<&str, &str> {
    line.split_whitespace()
        .skip(skip)
        .filter_map(|w| w.split_once('='))
        .collect()
}

fn get<T: FromStr>(m: &HashMap<&str, &str>, k: &str) -> Result<T, String> {
    m.get(k)
        .ok_or_else(|| format!("missing {k}"))?
        .parse()
        .map_err(|_| format!("bad {k}"))
}

fn opt<T: FromStr>(m: &HashMap<&str, &str>, k: &str) -> Result<Option<T>, String> {
    m.get(k)
        .map(|v| v.parse().map_err(|_| format!("bad {k}={v}")))
        .transpose()
}

/// Output aspect ratio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum Aspect {
    R1x1,
    R4x3,
    #[default]
    R16x9,
    R16x10,
}

impl Aspect {
    pub const ALL: [Aspect; 4] = [Aspect::R1x1, Aspect::R4x3, Aspect::R16x9, Aspect::R16x10];

    /// `(long, short)` sides of the ratio.
    pub fn ratio(self) -> (u32, u32) {
        match self {
            Aspect::R1x1 => (1, 1),
            Aspect::R4x3 => (4, 3),
            Aspect::R16x9 => (16, 9),
            Aspect::R16x10 => (16, 10),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Aspect::R1x1 => "1:1",
            Aspect::R4x3 => "4:3",
            Aspect::R16x9 => "16:9",
            Aspect::R16x10 => "16:10",
        }
    }
}

impl fmt::Display for Aspect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl FromStr for Aspect {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Aspect::ALL
            .into_iter()
            .find(|a| a.label() == s)
            .ok_or_else(|| format!("aspect must be one of 1:1, 4:3, 16:9, 16:10 (got {s:?})"))
    }
}

/// Supported output heights (short side), e.g. 1080 = 1920x1080 at 16:9.
pub const RESOLUTIONS: [u32; 4] = [480, 720, 1080, 1440];

/// Landscape `(width, height)` for `aspect` with `short` as the short side.
/// The long side is rounded to a multiple of 16 (848x480 rather than
/// 853x480) because some encoders want macroblock-aligned widths.
pub fn frame_size(aspect: Aspect, short: u32) -> (u32, u32) {
    let (n, d) = aspect.ratio();
    if n == d {
        return (short, short);
    }
    let long = ((short * n) as f64 / d as f64 / 16.0).round() as u32 * 16;
    (long, short)
}

/// How the phone orients the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum Orientation {
    /// Follows the phone's rotation (portrait or landscape, either way up).
    Auto,
    /// Portrait, either way up.
    Portrait,
    /// Landscape, either way up.
    #[default]
    Landscape,
}

impl Orientation {
    pub const ALL: [Orientation; 3] = [Orientation::Auto, Orientation::Portrait, Orientation::Landscape];

    pub fn label(self) -> &'static str {
        match self {
            Orientation::Auto => "auto",
            Orientation::Portrait => "portrait",
            Orientation::Landscape => "landscape",
        }
    }
}

impl fmt::Display for Orientation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl FromStr for Orientation {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Orientation::ALL
            .into_iter()
            .find(|o| o.label() == s)
            .ok_or_else(|| format!("orientation must be auto, portrait or landscape (got {s:?})"))
    }
}

/// `0`/`1` on the wire; also accepts `false`/`true`.
fn parse_bool(s: &str) -> Result<bool, ()> {
    match s {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => Err(()),
    }
}

/// Overrides for the phone's settings; `None` keeps the phone's value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamRequest {
    /// `back`, `front`, `external`, or a camera id from `list`.
    pub camera: Option<String>,
    pub aspect: Option<Aspect>,
    /// Short side, one of [`RESOLUTIONS`].
    pub res: Option<u32>,
    pub fps: Option<u32>,
    /// bit/s
    pub bitrate: Option<u32>,
    pub orientation: Option<Orientation>,
    pub mirror: Option<bool>,
}

impl StreamRequest {
    pub fn to_line(&self) -> String {
        let mut s = format!("{MAGIC} stream");
        let mut add = |k: &str, v: Option<String>| {
            if let Some(v) = v {
                s.push_str(&format!(" {k}={v}"));
            }
        };
        add("camera", self.camera.clone());
        add("aspect", self.aspect.map(|a| a.to_string()));
        add("res", self.res.map(|v| v.to_string()));
        add("fps", self.fps.map(|v| v.to_string()));
        add("bitrate", self.bitrate.map(|v| v.to_string()));
        add("orientation", self.orientation.map(|o| o.to_string()));
        add("mirror", self.mirror.map(|m| u8::from(m).to_string()));
        s.push('\n');
        s
    }

    /// Parses everything after `PCAM2 stream`. Unknown keys are ignored.
    pub fn parse(line: &str) -> Result<Self, String> {
        let m = kv(line, 2);
        let mirror = match m.get("mirror") {
            Some(v) => Some(parse_bool(v).map_err(|_| format!("bad mirror={v}"))?),
            None => None,
        };
        let res: Option<u32> = opt(&m, "res")?;
        if let Some(r) = res
            && !RESOLUTIONS.contains(&r)
        {
            return Err(format!("res must be one of {RESOLUTIONS:?} (got {r})"));
        }
        Ok(Self {
            camera: m.get("camera").map(|s| s.to_string()),
            aspect: opt(&m, "aspect")?,
            res,
            fps: opt(&m, "fps")?,
            bitrate: opt(&m, "bitrate")?,
            orientation: opt(&m, "orientation")?,
            mirror,
        })
    }
}

/// The stream as initially configured; the size may change later (see the
/// module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamAccept {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub camera: String,
    pub facing: String,
}

/// Why the phone refused a stream request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reject {
    /// Worth retrying later.
    Retry(String),
    /// Retrying the same request cannot succeed.
    Fatal(String),
}

impl fmt::Display for Reject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reject::Retry(m) | Reject::Fatal(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Reject {}

impl StreamAccept {
    pub fn to_line(&self) -> String {
        format!(
            "OK width={} height={} fps={} camera={} facing={}\n",
            self.width, self.height, self.fps, self.camera, self.facing
        )
    }

    pub fn parse(line: &str) -> Result<Self, Reject> {
        if let Some(msg) = line.strip_prefix("ERR ") {
            return Err(Reject::Retry(msg.trim().to_owned()));
        }
        if let Some(msg) = line.strip_prefix("FAIL ") {
            return Err(Reject::Fatal(msg.trim().to_owned()));
        }
        let bad = |e: String| Reject::Fatal(format!("bad reply ({e}): {}", line.trim()));
        if !line.starts_with("OK ") {
            return Err(bad("not a CamBridge server?".into()));
        }
        let m = kv(line, 1);
        Ok(Self {
            width: get(&m, "width").map_err(bad)?,
            height: get(&m, "height").map_err(bad)?,
            fps: get(&m, "fps").map_err(bad)?,
            camera: get(&m, "camera").map_err(bad)?,
            facing: get(&m, "facing").map_err(bad)?,
        })
    }
}

pub struct FrameHeader {
    pub len: u32,
    pub pts_us: i64,
    pub flags: u8,
}

pub const HEADER_LEN: usize = 13;

pub fn encode_header(len: u32, pts_us: i64, flags: u8) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    h[0..4].copy_from_slice(&len.to_be_bytes());
    h[4..12].copy_from_slice(&pts_us.to_be_bytes());
    h[12] = flags;
    h
}

pub fn write_frame(w: &mut impl Write, buf: &mut Vec<u8>, payload: &[u8], pts_us: i64, flags: u8) -> io::Result<()> {
    // One write per frame: with TCP_NODELAY, separate header/payload writes
    // would cost an extra packet each.
    buf.clear();
    buf.extend_from_slice(&encode_header(payload.len() as u32, pts_us, flags));
    buf.extend_from_slice(payload);
    w.write_all(buf)
}

/// Reads one frame into `buf` (resized to the payload length).
pub fn read_frame(r: &mut impl Read, buf: &mut Vec<u8>) -> io::Result<FrameHeader> {
    let mut h = [0u8; HEADER_LEN];
    r.read_exact(&mut h)?;
    let len = u32::from_be_bytes(h[0..4].try_into().unwrap());
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("frame too large: {len}")));
    }
    buf.resize(len as usize, 0);
    r.read_exact(buf)?;
    Ok(FrameHeader {
        len,
        pts_us: i64::from_be_bytes(h[4..12].try_into().unwrap()),
        flags: h[12],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_roundtrip() {
        let r = StreamRequest {
            camera: Some("front".into()),
            aspect: Some(Aspect::R16x10),
            res: Some(720),
            fps: Some(30),
            bitrate: Some(8_000_000),
            orientation: Some(Orientation::Portrait),
            mirror: Some(true),
        };
        assert_eq!(StreamRequest::parse(&r.to_line()).unwrap(), r);
        let empty = StreamRequest::default();
        assert_eq!(empty.to_line(), "PCAM2 stream\n");
        assert_eq!(StreamRequest::parse(&empty.to_line()).unwrap(), empty);
        assert!(StreamRequest::parse("PCAM2 stream res=1000").is_err());
        assert!(StreamRequest::parse("PCAM2 stream aspect=2:1").is_err());
        assert!(StreamRequest::parse("PCAM2 stream mirror=yes").is_err());
    }

    #[test]
    fn accept_roundtrip_and_err() {
        let a = StreamAccept { width: 720, height: 1280, fps: 30, camera: "1".into(), facing: "front".into() };
        assert_eq!(StreamAccept::parse(&a.to_line()).unwrap(), a);
        assert_eq!(StreamAccept::parse("ERR busy\n").unwrap_err(), Reject::Retry("busy".into()));
        assert_eq!(StreamAccept::parse("FAIL no 1x1\n").unwrap_err(), Reject::Fatal("no 1x1".into()));
        assert!(matches!(StreamAccept::parse("garbage\n"), Err(Reject::Fatal(_))));
    }

    #[test]
    fn frame_sizes() {
        use Aspect::*;
        let s = |a, r| frame_size(a, r);
        assert_eq!(s(R16x9, 1080), (1920, 1080));
        assert_eq!(s(R16x9, 720), (1280, 720));
        assert_eq!(s(R16x9, 480), (848, 480));
        assert_eq!(s(R16x9, 1440), (2560, 1440));
        assert_eq!(s(R4x3, 1080), (1440, 1080));
        assert_eq!(s(R16x10, 1080), (1728, 1080));
        assert_eq!(s(R1x1, 1080), (1080, 1080));
        for a in Aspect::ALL {
            assert_eq!(a.label().parse::<Aspect>().unwrap(), a);
            for r in RESOLUTIONS {
                let (w, h) = s(a, r);
                assert!(w >= h && w % 2 == 0 && h % 2 == 0);
            }
        }
    }

    #[test]
    fn frame_roundtrip() {
        let mut wire = Vec::new();
        let mut scratch = Vec::new();
        write_frame(&mut wire, &mut scratch, b"\0\0\0\x01abc", -5, FLAG_KEY).unwrap();
        let mut out = Vec::new();
        let h = read_frame(&mut wire.as_slice(), &mut out).unwrap();
        assert_eq!((h.len, h.pts_us, h.flags), (7, -5, FLAG_KEY));
        assert_eq!(out, b"\0\0\0\x01abc");
    }
}
