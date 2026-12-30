//! Video recording UX: options on the capture bar (microphone, system audio, webcam, cursor),
//! area pick through the capture overlay, a 3-2-1 countdown, and a floating always-on-top toolbar
//! (hidden from the capture itself) with the timer, pause/resume, stop and a webcam preview.

use crate::icons::{self, Icon};
use crate::theme::{self, BORDER, MUTED, SURFACE, SURFACE2, SURFACE3, TEXT};
use crate::{UiApp, default_output_in};
use eframe::egui::{
    self, Color32, CursorIcon, Pos2, Rect, Sense, Stroke, Vec2, ViewportBuilder, ViewportId,
};
use screenit_geom::Rect as IRect;
use screenit_i18n::t;
use serde_json::json;
use std::time::{Duration, Instant};

pub(crate) const TOOLBAR_TITLE: &str = "screenIt recording";
const FRAME_TITLES: [&str; 4] = [
    "screenIt record frame 1",
    "screenIt record frame 2",
    "screenIt record frame 3",
    "screenIt record frame 4",
];
/// Thickness of each side of the recording frame, in logical points.
const FRAME_PT: f32 = 8.0;
pub(crate) const REC_RED: Color32 = theme::DANGER;
const COLLAPSED_W: f32 = 208.0;
const COLLAPSED_H: f32 = 48.0;
const WAITING_W: f32 = 500.0;
const COUNTDOWN: Duration = Duration::from_secs(3);
const BAR_H: f32 = 64.0;

/// What goes into the next recording; toggled on the capture bar.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RecOptions {
    pub mic: bool,
    pub system: bool,
    pub webcam: bool,
    pub cursor: bool,
    /// Keep an event log beside the video for auto-polish.
    pub polish: bool,
}

impl Default for RecOptions {
    fn default() -> Self {
        Self {
            mic: true,
            system: true,
            webcam: false,
            cursor: true,
            polish: false,
        }
    }
}

pub(crate) struct RecUi {
    region: IRect,
    screen: IRect,
    /// Still counting down until this instant; `None` once the recorder runs.
    countdown_end: Option<Instant>,
    /// Area picked, waiting for the user to press Start before the countdown runs.
    waiting: bool,
    /// The monitor the toolbar lives on (the area may span several).
    bar_screen: IRect,
    /// Where the bar was last placed automatically (physical px).
    bar_pos: Option<(i32, i32)>,
    /// The user dragged the bar, so it stays where they put it.
    bar_user: bool,
    /// Fixed toolkit position; all later moves are native so mixed scaling cannot fight them.
    bar_init: Option<(i32, i32)>,
    /// Dragging: pointer and bar position (physical px) when the drag began.
    drag: Option<((i32, i32), (i32, i32))>,
    /// Small bar (timer and Stop only) that stays out of the way of the mouse.
    collapsed: bool,
    opts: RecOptions,
    output: String,
    paused: bool,
    elapsed_ms: u64,
    cam_tex: Option<egui::TextureHandle>,
    cam_at: Instant,
    last_poll: Instant,
    excluded: bool,
    frame_excluded: bool,
}

enum Action {
    None,
    Pause,
    Resume,
    Stop,
    Cancel,
    Start,
    DragStart,
    DragEnd,
    ToggleCollapse,
    ToggleMic,
    ToggleSystem,
}

/// Toolbar placement (physical px): centred under the area, else above it, else inside its
/// bottom edge (the toolbar is excluded from capture, so overlapping the area is harmless).
pub(crate) fn toolbar_pos(region: IRect, screen: IRect, w: i32, h: i32) -> (i32, i32) {
    let gap = 12;
    let x = (region.x + region.w as i32 / 2 - w / 2)
        .clamp(screen.x, (screen.x + screen.w as i32 - w).max(screen.x));
    let below = region.y + region.h as i32 + gap;
    let above = region.y - gap - h;
    let y = if below + h <= screen.y + screen.h as i32 {
        below
    } else if above >= screen.y {
        above
    } else {
        let bottom = (region.y + region.h as i32).min(screen.y + screen.h as i32);
        (bottom - h - 2 * gap).max(screen.y)
    };
    (x, y)
}

