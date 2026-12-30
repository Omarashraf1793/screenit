//! Single background video worker so scrubbing, filmstrip thumbnails, probing and library
//! previews never block the UI thread or flood the GPU with full-resolution uploads.

use crate::trim_ffmpeg::{
    extract_filmstrip_batch, extract_frame_png, make_thumbnail, probe_with_ffprobe,
    resize_max_width,
};
use eframe::egui;
use screenit_raster::Raster;
use screenit_record::VideoReader;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};

pub(crate) const PREVIEW_MAX_W: u32 = 1280;
pub(crate) const PREVIEW_DRAG_MAX_W: u32 = 854;
pub(crate) const FILMSTRIP_THUMB_W: u32 = 160;
const LIB_THUMB_MAX_W: u32 = 360;
const LIB_THUMB_MAX_H: u32 = 360;

#[derive(Clone)]
pub(crate) struct LibThumbReq {
    pub id: u64,
    pub path: PathBuf,
    pub is_video: bool,
}

#[derive(Clone)]
struct SeekReq {
    job_id: u64,
    path: PathBuf,
    ms: u64,
    max_w: u32,
}

#[derive(Clone)]
struct ProbeReq {
    job_id: u64,
    path: PathBuf,
}

#[derive(Clone)]
struct ThumbTask {
    job_id: u64,
    path: PathBuf,
    index: usize,
    ms: u64,
}

#[derive(Clone)]
struct BatchFilmstripReq {
    job_id: u64,
    path: PathBuf,
    duration_ms: u64,
    count: usize,
}

#[derive(Default)]
struct SharedState {
    shutdown: bool,
    active_job_id: u64,
    reader: Option<Arc<dyn VideoReader>>,
    ffmpeg: Option<PathBuf>,
    ffprobe: Option<PathBuf>,
    ctx: Option<egui::Context>,
    seek: Option<SeekReq>,
    probe: Option<ProbeReq>,
    filmstrip_batch: Option<BatchFilmstripReq>,
    thumbs: VecDeque<ThumbTask>,
    lib_thumbs: VecDeque<LibThumbReq>,
}

pub(crate) enum WorkerMsg {
    Probe {
        job_id: u64,
        duration_ms: u64,
        has_audio: bool,
    },
    Frame {
        job_id: u64,
        ms: u64,
        image: Result<egui::ColorImage, String>,
    },
    Thumb {
        job_id: u64,
        index: usize,
        image: egui::ColorImage,
    },
    ThumbBatch {
        job_id: u64,
        images: Vec<(usize, egui::ColorImage)>,
    },
    LibThumb {
        id: u64,
        image: Option<egui::ColorImage>,
    },
}

pub(crate) struct VideoWorker {
    shared: Arc<(Mutex<SharedState>, Condvar)>,
    rx: Receiver<WorkerMsg>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl VideoWorker {
    pub(crate) fn new(
        reader: Option<Arc<dyn VideoReader>>,
        ffmpeg: Option<PathBuf>,
        ffprobe: Option<PathBuf>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new((
            Mutex::new(SharedState {
                reader,
                ffmpeg,
                ffprobe,
                ..SharedState::default()
            }),
            Condvar::new(),
        ));
        let bg = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("screenit-video-worker".to_string())
            .spawn(move || worker_loop(bg, tx))
            .ok();
        Self { shared, rx, thread }
    }

    pub(crate) fn set_tools(
        &self,
        ffmpeg: Option<PathBuf>,
        ffprobe: Option<PathBuf>,
        ctx: &egui::Context,
    ) {
        if let Ok(mut st) = self.shared.0.lock() {
            st.ffmpeg = ffmpeg;
            st.ffprobe = ffprobe;
            st.ctx = Some(ctx.clone());
        }
    }

    pub(crate) fn request_probe(&self, job_id: u64, path: PathBuf, ctx: &egui::Context) {
        if let Ok(mut st) = self.shared.0.lock() {
            st.ctx = Some(ctx.clone());
            st.active_job_id = job_id;
            st.seek = None;
            st.probe = Some(ProbeReq { job_id, path });
            st.filmstrip_batch = None;
            st.thumbs.clear();
            self.shared.1.notify_one();
        }
    }

    /// Discard queued probe/seek/filmstrip work for a closed or superseded video.
    pub(crate) fn cancel_job(&self, job_id: u64) {
        if let Ok(mut st) = self.shared.0.lock() {
            if st.active_job_id == job_id {
                st.active_job_id = st.active_job_id.wrapping_add(1);
            }
            if st.probe.as_ref().is_some_and(|r| r.job_id == job_id) {
                st.probe = None;
            }
            if st.seek.as_ref().is_some_and(|r| r.job_id == job_id) {
                st.seek = None;
            }
            if st
                .filmstrip_batch
                .as_ref()
                .is_some_and(|r| r.job_id == job_id)
            {
                st.filmstrip_batch = None;
            }
            st.thumbs.retain(|t| t.job_id != job_id);
        }
    }

    /// Latest-wins seek request: rapid scrubbing coalesces to the newest timestamp.
    pub(crate) fn request_seek(
        &self,
        job_id: u64,
        path: PathBuf,
        ms: u64,
        max_w: u32,
        ctx: &egui::Context,
    ) {
        if let Ok(mut st) = self.shared.0.lock() {
            st.ctx = Some(ctx.clone());
            st.seek = Some(SeekReq {
                job_id,
                path,
                ms,
                max_w,
            });
            self.shared.1.notify_one();
        }
    }

    pub(crate) fn request_filmstrip(
        &self,
        job_id: u64,
        path: PathBuf,
        duration_ms: u64,
        count: usize,
        ctx: &egui::Context,
    ) {
        let count = count.clamp(1, 24);
        if let Ok(mut st) = self.shared.0.lock() {
            st.ctx = Some(ctx.clone());
            st.thumbs.clear();
            if st.ffmpeg.is_some() {
                st.filmstrip_batch = Some(BatchFilmstripReq {
                    job_id,
                    path,
                    duration_ms,
                    count,
                });
            } else {
                st.filmstrip_batch = None;
                for i in 0..count {
                    let ms = duration_ms.saturating_mul(i as u64) / (count as u64);
                    st.thumbs.push_back(ThumbTask {
                        job_id,
                        path: path.clone(),
                        index: i,
                        ms,
                    });
                }
            }
            self.shared.1.notify_one();
        }
    }

    pub(crate) fn request_lib_thumb(&self, req: LibThumbReq, ctx: &egui::Context) -> bool {
        if let Ok(mut st) = self.shared.0.lock() {
            st.ctx = Some(ctx.clone());
            if st.lib_thumbs.len() < 48 && !st.lib_thumbs.iter().any(|r| r.id == req.id) {
                st.lib_thumbs.push_back(req);
                self.shared.1.notify_one();
                return true;
            }
        }
        false
    }

    pub(crate) fn poll(&self) -> Vec<WorkerMsg> {
        let mut out = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            out.push(msg);
        }
        out
    }
}

