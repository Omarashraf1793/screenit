//! Dedicated Trim / Cut Video view (`View::Trim`).
//!
//! Previews the video using the existing `VideoReader` / `TrackPlayer` (falling back to single
//! PNG frame extraction via `ffmpeg`), lets the user mark multiple deleted ranges on a calm dark
//! timeline, and exports a new MP4 via `ffmpeg.exe` without overwriting the source file.

use crate::icons::Icon;
use crate::trim_ffmpeg::{
    CutRange, ExportJob, ExportMode, ExportRequest, ExportUpdate, FfmpegInfo, FfmpegSource,
    default_trimmed_path, extract_frame_png, find_ffmpeg, find_ffprobe, is_same_file,
    kept_duration_ms, merge_cuts, probe_with_ffprobe, start_export,
};
use crate::{UiApp, View, ask_save_path, theme};
use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, Vec2};
use screenit_engine::Session;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) struct TrimUi {
    pub path: String,
    duration_ms: u64,
    has_audio: bool,
    pos_ms: u64,
    playing: bool,
    last_tick: Instant,
    shown_ms: Option<u64>,
    skip_cuts: bool,
    mark_in: Option<u64>,
    mark_out: Option<u64>,
    cuts: Vec<CutRange>,
    selected_cut: Option<usize>,
    mode: ExportMode,
    preview_tex: Option<egui::TextureHandle>,
    preview_err: Option<String>,
    ffmpeg: Option<FfmpegInfo>,
    ffprobe: Option<PathBuf>,
    job: Option<ExportJob>,
    progress: f32,
    message: Option<(bool, String)>,
    last_output: Option<String>,
}

impl Default for TrimUi {
    fn default() -> Self {
        Self {
            path: String::new(),
            duration_ms: 1,
            has_audio: false,
            pos_ms: 0,
            playing: false,
            last_tick: Instant::now(),
            shown_ms: None,
            skip_cuts: true,
            mark_in: None,
            mark_out: None,
            cuts: Vec::new(),
            selected_cut: None,
            mode: ExportMode::Accurate,
            preview_tex: None,
            preview_err: None,
            ffmpeg: None,
            ffprobe: None,
            job: None,
            progress: 0.0,
            message: None,
            last_output: None,
        }
    }
}

impl TrimUi {
    pub(crate) fn open(&mut self, path: &str, session: &mut Session) {
        if let Some(j) = self.job.take() {
            j.cancel();
        }
        self.ffmpeg = find_ffmpeg();
        self.ffprobe = find_ffprobe();
        self.path = path.to_string();
        self.pos_ms = 0;
        self.playing = false;
        self.last_tick = Instant::now();
        self.shown_ms = None;
        self.mark_in = None;
        self.mark_out = None;
        self.cuts.clear();
        self.selected_cut = None;
        self.preview_tex = None;
        self.preview_err = None;
        self.progress = 0.0;
        self.message = None;
        self.last_output = None;

        let (dur, has_audio) = probe_video(session, self.ffprobe.as_deref(), path);
        self.duration_ms = dur.max(1);
        self.has_audio = has_audio;
    }

    pub(crate) fn stop_audio(&mut self, session: &mut Session) {
        self.playing = false;
        let _ = session.dispatch("video.audio.stop", &json!({}));
    }

    fn tick(&mut self) -> Option<u64> {
        let now = Instant::now();
        let mut jumped_to = None;
        if self.playing {
            let dt = now.saturating_duration_since(self.last_tick).as_millis() as u64;
            let mut next = self.pos_ms.saturating_add(dt);
            if self.skip_cuts {
                for c in merge_cuts(&self.cuts, self.duration_ms) {
                    if next >= c.start_ms && next < c.end_ms {
                        next = c.end_ms;
                        jumped_to = Some(next);
                    }
                }
            }
            if next >= self.duration_ms {
                self.pos_ms = self.duration_ms.saturating_sub(1);
                self.playing = false;
                jumped_to = None;
            } else {
                self.pos_ms = next;
            }
        }
        self.last_tick = now;
        jumped_to
    }

