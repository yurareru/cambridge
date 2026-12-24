mod net;
mod v4l2;
mod yuv;

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use cambridge_proto::{
    Aspect, FLAG_CONFIG, MAGIC, Orientation, PORT, RESOLUTIONS, Reject, StreamAccept, StreamRequest, read_frame,
};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::thread::sleep;
use std::time::{Duration, Instant};

/// Use an Android phone running the CamBridge app as a webcam (v4l2loopback).
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Connect over Wi-Fi to this phone (IP or IP:PORT). Default: USB via adb
    /// when a device is attached, otherwise auto-discover on the LAN.
    #[arg(long, conflicts_with = "usb")]
    ip: Option<String>,
    /// Force USB (adb port forward).
    #[arg(long)]
    usb: bool,
    /// Force Wi-Fi auto-discovery even if the phone is on adb (e.g. only
    /// plugged in to charge).
    #[arg(long, conflicts_with_all = ["usb", "ip"])]
    wifi: bool,
    /// adb serial, when several devices are attached.
    #[arg(long)]
    serial: Option<String>,
    /// v4l2loopback device to feed.
    #[arg(short, long, default_value = "/dev/video10")]
    device: PathBuf,
    /// Aspect ratio: 1:1, 4:3, 16:9 or 16:10 [default: the phone's setting].
    #[arg(long)]
    aspect: Option<Aspect>,
    /// Short side of the picture: 480, 720, 1080 or 1440 [default: the phone's
    /// setting].
    #[arg(long, value_parser = parse_res)]
    res: Option<u32>,
    /// Frame rate [default: the phone's setting].
    #[arg(long)]
    fps: Option<u32>,
    /// H.264 bitrate in Mbit/s [default: the phone's setting].
    #[arg(short, long)]
    bitrate: Option<f32>,
    /// back, front, external, or a camera id from --list [default: the phone's
    /// setting].
    #[arg(short, long)]
    camera: Option<String>,
    /// auto, portrait or landscape [default: the phone's setting].
    #[arg(long)]
    orientation: Option<Orientation>,
    /// Extra clockwise rotation on the PC (0/90/180/270), on top of what the
    /// phone sends.
    #[arg(short, long, default_value_t = 0, value_parser = parse_rot)]
    rotate: u32,
    /// Extra horizontal mirror on the PC, on top of what the phone sends.
    #[arg(short, long)]
    mirror: bool,
    /// List the phone's cameras and their sizes, then exit.
    #[arg(long)]
    list: bool,
}

fn parse_res(s: &str) -> Result<u32, String> {
    s.parse()
        .ok()
        .filter(|r| RESOLUTIONS.contains(r))
        .ok_or_else(|| format!("resolution must be one of {RESOLUTIONS:?}"))
}

fn parse_rot(s: &str) -> Result<u32, String> {
    match s.parse() {
        Ok(r @ (0 | 90 | 180 | 270)) => Ok(r),
        _ => Err("rotation must be 0, 90, 180 or 270".into()),
    }
}

enum Target {
    Usb,
    Addr(SocketAddr),
    Discover,
}

/// Errors that reconnecting cannot fix.
#[derive(Debug)]
struct Fatal(anyhow::Error);
impl std::fmt::Display for Fatal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}
impl std::error::Error for Fatal {}

fn connect(target: &Target, serial: Option<&str>) -> Result<TcpStream> {
    let addr = match target {
        Target::Usb => net::adb_forward(serial)?,
        Target::Addr(a) => *a,
        Target::Discover => {
            eprintln!("looking for a phone on the LAN...");
            let (addr, name) = net::discover(Duration::from_secs(5))?;
            eprintln!("found {name} at {}", addr.ip());
            addr
        }
    };
    let s = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).with_context(|| format!("connect {addr}"))?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    Ok(s)
}

fn closed_hint(target: &Target) -> anyhow::Error {
    match target {
        Target::Usb => anyhow!("phone closed the connection (is CamBridge open and the screen on?)"),
        _ => anyhow!("phone closed the connection"),
    }
}

fn list(target: &Target, serial: Option<&str>) -> Result<()> {
    let mut s = connect(target, serial)?;
    s.write_all(format!("{MAGIC} list\n").as_bytes())?;
    let mut text = String::new();
    s.read_to_string(&mut text)?;
    if text.is_empty() {
        return Err(closed_hint(target));
    }
    print!("{text}");
    Ok(())
}

/// The first SPS NAL unit (header byte first) in an Annex-B buffer.
fn sps(buf: &[u8]) -> Option<&[u8]> {
    let start = buf.windows(4).position(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == 7)? + 3;
    let nal = &buf[start..];
    let end = nal.windows(3).position(|w| w == [0, 0, 1]).unwrap_or(nal.len());
    // A 4-byte start code leaves its leading zero on this NAL.
    let end = nal[..end].iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    Some(&nal[..end])
}

