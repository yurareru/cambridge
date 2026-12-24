//! The phone UI (egui, host-testable): the camera picture fills the screen
//! with a camera-app style overlay on top. A row of buttons opens small
//! strips of choices, and "•••" opens a sheet with every setting.

use crate::icons::{self, Icon};
use crate::settings::{CamCaps, MAX_BITRATE, MIN_BITRATE, Settings, WB_AUTO, resolve_camera};
use egui::emath::GuiRounding as _;
use egui::{Align2, Color32, FontId, Id, Painter, Pos2, Rect, RichText, Sense, pos2, vec2};
use cambridge_proto::{Aspect, Orientation, PORT, RESOLUTIONS};

/// What the UI shows besides the editable settings.
pub struct Status<'a> {
    pub permission: bool,
    pub cameras: &'a [CamCaps],
    /// Encoded size for the current orientation.
    pub out_size: Option<(u32, u32)>,
    pub error: Option<&'a str>,
    /// `(interface, IPv4)` of LAN interfaces.
    pub addresses: &'a [(String, String)],
    /// `(peer, Mbit/s)` while a PC is connected.
    pub streaming: Option<(&'a str, f32)>,
}

#[derive(Default)]
pub struct UiState {
    pub hide_controls: bool,
    /// Pitch black until the next tap; the stream goes on.
    pub dimmed: bool,
    /// Camera and streaming are off until START.
    pub stopped: bool,
    pub menu: bool,
    pub popup: Option<Popup>,
}

/// The strip of choices open above the bottom row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Popup {
    WhiteBalance,
    Exposure,
    Focus,
    Rotation,
    Aspect,
    Resolution,
    Zoom,
}

#[derive(Default)]
pub struct UiResult {
    /// Where to draw the camera picture (points, already in its shape).
    pub picture: Option<Rect>,
    pub request_permission: bool,
    /// Run one autofocus scan.
    pub focus: bool,
}

const LIVE: Color32 = Color32::from_rgb(255, 82, 70);
const WARN: Color32 = Color32::from_rgb(255, 170, 60);
const ACCENT: Color32 = Color32::from_rgb(255, 204, 64);
const OFF: Color32 = Color32::from_gray(120);
const BARS: Color32 = Color32::from_gray(28);

/// `(AWB mode number, name)`, limited to the ones worth picking by hand.
const WHITE_BALANCE: [(u8, &str); 6] = [
    (WB_AUTO, "Auto"),
    (2, "Tungsten"),
    (3, "Fluorescent"),
    (5, "Daylight"),
    (6, "Cloudy"),
    (8, "Shade"),
];

const MARGIN: f32 = 8.0;
/// Height of the top and bottom button rows and of the choice strips.
const ROW: f32 = 48.0;

/// `font`: a TrueType font to prefer over egui's own thin one (Roboto).
pub fn setup_style(ctx: &egui::Context, font: Option<Vec<u8>>) {
    if let Some(bytes) = font {
        let mut data = egui::FontData::from_owned(bytes);
        data.tweak.coords = egui::epaint::text::VariationCoords::new([(b"wght", 500.0)]);
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert("system".into(), data.into());
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "system".into());
        ctx.set_fonts(fonts);
    }
    ctx.set_visuals(egui::Visuals::dark());
    ctx.global_style_mut(|s| {
        use egui::{FontFamily::Proportional, TextStyle};
        s.text_styles
            .insert(TextStyle::Heading, FontId::new(22.0, Proportional));
        s.text_styles
            .insert(TextStyle::Body, FontId::new(16.0, Proportional));
        s.text_styles
            .insert(TextStyle::Button, FontId::new(16.0, Proportional));
        s.text_styles
            .insert(TextStyle::Small, FontId::new(13.0, Proportional));
        // Finger-sized targets.
        s.spacing.button_padding = egui::vec2(10.0, 8.0);
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.interact_size = egui::vec2(44.0, 36.0);
    });
}

fn camera_labels(cams: &[CamCaps]) -> Vec<String> {
    cams.iter()
        .enumerate()
        .map(|(i, c)| {
            let mut name = match c.facing {
                "back" => "Back".to_owned(),
                "front" => "Front".to_owned(),
                "external" => "External".to_owned(),
                _ => format!("Camera {}", c.id),
            };
            let nth = cams[..i].iter().filter(|o| o.facing == c.facing).count();
            if nth > 0 {
                name = format!("{name} {}", nth + 1);
            }
            name
        })
        .collect()
}

fn orientation_label(o: Orientation) -> &'static str {
    match o {
        Orientation::Auto => "Auto",
        Orientation::Portrait => "Portrait",
        Orientation::Landscape => "Landscape",
    }
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(4.0);
    ui.label(RichText::new(title).small().color(Color32::GRAY));
}

/// One option of a row of buttons; true when tapped.
fn choice(ui: &mut egui::Ui, selected: bool, enabled: bool, label: &str) -> bool {
    ui.add_enabled(
        enabled,
        egui::Button::selectable(selected, label).frame_when_inactive(true),
    )
    .clicked()
}

fn status_text(st: &Status, stopped: bool) -> (String, Color32) {
    match st.streaming {
        _ if stopped => ("Stopped".to_owned(), Color32::WHITE),
        // `adb forward` connects from the phone's own loopback.
        Some((peer, _)) if peer.starts_with("127.") => ("LIVE • USB".to_owned(), LIVE),
        Some(_) => ("LIVE • WIFI/LAN".to_owned(), LIVE),
        None => ("Waiting for the PC".to_owned(), Color32::WHITE),
    }
}

