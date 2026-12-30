//! Dual-thread background video worker so scrubbing and playback (`probe` / `seek`) never stall
//! behind filmstrip generation or library thumbnail decoding. Uses the injected native
//! `VideoReader` (Media Foundation); zero external binaries.

use crate::video_trim::{make_thumbnail, resize_max_width};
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
    scrub: bool,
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
struct ScrubState {
    shutdown: bool,
    reader: Option<Arc<dyn VideoReader>>,
    ctx: Option<egui::Context>,
    probe: Option<ProbeReq>,
    seek: Option<SeekReq>,
}

#[derive(Default)]
struct ThumbState {
    shutdown: bool,
    active_job_id: u64,
    reader: Option<Arc<dyn VideoReader>>,
    ctx: Option<egui::Context>,
    filmstrip_batch: Option<BatchFilmstripReq>,
    thumbs: VecDeque<ThumbTask>,
    lib_thumbs: VecDeque<LibThumbReq>,
}

pub(crate) enum WorkerMsg {
    Probe {
        job_id: u64,
        duration_ms: u64,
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
    scrub: Arc<(Mutex<ScrubState>, Condvar)>,
    thumb: Arc<(Mutex<ThumbState>, Condvar)>,
    rx: Receiver<WorkerMsg>,
    scrub_thread: Option<std::thread::JoinHandle<()>>,
    thumb_thread: Option<std::thread::JoinHandle<()>>,
}

impl VideoWorker {
    pub(crate) fn new(reader: Option<Arc<dyn VideoReader>>) -> Self {
        let (tx, rx) = mpsc::channel();
        let scrub = Arc::new((
            Mutex::new(ScrubState {
                reader: reader.clone(),
                ..ScrubState::default()
            }),
            Condvar::new(),
        ));
        let thumb = Arc::new((
            Mutex::new(ThumbState {
                reader,
                ..ThumbState::default()
            }),
            Condvar::new(),
        ));
        let (sc_bg, sc_tx) = (Arc::clone(&scrub), tx.clone());
        let scrub_thread = std::thread::Builder::new()
            .name("screenit-video-scrub".to_string())
            .spawn(move || scrub_loop(sc_bg, sc_tx))
            .ok();
        let th_bg = Arc::clone(&thumb);
        let thumb_thread = std::thread::Builder::new()
            .name("screenit-video-thumbs".to_string())
            .spawn(move || thumb_loop(th_bg, tx))
            .ok();
        Self {
            scrub,
            thumb,
            rx,
            scrub_thread,
            thumb_thread,
        }
    }

    pub(crate) fn request_probe(&self, job_id: u64, path: PathBuf, ctx: &egui::Context) {
        if let Ok(mut st) = self.scrub.0.lock() {
            st.ctx = Some(ctx.clone());
            st.seek = None;
            st.probe = Some(ProbeReq { job_id, path });
            self.scrub.1.notify_one();
        }
        if let Ok(mut st) = self.thumb.0.lock() {
            st.ctx = Some(ctx.clone());
            st.active_job_id = job_id;
            st.filmstrip_batch = None;
            st.thumbs.clear();
        }
    }