    fn add_marked_cut(&mut self) {
        let (Some(a), Some(b)) = (self.mark_in, self.mark_out) else {
            self.message = Some((true, "Set both Mark In and Mark Out first.".to_string()));
            return;
        };
        let (start_ms, end_ms) = (a.min(b), a.max(b));
        if start_ms >= end_ms {
            self.message = Some((
                true,
                "Mark In and Mark Out must be different times.".to_string(),
            ));
            return;
        }
        let mut candidate = self.cuts.clone();
        candidate.push(CutRange { start_ms, end_ms });
        if kept_duration_ms(&candidate, self.duration_ms) == 0 {
            self.message = Some((
                true,
                "Cannot delete the entire video. Leave at least one section.".to_string(),
            ));
            return;
        }
        self.cuts = merge_cuts(&candidate, self.duration_ms);
        self.mark_in = None;
        self.mark_out = None;
        self.selected_cut = None;
        self.message = None;
    }

    fn poll_export(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.job else { return };
        let mut finished = false;
        while let Ok(ev) = job.rx.try_recv() {
            match ev {
                ExportUpdate::Progress(p) => self.progress = p.clamp(0.0, 1.0),
                ExportUpdate::Done(out) => {
                    self.progress = 1.0;
                    self.last_output = Some(out.clone());
                    self.message = Some((false, format!("Exported to {out}")));
                    finished = true;
                }
                ExportUpdate::Failed(err) => {
                    self.message = Some((true, err));
                    finished = true;
                }
                ExportUpdate::Cancelled => {
                    self.message = Some((false, "Export cancelled.".to_string()));
                    finished = true;
                }
            }
        }
        if finished {
            self.job = None;
        } else {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn update_frame(&mut self, ctx: &egui::Context, session: &Session, ms: u64) {
        let path = Path::new(&self.path);
        let raster = session
            .services
            .video
            .as_ref()
            .and_then(|r| r.frame_at(path, ms).ok())
            .or_else(|| {
                self.ffmpeg
                    .as_ref()
                    .and_then(|ff| extract_frame_png(&ff.path, path, ms).ok())
            });
        match raster {
            Some(img) => {
                let ci = egui::ColorImage::from_rgba_unmultiplied(
                    [img.width() as usize, img.height() as usize],
                    img.data(),
                );
                match &mut self.preview_tex {
                    Some(tex) => tex.set(ci, egui::TextureOptions::LINEAR),
                    None => {
                        self.preview_tex =
                            Some(ctx.load_texture("trim-preview", ci, egui::TextureOptions::LINEAR))
                    }
                }
                self.preview_err = None;
                self.shown_ms = Some(ms);
            }
            None => {
                self.preview_err = Some(
                    "Unable to decode preview frame. Ensure the video file is readable or ffmpeg.exe is available."
                        .to_string(),
                );
                self.shown_ms = Some(ms);
                self.playing = false;
            }
        }
    }
}

fn probe_video(session: &mut Session, ffprobe: Option<&Path>, path: &str) -> (u64, bool) {
    if let Ok(info) = session.dispatch("video.probe", &json!({ "path": path })) {
        let dur = info["duration_ms"].as_u64().unwrap_or(0);
        let has_audio = info["has_audio"].as_bool().unwrap_or(false);
        if dur > 0 {
            return (dur, has_audio);
        }
    }
    if let Some(fp) = ffprobe
        && let Some(info) = probe_with_ffprobe(fp, Path::new(path))
    {
        return (info.duration_ms, info.has_audio);
    }
    (1, false)
}

fn fmt_time(ms: u64) -> String {
    let total_s = ms / 1000;
    let tenths = (ms % 1000) / 100;
    format!("{:02}:{:02}.{}", total_s / 60, total_s % 60, tenths)
}

fn tick_step_ms(duration_ms: u64) -> u64 {
    for step in [1_000u64, 2_000, 5_000, 10_000, 15_000, 30_000, 60_000, 120_000] {
        if duration_ms / step <= 10 {
            return step;
        }
    }
    300_000
}

fn draw_timeline(ui: &mut egui::Ui, trim: &mut TrimUi) -> bool {
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 58.0), Sense::click_and_drag());
    let p = ui.painter();
    let track = Rect::from_min_max(
        Pos2::new(rect.min.x, rect.min.y + 18.0),
        Pos2::new(rect.max.x, rect.max.y - 6.0),
    );
    let dur = trim.duration_ms.max(1) as f32;
    let x_for = |ms: u64| track.min.x + (ms.min(trim.duration_ms) as f32 / dur) * track.width();