/// Where the bar goes this frame (physical px): following the pointer while dragged, where the
/// user left it, or next to the recording area.
fn bar_target(r: &mut RecUi, bw: i32, bh: i32) -> (i32, i32) {
    if r.drag.is_some() && !screenit_platform::input::left_button_down() {
        r.drag = None;
    }
    let dragged = r.drag.and_then(|(c0, o0)| {
        screenit_platform::window::cursor_pos().map(|c| (o0.0 + c.0 - c0.0, o0.1 + c.1 - c0.1))
    });
    match (dragged, r.bar_pos) {
        (Some(p), _) => p,
        (None, Some(p)) if r.bar_user => p,
        _ => toolbar_pos(r.region, r.bar_screen, bw, bh),
    }
}

fn fmt_time(ms: u64) -> String {
    let s = ms / 1000;
    format!("{:02}:{:02}", s / 60, s % 60)
}

impl UiApp {
    pub(crate) fn is_recording(&self) -> bool {
        self.recording.is_some()
    }

    /// The overlay picked `rect` (physical px) for recording: clamp it and start the countdown.
    pub(crate) fn begin_record(
        &mut self,
        ctx: &egui::Context,
        rect: IRect,
        screen: IRect,
        bar_screen: IRect,
    ) {
        let Some(region) = rect.intersect(&screen).filter(|r| r.w >= 16 && r.h >= 16) else {
            self.status = "That area is too small to record".into();
            self.settle_after_capture();
            return;
        };
        if self.rec_opts.webcam {
            // Open the camera during the countdown so the first frames are ready.
            if let Some(cam) = &self.session.services.camera {
                let _ = cam.frame();
            }
        }
        let out_dir = crate::recording_staging_dir();
        self.recording = Some(RecUi {
            region,
            screen,
            countdown_end: Some(Instant::now() + COUNTDOWN),
            waiting: true,
            bar_screen,
            bar_pos: None,
            bar_user: false,
            bar_init: None,
            drag: None,
            collapsed: false,
            opts: self.rec_opts,
            output: default_output_in(&out_dir, "mp4"),
            paused: false,
            elapsed_ms: 0,
            cam_tex: None,
            cam_at: Instant::now(),
            last_poll: Instant::now(),
            excluded: false,
            frame_excluded: false,
        });
        ctx.request_repaint();
    }

