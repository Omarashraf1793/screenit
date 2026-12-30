//! External `ffmpeg` / `ffprobe` helper for multi-range video trimming and cutting.
//!
//! Looks for `ffmpeg.exe` beside the running executable first, then falls back to `PATH`.
//! Supports frame-accurate re-encoding (`libx264` + `aac`) via a single `-filter_complex` pass
//! and an optional keyframe-snapped fast stream copy via the concat demuxer.

use screenit_raster::Raster;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_STDERR_BYTES: u64 = 16_384;
const FILTER_SCRIPT_THRESHOLD: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CutRange {
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FfmpegSource {
    Local,
    Path,
}

#[derive(Clone, Debug)]
pub(crate) struct FfmpegInfo {
    pub path: PathBuf,
    pub source: FfmpegSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExportMode {
    Accurate,
    FastCopy,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ProbeInfo {
    pub duration_ms: u64,
    pub has_audio: bool,
}

pub(crate) enum ExportUpdate {
    Progress(f32),
    Done(String),
    Failed(String),
    Cancelled,
}

pub(crate) struct ExportJob {
    pub rx: Receiver<ExportUpdate>,
    cancel: Arc<AtomicBool>,
}

impl ExportJob {
    pub(crate) fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

pub(crate) struct ExportRequest {
    pub ffmpeg: PathBuf,
    pub input: PathBuf,
    pub output: PathBuf,
    pub duration_ms: u64,
    pub has_audio: bool,
    pub cuts: Vec<CutRange>,
    pub mode: ExportMode,
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TempFile(Option<PathBuf>);

impl TempFile {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn bin_name(stem: &str) -> String {
    if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    }
}

fn find_binary(stem: &str) -> Option<FfmpegInfo> {
    let name = bin_name(stem);
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let local = dir.join(&name);
        if local.is_file() {
            return Some(FfmpegInfo {
                path: local,
                source: FfmpegSource::Local,
            });
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            if !dir.is_absolute() {
                continue;
            }
            let cand = dir.join(&name);
            if cand.is_file() {
                return Some(FfmpegInfo {
                    path: cand,
                    source: FfmpegSource::Path,
                });
            }
        }
    }
    None
}

pub(crate) fn find_ffmpeg() -> Option<FfmpegInfo> {
    find_binary("ffmpeg")
}

pub(crate) fn find_ffprobe() -> Option<PathBuf> {
    find_binary("ffprobe").map(|i| i.path)
}

fn command_no_window(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// Normalize, clamp and merge overlapping or adjacent deleted ranges.
pub(crate) fn merge_cuts(cuts: &[CutRange], duration_ms: u64) -> Vec<CutRange> {
    let mut list: Vec<CutRange> = cuts
        .iter()
        .filter_map(|c| {
            let s = c.start_ms.min(duration_ms);
            let e = c.end_ms.min(duration_ms);
            (s < e).then_some(CutRange {
                start_ms: s,
                end_ms: e,
            })
        })
        .collect();
    list.sort_by_key(|c| (c.start_ms, c.end_ms));
    let mut merged: Vec<CutRange> = Vec::with_capacity(list.len());
    for c in list {
        if let Some(last) = merged.last_mut()
            && c.start_ms <= last.end_ms
        {
            last.end_ms = last.end_ms.max(c.end_ms);
        } else {
            merged.push(c);
        }
    }
    merged
}

/// Complement of `cuts` inside `0..duration_ms`.
pub(crate) fn kept_segments(cuts: &[CutRange], duration_ms: u64) -> Vec<CutRange> {
    let merged = merge_cuts(cuts, duration_ms);
    let mut out = Vec::new();
    let mut cursor = 0u64;
    for c in merged {
        if c.start_ms > cursor {
            out.push(CutRange {
                start_ms: cursor,
                end_ms: c.start_ms,
            });
        }
        cursor = cursor.max(c.end_ms);
    }
    if cursor < duration_ms {
        out.push(CutRange {
            start_ms: cursor,
            end_ms: duration_ms,
        });
    }
    out
}

pub(crate) fn kept_duration_ms(cuts: &[CutRange], duration_ms: u64) -> u64 {
    kept_segments(cuts, duration_ms)
        .iter()
        .map(|s| s.end_ms.saturating_sub(s.start_ms))
        .sum()
}

/// Map a timestamp inside the collapsed kept timeline (`0..kept_duration_ms`) back to source ms.
pub(crate) fn kept_to_source(kept_ms: u64, cuts: &[CutRange], duration_ms: u64) -> u64 {
    let segs = kept_segments(cuts, duration_ms);
    if segs.is_empty() {
        return 0;
    }
    let mut rem = kept_ms;
    for s in &segs {
        let len = s.end_ms.saturating_sub(s.start_ms);
        if rem < len {
            return s.start_ms.saturating_add(rem);
        }
        rem = rem.saturating_sub(len);
    }
    segs.last().map(|s| s.end_ms.saturating_sub(1)).unwrap_or(0)
}

/// Map a source timestamp (`0..duration_ms`) onto the collapsed kept timeline.
pub(crate) fn source_to_kept(src_ms: u64, cuts: &[CutRange], duration_ms: u64) -> u64 {
    let mut acc = 0u64;
    for s in kept_segments(cuts, duration_ms) {
        if src_ms < s.start_ms {
            return acc;
        }
        if src_ms <= s.end_ms {
            return acc.saturating_add(src_ms.saturating_sub(s.start_ms));
        }
        acc = acc.saturating_add(s.end_ms.saturating_sub(s.start_ms));
    }
    acc
}

/// Splice positions in kept-time for every merged cut so removed sections show as crisp seams.
pub(crate) fn cut_seam_positions(cuts: &[CutRange], duration_ms: u64) -> Vec<(usize, u64)> {
    let merged = merge_cuts(cuts, duration_ms);
    merged
        .iter()
        .enumerate()
        .map(|(i, c)| (i, source_to_kept(c.start_ms, &merged, duration_ms)))
        .collect()
}

pub(crate) fn default_trimmed_path(src: &Path) -> PathBuf {
    let dir = src.parent().unwrap_or_else(|| Path::new("."));
    let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
    let first = dir.join(format!("{stamp}.mp4"));
    if !first.exists() && !is_same_file(src, &first) {
        return first;
    }
    for i in 2..1000u32 {
        let cand = dir.join(format!("{stamp}_{i}.mp4"));
        if !cand.exists() && !is_same_file(src, &cand) {
            return cand;
        }
    }
    dir.join(format!(
        "{stamp}_{}_{}.mp4",
        std::process::id(),
        unique_stamp()
    ))
}

pub(crate) fn is_same_file(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (a.canonicalize(), b.canonicalize()) {
        return ca == cb;
    }
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('/', "\\");
        if cfg!(windows) {
            s.to_ascii_lowercase()
        } else {
            s
        }
    };
    norm(a) == norm(b)
}

fn fmt_secs(ms: u64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

fn unique_stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

pub(crate) fn build_filter_complex(keep: &[CutRange], has_audio: bool) -> String {
    if let [only] = keep {
        let s = fmt_secs(only.start_ms);
        let e = fmt_secs(only.end_ms);
        let mut f = format!("[0:v]trim=start={s}:end={e},setpts=PTS-STARTPTS[outv]");
        if has_audio {
            f.push_str(&format!(
                ";[0:a]atrim=start={s}:end={e},asetpts=PTS-STARTPTS[outa]"
            ));
        }
        return f;
    }
    let mut parts = Vec::with_capacity(keep.len() * 2 + 1);
    let mut concat_in = String::new();
    for (i, seg) in keep.iter().enumerate() {
        let s = fmt_secs(seg.start_ms);
        let e = fmt_secs(seg.end_ms);
        parts.push(format!(
            "[0:v]trim=start={s}:end={e},setpts=PTS-STARTPTS[v{i}]"
        ));
        concat_in.push_str(&format!("[v{i}]"));
        if has_audio {
            parts.push(format!(
                "[0:a]atrim=start={s}:end={e},asetpts=PTS-STARTPTS[a{i}]"
            ));
            concat_in.push_str(&format!("[a{i}]"));
        }
    }
    let a_flag = if has_audio { 1 } else { 0 };
    let out_labels = if has_audio { "[outv][outa]" } else { "[outv]" };
    parts.push(format!(
        "{concat_in}concat=n={}:v=1:a={a_flag}{out_labels}",
        keep.len()
    ));
    parts.join(";")
}

fn run_output_bounded(
    mut cmd: Command,
    timeout: Duration,
    max_stdout: u64,
) -> Result<(std::process::ExitStatus, Vec<u8>, String), String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to start process: {e}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_h = stdout.map(|s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.take(max_stdout).read_to_end(&mut buf);
            buf
        })
    });
    let err_h = stderr.map(|s| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = s.take(MAX_STDERR_BYTES).read_to_string(&mut text);
            text
        })
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = out_h {
                    let _ = h.join();
                }
                if let Some(h) = err_h {
                    let _ = h.join();
                }
                return Err("ffmpeg timed out".to_string());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = out_h {
                    let _ = h.join();
                }
                if let Some(h) = err_h {
                    let _ = h.join();
                }
                return Err(format!("Failed while waiting for process: {e}"));
            }
        }
    };
    let out_bytes = out_h.and_then(|h| h.join().ok()).unwrap_or_default();
    let err_text = err_h.and_then(|h| h.join().ok()).unwrap_or_default();
    Ok((status, out_bytes, err_text))
}