fn detail_text(st: &Status, compact: bool) -> String {
    match (st.streaming, st.addresses.first()) {
        (Some((peer, mbps)), _) if compact || peer.starts_with("127.") => {
            format!("{mbps:.1} Mbit/s")
        }
        (Some((peer, mbps)), _) => format!("{peer}  {mbps:.1} Mbit/s"),
        (None, Some((_, ip))) => format!("{ip}:{PORT}"),
        (None, None) => "USB only (no Wi-Fi)".to_owned(),
    }
}

/// The "•••" sheet: every setting, including the ones without a button.
fn menu(ui: &mut egui::Ui, st: &Status, s: &mut Settings) {
    if st.streaming.is_none() {
        for (ifname, ip) in st.addresses {
            ui.label(RichText::new(format!("{ifname}: {ip}")).small());
        }
    }
    if let Some(e) = st.error {
        ui.label(RichText::new(e).color(WARN));
    }

    let cam = resolve_camera(st.cameras, &s.camera);

    section(ui, "Camera");
    ui.horizontal_wrapped(|ui| {
        for (c, label) in st.cameras.iter().zip(camera_labels(st.cameras)) {
            if choice(ui, s.camera == c.id, true, &label) {
                s.camera = c.id.clone();
            }
        }
    });

    section(ui, "Rotation");
    ui.horizontal_wrapped(|ui| {
        for o in Orientation::ALL {
            if choice(ui, s.orientation == o, true, orientation_label(o)) {
                s.orientation = o;
            }
        }
    });

    section(ui, "Aspect ratio");
    ui.horizontal_wrapped(|ui| {
        for a in Aspect::ALL {
            if choice(ui, s.aspect == a, true, a.label()) {
                s.aspect = a;
            }
        }
    });

    match st.out_size {
        Some((w, h)) => section(ui, &format!("Resolution ({w} × {h})")),
        None => section(ui, "Resolution"),
    }
    let avail = cam
        .map(|c| c.resolutions(s.aspect, s.fps))
        .unwrap_or_default();
    ui.horizontal_wrapped(|ui| {
        for r in RESOLUTIONS {
            if choice(ui, s.res == r, avail.contains(&r), &format!("{r}p")) {
                s.res = r;
            }
        }
    });

    if let Some(c) = cam {
        section(ui, "Frame rate");
        ui.horizontal_wrapped(|ui| {
            for &f in &c.fps {
                if choice(ui, s.fps == f, true, &f.to_string()) {
                    s.fps = f;
                }
            }
        });
    }

    let mut mbps = s.bitrate as f32 / 1e6;
    section(ui, &format!("Bitrate ({mbps} Mbit/s)"));
    let range = MIN_BITRATE as f32 / 1e6..=MAX_BITRATE as f32 / 1e6;
    ui.spacing_mut().slider_width = ui.available_width() - 16.0;
    // No value box: tapping it opens a text field, and there is no keyboard.
    if ui
        .add(
            egui::Slider::new(&mut mbps, range)
                .step_by(0.5)
                .show_value(false),
        )
        .changed()
    {
        s.bitrate = (mbps * 1e6) as u32;
    }

    ui.add_space(4.0);
    ui.checkbox(&mut s.mirror, "Mirror");
    ui.checkbox(&mut s.grid, "Grid lines");
    ui.add_space(4.0);
    ui.label(
        RichText::new("Tap the picture to hide or show the buttons.")
            .small()
            .color(Color32::GRAY),
    );
}

// ---- overlay ----

/// The largest rect of shape `size` centred in `area`.
fn fit(area: Rect, size: (u32, u32)) -> Rect {
    let size = vec2(size.0 as f32, size.1 as f32);
    let k = (area.width() / size.x).min(area.height() / size.y);
    Rect::from_center_size(area.center(), size * k)
}

/// Text with a shadow, to stay readable over any picture.
fn text(p: &Painter, at: Pos2, align: Align2, size: f32, color: Color32, s: &str) -> Rect {
    let font = FontId::proportional(size);
    p.text(
        at + vec2(1.0, 1.0),
        align,
        s,
        font.clone(),
        Color32::from_black_alpha(170),
    );
    p.text(at, align, s, font, color)
}

/// Like [`text`], centred, and shrunk to fit `width`.
fn text_in(p: &Painter, at: Pos2, width: f32, size: f32, color: Color32, s: &str) {
    let w = p
        .layout_no_wrap(s.to_owned(), FontId::proportional(size), color)
        .size()
        .x;
    text(
        p,
        at,
        Align2::CENTER_CENTER,
        size * (width / w).min(1.0),
        color,
        s,
    );
}

fn icon(p: &Painter, i: Icon, c: Pos2, size: f32, color: Color32) {
    let shadow = Color32::from_black_alpha(130);
    icons::paint(p, i, c + vec2(1.0, 1.0), size, shadow, Color32::TRANSPARENT);
    icons::paint(p, i, c, size, color, BARS);
}

/// Hit area of an overlay button; true when tapped. A disabled one still
/// takes the tap, which would otherwise reach the picture and hide the
/// buttons. Fixed ids, so tests can look them up.
fn hit(ui: &egui::Ui, name: &str, rect: Rect, enabled: bool) -> bool {
    let r = ui.interact(rect, tool_id(name), Sense::click());
    if enabled && r.is_pointer_button_down_on() {
        ui.painter()
            .rect_filled(rect.shrink(2.0), 8.0, Color32::from_white_alpha(40));
    }
    enabled && r.clicked()
}

fn tool_id(name: &str) -> Id {
    Id::unique(("cambridge", name))
}