impl Drop for VideoWorker {
    fn drop(&mut self) {
        if let Ok(mut st) = self.shared.0.lock() {
            st.shutdown = true;
            st.filmstrip_batch = None;
            st.thumbs.clear();
            st.lib_thumbs.clear();
            self.shared.1.notify_all();
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

enum NextJob {
    Shutdown,
    Probe(ProbeReq),
    Seek(SeekReq),
    BatchFilmstrip(BatchFilmstripReq),
    Thumb(ThumbTask),
    LibThumb(LibThumbReq),
}

struct Tools {
    reader: Option<Arc<dyn VideoReader>>,
    ffmpeg: Option<PathBuf>,
    ffprobe: Option<PathBuf>,
    ctx: Option<egui::Context>,
}

fn next_job(shared: &(Mutex<SharedState>, Condvar)) -> Option<(NextJob, Tools)> {
    let mut st = shared.0.lock().ok()?;
    loop {
        if st.shutdown {
            return Some((NextJob::Shutdown, snap_tools(&st)));
        }
        // Strict priority: probe -> seek (latest-wins) -> batch filmstrip -> single thumb -> lib.
        let job = if let Some(p) = st.probe.take() {
            Some(NextJob::Probe(p))
        } else if let Some(s) = st.seek.take() {
            Some(NextJob::Seek(s))
        } else if let Some(b) = st.filmstrip_batch.take() {
            Some(NextJob::BatchFilmstrip(b))
        } else if let Some(t) = st.thumbs.pop_front() {
            Some(NextJob::Thumb(t))
        } else {
            st.lib_thumbs.pop_front().map(NextJob::LibThumb)
        };
        if let Some(j) = job {
            return Some((j, snap_tools(&st)));
        }
        st = shared.1.wait(st).ok()?;
    }
}

fn snap_tools(st: &SharedState) -> Tools {
    Tools {
        reader: st.reader.clone(),
        ffmpeg: st.ffmpeg.clone(),
        ffprobe: st.ffprobe.clone(),
        ctx: st.ctx.clone(),
    }
}

fn worker_loop(shared: Arc<(Mutex<SharedState>, Condvar)>, tx: Sender<WorkerMsg>) {
    while let Some((job, tools)) = next_job(&shared) {
        let msg = match job {
            NextJob::Shutdown => break,
            NextJob::Probe(p) => handle_probe(&p, &tools),
            NextJob::Seek(s) => handle_seek(&s, &tools),
            NextJob::BatchFilmstrip(b) => match handle_batch_filmstrip(&b, &tools) {
                Some(m) => m,
                None => {
                    enqueue_fallback_thumbs(&shared, &b);
                    continue;
                }
            },
            NextJob::Thumb(t) => match handle_thumb(&t, &tools) {
                Some(m) => m,
                None => continue,
            },
            NextJob::LibThumb(lt) => WorkerMsg::LibThumb {
                id: lt.id,
                image: decode_lib_thumb(&lt, &tools),
            },
        };
        if tx.send(msg).is_err() {
            break;
        }
        if let Some(ctx) = tools.ctx {
            ctx.request_repaint();
        }
    }
}

fn handle_probe(req: &ProbeReq, tools: &Tools) -> WorkerMsg {
    if let Some(reader) = &tools.reader
        && let Ok(info) = reader.probe(&req.path)
        && info.duration_ms > 0
    {
        return WorkerMsg::Probe {
            job_id: req.job_id,
            duration_ms: info.duration_ms,
            has_audio: info.has_audio,
        };
    }
    if let Some(ffprobe) = &tools.ffprobe
        && let Some(info) = probe_with_ffprobe(ffprobe, &req.path)
    {
        return WorkerMsg::Probe {
            job_id: req.job_id,
            duration_ms: info.duration_ms,
            has_audio: info.has_audio,
        };
    }
    WorkerMsg::Probe {
        job_id: req.job_id,
        duration_ms: 0,
        has_audio: false,
    }
}

fn decode_video_frame(path: &Path, ms: u64, max_w: u32, tools: &Tools) -> Result<Raster, String> {
    if let Some(reader) = &tools.reader
        && let Ok(img) = reader.frame_at(path, ms)
    {
        return Ok(resize_max_width(img, max_w));
    }
    if let Some(ffmpeg) = &tools.ffmpeg {
        return extract_frame_png(ffmpeg, path, ms, Some(max_w));
    }
    Err("Unable to decode frame (no video reader or ffmpeg.exe available).".to_string())
}

fn raster_to_color_image(img: &Raster) -> egui::ColorImage {
    egui::ColorImage::from_rgba_unmultiplied(
        [img.width() as usize, img.height() as usize],
        img.data(),
    )
}

fn handle_seek(req: &SeekReq, tools: &Tools) -> WorkerMsg {
    let image = decode_video_frame(&req.path, req.ms, req.max_w.max(320), tools)
        .map(|r| raster_to_color_image(&r));
    WorkerMsg::Frame {
        job_id: req.job_id,
        ms: req.ms,
        image,
    }
}

fn handle_batch_filmstrip(req: &BatchFilmstripReq, tools: &Tools) -> Option<WorkerMsg> {
    let ffmpeg = tools.ffmpeg.as_ref()?;
    let frames = extract_filmstrip_batch(
        ffmpeg,
        &req.path,
        req.duration_ms,
        req.count,
        FILMSTRIP_THUMB_W,
    )
    .ok()?;
    let images = frames
        .into_iter()
        .map(|(idx, r)| (idx, raster_to_color_image(&r)))
        .collect();
    Some(WorkerMsg::ThumbBatch {
        job_id: req.job_id,
        images,
    })
}

fn enqueue_fallback_thumbs(shared: &(Mutex<SharedState>, Condvar), req: &BatchFilmstripReq) {
    if let Ok(mut st) = shared.0.lock() {
        if st.active_job_id != req.job_id {
            return;
        }
        for i in 0..req.count {
            let ms = req.duration_ms.saturating_mul(i as u64) / (req.count as u64).max(1);
            st.thumbs.push_back(ThumbTask {
                job_id: req.job_id,
                path: req.path.clone(),
                index: i,
                ms,
            });
        }
    }
}

fn handle_thumb(task: &ThumbTask, tools: &Tools) -> Option<WorkerMsg> {
    let img = decode_video_frame(&task.path, task.ms, FILMSTRIP_THUMB_W, tools).ok()?;
    Some(WorkerMsg::Thumb {
        job_id: task.job_id,
        index: task.index,
        image: raster_to_color_image(&img),
    })
}

fn decode_lib_thumb(req: &LibThumbReq, tools: &Tools) -> Option<egui::ColorImage> {
    let raster = if req.is_video {
        decode_video_frame(&req.path, 0, LIB_THUMB_MAX_W, tools).ok()?
    } else if screenit_format::is_project(&req.path) {
        let doc = screenit_format::load(&req.path).ok()?;
        make_thumbnail(
            screenit_compose::flatten(&doc),
            LIB_THUMB_MAX_W,
            LIB_THUMB_MAX_H,
        )
    } else {
        const MAX_THUMB_BYTES: u64 = 128 * 1024 * 1024;
        if std::fs::metadata(&req.path).ok()?.len() > MAX_THUMB_BYTES {
            return None;
        }
        let bytes = std::fs::read(&req.path).ok()?;
        make_thumbnail(
            screenit_codecs::decode(&bytes).ok()?,
            LIB_THUMB_MAX_W,
            LIB_THUMB_MAX_H,
        )
    };
    Some(raster_to_color_image(&raster))
}