/// Probe duration and audio presence via `ffprobe` (fallback when Media Foundation probe fails).
pub(crate) fn probe_with_ffprobe(ffprobe: &Path, video: &Path) -> Option<ProbeInfo> {
    let mut cmd = command_no_window(ffprobe);
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "format=duration:stream=codec_type",
        "-of",
        "json",
    ])
    .arg(video);
    let (status, stdout, _) = run_output_bounded(cmd, Duration::from_secs(15), 64 * 1024).ok()?;
    if !status.success() {
        return None;
    }
    let val: Value = serde_json::from_slice(&stdout).ok()?;
    let dur_s = val
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| {
            d.as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .or_else(|| d.as_f64())
        })
        .unwrap_or(0.0);
    if !dur_s.is_finite() || dur_s <= 0.0 {
        return None;
    }
    let has_audio = val
        .get("streams")
        .and_then(Value::as_array)
        .is_some_and(|streams| {
            streams
                .iter()
                .any(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio"))
        });
    Some(ProbeInfo {
        duration_ms: (dur_s * 1000.0).round() as u64,
        has_audio,
    })
}

/// Extract a single preview frame as PNG via `ffmpeg` and decode it to `Raster`.
/// When `max_width` is set, downscales inside `ffmpeg` to keep preview memory and GPU load low.
pub(crate) fn extract_frame_png(
    ffmpeg: &Path,
    video: &Path,
    ms: u64,
    max_width: Option<u32>,
) -> Result<Raster, String> {
    let mut cmd = command_no_window(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-ss"])
        .arg(fmt_secs(ms))
        .arg("-i")
        .arg(video)
        .args(["-frames:v", "1"]);
    if let Some(w) = max_width.filter(|&w| w >= 16) {
        cmd.arg("-vf").arg(format!("scale='min({w},iw)':-2"));
    }
    cmd.args(["-f", "image2pipe", "-vcodec", "png", "-"]);
    let (status, stdout, stderr) =
        run_output_bounded(cmd, Duration::from_secs(30), 64 * 1024 * 1024)?;
    if !status.success() || stdout.is_empty() {
        let msg = stderr.trim();
        return Err(if msg.is_empty() {
            "ffmpeg returned no frame".to_string()
        } else {
            msg.to_string()
        });
    }
    screenit_codecs::decode(&stdout).map_err(|e| format!("Failed to decode frame: {e}"))
}

/// Extract up to `count` evenly spaced filmstrip thumbnails in ONE single `ffmpeg` pass
/// (far faster than spawning `count` separate subprocesses/seeks right after recording stops).
pub(crate) fn extract_filmstrip_batch(
    ffmpeg: &Path,
    video: &Path,
    duration_ms: u64,
    count: usize,
    thumb_w: u32,
) -> Result<Vec<(usize, Raster)>, String> {
    let count = count.clamp(1, 24);
    let dur_s = (duration_ms.max(200) as f64) / 1000.0;
    let fps = ((count as f64) / dur_s).clamp(0.001, 30.0);
    let dir_path = std::env::temp_dir().join(format!(
        "screenit-thumbs-{}-{}",
        std::process::id(),
        unique_stamp()
    ));
    std::fs::create_dir_all(&dir_path).map_err(|e| format!("Failed to create temp dir: {e}"))?;
    let _guard = TempDir(dir_path.clone());
    let video_abs = std::path::absolute(video).unwrap_or_else(|_| video.to_path_buf());
    let vf = format!("fps={fps:.6},scale='min({thumb_w},iw)':-2");
    let mut cmd = command_no_window(ffmpeg);
    cmd.current_dir(&dir_path)
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(&video_abs)
        .args(["-vf", &vf, "-q:v", "6", "-frames:v"])
        .arg(count.to_string())
        .arg("f_%02d.jpg");
    let (status, _, stderr) = run_output_bounded(cmd, Duration::from_secs(60), 1024)?;
    if !status.success() {
        return Err(format_stderr(&stderr, status.code()));
    }
    let mut found = Vec::with_capacity(count);
    for i in 0..count {
        let p = dir_path.join(format!("f_{:02}.jpg", i + 1));
        if let Ok(bytes) = std::fs::read(&p)
            && let Ok(raster) = screenit_codecs::decode(&bytes)
        {
            found.push(raster);
        }
    }
    if found.is_empty() {
        return Err("ffmpeg produced no filmstrip frames".to_string());
    }
    // Distribute frames evenly across slots when a short clip emits fewer than `count` frames.
    let n = found.len();
    let out = if n == count {
        found.into_iter().enumerate().collect()
    } else {
        (0..count)
            .map(|slot| {
                let idx = (slot * n) / count;
                (slot, found[idx.min(n - 1)].clone())
            })
            .collect()
    };
    Ok(out)
}

/// Downscale `src` proportionally so it fits within `max_w` × `max_h`.
pub(crate) fn resize_to_fit(src: Raster, max_w: u32, max_h: u32) -> Raster {
    if max_w < 16 || max_h < 16 {
        return src;
    }
    let (sw, sh) = (src.width(), src.height());
    if sw == 0 || sh == 0 || (sw <= max_w && sh <= max_h) {
        return src;
    }
    let scale = (f64::from(max_w) / f64::from(sw)).min(f64::from(max_h) / f64::from(sh));
    let tw = ((f64::from(sw) * scale).round() as u32).clamp(1, max_w);
    let th = ((f64::from(sh) * scale).round() as u32).clamp(1, max_h);
    screenit_algo::resize(&src, tw, th).unwrap_or(src)
}

/// Downscale `src` so its width does not exceed `max_w` and its height stays GPU-safe.
pub(crate) fn resize_max_width(src: Raster, max_w: u32) -> Raster {
    resize_to_fit(src, max_w, 4096)
}

/// Build a card thumbnail bounded by `max_w` × `max_h`. Ultra-tall images (such as scrolling
/// captures) crop the top page first so thumbnails stay readable and never exceed GPU limits.
pub(crate) fn make_thumbnail(src: Raster, max_w: u32, max_h: u32) -> Raster {
    let (sw, sh) = (src.width(), src.height());
    let cropped = if sw > 0 && sh > sw.saturating_mul(2) {
        src.crop(screenit_geom::Rect::new(0, 0, sw, sw))
            .unwrap_or(src)
    } else {
        src
    };
    resize_to_fit(cropped, max_w, max_h)
}

pub(crate) fn start_export(req: ExportRequest) -> ExportJob {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);
    std::thread::spawn(move || {
        let res = run_export(&req, &cancel_bg, &tx);
        match res {
            Ok(out) => {
                let _ = tx.send(ExportUpdate::Done(out));
            }
            Err(_) if cancel_bg.load(Ordering::SeqCst) => {
                let _ = tx.send(ExportUpdate::Cancelled);
            }
            Err(msg) => {
                let _ = tx.send(ExportUpdate::Failed(msg));
            }
        }
    });
    ExportJob { rx, cancel }
}

