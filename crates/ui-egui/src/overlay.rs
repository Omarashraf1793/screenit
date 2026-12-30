//! Full-screen capture overlay: shows the frozen desktop, dims it, highlights the selection or
//! the window under the cursor, and reports the chosen region.

use crate::UiApp;
use eframe::egui::{self, Color32, Pos2, Rect, Stroke, ViewportBuilder, ViewportId};
use screenit_capture::{FrozenScreen, ScreenSource, Selection, window_at};
use screenit_geom::{Point, Rect as IRect};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PickMode {
    Auto,
    Window,
    Fullscreen,
}

const DRAG_MIN_PX: f32 = 10.0;

pub struct Overlay {
    pub frozen: Arc<FrozenScreen>,
    tex: egui::TextureHandle,
    lens: egui::TextureHandle,
    start: Option<Pos2>,
    focused: bool,
    focus_tries: u8,
    pick_mode: PickMode,
    /// Picking the area to record rather than to capture.
    pub record: bool,
    /// Picking the area to read text from.
    pub text: bool,
    /// Picking the area to capture by scrolling it.
    pub scroll: bool,
}

impl Overlay {
    pub fn new(ctx: &egui::Context, frozen: Arc<FrozenScreen>) -> Self {
        let img = frozen.image();
        let ci = egui::ColorImage::from_rgba_unmultiplied(
            [img.width() as usize, img.height() as usize],
            img.data(),
        );
        let tex = ctx.load_texture("frozen", ci.clone(), egui::TextureOptions::LINEAR);
        let lens = ctx.load_texture("frozen-lens", ci, egui::TextureOptions::NEAREST);
        Self {
            frozen,
            tex,
            lens,
            start: None,
            focused: false,
            focus_tries: 0,
            pick_mode: PickMode::Auto,
            record: false,
            text: false,
            scroll: false,
        }
    }
}

impl Overlay {
    pub fn mode(&self) -> crate::OverlayMode {
        if self.text {
            crate::OverlayMode::Text
        } else if self.record {
            crate::OverlayMode::Record
        } else if self.scroll {
            crate::OverlayMode::Scroll
        } else {
            crate::OverlayMode::Capture
        }
    }
}

enum Outcome {
    None,
    Cancel,
    Pick(Selection),
}

/// Show the overlay viewport (if active) and apply its outcome.
pub fn drive(app: &mut UiApp, ctx: &egui::Context) {
    let Some(mut ov) = app.overlay.take() else {
        return;
    };
    let ppp = ctx.pixels_per_point().max(0.1);
    let b = ov.frozen.bounds();
    let builder = ViewportBuilder::default()
        .with_title("screenIt capture")
        .with_decorations(false)
        .with_always_on_top()
        .with_visible(true)
        .with_taskbar(false)
        .with_position(Pos2::new(b.x as f32 / ppp, b.y as f32 / ppp))
        .with_inner_size([b.w as f32 / ppp, b.h as f32 / ppp]);
    let mut outcome = Outcome::None;
    ctx.show_viewport_immediate(
        ViewportId::from_hash_of("scit-overlay"),
        builder,
        |ui, _class| {
            outcome = draw(&mut ov, ui);
        },
    );
    ctx.request_repaint();
    match outcome {
        Outcome::None => {
            if ov.focus_tries < 5 {
                ov.focus_tries += 1;
                // The overlay is a new window. A process that started with Windows cannot raise
                // it with an ordinary focus request until the user has clicked the app once.
                screenit_platform::window::focus_titled("screenIt capture");
            }
            app.overlay = Some(ov);
        }
        Outcome::Cancel => {
            let mode = ov.mode();
            app.finish_overlay(ctx, ov.frozen, None, mode)
        }
        Outcome::Pick(sel) => {
            let mode = ov.mode();
            app.finish_overlay(ctx, ov.frozen, Some(sel), mode)
        }
    }
}