    fn start_recorder(&mut self) -> Result<(), String> {
        let Some(r) = &self.recording else {
            return Err("no recording".into());
        };
        let mut p = json!({
            "x": r.region.x, "y": r.region.y, "w": r.region.w, "h": r.region.h,
            "output": r.output,
            "fps": self.session.settings.recording.fps,
            "codec": self.session.settings.recording.codec,
            "system_audio": r.opts.system,
            "cursor_highlight": r.opts.cursor,
            "click_ripples": r.opts.cursor,
            "event_log": r.opts.polish,
            "webcam": r.opts.webcam,
        });
        if r.opts.mic {
            p["mic"] = json!("default");
        }
        self.session
            .dispatch("record.start", &p)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub(crate) fn end_recording(&mut self, ctx: &egui::Context, keep: bool) {
        let started = self
            .recording
            .as_ref()
            .is_some_and(|r| r.countdown_end.is_none());
        let webcam = self.recording.as_ref().is_some_and(|r| r.opts.webcam);
        let staged_path = self.recording.as_ref().map(|r| r.output.clone());
        self.recording = None;
        if started {
            match self.session.dispatch("record.stop", &json!({})) {
                Ok(v) if keep => {
                    let res = &v["result"];
                    let path = res["path"].as_str().unwrap_or_default().to_string();
                    if path.is_empty() {
                        self.status = "Recording returned no output path.".into();
                        self.restore_window(ctx);
                        return;
                    }
                    let ms = res["duration_ms"].as_u64().unwrap_or(0);
                    let audio = if res["has_audio"].as_bool() == Some(true) {
                        " with audio"
                    } else {
                        ""
                    };
                    self.last_saved = None;
                    self.lib_cache.2 = None;
                    self.recent_cache.1 = None;
                    if self.video_editor.has_unsaved_edits() {
                        let entry = json!({
                            "id": 0,
                            "kind": "video",
                            "path": path,
                            "title": path,
                        });
                        self.unsaved_action = Some(crate::UnsavedAction::OpenEntry(0, vec![entry]));
                    } else {
                        self.open_video_in_editor(ctx, &path, Some(ms));
                    }
                    self.status = format!(
                        "Recorded {}{audio} — cut with handles, Export MP4 to save",
                        fmt_time(ms)
                    );
                }
                Ok(_) => {
                    if let Some(p) = staged_path {
                        let _ = std::fs::remove_file(format!("{p}.events.json"));
                        let _ = std::fs::remove_file(p);
                    }
                }
                Err(e) => self.status = format!("record.stop: {e}"),
            }
        } else {
            if let Some(p) = staged_path {
                let _ = std::fs::remove_file(format!("{p}.events.json"));
                let _ = std::fs::remove_file(p);
            }
            self.status = "Recording cancelled".into();
            if webcam {
                if let Some(cam) = &self.session.services.camera {
                    cam.stop();
                }
            }
        }
        self.restore_window(ctx);
    }

    /// Drive the countdown / recorder and show the floating toolbar. Called every frame.
    pub(crate) fn drive_recording(&mut self, ctx: &egui::Context) {
        let (due, should_poll) = match &self.recording {
            Some(r) => (
                !r.waiting && r.countdown_end.is_some_and(|t| Instant::now() >= t),
                r.last_poll.elapsed() >= Duration::from_millis(250),
            ),
            None => return,
        };
        if due {
            match self.start_recorder() {
                Ok(()) => {
                    if let Some(r) = &mut self.recording {
                        r.countdown_end = None;
                    }
                }
                Err(e) => {
                    if let Some(r) = &mut self.recording {
                        let p = r.output.clone();
                        let _ = std::fs::remove_file(format!("{p}.events.json"));
                        let _ = std::fs::remove_file(p);
                    }
                    self.recording = None;
                    self.status = format!("Could not start recording: {e}");
                    if let Some(cam) = &self.session.services.camera {
                        cam.stop();
                    }
                    self.restore_window(ctx);
                    return;
                }
            }
        }
        let status = if should_poll {
            self.session.dispatch("record.status", &json!({})).ok()
        } else {
            None
        };
        let cam = self.session.services.camera.clone();
        let Some(r) = &mut self.recording else {
            return;
        };
        if let Some(s) = status {
            r.last_poll = Instant::now();
            r.elapsed_ms = s["elapsed_ms"].as_u64().unwrap_or(r.elapsed_ms);
            r.paused = s["state"].as_str() == Some("paused");
        }
        if r.opts.webcam && r.cam_at.elapsed() >= Duration::from_millis(66) {
            r.cam_at = Instant::now();
            if let Some(f) = cam.as_ref().and_then(|c| c.frame()) {
                let ci = egui::ColorImage::from_rgba_unmultiplied(
                    [f.width() as usize, f.height() as usize],
                    f.data(),
                );
                match &mut r.cam_tex {
                    Some(t) => t.set(ci, egui::TextureOptions::LINEAR),
                    None => {
                        r.cam_tex =
                            Some(ctx.load_texture("rec-cam", ci, egui::TextureOptions::LINEAR))
                    }
                }
            }
        }

        let (region, screen) = (r.region, r.screen);
        let drag = show_frame(ctx, region, screen);
        let moved = if drag != Vec2::ZERO {
            let ppp = ctx.pixels_per_point().max(0.1);
            let next = moved_region(
                region,
                screen,
                (drag.x * ppp).round() as i32,
                (drag.y * ppp).round() as i32,
            );
            if next != region {
                let live = r.countdown_end.is_none();
                r.region = next;
                live.then_some((next.x, next.y))
            } else {
                None
            }
        } else {
            None
        };
        if !r.frame_excluded {
            r.frame_excluded = FRAME_TITLES
                .iter()
                .all(|title| screenit_platform::window::exclude_from_capture(title));
        }

        let ppp = ctx.pixels_per_point().max(0.1);
        let cam_pad = if r.opts.webcam && !r.collapsed {
            108.0
        } else {
            0.0
        };
        let (w, h) = if r.collapsed {
            (COLLAPSED_W, COLLAPSED_H)
        } else if r.waiting {
            (WAITING_W + cam_pad, BAR_H)
        } else {
            (360.0 + cam_pad, BAR_H)
        };
        let (bw, bh) = screenit_platform::window::size_of_titled(TOOLBAR_TITLE)
            .unwrap_or(((w * ppp) as i32, (h * ppp) as i32));
        let (px, py) = bar_target(r, bw, bh);
        let (ix, iy) = *r.bar_init.get_or_insert((px, py));
        let builder = ViewportBuilder::default()
            .with_title(TOOLBAR_TITLE)
            .with_decorations(false)
            .with_always_on_top()
            .with_taskbar(false)
            .with_resizable(false)
            .with_position(Pos2::new(ix as f32 / ppp, iy as f32 / ppp))
            .with_inner_size([w, h]);
        let mut action = Action::None;
        ctx.show_viewport_immediate(
            ViewportId::from_hash_of("scit-rec-toolbar"),
            builder,
            |ui, _| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(theme::BG))
                    .show(ui, |ui| action = toolbar(ui, r));
            },
        );
        // Physical pixels, so mixed-scale monitors cannot push the bar out of view.
        if let Some(at) = screenit_platform::window::place_bar(TOOLBAR_TITLE, w, h, (px, py)) {
            r.bar_pos = Some(at);
        }
        if !r.excluded {
            // SCREENIT_TOOLBAR_IN_CAPTURE=1 keeps the toolbar capturable (screenshots of the UI).
            r.excluded = std::env::var_os("SCREENIT_TOOLBAR_IN_CAPTURE").is_some()
                || screenit_platform::window::exclude_from_capture(TOOLBAR_TITLE);
        }
        let every = if r.drag.is_some() {
            16
        } else if r.countdown_end.is_some() && !r.waiting {
            50
        } else if r.opts.webcam {
            66
        } else {
            200
        };
        ctx.request_repaint_after(Duration::from_millis(every));
        if let Some((x, y)) = moved {
            let _ = self
                .session
                .dispatch("record.move", &json!({"x": x, "y": y}));
        }
        self.handle_recording_action(ctx, action);
    }

    fn handle_recording_action(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::None => {}
            Action::Pause => {
                self.run("record.pause", json!({}));
            }
            Action::Resume => {
                self.run("record.resume", json!({}));
            }
            Action::DragStart => {
                if let Some(r) = &mut self.recording {
                    r.drag = screenit_platform::window::cursor_pos().zip(r.bar_pos);
                    if r.drag.is_some() {
                        r.bar_user = true;
                    }
                }
            }
            Action::DragEnd => {
                if let Some(r) = &mut self.recording {
                    r.drag = None;
                }
            }
            Action::ToggleCollapse => {
                if let Some(r) = &mut self.recording {
                    r.collapsed = !r.collapsed;
                    ctx.request_repaint();
                }
            }
            Action::ToggleMic | Action::ToggleSystem => {
                let mic = matches!(action, Action::ToggleMic);
                self.toggle_rec_audio(ctx, mic);
            }
            Action::Start => {
                if let Some(r) = &mut self.recording {
                    r.waiting = false;
                    r.countdown_end = Some(Instant::now() + COUNTDOWN);
                }
            }
            Action::Stop => self.end_recording(ctx, true),
            Action::Cancel => self.end_recording(ctx, false),
        }
    }

    fn toggle_rec_audio(&mut self, ctx: &egui::Context, mic: bool) {
        if let Some(r) = &mut self.recording {
            if mic {
                r.opts.mic = !r.opts.mic;
                self.rec_opts.mic = r.opts.mic;
            } else {
                r.opts.system = !r.opts.system;
                self.rec_opts.system = r.opts.system;
            }
        }
        let mut s = self.session.settings.clone();
        s.recording.microphone = self.rec_opts.mic;
        s.recording.system_audio = self.rec_opts.system;
        let _ = self.session.replace_settings(s);
        ctx.request_repaint();
    }
}

