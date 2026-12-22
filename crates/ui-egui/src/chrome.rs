//! Window chrome for every view: the compact capture launcher, the editor's top bar, tool palette,
//! properties panel and status bar.

use crate::icons::Icon;
use crate::theme::{self, ACCENT, BORDER, MUTED, OK, SELECTED_BORDER, SURFACE, TEXT};
use crate::{Pending, Tool, UiApp, View, ask_save_path, default_output};

fn file_name_of(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default()
}
use eframe::egui::{self, Color32, Pos2, Rect, Stroke, Vec2};
use screenit_i18n::{t, tf};
use serde_json::json;

const GITHUB: &str = "https://github.com/Busbar2297/screenit";
/// Same facts as ATTRIBUTION.md, written as sentences so the About page is readable.
const CREDITS: &str = "\
screenIt ships no third-party images, icons or sounds. Every icon is drawn in code, and the tray icon is generated when the app starts.

The interface fonts come with egui: Ubuntu Light (Ubuntu Font Licence 1.0), Hack (MIT / Bitstream Vera), Noto Emoji (SIL Open Font License 1.1) and emoji-icon-font (SIL Open Font License 1.1). Annotation text uses fonts already installed on this PC, such as Segoe UI, Arial, Calibri or Tahoma. Those are not redistributed.

Libraries include eframe and egui, ureq, toml, unicode-bidi, ar-reshaper, windows and windows-sys, tray-icon, image, ab_glyph, zip, serde, clap and chrono, under permissive licenses (MIT, Apache-2.0, or similar). The full list is in Cargo.lock.

Capture, recording, OCR and encoding use components that ship with Windows: GDI, DWM, Media Foundation, WASAPI and Windows.Media.Ocr. Optional video trimming uses an external ffmpeg.exe helper (next to screenit.exe or in PATH).

Snagit is a trademark of TechSmith Corporation. screenIt is an independent project and is not affiliated with or endorsed by TechSmith.
";

/// The selected object as the property panel shows it.
struct SelInfo {
    label: &'static str,
    fillable: bool,
    text: bool,
    /// Colour and thickness apply (not for blur, highlight, magnify).
    styled: bool,
    can_rotate: bool,
    fill: Option<Color32>,
}

const SWATCHES: [Color32; 10] = [
    Color32::from_rgb(239, 68, 68),
    Color32::from_rgb(249, 115, 22),
    Color32::from_rgb(250, 204, 21),
    Color32::from_rgb(34, 197, 94),
    Color32::from_rgb(34, 211, 238),
    Color32::from_rgb(59, 130, 246),
    Color32::from_rgb(124, 92, 255),
    Color32::from_rgb(236, 72, 153),
    Color32::from_rgb(255, 255, 255),
    Color32::from_rgb(17, 17, 17),
];

impl UiApp {
    /// Zoom the open image. 1.0 is one image pixel per screen pixel; the floor fits a very tall capture.
    pub(crate) fn nudge_zoom(&mut self, factor: f32) {
        self.zoom = (self.zoom * factor).clamp(0.02, 8.0);
        self.fit = false;
    }