fn draw(ov: &mut Overlay, ui: &mut egui::Ui) -> Outcome {
    let full = ui.max_rect();
    let b = ov.frozen.bounds();
    let to_phys = |p: Pos2| -> Point {
        let fx = (p.x - full.min.x) / full.width().max(1.0);
        let fy = (p.y - full.min.y) / full.height().max(1.0);
        Point::new(
            b.x + (fx * b.w as f32).round() as i32,
            b.y + (fy * b.h as f32).round() as i32,
        )
    };
    let to_screen = |r: IRect| -> Rect {
        let sx = full.width() / b.w.max(1) as f32;
        let sy = full.height() / b.h.max(1) as f32;
        Rect::from_min_size(
            Pos2::new(
                full.min.x + (r.x - b.x) as f32 * sx,
                full.min.y + (r.y - b.y) as f32 * sy,
            ),
            egui::vec2(r.w as f32 * sx, r.h as f32 * sy),
        )
    };
    let painter = ui.painter();
    let uv_all = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    painter.image(ov.tex.id(), full, uv_all, Color32::WHITE);
    painter.rect_filled(full, 0.0, Color32::from_rgba_unmultiplied(16, 16, 16, 155));

    if !ov.focused {
        ov.focused = true;
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
    }
    let (hover, pressed, released, esc, enter, key_w, key_r, key_f) = ui.input(|i| {
        (
            i.pointer.hover_pos().or(i.pointer.latest_pos()),
            i.pointer.primary_pressed(),
            i.pointer.primary_released(),
            i.key_pressed(egui::Key::Escape) || i.pointer.secondary_pressed(),
            i.key_pressed(egui::Key::Enter),
            i.key_pressed(egui::Key::W),
            i.key_pressed(egui::Key::R),
            i.key_pressed(egui::Key::F),
        )
    });
    if key_w {
        ov.pick_mode = PickMode::Window;
        ov.start = None;
    } else if key_r {
        ov.pick_mode = PickMode::Auto;
    } else if key_f {
        ov.pick_mode = PickMode::Fullscreen;
        ov.start = None;
    }
    // Escape works even when the overlay never received keyboard focus (global key state).
    if esc || screenit_platform::input::escape_down() {
        return Outcome::Cancel;
    }
    let Some(pos) = hover else {
        return Outcome::None;
    };
    let frozen = Arc::clone(&ov.frozen);
    let monitor_rect = |at: Point| {
        frozen
            .monitors()
            .ok()
            .and_then(|ms| ms.into_iter().find(|m| m.rect.contains(at)).map(|m| m.rect))
            .unwrap_or(b)
    };
    if enter {
        if ov.pick_mode == PickMode::Window
            && let Some(w) = window_at(ov.frozen.windows_snapshot(), to_phys(pos))
        {
            return Outcome::Pick(Selection::Window { id: w.id });
        }
        let rect = monitor_rect(to_phys(pos));
        return Outcome::Pick(Selection::Region { rect });
    }
    let bar_anchor = to_screen(monitor_rect(to_phys(pos)));
    let bar_rect = draw_mode_bar(painter, bar_anchor, ov, pos, pressed);
    let on_bar = bar_rect.expand(4.0).contains(pos);
    if pressed && !on_bar {
        ov.start = Some(pos);
    }

    // Selection rectangle (drag), window lock, or monitor fullscreen highlight.
    let dragging = ov
        .start
        .filter(|s| ov.pick_mode == PickMode::Auto && (pos - *s).length() > DRAG_MIN_PX);
    let (hl, window_id): (Option<IRect>, Option<u64>) = if ov.pick_mode == PickMode::Fullscreen {
        (Some(monitor_rect(to_phys(pos))), None)
    } else if let Some(s) = dragging {
        let (a, c) = (to_phys(s), to_phys(pos));
        (Some(IRect::from_points(a, c)), None)
    } else {
        let wins = ov.frozen.windows_snapshot();
        match window_at(wins, to_phys(pos)) {
            Some(w) => (Some(w.rect), Some(w.id)),
            None => (None, None),
        }
    };
    let accent = if ov.record {
        crate::theme::DANGER
    } else {
        crate::theme::SELECTED_BORDER
    };
    if let Some(r) = hl {
        let sr = to_screen(r);
        let fw = full.width().max(1.0);
        let fh = full.height().max(1.0);
        let sub = Rect::from_min_max(
            Pos2::new(
                ((sr.min.x - full.min.x) / fw).clamp(0.0, 1.0),
                ((sr.min.y - full.min.y) / fh).clamp(0.0, 1.0),
            ),
            Pos2::new(
                ((sr.max.x - full.min.x) / fw).clamp(0.0, 1.0),
                ((sr.max.y - full.min.y) / fh).clamp(0.0, 1.0),
            ),
        );
        painter.image(ov.tex.id(), sr, sub, Color32::WHITE);
        painter.rect_stroke(sr, 0.0, Stroke::new(2.0, accent), egui::StrokeKind::Outside);
        if dragging.is_some() {
            for c in [
                sr.left_top(),
                sr.right_top(),
                sr.left_bottom(),
                sr.right_bottom(),
            ] {
                painter.circle_filled(c, 5.0, Color32::WHITE);
                painter.circle_stroke(c, 5.0, Stroke::new(2.0, accent));
            }
        }
        let mode_hint = match ov.pick_mode {
            PickMode::Fullscreen => "Fullscreen — click to capture",
            PickMode::Window => "Window — click to capture",
            PickMode::Auto if dragging.is_some() => "Release to capture",
            PickMode::Auto => "Click window or drag region",
        };
        let label = format!("{} × {}  ·  {mode_hint}", r.w, r.h);
        let font = egui::FontId::proportional(12.5);
        let g = painter.layout_no_wrap(label, font, Color32::WHITE);
        let pill_sz = g.size() + egui::vec2(16.0, 8.0);
        let above = sr.min.y - full.min.y > 30.0;
        let mut at = if above {
            sr.min + egui::vec2(0.0, -28.0)
        } else {
            sr.min + egui::vec2(6.0, 6.0)
        };
        at.x = at.x.clamp(
            full.min.x + 4.0,
            (full.max.x - pill_sz.x - 4.0).max(full.min.x + 4.0),
        );
        at.y = at.y.clamp(
            full.min.y + 4.0,
            (full.max.y - pill_sz.y - 4.0).max(full.min.y + 4.0),
        );
        let pill = Rect::from_min_size(at, pill_sz);
        painter.rect_filled(pill, 6.0, Color32::from_rgba_unmultiplied(38, 38, 38, 240));
        painter.galley(pill.min + egui::vec2(8.0, 4.0), g, Color32::WHITE);
    }
    // Crosshair (hidden while hovering the top mode bar).
    if !on_bar {
        let line = Stroke::new(1.0, accent.gamma_multiply(0.75));
        painter.hline(full.x_range(), pos.y, line);
        painter.vline(pos.x, full.y_range(), line);
    }

    // Magnifier next to the cursor (hidden over the top mode bar).
    if !on_bar && ov.pick_mode != PickMode::Fullscreen {
        draw_magnifier(painter, full, &ov.lens, pos, b, accent);
    }
    if released && on_bar {
        ov.start = None;
    } else if released && !on_bar {
        let Some(started) = ov.start.take() else {
            return Outcome::None;
        };
        if ov.pick_mode == PickMode::Fullscreen {
            let rect = monitor_rect(to_phys(pos));
            return Outcome::Pick(Selection::Region { rect });
        }
        if let Some(r) = hl {
            if ov.pick_mode == PickMode::Auto
                && (pos - started).length() > DRAG_MIN_PX
                && r.w > 0
                && r.h > 0
            {
                return Outcome::Pick(Selection::Region { rect: r });
            }
            if let Some(id) = window_id {
                return Outcome::Pick(Selection::Window { id });
            }
        }
    }
    Outcome::None
}

