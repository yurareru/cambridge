//! The activity: one main thread renders the camera (via a SurfaceTexture)
//! to the screen with the egui UI on top, and, while a PC is connected, into
//! the H.264 encoder's input surface with the same rotation/crop/mirror.

mod camera;
mod egl;
mod encoder;
mod platform;
mod server;
mod video;

use crate::geom::{View, displayed_dims, output_size, pick_capture_size};
use crate::settings::{CamCaps, Settings, Unsupported, resolve_camera};
use crate::ui::{self, UiState};
use android_activity::input::{InputEvent, MotionAction};
use android_activity::{AndroidApp, InputStatus, MainEvent, PollEvent, WindowManagerFlags};
use anyhow::{Context as _, Result, anyhow};
use camera::{CameraInfo, Manager, Picture};
use encoder::{BUFFER_FLAG_CODEC_CONFIG, BUFFER_FLAG_KEY_FRAME, Encoder};
use glow::HasContext;
use cambridge_proto::{FLAG_CONFIG, FLAG_KEY, Reject, StreamAccept, StreamRequest};
use platform::Platform;
use server::{MAX_QUEUED, Packet, Shared};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use video::{Blit, CameraTexture};

/// Server and beacon threads outlive any single activity instance, so they
/// are started once per process.
fn shared() -> &'static Shared {
    static SHARED: OnceLock<&'static Shared> = OnceLock::new();
    SHARED.get_or_init(|| {
        let s: &'static Shared = Box::leak(Box::default());
        std::thread::Builder::new()
            .name("server".into())
            .spawn(move || server::serve(s))
            .unwrap();
        std::thread::Builder::new()
            .name("beacon".into())
            .spawn(move || server::beacon(s))
            .unwrap();
        s
    })
}

const STOPPED: &str = "stopped on the phone; tap START there";

#[unsafe(no_mangle)]
fn android_main(app: AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("cambridge"),
    );
    std::panic::set_hook(Box::new(|p| log::error!("{p}")));

    let shared = shared();
    app.set_window_flags(
        WindowManagerFlags::KEEP_SCREEN_ON,
        WindowManagerFlags::empty(),
    );
    let instance = shared.instances.fetch_add(1, Ordering::AcqRel) + 1;
    shared.active_instance.store(instance, Ordering::Release);
    shared.set_waker(Some(app.create_waker()));
    let platform = match Platform::new(&app) {
        Ok(p) => p,
        Err(e) => {
            log::error!("JNI: {e}");
            return;
        }
    };
    let mut a = App::new(app, shared, instance, platform);
    a.run();
    a.shutdown();
}

struct Gfx {
    egl: egl::Egl,
    screen: egl::Surface,
    gl: Arc<glow::Context>,
    painter: egui_glow::Painter,
    blit: Blit,
    /// Keeps the window alive while `screen` renders into it.
    _window: ndk::native_window::NativeWindow,
}

/// An open camera streaming into a SurfaceTexture. Field order is drop
/// order: the session and device stop before the texture is released.
struct Cam {
    session: camera::Session,
    device: camera::Device,
    tex: CameraTexture,
    id: String,
    facing: &'static str,
    orientation: i32,
    cap: (i32, i32),
    fps_range: (i32, i32),
    picture: Picture,
}

struct Enc {
    /// EGL surface on `enc`'s input surface; destroyed before `enc`.
    surface: egl::Surface,
    enc: Encoder,
    size: (u32, u32),
    fps: u32,
    bitrate: u32,
}

/// What the settings ask for, resolved against the camera's capabilities.
#[derive(Clone, PartialEq)]
struct Want {
    idx: usize,
    cap: (i32, i32),
    fps_range: (i32, i32),
    out: (u32, u32),
}

struct App {
    app: AndroidApp,
    shared: &'static Shared,
    instance: u64,
    platform: Platform,

    egui: egui::Context,
    ui_state: UiState,
    events: Vec<egui::Event>,
    redraw: bool,
    next_repaint: Option<Instant>,
    start: Instant,

    settings: Settings,
    saved: Settings,
    settings_path: Option<PathBuf>,
    save_due: Option<Instant>,

    mgr: Option<Manager>,
    infos: Vec<CameraInfo>,
    caps: Vec<CamCaps>,
    caps_retry: Option<Instant>,

    gfx: Option<Gfx>,
    cam: Option<Cam>,
    enc: Option<Enc>,
    cam_error: Option<String>,
    enc_error: Option<String>,
    cam_retry: Option<Instant>,
    want: Option<Want>,

