//! Snagit-style inline video editor and trimmer inside `View::Editor`.
//!
//! Displays an async-decoded preview stage (<= 1280px wide, zero UI-thread stalling) above a
//! filmstrip timeline with joined draggable green (start) and red (end) selection handles,
//! one-click Cut / Keep only, Undo / Redo for cuts, click-to-restore cut regions, and background
//! MP4 export via `ffmpeg.exe`.

use crate::icons::{self, Icon};
use crate::trim_ffmpeg::{
    CutRange, ExportJob, ExportMode, ExportRequest, ExportUpdate, FfmpegInfo, FfmpegSource,
    cut_seam_positions, default_trimmed_path, extract_frame_png, find_ffmpeg, find_ffprobe,
    is_same_file, kept_duration_ms, kept_to_source, merge_cuts, source_to_kept, start_export,
};
use crate::video_worker::{PREVIEW_DRAG_MAX_W, PREVIEW_MAX_W, VideoWorker, WorkerMsg};
use crate::{UiApp, default_filename, theme};
use eframe::egui::{self, Color32, CursorIcon, Pos2, Rect, Sense, Stroke, Vec2};
use screenit_engine::Session;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const FILMSTRIP_COUNT: usize = 16;
const TIMELINE_H: f32 = 72.0;
const HANDLE_W: f32 = 18.0;
const HANDLE_PROTRUDE: f32 = 5.0;
const DRAG_SEEK_MS: u64 = 50;
const MIN_SEL_MS: u64 = 100;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragMode {
    Playhead,
    StartHandle,
    EndHandle,
}

pub(crate) struct VideoEditor {
    pub path: String,
    job_id: u64,
    pub duration_ms: u64,
    has_audio: bool,
    pub pos_ms: u64,
    pub playing: bool,
    last_tick: Instant,
    last_seek_at: Instant,
    requested_ms: Option<u64>,
    requested_hi_res: bool,
    pending_hi_res: bool,
    skip_cuts: bool,
    mark_in_active: bool,
    sel_start_ms: u64,
    sel_end_ms: u64,
    drag_mode: Option<DragMode>,
    pub cuts: Vec<CutRange>,
    saved_cuts: Vec<CutRange>,
    export_cuts_snapshot: Vec<CutRange>,
    undo_stack: Vec<Vec<CutRange>>,
    redo_stack: Vec<Vec<CutRange>>,
    preview_tex: Option<egui::TextureHandle>,
    preview_err: Option<String>,
    filmstrip: Vec<Option<egui::TextureHandle>>,
    thumbs_requested: bool,
    ffmpeg: Option<FfmpegInfo>,
    ffprobe: Option<PathBuf>,
    mode: ExportMode,
    job: Option<ExportJob>,
    progress: f32,
    message: Option<(bool, String)>,
    last_output: Option<String>,
}

impl Default for VideoEditor {
    fn default() -> Self {
        Self {
            path: String::new(),
            job_id: 0,
            duration_ms: 1,
            has_audio: false,
            pos_ms: 0,
            playing: false,
            last_tick: Instant::now(),
            last_seek_at: Instant::now(),
            requested_ms: None,
            requested_hi_res: false,
            pending_hi_res: false,
            skip_cuts: true,
            mark_in_active: false,
            sel_start_ms: 0,
            sel_end_ms: 0,
            drag_mode: None,
            cuts: Vec::new(),
            saved_cuts: Vec::new(),
            export_cuts_snapshot: Vec::new(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            preview_tex: None,
            preview_err: None,
            filmstrip: vec![None; FILMSTRIP_COUNT],
            thumbs_requested: false,
            ffmpeg: None,
            ffprobe: None,
            mode: ExportMode::Accurate,
            job: None,
            progress: 0.0,
            message: None,
            last_output: None,
        }
    }
}

impl VideoEditor {
    pub(crate) fn is_open(&self) -> bool {
        !self.path.is_empty()
    }

    pub(crate) fn has_selection(&self) -> bool {
        self.sel_end_ms > self.sel_start_ms.saturating_add(MIN_SEL_MS)
    }

    pub(crate) fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub(crate) fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub(crate) fn is_exporting(&self) -> bool {
        self.job.is_some()
    }

    pub(crate) fn has_unsaved_edits(&self) -> bool {
        self.is_open() && !self.cuts.is_empty() && self.cuts != self.saved_cuts
    }

    pub(crate) fn discard_edits(&mut self) {
        if let Some(j) = self.job.take() {
            j.cancel();
        }
        self.cuts.clear();
        self.saved_cuts.clear();
        self.export_cuts_snapshot.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.snap_handles_to_playhead();
        self.progress = 0.0;
        self.message = None;
    }

    pub(crate) fn open(
        &mut self,
        path: &str,
        known_duration_ms: Option<u64>,
        worker: &VideoWorker,
        ctx: &egui::Context,
    ) {
        if let Some(j) = self.job.take() {
            j.cancel();
        }
        self.job_id = self.job_id.wrapping_add(1);
        self.ffmpeg = find_ffmpeg();
        self.ffprobe = find_ffprobe();
        worker.set_tools(
            self.ffmpeg.as_ref().map(|f| f.path.clone()),
            self.ffprobe.clone(),
            ctx,
        );
        self.path = path.to_string();
        self.duration_ms = known_duration_ms.unwrap_or(1).max(1);
        self.has_audio = false;
        self.pos_ms = 0;
        self.playing = false;
        self.last_tick = Instant::now();
        self.last_seek_at = Instant::now();
        self.sel_start_ms = 0;
        self.sel_end_ms = 0;
        self.mark_in_active = false;
        self.drag_mode = None;
        self.cuts.clear();
        self.saved_cuts.clear();
        self.export_cuts_snapshot.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.preview_tex = None;
        self.preview_err = None;
        self.filmstrip = vec![None; FILMSTRIP_COUNT];
        self.thumbs_requested = false;
        self.progress = 0.0;
        self.message = None;
        self.last_output = None;

        let p = PathBuf::from(path);
        worker.request_probe(self.job_id, p.clone(), ctx);
        // Fast 854px first frame immediately so editing starts without waiting on a full-res seek.
        self.requested_ms = Some(0);
        self.requested_hi_res = false;
        self.pending_hi_res = false;
        worker.request_seek(self.job_id, p, 0, PREVIEW_DRAG_MAX_W, ctx);
        if known_duration_ms.is_some_and(|d| d > 1) {
            self.thumbs_requested = true;
            worker.request_filmstrip(
                self.job_id,
                PathBuf::from(path),
                self.duration_ms,
                FILMSTRIP_COUNT,
                ctx,
            );
        }
    }