/// Four solid bars around `region`: just outside it, or inside when that side is at the screen edge.
pub(crate) fn frame_bars(region: IRect, screen: IRect, thick: i32) -> [IRect; 4] {
    let t = thick.max(1);
    let right = screen.x + screen.w as i32;
    let bottom = screen.y + screen.h as i32;
    let along = |start: i32, len: i32, min: i32, max: i32| -> (i32, u32) {
        let a = start.max(min);
        let b = (start + len).min(max).max(a + 1);
        (a, (b - a) as u32)
    };
    let cross = |outside: i32, inside: i32, min: i32, max: i32| -> i32 {
        if outside >= min && outside + t <= max {
            outside
        } else {
            inside.clamp(min, (max - t).max(min))
        }
    };
    let (x, w) = along(region.x, region.w as i32, screen.x, right);
    let (y, h) = along(region.y, region.h as i32, screen.y, bottom);
    let top = cross(region.y - t, region.y, screen.y, bottom);
    let bot = cross(
        region.y + region.h as i32,
        region.y + region.h as i32 - t,
        screen.y,
        bottom,
    );
    let left = cross(region.x - t, region.x, screen.x, right);
    let right_x = cross(
        region.x + region.w as i32,
        region.x + region.w as i32 - t,
        screen.x,
        right,
    );
    [
        IRect::new(x, top, w, t as u32),
        IRect::new(x, bot, w, t as u32),
        IRect::new(left, y, t as u32, h),
        IRect::new(right_x, y, t as u32, h),
    ]
}