fn run_export(
    req: &ExportRequest,
    cancel: &AtomicBool,
    tx: &Sender<ExportUpdate>,
) -> Result<String, String> {
    if !req.input.is_file() {
        return Err(format!("Input file not found: {}", req.input.display()));
    }
    if is_same_file(&req.input, &req.output) {
        return Err("Output path must be different from the original video file.".to_string());
    }
    let keep = kept_segments(&req.cuts, req.duration_ms);
    if keep.is_empty() {
        return Err("Cannot delete the entire video. Leave at least one section.".to_string());
    }
    let dest_dir = req
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dest_dir).map_err(|e| format!("Cannot create output folder: {e}"))?;
    let stem = req
        .output
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "export".to_string());
    let tmp_out = dest_dir.join(format!(
        ".{stem}.{}.{}.tmp.mp4",
        std::process::id(),
        unique_stamp()
    ));
    let mut tmp_guard = TempFile::new(tmp_out.clone());
    let kept_ms: u64 = keep
        .iter()
        .map(|s| s.end_ms.saturating_sub(s.start_ms))
        .sum::<u64>()
        .max(1);
    match req.mode {
        ExportMode::Accurate => run_accurate(req, &keep, kept_ms, &tmp_out, cancel, tx),
        ExportMode::FastCopy => run_fast_copy(req, &keep, &tmp_out, cancel, tx),
    }?;
    if cancel.load(Ordering::SeqCst) {
        return Err("cancelled".to_string());
    }
    std::fs::rename(&tmp_out, &req.output)
        .map_err(|e| format!("Failed to finalize output file: {e}"))?;
    tmp_guard.disarm();
    Ok(req.output.to_string_lossy().into_owned())
}

