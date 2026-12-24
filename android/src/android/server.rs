//! TCP server and LAN discovery beacon (process-wide threads).
//!
//! The activity's main thread owns the camera, GL and the encoder; a client
//! thread here only talks to the socket. They meet in [`Link`]: the client
//! posts its request, the main thread answers it, starts the encoder and
//! queues encoded frames, and the client thread writes them out.

use super::camera::Manager;
use anyhow::{Result, bail};
use cambridge_proto::{
    BEACON_PORT, FLAG_CONFIG, FLAG_KEY, MAGIC, PORT, Reject, StreamAccept, StreamRequest, write_frame,
};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub struct Packet {
    pub data: Vec<u8>,
    pub pts: i64,
    pub flags: u8,
}

/// One PC's stream. Created by its client thread, removed by it on exit.
pub struct Client {
    pub id: u64,
    pub peer: String,
    /// Posted by the client thread; taken by the main thread.
    pub request: Option<StreamRequest>,
    /// The main thread's answer to `request`.
    pub reply: Option<Result<StreamAccept, Reject>>,
    /// Activity instance serving this client (0 until answered).
    pub owner: u64,
    pub packets: VecDeque<Packet>,
    pub queued_bytes: usize,
    /// Set by the main thread when it can no longer feed the stream; the
    /// client thread closes the connection with this reason.
    pub ended: Option<String>,
    /// Set by the client thread (backlog recovery); the main thread asks
    /// the encoder for an IDR frame and clears it.
    pub want_keyframe: bool,
    /// Frames lost before reaching the socket (queue overflow); the client
    /// thread drops until the next keyframe.
    pub overflow: bool,
    pub sent_bytes: u64,
}

#[derive(Default)]
pub struct Link {
    state: Mutex<LinkState>,
    cv: Condvar,
}

#[derive(Default)]
pub struct LinkState {
    next_id: u64,
    pub client: Option<Client>,
}

impl Link {
    pub fn lock(&self) -> MutexGuard<'_, LinkState> {
        self.state.lock().unwrap()
    }

    pub fn notify(&self) {
        self.cv.notify_all();
    }
}

/// In-process queue cap; beyond it the main thread drops frames instead of
/// growing memory while the socket is stuck.
pub const MAX_QUEUED: usize = 8 << 20;

/// State shared between activity instances and the server threads; lives for
/// the whole process.
#[derive(Default)]
pub struct Shared {
    pub link: Link,
    /// Bumped per activity instance; the newest one serves clients.
    pub instances: AtomicU64,
    /// The instance currently able to answer (0 = none running).
    pub active_instance: AtomicU64,
    /// A window is up (beacon only advertises then).
    pub foreground: AtomicBool,
    waker: Mutex<Option<android_activity::AndroidAppWaker>>,
}

impl Shared {
    pub fn set_waker(&self, w: Option<android_activity::AndroidAppWaker>) {
        *self.waker.lock().unwrap() = w;
    }

    pub fn wake_main(&self) {
        if let Some(w) = self.waker.lock().unwrap().as_ref() {
            w.wake();
        }
    }
}

/// A request that cannot succeed as asked; the client gets `FAIL` and stops.
#[derive(Debug)]
struct BadRequest(String);

impl std::fmt::Display for BadRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadRequest {}