    pub(crate) fn close(&mut self, session: &mut Session) {
        self.close_with_worker(session, None);
    }

    pub(crate) fn close_with_worker(
        &mut self,
        session: &mut Session,
        worker: Option<&VideoWorker>,
    ) {
        if let Some(j) = self.job.take() {
            j.cancel();
        }
        if let Some(w) = worker {
            w.cancel_job(self.job_id);
        }
        self.stop_audio(session);
        self.job_id = self.job_id.wrapping_add(1);
        self.path.clear();
        self.duration_ms = 1;
        self.has_audio = false;
        self.pos_ms = 0;
        self.mark_in_active = false;
        self.requested_ms = None;
        self.requested_hi_res = false;
        self.pending_hi_res = false;
        self.sel_start_ms = 0;
        self.sel_end_ms = 0;
        self.drag_mode = None;
        self.thumbs_requested = false;
        self.progress = 0.0;
        self.preview_tex = None;
        self.preview_err = None;
        self.filmstrip = vec![None; FILMSTRIP_COUNT];
        self.cuts.clear();
        self.saved_cuts.clear();
        self.export_cuts_snapshot.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.message = None;
        self.last_output = None;
    }

    pub(crate) fn stop_audio(&mut self, session: &mut Session) {
        self.playing = false;
        let _ = session.dispatch("video.audio.stop", &json!({}));
    }