fn run_accurate(
    req: &ExportRequest,
    keep: &[CutRange],
    kept_ms: u64,
    tmp_out: &Path,
    cancel: &AtomicBool,
    tx: &Sender<ExportUpdate>,
) -> Result<(), String> {
    let filter = build_filter_complex(keep, req.has_audio);
    let mut script_guard: Option<TempFile> = None;
    let mut cmd = command_no_window(&req.ffmpeg);
    cmd.args([
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-progress",
        "pipe:1",
        "-nostats",
        "-i",
    ])
    .arg(&req.input);

    if keep.len() > FILTER_SCRIPT_THRESHOLD {
        let path = std::env::temp_dir().join(format!(
            "screenit-filter-{}-{}.txt",
            std::process::id(),
            unique_stamp()
        ));
        std::fs::write(&path, &filter)
            .map_err(|e| format!("Failed to write filter script: {e}"))?;
        cmd.arg("-/filter_complex").arg(&path);
        script_guard = Some(TempFile::new(path));
    } else {
        cmd.arg("-filter_complex").arg(&filter);
    }

    cmd.args(["-map", "[outv]"]);
    if req.has_audio {
        cmd.args(["-map", "[outa]"]);
    }
    cmd.args([
        "-c:v", "libx264", "-preset", "fast", "-crf", "25", "-pix_fmt", "yuv420p",
    ]);
    if req.has_audio {
        cmd.args(["-c:a", "aac", "-b:a", "128k"]);
    }
    cmd.args(["-movflags", "+faststart"]).arg(tmp_out);
    let res = run_with_progress(cmd, kept_ms, cancel, tx);
    drop(script_guard);
    res
}

