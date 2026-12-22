//! Visual identity: a crisp modern studio dark palette inspired by flagship capture editors —
//! neutral graphite surfaces, hairline borders, high-contrast typography and a vivid azure accent.

use crate::icons::{self, Icon};
use eframe::egui::{
    self, Color32, CornerRadius, FontId, Pos2, Rect, Response, Sense, Shadow, Stroke, TextStyle,
    Ui, Vec2,
};

pub const BG: Color32 = Color32::from_rgb(0x14, 0x15, 0x17);
pub const CANVAS: Color32 = Color32::from_rgb(0x12, 0x13, 0x15);
pub const SURFACE: Color32 = Color32::from_rgb(0x1E, 0x20, 0x24);
pub const SURFACE2: Color32 = Color32::from_rgb(0x27, 0x2A, 0x30);
pub const SURFACE3: Color32 = Color32::from_rgb(0x31, 0x35, 0x3D);
pub const BORDER: Color32 = Color32::from_rgb(0x36, 0x3B, 0x45);
pub const TEXT: Color32 = Color32::from_rgb(0xF2, 0xF4, 0xF8);
pub const MUTED: Color32 = Color32::from_rgb(0xA3, 0xAA, 0xB6);
pub const DISABLED_TEXT: Color32 = Color32::from_rgb(0x5E, 0x65, 0x72);
pub const ACCENT: Color32 = Color32::from_rgb(0x1F, 0x7A, 0xE0);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0x33, 0x89, 0xEC);
pub const SELECTED_BG: Color32 = Color32::from_rgb(0x1A, 0x32, 0x4D);
pub const SELECTED_BORDER: Color32 = Color32::from_rgb(0x3B, 0x8C, 0xE8);
pub const DANGER: Color32 = Color32::from_rgb(0xD9, 0x38, 0x3E);
pub const DANGER_HOVER: Color32 = Color32::from_rgb(0xE8, 0x4C, 0x52);
pub const HANDLE_IN: Color32 = Color32::from_rgb(0x2E, 0xA0, 0x43);
pub const HANDLE_IN_HOVER: Color32 = Color32::from_rgb(0x3F, 0xB9, 0x50);
pub const HANDLE_OUT: Color32 = Color32::from_rgb(0xE0, 0x3E, 0x45);
pub const HANDLE_OUT_HOVER: Color32 = Color32::from_rgb(0xF0, 0x56, 0x5D);
pub const OK: Color32 = Color32::from_rgb(0x3F, 0xB9, 0x50);
pub const WARN_BG: Color32 = Color32::from_rgb(0x2B, 0x24, 0x18);
pub const WARN_BORDER: Color32 = Color32::from_rgb(0x7D, 0x62, 0x2D);
pub const WARN_TEXT: Color32 = Color32::from_rgb(0xF0, 0xD2, 0x8C);

#[derive(Clone, Copy, PartialEq, Eq)]
enum PillKind {
    Normal,
    Primary,
    Selected,
    Danger,
}