    /// Discard queued probe/seek/filmstrip work for a closed or superseded video.
    pub(crate) fn cancel_job(&self, job_id: u64) {
        if let Ok(mut st) = self.scrub.0.lock() {
            if st.probe.as_ref().is_some_and(|r| r.job_id == job_id) {
                st.probe = None;
            }
            if st.seek.as_ref().is_some_and(|r| r.job_id == job_id) {
                st.seek = None;
            }
        }
        if let Ok(mut st) = self.thumb.0.lock() {
            if st.active_job_id == job_id {
                st.active_job_id = st.active_job_id.wrapping_add(1);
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

    /// Latest-wins seek request on the dedicated scrub thread (never blocked by thumbnails).
    pub(crate) fn request_seek(
        &self,
        job_id: u64,
        path: PathBuf,
        ms: u64,
        max_w: u32,
        scrub: bool,
        ctx: &egui::Context,
    ) {
        if let Ok(mut st) = self.scrub.0.lock() {
            st.ctx = Some(ctx.clone());
            st.seek = Some(SeekReq {
                job_id,
                path,
                ms,
                max_w,
                scrub,
            });
            self.scrub.1.notify_one();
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
        if let Ok(mut st) = self.thumb.0.lock() {
            st.ctx = Some(ctx.clone());
            st.thumbs.clear();
            st.filmstrip_batch = Some(BatchFilmstripReq {
                job_id,
                path,
                duration_ms,
                count,
            });
            self.thumb.1.notify_one();
        }
    }

    pub(crate) fn request_lib_thumb(&self, req: LibThumbReq, ctx: &egui::Context) -> bool {
        if let Ok(mut st) = self.thumb.0.lock() {
            st.ctx = Some(ctx.clone());
            if st.lib_thumbs.len() < 48 && !st.lib_thumbs.iter().any(|r| r.id == req.id) {
                st.lib_thumbs.push_back(req);
                self.thumb.1.notify_one();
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
        if let Ok(mut st) = self.scrub.0.lock() {
            st.shutdown = true;
            st.probe = None;
            st.seek = None;
            self.scrub.1.notify_all();
        }
        if let Ok(mut st) = self.thumb.0.lock() {
            st.shutdown = true;
            st.filmstrip_batch = None;
            st.thumbs.clear();
            st.lib_thumbs.clear();
            self.thumb.1.notify_all();
        }
        if let Some(h) = self.scrub_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.thumb_thread.take() {
            let _ = h.join();
        }
    }
}

enum NextScrub {
    Shutdown,
    Probe(ProbeReq),
    Seek(SeekReq),
}

enum NextThumb {
    Shutdown,
    BatchFilmstrip(BatchFilmstripReq),
    Thumb(ThumbTask),
    LibThumb(LibThumbReq),
}

type ScrubJob = (
    NextScrub,
    Option<Arc<dyn VideoReader>>,
    Option<egui::Context>,
);
type ThumbJob = (
    NextThumb,
    Option<Arc<dyn VideoReader>>,
    Option<egui::Context>,
);

fn next_scrub(shared: &(Mutex<ScrubState>, Condvar)) -> Option<ScrubJob> {
    let mut st = shared.0.lock().ok()?;
    loop {
        if st.shutdown {
            return Some((NextScrub::Shutdown, None, None));
        }
        let job = if let Some(p) = st.probe.take() {
            Some(NextScrub::Probe(p))
        } else {
            st.seek.take().map(NextScrub::Seek)
        };
        if let Some(j) = job {
            return Some((j, st.reader.clone(), st.ctx.clone()));
        }
        st = shared.1.wait(st).ok()?;
    }
}

fn next_thumb(shared: &(Mutex<ThumbState>, Condvar)) -> Option<ThumbJob> {
    let mut st = shared.0.lock().ok()?;
    loop {
        if st.shutdown {
            return Some((NextThumb::Shutdown, None, None));
        }
        let job = if let Some(b) = st.filmstrip_batch.take() {
            Some(NextThumb::BatchFilmstrip(b))
        } else if let Some(t) = st.thumbs.pop_front() {
            Some(NextThumb::Thumb(t))
        } else {
            st.lib_thumbs.pop_front().map(NextThumb::LibThumb)
        };
        if let Some(j) = job {
            return Some((j, st.reader.clone(), st.ctx.clone()));
        }
        st = shared.1.wait(st).ok()?;
    }
}

fn scrub_loop(shared: Arc<(Mutex<ScrubState>, Condvar)>, tx: Sender<WorkerMsg>) {
    while let Some((job, reader, ctx)) = next_scrub(&shared) {
        let msg = match job {
            NextScrub::Shutdown => break,
            NextScrub::Probe(p) => handle_probe(&p, reader.as_ref()),
            NextScrub::Seek(s) => handle_seek(&s, reader.as_ref()),
        };
        if tx.send(msg).is_err() {
            break;
        }
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    }
}

fn thumb_loop(shared: Arc<(Mutex<ThumbState>, Condvar)>, tx: Sender<WorkerMsg>) {
    while let Some((job, reader, ctx)) = next_thumb(&shared) {
        let msg = match job {
            NextThumb::Shutdown => break,
            NextThumb::BatchFilmstrip(b) => match handle_batch_filmstrip(&b, reader.as_ref()) {
                Some(m) => m,
                None => {
                    enqueue_fallback_thumbs(&shared, &b);
                    continue;
                }
            },
            NextThumb::Thumb(t) => match handle_thumb(&t, reader.as_ref()) {
                Some(m) => m,
                None => continue,
            },
            NextThumb::LibThumb(lt) => WorkerMsg::LibThumb {
                id: lt.id,
                image: decode_lib_thumb(&lt, reader.as_ref()),
            },
        };
        if tx.send(msg).is_err() {
            break;
        }
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    }
}

fn handle_probe(req: &ProbeReq, reader: Option<&Arc<dyn VideoReader>>) -> WorkerMsg {
    if let Some(reader) = reader
        && let Ok(info) = reader.probe(&req.path)
        && info.duration_ms > 0
    {
        return WorkerMsg::Probe {
            job_id: req.job_id,
            duration_ms: info.duration_ms,
        };
    }
    WorkerMsg::Probe {
        job_id: req.job_id,
        duration_ms: 0,
    }
}

fn decode_video_frame(
    path: &Path,
    ms: u64,
    max_w: u32,
    scrub: bool,
    reader: Option<&Arc<dyn VideoReader>>,
) -> Result<Raster, String> {
    let reader =
        reader.ok_or_else(|| "Unable to decode frame (no video reader available).".to_string())?;
    let res = if scrub {
        reader.frame_at_scrub(path, ms, max_w)
    } else {
        reader.frame_at_scaled(path, ms, max_w)
    };
    res.map(|img| resize_max_width(img, max_w))
        .map_err(|e| e.to_string())
}

fn raster_to_color_image(img: &Raster) -> egui::ColorImage {
    egui::ColorImage::from_rgba_unmultiplied(
        [img.width() as usize, img.height() as usize],
        img.data(),
    )
}

fn handle_seek(req: &SeekReq, reader: Option<&Arc<dyn VideoReader>>) -> WorkerMsg {
    let image = decode_video_frame(&req.path, req.ms, req.max_w.max(320), req.scrub, reader)
        .map(|r| raster_to_color_image(&r));
    WorkerMsg::Frame {
        job_id: req.job_id,
        ms: req.ms,
        image,
    }
}

fn handle_batch_filmstrip(
    req: &BatchFilmstripReq,
    reader: Option<&Arc<dyn VideoReader>>,
) -> Option<WorkerMsg> {
    let reader = reader?;
    let frames = reader
        .filmstrip(&req.path, req.count, FILMSTRIP_THUMB_W)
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

fn enqueue_fallback_thumbs(shared: &(Mutex<ThumbState>, Condvar), req: &BatchFilmstripReq) {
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

fn handle_thumb(task: &ThumbTask, reader: Option<&Arc<dyn VideoReader>>) -> Option<WorkerMsg> {
    let img = decode_video_frame(&task.path, task.ms, FILMSTRIP_THUMB_W, false, reader).ok()?;
    Some(WorkerMsg::Thumb {
        job_id: task.job_id,
        index: task.index,
        image: raster_to_color_image(&img),
    })
}

fn decode_lib_thumb(
    req: &LibThumbReq,
    reader: Option<&Arc<dyn VideoReader>>,
) -> Option<egui::ColorImage> {
    let raster = if req.is_video {
        // Use single-frame `filmstrip(1)` so library thumbnails open their own reader and never
        // contend with the scrubbing reader's mutex.
        reader?
            .filmstrip(&req.path, 1, LIB_THUMB_MAX_W)
            .ok()?
            .into_iter()
            .next()
            .map(|(_, r)| r)?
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