    p.rect_filled(track, 6.0, theme::SURFACE);
    p.rect_stroke(
        track,
        6.0,
        Stroke::new(1.0, theme::BORDER),
        egui::StrokeKind::Inside,
    );

    // Subtle time ticks above the bar.
    let step = tick_step_ms(trim.duration_ms);
    let mut t = 0u64;
    while t <= trim.duration_ms {
        let tx = x_for(t);
        p.line_segment(
            [Pos2::new(tx, track.min.y), Pos2::new(tx, track.min.y + 5.0)],
            Stroke::new(1.0, theme::BORDER),
        );
        p.text(
            Pos2::new(tx.clamp(rect.min.x + 22.0, rect.max.x - 22.0), rect.min.y + 8.0),
            egui::Align2::CENTER_CENTER,
            fmt_time(t),
            egui::FontId::monospace(10.0),
            theme::MUTED,
        );
        t = t.saturating_add(step);
    }

    // Deleted segments highlighted in calm #B83E3E.
    let hover_pos = resp.hover_pos();
    for (i, c) in trim.cuts.iter().enumerate() {
        let r = Rect::from_min_max(
            Pos2::new(x_for(c.start_ms), track.min.y + 1.0),
            Pos2::new(x_for(c.end_ms).max(x_for(c.start_ms) + 2.0), track.max.y - 1.0),
        );
        let active = trim.selected_cut == Some(i) || hover_pos.is_some_and(|hp| r.contains(hp));
        p.rect_filled(
            r,
            3.0,
            if active {
                theme::DANGER_HOVER
            } else {
                theme::DANGER
            },
        );
    }

    // Pending Mark In / Mark Out preview range.
    if let (Some(a), Some(b)) = (trim.mark_in, trim.mark_out) {
        let (s, e) = (a.min(b), a.max(b));
        let r = Rect::from_min_max(
            Pos2::new(x_for(s), track.min.y + 1.0),
            Pos2::new(x_for(e).max(x_for(s) + 2.0), track.max.y - 1.0),
        );
        p.rect_filled(r, 2.0, theme::SELECTED_BG.gamma_multiply(0.75));
        p.rect_stroke(
            r,
            2.0,
            Stroke::new(1.5, theme::SELECTED_BORDER),
            egui::StrokeKind::Inside,
        );
    } else {
        for m in [trim.mark_in, trim.mark_out].into_iter().flatten() {
            let mx = x_for(m);
            p.vline(mx, track.y_range(), Stroke::new(2.0, theme::SELECTED_BORDER));
        }
    }

    // Playhead.
    let px = x_for(trim.pos_ms);
    p.line_segment(
        [
            Pos2::new(px, track.min.y - 2.0),
            Pos2::new(px, track.max.y + 2.0),
        ],
        Stroke::new(2.0, theme::TEXT),
    );
    p.rect_filled(
        Rect::from_center_size(Pos2::new(px, track.min.y - 2.0), Vec2::new(8.0, 5.0)),
        2.0,
        theme::TEXT,
    );

    let mut scrubbed = false;
    if (resp.clicked() || resp.dragged())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let frac = ((pos.x - track.min.x) / track.width().max(1.0)).clamp(0.0, 1.0);
        let max_ms = trim.duration_ms.saturating_sub(1);
        trim.pos_ms = ((frac * dur) as u64).min(max_ms);
        trim.playing = false;
        scrubbed = true;
    }
    scrubbed
}