/// Shift the area by a drag, keeping its size and staying on the screen.
pub(crate) fn moved_region(region: IRect, screen: IRect, dx: i32, dy: i32) -> IRect {
    let clamp = |v: i32, min: i32, span: i32, limit: i32| {
        let max = min + limit - span;
        if max >= min { (v).clamp(min, max) } else { v }
    };
    IRect::new(
        clamp(region.x + dx, screen.x, region.w as i32, screen.w as i32),
        clamp(region.y + dy, screen.y, region.h as i32, screen.h as i32),
        region.w,
        region.h,
    )
}

/// The recording frame: four always-on-top bars in a solid colour. Dragging one moves the area.
/// Returns the drag since the last frame, in logical points.
fn show_frame(ctx: &egui::Context, region: IRect, screen: IRect) -> Vec2 {
    let ppp = ctx.pixels_per_point().max(0.1);
    let thick = (FRAME_PT * ppp).round().max(4.0) as i32;
    let bars = frame_bars(region, screen, thick);
    let mut drag = Vec2::ZERO;
    for (i, bar) in bars.iter().enumerate() {
        let builder = ViewportBuilder::default()
            .with_title(FRAME_TITLES[i])
            .with_decorations(false)
            .with_always_on_top()
            .with_taskbar(false)
            .with_resizable(false)
            .with_position(Pos2::new(bar.x as f32 / ppp, bar.y as f32 / ppp))
            .with_inner_size([bar.w as f32 / ppp, bar.h as f32 / ppp]);
        ctx.show_viewport_immediate(
            ViewportId::from_hash_of(("scit-rec-frame", i)),
            builder,
            |ui, _| {
                let resp = ui.interact(
                    ui.max_rect(),
                    ui.scope_id().with("move-frame"),
                    Sense::drag(),
                );
                if resp.dragged() {
                    drag += resp.drag_delta();
                    ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
                } else if resp.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::Grab);
                }
                ui.painter().rect_filled(ui.max_rect(), 0.0, REC_RED);
                resp.on_hover_text(t("rec.frame"));
            },
        );
    }
    drag
}