/// Install the calm dark screenIt palette and metrics on an egui context.
pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.style_mut_of(egui::Theme::Dark, |s| {
        let v = &mut s.visuals;
        v.dark_mode = true;
        v.panel_fill = BG;
        v.window_fill = SURFACE2;
        v.extreme_bg_color = BG;
        v.faint_bg_color = SURFACE;
        v.code_bg_color = SURFACE2;
        v.window_stroke = Stroke::new(1.0, BORDER);
        v.window_corner_radius = CornerRadius::same(8);
        v.menu_corner_radius = CornerRadius::same(6);
        v.window_shadow = Shadow {
            offset: [0, 4],
            blur: 12,
            spread: 0,
            color: Color32::from_black_alpha(70),
        };
        v.popup_shadow = Shadow {
            offset: [0, 3],
            blur: 10,
            spread: 0,
            color: Color32::from_black_alpha(65),
        };
        v.selection.bg_fill = SELECTED_BG;
        v.selection.stroke = Stroke::new(1.0, TEXT);
        v.hyperlink_color = SELECTED_BORDER;
        v.override_text_color = None;
        v.slider_trailing_fill = true;

        let w = &mut v.widgets;
        let r = CornerRadius::same(6);
        w.noninteractive.bg_fill = SURFACE;
        w.noninteractive.weak_bg_fill = SURFACE;
        w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        w.noninteractive.fg_stroke = Stroke::new(1.0, MUTED);
        w.noninteractive.corner_radius = r;
        w.noninteractive.expansion = 0.0;

        w.inactive.bg_fill = SURFACE2;
        w.inactive.weak_bg_fill = SURFACE2;
        w.inactive.bg_stroke = Stroke::new(1.0, BORDER);
        w.inactive.fg_stroke = Stroke::new(1.0, TEXT);
        w.inactive.corner_radius = r;
        w.inactive.expansion = 0.0;

        w.hovered.bg_fill = SURFACE3;
        w.hovered.weak_bg_fill = SURFACE3;
        w.hovered.bg_stroke = Stroke::new(1.0, SELECTED_BORDER);
        w.hovered.fg_stroke = Stroke::new(1.0, TEXT);
        w.hovered.corner_radius = r;
        w.hovered.expansion = 0.0;

        w.active.bg_fill = ACCENT;
        w.active.weak_bg_fill = ACCENT;
        w.active.bg_stroke = Stroke::new(1.0, ACCENT);
        w.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
        w.active.corner_radius = r;
        w.active.expansion = 0.0;

        w.open = w.hovered;

        let sp = &mut s.spacing;
        sp.item_spacing = Vec2::new(8.0, 8.0);
        sp.button_padding = Vec2::new(12.0, 6.0);
        sp.interact_size = Vec2::new(36.0, 28.0);
        sp.slider_width = 160.0;
        sp.slider_rail_height = 4.0;
        sp.window_margin = egui::Margin::same(14);
        sp.menu_margin = egui::Margin::same(6);

        s.text_styles = [
            (TextStyle::Heading, FontId::proportional(19.0)),
            (TextStyle::Body, FontId::proportional(13.5)),
            (TextStyle::Button, FontId::proportional(13.0)),
            (TextStyle::Small, FontId::proportional(11.5)),
            (TextStyle::Monospace, FontId::monospace(12.5)),
        ]
        .into();
    });
}

/// Frame for a flat panel with even padding.
pub fn panel_frame(fill: Color32, margin: i8) -> egui::Frame {
    egui::Frame::default()
        .fill(fill)
        .inner_margin(egui::Margin::same(margin))
}

/// Frame for a flat card with hairline border and balanced 8px corners.
pub fn card_frame(margin: i8) -> egui::Frame {
    egui::Frame::default()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::same(margin))
}

/// Square icon button used in tool palettes and toolbars.
pub fn icon_button(ui: &mut Ui, icon: Icon, tip: &str, selected: bool, size: f32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = resp.hovered();
        let (fill, stroke, fg) = if selected {
            (SELECTED_BG, Some(Stroke::new(1.0, SELECTED_BORDER)), TEXT)
        } else if hovered {
            (SURFACE3, Some(Stroke::new(1.0, BORDER)), TEXT)
        } else {
            (Color32::TRANSPARENT, None, MUTED)
        };
        if fill != Color32::TRANSPARENT {
            p.rect_filled(rect, 6.0, fill);
        }
        if let Some(st) = stroke {
            p.rect_stroke(rect, 6.0, st, egui::StrokeKind::Inside);
        }
        icons::paint(p, icon, rect.shrink(size * 0.25), fg);
    }
    resp.on_hover_text(tip)
}

/// Rounded button with an icon and a label. `primary` buttons use the calm teal accent.
pub fn pill(ui: &mut Ui, icon: Icon, label: &str, primary: bool) -> Response {
    pill_enabled(ui, icon, label, primary, true)
}

pub fn pill_enabled(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    primary: bool,
    enabled: bool,
) -> Response {
    let kind = if primary {
        PillKind::Primary
    } else {
        PillKind::Normal
    };
    styled_pill(ui, icon, label, kind, enabled)
}

/// View/tab button using the `#1F333B` selected state and `#3B7A8C` border.
pub fn tab_pill(ui: &mut Ui, icon: Icon, label: &str, selected: bool) -> Response {
    let kind = if selected {
        PillKind::Selected
    } else {
        PillKind::Normal
    };
    styled_pill(ui, icon, label, kind, true)
}

/// Muted danger button (`#B83E3E`) for recording/stop/remove actions.
pub fn danger_pill(ui: &mut Ui, icon: Icon, label: &str, enabled: bool) -> Response {
    styled_pill(ui, icon, label, PillKind::Danger, enabled)
}

