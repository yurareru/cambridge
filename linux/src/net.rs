//! Reaching the phone: adb port forwarding (USB) or UDP beacon discovery (Wi-Fi).

use anyhow::{Context, Result, bail};
use cambridge_proto::{BEACON_PORT, MAGIC, PORT};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::process::Command;
use std::time::{Duration, Instant};

pub const APP_COMPONENT: &str = "dev.yurareru.cambridge/android.app.NativeActivity";

fn adb(serial: Option<&str>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("adb");
    if let Some(s) = serial {
        cmd.args(["-s", s]);
    }
    let out = cmd.args(args).output().context("run adb (is android-tools installed?)")?;
    if !out.status.success() {
        bail!("adb {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn adb_device_present(serial: Option<&str>) -> bool {
    adb(serial, &["get-state"]).is_ok_and(|s| s.trim() == "device")
}

pub fn adb_forward(serial: Option<&str>) -> Result<SocketAddr> {
    let spec = format!("tcp:{PORT}");
    adb(serial, &["forward", &spec, &spec])?;
    Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), PORT))
}

/// Brings the app to the foreground; the camera only works while it is.
pub fn adb_start_app(serial: Option<&str>) {
    let _ = adb(serial, &["shell", "am", "start", "-n", APP_COMPONENT]);
}

/// Waits for a phone's beacon: `PCAM2 beacon port=4757 name=<model>`.
pub fn discover(timeout: Duration) -> Result<(SocketAddr, String)> {
    let sock = UdpSocket::bind(("0.0.0.0", BEACON_PORT)).with_context(|| format!("bind UDP {BEACON_PORT}"))?;
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 512];
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        sock.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
        let Ok((n, from)) = sock.recv_from(&mut buf) else { break };
        let msg = String::from_utf8_lossy(&buf[..n]);
        let Some(rest) = msg.strip_prefix(MAGIC).and_then(|r| r.trim_start().strip_prefix("beacon")) else {
            continue;
        };
        let port = cambridge_proto::kv(rest, 0).get("port").and_then(|p| p.parse().ok()).unwrap_or(PORT);
        let name = rest.split_once("name=").map_or("phone", |(_, n)| n.trim()).to_owned();
        return Ok((SocketAddr::new(from.ip(), port), name));
    }
    bail!(
        "no phone found on the LAN within {}s (app open? same network? UDP {BEACON_PORT} allowed?)",
        timeout.as_secs()
    )
}