pub(crate) fn chip(ui: &mut egui::Ui, icon: Icon, label: &str, on: &mut bool) {
    let font = egui::FontId::proportional(12.0);
    let g = ui.painter().layout_no_wrap(label.to_owned(), font, TEXT);
    let size = Vec2::new(14.0 + 16.0 + 6.0 + g.size().x + 12.0, 28.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.clicked() {
        *on = !*on;
    }
    let p = ui.painter();
    let hovered = resp.hovered();
    let (fill, stroke, fg) = if *on {
        (
            if hovered {
                SURFACE3
            } else {
                theme::SELECTED_BG
            },
            theme::SELECTED_BORDER,
            TEXT,
        )
    } else {
        (if hovered { SURFACE3 } else { SURFACE2 }, BORDER, MUTED)
    };
    p.rect_filled(rect, 6.0, fill);
    p.rect_stroke(
        rect,
        6.0,
        Stroke::new(1.0, stroke),
        egui::StrokeKind::Inside,
    );
    let ir = Rect::from_center_size(
        Pos2::new(rect.min.x + 14.0 + 8.0, rect.center().y),
        Vec2::splat(15.0),
    );
    icons::paint(p, icon, ir, if *on { TEXT } else { fg });
    if !*on {
        p.line_segment([ir.left_bottom(), ir.right_top()], Stroke::new(1.6, MUTED));
    }
    p.galley(
        Pos2::new(ir.max.x + 6.0, rect.center().y - g.size().y / 2.0),
        g,
        fg,
    );
    resp.on_hover_text(if *on {
        format!("{label}: on")
    } else {
        format!("{label}: off")
    });
}

fn toolbar(ui: &mut egui::Ui, r: &RecUi) -> Action {
    let full = ui.max_rect();
    let p = ui.painter().clone();
    p.rect_filled(full, 0.0, SURFACE);
    p.rect_stroke(
        full,
        0.0,
        Stroke::new(1.0, BORDER),
        egui::StrokeKind::Inside,
    );
    // Drag the toolbar by its background.
    let bg = ui.interact(full, ui.scope_id().with("rec-drag"), Sense::drag());
    let mut action = Action::None;
    if bg.drag_started() {
        action = Action::DragStart;
    } else if bg.drag_stopped() || (r.drag.is_some() && !ui.input(|i| i.pointer.primary_down())) {
        action = Action::DragEnd;
    }
    let mut x = full.min.x + 12.0;
    let cy = full.center().y;
    if r.opts.webcam && !r.collapsed {
        let cam = Rect::from_min_size(Pos2::new(x, cy - 27.0), Vec2::new(96.0, 54.0));
        p.rect_filled(cam, 6.0, theme::CANVAS);
        if let Some(t) = &r.cam_tex {
            egui::Image::new((t.id(), cam.size()))
                .corner_radius(6.0)
                .paint_at(ui, cam);
        } else {
            icons::paint(&p, Icon::Camera, cam.shrink2(Vec2::new(36.0, 15.0)), MUTED);
        }
        x = cam.max.x + 12.0;
    }
    if r.waiting {
        let next = toolbar_waiting(ui, &p, full, x, cy, r);
        return if matches!(next, Action::None) {
            action
        } else {
            next
        };
    }
    if let Some(end) = r.countdown_end {
        let left = end
            .saturating_duration_since(Instant::now())
            .as_secs_f32()
            .ceil() as u32;
        let c = Pos2::new(x + 20.0, cy);
        p.circle_filled(c, 19.0, REC_RED.gamma_multiply(0.25));
        p.circle_stroke(c, 19.0, Stroke::new(2.0, REC_RED));
        p.text(
            c,
            egui::Align2::CENTER_CENTER,
            left.max(1).to_string(),
            egui::FontId::proportional(20.0),
            Color32::WHITE,
        );
        p.text(
            Pos2::new(x + 50.0, cy - 9.0),
            egui::Align2::LEFT_CENTER,
            "Recording starts…",
            egui::FontId::proportional(14.0),
            TEXT,
        );
        p.text(
            Pos2::new(x + 50.0, cy + 10.0),
            egui::Align2::LEFT_CENTER,
            format!("{} × {}", r.region.w, r.region.h),
            egui::FontId::proportional(11.5),
            MUTED,
        );
        let b = Rect::from_center_size(Pos2::new(full.max.x - 30.0, cy), Vec2::splat(36.0));
        if button(ui, b, Icon::Close, "Cancel", false).clicked() {
            action = Action::Cancel;
        }
        return action;
    }
    // Live: blinking dot + timer.
    let blink = r.paused || (r.elapsed_ms / 600) % 2 == 0;
    let dot = Pos2::new(x + 6.0, cy);
    let dot_r = if r.collapsed { 5.0 } else { 6.0 };
    if blink {
        p.circle_filled(dot, dot_r, if r.paused { MUTED } else { REC_RED });
    } else {
        p.circle_stroke(dot, dot_r, Stroke::new(1.5, REC_RED));
    }
    if r.collapsed {
        p.text(
            Pos2::new(x + 18.0, cy - 6.0),
            egui::Align2::LEFT_CENTER,
            fmt_time(r.elapsed_ms),
            egui::FontId::monospace(17.0),
            TEXT,
        );
        p.text(
            Pos2::new(x + 19.0, cy + 10.5),
            egui::Align2::LEFT_CENTER,
            if r.paused { "Paused" } else { "Recording" },
            egui::FontId::proportional(10.0),
            MUTED,
        );
        let stop = Rect::from_center_size(Pos2::new(full.max.x - 24.0, cy), Vec2::splat(32.0));
        let grow = Rect::from_center_size(Pos2::new(full.max.x - 62.0, cy), Vec2::splat(32.0));
        if button(ui, grow, Icon::Compact, "Show the full bar", false).clicked() {
            action = Action::ToggleCollapse;
        }
        if button(ui, stop, Icon::Stop, "Stop and open in the editor", true).clicked() {
            action = Action::Stop;
        }
        return action;
    }
    p.text(
        Pos2::new(x + 20.0, cy - 7.0),
        egui::Align2::LEFT_CENTER,
        fmt_time(r.elapsed_ms),
        egui::FontId::monospace(20.0),
        TEXT,
    );
    p.text(
        Pos2::new(x + 21.0, cy + 13.0),
        egui::Align2::LEFT_CENTER,
        if r.paused { "Paused" } else { "Recording" },
        egui::FontId::proportional(11.0),
        MUTED,
    );
    // Source indicators.
    let mut ix = x + 110.0;
    for (on, icon, tip) in [
        (r.opts.mic, Icon::Mic, "Microphone"),
        (r.opts.system, Icon::Speaker, "System audio"),
        (r.opts.webcam, Icon::Camera, "Webcam"),
    ] {
        let ir = Rect::from_center_size(Pos2::new(ix, cy), Vec2::splat(16.0));
        icons::paint(&p, icon, ir, if on { TEXT } else { theme::DISABLED_TEXT });
        ui.interact(ir, ui.scope_id().with(("rec", tip)), Sense::hover())
            .on_hover_text(format!("{tip}: {}", if on { "on" } else { "off" }));
        ix += 24.0;
    }
    let shrink = Rect::from_center_size(Pos2::new(full.max.x - 128.0, cy), Vec2::splat(34.0));
    if button(ui, shrink, Icon::Compact, "Make the bar small", false).clicked() {
        action = Action::ToggleCollapse;
    }
    let stop = Rect::from_center_size(Pos2::new(full.max.x - 32.0, cy), Vec2::splat(40.0));
    let pause = Rect::from_center_size(Pos2::new(full.max.x - 80.0, cy), Vec2::splat(40.0));
    let (pi, pt) = if r.paused {
        (Icon::Play, "Resume")
    } else {
        (Icon::Pause, "Pause")
    };
    if button(ui, pause, pi, pt, false).clicked() {
        action = if r.paused {
            Action::Resume
        } else {
            Action::Pause
        };
    }
    if button(ui, stop, Icon::Stop, "Stop and open in the editor", true).clicked() {
        action = Action::Stop;
    }
    action
}

fn toolbar_waiting(
    ui: &mut egui::Ui,
    p: &egui::Painter,
    full: Rect,
    x: f32,
    cy: f32,
    r: &RecUi,
) -> Action {
    let start = Rect::from_min_size(Pos2::new(x, cy - 18.0), Vec2::new(136.0, 36.0));
    let resp = ui.interact(start, ui.scope_id().with("rec-start"), Sense::click());
    let fill = if resp.hovered() {
        theme::DANGER_HOVER
    } else {
        theme::DANGER
    };
    p.rect_filled(start, 6.0, fill);
    p.text(
        start.center(),
        egui::Align2::CENTER_CENTER,
        "Start recording",
        egui::FontId::proportional(13.5),
        Color32::WHITE,
    );
    let mic = Rect::from_min_size(
        Pos2::new(start.max.x + 10.0, cy - 16.0),
        Vec2::new(72.0, 32.0),
    );
    let sys = Rect::from_min_size(Pos2::new(mic.max.x + 6.0, cy - 16.0), Vec2::new(84.0, 32.0));
    let mic_resp = toggle_button(ui, mic, Icon::Mic, "Mic", "Microphone", r.opts.mic);
    let sys_resp = toggle_button(
        ui,
        sys,
        Icon::Speaker,
        "Audio",
        "System audio",
        r.opts.system,
    );
    p.text(
        Pos2::new(sys.max.x + 12.0, cy),
        egui::Align2::LEFT_CENTER,
        format!("{} × {}", r.region.w, r.region.h),
        egui::FontId::proportional(11.0),
        MUTED,
    );
    let cancel = Rect::from_center_size(Pos2::new(full.max.x - 28.0, cy), Vec2::splat(34.0));
    if button(ui, cancel, Icon::Close, "Cancel", false).clicked() {
        Action::Cancel
    } else if mic_resp.clicked() {
        Action::ToggleMic
    } else if sys_resp.clicked() {
        Action::ToggleSystem
    } else if resp.clicked() || ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        Action::Start
    } else {
        Action::None
    }
}