fn run_fast_copy(
    req: &ExportRequest,
    keep: &[CutRange],
    tmp_out: &Path,
    cancel: &AtomicBool,
    tx: &Sender<ExportUpdate>,
) -> Result<(), String> {
    let tmp_path = std::env::temp_dir().join(format!(
        "screenit-trim-{}-{}",
        std::process::id(),
        unique_stamp()
    ));
    std::fs::create_dir_all(&tmp_path).map_err(|e| format!("Failed to create temp folder: {e}"))?;
    let tmp = TempDir(tmp_path);
    let total_steps = (keep.len() + 1).max(1) as f32;
    let mut list_text = String::new();

    for (i, seg) in keep.iter().enumerate() {
        if cancel.load(Ordering::SeqCst) {
            return Err("cancelled".to_string());
        }
        let seg_name = format!("seg_{i:04}.mp4");
        let seg_path = tmp.0.join(&seg_name);
        let mut cmd = command_no_window(&req.ffmpeg);
        cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-ss"])
            .arg(fmt_secs(seg.start_ms))
            .args(["-to"])
            .arg(fmt_secs(seg.end_ms))
            .arg("-i")
            .arg(&req.input)
            .args(["-c", "copy", "-avoid_negative_ts", "make_zero"])
            .arg(&seg_path);
        let (stx, _srx) = mpsc::channel();
        run_with_progress(
            cmd,
            seg.end_ms.saturating_sub(seg.start_ms).max(1),
            cancel,
            &stx,
        )?;
        list_text.push_str(&format!("file '{seg_name}'\n"));
        let _ = tx.send(ExportUpdate::Progress((i + 1) as f32 / total_steps));
    }

    if cancel.load(Ordering::SeqCst) {
        return Err("cancelled".to_string());
    }
    let list_path = tmp.0.join("concat.txt");
    std::fs::write(&list_path, list_text)
        .map_err(|e| format!("Failed to write concat list: {e}"))?;
    let out_abs = std::path::absolute(tmp_out).unwrap_or_else(|_| tmp_out.to_path_buf());
    let mut concat = command_no_window(&req.ffmpeg);
    concat
        .current_dir(&tmp.0)
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            "concat.txt",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
        ])
        .arg(&out_abs);
    let (stx, _srx) = mpsc::channel();
    let res = run_with_progress(concat, 1, cancel, &stx);
    if res.is_ok() {
        let _ = tx.send(ExportUpdate::Progress(1.0));
    }
    res
}