    pub(crate) fn on_worker_msg(
        &mut self,
        msg: WorkerMsg,
        worker: &VideoWorker,
        ctx: &egui::Context,
    ) {
        match msg {
            WorkerMsg::Probe {
                job_id,
                duration_ms,
                has_audio,
            } if job_id == self.job_id => {
                if duration_ms > 1 || self.duration_ms <= 1 {
                    self.duration_ms = duration_ms.max(1);
                }
                self.has_audio = has_audio;
                if !self.thumbs_requested && self.duration_ms > 1 {
                    self.thumbs_requested = true;
                    worker.request_filmstrip(
                        self.job_id,
                        PathBuf::from(&self.path),
                        self.duration_ms,
                        FILMSTRIP_COUNT,
                        ctx,
                    );
                }
            }
            WorkerMsg::Frame { job_id, ms, image } if job_id == self.job_id => match image {
                Ok(ci) => {
                    let max_side = ctx.input(|i| i.max_texture_side).max(64);
                    if ci.size[0] <= max_side && ci.size[1] <= max_side {
                        match &mut self.preview_tex {
                            Some(tex) => tex.set(ci, egui::TextureOptions::LINEAR),
                            None => {
                                self.preview_tex = Some(ctx.load_texture(
                                    "video-editor-preview",
                                    ci,
                                    egui::TextureOptions::LINEAR,
                                ));
                            }
                        }
                        self.preview_err = None;
                    }
                    let _ = ms;
                }
                Err(e) => {
                    self.preview_err = Some(e);
                    self.playing = false;
                }
            },
            WorkerMsg::Thumb {
                job_id,
                index,
                image,
            } if job_id == self.job_id => {
                let max_side = ctx.input(|i| i.max_texture_side).max(64);
                if image.size[0] <= max_side
                    && image.size[1] <= max_side
                    && let Some(slot) = self.filmstrip.get_mut(index)
                {
                    *slot = Some(ctx.load_texture(
                        format!("filmstrip-{job_id}-{index}"),
                        image,
                        egui::TextureOptions::LINEAR,
                    ));
                }
            }
            WorkerMsg::ThumbBatch { job_id, images } if job_id == self.job_id => {
                let max_side = ctx.input(|i| i.max_texture_side).max(64);
                for (index, image) in images {
                    if image.size[0] <= max_side
                        && image.size[1] <= max_side
                        && let Some(slot) = self.filmstrip.get_mut(index)
                    {
                        *slot = Some(ctx.load_texture(
                            format!("filmstrip-{job_id}-{index}"),
                            image,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    fn snap_handles_to_playhead(&mut self) {
        self.sel_start_ms = self.pos_ms;
        self.sel_end_ms = self.pos_ms;
        self.mark_in_active = false;
    }

    fn push_undo(&mut self) {
        const MAX_UNDO: usize = 100;
        if self.undo_stack.len() >= MAX_UNDO {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(self.cuts.clone());
        self.redo_stack.clear();
    }

    pub(crate) fn undo_cut(&mut self) {
        if let Some(prev) = self.undo_stack.pop() {
            self.redo_stack.push(self.cuts.clone());
            self.cuts = prev;
            self.message = None;
        }
    }

    pub(crate) fn redo_cut(&mut self) {
        if let Some(next) = self.redo_stack.pop() {
            self.undo_stack.push(self.cuts.clone());
            self.cuts = next;
            self.message = None;
        }
    }

    pub(crate) fn cut_selection(&mut self) {
        if !self.has_selection() {
            return;
        }
        let mut next = self.cuts.clone();
        next.push(CutRange {
            start_ms: self.sel_start_ms,
            end_ms: self.sel_end_ms,
        });
        if kept_duration_ms(&next, self.duration_ms) == 0 {
            self.message = Some((
                true,
                "Cannot remove the entire video. Leave at least one moment.".to_string(),
            ));
            return;
        }
        self.push_undo();
        let kept_pos = source_to_kept(self.sel_start_ms, &self.cuts, self.duration_ms);
        self.cuts = merge_cuts(&next, self.duration_ms);
        self.pos_ms = kept_to_source(kept_pos, &self.cuts, self.duration_ms);
        self.snap_handles_to_playhead();
        self.message = None;
    }

    fn keep_only_selection(&mut self) {
        if !self.has_selection() {
            return;
        }
        let mut next = Vec::new();
        if self.sel_start_ms > 0 {
            next.push(CutRange {
                start_ms: 0,
                end_ms: self.sel_start_ms,
            });
        }
        if self.sel_end_ms < self.duration_ms {
            next.push(CutRange {
                start_ms: self.sel_end_ms,
                end_ms: self.duration_ms,
            });
        }
        if next.is_empty() {
            self.snap_handles_to_playhead();
            return;
        }
        self.push_undo();
        self.cuts = merge_cuts(&next, self.duration_ms);
        self.pos_ms = self.sel_start_ms;
        self.snap_handles_to_playhead();
        self.message = None;
    }

    fn restore_cut(&mut self, index: usize) {
        if index < self.cuts.len() {
            self.push_undo();
            self.cuts.remove(index);
            self.message = None;
        }
    }

    fn tick(&mut self) -> Option<u64> {
        let now = Instant::now();
        let mut jumped = None;
        if self.playing {
            let dt = now.saturating_duration_since(self.last_tick).as_millis() as u64;
            let mut next = self.pos_ms.saturating_add(dt);
            if self.skip_cuts {
                for c in merge_cuts(&self.cuts, self.duration_ms) {
                    if next >= c.start_ms && next < c.end_ms {
                        next = c.end_ms;
                        jumped = Some(next);
                    }
                }
            }
            if next >= self.duration_ms {
                let kept_end = kept_duration_ms(&self.cuts, self.duration_ms).saturating_sub(1);
                self.pos_ms = kept_to_source(kept_end, &self.cuts, self.duration_ms);
                self.playing = false;
                jumped = None;
            } else {
                self.pos_ms = next;
            }
            if !self.mark_in_active {
                self.snap_handles_to_playhead();
            } else {
                self.sel_end_ms = self.pos_ms.max(self.sel_start_ms);
            }
        }
        self.last_tick = now;
        jumped
    }

    fn poll_export(&mut self, ctx: &egui::Context) -> Option<bool> {
        let Some(job) = &self.job else { return None };
        let mut finished: Option<bool> = None;
        while let Ok(ev) = job.rx.try_recv() {
            match ev {
                ExportUpdate::Progress(p) => self.progress = p.clamp(0.0, 1.0),
                ExportUpdate::Done(out) => {
                    self.progress = 1.0;
                    self.saved_cuts = self.export_cuts_snapshot.clone();
                    self.last_output = Some(out.clone());
                    self.message = Some((false, format!("Saved trimmed copy to {out}")));
                    finished = Some(true);
                }
                ExportUpdate::Failed(err) => {
                    self.message = Some((true, err));
                    finished = Some(false);
                }
                ExportUpdate::Cancelled => {
                    self.message = Some((false, "Export cancelled.".to_string()));
                    finished = Some(false);
                }
            }
        }
        if finished.is_some() {
            self.job = None;
        } else {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        finished
    }
}

fn fmt_time(ms: u64) -> String {
    let total_s = ms / 1000;
    let tenths = (ms % 1000) / 100;
    format!("{:02}:{:02}.{}", total_s / 60, total_s % 60, tenths)
}

fn fmt_span(ms: u64) -> String {
    let tenths = ms / 100;
    format!("{}.{}s", tenths / 10, tenths % 10)
}

fn tick_step_ms(duration_ms: u64) -> u64 {
    for step in [1_000u64, 2_000, 5_000, 10_000, 15_000, 30_000, 60_000] {
        if duration_ms / step <= 10 {
            return step;
        }
    }
    120_000
}

fn paint_filmstrip(p: &egui::Painter, track: Rect, ed: &VideoEditor, kept_len: u64) {
    p.rect_filled(track, 6.0, theme::BG);
    let n = ed.filmstrip.len().max(1);
    let cell_w = track.width() / n as f32;
    let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    let src_dur = ed.duration_ms.max(1);
    for i in 0..n {
        let cell = Rect::from_min_size(
            Pos2::new(track.min.x + i as f32 * cell_w, track.min.y),
            Vec2::new(cell_w, track.height()),
        );
        // Map each kept-timeline cell back to its source thumbnail so cut sections vanish at once.
        let kept_ms = kept_len.saturating_mul(i as u64 * 2 + 1) / (n as u64 * 2);
        let src_ms = kept_to_source(kept_ms, &ed.cuts, src_dur);
        let src_idx = ((src_ms.saturating_mul(n as u64)) / src_dur).min((n - 1) as u64) as usize;
        if let Some(Some(tex)) = ed.filmstrip.get(src_idx) {
            p.image(tex.id(), cell.shrink(0.5), uv, Color32::WHITE);
        } else {
            let tint = if i % 2 == 0 {
                theme::SURFACE
            } else {
                theme::BG
            };
            p.rect_filled(cell.shrink(0.5), 0.0, tint);
        }
    }
    p.rect_stroke(
        track,
        6.0,
        Stroke::new(1.0, theme::BORDER),
        egui::StrokeKind::Inside,
    );
}

fn paint_cut_seams(
    p: &egui::Painter,
    track: Rect,
    ed: &VideoEditor,
    kept_len: u64,
    hover: Option<Pos2>,
) -> Option<usize> {
    let dur = kept_len.max(1) as f32;
    let x_for = |ms: u64| track.min.x + (ms.min(kept_len) as f32 / dur) * track.width();
    let mut hovered_cut = None;
    for (i, seam_ms) in cut_seam_positions(&ed.cuts, ed.duration_ms) {
        let sx = x_for(seam_ms);
        let hit = Rect::from_min_max(
            Pos2::new(sx - 6.0, track.min.y - 2.0),
            Pos2::new(sx + 6.0, track.max.y + 2.0),
        );
        let is_hover = hover.is_some_and(|hp| hit.contains(hp));
        if is_hover {
            hovered_cut = Some(i);
        }
        let col = if is_hover {
            theme::DANGER_HOVER
        } else {
            Color32::from_rgb(0xFF, 0x6B, 0x63)
        };
        p.line_segment(
            [Pos2::new(sx, track.min.y), Pos2::new(sx, track.max.y)],
            Stroke::new(if is_hover { 3.5 } else { 2.5 }, col),
        );
        let dot = Rect::from_center_size(Pos2::new(sx, track.min.y + 4.0), Vec2::new(8.0, 8.0));
        p.rect_filled(dot, 2.0, col);
    }
    hovered_cut
}

fn hit_zones(track: Rect, ed: &VideoEditor, kept_len: u64) -> (Rect, Rect, f32, f32) {
    let dur = kept_len.max(1) as f32;
    let x_for = |ms: u64| track.min.x + (ms.min(kept_len) as f32 / dur) * track.width();
    let ks = source_to_kept(ed.sel_start_ms, &ed.cuts, ed.duration_ms);
    let ke = source_to_kept(ed.sel_end_ms, &ed.cuts, ed.duration_ms);
    let sx = x_for(ks);
    let ex = x_for(ke);
    let pad_y = 8.0;
    let start_zone = Rect::from_min_max(
        Pos2::new(sx - HANDLE_W - 10.0, track.min.y - pad_y),
        Pos2::new(sx + 6.0, track.max.y + pad_y),
    );
    let end_zone = Rect::from_min_max(
        Pos2::new(ex - 6.0, track.min.y - pad_y),
        Pos2::new(ex + HANDLE_W + 10.0, track.max.y + pad_y),
    );
    (start_zone, end_zone, sx, ex)
}

fn pick_drag_mode(origin: Pos2, track: Rect, ed: &VideoEditor, kept_len: u64) -> DragMode {
    let dur = kept_len.max(1) as f32;
    let kp = source_to_kept(ed.pos_ms, &ed.cuts, ed.duration_ms);
    let px = track.min.x + (kp.min(kept_len) as f32 / dur) * track.width();
    if origin.y < track.min.y + 2.0 && (origin.x - px).abs() <= 14.0 {
        return DragMode::Playhead;
    }
    let (start_zone, end_zone, sx, ex) = hit_zones(track, ed, kept_len);
    if !ed.has_selection() {
        if origin.x < sx && start_zone.contains(origin) {
            return DragMode::StartHandle;
        }
        if origin.x >= sx && end_zone.contains(origin) {
            return DragMode::EndHandle;
        }
        return DragMode::Playhead;
    }
    let in_s = start_zone.contains(origin);
    let in_e = end_zone.contains(origin);
    if in_s && in_e {
        if (origin.x - sx).abs() <= (origin.x - ex).abs() {
            DragMode::StartHandle
        } else {
            DragMode::EndHandle
        }
    } else if in_s {
        DragMode::StartHandle
    } else if in_e {
        DragMode::EndHandle
    } else {
        DragMode::Playhead
    }
}

fn paint_grip_tab(p: &egui::Painter, tab: Rect, color: Color32, active: bool) {
    p.rect_filled(tab, 4.0, color);
    let border = if active {
        Stroke::new(1.5, Color32::WHITE)
    } else {
        Stroke::new(1.0, Color32::from_black_alpha(130))
    };
    p.rect_stroke(tab, 4.0, border, egui::StrokeKind::Inside);
    let cx = tab.center().x;
    for dx in [-2.5_f32, 2.5_f32] {
        p.line_segment(
            [
                Pos2::new(cx + dx, tab.min.y + 18.0),
                Pos2::new(cx + dx, tab.max.y - 18.0),
            ],
            Stroke::new(1.5, Color32::from_white_alpha(230)),
        );
    }
}

fn paint_handles(
    p: &egui::Painter,
    track: Rect,
    ed: &VideoEditor,
    kept_len: u64,
    hover: Option<Pos2>,
) {
    let dur = kept_len.max(1) as f32;
    let x_for = |ms: u64| track.min.x + (ms.min(kept_len) as f32 / dur) * track.width();
    let ks = source_to_kept(ed.sel_start_ms, &ed.cuts, ed.duration_ms);
    let ke = source_to_kept(ed.sel_end_ms, &ed.cuts, ed.duration_ms);
    let kp = source_to_kept(ed.pos_ms, &ed.cuts, ed.duration_ms);
    let sx = x_for(ks);
    let ex = x_for(ke);
    let px = x_for(kp);

    if ed.has_selection() && ke > ks {
        let sel = Rect::from_min_max(
            Pos2::new(sx, track.min.y + 1.0),
            Pos2::new(ex, track.max.y - 1.0),
        );
        p.rect_filled(sel, 2.0, theme::DANGER.gamma_multiply(0.30));
        p.line_segment(
            [
                Pos2::new(sx, track.min.y + 1.0),
                Pos2::new(ex, track.min.y + 1.0),
            ],
            Stroke::new(2.0, theme::SELECTED_BORDER),
        );
        p.line_segment(
            [
                Pos2::new(sx, track.max.y - 1.0),
                Pos2::new(ex, track.max.y - 1.0),
            ],
            Stroke::new(2.0, theme::SELECTED_BORDER),
        );
        let span = ke.saturating_sub(ks);
        if sel.width() >= 54.0 {
            p.text(
                sel.center(),
                egui::Align2::CENTER_CENTER,
                fmt_span(span),
                egui::FontId::monospace(11.0),
                Color32::WHITE,
            );
        }
    }

    // Playhead stem and draggable top cap in the ruler bar.
    p.line_segment(
        [
            Pos2::new(px, track.min.y - 4.0),
            Pos2::new(px, track.max.y + 4.0),
        ],
        Stroke::new(2.0, Color32::WHITE),
    );
    let cap = Rect::from_center_size(Pos2::new(px, track.min.y - 9.0), Vec2::new(12.0, 9.0));
    p.rect_filled(cap, 3.0, Color32::WHITE);

    let hover_mode = hover.map(|hp| pick_drag_mode(hp, track, ed, kept_len));
    let start_active = ed.drag_mode == Some(DragMode::StartHandle)
        || (ed.drag_mode.is_none() && hover_mode == Some(DragMode::StartHandle));
    let end_active = ed.drag_mode == Some(DragMode::EndHandle)
        || (ed.drag_mode.is_none() && hover_mode == Some(DragMode::EndHandle));

    let start_tab = Rect::from_min_max(
        Pos2::new(sx - HANDLE_W, track.min.y - HANDLE_PROTRUDE),
        Pos2::new(sx, track.max.y + HANDLE_PROTRUDE),
    );
    paint_grip_tab(
        p,
        start_tab,
        if start_active {
            theme::HANDLE_IN_HOVER
        } else {
            theme::HANDLE_IN
        },
        start_active,
    );

    let end_tab = Rect::from_min_max(
        Pos2::new(ex, track.min.y - HANDLE_PROTRUDE),
        Pos2::new(ex + HANDLE_W, track.max.y + HANDLE_PROTRUDE),
    );
    paint_grip_tab(
        p,
        end_tab,
        if end_active {
            theme::HANDLE_OUT_HOVER
        } else {
            theme::HANDLE_OUT
        },
        end_active,
    );
}

struct TimelineOutcome {
    scrubbed: bool,
    drag_ended: bool,
    restore_cut: Option<usize>,
}

fn apply_timeline_input(
    resp: &egui::Response,
    ed: &mut VideoEditor,
    kept_len: u64,
    track: Rect,
    hover: Option<Pos2>,
    hovered_cut: Option<usize>,
    blocked: bool,
) -> (TimelineOutcome, Option<String>) {
    let mut out = TimelineOutcome {
        scrubbed: false,
        drag_ended: false,
        restore_cut: None,
    };
    let dur = kept_len.max(1) as f32;
    let src_dur = ed.duration_ms;
    let cuts_snap = ed.cuts.clone();
    let ms_for = |x: f32| {
        let f = ((x - track.min.x) / track.width().max(1.0)).clamp(0.0, 1.0);
        let k_ms = (f * dur).round() as u64;
        kept_to_source(k_ms, &cuts_snap, src_dur)
    };
    let (pressed, down, released, press_origin, latest_pos) = ui_input_ptr(&resp.ctx);
    let hover_mode = hover.map(|hp| pick_drag_mode(hp, track, ed, kept_len));
    let on_handle = matches!(
        hover_mode,
        Some(DragMode::StartHandle | DragMode::EndHandle)
    );
    if ed.drag_mode.is_some() {
        resp.ctx.set_cursor_icon(CursorIcon::Grabbing);
    } else if on_handle {
        resp.ctx.set_cursor_icon(CursorIcon::Grab);
    }

    // Drive handle & playhead dragging directly from raw primary pointer state so grip is never
    // lost if the cursor moves slightly outside the filmstrip or past a selection threshold.
    if !blocked
        && ed.drag_mode.is_none()
        && pressed
        && let Some(origin) = press_origin.or(hover)
        && Rect::from_min_max(
            Pos2::new(track.min.x - HANDLE_W - 12.0, track.min.y - 22.0),
            Pos2::new(track.max.x + HANDLE_W + 12.0, track.max.y + 6.0),
        )
        .contains(origin)
    {
        let mode = pick_drag_mode(origin, track, ed, kept_len);
        let click_on_cut =
            hovered_cut.is_some() && !matches!(mode, DragMode::StartHandle | DragMode::EndHandle);
        if !click_on_cut {
            ed.drag_mode = Some(mode);
            ed.playing = false;
            out.scrubbed = true;
            if mode == DragMode::Playhead {
                ed.pos_ms = ms_for(origin.x).min(ed.duration_ms.saturating_sub(1));
                ed.snap_handles_to_playhead();
            }
        }
    }
    if ed.drag_mode.is_some() && down {
        if let Some(pos) = latest_pos.or(resp.interact_pointer_pos()) {
            apply_timeline_drag(ed, ms_for(pos.x).min(ed.duration_ms));
            ed.playing = false;
            out.scrubbed = true;
        }
    }
    if ed.drag_mode.is_some() && (released || !down) {
        ed.drag_mode = None;
        out.drag_ended = true;
    }
    if resp.clicked()
        && ed.drag_mode.is_none()
        && !on_handle
        && let Some(idx) = hovered_cut
    {
        out.restore_cut = Some(idx);
    }
    let tip = hovered_cut
        .filter(|_| ed.drag_mode.is_none() && !on_handle)
        .and_then(|idx| ed.cuts.get(idx))
        .map(|c| {
            let dur_s = fmt_span(c.end_ms.saturating_sub(c.start_ms));
            format!("Cut removed ({dur_s}) — click seam to restore")
        });
    (out, tip)
}

fn ui_input_ptr(ctx: &egui::Context) -> (bool, bool, bool, Option<Pos2>, Option<Pos2>) {
    ctx.input(|i| {
        (
            i.pointer.primary_pressed(),
            i.pointer.primary_down(),
            i.pointer.primary_released(),
            i.pointer.press_origin(),
            i.pointer.latest_pos(),
        )
    })
}

fn apply_timeline_drag(ed: &mut VideoEditor, m: u64) {
    match ed.drag_mode {
        Some(DragMode::StartHandle) => {
            ed.sel_start_ms = m.min(ed.sel_end_ms);
            ed.pos_ms = ed.sel_start_ms.min(ed.duration_ms.saturating_sub(1));
        }
        Some(DragMode::EndHandle) => {
            ed.sel_end_ms = m.max(ed.sel_start_ms);
            ed.pos_ms = ed.sel_end_ms.min(ed.duration_ms.saturating_sub(1));
        }
        _ => {
            ed.pos_ms = m.min(ed.duration_ms.saturating_sub(1));
            ed.snap_handles_to_playhead();
        }
    }
}

fn draw_snagit_timeline(ui: &mut egui::Ui, ed: &mut VideoEditor, blocked: bool) -> TimelineOutcome {
    let width = ui.available_width().max(180.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, TIMELINE_H + 36.0), Sense::hover());
    // Constant explicit Id so the timeline widget never resets identity mid-drag.
    let resp = ui.interact(
        rect,
        egui::Id::unique("snagit_video_timeline"),
        Sense::click_and_drag(),
    );
    let track = Rect::from_min_max(
        Pos2::new(rect.min.x + HANDLE_W + 2.0, rect.min.y + 30.0),
        Pos2::new(rect.max.x - HANDLE_W - 2.0, rect.max.y - 6.0),
    );
    let kept_len = kept_duration_ms(&ed.cuts, ed.duration_ms).max(1);
    let dur = kept_len as f32;
    let x_for = |ms: u64| track.min.x + (ms.min(kept_len) as f32 / dur) * track.width();
    let p = ui.painter();
    let step = tick_step_ms(kept_len);
    let mut t = 0u64;
    while t <= kept_len {
        let tx = x_for(t);
        p.line_segment(
            [Pos2::new(tx, track.min.y - 4.0), Pos2::new(tx, track.min.y)],
            Stroke::new(1.0, theme::BORDER),
        );
        p.text(
            Pos2::new(
                tx.clamp(rect.min.x + 24.0, rect.max.x - 24.0),
                rect.min.y + 7.0,
            ),
            egui::Align2::CENTER_CENTER,
            fmt_time(t),
            egui::FontId::monospace(10.0),
            theme::MUTED,
        );
        t = t.saturating_add(step);
    }

    let hover = resp.hover_pos();
    paint_filmstrip(p, track, ed, kept_len);
    let hovered_cut = paint_cut_seams(p, track, ed, kept_len, hover);
    // Apply pointer input before painting handles/playhead so the slider tracks the cursor on
    // the exact same frame with zero one-frame lag.
    let (out, tip) = apply_timeline_input(&resp, ed, kept_len, track, hover, hovered_cut, blocked);
    paint_handles(p, track, ed, kept_len, hover);
    if let Some(text) = tip {
        resp.on_hover_text(text);
    }
    out
}

impl UiApp {
    pub(crate) fn open_video_in_editor(
        &mut self,
        ctx: &egui::Context,
        path: &str,
        duration_ms: Option<u64>,
    ) {
        self.video_editor.stop_audio(&mut self.session);
        self.reading = None;
        self.video_editor
            .open(path, duration_ms, &self.video_worker, ctx);
        self.enter_view(ctx, crate::View::Editor);
        self.status =
            "Drag green/red handle to cut · Click a cut to restore · I/O mark range".into();
    }

    pub(crate) fn video_shortcuts(&mut self, ctx: &egui::Context) {
        if !self.video_editor.is_open()
            || self.unsaved_action.is_some()
            || self.delete_confirm.is_some()
            || ctx.egui_wants_keyboard_input()
        {
            return;
        }
        let (keys, ctrl, shift) = ctx.input(|i| {
            let ks: Vec<egui::Key> = i
                .events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Key {
                        key, pressed: true, ..
                    } => Some(*key),
                    _ => None,
                })
                .collect();
            (ks, i.modifiers.command, i.modifiers.shift)
        });
        let mut seek_req = false;
        let mut play_req = None;
        for k in keys {
            if ctrl {
                match k {
                    egui::Key::Z if shift => self.video_editor.redo_cut(),
                    egui::Key::Z => self.video_editor.undo_cut(),
                    egui::Key::Y => self.video_editor.redo_cut(),
                    _ => {}
                }
                continue;
            }
            match k {
                egui::Key::Space => {
                    let kept_end =
                        kept_duration_ms(&self.video_editor.cuts, self.video_editor.duration_ms);
                    let kept_pos = source_to_kept(
                        self.video_editor.pos_ms,
                        &self.video_editor.cuts,
                        self.video_editor.duration_ms,
                    );
                    if kept_pos + 1 >= kept_end {
                        self.video_editor.pos_ms = kept_to_source(
                            0,
                            &self.video_editor.cuts,
                            self.video_editor.duration_ms,
                        );
                    }
                    self.video_editor.playing = !self.video_editor.playing;
                    play_req = Some(self.video_editor.playing);
                }
                egui::Key::ArrowLeft => {
                    let step = if shift { 100 } else { 1000 };
                    self.video_editor.pos_ms = self.video_editor.pos_ms.saturating_sub(step);
                    self.video_editor.playing = false;
                    play_req = Some(false);
                    seek_req = true;
                }
                egui::Key::ArrowRight => {
                    let step = if shift { 100 } else { 1000 };
                    let max = self.video_editor.duration_ms.saturating_sub(1);
                    self.video_editor.pos_ms =
                        self.video_editor.pos_ms.saturating_add(step).min(max);
                    self.video_editor.playing = false;
                    play_req = Some(false);
                    seek_req = true;
                }
                egui::Key::I => {
                    self.video_editor.sel_start_ms = self.video_editor.pos_ms;
                    self.video_editor.mark_in_active = true;
                    if self.video_editor.sel_end_ms < self.video_editor.sel_start_ms {
                        self.video_editor.sel_end_ms = self.video_editor.sel_start_ms;
                    }
                }
                egui::Key::O => {
                    self.video_editor.sel_end_ms = self.video_editor.pos_ms;
                    self.video_editor.mark_in_active = false;
                    if self.video_editor.sel_start_ms > self.video_editor.sel_end_ms {
                        self.video_editor.sel_start_ms = self.video_editor.sel_end_ms;
                    }
                }
                egui::Key::Delete => self.video_editor.cut_selection(),
                egui::Key::Escape => self.video_editor.snap_handles_to_playhead(),
                _ => {}
            }
        }
        if let Some(playing) = play_req {
            if playing {
                let _ = self.session.dispatch(
                    "video.audio.play",
                    &json!({ "path": &self.video_editor.path, "ms": self.video_editor.pos_ms }),
                );
            } else {
                let _ = self.session.dispatch("video.audio.pause", &json!({}));
            }
        }
        if seek_req {
            self.video_editor.requested_ms = Some(self.video_editor.pos_ms);
            self.video_editor.requested_hi_res = true;
            self.video_editor.last_seek_at = Instant::now();
            self.video_worker.request_seek(
                self.video_editor.job_id,
                PathBuf::from(&self.video_editor.path),
                self.video_editor.pos_ms,
                PREVIEW_MAX_W,
                ctx,
            );
        }
    }

    pub(crate) fn video_stage(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let rect = ui.max_rect().shrink(12.0);
        let resp = ui.interact(rect, ui.scope_id().with("vid-stage"), Sense::click());
        let p = ui.painter();
        p.rect_filled(rect, 8.0, theme::BG);
        if let Some(tex) = &self.video_editor.preview_tex {
            let ts = tex.size_vec2();
            let scale = (rect.width() / ts.x.max(1.0)).min(rect.height() / ts.y.max(1.0));
            let fit = Rect::from_center_size(rect.center(), ts * scale);
            p.image(
                tex.id(),
                fit,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
            p.rect_stroke(
                fit,
                0.0,
                Stroke::new(1.0, theme::BORDER),
                egui::StrokeKind::Outside,
            );
            if !self.video_editor.playing && resp.hovered() {
                let c = fit.center();
                p.circle_filled(c, 26.0, Color32::from_black_alpha(135));
                icons::paint(
                    p,
                    Icon::Play,
                    Rect::from_center_size(c + Vec2::new(2.0, 0.0), Vec2::splat(20.0)),
                    Color32::WHITE,
                );
            }
        } else {
            let msg = self
                .video_editor
                .preview_err
                .as_deref()
                .unwrap_or("Loading video preview...");
            p.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                msg,
                egui::FontId::proportional(13.0),
                theme::MUTED,
            );
        }
        if resp.clicked() {
            let kept_end = kept_duration_ms(&self.video_editor.cuts, self.video_editor.duration_ms);
            let kept_pos = source_to_kept(
                self.video_editor.pos_ms,
                &self.video_editor.cuts,
                self.video_editor.duration_ms,
            );
            if kept_pos + 1 >= kept_end {
                self.video_editor.pos_ms =
                    kept_to_source(0, &self.video_editor.cuts, self.video_editor.duration_ms);
            }
            self.video_editor.playing = !self.video_editor.playing;
            if self.video_editor.playing {
                let _ = self.session.dispatch(
                    "video.audio.play",
                    &json!({ "path": &self.video_editor.path, "ms": self.video_editor.pos_ms }),
                );
            } else {
                let _ = self.session.dispatch("video.audio.pause", &json!({}));
            }
            ctx.request_repaint();
        }
    }

    pub(crate) fn video_timeline_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if let Some(ok) = self.video_editor.poll_export(ctx) {
            let next = self.after_export_action.take();
            if ok && let Some(action) = next {
                self.run_unsaved_action(action, ctx);
                return;
            }
        }
        let was_playing = self.video_editor.playing;
        let jumped = self.video_editor.tick();
        let mut play_at = jumped;
        let mut pause = was_playing && !self.video_editor.playing;
        let exporting = self.video_editor.job.is_some();

        // Fixed-height contextual strip so the timeline NEVER shifts vertically or loses drag grip
        // when crossing the 100ms selection threshold mid-drag.
        ui.push_id("vid_sel_bar", |ui| {
            let bar_sz = Vec2::new(ui.available_width().max(120.0), 32.0);
            ui.allocate_ui_with_layout(
                bar_sz,
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if self.video_editor.has_selection() {
                        let ks = source_to_kept(
                            self.video_editor.sel_start_ms,
                            &self.video_editor.cuts,
                            self.video_editor.duration_ms,
                        );
                        let ke = source_to_kept(
                            self.video_editor.sel_end_ms,
                            &self.video_editor.cuts,
                            self.video_editor.duration_ms,
                        );
                        let span = ke.saturating_sub(ks);
                        ui.label(
                            egui::RichText::new(format!(
                                "Selected: {} – {}  ({})",
                                fmt_time(ks),
                                fmt_time(ke),
                                fmt_span(span)
                            ))
                            .monospace()
                            .size(12.0)
                            .color(theme::TEXT),
                        );
                        if !exporting
                            && theme::danger_pill(ui, Icon::Scissors, "Cut Out", true).clicked()
                        {
                            self.video_editor.cut_selection();
                        }
                        if !exporting && theme::pill(ui, Icon::Crop, "Keep Only", false).clicked() {
                            self.video_editor.keep_only_selection();
                        }
                        if theme::icon_button(
                            ui,
                            Icon::Close,
                            "Cancel selection (Esc)",
                            false,
                            26.0,
                        )
                        .clicked()
                        {
                            self.video_editor.snap_handles_to_playhead();
                        }
                    } else {
                        let hint = if self.video_editor.has_unsaved_edits() {
                            "Unsaved cuts — Export MP4 saves a trimmed copy (original stays safe)"
                        } else {
                            "Drag the green or red handle to select a section  ·  I / O mark range"
                        };
                        ui.label(egui::RichText::new(hint).size(11.5).color(
                            if self.video_editor.has_unsaved_edits() {
                                theme::WARN_TEXT
                            } else {
                                theme::MUTED
                            },
                        ));
                    }
                },
            );
        });
        ui.add_space(4.0);

        let was_dragging = self.video_editor.drag_mode.is_some();
        let blocked = exporting
            || self.unsaved_action.is_some()
            || self.delete_confirm.is_some()
            || egui::Popup::is_any_open(ctx);
        let outcome = draw_snagit_timeline(ui, &mut self.video_editor, blocked);
        let seek_now = outcome.scrubbed && self.video_editor.drag_mode.is_some();
        if outcome.scrubbed {
            play_at = None;
            if was_playing {
                pause = true;
            }
        }
        if outcome.drag_ended {
            self.video_editor.pending_hi_res = true;
        }
        if let Some(idx) = outcome.restore_cut {
            self.video_editor.restore_cut(idx);
        }

        ui.add_space(6.0);
        let (tr_play, tr_pause) = self.video_transport_row(ui);
        if let Some(p) = tr_play {
            play_at = Some(p);
        }
        if tr_pause {
            pause = true;
        }

        let want = self.video_editor.pos_ms;
        let dragging = self.video_editor.drag_mode.is_some();
        let stale = self
            .video_editor
            .requested_ms
            .is_none_or(|r| r.abs_diff(want) >= 33);
        let upgrade_hi = self.video_editor.pending_hi_res && !dragging;
        if self.video_editor.playing {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
        if let Some(ms) = play_at {
            let _ = self.session.dispatch(
                "video.audio.play",
                &json!({ "path": &self.video_editor.path, "ms": ms }),
            );
        } else if pause {
            let _ = self.session.dispatch("video.audio.pause", &json!({}));
        }
        let drag_ok = !dragging
            || (seek_now && !was_dragging)
            || self.video_editor.last_seek_at.elapsed() >= Duration::from_millis(DRAG_SEEK_MS);
        if dragging && stale && !drag_ok {
            ctx.request_repaint_after(Duration::from_millis(DRAG_SEEK_MS));
        }
        if self.video_editor.is_open()
            && ((stale && drag_ok) || (upgrade_hi && !self.video_editor.requested_hi_res))
        {
            let max_w = if dragging {
                PREVIEW_DRAG_MAX_W
            } else {
                PREVIEW_MAX_W
            };
            self.video_editor.requested_ms = Some(want);
            self.video_editor.requested_hi_res = !dragging;
            self.video_editor.pending_hi_res = false;
            self.video_editor.last_seek_at = Instant::now();
            self.video_worker.request_seek(
                self.video_editor.job_id,
                PathBuf::from(&self.video_editor.path),
                want,
                max_w,
                ctx,
            );
        }
    }

    fn video_transport_row(&mut self, ui: &mut egui::Ui) -> (Option<u64>, bool) {
        let mut play_at = None;
        let mut pause = false;
        let busy = self.video_editor.job.is_some();

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if theme::icon_button(ui, Icon::Back, "Go to start", false, 28.0).clicked() {
                self.video_editor.pos_ms =
                    kept_to_source(0, &self.video_editor.cuts, self.video_editor.duration_ms);
                self.video_editor.snap_handles_to_playhead();
                self.video_editor.playing = false;
                pause = true;
            }
            let (icon, tip) = if self.video_editor.playing {
                (Icon::Pause, "Pause (Space)")
            } else {
                (Icon::Play, "Play (Space)")
            };
            if theme::pill(ui, icon, tip, true).clicked() {
                let kept_end =
                    kept_duration_ms(&self.video_editor.cuts, self.video_editor.duration_ms);
                let kept_pos = source_to_kept(
                    self.video_editor.pos_ms,
                    &self.video_editor.cuts,
                    self.video_editor.duration_ms,
                );
                if kept_pos + 1 >= kept_end {
                    self.video_editor.pos_ms =
                        kept_to_source(0, &self.video_editor.cuts, self.video_editor.duration_ms);
                }
                self.video_editor.playing = !self.video_editor.playing;
                if self.video_editor.playing {
                    play_at = Some(self.video_editor.pos_ms);
                } else {
                    pause = true;
                }
            }
            let kept = kept_duration_ms(&self.video_editor.cuts, self.video_editor.duration_ms);
            let kept_pos = source_to_kept(
                self.video_editor.pos_ms,
                &self.video_editor.cuts,
                self.video_editor.duration_ms,
            );
            let time_text = if self.video_editor.cuts.is_empty() {
                format!(
                    "{} / {}",
                    fmt_time(self.video_editor.pos_ms),
                    fmt_time(self.video_editor.duration_ms)
                )
            } else {
                format!(
                    "{} / {}  ·  Orig {}",
                    fmt_time(kept_pos),
                    fmt_time(kept),
                    fmt_time(self.video_editor.duration_ms)
                )
            };
            ui.label(
                egui::RichText::new(time_text)
                    .monospace()
                    .size(12.0)
                    .color(theme::TEXT),
            );
            ui.checkbox(&mut self.video_editor.skip_cuts, "Skip cuts");

            ui.with_layout(crate::far_layout(), |ui| {
                self.video_transport_right(ui, busy);
            });
        });

        if let Some((is_err, text)) = self.video_editor.message.clone() {
            let last_out = self.video_editor.last_output.clone().filter(|_| !busy);
            let mut reopen: Option<String> = None;
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(text).size(12.0).color(if is_err {
                    theme::DANGER_HOVER
                } else {
                    theme::OK
                }));
                if let Some(out) = last_out {
                    if ui.button("Open").clicked() {
                        reopen = Some(out.clone());
                    }
                    if ui.button("Show in folder").clicked() {
                        screenit_platform::shell::reveal(Path::new(&out));
                    }
                }
            });
            if let Some(out) = reopen {
                if self.video_editor.has_unsaved_edits() {
                    let entry = json!({
                        "id": 0,
                        "kind": "video",
                        "path": out,
                        "title": out,
                    });
                    self.unsaved_action = Some(crate::UnsavedAction::OpenEntry(0, vec![entry]));
                } else {
                    self.open_video_in_editor(ui.ctx(), &out, None);
                }
            }
        }
        (play_at, pause)
    }