/// `applied`: the phone has accepted the command-line overrides once. They
/// are sent only until then, so changes made on the phone afterwards survive
/// reconnects.
fn session(args: &Args, target: &Target, lb: &mut v4l2::Loopback, applied: &mut bool) -> Result<()> {
    let serial = args.serial.as_deref();
    let stream = connect(target, serial)?;
    let req = if *applied {
        StreamRequest::default()
    } else {
        StreamRequest {
            camera: args.camera.clone(),
            aspect: args.aspect,
            res: args.res,
            fps: args.fps,
            bitrate: args.bitrate.map(|mbit| (mbit * 1e6) as u32),
            orientation: args.orientation,
            mirror: None,
        }
    };
    (&stream).write_all(req.to_line().as_bytes())?;

    let mut r = BufReader::with_capacity(1 << 20, stream);
    let mut line = String::new();
    r.read_line(&mut line).context("read handshake")?;
    if line.is_empty() {
        return Err(closed_hint(target));
    }
    let acc = match StreamAccept::parse(&line) {
        Ok(a) => a,
        Err(r @ Reject::Fatal(_)) => return Err(Fatal(anyhow!("phone: {r}")).into()),
        Err(r) => return Err(anyhow::Error::new(r).context("phone")),
    };
    *applied = true;
    let rot = args.rotate;
    eprintln!(
        "streaming {}x{} @ {} fps, camera {} ({}){}{}",
        acc.width,
        acc.height,
        acc.fps,
        acc.camera,
        acc.facing,
        if rot != 0 { format!(", rotating {rot}°") } else { String::new() },
        if args.mirror { ", mirroring" } else { "" }
    );

    let mut dec = Decoder::new().context("init H.264 decoder")?;
    let (mut payload, mut packed) = (Vec::new(), Vec::new());
    let (mut frames, mut bytes, mut errors, mut t0) = (0u32, 0u64, 0u32, Instant::now());
    // Parameter sets and picture size of the running stream; both change when
    // the phone is rotated or its settings are.
    let (mut last_sps, mut size) = (Vec::new(), None);
    let mut profile_logged = false;
    loop {
        let hdr = match read_frame(&mut r, &mut payload) {
            Ok(h) => h,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err(closed_hint(target)),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                bail!("no video for 5s (app paused or screen off?)")
            }
            Err(e) => return Err(e).context("read frame"),
        };
        bytes += hdr.len as u64;
        if hdr.flags & FLAG_CONFIG != 0
            && let Some(sps) = sps(&payload)
            && sps != last_sps
        {
            // openh264 may not survive an in-band resolution change.
            if !last_sps.is_empty() {
                dec = Decoder::new().context("init H.264 decoder")?;
            }
            last_sps = sps.to_vec();
            if !std::mem::replace(&mut profile_logged, true) {
                match sps.get(1) {
                    Some(p @ 66) => eprintln!("H.264 profile_idc {p} (Baseline)"),
                    Some(p) => eprintln!("H.264 profile_idc {p} (encoder ignored the Baseline request; decoding may fail)"),
                    None => {}
                }
            }
        }
        match dec.decode(&payload) {
            Ok(Some(yuv)) => {
                let (w, h) = yuv.dimensions();
                if size.replace((w, h)).is_some_and(|old| old != (w, h)) {
                    eprintln!("phone switched to {w}x{h}");
                }
                let (sy, su, sv) = yuv.strides();
                let (ow, oh) =
                    yuv::pack_i420([(yuv.y(), sy), (yuv.u(), su), (yuv.v(), sv)], w, h, rot, args.mirror, &mut packed);
                lb.write_frame(ow as u32, oh as u32, &packed).map_err(Fatal)?;
                frames += 1;
            }
            Ok(None) => {}
            Err(e) => {
                errors += 1;
                if errors == 1 {
                    eprintln!("decode error (waiting for next keyframe): {e}");
                }
            }
        }
        let dt = t0.elapsed();
        if dt >= Duration::from_secs(5) {
            let s = dt.as_secs_f64();
            eprintln!(
                "{:.1} fps, {:.1} Mbit/s{}",
                frames as f64 / s,
                bytes as f64 * 8.0 / s / 1e6,
                if errors > 0 { format!(", {errors} decode errors") } else { String::new() }
            );
            (frames, bytes, errors, t0) = (0, 0, 0, Instant::now());
        }
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let serial = args.serial.as_deref();
    let target = if let Some(ip) = &args.ip {
        let with_port = if ip.contains(':') { ip.clone() } else { format!("{ip}:{PORT}") };
        let addr = with_port.to_socket_addrs()?.next().ok_or_else(|| anyhow!("cannot resolve {ip}"))?;
        Target::Addr(addr)
    } else if !args.wifi && (args.usb || net::adb_device_present(serial)) {
        net::adb_start_app(serial);
        Target::Usb
    } else {
        Target::Discover
    };

    if args.list {
        return list(&target, serial);
    }

    let mut lb = v4l2::Loopback::open(&args.device)?;
    eprintln!("feeding {} ({})", args.device.display(), lb.card);
    let mut applied = false;
    loop {
        let mut relaunch = true;
        if let Err(e) = session(&args, &target, &mut lb, &mut applied) {
            if e.is::<Fatal>() {
                return Err(e);
            }
            // Bring the app to the front only when it isn't there; `am start`
            // on the singleTask activity would also dismiss an open
            // permission dialog.
            if let Some(Reject::Retry(msg)) = e.downcast_ref::<Reject>() {
                relaunch = msg.contains("foreground");
            }
            eprintln!("{e:#}");
        }
        sleep(Duration::from_secs(1));
        if relaunch && matches!(target, Target::Usb) {
            net::adb_start_app(serial);
        }
        eprintln!("reconnecting...");
    }
}