fn spawn_stdout_progress(
    child: &mut Child,
    kept_ms: u64,
    tx: Sender<ExportUpdate>,
) -> Option<std::thread::JoinHandle<()>> {
    let stdout = child.stdout.take()?;
    let denom = (kept_ms.saturating_mul(1000)).max(1) as f32;
    Some(std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(raw) = line
                .strip_prefix("out_time_us=")
                .or_else(|| line.strip_prefix("out_time_ms="))
                && let Ok(us) = raw.trim().parse::<u64>()
            {
                let frac = (us as f32 / denom).clamp(0.0, 0.99);
                let _ = tx.send(ExportUpdate::Progress(frac));
            } else if line.trim() == "progress=end" {
                let _ = tx.send(ExportUpdate::Progress(1.0));
            }
        }
    }))
}

fn spawn_stderr_drain(child: &mut Child) -> Option<std::thread::JoinHandle<String>> {
    let stderr = child.stderr.take()?;
    Some(std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.take(MAX_STDERR_BYTES).read_to_string(&mut text);
        text
    }))
}

fn run_with_progress(
    mut cmd: Command,
    kept_ms: u64,
    cancel: &AtomicBool,
    tx: &Sender<ExportUpdate>,
) -> Result<(), String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to start ffmpeg: {e}"))?;
    let out_h = spawn_stdout_progress(&mut child, kept_ms, tx.clone());
    let err_h = spawn_stderr_drain(&mut child);

    let status = loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = out_h {
                let _ = h.join();
            }
            if let Some(h) = err_h {
                let _ = h.join();
            }
            return Err("cancelled".to_string());
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => std::thread::sleep(Duration::from_millis(80)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = out_h {
                    let _ = h.join();
                }
                if let Some(h) = err_h {
                    let _ = h.join();
                }
                return Err(format!("Failed while waiting for ffmpeg: {e}"));
            }
        }
    };
    if let Some(h) = out_h {
        let _ = h.join();
    }
    let stderr_text = err_h.and_then(|h| h.join().ok()).unwrap_or_default();
    if status.success() {
        Ok(())
    } else {
        Err(format_stderr(&stderr_text, status.code()))
    }
}