    fn video_transport_right(&mut self, ui: &mut egui::Ui, busy: bool) {
        if busy {
            if theme::danger_pill(ui, Icon::Close, "Cancel", true).clicked()
                && let Some(j) = &self.video_editor.job
            {
                j.cancel();
            }
            ui.add(
                egui::ProgressBar::new(self.video_editor.progress)
                    .desired_width(140.0)
                    .text(format!("{:.0}%", self.video_editor.progress * 100.0)),
            );
            return;
        }
        if theme::icon_button(ui, Icon::Trash, "Delete video", false, 28.0).clicked() {
            self.request_delete_current();
        }
        if theme::icon_button(ui, Icon::Close, "Close video", false, 28.0).clicked() {
            if self.video_editor.has_unsaved_edits() {
                self.unsaved_action = Some(crate::UnsavedAction::CloseVideo);
            } else {
                self.video_editor
                    .close_with_worker(&mut self.session, Some(&self.video_worker));
                self.open_source_path = None;
            }
        }
        if !self.video_editor.cuts.is_empty() {
            let cur = match self.video_editor.mode {
                ExportMode::Accurate => "Accurate (H.264 + AAC)",
                ExportMode::FastCopy => "Fast copy",
            };
            egui::ComboBox::from_id_salt("video_export_mode")
                .selected_text(cur)
                .width(156.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut self.video_editor.mode,
                        ExportMode::Accurate,
                        "Accurate (H.264 + AAC)",
                    );
                    ui.selectable_value(
                        &mut self.video_editor.mode,
                        ExportMode::FastCopy,
                        "Fast copy",
                    );
                });
            let (label, color) = match &self.video_editor.ffmpeg {
                Some(f) if f.source == FfmpegSource::Local => ("ffmpeg ok", theme::OK),
                Some(_) => ("ffmpeg PATH", theme::OK),
                None => ("ffmpeg missing", theme::WARN_TEXT),
            };
            ui.label(egui::RichText::new(label).size(11.0).color(color));
        }
    }

    pub(crate) fn export_video_smart(&mut self) {
        if !self.video_editor.is_open() || self.video_editor.job.is_some() {
            return;
        }
        let src = PathBuf::from(&self.video_editor.path);
        if self.video_editor.cuts.is_empty() {
            self.export_mp4(&self.video_editor.path.clone());
            return;
        }
        let Some(ff) = self.video_editor.ffmpeg.clone() else {
            self.video_editor.message = Some((
                true,
                "ffmpeg.exe was not found next to screenit.exe or in PATH.".to_string(),
            ));
            return;
        };
        let default_name = default_trimmed_path(&src)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| default_filename("mp4"));
        let Some(chosen) =
            self.ask_save_path("Export MP4", &default_name, &[("MP4 video", "*.mp4")])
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
            self.video_editor.message = Some((
                true,
                "Choose a different filename so the original recording is preserved.".to_string(),
            ));
            return;
        }
        self.video_editor.progress = 0.0;
        self.video_editor.last_output = None;
        self.video_editor.export_cuts_snapshot = self.video_editor.cuts.clone();
        self.video_editor.message = Some((false, "Exporting trimmed MP4...".to_string()));
        self.video_editor.job = Some(start_export(ExportRequest {
            ffmpeg: ff.path,
            input: src,
            output: out,
            duration_ms: self.video_editor.duration_ms,
            has_audio: self.video_editor.has_audio,
            cuts: self.video_editor.cuts.clone(),
            mode: self.video_editor.mode,
        }));
    }

    /// Save the current video preview timestamp as a full-resolution PNG on demand.
    pub(crate) fn export_video_frame(&mut self) {
        if !self.video_editor.is_open() {
            return;
        }
        let default_name = default_filename("png");
        let Some(out) =
            self.ask_save_path("Export video frame", &default_name, &[("PNG", "*.png")])
        else {
            return;
        };
        let path = Path::new(&self.video_editor.path);
        let ms = self.video_editor.pos_ms;
        let raster = self
            .session
            .services
            .video
            .as_ref()
            .and_then(|r| r.frame_at(path, ms).ok())
            .or_else(|| {
                self.video_editor
                    .ffmpeg
                    .as_ref()
                    .and_then(|ff| extract_frame_png(&ff.path, path, ms, None).ok())
            });
        let encoded = raster
            .and_then(|r| screenit_codecs::encode(&r, screenit_codecs::Format::Png, 100).ok());
        match encoded {
            Some(bytes) => match std::fs::write(&out, bytes) {
                Ok(()) => self.saved_to("Frame", &out),
                Err(e) => self.status = format!("Export frame failed: {e}"),
            },
            None => self.status = "Could not capture the current frame.".to_string(),
        }
    }
}