fn toggle_button(
    ui: &mut egui::Ui,
    rect: Rect,
    icon: Icon,
    label: &str,
    tip: &str,
    on: bool,
) -> egui::Response {
    let resp = ui.interact(rect, ui.scope_id().with(("rec-tog", tip)), Sense::click());
    let p = ui.painter();
    let hovered = resp.hovered();
    let (fill, stroke, fg) = if on {
        (
            if hovered {
                SURFACE3
            } else {
                theme::SELECTED_BG
            },
            theme::SELECTED_BORDER,
            TEXT,
        )
    } else {
        (if hovered { SURFACE3 } else { SURFACE2 }, BORDER, MUTED)
    };
    p.rect_filled(rect, 6.0, fill);
    p.rect_stroke(
        rect,
        6.0,
        Stroke::new(1.0, stroke),
        egui::StrokeKind::Inside,
    );
    let ir = Rect::from_center_size(
        Pos2::new(rect.min.x + 17.0, rect.center().y),
        Vec2::splat(15.0),
    );
    icons::paint(p, icon, ir, fg);
    if !on {
        p.line_segment([ir.left_bottom(), ir.right_top()], Stroke::new(1.6, MUTED));
    }
    p.text(
        Pos2::new(ir.max.x + 6.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(12.0),
        fg,
    );
    let state = if on { "on" } else { "off" };
    resp.on_hover_text(format!("{tip}: {state}"))
}

fn button(ui: &mut egui::Ui, rect: Rect, icon: Icon, tip: &str, danger: bool) -> egui::Response {
    let resp = ui.interact(rect, ui.scope_id().with(("rec", tip)), Sense::click());
    let p = ui.painter();
    let hovered = resp.hovered();
    if danger {
        p.rect_filled(
            rect,
            6.0,
            if hovered {
                theme::DANGER_HOVER
            } else {
                theme::DANGER
            },
        );
    } else {
        p.rect_filled(rect, 6.0, if hovered { SURFACE3 } else { SURFACE2 });
        p.rect_stroke(
            rect,
            6.0,
            Stroke::new(
                1.0,
                if hovered {
                    theme::SELECTED_BORDER
                } else {
                    BORDER
                },
            ),
            egui::StrokeKind::Inside,
        );
    }
    icons::paint(
        p,
        icon,
        rect.shrink(rect.width() * 0.3),
        if danger || hovered {
            Color32::WHITE
        } else {
            TEXT
        },
    );
    resp.on_hover_text(tip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toolbar_goes_below_then_above_then_inside() {
        let screen = IRect::new(0, 0, 1920, 1080);
        assert_eq!(
            toolbar_pos(IRect::new(100, 100, 400, 300), screen, 200, 60),
            (200, 412)
        );
        let (_, y) = toolbar_pos(IRect::new(100, 900, 400, 150), screen, 200, 60);
        assert_eq!(y, 900 - 12 - 60);
        let (x, y) = toolbar_pos(screen, screen, 200, 60);
        assert_eq!((x, y), (860, 1080 - 60 - 24));
        // Clamped horizontally to the screen.
        let (x, _) = toolbar_pos(IRect::new(-50, 100, 60, 60), screen, 200, 60);
        assert_eq!(x, 0);
    }

    #[test]
    fn the_frame_sits_outside_and_slides_inside_at_the_screen_edge() {
        let screen = IRect::new(0, 0, 1000, 800);
        let [top, bot, left, right] = frame_bars(IRect::new(100, 100, 200, 150), screen, 8);
        assert_eq!(top, IRect::new(100, 92, 200, 8));
        assert_eq!(bot.y, 250);
        assert_eq!(left.x, 92);
        assert_eq!(right.x, 300);
        let [top, _, left, _] = frame_bars(IRect::new(0, 0, 200, 150), screen, 8);
        assert_eq!(top.y, 0, "a region on the top edge keeps its bar on screen");
        assert_eq!(left.x, 0);
    }

    #[test]
    fn dragging_moves_the_area_and_stops_at_the_screen_edge() {
        let screen = IRect::new(0, 0, 1000, 800);
        let area = IRect::new(100, 100, 200, 150);
        assert_eq!(
            moved_region(area, screen, 15, -40),
            IRect::new(115, 60, 200, 150)
        );
        assert_eq!(moved_region(area, screen, -500, 0).x, 0);
        assert_eq!(moved_region(area, screen, 5000, 0).x, 800);
        assert_eq!(moved_region(screen, screen, 10, 10), screen);
    }

    #[test]
    fn time_format() {
        assert_eq!(fmt_time(0), "00:00");
        assert_eq!(fmt_time(65_400), "01:05");
    }
}
