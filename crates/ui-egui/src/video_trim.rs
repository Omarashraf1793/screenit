//! Pure timeline mapping, thumbnail fitting, and async native Media Foundation trim job runner.
//!
//! Zero external binaries: video trimming runs through the injected `VideoTrimmer` trait
//! (Windows Media Foundation inside `screenit-platform`).

use screenit_raster::Raster;
use screenit_record::{TrimRequest, TrimSegment, VideoTrimmer};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CutRange {
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExportMode {
    Accurate,
    FastCopy,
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
    pub trimmer: Arc<dyn VideoTrimmer>,
    pub input: PathBuf,
    pub output: PathBuf,
    pub duration_ms: u64,
    pub cuts: Vec<CutRange>,
    pub mode: ExportMode,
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

pub(crate) fn kept_duration_segs(segs: &[CutRange]) -> u64 {
    segs.iter()
        .map(|s| s.end_ms.saturating_sub(s.start_ms))
        .sum()
}

pub(crate) fn kept_duration_ms(cuts: &[CutRange], duration_ms: u64) -> u64 {
    kept_duration_segs(&kept_segments(cuts, duration_ms))
}

/// Map a kept-timeline timestamp onto source time using precomputed `segs` (zero sorting).
pub(crate) fn kept_to_source_segs(kept_ms: u64, segs: &[CutRange]) -> u64 {
    if segs.is_empty() {
        return 0;
    }
    let mut rem = kept_ms;
    for s in segs {
        let len = s.end_ms.saturating_sub(s.start_ms);
        if rem < len {
            return s.start_ms.saturating_add(rem);
        }
        rem = rem.saturating_sub(len);
    }
    segs.last().map(|s| s.end_ms.saturating_sub(1)).unwrap_or(0)
}

/// Map a timestamp inside the collapsed kept timeline (`0..kept_duration_ms`) back to source ms.
pub(crate) fn kept_to_source(kept_ms: u64, cuts: &[CutRange], duration_ms: u64) -> u64 {
    kept_to_source_segs(kept_ms, &kept_segments(cuts, duration_ms))
}

/// Map a source timestamp onto the collapsed kept timeline using precomputed `segs`.
pub(crate) fn source_to_kept_segs(src_ms: u64, segs: &[CutRange]) -> u64 {
    let mut acc = 0u64;
    for s in segs {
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

/// Map a source timestamp (`0..duration_ms`) onto the collapsed kept timeline.
pub(crate) fn source_to_kept(src_ms: u64, cuts: &[CutRange], duration_ms: u64) -> u64 {
    source_to_kept_segs(src_ms, &kept_segments(cuts, duration_ms))
}

/// Splice positions in kept-time for every merged cut so removed sections show as crisp seams.
pub(crate) fn cut_seam_positions(cuts: &[CutRange], duration_ms: u64) -> Vec<(usize, u64)> {
    let merged = merge_cuts(cuts, duration_ms);
    let segs = kept_segments(&merged, duration_ms);
    merged
        .iter()
        .enumerate()
        .map(|(i, c)| (i, source_to_kept_segs(c.start_ms, &segs)))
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
    let stamp_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!("{stamp}_{}_{}.mp4", std::process::id(), stamp_ns))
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
        let segs = kept_segments(&req.cuts, req.duration_ms);
        if segs.is_empty() {
            let _ = tx.send(ExportUpdate::Failed(
                "Cannot remove the entire video. Leave at least one section.".to_string(),
            ));
            return;
        }
        let native_req = TrimRequest {
            input: req.input,
            output: req.output,
            segments: segs
                .into_iter()
                .map(|s| TrimSegment {
                    start_ms: s.start_ms,
                    end_ms: s.end_ms,
                })
                .collect(),
            reencode: req.mode == ExportMode::Accurate,
        };
        let tx_p = tx.clone();
        let res = req
            .trimmer
            .trim(&native_req, &cancel_bg, &|p| {
                let _ = tx_p.send(ExportUpdate::Progress(p.clamp(0.0, 1.0)));
            });
        match res {
            Ok(out) => {
                let _ = tx.send(ExportUpdate::Done(
                    out.path.to_string_lossy().into_owned(),
                ));
            }
            Err(_) if cancel_bg.load(Ordering::SeqCst) => {
                let _ = tx.send(ExportUpdate::Cancelled);
            }
            Err(e) => {
                let _ = tx.send(ExportUpdate::Failed(e.to_string()));
            }
        }
    });
    ExportJob { rx, cancel }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kept_and_source_timeline_mapping_collapses_cuts() {
        let cuts = vec![
            CutRange {
                start_ms: 2_000,
                end_ms: 5_000,
            },
            CutRange {
                start_ms: 7_000,
                end_ms: 9_000,
            },
        ];
        assert_eq!(kept_duration_ms(&cuts, 10_000), 5_000);
        assert_eq!(kept_to_source(0, &cuts, 10_000), 0);
        assert_eq!(kept_to_source(1_999, &cuts, 10_000), 1_999);
        assert_eq!(kept_to_source(2_000, &cuts, 10_000), 5_000);
        assert_eq!(kept_to_source(3_999, &cuts, 10_000), 6_999);
        assert_eq!(kept_to_source(4_000, &cuts, 10_000), 9_000);
        assert_eq!(source_to_kept(3_500, &cuts, 10_000), 2_000);
        assert_eq!(source_to_kept(6_000, &cuts, 10_000), 3_000);
        assert_eq!(cut_seam_positions(&cuts, 10_000), vec![(0, 2_000), (1, 4_000)]);
    }

    #[test]
    fn ultra_tall_thumbnail_fits_gpu_limits_and_crops_top() {
        let tall = Raster::new(739, 27_616, [20, 40, 60, 255]).unwrap();
        let thumb = make_thumbnail(tall, 360, 360);
        assert!(thumb.width() <= 360 && thumb.height() <= 360);
    }

    #[test]
    fn merge_cuts_sorts_clamps_and_joins_overlapping_ranges() {
        let cuts = vec![
            CutRange {
                start_ms: 5_000,
                end_ms: 12_000,
            },
            CutRange {
                start_ms: 1_000,
                end_ms: 3_000,
            },
            CutRange {
                start_ms: 2_500,
                end_ms: 5_000,
            },
        ];
        assert_eq!(
            merge_cuts(&cuts, 10_000),
            vec![CutRange {
                start_ms: 1_000,
                end_ms: 10_000,
            }]
        );
    }
}