/// What a bottom row button shows.
enum Face<'a> {
    Icon(Icon),
    Text(&'a str),
    /// Icon or text above a small value.
    IconValue(Icon, &'a str),
    TextValue(&'a str, &'a str),
}

fn tool(ui: &egui::Ui, name: &str, rect: Rect, enabled: bool, active: bool, face: Face) -> bool {
    let tapped = hit(ui, name, rect, enabled);
    let color = match (enabled, active) {
        (false, _) => OFF,
        (true, true) => ACCENT,
        (true, false) => Color32::WHITE,
    };
    let (p, c, w) = (ui.painter(), rect.center(), rect.width() - 6.0);
    match face {
        Face::Icon(i) => icon(p, i, c, 28.0, color),
        Face::Text(t) => text_in(p, c, w, 15.0, color, t),
        Face::IconValue(i, v) => {
            icon(p, i, c - vec2(0.0, 7.0), 24.0, color);
            text_in(p, c + vec2(0.0, 15.0), w, 12.0, color, v);
        }
        Face::TextValue(t, v) => {
            text_in(p, c - vec2(0.0, 8.0), w, 14.0, color, t);
            text_in(p, c + vec2(0.0, 9.0), w, 14.0, color, v);
        }
    }
    tapped
}

/// Background of a strip `width` wide inside `area` (which is as wide as a
/// strip may get). Taps on it don't reach the picture behind.
fn strip(ui: &egui::Ui, area: Rect, width: f32) -> Rect {
    let rect = Rect::from_center_size(area.center(), vec2(width.min(area.width()), area.height()));
    ui.interact(rect, tool_id("strip"), Sense::click_and_drag());
    ui.painter()
        .rect_filled(rect, 12.0, Color32::from_black_alpha(190));
    rect
}

/// A strip of `(label, enabled)` options; returns the tapped one.
fn choices(
    ui: &egui::Ui,
    area: Rect,
    options: &[(String, bool)],
    selected: Option<usize>,
) -> Option<usize> {
    let width_of = |s: &str| {
        let g =
            ui.painter()
                .layout_no_wrap(s.to_owned(), FontId::proportional(15.0), Color32::WHITE);
        (g.size().x + 24.0).max(48.0)
    };
    let widths: Vec<f32> = options.iter().map(|(l, _)| width_of(l)).collect();
    let total: f32 = widths.iter().sum();
    let rect = strip(ui, area, total + 12.0);
    let k = ((rect.width() - 12.0) / total).min(1.0);
    let mut x = rect.min.x + 6.0;
    let mut tapped = None;
    for (i, ((label, enabled), w)) in options.iter().zip(widths).enumerate() {
        let cell = Rect::from_min_size(pos2(x, rect.min.y), vec2(w * k, rect.height()));
        x += w * k;
        if tool(
            ui,
            label,
            cell,
            *enabled,
            selected == Some(i),
            Face::Text(label),
        ) {
            tapped = Some(i);
        }
    }
    tapped
}

/// A strip with a slider and a button back to `reset`.
fn slider(
    ui: &mut egui::Ui,
    area: Rect,
    slider: egui::Slider<'_>,
    label: &str,
    reset: &str,
) -> bool {
    let rect = strip(ui, area, 460.0);
    let (value, rest) = rect.split_left_right_at_x(rect.min.x + 64.0);
    let (track, button) = rest.split_left_right_at_x(rest.max.x - 64.0);
    text_in(ui.painter(), value.center(), 56.0, 16.0, ACCENT, label);
    ui.spacing_mut().slider_width = track.width() - 8.0;
    // No value box: tapping it opens a text field, and there is no keyboard.
    ui.put(track, slider.show_value(false));
    tool(ui, "reset", button, true, false, Face::Text(reset))
}

fn popup_strip(
    ui: &mut egui::Ui,
    area: Rect,
    kind: Popup,
    cam: Option<&CamCaps>,
    s: &mut Settings,
) -> (bool, bool) {
    let on = |label: &str| (label.to_owned(), true);
    // `(close the strip, focus)`
    let (mut close, mut focus) = (false, false);
    match kind {
        Popup::WhiteBalance => {
            let modes = cam.map_or(&[][..], |c| &c.picture.wb);
            let opts = WHITE_BALANCE.map(|(m, name)| (name.to_owned(), modes.contains(&m)));
            let cur = WHITE_BALANCE.iter().position(|w| w.0 == s.wb);
            if let Some(i) = choices(ui, area, &opts, cur) {
                s.wb = WHITE_BALANCE[i].0;
                close = true;
            }
        }
        Popup::Focus => {
            let opts = [on("Continuous"), on("Focus once, then hold")];
            if let Some(i) = choices(ui, area, &opts, Some(usize::from(s.af_hold))) {
                s.af_hold = i == 1;
                // Stays open on "once", so another tap refocuses.
                focus = s.af_hold;
                close = !s.af_hold;
            }
        }
        Popup::Rotation => {
            let opts = Orientation::ALL.map(|o| on(orientation_label(o)));
            let cur = Orientation::ALL.iter().position(|&o| o == s.orientation);
            if let Some(i) = choices(ui, area, &opts, cur) {
                s.orientation = Orientation::ALL[i];
                close = true;
            }
        }
        Popup::Aspect => {
            let opts = Aspect::ALL.map(|a| on(a.label()));
            if let Some(i) = choices(
                ui,
                area,
                &opts,
                Aspect::ALL.iter().position(|&a| a == s.aspect),
            ) {
                s.aspect = Aspect::ALL[i];
                close = true;
            }
        }
        Popup::Resolution => {
            let avail = cam
                .map(|c| c.resolutions(s.aspect, s.fps))
                .unwrap_or_default();
            let opts = RESOLUTIONS.map(|r| (format!("{r}p"), avail.contains(&r)));
            if let Some(i) = choices(
                ui,
                area,
                &opts,
                RESOLUTIONS.iter().position(|&r| r == s.res),
            ) {
                s.res = RESOLUTIONS[i];
                close = true;
            }
        }
        Popup::Exposure => {
            let (lo, hi) = cam.map_or((0, 0), |c| c.picture.ev);
            let label = ev_label(s.ev);
            if slider(
                ui,
                area,
                egui::Slider::new(&mut s.ev, lo..=hi),
                &label,
                "Reset",
            ) {
                s.ev = 0;
            }
        }
        Popup::Zoom => {
            let max = cam.map_or(100, |c| c.picture.max_zoom.max(100));
            let label = format!("{}x", zoom_label(s.zoom));
            let track = egui::Slider::new(&mut s.zoom, 100..=max).logarithmic(true);
            if slider(ui, area, track, &label, "Reset") {
                s.zoom = 100;
            }
        }
    }
    (close, focus)
}

fn ev_label(tenths: i32) -> String {
    if tenths == 0 {
        "0".to_owned()
    } else {
        format!("{:+.1}", tenths as f32 / 10.0)
    }
}

fn zoom_label(percent: u32) -> String {
    format!("{:.1}", percent as f32 / 100.0)
}

/// Connection state and address, top left.
fn status(ui: &egui::Ui, at: Rect, st: &Status, stopped: bool) {
    let p = ui.painter().with_clip_rect(at);
    let (line, color) = status_text(st, stopped);
    let (x, y) = (at.min.x + 12.0, at.min.y);
    icon(&p, Icon::Monitor, pos2(x, y + 13.0), 20.0, color);
    text(
        &p,
        pos2(x + 18.0, y + 13.0),
        Align2::LEFT_CENTER,
        15.0,
        color,
        &line,
    );
    if !stopped {
        icon(&p, Icon::Wifi, pos2(x, y + 36.0), 20.0, Color32::WHITE);
        text(
            &p,
            pos2(x + 18.0, y + 36.0),
            Align2::LEFT_CENTER,
            15.0,
            Color32::WHITE,
            &detail_text(st, at.width() < 260.0),
        );
    }
}

fn message(ui: &egui::Ui, at: Pos2, align: Align2, width: f32, color: Color32, s: &str) {
    let p = ui.painter();
    let galley = p.layout(
        s.to_owned(),
        FontId::proportional(16.0),
        color,
        width - 24.0,
    );
    let rect = align.anchor_size(at, galley.size() + vec2(20.0, 12.0));
    p.rect_filled(rect, 8.0, Color32::from_black_alpha(170));
    p.galley(rect.min + vec2(10.0, 6.0), galley, color);
}

/// Lays out one frame. The caller draws the camera picture into
/// `UiResult::picture` before painting egui's output over it.
pub fn draw(ui: &mut egui::Ui, st: &Status, s: &mut Settings, state: &mut UiState) -> UiResult {
    let full = ui.max_rect();
    let mut out = UiResult::default();
    if state.dimmed {
        // Nothing is drawn and nothing can be hit, so the tap that brings the
        // picture back does only that.
        if ui.input(|i| i.pointer.any_released()) {
            state.dimmed = false;
            ui.ctx().request_repaint();
        }
        return out;
    }

    let shown = st.out_size.filter(|_| st.permission && !state.stopped);
    out.picture = shown.map(|size| fit(full, size).round_to_pixels(ui.pixels_per_point()));
    let p = ui.painter();
    match out.picture {
        Some(pic) => {
            for bar in [
                Rect::from_min_max(full.min, pos2(pic.min.x, full.max.y)),
                Rect::from_min_max(pos2(pic.max.x, full.min.y), full.max),
                Rect::from_min_max(full.min, pos2(full.max.x, pic.min.y)),
                Rect::from_min_max(pos2(full.min.x, pic.max.y), full.max),
            ] {
                if bar.is_positive() {
                    p.rect_filled(bar, 0.0, BARS);
                }
            }
            if s.grid {
                let line = egui::Stroke::new(1.0, Color32::from_white_alpha(110));
                for t in [1.0 / 3.0, 2.0 / 3.0] {
                    p.vline(egui::lerp(pic.x_range(), t), pic.y_range(), line);
                    p.hline(pic.x_range(), egui::lerp(pic.y_range(), t), line);
                }
            }
        }
        None => {
            p.rect_filled(full, 0.0, BARS);
        }
    }

    // Behind everything else: closes what is open, else toggles the buttons.
    if ui
        .interact(full, tool_id("picture"), Sense::click())
        .clicked()
    {
        if state.menu || state.popup.is_some() {
            state.menu = false;
            state.popup = None;
        } else {
            state.hide_controls = !state.hide_controls && st.permission;
        }
        ui.ctx().request_repaint();
    }

    // Clear of the camera cutout and any visible system bars.
    let safe = ui.ctx().content_rect().intersect(full).shrink(MARGIN);
    let landscape = full.width() > full.height();
    let reserved = if state.stopped {
        64.0
    } else if state.hide_controls || state.menu {
        0.0
    } else {
        172.0
    };
    status(
        ui,
        Rect::from_min_size(safe.min, vec2((safe.width() - reserved).max(0.0), ROW)),
        st,
        state.stopped,
    );

    if !st.permission {
        let r = Rect::from_center_size(safe.center(), vec2(240.0, 52.0));
        if ui
            .put(r, egui::Button::new("Allow camera access"))
            .clicked()
        {
            out.request_permission = true;
        }
        return out;
    }
    if state.menu {
        sheet(ui, full, safe, landscape, st, s, state);
        return out;
    }
    if let Some(e) = st.error {
        let at = pos2(safe.center().x, safe.min.y + ROW + 8.0);
        message(ui, at, Align2::CENTER_TOP, safe.width(), WARN, e);
    }
    if state.stopped {
        message(
            ui,
            safe.center(),
            Align2::CENTER_CENTER,
            safe.width(),
            Color32::WHITE,
            "Camera off. Tap START to stream again.",
        );
    }
    if state.hide_controls && !state.stopped {
        return out;
    }

    // Top right, from the corner inwards.
    let mut right = safe.max.x;
    let mut top = |w: f32| {
        right -= w;
        Rect::from_min_size(pos2(right, safe.min.y), vec2(w, ROW))
    };
    let label = if state.stopped { "START" } else { "STOP" };
    if tool(
        ui,
        "stop",
        top(64.0),
        true,
        state.stopped,
        Face::Text(label),
    ) {
        state.stopped = !state.stopped;
        state.popup = None;
        s.torch = false;
        ui.ctx().request_repaint();
    }
    if state.stopped {
        return out;
    }
    if tool(ui, "dim", top(56.0), true, false, Face::Text("DIM")) {
        state.dimmed = true;
        state.popup = None;
        ui.ctx().request_repaint();
    }
    if tool(ui, "menu", top(52.0), true, false, Face::Text("•••")) {
        state.menu = true;
        state.popup = None;
        ui.ctx().request_repaint();
    }

    bottom_row(ui, safe, landscape, st, s, state, &mut out);
    out
}

fn bottom_row(
    ui: &mut egui::Ui,
    safe: Rect,
    landscape: bool,
    st: &Status,
    s: &mut Settings,
    state: &mut UiState,
    out: &mut UiResult,
) {
    const ZOOM: f32 = 92.0;
    let cam = resolve_camera(st.cameras, &s.camera);
    let pic = cam.map(|c| c.picture.clone()).unwrap_or_default();
    let row = Rect::from_min_max(pos2(safe.min.x, safe.max.y - ROW), safe.max);
    // Portrait has no room beside the tools: zoom goes above them.
    let zoom_row = if landscape {
        row
    } else {
        row.translate(vec2(0.0, -ROW))
    };
    let tools_w = if landscape {
        row.width() - ZOOM - MARGIN
    } else {
        row.width()
    };
    let cell_w = (tools_w / 8.0).min(76.0);
    // Centred in portrait, from the left corner in landscape.
    let x0 = if landscape {
        row.min.x
    } else {
        row.center().x - cell_w * 4.0
    };
    let cell =
        |i: usize| Rect::from_min_size(pos2(x0 + cell_w * i as f32, row.min.y), vec2(cell_w, ROW));

    if tool(
        ui,
        "flip",
        cell(0),
        st.cameras.len() > 1,
        false,
        Face::Icon(Icon::Flip),
    ) {
        let i = st.cameras.iter().position(|c| Some(c) == cam).unwrap_or(0);
        s.camera = st.cameras[(i + 1) % st.cameras.len()].id.clone();
        s.zoom = 100;
        state.popup = None;
    }
    if tool(
        ui,
        "torch",
        cell(1),
        pic.torch,
        s.torch,
        Face::Icon(Icon::Bolt),
    ) {
        s.torch = !s.torch;
    }

    let open = state.popup;
    let mut toggle = None;
    let mut button = |ui: &egui::Ui, name, rect, enabled, changed: bool, kind, face| {
        if tool(ui, name, rect, enabled, changed || open == Some(kind), face) {
            toggle = Some(kind);
        }
    };
    let wb = WHITE_BALANCE
        .iter()
        .find(|w| w.0 == s.wb && s.wb != WB_AUTO)
        .map(|w| w.1);
    let face = wb.map_or(Face::Text("AWB"), |name| Face::TextValue("WB", name));
    button(
        ui,
        "wb",
        cell(2),
        pic.wb.len() > 1,
        false,
        Popup::WhiteBalance,
        face,
    );
    let ev = ev_label(s.ev);
    button(
        ui,
        "ev",
        cell(3),
        pic.ev.0 < pic.ev.1,
        false,
        Popup::Exposure,
        Face::TextValue("EV", &ev),
    );
    let af = if s.af_hold { "AF-S" } else { "AF-C" };
    button(
        ui,
        "af",
        cell(4),
        pic.af,
        false,
        Popup::Focus,
        Face::Text(if pic.af { af } else { "AF" }),
    );
    let face = Face::IconValue(Icon::Rotate, orientation_label(s.orientation));
    button(ui, "rotation", cell(5), true, false, Popup::Rotation, face);
    button(
        ui,
        "aspect",
        cell(6),
        true,
        false,
        Popup::Aspect,
        Face::Text(s.aspect.label()),
    );
    let res = format!("{}p", s.res);
    button(
        ui,
        "resolution",
        cell(7),
        true,
        false,
        Popup::Resolution,
        Face::Text(&res),
    );

    let zoom = Rect::from_min_max(pos2(zoom_row.max.x - ZOOM, zoom_row.min.y), zoom_row.max);
    if hit(ui, "zoom", zoom, pic.max_zoom > 100) {
        toggle = Some(Popup::Zoom);
    }
    let color = match (pic.max_zoom > 100, open == Some(Popup::Zoom)) {
        (false, _) => OFF,
        (true, true) => ACCENT,
        (true, false) => Color32::WHITE,
    };
    let c = zoom.center();
    text(
        ui.painter(),
        c - vec2(6.0, 0.0),
        Align2::RIGHT_CENTER,
        16.0,
        color,
        &zoom_label(s.zoom),
    );
    icon(ui.painter(), Icon::Zoom, c + vec2(20.0, 0.0), 26.0, color);

    if let Some(kind) = open {
        let area = Rect::from_min_size(
            pos2(safe.min.x, zoom_row.min.y - ROW - 4.0),
            vec2(safe.width(), ROW),
        );
        let (close, focus) = popup_strip(ui, area, kind, cam, s);
        out.focus = focus;
        if close {
            state.popup = None;
        }
    }
    if let Some(kind) = toggle {
        state.popup = (open != Some(kind)).then_some(kind);
        ui.ctx().request_repaint();
    }
}

/// The settings sheet: right side in landscape, bottom part in portrait.
fn sheet(
    ui: &mut egui::Ui,
    full: Rect,
    safe: Rect,
    landscape: bool,
    st: &Status,
    s: &mut Settings,
    state: &mut UiState,
) {
    let mut rect = full;
    if landscape {
        rect.min.x = safe.max.x - (safe.width() * 0.45).clamp(280.0, 380.0);
    } else {
        rect.min.y = safe.max.y - (safe.height() * 0.6).clamp(300.0, 560.0);
    }
    ui.interact(rect, tool_id("sheet"), Sense::click_and_drag());
    ui.painter()
        .rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(20, 20, 24, 240));
    let inner = rect.shrink(12.0).intersect(safe);
    let (head, body) = inner.split_top_bottom_at_y(inner.min.y + 40.0);
    text(
        ui.painter(),
        head.left_center(),
        Align2::LEFT_CENTER,
        18.0,
        Color32::WHITE,
        "Settings",
    );
    let close = Rect::from_min_max(pos2(head.max.x - 48.0, head.min.y), head.max);
    if tool(ui, "close", close, true, false, Face::Icon(Icon::Close)) {
        state.menu = false;
        ui.ctx().request_repaint();
    }
    ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
        // Drag scrolling is on by default only after egui has seen a Touch
        // event, and the app feeds it plain pointer events.
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .scroll_source(egui::scroll_area::ScrollSource::ALL)
            .show(ui, |ui| menu(ui, st, s));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::PictureCaps;
    use egui::{Event, Vec2};

    const LANDSCAPE: Vec2 = vec2(800.0, 360.0);
    const PORTRAIT: Vec2 = vec2(360.0, 800.0);

    /// Drives the UI like the app does: pointer events only, one pass at a time.
    struct Phone {
        ctx: egui::Context,
        size: Vec2,
        cams: Vec<CamCaps>,
        permission: bool,
        settings: Settings,
        state: UiState,
        time: f64,
        insets: egui::epaint::MarginF32,
        out: UiResult,
        asked: bool,
        focused: bool,
        /// Every text drawn in the last pass, with its visible rect.
        texts: Vec<(String, Rect)>,
        shapes: usize,
    }

    impl Phone {
        fn new(size: Vec2) -> Self {
            let ctx = egui::Context::default();
            setup_style(&ctx, None);
            let sizes = vec![
                (1920, 1440),
                (1920, 1080),
                (1440, 1080),
                (1280, 720),
                (1080, 1080),
                (640, 480),
            ];
            let back = PictureCaps {
                torch: true,
                af: true,
                wb: (0..=8).collect(),
                ev: (-20, 20),
                max_zoom: 1000,
            };
            let front = PictureCaps {
                torch: false,
                af: false,
                max_zoom: 100,
                ..back.clone()
            };
            let cam = |id: &str, facing, fps: Vec<u32>| CamCaps {
                picture: if facing == "front" {
                    front.clone()
                } else {
                    back.clone()
                },
                id: id.into(),
                facing,
                sizes_at_fps: vec![sizes.clone(); fps.len()],
                fps,
            };
            let mut p = Self {
                ctx,
                size,
                cams: vec![
                    cam("0", "back", vec![10, 15, 20, 24, 30]),
                    cam("2", "back", vec![30]),
                    cam("1", "front", vec![15, 30]),
                ],
                permission: true,
                settings: Settings {
                    camera: "0".into(),
                    ..Default::default()
                },
                state: UiState::default(),
                time: 0.0,
                insets: Default::default(),
                out: UiResult::default(),
                asked: false,
                focused: false,
                texts: Vec::new(),
                shapes: 0,
            };
            p.pass(vec![]);
            p.pass(vec![]);
            p
        }

        fn pass(&mut self, events: Vec<Event>) {
            self.time += 1.0 / 60.0;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
                time: Some(self.time),
                safe_area_insets: Some(egui::SafeAreaInsets(self.insets)),
                events,
                ..Default::default()
            };
            let st = Status {
                permission: self.permission,
                cameras: &self.cams,
                out_size: Some(if self.size.x > self.size.y {
                    (1920, 1080)
                } else {
                    (1080, 1920)
                }),
                error: None,
                addresses: &[],
                streaming: Some(("192.168.100.123", 12.0)),
            };
            let mut res = None;
            let mut o = self.ctx.run_ui(input, |ui| {
                res = Some(draw(ui, &st, &mut self.settings, &mut self.state))
            });
            self.out = res.unwrap();
            self.asked |= self.out.request_permission;
            self.focused |= self.out.focus;
            self.texts.clear();
            self.shapes = o
                .shapes
                .iter()
                .filter(|s| s.shape != egui::Shape::Noop)
                .count();
            for s in &o.shapes {
                if let egui::Shape::Text(t) = &s.shape {
                    let r = t.visual_bounding_rect().intersect(s.clip_rect);
                    self.texts.push((t.galley.text().to_owned(), r));
                }
            }
            o.textures_delta.clear();
        }

        /// Position of a label that is fully scrolled into view.
        fn find(&self, text: &str) -> Option<Pos2> {
            let r = self.texts.iter().find(|(t, _)| t == text)?.1;
            (r.height() > 6.0 && r.width() > 6.0).then(|| r.center())
        }

        fn button(pos: Pos2, pressed: bool) -> Event {
            Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            }
        }

        fn tap_at(&mut self, p: Pos2, one_pass: bool) {
            let mut down = vec![Event::PointerMoved(p), Self::button(p, true)];
            let up = [
                Event::PointerMoved(p),
                Self::button(p, false),
                Event::PointerGone,
            ];
            if one_pass {
                down.extend(up);
                self.pass(down);
            } else {
                self.pass(down);
                self.pass(up.to_vec());
            }
            self.pass(vec![]);
        }

        fn tap(&mut self, text: &str) {
            let p = self
                .find(text)
                .unwrap_or_else(|| panic!("{text:?} not visible"));
            self.tap_at(p, false);
        }

        /// Where an overlay button is, if it was shown in the last pass.
        fn button_rect(&self, name: &str) -> Option<Rect> {
            self.ctx.read_response(tool_id(name)).map(|r| r.rect)
        }

        /// Taps an overlay button (by id: most of them show an icon).
        fn press(&mut self, name: &str) {
            let r = self
                .button_rect(name)
                .unwrap_or_else(|| panic!("no button {name:?}"));
            self.tap_at(r.center(), false);
        }

        /// Opens a strip and taps one of its options.
        fn choose(&mut self, button: &str, option: &str) {
            self.press(button);
            self.press(option);
        }

        fn drag(&mut self, from: Pos2, by: Vec2) {
            self.pass(vec![Event::PointerMoved(from), Self::button(from, true)]);
            for i in 1..=10 {
                self.pass(vec![Event::PointerMoved(from + by * (i as f32 / 10.0))]);
            }
            let end = from + by;
            self.pass(vec![Self::button(end, false), Event::PointerGone]);
            for _ in 0..90 {
                self.pass(vec![]); // let the fling settle
            }
        }
    }

    #[test]
    fn main_settings_are_two_taps_away() {
        for size in [LANDSCAPE, PORTRAIT] {
            let mut p = Phone::new(size);
            for (label, o) in [
                ("Auto", Orientation::Auto),
                ("Portrait", Orientation::Portrait),
                ("Landscape", Orientation::Landscape),
            ] {
                p.choose("rotation", label);
                assert_eq!(p.settings.orientation, o, "{size:?}");
                assert_eq!(p.state.popup, None);
            }
            for a in Aspect::ALL {
                p.choose("aspect", a.label());
                assert_eq!(p.settings.aspect, a);
            }
            p.choose("aspect", "16:9");
            p.choose("resolution", "720p");
            assert_eq!(p.settings.res, 720);
            p.choose("resolution", "1440p"); // greyed out: no such size
            assert_eq!(
                (p.settings.res, p.state.popup),
                (720, Some(Popup::Resolution))
            );
            for id in ["2", "1", "0"] {
                p.press("flip");
                assert_eq!(p.settings.camera, id);
            }
        }
    }

    #[test]
    fn picture_controls() {
        for size in [LANDSCAPE, PORTRAIT] {
            let mut p = Phone::new(size);
            p.press("torch");
            assert!(p.settings.torch);
            p.press("torch");
            assert!(!p.settings.torch);
            p.choose("wb", "Daylight");
            assert_eq!(p.settings.wb, 5);
            p.choose("af", "Focus once, then hold");
            assert!(p.settings.af_hold && p.focused);
            p.focused = false;
            p.press("Focus once, then hold"); // still open: focus again
            assert!(p.settings.af_hold && p.focused);
            p.press("Continuous");
            assert!(!p.settings.af_hold && p.state.popup.is_none());

            p.press("ev");
            let strip = p.button_rect("strip").unwrap();
            p.drag(strip.center(), vec2(60.0, 0.0));
            assert!(p.settings.ev > 2, "{}", p.settings.ev);
            p.press("reset");
            assert_eq!(p.settings.ev, 0);
            p.press("zoom");
            p.drag(p.button_rect("strip").unwrap().center(), vec2(60.0, 0.0));
            assert!(p.settings.zoom > 200, "{}", p.settings.zoom);
            p.press("reset");
            assert_eq!(p.settings.zoom, 100);
        }
    }

    /// The front camera has no light, focus or zoom here.
    #[test]
    fn missing_controls_do_nothing() {
        let mut p = Phone::new(LANDSCAPE);
        p.settings.camera = "1".into();
        p.pass(vec![]);
        for name in ["torch", "af", "zoom"] {
            p.press(name);
        }
        assert!(!p.settings.torch && p.state.popup.is_none() && !p.state.hide_controls);
    }

    #[test]
    fn buttons_are_big_enough_apart_and_inside_the_safe_area() {
        const NAMES: [&str; 12] = [
            "menu",
            "dim",
            "stop",
            "flip",
            "torch",
            "wb",
            "ev",
            "af",
            "rotation",
            "aspect",
            "resolution",
            "zoom",
        ];
        for size in [LANDSCAPE, PORTRAIT] {
            let mut p = Phone::new(size);
            p.insets = egui::epaint::MarginF32 {
                left: 42.0,
                right: 47.0,
                top: 0.0,
                bottom: 0.0,
            };
            if size == PORTRAIT {
                p.insets = egui::epaint::MarginF32 {
                    left: 0.0,
                    right: 0.0,
                    top: 42.0,
                    bottom: 47.0,
                };
            }
            p.pass(vec![]);
            p.pass(vec![]);
            let safe = Rect::from_min_size(Pos2::ZERO, size) - p.insets;
            let rects = NAMES.map(|n| p.button_rect(n).unwrap());
            for (i, r) in rects.iter().enumerate() {
                assert!(
                    safe.contains_rect(*r),
                    "{} {r:?} outside {safe:?}",
                    NAMES[i]
                );
                assert!(
                    r.width() >= 40.0 && r.height() >= 44.0,
                    "{} {r:?}",
                    NAMES[i]
                );
                for (j, o) in rects.iter().enumerate().skip(i + 1) {
                    let both = r.intersect(*o);
                    assert!(
                        both.width() < 0.5 || both.height() < 0.5,
                        "{} overlaps {}",
                        NAMES[i],
                        NAMES[j]
                    );
                }
            }
        }
    }

    /// The picture keeps its shape and uses the whole screen.
    #[test]
    fn picture_fits_the_screen() {
        let pic = |size| Phone::new(size).out.picture.unwrap();
        let (l, p) = (pic(LANDSCAPE), pic(PORTRAIT));
        assert!(
            (l.height() - 360.0).abs() < 1.0 && (l.width() - 640.0).abs() < 1.0,
            "{l:?}"
        );
        assert!(
            (p.width() - 360.0).abs() < 1.0 && (p.height() - 640.0).abs() < 1.0,
            "{p:?}"
        );
        assert!((l.center() - pos2(400.0, 180.0)).length() < 1.0);
    }

    #[test]
    fn quick_tap_in_one_pass() {
        let mut p = Phone::new(LANDSCAPE);
        p.press("aspect");
        let at = p.button_rect("4:3").unwrap().center();
        p.tap_at(at, true);
        assert_eq!(p.settings.aspect, Aspect::R4x3);
    }

    #[test]
    fn portrait_status_leaves_room_for_controls() {
        let p = Phone::new(PORTRAIT);
        let left = p.button_rect("menu").unwrap().left();
        assert!(p.find("12.0 Mbit/s").is_some());
        for (label, rect) in &p.texts {
            if label.contains("Mbit/s") || label.starts_with("LIVE") {
                assert!(rect.right() <= left);
            }
        }
    }

    #[test]
    fn dim_is_black_and_the_next_tap_only_restores() {
        for name in ["torch", "stop", "flip", "menu"] {
            for one_pass in [false, true] {
                let mut p = Phone::new(LANDSCAPE);
                let at = p.button_rect(name).unwrap().center();
                p.press("dim");
                assert!(p.state.dimmed && p.out.picture.is_none());
                assert!(p.shapes == 0, "{} shapes drawn while dimmed", p.shapes);
                let before = p.settings.clone();
                p.tap_at(at, one_pass);
                assert!(
                    !p.state.dimmed && p.out.picture.is_some() && p.button_rect("dim").is_some()
                );
                assert!(
                    p.settings == before && !p.state.stopped && !p.state.menu,
                    "{name} was hit"
                );
            }
        }
    }

    /// A slow press isn't a "click" to egui, but must restore the picture too.
    #[test]
    fn long_press_restores_from_dim() {
        let mut p = Phone::new(PORTRAIT);
        p.press("dim");
        let at = pos2(100.0, 300.0);
        p.pass(vec![Event::PointerMoved(at), Phone::button(at, true)]);
        for _ in 0..180 {
            p.pass(vec![]);
        }
        assert!(p.state.dimmed);
        p.pass(vec![Phone::button(at, false), Event::PointerGone]);
        assert!(!p.state.dimmed);
    }

    #[test]
    fn stop_and_start() {
        let mut p = Phone::new(PORTRAIT);
        p.press("torch");
        p.press("stop");
        assert!(p.state.stopped && p.out.picture.is_none() && !p.settings.torch);
        assert!(p.find("START").is_some() && p.find("STOP").is_none());
        p.press("stop");
        assert!(!p.state.stopped && p.out.picture.is_some());
    }

    #[test]
    fn sheet_scrolls_to_the_rest() {
        for size in [LANDSCAPE, PORTRAIT] {
            let mut p = Phone::new(size);
            p.press("menu");
            p.tap("4:3");
            assert_eq!(p.settings.aspect, Aspect::R4x3);
            let before = p.settings.clone();
            // Starts on a button: must scroll, not press it.
            let from = p.find("1080p").unwrap();
            p.drag(from, vec2(0.0, -320.0));
            assert_eq!(p.settings, before);
            p.tap("Mirror");
            assert!(p.settings.mirror, "{size:?}");
            p.tap("Grid lines");
            assert!(!p.settings.grid && p.state.menu);
            p.press("close");
            assert!(!p.state.menu);
        }
    }

    #[test]
    fn picture_tap_closes_or_toggles() {
        let mut p = Phone::new(LANDSCAPE);
        let middle = pos2(300.0, 150.0);
        for open in ["menu", "wb"] {
            p.press(open);
            p.tap_at(middle, false);
            assert!(!p.state.menu && p.state.popup.is_none() && !p.state.hide_controls);
        }
        p.tap_at(middle, false);
        assert!(p.state.hide_controls && p.find("STOP").is_none());
        p.tap_at(middle, false);
        assert!(p.find("STOP").is_some());
    }

    #[test]
    fn permission_button() {
        let mut p = Phone::new(PORTRAIT);
        p.permission = false;
        p.pass(vec![]);
        p.pass(vec![]);
        p.tap("Allow camera access");
        assert!(p.asked);
    }

    /// A character missing from the bundled fonts shows as an empty box.
    #[test]
    fn glyphs_exist() {
        let mut p = Phone::new(PORTRAIT);
        let mut texts = p.texts.clone();
        for open in [
            "wb",
            "ev",
            "af",
            "rotation",
            "aspect",
            "resolution",
            "zoom",
            "menu",
        ] {
            p.press(open);
            texts.append(&mut p.texts.clone());
        }
        let font = FontId::proportional(16.0);
        for (text, _) in &texts {
            for c in text.chars().filter(|c| !c.is_whitespace()) {
                assert!(
                    p.ctx.fonts_mut(|f| f.has_glyph(&font, c)),
                    "no glyph for {c:?} in {text:?}"
                );
            }
        }
    }
}