fn pill_colors(kind: PillKind, enabled: bool, hovered: bool) -> (Color32, Color32, Color32) {
    if !enabled {
        return (BG, BORDER, DISABLED_TEXT);
    }
    match kind {
        PillKind::Primary if hovered => (ACCENT_HOVER, ACCENT_HOVER, Color32::WHITE),
        PillKind::Primary => (ACCENT, ACCENT, Color32::WHITE),
        PillKind::Selected if hovered => (SURFACE3, SELECTED_BORDER, TEXT),
        PillKind::Selected => (SELECTED_BG, SELECTED_BORDER, TEXT),
        PillKind::Danger if hovered => (DANGER_HOVER, DANGER_HOVER, Color32::WHITE),
        PillKind::Danger => (DANGER, DANGER, Color32::WHITE),
        PillKind::Normal if hovered => (SURFACE3, SELECTED_BORDER, TEXT),
        PillKind::Normal => (SURFACE2, BORDER, TEXT),
    }
}

fn styled_pill(ui: &mut Ui, icon: Icon, label: &str, kind: PillKind, enabled: bool) -> Response {
    let font = FontId::proportional(13.0);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, TEXT);
    let h = 30.0;
    let icon_w = 15.0;
    let w = 11.0 + icon_w + 7.0 + galley.size().x + 12.0;
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), sense);
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = enabled && resp.hovered();
        let (fill, border, fg) = pill_colors(kind, enabled, hovered);
        p.rect_filled(rect, 6.0, fill);
        p.rect_stroke(
            rect,
            6.0,
            Stroke::new(1.0, border),
            egui::StrokeKind::Inside,
        );
        // Shaped Arabic is stored in visual order. The icon sits at the start of the label:
        // the left in LTR, the right in RTL, with the text growing away from it.
        let rtl = screenit_i18n::is_rtl();
        let icon_cx = if rtl {
            rect.max.x - 11.0 - icon_w / 2.0
        } else {
            rect.min.x + 11.0 + icon_w / 2.0
        };
        let ir = Rect::from_center_size(Pos2::new(icon_cx, rect.center().y), Vec2::splat(icon_w));
        icons::paint(p, icon, ir, fg);
        let text_x = if rtl {
            ir.min.x - 7.0 - galley.size().x
        } else {
            ir.max.x + 7.0
        };
        p.galley(
            Pos2::new(text_x, rect.center().y - galley.size().y / 2.0),
            galley,
            fg,
        );
    }
    resp
}

/// One centered line that shrinks until it fits `max_w`, so a label stays inside its control.
fn fitted_line(
    p: &egui::Painter,
    center: Pos2,
    text: &str,
    max_w: f32,
    mut size: f32,
    color: Color32,
) {
    if text.is_empty() || !max_w.is_finite() || max_w < 4.0 {
        return;
    }
    let mut galley = p.layout_no_wrap(text.to_owned(), FontId::proportional(size), color);
    while galley.size().x > max_w && size > 8.0 {
        size = (size - 0.5).max(8.0);
        galley = p.layout_no_wrap(text.to_owned(), FontId::proportional(size), color);
    }
    p.galley(
        Pos2::new(
            center.x - galley.size().x * 0.5,
            center.y - galley.size().y * 0.5,
        ),
        galley,
        color,
    );
}

/// Full-width calm warning note, used for alpha or informational banners.
pub fn notice(ui: &mut Ui, text: &str) {
    let width = ui.available_width().max(8.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 34.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 6.0, WARN_BG);
    p.rect_stroke(
        rect,
        6.0,
        Stroke::new(1.0, WARN_BORDER),
        egui::StrokeKind::Inside,
    );
    fitted_line(p, rect.center(), text, rect.width() - 20.0, 12.5, WARN_TEXT);
}

/// Small rounded "keycap" label, e.g. for showing a shortcut.
pub fn keycap(painter: &egui::Painter, center: Pos2, text: &str, fg: Color32, bg: Color32) {
    let galley = painter.layout_no_wrap(text.to_owned(), FontId::proportional(10.5), fg);
    let r = Rect::from_center_size(center, galley.size() + Vec2::new(10.0, 4.0));
    painter.rect_filled(r, 4.0, bg);
    painter.galley(r.center() - galley.size() / 2.0, galley, fg);
}

/// The screenIt brand mark: flat slate-teal rounded square with a crisp white reticle.
pub fn brand_mark(painter: &egui::Painter, rect: Rect) {
    let radius = (rect.width() * 0.24).clamp(4.0, 8.0);
    painter.rect_filled(rect, radius, ACCENT);
    icons::paint(
        painter,
        Icon::Capture,
        rect.shrink(rect.width() * 0.22),
        Color32::WHITE,
    );
}

/// Section caption in muted uppercase style.
pub fn caption(ui: &mut Ui, text: &str) {
    ui.label(
        egui::RichText::new(text.to_uppercase())
            .size(10.5)
            .color(MUTED)
            .strong(),
    );
}