    /// Version, the GitHub repository, and the bundled credits.
    pub(crate) fn about_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.add_space(4.0);
        if theme::pill(ui, Icon::Back, &t("about.back"), false).clicked() {
            let back = self.about_from;
            self.enter_view(ctx, back);
        }
        ui.add_space(16.0);
        ui.heading("screenIt");
        ui.label(
            egui::RichText::new(tf("about.version", &[("v", env!("CARGO_PKG_VERSION"))]))
                .size(16.0),
        );
        ui.add_space(8.0);
        if ui
            .link(t("about.github"))
            .on_hover_text(t("about.github.tip"))
            .clicked()
        {
            let _ = screenit_platform::shell::open_url(GITHUB);
        }
        ui.add(
            egui::Label::new(egui::RichText::new(GITHUB).color(MUTED).size(13.0)).selectable(true),
        );
        ui.add_space(8.0);
        self.update_check_row(ui);
        ui.add_space(14.0);
        ui.label(egui::RichText::new(t("about.credits")).strong().size(16.0));
        ui.add_space(6.0);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label(egui::RichText::new(CREDITS).size(13.0).color(TEXT));
            });
    }

    /// Calm Windows 11-style launcher: 4 primary capture actions plus quiet secondary links.
    pub(crate) fn capture_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        crate::h_row(ui, |ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(22.0), egui::Sense::hover());
            theme::brand_mark(ui.painter(), r);
            ui.label(
                egui::RichText::new("screenIt")
                    .size(15.0)
                    .strong()
                    .color(TEXT),
            );
            ui.with_layout(crate::far_layout(), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if theme::icon_button(ui, Icon::Gear, &t("bar.settings"), false, 28.0).clicked() {
                    self.open_settings(ctx);
                }
                if self.session.doc.is_some()
                    && theme::icon_button(ui, Icon::Editor, &t("bar.editor"), false, 28.0).clicked()
                {
                    self.enter_view(ctx, View::Editor);
                }
                if theme::icon_button(ui, Icon::Library, &t("bar.library"), false, 28.0).clicked() {
                    self.enter_view(ctx, View::Library);
                }
                self.update_actions(ui, false);
            });
        });
        ui.add_space(10.0);
        crate::h_row(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let cap_size = Vec2::new(226.0, 102.0);
            let (rect, resp) = ui.allocate_exact_size(cap_size, egui::Sense::click());
            let hovered = resp.hovered();
            let p = ui.painter();
            let bg = if hovered {
                theme::ACCENT_HOVER
            } else {
                ACCENT
            };
            p.rect_filled(rect, 8.0, bg);
            let rtl = screenit_i18n::is_rtl();
            let (icon_at, text_at, text_align, key_at) = if rtl {
                (
                    rect.right_center() + Vec2::new(-38.0, -6.0),
                    rect.right_center() + Vec2::new(-68.0, 0.0),
                    egui::Align2::RIGHT_CENTER,
                    rect.left_bottom() + Vec2::new(28.0, -16.0),
                )
            } else {
                (
                    rect.left_center() + Vec2::new(38.0, -6.0),
                    rect.left_center() + Vec2::new(68.0, 0.0),
                    egui::Align2::LEFT_CENTER,
                    rect.right_bottom() + Vec2::new(-28.0, -16.0),
                )
            };
            crate::icons::paint(
                p,
                Icon::Capture,
                Rect::from_center_size(icon_at, Vec2::splat(28.0)),
                Color32::WHITE,
            );
            p.text(
                text_at + Vec2::new(0.0, -11.0),
                text_align,
                t("bar.capture"),
                egui::FontId::proportional(19.0),
                Color32::WHITE,
            );
            p.text(
                text_at + Vec2::new(if rtl { -1.0 } else { 1.0 }, 11.0),
                text_align,
                t("bar.capture.sub"),
                egui::FontId::proportional(11.5),
                Color32::from_white_alpha(220),
            );
            theme::keycap(
                p,
                key_at,
                "PrtSc",
                Color32::WHITE,
                Color32::from_black_alpha(65),
            );
            if resp.on_hover_text(t("bar.capture.tip")).clicked() {
                self.start_capture(ctx, Pending::Overlay, None);
            }
            let ts = Vec2::new(158.0, 102.0);
            if theme::tile(
                ui,
                Icon::Fullscreen,
                &t("bar.fullscreen"),
                "Ctrl+Shift+F",
                ts,
                true,
            )
            .clicked()
            {
                self.start_capture(ctx, Pending::Fullscreen, None);
            }
            if theme::tile(
                ui,
                Icon::Scroll,
                &t("bar.scroll"),
                &t("bar.scroll.sub"),
                ts,
                true,
            )
            .on_hover_text(t("bar.scroll.tip"))
            .clicked()
            {
                self.start_capture(ctx, Pending::ScrollOverlay, None);
            }
            let rec = theme::tile(
                ui,
                Icon::Record,
                &t("bar.record"),
                &t("bar.record.sub"),
                ts,
                true,
            );
            ui.painter().circle_filled(
                rec.rect.right_top() + Vec2::new(-14.0, 14.0),
                4.0,
                theme::DANGER,
            );
            if rec.on_hover_text(t("bar.record.tip")).clicked() {
                self.start_capture(ctx, Pending::RecordOverlay, None);
            }
        });
        ui.add_space(10.0);
        crate::h_row(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if theme::pill(ui, Icon::Text, &t("bar.grab_text"), false)
                .on_hover_text(t("bar.grab_text.tip"))
                .clicked()
            {
                self.start_capture(ctx, Pending::TextOverlay, None);
            }
            if theme::pill(ui, Icon::Clipboard, &t("bar.paste"), false).clicked()
                && self.run("capture.import.clipboard", json!({})).is_some()
            {
                self.fit = true;
                self.enter_view(ctx, View::Editor);
            }
            if theme::pill(
                ui,
                Icon::Video,
                &format!("{} · {}", t("bar.tutor"), t("bar.tutor.sub")),
                false,
            )
            .clicked()
            {
                self.enter_view(ctx, View::Tutorial);
            }
        });
        ui.add_space(8.0);
        crate::h_row(ui, |ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
            ui.painter().circle_filled(r.center(), 3.5, OK);
            ui.label(egui::RichText::new(&self.status).size(11.5).color(MUTED));
            self.reveal_link(ui);
            ui.with_layout(crate::far_layout(), |ui| {
                self.audio_toggles(ui);
            });
        });
    }

    /// Clean, uncluttered top navigation bar shared across views.
    pub(crate) fn top_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut open_trim: Option<String> = None;
        let mut back_to_editor = false;
        crate::h_row(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let (r, _) = ui.allocate_exact_size(Vec2::splat(24.0), egui::Sense::hover());
            theme::brand_mark(ui.painter(), r);
            ui.label(egui::RichText::new("screenIt").size(14.5).strong());
            ui.add_space(6.0);
            if theme::pill(ui, Icon::Compact, &t("top.capture_bar"), false)
                .on_hover_text(t("top.capture_bar.tip"))
                .clicked()
            {
                self.enter_view(ctx, View::Compact);
            }
            separator(ui);
            if theme::tab_pill(ui, Icon::Editor, &t("top.editor"), self.view == View::Editor)
                .clicked()
            {
                self.enter_view(ctx, View::Editor);
            }
            if theme::tab_pill(
                ui,
                Icon::Library,
                &t("top.library"),
                self.view == View::Library,
            )
            .clicked()
            {
                self.enter_view(ctx, View::Library);
            }
            if theme::tab_pill(
                ui,
                Icon::Gear,
                &t("top.settings"),
                self.view == View::Settings,
            )
            .clicked()
            {
                self.open_settings(ctx);
            }
            if self.view == View::Trim {
                separator(ui);
                if theme::pill(ui, Icon::Back, "Back to editor", false).clicked() {
                    back_to_editor = true;
                }
                ui.with_layout(crate::far_layout(), |ui| {
                    let name = file_name_of(&self.trim.path);
                    ui.label(egui::RichText::new(name).size(12.0).color(MUTED));
                });
                return;
            }
            if self.view != View::Editor {
                return;
            }
            open_trim = self.top_bar_editor_actions(ui, ctx);
        });
        if back_to_editor {
            self.trim.stop_audio(&mut self.session);
            self.enter_view(ctx, View::Editor);
        }
        if let Some(src) = open_trim {
            self.open_trim_view(ctx, &src);
        }
    }

    fn top_bar_editor_actions(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> Option<String> {
        let mut open_trim = None;
        let video = self.video.as_ref().map(|v| v.path.clone());
        if video.is_none() {
            separator(ui);
            if theme::icon_button(ui, Icon::Undo, &t("top.undo"), false, 30.0).clicked() {
                self.run("edit.undo", json!({}));
            }
            if theme::icon_button(ui, Icon::Redo, &t("top.redo"), false, 30.0).clicked() {
                self.run("edit.redo", json!({}));
            }
            if self.session.doc.is_some()
                && theme::pill(ui, Icon::Text, &t("top.grab_image"), false)
                    .on_hover_text(t("top.ocr"))
                    .clicked()
            {
                self.reading = None;
                self.grab_document_text(ctx);
            }
            if self.session.doc.is_some()
                && theme::pill_enabled(
                    ui,
                    Icon::Blur,
                    &t("top.hide_secrets"),
                    false,
                    self.secret_rx.is_none(),
                )
                .on_hover_text(t("top.hide_secrets.tip"))
                .clicked()
            {
                self.hide_document_secrets(ctx);
            }
        }
        ui.with_layout(crate::far_layout(), |ui| {
            if let Some(src) = &video {
                open_trim = self.top_bar_video_outputs(ui, src);
            } else {
                self.top_bar_image_outputs(ui);
            }
        });
        open_trim
    }

    fn top_bar_video_outputs(&mut self, ui: &mut egui::Ui, src: &str) -> Option<String> {
        let has_doc = self.session.doc.is_some();
        let mut open_trim = None;
        if theme::pill(ui, Icon::Export, &t("top.export_mp4"), false)
            .on_hover_text(t("top.export_mp4.tip"))
            .clicked()
        {
            self.export_mp4(src);
        }
        if theme::pill(ui, Icon::Scissors, "Trim / Cut Video", true).clicked() {
            open_trim = Some(src.to_string());
        }
        if theme::pill_enabled(ui, Icon::Export, &t("top.export_frame"), false, has_doc)
            .on_hover_text(t("top.export.tip"))
            .clicked()
        {
            self.export_image();
        }
        open_trim
    }

    fn top_bar_image_outputs(&mut self, ui: &mut egui::Ui) {
        let has_doc = self.session.doc.is_some();
        if theme::pill_enabled(ui, Icon::Export, &t("top.export_png"), true, has_doc)
            .on_hover_text(t("top.export.tip"))
            .clicked()
        {
            self.export_image();
        }
        if theme::pill_enabled(ui, Icon::Save, &t("top.save"), false, has_doc)
            .on_hover_text(t("top.save.tip"))
            .clicked()
        {
            let name = file_name_of(&default_output(screenit_format::EXT));
            if let Some(path) =
                ask_save_path("Save capture", &name, &[("screenIt capture", "*.scit")])
                && self.run("doc.save", json!({"path": path})).is_some()
            {
                self.saved_to("Capture", &path);
            }
        }
        if theme::pill_enabled(ui, Icon::Copy, &t("top.copy"), false, has_doc)
            .on_hover_text("Ctrl+C")
            .clicked()
        {
            self.copy_doc();
        }
    }

    /// Formats the Export dialog can write. The engine picks the encoder from the extension.
    const EXPORT_FILTERS: &[(&str, &str)] = &[
        ("PNG", "*.png"),
        ("JPEG", "*.jpg;*.jpeg"),
        ("PDF", "*.pdf"),
        ("GIF", "*.gif"),
        ("BMP", "*.bmp"),
        ("TIFF", "*.tif;*.tiff"),
        ("WebP", "*.webp"),
    ];

    pub(crate) fn export_image(&mut self) {
        let name = file_name_of(&default_output("png"));
        let Some(path) = ask_save_path(&t("top.export_png"), &name, Self::EXPORT_FILTERS) else {
            return;
        };
        if self.run("doc.export", json!({"path": path})).is_some() {
            let kind = std::path::Path::new(&path)
                .extension()
                .map(|e| e.to_string_lossy().to_ascii_uppercase())
                .unwrap_or_else(|| "Image".into());
            self.saved_to(&kind, &path);
        }
    }

    fn export_mp4(&mut self, src: &str) {
        let name = file_name_of(src);
        if let Some(path) = ask_save_path("Export MP4", &name, &[("MP4 video", "*.mp4")])
            && self
                .run("video.export", json!({"path": src, "output": path}))
                .is_some()
        {
            self.saved_to("MP4", &path);
        }
    }

    /// "Show in folder" link for the last written file.
    fn reveal_link(&self, ui: &mut egui::Ui) {
        let Some(p) = &self.last_saved else { return };
        if theme::icon_button(ui, Icon::Folder, &t("top.show_folder"), false, 22.0).clicked() {
            screenit_platform::shell::reveal(p);
        }
    }

    pub(crate) fn copy_doc(&mut self) {
        if self.run("edit.copy", json!({})).is_some() {
            self.status = t("status.copied");
        }
    }

    /// Tools, the picture and the properties, in three columns that do not cover each other.
    /// When a video is open, give it the full width without image-annotation clutter.
    pub(crate) fn editor_columns(&mut self, ui: &mut egui::Ui) {
        let rect = ui.max_rect();
        if self.video.is_some() && self.reading.is_none() {
            self.picture_column(ui, rect);
            return;
        }
        let rtl = screenit_i18n::is_rtl();
        const TOOLS: f32 = 58.0;
        const PROPS: f32 = 248.0;
        let (start_w, end_w) = if rtl { (PROPS, TOOLS) } else { (TOOLS, PROPS) };
        let start_w = start_w.min(rect.width());
        let end_w = end_w.min((rect.width() - start_w).max(0.0));
        let start = Rect::from_min_size(rect.min, Vec2::new(start_w, rect.height()));
        let end = Rect::from_min_size(
            Pos2::new(rect.max.x - end_w, rect.min.y),
            Vec2::new(end_w, rect.height()),
        );
        let picture = Rect::from_min_max(
            Pos2::new(start.max.x, rect.min.y),
            Pos2::new(end.min.x, rect.max.y),
        );
        let painter = ui.painter();
        painter.rect_filled(start, 0.0, SURFACE);
        painter.rect_filled(end, 0.0, SURFACE);
        painter.vline(start.max.x, rect.y_range(), Stroke::new(1.0, BORDER));
        painter.vline(end.min.x, rect.y_range(), Stroke::new(1.0, BORDER));
        if rtl {
            self.properties_column(ui, start);
            self.tools_column(ui, end);
        } else {
            self.tools_column(ui, start);
            self.properties_column(ui, end);
        }
        self.picture_column(ui, picture);
    }

    fn column(&self, ui: &mut egui::Ui, rect: Rect) -> egui::Ui {
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        child.shrink_clip_rect(rect);
        child
    }

    fn tools_column(&mut self, ui: &mut egui::Ui, rect: Rect) {
        let mut child = self.column(ui, rect);
        self.tool_palette(&mut child);
    }

    fn properties_column(&mut self, ui: &mut egui::Ui, rect: Rect) {
        let mut child = self.column(ui, rect);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(&mut child, |ui| {
                egui::Frame::default()
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| self.properties(ui));
            });
    }

    fn picture_column(&mut self, ui: &mut egui::Ui, rect: Rect) {
        let mut child = self.column(ui, rect);
        if self.reading.is_some() {
            self.text_view(&mut child);
        } else {
            crate::canvas::show(self, &mut child);
        }
    }

    /// Vertical tool palette on the left of the editor.
    pub(crate) fn tool_palette(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.add_space(4.0);
            for (i, (t, name, icon, key)) in Tool::ALL.iter().enumerate() {
                if i == 1 || i == 5 || i == 7 || i == 10 {
                    let (r, _) = ui.allocate_exact_size(Vec2::new(28.0, 9.0), egui::Sense::hover());
                    ui.painter()
                        .hline(r.x_range(), r.center().y, Stroke::new(1.0, BORDER));
                }
                if theme::icon_button(
                    ui,
                    *icon,
                    &format!("{name}  ({key})"),
                    self.tool == *t,
                    38.0,
                )
                .clicked()
                {
                    self.tool = *t;
                }
            }
        });
    }

    /// What the property panel needs to know about the selected object.
    fn selected_info(&self) -> Option<SelInfo> {
        let o = self.session.doc_ref().ok()?.get(self.selected?)?;
        use screenit_doc::ObjectKind as K;
        let (label, fillable, text) = match &o.kind {
            K::Arrow { .. } => ("Arrow", false, false),
            K::Line { .. } => ("Line", false, false),
            K::Rect { .. } => ("Rectangle", true, false),
            K::Ellipse { .. } => ("Ellipse", true, false),
            K::Text { .. } => ("Text box", false, true),
            K::Callout { .. } => ("Callout", true, false),
            K::Step { .. } => ("Step", false, false),
            K::Pen { .. } => ("Pen", false, false),
            K::Stamp { .. } => ("Stamp", false, false),
            K::Blur { .. } => ("Blur", false, false),
            K::Highlight { .. } => ("Highlight", false, false),
            K::Magnify { .. } => ("Magnify", false, false),
        };
        let c = o.style.fill.map(|c| c.0);
        Some(SelInfo {
            label,
            fillable,
            text,
            styled: !matches!(
                o.kind,
                K::Blur { .. } | K::Highlight { .. } | K::Magnify { .. }
            ),
            can_rotate: o.can_rotate(),
            fill: c.map(|c| Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3])),
        })
    }

    /// Load the selected object's colour and thickness into the panel when the selection changes.
    pub(crate) fn sync_selected_style(&mut self) {
        if self.sel_synced == self.selected {
            return;
        }
        self.sel_synced = self.selected;
        let Some((c, w)) = self
            .selected
            .and_then(|id| self.session.doc_ref().ok()?.get(id))
            .map(|o| {
                let w = match &o.kind {
                    screenit_doc::ObjectKind::Text { size, .. } => size / 6.0,
                    _ => o.style.width,
                };
                (o.style.stroke.0, w)
            })
        else {
            return;
        };
        self.stroke = Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]);
        self.width = w.clamp(1.0, 40.0);
    }

    /// Push the panel's colour / thickness onto the selected object (one undo step per object
    /// while the controls are being dragged).
    fn apply_selected_style(&mut self, info: &SelInfo) {
        let Some(id) = self.selected else { return };
        let key = format!("style-{id}");
        if info.text {
            self.run(
                "editor.object.style",
                json!({"id": id, "style": {"stroke": self.stroke_hex()}, "coalesce": key}),
            );
            let size = (self.width * 6.0).max(12.0);
            self.run(
                "editor.object.text",
                json!({"id": id, "size": size, "coalesce": format!("size-{id}")}),
            );
        } else if info.styled {
            self.run(
                "editor.object.style",
                json!({
                    "id": id,
                    "style": {"stroke": self.stroke_hex(), "width": self.width},
                    "coalesce": key,
                }),
            );
        }
    }

    /// Properties for the active tool or the selected object, plus view controls.
    pub(crate) fn properties(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        let info = self.selected_info();
        let name = match &info {
            Some(i) => i.label,
            None => Tool::ALL
                .iter()
                .find(|t| t.0 == self.tool)
                .map(|t| t.1)
                .unwrap_or(""),
        };
        ui.label(egui::RichText::new(name).size(16.0).strong());
        ui.add_space(8.0);
        let before = (self.stroke, self.width);
        let styled = match &info {
            Some(i) => i.styled,
            None => self.tool.uses_color(),
        };
        if styled {
            theme::caption(ui, "Color");
            let mut chosen = None;
            egui::Grid::new("swatches")
                .spacing([6.0, 6.0])
                .show(ui, |ui| {
                    for (i, c) in SWATCHES.iter().enumerate() {
                        let (r, resp) =
                            ui.allocate_exact_size(Vec2::splat(26.0), egui::Sense::click());
                        let p = ui.painter();
                        let selected = self.stroke.to_opaque() == *c;
                        p.circle_filled(r.center(), 10.0, *c);
                        p.circle_stroke(
                            r.center(),
                            10.0,
                            Stroke::new(1.0, Color32::from_white_alpha(40)),
                        );
                        if selected || resp.hovered() {
                            p.circle_stroke(
                                r.center(),
                                13.0,
                                Stroke::new(2.0, if selected { SELECTED_BORDER } else { MUTED }),
                            );
                        }
                        if resp.clicked() {
                            chosen = Some(*c);
                        }
                        if i % 5 == 4 {
                            ui.end_row();
                        }
                    }
                });
            if let Some(c) = chosen {
                self.stroke = c;
            }
            ui.horizontal(|ui| {
                ui.color_edit_button_srgba(&mut self.stroke);
                ui.label(
                    egui::RichText::new(self.stroke_hex())
                        .monospace()
                        .color(MUTED),
                );
            });
            ui.add_space(10.0);
            let is_text = info.as_ref().map_or(self.tool == Tool::Text, |i| i.text);
            theme::caption(ui, if is_text { "Size" } else { "Thickness" });
            ui.add(egui::Slider::new(&mut self.width, 1.0..=40.0).suffix(" px"));
            ui.add_space(10.0);
        }
        if let Some(i) = &info {
            if (self.stroke, self.width) != before {
                self.apply_selected_style(i);
            }
            if i.fillable {
                let mut on = i.fill.is_some();
                let mut col = i.fill.unwrap_or(self.stroke);
                theme::caption(ui, "Fill");
                ui.horizontal(|ui| {
                    ui.checkbox(&mut on, "Fill");
                    if on {
                        ui.color_edit_button_srgba(&mut col);
                    }
                });
                if (on, col) != (i.fill.is_some(), i.fill.unwrap_or(self.stroke)) {
                    let fill = if on {
                        format!(
                            "#{:02x}{:02x}{:02x}{:02x}",
                            col.r(),
                            col.g(),
                            col.b(),
                            col.a()
                        )
                    } else {
                        "none".to_string()
                    };
                    if let Some(id) = self.selected {
                        self.run(
                            "editor.object.style",
                            json!({"id": id, "style": {"fill": fill}, "coalesce": format!("fill-{id}")}),
                        );
                    }
                }
                ui.add_space(10.0);
            }
            theme::caption(ui, "Arrange");
            ui.horizontal_wrapped(|ui| {
                if i.can_rotate {
                    if ui.button("Rotate left").clicked() {
                        self.rotate_selected(-90.0);
                    }
                    if ui.button("Rotate right").clicked() {
                        self.rotate_selected(90.0);
                    }
                }
                if theme::danger_pill(ui, Icon::Trash, "Delete", true).clicked() {
                    self.delete_selected();
                }
            });
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(if i.text {
                    "Double-click the box to edit its text. Drag a handle to resize, the round handle to rotate."
                } else {
                    "Drag to move. Drag a handle to resize, the round handle to rotate."
                })
                .size(12.0)
                .color(MUTED),
            );
            ui.add_space(16.0);
        }
        if info.is_none() {
            ui.label(
                egui::RichText::new(self.tool.hint())
                    .size(12.0)
                    .color(MUTED),
            );
            ui.add_space(16.0);
        }
        theme::caption(ui, "View");
        ui.horizontal(|ui| {
            if theme::icon_button(ui, Icon::ZoomOut, &t("top.zoom_out"), false, 30.0).clicked() {
                self.nudge_zoom(1.0 / 1.25);
            }
            ui.label(egui::RichText::new(format!("{:.0}%", self.zoom * 100.0)).strong());
            if theme::icon_button(ui, Icon::ZoomIn, &t("top.zoom_in"), false, 30.0).clicked() {
                self.nudge_zoom(1.25);
            }
            if theme::icon_button(ui, Icon::Fit, &t("top.fit"), false, 30.0).clicked() {
                self.fit = true;
            }
        });
        if ui.button(t("top.actual")).clicked() {
            self.zoom = 1.0;
            self.fit = false;
        }
    }

    /// Bottom status bar: message on the left, image size on the right.
    pub(crate) fn status_bar(&mut self, ui: &mut egui::Ui) {
        crate::h_row(ui, |ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
            ui.painter().circle_filled(r.center(), 3.5, OK);
            ui.label(egui::RichText::new(&self.status).size(12.0).color(MUTED));
            self.reveal_link(ui);
            ui.with_layout(crate::far_layout(), |ui| {
                if self.video.is_none()
                    && let Some(t) = &self.tex
                {
                    let [w, h] = t.size();
                    ui.label(
                        egui::RichText::new(format!(
                            "{w} × {h} px   ·   {:.0}%",
                            self.zoom * 100.0
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );
                }
            });
        });
    }

    pub(crate) fn rotate_selected(&mut self, delta: f32) {
        if let Some(id) = self.selected {
            self.run("editor.object.rotate", json!({"id": id, "delta": delta}));
        }
    }

    pub(crate) fn delete_selected(&mut self) {
        if let Some(id) = self.selected.take() {
            self.editing = None;
            self.run("editor.object.delete", json!({"id": id}));
        }
    }

    /// Editor keyboard shortcuts (ignored while a text field has focus or a text box is
    /// being typed into).
    pub(crate) fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.editing.is_some() || ctx.memory(|m| m.focused().is_some()) {
            return;
        }
        let (keys, ctrl, shift) = ctx.input(|i| {
            let keys: Vec<egui::Key> = i
                .events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Key {
                        key, pressed: true, ..
                    } => Some(*key),
                    _ => None,
                })
                .collect();
            (keys, i.modifiers.command, i.modifiers.shift)
        });
        for k in keys {
            if ctrl {
                match k {
                    egui::Key::Z if shift => {
                        self.run("edit.redo", json!({}));
                    }
                    egui::Key::Z => {
                        self.run("edit.undo", json!({}));
                    }
                    egui::Key::Y => {
                        self.run("edit.redo", json!({}));
                    }
                    egui::Key::S => self.export_image(),
                    egui::Key::Num0 => self.fit = true,
                    egui::Key::Num1 => {
                        self.zoom = 1.0;
                        self.fit = false;
                    }
                    _ => {}
                }
                continue;
            }
            match k {
                egui::Key::Delete => {
                    self.delete_selected();
                    continue;
                }
                egui::Key::Escape => {
                    self.selected = None;
                    continue;
                }
                _ => {}
            }
            if let Some(t) = Tool::ALL
                .iter()
                .find(|t| egui::Key::from_name(t.3) == Some(k))
            {
                self.tool = t.0;
            }
        }
        if ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy))) {
            self.copy_doc();
        }
    }
}