pub fn serve(shared: &'static Shared) {
    // Another app may hold the port for a while; keep trying instead of
    // silently never serving.
    let listener = loop {
        match TcpListener::bind(("0.0.0.0", PORT)) {
            Ok(l) => break l,
            Err(e) => {
                log::error!("cannot listen on {PORT}: {e}; retrying");
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    };
    log::info!("listening on :{PORT}");
    for conn in listener.incoming() {
        let Ok(conn) = conn else { continue };
        // A thread per client so a second one gets "busy" (or a `list`
        // answer) instead of queueing behind the active stream.
        std::thread::spawn(move || {
            let peer = conn.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default();
            log::info!("client {peer} connected");
            if let Err(e) = handle(conn, &peer, shared) {
                log::warn!("client {peer}: {e:#}");
            }
            log::info!("client {peer} done");
        });
    }
}

fn handle(mut conn: TcpStream, peer: &str, shared: &Shared) -> Result<()> {
    conn.set_nodelay(true)?;
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    // A stuck Wi-Fi client must not wedge this thread forever.
    conn.set_write_timeout(Some(Duration::from_secs(3)))?;
    let mut line = String::new();
    BufReader::new((&conn).take(1024)).read_line(&mut line)?;
    let mut words = line.split_whitespace();
    let mut replied = false;
    let result = match (words.next(), words.next()) {
        (Some(MAGIC), Some("list")) => return list(&mut conn),
        (Some(MAGIC), Some("stream")) => match StreamRequest::parse(&line) {
            Ok(req) => stream(&mut conn, peer, req, shared, &mut replied),
            Err(e) => Err(BadRequest(format!("bad request: {e}")).into()),
        },
        (Some(m), _) if m.starts_with("PCAM") => {
            Err(BadRequest(format!("protocol mismatch: phone speaks {MAGIC}, PC sent {m}; update both sides")).into())
        }
        _ => Err(BadRequest("not a CamBridge client".into()).into()),
    };
    if let Err(e) = &result
        && !replied
    {
        // After "OK" the client parses binary frames, so errors can only be
        // reported before it.
        let kind = if e.is::<BadRequest>() { "FAIL" } else { "ERR" };
        let _ = conn.write_all(format!("{kind} {e:#}\n").as_bytes());
    }
    result
}

fn list(conn: &mut TcpStream) -> Result<()> {
    let mgr = Manager::new()?;
    let mut out = String::new();
    for id in mgr.ids()? {
        match mgr.info(&id) {
            Ok(i) => {
                let caps = i.caps();
                let fps: Vec<_> = caps.fps.iter().map(|f| f.to_string()).collect();
                let _ = writeln!(
                    out,
                    "camera {}: {}, sensor {}°, hw level {}\n  fps: {}",
                    i.id,
                    i.facing,
                    i.orientation,
                    i.hw_level,
                    fps.join(" ")
                );
                for a in cambridge_proto::Aspect::ALL {
                    let res: Vec<_> = caps.resolutions(a, 30).iter().map(|r| format!("{r}p")).collect();
                    let _ = writeln!(out, "  {a:>5} @30: {}", if res.is_empty() { "-".into() } else { res.join(" ") });
                }
            }
            Err(e) => {
                let _ = writeln!(out, "camera {id}: {e:#}");
            }
        }
    }
    conn.write_all(out.as_bytes())?;
    Ok(())
}

/// Bytes not yet acknowledged by the client (kernel send queue).
fn send_queue(conn: &TcpStream) -> usize {
    let mut n: libc::c_int = 0;
    let r = unsafe { libc::ioctl(conn.as_raw_fd(), libc::TIOCOUTQ as _, &mut n) };
    if r < 0 { 0 } else { n.max(0) as usize }
}

/// True once the client has closed its end (we never expect data from it).
fn peer_closed(conn: &TcpStream) -> bool {
    let mut b = 0u8;
    let r = unsafe { libc::recv(conn.as_raw_fd(), (&raw mut b).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
    r == 0
}

/// Removes this thread's client from the link on any exit, which tells the
/// main thread to stop the encoder.
struct ClientGuard<'a>(&'a Shared, u64);

impl Drop for ClientGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.0.link.lock();
        if st.client.as_ref().is_some_and(|c| c.id == self.1) {
            st.client = None;
        }
        drop(st);
        self.0.wake_main();
    }
}

fn stream(conn: &mut TcpStream, peer: &str, req: StreamRequest, shared: &Shared, replied: &mut bool) -> Result<()> {
    if shared.active_instance.load(Ordering::Acquire) == 0 {
        bail!("CamBridge is not in the foreground; open it on the phone");
    }
    let id = {
        let mut st = shared.link.lock();
        if st.client.is_some() {
            bail!("phone is busy streaming to another client");
        }
        st.next_id += 1;
        let id = st.next_id;
        st.client = Some(Client {
            id,
            peer: peer.to_owned(),
            request: Some(req),
            reply: None,
            owner: 0,
            packets: VecDeque::new(),
            queued_bytes: 0,
            ended: None,
            want_keyframe: false,
            overflow: false,
            sent_bytes: 0,
        });
        id
    };
    let _guard = ClientGuard(shared, id);
    shared.wake_main();

    // The PC waits 5 s for the reply line.
    let reply = {
        let st = shared.link.lock();
        let (mut st, _) = shared
            .link
            .cv
            .wait_timeout_while(st, Duration::from_secs(4), |s| s.client.as_ref().is_some_and(|c| c.reply.is_none()))
            .unwrap();
        st.client.as_mut().and_then(|c| c.reply.take())
    };
    let accept = match reply {
        Some(Ok(a)) => a,
        Some(Err(Reject::Fatal(m))) => return Err(BadRequest(m).into()),
        Some(Err(Reject::Retry(m))) => bail!(m),
        None => bail!("phone did not start the camera in time; try again"),
    };
    *replied = true;
    conn.write_all(accept.to_line().as_bytes())?;
    log::info!("streaming {}x{} to {peer}", accept.width, accept.height);
    send_frames(conn, shared, id)
}

/// Writes queued frames until the client leaves or the main thread ends the
/// stream.
///
/// Latency guard (matters on Wi-Fi): a send backlog above `limit` (~150 ms of
/// video) for over 0.5 s, or 4x above it at once, means the link is slower
/// than the bitrate. Frames are then dropped until the backlog drains and a
/// fresh keyframe (requested right away) arrives. Short stalls drain by
/// themselves and are left alone.
fn send_frames(conn: &mut TcpStream, shared: &Shared, id: u64) -> Result<()> {
    let mut over_since: Option<Instant> = None;
    let mut dropping = false;
    let mut dropped = 0u64;
    let mut last_sync_request: Option<Instant> = None;
    let mut buf = Vec::with_capacity(1 << 20);
    let mut batch = VecDeque::new();
    loop {
        let overflow = {
            let st = shared.link.lock();
            let (mut st, _) = shared
                .link
                .cv
                .wait_timeout_while(st, Duration::from_millis(100), |s| {
                    s.client.as_ref().is_some_and(|c| c.id == id && c.packets.is_empty() && c.ended.is_none())
                })
                .unwrap();
            let Some(c) = st.client.as_mut().filter(|c| c.id == id) else { bail!("stream removed") };
            if let Some(why) = c.ended.take() {
                bail!(why);
            }
            std::mem::swap(&mut batch, &mut c.packets);
            c.queued_bytes = 0;
            std::mem::take(&mut c.overflow)
        };
        if peer_closed(conn) {
            bail!("client disconnected");
        }
        if overflow && !dropping {
            dropping = true;
            last_sync_request = None;
            log::warn!("frame queue overflowed; dropping until next keyframe");
        }
        let limit = (BITRATE.load(Ordering::Relaxed) as usize / 8 * 15 / 100).max(96 << 10);
        let mut pending: usize = batch.iter().map(|p| p.data.len()).sum();
        let mut sent = 0u64;
        while let Some(p) = batch.pop_front() {
            pending -= p.data.len();
            let config = p.flags & FLAG_CONFIG != 0;
            let key = p.flags & FLAG_KEY != 0;
            if !config {
                let queued = send_queue(conn) + pending;
                if !dropping {
                    if queued > limit {
                        let since = *over_since.get_or_insert_with(Instant::now);
                        if queued > 4 * limit || since.elapsed() > Duration::from_millis(500) {
                            dropping = true;
                            over_since = None;
                            last_sync_request = None;
                            log::warn!("send backlog {} KiB; dropping until next keyframe", queued >> 10);
                        }
                    } else {
                        over_since = None;
                    }
                }
                if dropping {
                    if key && queued <= limit / 2 {
                        dropping = false;
                        log::info!("backlog drained; resumed after dropping {dropped} frames");
                        dropped = 0;
                    } else {
                        dropped += 1;
                        continue;
                    }
                }
            }
            write_frame(&mut *conn, &mut buf, &p.data, p.pts, p.flags)?;
            sent += p.data.len() as u64;
        }
        let want_key = dropping && last_sync_request.is_none_or(|t| t.elapsed() >= Duration::from_millis(500));
        if want_key {
            last_sync_request = Some(Instant::now());
        }
        if sent > 0 || want_key {
            let mut st = shared.link.lock();
            if let Some(c) = st.client.as_mut().filter(|c| c.id == id) {
                c.sent_bytes += sent;
                c.want_keyframe |= want_key;
            }
        }
    }
}

/// Current target bitrate (bit/s), published by the main thread for the
/// latency guard.
pub static BITRATE: AtomicU64 = AtomicU64::new(8_000_000);

fn model_name() -> String {
    let mut buf = [0u8; 92]; // PROP_VALUE_MAX
    let n = unsafe { libc::__system_property_get(c"ro.product.model".as_ptr(), buf.as_mut_ptr().cast()) };
    match String::from_utf8_lossy(&buf[..n.max(0) as usize]).trim() {
        "" => "Android".into(),
        s => s.into(),
    }
}

/// Broadcasts `PCAM2 beacon port=4757 name=<model>` every second while the
/// app is in the foreground, so the PC can find the phone on Wi-Fi.
pub fn beacon(shared: &'static Shared) {
    let msg = format!("{MAGIC} beacon port={PORT} name={}", model_name());
    let sock = match UdpSocket::bind(("0.0.0.0", 0)).and_then(|s| s.set_broadcast(true).map(|_| s)) {
        Ok(s) => s,
        Err(e) => {
            log::error!("beacon socket: {e}");
            return;
        }
    };
    loop {
        if shared.foreground.load(Ordering::Acquire) {
            // Sends fail harmlessly when there is no Wi-Fi (USB-only use).
            for (_, _, bcast) in interfaces() {
                if let Some(b) = bcast {
                    let _ = sock.send_to(msg.as_bytes(), (b, BEACON_PORT));
                }
            }
            let _ = sock.send_to(msg.as_bytes(), (Ipv4Addr::BROADCAST, BEACON_PORT));
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// `(name, address, directed broadcast)` of every up, non-loopback IPv4
/// interface. The directed broadcasts matter when a VPN (e.g. Tailscale with
/// an exit node) owns the default route: 255.255.255.255 follows that route
/// into the tunnel, while 192.168.x.255 still leaves via Wi-Fi.
pub fn interfaces() -> Vec<(String, Ipv4Addr, Option<Ipv4Addr>)> {
    let mut out = Vec::new();
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut p = ifap;
        while let Some(ifa) = p.as_ref() {
            p = ifa.ifa_next;
            let f = ifa.ifa_flags as libc::c_int;
            let is_v4 = |sa: *mut libc::sockaddr| !sa.is_null() && (*sa).sa_family as libc::c_int == libc::AF_INET;
            let v4 = |sa: *mut libc::sockaddr| {
                Ipv4Addr::from(u32::from_be((*(sa as *const libc::sockaddr_in)).sin_addr.s_addr))
            };
            if f & libc::IFF_UP == 0 || f & libc::IFF_LOOPBACK != 0 || !is_v4(ifa.ifa_addr) {
                continue;
            }
            let bcast = (f & libc::IFF_BROADCAST != 0 && is_v4(ifa.ifa_ifu)).then(|| v4(ifa.ifa_ifu));
            let name = std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned();
            out.push((name, v4(ifa.ifa_addr), bcast));
        }
        libc::freeifaddrs(ifap);
    }
    out
}

/// LAN addresses worth showing in the UI (Wi-Fi, Ethernet, hotspot).
pub fn lan_addresses() -> Vec<(String, String)> {
    interfaces()
        .into_iter()
        .filter(|(n, _, b)| b.is_some() && ["wlan", "eth", "ap", "swlan", "rndis", "usb"].iter().any(|p| n.starts_with(p)))
        .map(|(n, a, _)| (n, a.to_string()))
        .collect()
}
