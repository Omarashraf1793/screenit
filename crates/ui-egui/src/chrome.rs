//! Window chrome for every view: the compact capture launcher, the editor's top bar, tool palette,
//! properties panel and status bar.

use crate::icons::Icon;
use crate::theme::{self, ACCENT, BORDER, MUTED, OK, SELECTED_BORDER, SURFACE, TEXT};
use crate::{Pending, Tool, UiApp, View, default_filename};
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

    /// Snagit-style compact Capture Window: vertical mode rail on the side, mode controls and
    /// primary Capture / Record CTA on the main pane.
    pub(crate) fn capture_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let rect = ui.max_rect();
        let rtl = screenit_i18n::is_rtl();
        let rail_w = 140.0_f32.min(rect.width() * 0.35);
        let (rail, body) = if rtl {
            let split = rect.max.x - rail_w;
            (
                Rect::from_min_max(Pos2::new(split, rect.min.y), rect.max),
                Rect::from_min_max(rect.min, Pos2::new(split, rect.max.y)),
            )
        } else {
            let split = rect.min.x + rail_w;
            (
                Rect::from_min_max(rect.min, Pos2::new(split, rect.max.y)),
                Rect::from_min_max(Pos2::new(split, rect.min.y), rect.max),
            )
        };
        let p = ui.painter();
        p.rect_filled(rail, 0.0, SURFACE);
        p.rect_filled(body, 0.0, theme::BG);
        let div_x = if rtl { rail.min.x } else { rail.max.x };
        p.line_segment(
            [Pos2::new(div_x, rect.min.y), Pos2::new(div_x, rect.max.y)],
            Stroke::new(1.0, BORDER),
        );
        self.capture_rail(ui, ctx, rail);
        self.capture_body(ui, ctx, body);
    }

    fn capture_rail(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, rect: Rect) {
        let mut child = self.column(ui, rect.shrink2(Vec2::new(10.0, 12.0)));
        crate::h_row(&mut child, |ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(22.0), egui::Sense::hover());
            theme::brand_mark(ui.painter(), r);
            ui.label(
                egui::RichText::new("screenIt")
                    .size(14.5)
                    .strong()
                    .color(TEXT),
            );
        });
        child.add_space(12.0);
        child.spacing_mut().item_spacing.y = 4.0;
        for (mode, icon, label) in [
            (crate::CaptureMode::AllInOne, Icon::Capture, "All-in-One"),
            (crate::CaptureMode::Image, Icon::Fullscreen, "Image"),
            (crate::CaptureMode::Video, Icon::Video, "Video"),
        ] {
            let active = self.capture_mode == mode;
            if rail_mode_button(&mut child, icon, label, active).clicked() {
                self.capture_mode = mode;
            }
        }
        let remain = (child.available_height() - 114.0).max(6.0);
        child.add_space(remain);
        let (div, _) = child.allocate_exact_size(
            Vec2::new(child.available_width(), 1.0),
            egui::Sense::hover(),
        );
        child.painter().line_segment(
            [div.left_center(), div.right_center()],
            Stroke::new(1.0, BORDER),
        );
        child.add_space(6.0);
        if rail_mode_button(&mut child, Icon::Editor, &t("bar.editor"), false).clicked() {
            self.enter_view(ctx, View::Editor);
        }
        if rail_mode_button(&mut child, Icon::Library, &t("bar.library"), false).clicked() {
            self.enter_view(ctx, View::Library);
        }
        if rail_mode_button(&mut child, Icon::Gear, &t("bar.settings"), false).clicked() {
            self.open_settings(ctx);
        }
    }

    fn capture_body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, rect: Rect) {
        let mut child = self.column(ui, rect.shrink(14.0));
        match self.capture_mode {
            crate::CaptureMode::AllInOne => self.capture_all_in_one(&mut child, ctx),
            crate::CaptureMode::Image => self.capture_image_mode(&mut child, ctx),
            crate::CaptureMode::Video => self.capture_video_mode(&mut child, ctx),
        }
        let foot_gap = (child.available_height() - 26.0).max(6.0);
        child.add_space(foot_gap);
        crate::h_row(&mut child, |ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
            ui.painter().circle_filled(r.center(), 3.5, OK);
            ui.add(
                egui::Label::new(egui::RichText::new(&self.status).size(11.5).color(MUTED))
                    .truncate(),
            );
            self.reveal_link(ui);
            ui.with_layout(crate::far_layout(), |ui| {
                self.update_actions(ui, false);
            });
        });
    }

    fn capture_all_in_one(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(
            egui::RichText::new("All-in-One Capture")
                .size(16.0)
                .strong()
                .color(TEXT),
        );
        ui.label(
            egui::RichText::new("Grab any region, window, scrolling page, or text.")
                .size(11.5)
                .color(MUTED),
        );
        ui.add_space(12.0);
        self.capture_quick_grid(ui, ctx);
        ui.add_space(12.0);
        let cta = capture_cta_button(
            ui,
            Icon::Capture,
            &t("bar.capture"),
            Some("PrtSc"),
            theme::DANGER,
            theme::DANGER_HOVER,
        );
        if cta.on_hover_text(t("bar.capture.tip")).clicked() {
            self.start_capture(ctx, Pending::Overlay, None);
        }
    }

    fn capture_image_mode(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(
            egui::RichText::new("Image Capture")
                .size(16.0)
                .strong()
                .color(TEXT),
        );
        ui.label(
            egui::RichText::new("Choose quick options before capturing a still image.")
                .size(11.5)
                .color(MUTED),
        );
        ui.add_space(10.0);
        self.capture_quick_grid(ui, ctx);
        ui.add_space(8.0);
        let mut s = self.session.settings.clone();
        let mut open_editor = s.general.after_capture != "silent";
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(10.0, 4.0);
            ui.checkbox(&mut s.general.copy_to_clipboard, "Clipboard");
            ui.checkbox(&mut s.general.include_cursor, "Cursor");
            ui.checkbox(&mut open_editor, "Open in editor");
        });
        s.general.after_capture = if open_editor { "editor" } else { "silent" }.to_string();
        if s != self.session.settings {
            if let Err(e) = self.session.replace_settings(s) {
                self.status = e.to_string();
            }
            self.sync_auto_save_pref();
        }
        ui.add_space(10.0);
        let cta = capture_cta_button(
            ui,
            Icon::Capture,
            &t("bar.capture"),
            Some("PrtSc"),
            theme::DANGER,
            theme::DANGER_HOVER,
        );
        if cta.on_hover_text(t("bar.capture.tip")).clicked() {
            self.start_capture(ctx, Pending::Overlay, None);
        }
    }

    fn capture_video_mode(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(
            egui::RichText::new("Video Capture")
                .size(16.0)
                .strong()
                .color(TEXT),
        );
        ui.label(
            egui::RichText::new("Record a region as MP4 and trim it directly in the editor.")
                .size(11.5)
                .color(MUTED),
        );
        ui.add_space(12.0);
        let before = (self.rec_opts.mic, self.rec_opts.system);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            crate::recording::chip(ui, Icon::Mic, "Mic", &mut self.rec_opts.mic);
            crate::recording::chip(ui, Icon::Speaker, "Audio", &mut self.rec_opts.system);
            crate::recording::chip(ui, Icon::Camera, "Webcam", &mut self.rec_opts.webcam);
            crate::recording::chip(ui, Icon::Cursor, "Cursor", &mut self.rec_opts.cursor);
        });
        if (self.rec_opts.mic, self.rec_opts.system) != before {
            let mut s = self.session.settings.clone();
            s.recording.microphone = self.rec_opts.mic;
            s.recording.system_audio = self.rec_opts.system;
            if let Err(e) = self.session.replace_settings(s) {
                self.status = e.to_string();
            }
        }
        ui.add_space(8.0);
        let r = &self.session.settings.recording;
        ui.label(
            egui::RichText::new(format!(
                "{} · {} fps · {}",
                r.codec.to_uppercase(),
                r.fps,
                r.output
            ))
            .size(11.5)
            .color(MUTED),
        );
        ui.add_space(18.0);
        let cta = capture_cta_button(
            ui,
            Icon::Record,
            &t("bar.record"),
            None,
            theme::DANGER,
            theme::DANGER_HOVER,
        );
        if cta.on_hover_text(t("bar.record.tip")).clicked() {
            self.start_capture(ctx, Pending::RecordOverlay, None);
        }
    }

    fn capture_quick_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let gap = 8.0;
        let w = ((ui.available_width() - gap) * 0.5).max(80.0);
        let sz = Vec2::new(w, 38.0);
        crate::h_row(ui, |ui| {
            ui.spacing_mut().item_spacing.x = gap;
            if compact_action(ui, Icon::Fullscreen, &t("bar.fullscreen"), sz).clicked() {
                self.start_capture(ctx, Pending::Fullscreen, None);
            }
            if compact_action(ui, Icon::Scroll, &t("bar.scroll"), sz)
                .on_hover_text(t("bar.scroll.tip"))
                .clicked()
            {
                self.start_capture(ctx, Pending::ScrollOverlay, None);
            }
        });
        ui.add_space(6.0);
        crate::h_row(ui, |ui| {
            ui.spacing_mut().item_spacing.x = gap;
            if compact_action(ui, Icon::Text, &t("bar.grab_text"), sz)
                .on_hover_text(t("bar.grab_text.tip"))
                .clicked()
            {
                self.start_capture(ctx, Pending::TextOverlay, None);
            }
            if compact_action(ui, Icon::Clipboard, &t("bar.paste"), sz).clicked()
                && self.run("capture.import.clipboard", json!({})).is_some()
            {
                self.video_editor.close(&mut self.session);
                self.reading = None;
                self.selected = None;
                self.editing = None;
                self.sel_synced = None;
                self.gesture = None;
                self.drag = None;
                self.pen.clear();
                self.last_saved = None;
                self.open_source_path = None;
                self.fit = true;
                self.enter_view(ctx, View::Editor);
            }
        });
    }

    /// Clean, uncluttered top navigation bar shared across views.
    pub(crate) fn top_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        crate::h_row(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let (r, _) = ui.allocate_exact_size(Vec2::splat(24.0), egui::Sense::hover());
            theme::brand_mark(ui.painter(), r);
            ui.label(egui::RichText::new("screenIt").size(14.5).strong());
            ui.add_space(6.0);
            if theme::danger_pill(ui, Icon::Capture, &t("bar.capture"), true)
                .on_hover_text(t("bar.capture.tip"))
                .clicked()
            {
                self.start_capture(ctx, Pending::Overlay, None);
            }
            if theme::icon_button(ui, Icon::Compact, &t("top.capture_bar"), false, 30.0).clicked() {
                self.enter_view(ctx, View::Compact);
            }
            separator(ui);
            if theme::tab_pill(
                ui,
                Icon::Editor,
                &t("top.editor"),
                self.view == View::Editor,
            )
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
            if self.view != View::Editor {
                return;
            }
            self.top_bar_editor_actions(ui, ctx);
        });
    }

    /// Classic Snagit top tools ribbon: stacked Icon-above-Label tool buttons across the editor.
    pub(crate) fn editor_ribbon(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let top_rect = ui.max_rect();
        ui.painter().line_segment(
            [top_rect.left_bottom(), top_rect.right_bottom()],
            Stroke::new(1.0, BORDER),
        );
        egui::ScrollArea::horizontal()
            .id_salt("snagit_editor_ribbon")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    ui.add_space(4.0);
                    for (i, (tool, name, icon, key)) in Tool::ALL.iter().enumerate() {
                        if i == 1 || i == 5 || i == 7 || i == 10 {
                            separator(ui);
                        }
                        if theme::ribbon_button(
                            ui,
                            *icon,
                            name,
                            &format!("{name} ({key})"),
                            self.tool == *tool,
                        )
                        .clicked()
                        {
                            self.tool = *tool;
                        }
                    }
                    if self.session.doc.is_some() {
                        separator(ui);
                        if theme::ribbon_button(ui, Icon::Text, "Grab Text", &t("top.ocr"), false)
                            .clicked()
                        {
                            self.reading = None;
                            self.grab_document_text(ctx);
                        }
                        if theme::ribbon_button(
                            ui,
                            Icon::Blur,
                            "Redact",
                            &t("top.hide_secrets.tip"),
                            false,
                        )
                        .clicked()
                            && self.secret_rx.is_none()
                        {
                            self.hide_document_secrets(ctx);
                        }
                    }
                });
            });
    }

    fn top_bar_editor_actions(&mut self, ui: &mut egui::Ui, _ctx: &egui::Context) {
        let is_video = self.video_editor.is_open();
        separator(ui);
        if is_video {
            let can_undo = self.video_editor.can_undo();
            let can_redo = self.video_editor.can_redo();
            ui.add_enabled_ui(can_undo, |ui| {
                if theme::icon_button(ui, Icon::Undo, "Undo cut (Ctrl+Z)", false, 30.0).clicked() {
                    self.video_editor.undo_cut();
                }
            });
            ui.add_enabled_ui(can_redo, |ui| {
                if theme::icon_button(ui, Icon::Redo, "Redo cut (Ctrl+Y)", false, 30.0).clicked() {
                    self.video_editor.redo_cut();
                }
            });
        } else {
            let can_undo = self.session.history.can_undo();
            let can_redo = self.session.history.can_redo();
            ui.add_enabled_ui(can_undo, |ui| {
                if theme::icon_button(ui, Icon::Undo, &t("top.undo"), false, 30.0).clicked() {
                    self.run("edit.undo", json!({}));
                    self.sel_synced = None;
                }
            });
            ui.add_enabled_ui(can_redo, |ui| {
                if theme::icon_button(ui, Icon::Redo, &t("top.redo"), false, 30.0).clicked() {
                    self.run("edit.redo", json!({}));
                    self.sel_synced = None;
                }
            });
        }
        ui.with_layout(crate::far_layout(), |ui| {
            if is_video {
                self.top_bar_video_outputs(ui);
            } else {
                self.top_bar_image_outputs(ui);
            }
        });
    }

    fn top_bar_video_outputs(&mut self, ui: &mut egui::Ui) {
        if theme::pill(ui, Icon::Export, &t("top.export_mp4"), true)
            .on_hover_text(t("top.export_mp4.tip"))
            .clicked()
        {
            self.export_video_smart();
        }
        if theme::pill(ui, Icon::Save, &t("top.export_frame"), false)
            .on_hover_text(t("top.export.tip"))
            .clicked()
        {
            self.export_video_frame();
        }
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
            self.save_scit();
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

    pub(crate) fn save_scit(&mut self) {
        let name = default_filename(screenit_format::EXT);
        if let Some(path) =
            self.ask_save_path("Save capture", &name, &[("screenIt capture", "*.scit")])
            && self.run("doc.save", json!({"path": path})).is_some()
        {
            self.saved_to("Capture", &path);
        }
    }

    pub(crate) fn export_image(&mut self) {
        let name = default_filename("png");
        let Some(path) = self.ask_save_path(&t("top.export_png"), &name, Self::EXPORT_FILTERS)
        else {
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

    pub(crate) fn export_mp4(&mut self, src: &str) {
        let name = default_filename("mp4");
        if let Some(path) = self.ask_save_path("Export MP4", &name, &[("MP4 video", "*.mp4")])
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

    /// Classic Snagit editor layout: full-width canvas on the left, Quick Styles panel on the right.
    /// When a video is open, give the video stage the full width without image-annotation clutter.
    pub(crate) fn editor_columns(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let rect = ui.max_rect();
        if self.video_editor.is_open() && self.reading.is_none() {
            self.video_stage(ui, ctx);
            return;
        }
        let rtl = screenit_i18n::is_rtl();
        const PROPS: f32 = 256.0;
        let props_w = PROPS.min(rect.width());
        let (props_rect, picture) = if rtl {
            let split = rect.min.x + props_w;
            (
                Rect::from_min_max(rect.min, Pos2::new(split, rect.max.y)),
                Rect::from_min_max(Pos2::new(split, rect.min.y), rect.max),
            )
        } else {
            let split = rect.max.x - props_w;
            (
                Rect::from_min_max(Pos2::new(split, rect.min.y), rect.max),
                Rect::from_min_max(rect.min, Pos2::new(split, rect.max.y)),
            )
        };
        let painter = ui.painter();
        painter.rect_filled(props_rect, 0.0, SURFACE);
        let div_x = if rtl {
            props_rect.max.x
        } else {
            props_rect.min.x
        };
        painter.vline(div_x, rect.y_range(), Stroke::new(1.0, BORDER));
        self.properties_column(ui, props_rect);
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
    fn apply_selected_style(&mut self, info: &SelInfo, before: (Color32, f32)) {
        let Some(id) = self.selected else { return };
        let color_changed = self.stroke != before.0;
        let width_changed = self.width != before.1;
        let key = format!("style-{id}");
        if info.text {
            if color_changed {
                self.run(
                    "editor.object.style",
                    json!({"id": id, "style": {"stroke": self.stroke_hex()}, "coalesce": key}),
                );
            }
            if width_changed {
                let size = (self.width * 6.0).max(12.0);
                self.run(
                    "editor.object.text",
                    json!({"id": id, "size": size, "coalesce": format!("size-{id}")}),
                );
            }
        } else if info.styled && (color_changed || width_changed) {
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
                self.apply_selected_style(i, before);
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
        if self.last_saved.is_some() {
            ui.add_space(16.0);
            theme::caption(ui, "Capture");
            if theme::danger_pill(ui, Icon::Trash, "Delete Capture", true).clicked() {
                self.request_delete_current();
            }
        }
    }

    /// Bottom status bar: message on the left, image size and Recent tray toggle on the right.
    pub(crate) fn status_bar(&mut self, ui: &mut egui::Ui) {
        crate::h_row(ui, |ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
            ui.painter().circle_filled(r.center(), 3.5, OK);
            ui.add(
                egui::Label::new(egui::RichText::new(&self.status).size(12.0).color(MUTED))
                    .truncate(),
            );
            self.reveal_link(ui);
            ui.with_layout(crate::far_layout(), |ui| {
                if self.view == View::Editor
                    && theme::tab_pill(ui, Icon::Library, "Recent", self.recent_open).clicked()
                {
                    self.recent_open = !self.recent_open;
                }
                if !self.video_editor.is_open()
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

    /// Snagit-style collapsible horizontal Recent Captures tray pinned at the bottom of Editor.
    /// Entries are cached briefly so rapid timeline handle dragging never stalls on `library.list`.
    pub(crate) fn recent_tray(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let stale = self.recent_cache.0 != self.doc_rev
            || self
                .recent_cache
                .1
                .is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(1500));
        if stale {
            let fresh: Vec<serde_json::Value> = self
                .session
                .dispatch("library.recent", &json!({"count": 14}))
                .ok()
                .and_then(|v| v.get("entries").cloned())
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            self.recent_cache = (self.doc_rev, Some(std::time::Instant::now()), fresh);
        }
        let entries = self.recent_cache.2.clone();
        let mut open_id: Option<u64> = None;
        crate::h_row(ui, |ui| {
            theme::caption(ui, "Recent Captures");
            if !entries.is_empty() {
                ui.label(
                    egui::RichText::new(format!("{}", entries.len()))
                        .size(11.0)
                        .color(MUTED),
                );
            }
            ui.with_layout(crate::far_layout(), |ui| {
                if ui.small_button("View all").clicked() {
                    self.enter_view(ctx, View::Library);
                }
            });
        });
        ui.add_space(4.0);
        if entries.is_empty() {
            ui.label(
                egui::RichText::new("Captures and recordings will appear here.")
                    .size(11.5)
                    .color(MUTED),
            );
            return;
        }
        let open_video = self
            .video_editor
            .is_open()
            .then(|| self.video_editor.path.clone());
        egui::ScrollArea::horizontal()
            .id_salt("recent_captures_tray")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    for e in &entries {
                        let id = e["id"].as_u64().unwrap_or(0);
                        self.queue_thumb(e, ctx);
                        let is_active = open_video.as_deref().is_some_and(|p| {
                            e["kind"].as_str() == Some("video")
                                && e["path"].as_str().is_some_and(|ep| {
                                    ep.replace('/', "\\")
                                        .eq_ignore_ascii_case(&p.replace('/', "\\"))
                                })
                        });
                        let (resp, tip_text) = self.recent_card_base(ui, e, id, is_active);
                        let title = e["title"].as_str().unwrap_or("(untitled)").to_string();
                        let mut del = false;
                        let mut del_hovered = false;
                        if ui.rect_contains_pointer(resp.rect) {
                            let btn = Rect::from_min_size(
                                Pos2::new(resp.rect.max.x - 20.0, resp.rect.min.y + 4.0),
                                Vec2::splat(16.0),
                            );
                            let dr = ui.interact(
                                btn,
                                ui.scope_id().with(("rec-del", id)),
                                egui::Sense::click(),
                            );
                            del_hovered = dr.hovered();
                            ui.painter().rect_filled(
                                btn,
                                3.0,
                                if del_hovered {
                                    theme::DANGER
                                } else {
                                    Color32::from_black_alpha(190)
                                },
                            );
                            crate::icons::paint(
                                ui.painter(),
                                Icon::Trash,
                                btn.shrink(3.5),
                                Color32::WHITE,
                            );
                            if dr.on_hover_text("Delete capture").clicked() {
                                del = true;
                            }
                        }
                        if !del_hovered {
                            resp.clone().on_hover_text(tip_text);
                        }
                        if del {
                            self.delete_confirm = Some((id, title.clone()));
                        } else if resp.clicked() {
                            open_id = Some(id);
                        }
                        resp.context_menu(|ui| {
                            if ui
                                .button(egui::RichText::new("Delete...").color(theme::DANGER_HOVER))
                                .clicked()
                            {
                                self.delete_confirm = Some((id, title.clone()));
                                ui.close();
                            }
                        });
                    }
                });
            });
        if let Some(id) = open_id {
            self.open_library_entry(id, &entries, ctx);
        }
    }

    fn recent_card_base(
        &self,
        ui: &mut egui::Ui,
        e: &serde_json::Value,
        id: u64,
        active: bool,
    ) -> (egui::Response, String) {
        let size = Vec2::new(96.0, 58.0);
        let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
        if ui.is_rect_visible(rect) {
            let p = ui.painter();
            let hovered = resp.hovered();
            let (fill, border, bw) = if active {
                (theme::SELECTED_BG, theme::ACCENT, 2.0)
            } else if hovered {
                (theme::SURFACE3, SELECTED_BORDER, 1.0)
            } else {
                (theme::SURFACE2, BORDER, 1.0)
            };
            p.rect_filled(rect, 6.0, fill);
            p.rect_stroke(rect, 6.0, Stroke::new(bw, border), egui::StrokeKind::Inside);
            let inner = rect.shrink(3.0);
            p.rect_filled(inner, 4.0, theme::BG);
            if let Some(Some(t)) = self.thumbs.get(&id) {
                let ts = t.size_vec2();
                let k = (inner.width() / ts.x.max(1.0)).min(inner.height() / ts.y.max(1.0));
                let r = Rect::from_center_size(inner.center(), ts * k);
                p.image(
                    t.id(),
                    r,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            } else if e["kind"].as_str() == Some("text") {
                let snippet: String = e["body"]
                    .as_str()
                    .or_else(|| e["title"].as_str())
                    .unwrap_or("Text")
                    .chars()
                    .take(18)
                    .collect();
                p.text(
                    inner.center(),
                    egui::Align2::CENTER_CENTER,
                    screenit_i18n::display(&snippet),
                    egui::FontId::proportional(10.0),
                    MUTED,
                );
            }
            if e["kind"].as_str() == Some("video") {
                let c = inner.center();
                p.circle_filled(c, 10.0, Color32::from_black_alpha(155));
                crate::icons::paint(
                    p,
                    Icon::Play,
                    Rect::from_center_size(c + Vec2::new(1.0, 0.0), Vec2::splat(9.0)),
                    Color32::WHITE,
                );
            }
        }
        let (_, time) = crate::library_panel::day_and_time(e["created"].as_i64().unwrap_or(0));
        let title = e["title"].as_str().unwrap_or("(untitled)");
        (resp, format!("{title}  ·  {time}"))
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
        if self.editing.is_some()
            || self.unsaved_action.is_some()
            || self.delete_confirm.is_some()
            || ctx.egui_wants_keyboard_input()
        {
            return;
        }
        let (keys, ctrl, shift, alt) = ctx.input(|i| {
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
            (
                keys,
                i.modifiers.command,
                i.modifiers.shift,
                i.modifiers.alt,
            )
        });
        for k in keys {
            if ctrl {
                match k {
                    egui::Key::Z if shift => {
                        self.run("edit.redo", json!({}));
                        self.sel_synced = None;
                    }
                    egui::Key::Z => {
                        self.run("edit.undo", json!({}));
                        self.sel_synced = None;
                    }
                    egui::Key::Y => {
                        self.run("edit.redo", json!({}));
                        self.sel_synced = None;
                    }
                    egui::Key::S if shift => {
                        if self.session.doc.is_some() {
                            self.export_image();
                        }
                    }
                    egui::Key::S => {
                        if self.session.doc.is_some() {
                            self.save_scit();
                        }
                    }
                    egui::Key::Num0 => self.fit = true,
                    egui::Key::Num1 => {
                        self.zoom = 1.0;
                        self.fit = false;
                    }
                    _ => {}
                }
                continue;
            }
            if alt {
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
        if self.reading.is_none()
            && self.session.doc.is_some()
            && ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy)))
        {
            self.copy_doc();
        }
    }
}

fn rail_mode_button(ui: &mut egui::Ui, icon: Icon, label: &str, selected: bool) -> egui::Response {
    let w = ui.available_width().max(60.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 32.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = resp.hovered();
        if selected {
            p.rect_filled(rect, 6.0, theme::SELECTED_BG);
            let bar = if screenit_i18n::is_rtl() {
                Rect::from_min_max(
                    Pos2::new(rect.max.x - 3.0, rect.min.y + 6.0),
                    Pos2::new(rect.max.x, rect.max.y - 6.0),
                )
            } else {
                Rect::from_min_max(
                    Pos2::new(rect.min.x, rect.min.y + 6.0),
                    Pos2::new(rect.min.x + 3.0, rect.max.y - 6.0),
                )
            };
            p.rect_filled(bar, 2.0, ACCENT);
        } else if hovered {
            p.rect_filled(rect, 6.0, theme::SURFACE3);
        }
        let fg = if selected || hovered { TEXT } else { MUTED };
        let rtl = screenit_i18n::is_rtl();
        let icon_cx = if rtl {
            rect.max.x - 16.0
        } else {
            rect.min.x + 16.0
        };
        crate::icons::paint(
            p,
            icon,
            Rect::from_center_size(Pos2::new(icon_cx, rect.center().y), Vec2::splat(15.0)),
            fg,
        );
        let (tx, align) = if rtl {
            (rect.max.x - 32.0, egui::Align2::RIGHT_CENTER)
        } else {
            (rect.min.x + 32.0, egui::Align2::LEFT_CENTER)
        };
        p.text(
            Pos2::new(tx, rect.center().y),
            align,
            label,
            egui::FontId::proportional(12.5),
            fg,
        );
    }
    resp
}

fn compact_action(ui: &mut egui::Ui, icon: Icon, label: &str, size: Vec2) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = resp.hovered();
        p.rect_filled(
            rect,
            6.0,
            if hovered {
                theme::SURFACE3
            } else {
                theme::SURFACE2
            },
        );
        p.rect_stroke(
            rect,
            6.0,
            Stroke::new(1.0, if hovered { SELECTED_BORDER } else { BORDER }),
            egui::StrokeKind::Inside,
        );
        let rtl = screenit_i18n::is_rtl();
        let icon_cx = if rtl {
            rect.max.x - 18.0
        } else {
            rect.min.x + 18.0
        };
        crate::icons::paint(
            p,
            icon,
            Rect::from_center_size(Pos2::new(icon_cx, rect.center().y), Vec2::splat(15.0)),
            TEXT,
        );
        let (tx, align) = if rtl {
            (rect.max.x - 34.0, egui::Align2::RIGHT_CENTER)
        } else {
            (rect.min.x + 34.0, egui::Align2::LEFT_CENTER)
        };
        p.text(
            Pos2::new(tx, rect.center().y),
            align,
            label,
            egui::FontId::proportional(12.5),
            TEXT,
        );
    }
    resp
}

fn capture_cta_button(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    key_hint: Option<&str>,
    bg: Color32,
    hover_bg: Color32,
) -> egui::Response {
    let w = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 44.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, 8.0, if resp.hovered() { hover_bg } else { bg });
        p.rect_stroke(
            rect,
            8.0,
            Stroke::new(1.0, Color32::from_white_alpha(28)),
            egui::StrokeKind::Inside,
        );
        let font = egui::FontId::proportional(15.0);
        let galley = p.layout_no_wrap(label.to_owned(), font, Color32::WHITE);
        let icon_sz = 18.0;
        let gap = 8.0;
        let group_w = icon_sz + gap + galley.size().x;
        let start_x = rect.center().x - group_w * 0.5;
        crate::icons::paint(
            p,
            icon,
            Rect::from_center_size(
                Pos2::new(start_x + icon_sz * 0.5, rect.center().y),
                Vec2::splat(icon_sz),
            ),
            Color32::WHITE,
        );
        p.galley(
            Pos2::new(
                start_x + icon_sz + gap,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            Color32::WHITE,
        );
        if let Some(hint) = key_hint {
            let kx = if screenit_i18n::is_rtl() {
                rect.min.x + 30.0
            } else {
                rect.max.x - 30.0
            };
            theme::keycap(
                p,
                Pos2::new(kx, rect.center().y),
                hint,
                Color32::WHITE,
                Color32::from_black_alpha(65),
            );
        }
    }
    resp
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