fn draw_magnifier(
    painter: &egui::Painter,
    full: Rect,
    lens_tex: &egui::TextureHandle,
    pos: Pos2,
    bounds: IRect,
    accent: Color32,
) {
    let lens = 120.0;
    let px = 15.0; // source pixels across the lens
    let fx = (pos.x - full.min.x) / full.width().max(1.0);
    let fy = (pos.y - full.min.y) / full.height().max(1.0);
    let hw = px / 2.0 / bounds.w.max(1) as f32;
    let hh = px / 2.0 / bounds.h.max(1) as f32;
    let uv = Rect::from_min_max(
        Pos2::new((fx - hw).clamp(0.0, 1.0), (fy - hh).clamp(0.0, 1.0)),
        Pos2::new((fx + hw).clamp(0.0, 1.0), (fy + hh).clamp(0.0, 1.0)),
    );
    let mut at = pos + egui::vec2(24.0, 24.0);
    if at.x + lens > full.max.x {
        at.x = pos.x - 24.0 - lens;
    }
    if at.y + lens + 26.0 > full.max.y {
        at.y = pos.y - 24.0 - lens - 26.0;
    }
    let r = Rect::from_min_size(at, egui::vec2(lens, lens));
    painter.rect_filled(
        r.expand(3.0),
        8.0,
        Color32::from_rgba_unmultiplied(38, 38, 38, 242),
    );
    painter.image(lens_tex.id(), r, uv, Color32::WHITE);
    let cell = lens / px;
    painter.rect_stroke(
        Rect::from_center_size(r.center(), egui::vec2(cell, cell)),
        0.0,
        Stroke::new(1.0, accent),
        egui::StrokeKind::Middle,
    );
    painter.rect_stroke(
        r.expand(3.0),
        8.0,
        Stroke::new(1.0, crate::theme::BORDER),
        egui::StrokeKind::Inside,
    );
    let p = Point::new(
        bounds.x + (fx * bounds.w as f32).round() as i32,
        bounds.y + (fy * bounds.h as f32).round() as i32,
    );
    painter.text(
        Pos2::new(r.center().x, r.max.y + 15.0),
        egui::Align2::CENTER_CENTER,
        format!("{}, {}", p.x, p.y),
        egui::FontId::proportional(11.5),
        Color32::WHITE,
    );
}