    /// Client id this instance is streaming to.
    stream: Option<u64>,
    peer: String,
    rate: (Instant, u64, f32),

    rotation: u32,
    insets: [i32; 4],
    /// Autofocus scan asked for in the UI.
    focus: bool,
    last_frame: Instant,
    /// Last `setRequestedOrientation` value.
    applied_orientation: Option<i32>,
    /// Pointer id of the finger driving egui (the first one down).
    touch: Option<i32>,
    platform_poll: Option<Instant>,
    addresses: Vec<(String, String)>,
    addresses_poll: Option<Instant>,

    permission: bool,
    permission_poll: Option<Instant>,
    asks: u32,
    asked: bool,
    quit: bool,
}

/// Android's own UI font, as egui's bundled one is hard to read over video.
fn system_font() -> Option<Vec<u8>> {
    std::fs::read("/system/fonts/Roboto-Regular.ttf").ok()
}

fn due(t: Option<Instant>, every: Duration) -> bool {
    t.is_none_or(|t| t.elapsed() >= every)
}

impl App {
    fn new(app: AndroidApp, shared: &'static Shared, instance: u64, platform: Platform) -> Self {
        let settings_path = app.internal_data_path().map(|p| p.join("settings.txt"));
        let settings = settings_path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| Settings::from_text(&t))
            .unwrap_or_default();
        let egui = egui::Context::default();
        ui::setup_style(&egui, system_font());
        Self {
            app,
            shared,
            instance,
            platform,
            egui,
            ui_state: UiState::default(),
            events: Vec::new(),
            redraw: true,
            next_repaint: None,
            start: Instant::now(),
            saved: settings.clone(),
            settings,
            settings_path,
            save_due: None,
            mgr: None,
            infos: Vec::new(),
            caps: Vec::new(),
            caps_retry: None,
            gfx: None,
            cam: None,
            enc: None,
            cam_error: None,
            enc_error: None,
            cam_retry: None,
            want: None,
            stream: None,
            peer: String::new(),
            rate: (Instant::now(), 0, 0.0),
            rotation: 0,
            insets: [0; 4],
            focus: false,
            last_frame: Instant::now(),
            applied_orientation: None,
            touch: None,
            platform_poll: None,
            addresses: Vec::new(),
            addresses_poll: None,
            permission: false,
            permission_poll: None,
            asks: 0,
            asked: false,
            quit: false,
        }
    }

    fn is_active(&self) -> bool {
        self.shared.active_instance.load(Ordering::Acquire) == self.instance
    }

    fn run(&mut self) {
        let app = self.app.clone();
        while !self.quit {
            let mut timeout = match (&self.gfx, &self.cam) {
                // Polling for camera frames: there is no frame-available
                // callback in the NDK SurfaceTexture API.
                (Some(_), Some(_)) => {
                    let fast = Duration::from_millis(3);
                    // Only previewing: sleep until the next frame is about due.
                    // While streaming the encoder's output needs polling too.
                    let frame = Duration::from_secs_f32(1.0 / self.settings.fps.max(1) as f32);
                    let next = (self.last_frame + frame).saturating_duration_since(Instant::now());
                    if self.enc.is_some() {
                        fast
                    } else {
                        next.saturating_sub(fast * 2).max(fast)
                    }
                }
                (Some(_), None) => Duration::from_millis(100),
                _ => Duration::from_millis(500),
            };
            if let (Some(_), Some(t)) = (&self.gfx, self.next_repaint) {
                timeout = timeout.min(t.saturating_duration_since(Instant::now()));
            }
            app.poll_events(Some(timeout), |ev| self.on_event(ev));
            if !self.quit {
                self.tick();
            }
        }
    }

    fn on_event(&mut self, ev: PollEvent<'_>) {
        let PollEvent::Main(ev) = ev else { return };
        match ev {
            MainEvent::InitWindow { .. } => {
                if let Err(e) = self.open_gfx() {
                    log::error!("graphics: {e:#}");
                    self.cam_error = Some(format!("graphics: {e:#}"));
                }
                Platform::hide_system_bars(&self.app);
            }
            // Dialogs (such as the permission one) bring the bars back.
            MainEvent::GainedFocus => Platform::hide_system_bars(&self.app),
            // The window is destroyed when this returns: stop drawing into it.
            MainEvent::TerminateWindow { .. } => {
                self.end_stream("app left the foreground");
                self.close_gfx();
                self.settings.torch = false;
                // The process may be killed from the background without Destroy.
                self.persist(true);
            }
            MainEvent::WindowResized { .. }
            | MainEvent::RedrawNeeded { .. }
            | MainEvent::ContentRectChanged { .. }
            | MainEvent::ConfigChanged { .. } => {
                self.redraw = true;
                self.platform_poll = None;
            }
            // Ask again when we come back without the permission: the dialog
            // may have been dismissed rather than answered. Capped, because
            // once Android stops showing it each request just bounces us
            // through Pause/Resume.
            MainEvent::Resume { .. } => {
                self.asked = self.asks >= 3;
                self.permission_poll = None;
            }
            MainEvent::InputAvailable => self.read_input(),
            MainEvent::Destroy => self.quit = true,
            _ => {}
        }
    }

    fn ppp(&self) -> f32 {
        self.app
            .config()
            .density()
            .map_or(2.0, |d| d as f32 / 160.0)
            .max(0.5)
    }

    fn read_input(&mut self) {
        let ppp = self.ppp();
        let Ok(mut it) = self.app.input_events_iter() else {
            return;
        };
        let events = &mut self.events;
        let touch = &mut self.touch;
        while it.next(|ev| {
            let InputEvent::MotionEvent(m) = ev else {
                // Keys (Back closes the app) go to the framework.
                return InputStatus::Unhandled;
            };
            // egui gets one pointer: the first finger down. Others are ignored
            // so lifting the first one can't make the pointer jump.
            let pos_of = |i: usize| {
                let p = m.pointer_at_index(i);
                egui::pos2(p.x() / ppp, p.y() / ppp)
            };
            let tracked = touch.and_then(|id| {
                (0..m.pointer_count()).find(|&i| m.pointer_at_index(i).pointer_id() == id)
            });
            let button = |pos, pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            match m.action() {
                MotionAction::Down => {
                    *touch = Some(m.pointer_at_index(0).pointer_id());
                    let pos = pos_of(0);
                    events.extend([egui::Event::PointerMoved(pos), button(pos, true)]);
                }
                MotionAction::Move => {
                    if let Some(i) = tracked {
                        events.push(egui::Event::PointerMoved(pos_of(i)));
                    }
                }
                MotionAction::Up | MotionAction::PointerUp => {
                    if let Some(i) = tracked
                        && (m.action() == MotionAction::Up || m.pointer_index() == i)
                    {
                        let pos = pos_of(i);
                        events.extend([
                            egui::Event::PointerMoved(pos),
                            button(pos, false),
                            egui::Event::PointerGone,
                        ]);
                        *touch = None;
                    }
                }
                MotionAction::Cancel if touch.take().is_some() => {
                    events.push(egui::Event::PointerGone)
                }
                _ => {}
            }
            InputStatus::Handled
        }) {}
    }

    fn tick(&mut self) {
        self.poll_permission();
        if due(self.platform_poll, Duration::from_millis(250)) {
            self.platform_poll = Some(Instant::now());
            // Polled: a 180° turn (landscape <-> reverse landscape) changes
            // the rotation without any resize or config event.
            if let Ok(r) = self.platform.display_rotation()
                && r != self.rotation
            {
                log::info!("display rotation {r}°");
                self.rotation = r;
                self.redraw = true;
            }
            if self.gfx.is_some()
                && let Ok(i) = self.platform.insets()
                && i != self.insets
            {
                self.insets = i;
                self.redraw = true;
            }
        }
        if self.gfx.is_some() && due(self.addresses_poll, Duration::from_secs(2)) {
            self.addresses_poll = Some(Instant::now());
            self.addresses = server::lan_addresses();
        }
        self.apply_orientation();
        self.load_caps();
        if !self.caps.is_empty() && self.settings.normalize(&self.caps) {
            self.redraw = true;
        }
        if self.is_active() {
            self.sync_link();
        }
        self.reconcile();
        // Drain right after encoding and again after the screen, whose swap
        // can wait for vsync, so frames don't sit in the encoder meanwhile.
        let new_frame = self.encode_frame();
        self.drain();
        let repaint = self.next_repaint.is_some_and(|t| Instant::now() >= t);
        if (new_frame && !self.ui_state.dimmed) || self.redraw || repaint || !self.events.is_empty()
        {
            self.render_screen();
            self.drain();
        }
        self.persist(false);
    }

    fn apply_orientation(&mut self) {
        let v = Platform::orientation_request(self.settings.orientation);
        if self.applied_orientation != Some(v) {
            match self.platform.set_requested_orientation(v) {
                Ok(()) => self.applied_orientation = Some(v),
                Err(e) => log::error!("setRequestedOrientation: {e}"),
            }
        }
    }

    // ---- settings & capabilities ----

    fn load_caps(&mut self) {
        if !self.caps.is_empty() || !due(self.caps_retry, Duration::from_secs(2)) {
            return;
        }
        self.caps_retry = Some(Instant::now());
        let r = (|| -> Result<()> {
            let mgr = match self.mgr.take() {
                Some(m) => m,
                None => Manager::new()?,
            };
            let mut infos = Vec::new();
            for id in mgr.ids()? {
                match mgr.info(&id) {
                    Ok(i) => infos.push(i),
                    Err(e) => log::warn!("camera {id}: {e:#}"),
                }
            }
            self.caps = infos.iter().map(|i| i.caps()).collect();
            self.infos = infos;
            self.mgr = Some(mgr);
            Ok(())
        })();
        match r {
            Ok(()) if self.caps.is_empty() => self.cam_error = Some("no cameras found".into()),
            Ok(()) => {
                for (i, c) in self.infos.iter().zip(&self.caps) {
                    log::info!(
                        "camera {} ({}, sensor {}°): fps {:?}",
                        i.id,
                        i.facing,
                        i.orientation,
                        c.fps
                    );
                }
            }
            Err(e) => self.cam_error = Some(format!("cameras: {e:#}")),
        }
    }

    fn persist(&mut self, now: bool) {
        if self.settings == self.saved {
            self.save_due = None;
            return;
        }
        // Debounced: the bitrate slider changes it every frame while dragged.
        let t = *self
            .save_due
            .get_or_insert_with(|| Instant::now() + Duration::from_secs(1));
        if !now && Instant::now() < t {
            return;
        }
        self.save_due = None;
        self.saved = self.settings.clone();
        if let Some(p) = &self.settings_path {
            let tmp = p.with_extension("tmp");
            let r =
                std::fs::write(&tmp, self.saved.to_text()).and_then(|_| std::fs::rename(&tmp, p));
            if let Err(e) = r {
                log::warn!("save settings: {e}");
            }
        }
    }

    fn poll_permission(&mut self) {
        if self.permission || !due(self.permission_poll, Duration::from_millis(500)) {
            return;
        }
        self.permission_poll = Some(Instant::now());
        match self.platform.camera_permission_granted() {
            Ok(true) => {
                log::info!("camera permission granted");
                self.permission = true;
                self.redraw = true;
            }
            Ok(false) if !self.asked && self.gfx.is_some() => {
                self.asked = true;
                self.asks += 1;
                if let Err(e) = self.platform.request_camera_permission() {
                    log::error!("requestPermissions: {e}");
                }
            }
            Ok(false) => {}
            Err(e) => log::error!("checkSelfPermission: {e}"),
        }
    }

    /// Resolves the settings to a camera, capture size and output size.
    fn compute_want(&self) -> Result<Want, String> {
        let s = &self.settings;
        let caps = resolve_camera(&self.caps, &s.camera).ok_or("no camera available")?;
        let idx = self
            .infos
            .iter()
            .position(|i| i.id == caps.id)
            .ok_or("camera vanished")?;
        let info = &self.infos[idx];
        let cap = pick_capture_size(caps.sizes(s.fps), s.aspect, s.res).ok_or_else(|| {
            format!(
                "camera {} cannot do {}p {} at {} fps",
                info.id, s.res, s.aspect, s.fps
            )
        })?;
        let fps_range = info
            .pick_fps_range(s.fps as i32)
            .ok_or_else(|| format!("no {} fps range", s.fps))?;
        let (dw, dh) = displayed_dims(cap, info.orientation, self.rotation);
        let out = output_size(s.aspect, s.res, dw >= dh);
        Ok(Want {
            idx,
            cap,
            fps_range,
            out,
        })
    }

    // ---- pipeline ----

    /// Brings the camera and encoder in line with the settings.
    fn reconcile(&mut self) {
        if self.ui_state.stopped {
            self.end_stream(STOPPED);
            self.close_cam();
            self.cam_error = None;
            self.enc_error = None;
            self.cam_retry = None;
            return;
        }
        if self.gfx.is_none() || !self.permission || self.caps.is_empty() {
            self.close_cam();
            return;
        }
        if let Some(c) = &self.cam
            && let Err(e) = c.device.check()
        {
            log::warn!("camera: {e:#}");
            self.cam_error = Some(format!("{e:#}"));
            self.close_cam();
            self.cam_retry = Some(Instant::now());
        }
        let want = match self.compute_want() {
            Ok(w) => w,
            Err(e) => {
                self.cam_error = Some(e);
                self.close_cam();
                self.want = None;
                return;
            }
        };
        if self.want.as_ref() != Some(&want) {
            self.redraw = true;
        }
        self.want = Some(want.clone());

        let info = &self.infos[want.idx];
        let cam_ok = self
            .cam
            .as_ref()
            .is_some_and(|c| c.id == info.id && c.cap == want.cap && c.fps_range == want.fps_range);
        if !cam_ok && due(self.cam_retry, Duration::from_secs(2)) {
            self.close_cam();
            match self.open_cam(&want) {
                Ok(()) => self.cam_error = None,
                Err(e) => {
                    log::warn!("open camera: {e:#}");
                    self.cam_error = Some(format!("{e:#}"));
                    self.cam_retry = Some(Instant::now());
                }
            }
        }

        self.sync_picture(want.idx);

        if self.stream.is_none() {
            self.close_enc();
            return;
        }
        let (fps, bitrate) = (self.settings.fps, self.settings.bitrate);
        let enc_ok = self
            .enc
            .as_ref()
            .is_some_and(|e| e.size == want.out && e.fps == fps);
        if !enc_ok {
            self.close_enc();
            if let Err(e) = self.open_enc(want.out, fps, bitrate) {
                let msg = format!(
                    "the encoder can't do {}x{} ({e:#}); pick a lower resolution",
                    want.out.0, want.out.1
                );
                log::error!("{msg}");
                self.enc_error = Some(msg.clone());
                self.end_stream(&msg);
                return;
            }
            self.enc_error = None;
        }
        if let Some(e) = &mut self.enc
            && e.bitrate != bitrate
        {
            e.enc.set_bitrate(bitrate as i32);
            e.bitrate = bitrate;
            server::BITRATE.store(bitrate as u64, Ordering::Relaxed);
        }
    }

    /// Applies torch, white balance, exposure, focus and zoom changes to the
    /// running camera.
    fn sync_picture(&mut self, idx: usize) {
        let focus = std::mem::take(&mut self.focus);
        let picture = self.infos[idx].picture(&self.settings);
        let Some(cam) = self.cam.as_mut().filter(|c| c.id == self.infos[idx].id) else {
            return;
        };
        let r = (|| -> Result<()> {
            if cam.picture != picture {
                // Recorded even if it fails: don't retry on every tick.
                cam.picture = picture;
                cam.session.apply(&picture)?;
            }
            if focus && picture.af_hold == Some(true) {
                cam.session.focus()?;
            }
            Ok(())
        })();
        if let Err(e) = r {
            log::warn!("camera settings: {e:#}");
        }
    }

    fn open_gfx(&mut self) -> Result<()> {
        self.close_gfx();
        let window = self.app.native_window().context("no window")?;
        let egl = egl::Egl::new()?;
        let screen = egl.create_surface(window.ptr().as_ptr())?;
        let r = (|| -> Result<Gfx> {
            egl.make_current(screen)?;
            let gl = Arc::new(egl.load_gl());
            let painter = egui_glow::Painter::new(gl.clone(), "", None, false)
                .map_err(|e| anyhow!("egui: {e}"))?;
            let blit = Blit::new(&gl)?;
            Ok(Gfx {
                egl,
                screen,
                gl,
                painter,
                blit,
                _window: window,
            })
        })();
        let gfx = r?;
        // A new GL context has none of egui's textures (fonts): start egui
        // afresh so it uploads them again.
        self.egui = egui::Context::default();
        ui::setup_style(&self.egui, system_font());
        // Never come back to a black screen or with the light on.
        self.ui_state.dimmed = false;
        self.gfx = Some(gfx);
        self.redraw = true;
        self.platform_poll = None;
        self.cam_retry = None;
        if self.is_active() {
            self.shared.foreground.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn close_gfx(&mut self) {
        self.next_repaint = None;
        self.close_enc();
        self.close_cam();
        if let Some(mut g) = self.gfx.take() {
            let _ = g.egl.make_current(g.screen);
            g.painter.destroy();
            g.blit.destroy(&g.gl);
            g.egl.destroy_surface(g.screen);
        }
        if self.is_active() {
            self.shared.foreground.store(false, Ordering::Release);
        }
    }

    fn open_cam(&mut self, w: &Want) -> Result<()> {
        let gfx = self.gfx.as_ref().context("no window")?;
        let mgr = self.mgr.as_ref().context("no camera manager")?;
        let info = &self.infos[w.idx];
        gfx.egl.make_current(gfx.screen)?;
        let tex = CameraTexture::new(&gfx.gl, &self.platform, w.cap)?;
        let device = mgr.open(&info.id)?;
        let picture = info.picture(&self.settings);
        let session = device.start(&[tex.window()], w.fps_range, &picture)?;
        // "Focus once" has no focus yet on a freshly opened camera.
        self.focus = picture.af_hold == Some(true);
        log::info!(
            "camera {} ({}) {}x{} fps {:?}",
            info.id,
            info.facing,
            w.cap.0,
            w.cap.1,
            w.fps_range
        );
        self.cam = Some(Cam {
            session,
            device,
            tex,
            id: info.id.clone(),
            facing: info.facing,
            orientation: info.orientation,
            cap: w.cap,
            fps_range: w.fps_range,
            picture,
        });
        Ok(())
    }

    fn close_cam(&mut self) {
        let Some(cam) = self.cam.take() else { return };
        // The texture is deleted with the CameraTexture: make sure it is our
        // context that is current.
        if let Some(g) = &self.gfx {
            let _ = g.egl.make_current(g.screen);
        }
        drop(cam);
        self.redraw = true;
    }

    fn open_enc(&mut self, size: (u32, u32), fps: u32, bitrate: u32) -> Result<()> {
        let gfx = self.gfx.as_ref().context("no window")?;
        let enc = Encoder::new(size.0 as i32, size.1 as i32, fps as i32, bitrate as i32)?;
        let surface = gfx.egl.create_surface(enc.surface())?;
        gfx.egl.make_current(gfx.screen)?;
        server::BITRATE.store(bitrate as u64, Ordering::Relaxed);
        log::info!("encoder {}x{} @ {fps} fps, {bitrate} bit/s", size.0, size.1);
        self.enc = Some(Enc {
            surface,
            enc,
            size,
            fps,
            bitrate,
        });
        Ok(())
    }

    fn close_enc(&mut self) {
        let Some(e) = self.enc.take() else { return };
        if let Some(g) = &self.gfx {
            g.egl.destroy_surface(e.surface);
            drop(e);
            let _ = g.egl.make_current(g.screen);
        }
    }

    // ---- link with the client thread ----

    fn sync_link(&mut self) {
        let mut st = self.shared.link.lock();
        let Some(c) = st.client.as_mut() else {
            drop(st);
            if self.stream.take().is_some() {
                log::info!("stream to {} ended", self.peer);
                self.close_enc();
                self.redraw = true;
            }
            return;
        };
        if c.owner != 0 && c.owner != self.instance {
            // Left over from a previous activity instance.
            if c.ended.is_none() {
                c.ended = Some("app restarted".into());
                self.shared.link.notify();
            }
            return;
        }
        if let Some(req) = c.request.take() {
            let id = c.id;
            c.owner = self.instance;
            self.peer = c.peer.clone();
            drop(st);
            let reply = self.begin_stream(id, &req);
            if let Err(e) = &reply {
                log::warn!("refused {}: {e}", self.peer);
                self.stream = None;
                self.close_enc();
            }
            let mut st = self.shared.link.lock();
            if let Some(c) = st.client.as_mut().filter(|c| c.id == id) {
                c.reply = Some(reply);
            }
            drop(st);
            self.shared.link.notify();
            self.redraw = true;
            return;
        }
        if Some(c.id) != self.stream {
            return;
        }
        if std::mem::take(&mut c.want_keyframe)
            && let Some(e) = &self.enc
        {
            e.enc.request_keyframe();
        }
        let sent = c.sent_bytes;
        drop(st);
        let (t, bytes, _) = self.rate;
        if t.elapsed() >= Duration::from_secs(1) {
            let mbps = (sent.saturating_sub(bytes)) as f32 * 8.0 / t.elapsed().as_secs_f32() / 1e6;
            self.rate = (Instant::now(), sent, mbps);
            self.redraw = true;
        }
    }

    fn begin_stream(&mut self, id: u64, req: &StreamRequest) -> Result<StreamAccept, Reject> {
        if !self.permission {
            return Err(Reject::Retry(
                "camera permission not granted (allow it on the phone, or Settings > Apps > CamBridge > Permissions)"
                    .into(),
            ));
        }
        if self.gfx.is_none() {
            return Err(Reject::Retry(
                "CamBridge is not in the foreground; open it on the phone".into(),
            ));
        }
        if self.ui_state.stopped {
            return Err(Reject::Retry(STOPPED.into()));
        }
        if self.caps.is_empty() {
            return Err(Reject::Retry(
                self.cam_error
                    .clone()
                    .unwrap_or_else(|| "no cameras found".into()),
            ));
        }
        let mut s = self.settings.clone();
        s.apply_request(req, &self.caps)
            .map_err(|Unsupported(m)| Reject::Fatal(m))?;
        self.settings = s;
        // A fresh encoder per client, so its first frames are SPS/PPS + IDR.
        self.close_enc();
        self.stream = Some(id);
        self.rate = (Instant::now(), 0, 0.0);
        self.cam_retry = None;
        self.reconcile();
        let (Some(cam), Some(enc)) = (&self.cam, &self.enc) else {
            let why = self.enc_error.clone().or_else(|| self.cam_error.clone());
            return Err(Reject::Retry(
                why.unwrap_or_else(|| "camera not ready".into()),
            ));
        };
        Ok(StreamAccept {
            width: enc.size.0,
            height: enc.size.1,
            fps: enc.fps,
            camera: cam.id.clone(),
            facing: cam.facing.into(),
        })
    }

    /// Stops the stream from this side; the client thread closes the socket.
    fn end_stream(&mut self, why: &str) {
        if let Some(id) = self.stream.take() {
            let mut st = self.shared.link.lock();
            if let Some(c) = st.client.as_mut().filter(|c| c.id == id)
                && c.ended.is_none()
            {
                c.ended = Some(why.to_owned());
            }
            drop(st);
            self.shared.link.notify();
            log::info!("ending stream: {why}");
        }
        self.close_enc();
    }

    /// Moves encoded frames to the client thread without ever blocking.
    fn drain(&mut self) {
        let (Some(id), Some(e)) = (self.stream, self.enc.as_mut()) else {
            return;
        };
        let mut out = Vec::new();
        let mut failed = None;
        while out.len() < 64 {
            let r = e.enc.poll(0, &mut |data: &[u8], pts: i64, flags: u32| {
                let f = if flags & BUFFER_FLAG_CODEC_CONFIG != 0 {
                    FLAG_CONFIG
                } else {
                    0
                } | if flags & BUFFER_FLAG_KEY_FRAME != 0 {
                    FLAG_KEY
                } else {
                    0
                };
                out.push(Packet {
                    data: data.to_vec(),
                    pts,
                    flags: f,
                });
                Ok(())
            });
            match r {
                Ok(true) => {}
                Ok(false) => break,
                Err(err) => {
                    failed = Some(err);
                    break;
                }
            }
        }
        if !out.is_empty() {
            let mut st = self.shared.link.lock();
            if let Some(c) = st.client.as_mut().filter(|c| c.id == id) {
                for p in out {
                    if p.flags & FLAG_CONFIG == 0 && c.queued_bytes + p.data.len() > MAX_QUEUED {
                        c.overflow = true;
                        continue;
                    }
                    c.queued_bytes += p.data.len();
                    c.packets.push_back(p);
                }
            }
            drop(st);
            self.shared.link.notify();
        }
        if let Some(err) = failed {
            let msg = format!("{err:#}");
            self.enc_error = Some(msg.clone());
            self.end_stream(&msg);
        }
    }

    // ---- rendering ----

    fn view(&self, cam: &Cam, out: (u32, u32)) -> View {
        View {
            cap: cam.cap,
            sensor_orientation: cam.orientation,
            front: cam.facing == "front",
            rotation: self.rotation,
            out,
            mirror: self.settings.mirror,
        }
    }

    /// Latches the next camera frame and, while streaming, renders it into
    /// the encoder. Returns whether there was a new frame.
    fn encode_frame(&mut self) -> bool {
        let Some(g) = &self.gfx else { return false };
        if g.egl.make_current(g.screen).is_err() {
            return false;
        }
        let new_frame = self.cam.as_mut().and_then(|c| c.tex.update());
        if new_frame.is_some() {
            self.last_frame = Instant::now();
        }
        if let (Some(ts), Some(cam), Some(enc)) = (new_frame, &self.cam, &self.enc) {
            let xf = self.view(cam, enc.size).tex_transform(cam.tex.matrix());
            let r = (|| -> Result<()> {
                g.egl.make_current(enc.surface)?;
                g.blit.draw(
                    &g.gl,
                    cam.tex.texture(),
                    &xf,
                    (0, 0, enc.size.0 as i32, enc.size.1 as i32),
                );
                g.egl.set_presentation_time(enc.surface, ts);
                g.egl.swap(enc.surface)?;
                g.egl.make_current(g.screen)
            })();
            if let Err(e) = r {
                log::warn!("encoder frame: {e:#}");
                let _ = g.egl.make_current(g.screen);
            }
        }
        new_frame.is_some()
    }

    fn render_screen(&mut self) {
        let ppp = self.ppp();
        let Some(g) = self.gfx.as_mut() else { return };
        let (w, h) = g.egl.surface_size(g.screen);
        if w <= 0 || h <= 0 {
            return;
        }
        let px = |v: i32| v as f32 / ppp;
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(px(w), px(h)),
            )),
            safe_area_insets: Some(egui::SafeAreaInsets(egui::epaint::MarginF32 {
                left: px(self.insets[0]),
                top: px(self.insets[1]),
                right: px(self.insets[2]),
                bottom: px(self.insets[3]),
            })),
            time: Some(self.start.elapsed().as_secs_f64()),
            events: std::mem::take(&mut self.events),
            max_texture_side: Some(g.painter.max_texture_side()),
            focused: true,
            ..Default::default()
        };
        input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(ppp);

        let error = self.enc_error.as_deref().or(self.cam_error.as_deref());
        let streaming = self.stream.map(|_| (self.peer.as_str(), self.rate.2));
        let status = ui::Status {
            permission: self.permission,
            cameras: &self.caps,
            out_size: self.want.as_ref().map(|w| w.out),
            error,
            addresses: &self.addresses,
            streaming,
        };
        let mut settings = self.settings.clone();
        let mut result = None;
        let ui_state = &mut self.ui_state;
        let mut full = self.egui.run_ui(input, |ui| {
            result = Some(ui::draw(ui, &status, &mut settings, ui_state))
        });
        let prims = self
            .egui
            .tessellate(std::mem::take(&mut full.shapes), full.pixels_per_point);

        unsafe {
            g.gl.disable(glow::SCISSOR_TEST);
            g.gl.viewport(0, 0, w, h);
            g.gl.clear_color(0.0, 0.0, 0.0, 1.0);
            g.gl.clear(glow::COLOR_BUFFER_BIT);
        }
        if let (Some(cam), Some(want), Some(r)) = (
            &self.cam,
            &self.want,
            result.as_ref().and_then(|r| r.picture),
        ) && cam.tex.has_frame()
        {
            let view = View {
                cap: cam.cap,
                sensor_orientation: cam.orientation,
                front: cam.facing == "front",
                rotation: self.rotation,
                out: want.out,
                mirror: self.settings.mirror,
            };
            let xf = view.tex_transform(cam.tex.matrix());
            let px = |v: f32| (v * ppp).round() as i32;
            let vp = (px(r.min.x), h - px(r.max.y), px(r.width()), px(r.height()));
            if vp.2 > 0 && vp.3 > 0 {
                g.blit.draw(&g.gl, cam.tex.texture(), &xf, vp);
            }
        }
        g.painter.paint_and_update_textures(
            [w as u32, h as u32],
            full.pixels_per_point,
            &prims,
            &mut full.textures_delta,
        );
        if let Err(e) = g.egl.swap(g.screen) {
            log::warn!("{e:#}");
        }

        self.redraw = false;
        self.next_repaint = full
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|v| v.repaint_delay)
            .filter(|d| *d < Duration::from_secs(10))
            .map(|d| Instant::now() + d);
        let result = result.unwrap_or_default();
        self.focus |= result.focus;
        if result.request_permission {
            self.asked = true;
            self.asks += 1;
            if let Err(e) = self.platform.request_camera_permission() {
                log::error!("requestPermissions: {e}");
            }
        }
        if settings != self.settings {
            self.settings = settings;
            self.redraw = true;
        }
    }

    fn shutdown(&mut self) {
        self.end_stream("app closed");
        self.close_gfx();
        if self
            .shared
            .active_instance
            .compare_exchange(self.instance, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.shared.set_waker(None);
            self.shared.foreground.store(false, Ordering::Release);
        }
        self.persist(true);
    }
}