fn format_stderr(stderr: &str, code: Option<i32>) -> String {
    let trimmed = stderr.trim();
    if !trimmed.is_empty() {
        let last_lines: Vec<&str> = trimmed.lines().rev().take(4).collect();
        let mut ordered = last_lines;
        ordered.reverse();
        return format!("ffmpeg failed: {}", ordered.join(" | "));
    }
    match code {
        Some(c) => format!("ffmpeg exited with code {c}"),
        None => "ffmpeg terminated unexpectedly".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_and_clamps_cuts() {
        let cuts = vec![
            CutRange {
                start_ms: 5000,
                end_ms: 8000,
            },
            CutRange {
                start_ms: 2000,
                end_ms: 6000,
            },
            CutRange {
                start_ms: 8000,
                end_ms: 15000,
            },
            CutRange {
                start_ms: 9000,
                end_ms: 9000,
            },
        ];
        assert_eq!(
            merge_cuts(&cuts, 10000),
            vec![CutRange {
                start_ms: 2000,
                end_ms: 10000
            }]
        );
    }

    #[test]
    fn computes_kept_segments_across_start_middle_and_end() {
        let cuts = vec![
            CutRange {
                start_ms: 0,
                end_ms: 1000,
            },
            CutRange {
                start_ms: 3000,
                end_ms: 5000,
            },
            CutRange {
                start_ms: 9000,
                end_ms: 10000,
            },
        ];
        let keep = kept_segments(&cuts, 10000);
        assert_eq!(
            keep,
            vec![
                CutRange {
                    start_ms: 1000,
                    end_ms: 3000
                },
                CutRange {
                    start_ms: 5000,
                    end_ms: 9000
                },
            ]
        );
        assert_eq!(kept_duration_ms(&cuts, 10000), 6000);
    }

    #[test]
    fn full_cut_yields_no_kept_segments() {
        let cuts = vec![CutRange {
            start_ms: 0,
            end_ms: 4000,
        }];
        assert!(kept_segments(&cuts, 4000).is_empty());
    }

    #[test]
    fn filter_complex_handles_single_and_multiple_segments() {
        let single = build_filter_complex(
            &[CutRange {
                start_ms: 1500,
                end_ms: 4250,
            }],
            true,
        );
        assert_eq!(
            single,
            "[0:v]trim=start=1.500:end=4.250,setpts=PTS-STARTPTS[outv];[0:a]atrim=start=1.500:end=4.250,asetpts=PTS-STARTPTS[outa]"
        );

        let multi = build_filter_complex(
            &[
                CutRange {
                    start_ms: 0,
                    end_ms: 2000,
                },
                CutRange {
                    start_ms: 5000,
                    end_ms: 8000,
                },
            ],
            false,
        );
        assert!(multi.contains("concat=n=2:v=1:a=0[outv]"));
        assert!(!multi.contains("[0:a]"));
    }

    #[test]
    fn kept_and_source_timeline_mapping_collapses_cuts() {
        let cuts = [CutRange {
            start_ms: 2_000,
            end_ms: 5_000,
        }];
        assert_eq!(kept_duration_ms(&cuts, 10_000), 7_000);
        assert_eq!(kept_to_source(1_500, &cuts, 10_000), 1_500);
        assert_eq!(kept_to_source(2_000, &cuts, 10_000), 5_000);
        assert_eq!(source_to_kept(1_500, &cuts, 10_000), 1_500);
        assert_eq!(source_to_kept(3_000, &cuts, 10_000), 2_000);
        assert_eq!(source_to_kept(6_000, &cuts, 10_000), 3_000);
        assert_eq!(cut_seam_positions(&cuts, 10_000), vec![(0, 2_000)]);
    }

    #[test]
    fn ultra_tall_thumbnail_fits_gpu_limits_and_crops_top() {
        let tall = Raster::new(739, 27_616, [40, 80, 120, 255]).unwrap();
        let thumb = make_thumbnail(tall, 360, 360);
        assert!(thumb.width() <= 360 && thumb.height() <= 360);
        assert_eq!(thumb.width(), thumb.height());
        let wide = Raster::new(1920, 1080, [40, 80, 120, 255]).unwrap();
        let wthumb = make_thumbnail(wide, 360, 360);
        assert_eq!(wthumb.width(), 360);
        assert!(wthumb.height() <= 360);
    }

    #[test]
    fn same_file_and_default_trimmed_path_stay_safe() {
        let a = Path::new("C:/Users/Test/clip.MP4");
        let b = Path::new("C:\\Users\\Test\\clip.mp4");
        assert_eq!(is_same_file(a, b), cfg!(windows));
        let p = default_trimmed_path(Path::new("C:/Users/Test/nonexistent.mp4"));
        assert_eq!(p.extension().and_then(|e| e.to_str()), Some("mp4"));
    }
}