fn draw_mode_bar(
    painter: &egui::Painter,
    full: Rect,
    ov: &mut Overlay,
    pos: Pos2,
    pressed: bool,
) -> Rect {
    let modes = [
        (PickMode::Auto, "Region / Window (R)"),
        (PickMode::Window, "Window (W)"),
        (PickMode::Fullscreen, "Fullscreen (F)"),
    ];
    let pad = 6.0;
    let gap = 6.0;
    let h = 32.0;
    let font = egui::FontId::proportional(12.5);
    let mut widths = [0.0_f32; 3];
    let mut total_w = pad * 2.0 + gap * 2.0;
    for (i, (_, label)) in modes.iter().enumerate() {
        let g = painter.layout_no_wrap((*label).to_string(), font.clone(), Color32::WHITE);
        widths[i] = g.size().x + 22.0;
        total_w += widths[i];
    }
    let bar = Rect::from_center_size(
        Pos2::new(full.center().x, full.min.y + 32.0),
        egui::vec2(total_w, h + pad * 2.0),
    );
    painter.rect_filled(bar, 8.0, Color32::from_rgba_unmultiplied(38, 38, 38, 242));
    painter.rect_stroke(
        bar,
        8.0,
        Stroke::new(1.0, crate::theme::BORDER),
        egui::StrokeKind::Inside,
    );
    let mut x = bar.min.x + pad;
    for (i, (m, label)) in modes.iter().enumerate() {
        let r = Rect::from_min_size(Pos2::new(x, bar.min.y + pad), egui::vec2(widths[i], h));
        let active = ov.pick_mode == *m;
        let hovered = r.contains(pos);
        if active {
            painter.rect_filled(r, 6.0, crate::theme::ACCENT);
        } else if hovered {
            painter.rect_filled(r, 6.0, crate::theme::SURFACE3);
        }
        painter.text(
            r.center(),
            egui::Align2::CENTER_CENTER,
            *label,
            font.clone(),
            if active || hovered {
                Color32::WHITE
            } else {
                crate::theme::TEXT
            },
        );
        if pressed && hovered {
            ov.pick_mode = *m;
            ov.start = None;
        }
        x += widths[i] + gap;
    }
    bar
}