impl UiApp {
    pub(crate) fn trim_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.trim.poll_export(ctx);
        let was_playing = self.trim.playing;
        let jumped = self.trim.tick();
        let mut play_at: Option<u64> = jumped;
        let mut pause = was_playing && !self.trim.playing;
        let mut open_out: Option<String> = None;

        // 1. Preview area.
        let stage_h = (ui.available_height() - 300.0).clamp(180.0, 480.0);
        let stage_w = ui.available_width().max(240.0);
        let (stage_rect, _) = ui.allocate_exact_size(Vec2::new(stage_w, stage_h), Sense::hover());
        ui.painter().rect_filled(stage_rect, 8.0, theme::SURFACE);
        ui.painter().rect_stroke(
            stage_rect,
            8.0,
            Stroke::new(1.0, theme::BORDER),
            egui::StrokeKind::Inside,
        );
        if let Some(tex) = &self.trim.preview_tex {
            let inner = stage_rect.shrink(10.0);
            let ts = tex.size_vec2();
            let scale = (inner.width() / ts.x.max(1.0)).min(inner.height() / ts.y.max(1.0));
            let fit = Rect::from_center_size(inner.center(), ts * scale);
            ui.painter().image(
                tex.id(),
                fit,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        } else {
            let msg = self
                .trim
                .preview_err
                .as_deref()
                .unwrap_or("Loading video preview...");
            ui.painter().text(
                stage_rect.center(),
                egui::Align2::CENTER_CENTER,
                msg,
                egui::FontId::proportional(13.0),
                theme::MUTED,
            );
        }

        ui.add_space(10.0);

        // 2. Transport + Timeline card.
        theme::card_frame(12).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let (icon, label) = if self.trim.playing {
                    (Icon::Pause, "Pause")
                } else {
                    (Icon::Play, "Play")
                };
                if theme::pill(ui, icon, label, true).clicked() {
                    if self.trim.pos_ms + 1 >= self.trim.duration_ms {
                        self.trim.pos_ms = 0;
                    }
                    self.trim.playing = !self.trim.playing;
                    if self.trim.playing {
                        play_at = Some(self.trim.pos_ms);
                        pause = false;
                    } else {
                        pause = true;
                    }
                }
                if ui.button("-1s").clicked() {
                    self.trim.pos_ms = self.trim.pos_ms.saturating_sub(1000);
                    self.trim.playing = false;
                    pause = true;
                }
                if ui.button("+1s").clicked() {
                    self.trim.pos_ms = self
                        .trim
                        .pos_ms
                        .saturating_add(1000)
                        .min(self.trim.duration_ms.saturating_sub(1));
                    self.trim.playing = false;
                    pause = true;
                }
                let kept = kept_duration_ms(&self.trim.cuts, self.trim.duration_ms);
                ui.label(
                    egui::RichText::new(format!(
                        "{} / {}   ·   Kept: {}",
                        fmt_time(self.trim.pos_ms),
                        fmt_time(self.trim.duration_ms),
                        fmt_time(kept)
                    ))
                    .monospace()
                    .size(12.5)
                    .color(theme::TEXT),
                );
                ui.with_layout(crate::far_layout(), |ui| {
                    ui.checkbox(&mut self.trim.skip_cuts, "Skip cuts");
                    let ff_label = match &self.trim.ffmpeg {
                        Some(info) if info.source == FfmpegSource::Local => {
                            ("ffmpeg: local", theme::OK)
                        }
                        Some(_) => ("ffmpeg: PATH", theme::OK),
                        None => ("ffmpeg: missing", theme::DANGER_HOVER),
                    };
                    ui.label(
                        egui::RichText::new(ff_label.0)
                            .size(11.5)
                            .color(ff_label.1),
                    );
                });
            });
            ui.add_space(6.0);
            if draw_timeline(ui, &mut self.trim) {
                play_at = None;
                pause = true;
            }
        });

        ui.add_space(10.0);

        // 3. Controls, deleted ranges list & Export strip.
        theme::card_frame(12).show(ui, |ui| {
            self.trim_controls_and_cuts(ui);
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);
            open_out = self.trim_export_strip(ui);
        });

        let want = self.trim.pos_ms;
        let stale = self.trim.shown_ms.is_none_or(|s| s.abs_diff(want) >= 33);
        if self.trim.playing {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
        if let Some(ms) = play_at {
            let _ = self
                .session
                .dispatch("video.audio.play", &json!({ "path": &self.trim.path, "ms": ms }));
        } else if pause {
            let _ = self.session.dispatch("video.audio.pause", &json!({}));
        }
        if stale {
            self.trim.update_frame(ctx, &self.session, want);
        }
        if let Some(out) = open_out {
            self.trim.stop_audio(&mut self.session);
            self.open_video_file(&out);
            self.enter_view(ctx, View::Editor);
        }
    }

    fn trim_controls_and_cuts(&mut self, ui: &mut egui::Ui) {
        let busy = self.trim.job.is_some();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let in_text = self
                .trim
                .mark_in
                .map_or_else(|| "Mark In".to_string(), |m| format!("In: {}", fmt_time(m)));
            if ui.add_enabled(!busy, egui::Button::new(in_text)).clicked() {
                self.trim.mark_in = Some(self.trim.pos_ms);
            }
            let out_text = self
                .trim
                .mark_out
                .map_or_else(|| "Mark Out".to_string(), |m| format!("Out: {}", fmt_time(m)));
            if ui.add_enabled(!busy, egui::Button::new(out_text)).clicked() {
                self.trim.mark_out = Some(self.trim.pos_ms);
            }
            let can_add = !busy && self.trim.mark_in.is_some() && self.trim.mark_out.is_some();
            if theme::pill_enabled(ui, Icon::Scissors, "Add Cut", true, can_add).clicked() {
                self.trim.add_marked_cut();
            }
            if !self.trim.cuts.is_empty()
                && theme::danger_pill(ui, Icon::Trash, "Clear All", !busy).clicked()
            {
                self.trim.cuts.clear();
                self.trim.selected_cut = None;
                self.trim.message = None;
            }
        });
        if self.trim.cuts.is_empty() {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(
                    "Scrub to a start time, click Mark In, scrub to an end time, click Mark Out, then Add Cut.",
                )
                .size(12.0)
                .color(theme::MUTED),
            );
            return;
        }
        ui.add_space(6.0);
        let mut remove_idx: Option<usize> = None;
        let mut jump_ms: Option<u64> = None;
        egui::ScrollArea::vertical()
            .max_height(88.0)
            .show(ui, |ui| {
                for (i, c) in self.trim.cuts.iter().enumerate() {
                    let row_frame = egui::Frame::default()
                        .fill(if self.trim.selected_cut == Some(i) {
                            theme::SELECTED_BG
                        } else {
                            theme::BG
                        })
                        .stroke(Stroke::new(1.0, theme::BORDER))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(egui::Margin::symmetric(10, 4));
                    row_frame.show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let dur = c.end_ms.saturating_sub(c.start_ms);
                            ui.label(
                                egui::RichText::new(format!(
                                    "Cut {}   {} – {}   ({})",
                                    i + 1,
                                    fmt_time(c.start_ms),
                                    fmt_time(c.end_ms),
                                    fmt_time(dur)
                                ))
                                .monospace()
                                .size(12.0)
                                .color(theme::TEXT),
                            );
                            ui.with_layout(crate::far_layout(), |ui| {
                                if theme::danger_pill(ui, Icon::Trash, "Remove", !busy).clicked() {
                                    remove_idx = Some(i);
                                }
                                if ui.button("Jump").clicked() {
                                    self.trim.selected_cut = Some(i);
                                    jump_ms = Some(c.start_ms);
                                }
                            });
                        });
                    });
                }
            });
        if let Some(i) = remove_idx
            && i < self.trim.cuts.len()
        {
            self.trim.cuts.remove(i);
            self.trim.selected_cut = None;
        }
        if let Some(ms) = jump_ms {
            self.trim.pos_ms = ms.min(self.trim.duration_ms.saturating_sub(1));
            self.trim.playing = false;
            let _ = self.session.dispatch("video.audio.pause", &json!({}));
        }
    }

    fn trim_export_strip(&mut self, ui: &mut egui::Ui) -> Option<String> {
        let mut open_out = None;
        let busy = self.trim.job.is_some();
        let has_ffmpeg = self.trim.ffmpeg.is_some();

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let cur = match self.trim.mode {
                ExportMode::Accurate => "Accurate (libx264 + AAC)",
                ExportMode::FastCopy => "Fast copy (no re-encode)",
            };
            ui.add_enabled_ui(!busy, |ui| {
                egui::ComboBox::from_id_salt("trim_export_mode")
                    .selected_text(cur)
                    .width(210.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.trim.mode,
                            ExportMode::Accurate,
                            "Accurate (libx264 + AAC)",
                        );
                        ui.selectable_value(
                            &mut self.trim.mode,
                            ExportMode::FastCopy,
                            "Fast copy (no re-encode)",
                        );
                    })
                    .response
                    .on_hover_text(
                        "Accurate re-encodes for frame-exact cuts and reliable A/V sync. Fast copy snaps to keyframes.",
                    );
            });

            if busy {
                ui.add(
                    egui::ProgressBar::new(self.trim.progress)
                        .desired_width(180.0)
                        .text(format!("{:.0}%", self.trim.progress * 100.0)),
                );
                if theme::danger_pill(ui, Icon::Close, "Cancel", true).clicked()
                    && let Some(j) = &self.trim.job
                {
                    j.cancel();
                }
            } else {
                let can_export = has_ffmpeg && !self.trim.cuts.is_empty();
                if theme::pill_enabled(ui, Icon::Export, "Export", true, can_export).clicked() {
                    self.start_trim_export();
                }
            }

            if let Some(out) = self.trim.last_output.clone()
                && !busy
            {
                if ui.button("Open video").clicked() {
                    open_out = Some(out.clone());
                }
                if ui.button("Show in folder").clicked() {
                    screenit_platform::shell::reveal(Path::new(&out));
                }
            }
        });

        if !has_ffmpeg {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(
                    "ffmpeg.exe was not found next to screenit.exe or in PATH. Place ffmpeg.exe beside screenit.exe to enable video export.",
                )
                .size(12.0)
                .color(theme::WARN_TEXT),
            );
        } else if let Some((is_err, text)) = &self.trim.message {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(text)
                    .size(12.0)
                    .color(if *is_err {
                        theme::DANGER_HOVER
                    } else {
                        theme::OK
                    }),
            );
        }
        open_out
    }

    fn start_trim_export(&mut self) {
        let Some(ff) = self.trim.ffmpeg.clone() else {
            self.trim.message = Some((true, "ffmpeg.exe is not available.".to_string()));
            return;
        };
        let src = PathBuf::from(&self.trim.path);
        let default_path = default_trimmed_path(&src);
        let default_name = default_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "video_trimmed.mp4".to_string());
        let Some(chosen) = ask_save_path("Export trimmed MP4", &default_name, &[("MP4 video", "*.mp4")])
        else {
            return;
        };
        let mut out = PathBuf::from(chosen);
        if out
            .extension()
            .is_none_or(|e| !e.eq_ignore_ascii_case("mp4"))
        {
            out.set_extension("mp4");
        }
        if is_same_file(&src, &out) {
            self.trim.message = Some((
                true,
                "Please choose a new filename so the original recording is not overwritten."
                    .to_string(),
            ));
            return;
        }
        self.trim.progress = 0.0;
        self.trim.last_output = None;
        self.trim.message = Some((false, "Exporting trimmed video...".to_string()));
        self.trim.job = Some(start_export(ExportRequest {
            ffmpeg: ff.path,
            input: src,
            output: out,
            duration_ms: self.trim.duration_ms,
            has_audio: self.trim.has_audio,
            cuts: self.trim.cuts.clone(),
            mode: self.trim.mode,
        }));
    }
}