fn separator(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(9.0, 26.0), egui::Sense::hover());
    ui.painter()
        .vline(r.center().x, r.y_range(), Stroke::new(1.0, BORDER));
}

/// Paint a subtle hairline border around the document on the canvas.
pub(crate) fn document_frame(painter: &egui::Painter, rect: Rect) {
    painter.rect_stroke(
        rect,
        0.0,
        Stroke::new(1.0, BORDER),
        egui::StrokeKind::Outside,
    );
}

/// Calm flat background for the empty canvas area.
pub(crate) fn canvas_backdrop(painter: &egui::Painter, rect: Rect) {
    painter.rect_filled(rect, 0.0, theme::CANVAS);
}

/// Empty-state card shown when the editor has no image.
pub(crate) fn empty_state(ui: &mut egui::Ui) {
    let rect = ui.max_rect();
    canvas_backdrop(ui.painter(), rect);
    let card = Rect::from_center_size(rect.center(), Vec2::new(380.0, 184.0));
    let p = ui.painter();
    p.rect_filled(card, 8.0, SURFACE);
    p.rect_stroke(
        card,
        8.0,
        Stroke::new(1.0, BORDER),
        egui::StrokeKind::Inside,
    );
    theme::brand_mark(
        p,
        Rect::from_center_size(card.center() - Vec2::new(0.0, 44.0), Vec2::splat(40.0)),
    );
    p.text(
        card.center() + Vec2::new(0.0, 8.0),
        egui::Align2::CENTER_CENTER,
        "No capture yet",
        egui::FontId::proportional(17.0),
        TEXT,
    );
    p.text(
        card.center() + Vec2::new(0.0, 32.0),
        egui::Align2::CENTER_CENTER,
        "Press Print Screen, or paste an image from the clipboard",
        egui::FontId::proportional(12.5),
        MUTED,
    );
    theme::keycap(
        p,
        card.center() + Vec2::new(0.0, 60.0),
        "PrtSc",
        TEXT,
        theme::SURFACE3,
    );
}
