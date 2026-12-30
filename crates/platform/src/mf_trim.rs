//! Native Windows Media Foundation multi-segment video trimmer.
//!
//! Replaces bundled `ffmpeg.exe` / `ffprobe.exe` with pure Windows Media Foundation:
//! - Accurate mode (`reencode = true`): frame-accurate RGB32 + sample-accurate 48 kHz stereo PCM
//!   splicing across any number of kept segments, encoded via `mf::open_writer` (quality-based
//!   VBR H.264 High + 128 kbps AAC).
//! - Fast copy mode (`reencode = false`): compressed sample passthrough aligned to keyframes
//!   (`MFSampleExtension_CleanPoint`) with `MFSampleExtension_Discontinuity` at segment joins.

#![allow(unsafe_code)]

use crate::mf::{self, init_mf, open_reader, open_writer, wide};
use crate::playback;
use screenit_geom::Rect;
use screenit_record::audio::{CHANNELS, RATE};
use screenit_record::{
    Codec, OutputSize, RecordConfig, RecordError, RecordingResult, TrimRequest, TrimSegment,
    VideoTrimmer,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSample, IMFSinkWriter, IMFSourceReader, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MFCreateAttributes, MFCreateSinkWriterFromURL,
    MFCreateSourceReaderFromURL, MFSampleExtension_CleanPoint, MFSampleExtension_Discontinuity,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{GUID, PCWSTR};

const FLAG_ERROR: u32 = 0x0000_0001;
const FLAG_EOS: u32 = 0x0000_0002;
const BYTES_PER_PCM_FRAME: usize = 4; // 16-bit stereo

fn err<E: std::fmt::Display>(e: E) -> RecordError {
    RecordError::Platform(e.to_string())
}

fn unique_stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn same_path(a: &Path, b: &Path) -> bool {
    if let (Ok(x), Ok(y)) = (a.canonicalize(), b.canonicalize()) {
        return x == y;
    }
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    norm(a) == norm(b)
}

struct TempFile(Option<PathBuf>);

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn seek_hns(reader: &IMFSourceReader, hns: i64) -> Result<(), RecordError> {
    // SAFETY: GUID_NULL selects 100-ns presentation time; PROPVARIANT is copied by MF.
    unsafe {
        reader
            .SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(hns.max(0)))
            .map_err(err)
    }
}

fn probe_fps(reader: &IMFSourceReader) -> u32 {
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    // SAFETY: reads frame-rate attribute from native/current video media type.
    let packed = unsafe {
        reader
            .GetNativeMediaType(stream, 0)
            .ok()
            .and_then(|mt| mt.GetUINT64(&MF_MT_FRAME_RATE).ok())
            .or_else(|| {
                reader
                    .GetCurrentMediaType(stream)
                    .ok()
                    .and_then(|mt| mt.GetUINT64(&MF_MT_FRAME_RATE).ok())
            })
    };
    let Some(p) = packed else { return 30 };
    let (num, den) = ((p >> 32) as u64, p as u32 as u64);
    if num == 0 || den == 0 {
        return 30;
    }
    ((num + den / 2) / den).clamp(1, 120) as u32
}

fn probe_display_size(reader: &IMFSourceReader) -> Result<(u32, u32), RecordError> {
    let (cw, ch, _) = mf::frame_size(reader)?;
    let (w, h) = mf::display_area(reader)
        .map(|(_, _, dw, dh)| (dw.min(cw), dh.min(ch)))
        .filter(|&(dw, dh)| dw > 0 && dh > 0)
        .unwrap_or((cw, ch));
    let w = (w & !1).max(2);
    let h = (h & !1).max(2);
    Ok((w, h))
}

/// Validates request, creates a unique temp path in the destination directory, and atomically
/// moves it into place on success.
fn prepare_output(req: &TrimRequest) -> Result<(PathBuf, TempFile), RecordError> {
    if !req.input.is_file() {
        return Err(err(format!(
            "Input file not found: {}",
            req.input.display()
        )));
    }
    if same_path(&req.input, &req.output) {
        return Err(err(
            "Output path must be different from the original video file.",
        ));
    }
    if req.segments.is_empty() || req.segments.iter().all(|s| s.end_ms <= s.start_ms) {
        return Err(err(
            "Cannot remove the entire video. Leave at least one section.",
        ));
    }
    let dir = req
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).map_err(err)?;
    let stem = req
        .output
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "export".to_string());
    let tmp = dir.join(format!(
        ".{stem}.{}.{}.tmp.mp4",
        std::process::id(),
        unique_stamp()
    ));
    Ok((tmp.clone(), TempFile(Some(tmp))))
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), RecordError> {
    if cancel.load(Ordering::SeqCst) {
        Err(err("Export cancelled."))
    } else {
        Ok(())
    }
}

pub struct MfVideoTrimmer;

impl VideoTrimmer for MfVideoTrimmer {
    fn trim(
        &self,
        req: &TrimRequest,
        cancel: &AtomicBool,
        progress: &dyn Fn(f32),
    ) -> Result<RecordingResult, RecordError> {
        init_mf()?;
        let (tmp, mut guard) = prepare_output(req)?;
        let segs: Vec<TrimSegment> = req
            .segments
            .iter()
            .copied()
            .filter(|s| s.end_ms > s.start_ms)
            .collect();
        let res = if req.reencode {
            trim_accurate(&req.input, &tmp, &segs, cancel, progress)
        } else {
            trim_fast_copy(&req.input, &tmp, &segs, cancel, progress)
        }?;
        check_cancel(cancel)?;
        std::fs::rename(&tmp, &req.output).map_err(err)?;
        guard.0 = None;
        progress(1.0);
        Ok(RecordingResult {
            path: req.output.clone(),
            ..res
        })
    }
}

/// Drains audio samples overlapping `[seg_start_hns, seg_end_hns)` up to `limit_out_hns` and
/// writes exact sample-sliced 48 kHz stereo PCM chunks rebased onto `out_base_hns`.
struct AudioSlicer {
    reader: IMFSourceReader,
    stream: u32,
    seg_start_hns: i64,
    seg_end_hns: i64,
    out_base_hns: i64,
    pending: Vec<i16>,
    /// Absolute source timestamp (100-ns) of `pending[0]`.
    next_src_hns: Option<i64>,
    done: bool,
}

impl AudioSlicer {
    fn new(reader: IMFSourceReader, stream: u32) -> Self {
        Self {
            reader,
            stream,
            seg_start_hns: 0,
            seg_end_hns: 0,
            out_base_hns: 0,
            pending: Vec::new(),
            next_src_hns: None,
            done: false,
        }
    }

    fn begin_segment(&mut self, start_hns: i64, end_hns: i64, out_base_hns: i64) {
        self.seg_start_hns = start_hns;
        self.seg_end_hns = end_hns;
        self.out_base_hns = out_base_hns;
        self.pending.clear();
        self.next_src_hns = None;
        self.done = false;
        let _ = seek_hns(&self.reader, start_hns);
    }

    fn pump_until(
        &mut self,
        writer: &IMFSinkWriter,
        up_to_out_hns: i64,
    ) -> Result<(), RecordError> {
        let ch = usize::from(CHANNELS);
        let chunk_frames = RATE as usize / 5; // 200 ms
        let chunk_samples = chunk_frames * ch;
        let src_limit = self
            .seg_start_hns
            .saturating_add(up_to_out_hns.saturating_sub(self.out_base_hns))
            .min(self.seg_end_hns);

        while !self.done {
            if self.pending.len() >= chunk_samples {
                self.emit_chunk(writer, chunk_samples)?;
                if self.next_src_hns.is_some_and(|t| t >= src_limit) {
                    return Ok(());
                }
                continue;
            }
            if self.next_src_hns.is_some_and(|t| t >= src_limit) {
                return Ok(());
            }
            if !self.read_more()? {
                break;
            }
        }
        if !self.pending.is_empty() && (self.done || self.pending.len() >= chunk_samples) {
            let take = self.pending.len() / ch * ch;
            if take > 0 {
                self.emit_chunk(writer, take)?;
            }
        }
        Ok(())
    }

    fn emit_chunk(&mut self, writer: &IMFSinkWriter, samples: usize) -> Result<(), RecordError> {
        let ch = usize::from(CHANNELS);
        let n = samples.min(self.pending.len()) / ch * ch;
        if n == 0 {
            return Ok(());
        }
        let pcm: Vec<i16> = self.pending.drain(..n).collect();
        let src_ts = self.next_src_hns.unwrap_or(self.seg_start_hns);
        let dur_hns = (n / ch) as i64 * 10_000_000 / i64::from(RATE);
        let out_ts = self
            .out_base_hns
            .saturating_add(src_ts.saturating_sub(self.seg_start_hns));
        let chunk = screenit_record::audio::AudioChunk {
            ts_100ns: out_ts.max(0),
            dur_100ns: dur_hns.max(1),
            pcm,
        };
        let sample = mf::make_audio_sample(&chunk)?;
        // SAFETY: `self.stream` is a valid audio stream added before BeginWriting.
        unsafe { writer.WriteSample(self.stream, &sample).map_err(err)? };
        self.next_src_hns = Some(src_ts.saturating_add(dur_hns));
        Ok(())
    }

    #[allow(clippy::cognitive_complexity)]
    fn read_more(&mut self) -> Result<bool, RecordError> {
        let ch = usize::from(CHANNELS);
        // SAFETY: reads decoded PCM from the owned audio source reader.
        let (flags, ts, sample) = unsafe {
            let (mut flags, mut ts) = (0u32, 0i64);
            let mut sample: Option<IMFSample> = None;
            self.reader
                .ReadSample(
                    MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )
                .map_err(err)?;
            (flags, ts, sample)
        };
        if flags & FLAG_ERROR != 0 {
            return Err(err("audio stream error"));
        }
        if let Some(s) = sample {
            // SAFETY: buffer is locked only during the copy into `raw`.
            let raw: Vec<i16> = unsafe {
                let buf = s.ConvertToContiguousBuffer().map_err(err)?;
                let (mut ptr, mut len) = (std::ptr::null_mut(), 0u32);
                buf.Lock(&mut ptr, None, Some(&mut len)).map_err(err)?;
                let out = if ptr.is_null() || len == 0 {
                    Vec::new()
                } else {
                    let n = (len as usize) / BYTES_PER_PCM_FRAME * BYTES_PER_PCM_FRAME;
                    std::slice::from_raw_parts(ptr, n)
                        .chunks_exact(2)
                        .map(|b| i16::from_le_bytes([b[0], b[1]]))
                        .collect()
                };
                buf.Unlock().map_err(err)?;
                out
            };
            let frames = raw.len() / ch;
            if frames > 0 {
                let dur_hns = frames as i64 * 10_000_000 / i64::from(RATE);
                let end_ts = ts.saturating_add(dur_hns);
                if end_ts > self.seg_start_hns && ts < self.seg_end_hns {
                    let skip_frames = if ts < self.seg_start_hns {
                        ((self.seg_start_hns - ts) * i64::from(RATE) / 10_000_000)
                            .clamp(0, frames as i64) as usize
                    } else {
                        0
                    };
                    let keep_end_frames = if end_ts > self.seg_end_hns {
                        ((self.seg_end_hns - ts) * i64::from(RATE) / 10_000_000)
                            .clamp(skip_frames as i64, frames as i64)
                            as usize
                    } else {
                        frames
                    };
                    if keep_end_frames > skip_frames {
                        if self.next_src_hns.is_none() {
                            let start_ts = ts
                                .saturating_add(skip_frames as i64 * 10_000_000 / i64::from(RATE));
                            self.next_src_hns = Some(start_ts.max(self.seg_start_hns));
                        }
                        self.pending
                            .extend_from_slice(&raw[skip_frames * ch..keep_end_frames * ch]);
                    }
                }
                if end_ts >= self.seg_end_hns {
                    self.done = true;
                    return Ok(false);
                }
            }
        }
        if flags & FLAG_EOS != 0 {
            self.done = true;
            return Ok(false);
        }
        Ok(true)
    }
}

#[allow(clippy::cognitive_complexity)]
fn trim_accurate(
    input: &Path,
    tmp_out: &Path,
    segs: &[TrimSegment],
    cancel: &AtomicBool,
    progress: &dyn Fn(f32),
) -> Result<RecordingResult, RecordError> {
    let reader = open_reader(input)?;
    let fps = probe_fps(&reader);
    let (w, h) = probe_display_size(&reader)?;
    let audio_reader = playback::open_audio(input).ok().flatten();
    let cfg = RecordConfig {
        region: Rect::new(0, 0, w, h),
        window: None,
        fps,
        codec: Codec::H264,
        size: OutputSize::Native,
        mic: None,
        system_audio: false,
        cursor_highlight: false,
        click_ripples: false,
        event_log: false,
        output: tmp_out.to_path_buf(),
    };
    let (writer, audio_stream) = open_writer(&cfg, w, h, audio_reader.is_some())?;
    let mut slicer = audio_reader
        .zip(audio_stream)
        .map(|(ar, stream)| AudioSlicer::new(ar, stream));
    let total_kept_ms: u64 = segs
        .iter()
        .map(|s| s.end_ms.saturating_sub(s.start_ms))
        .sum::<u64>()
        .max(1);
    let default_dur = (10_000_000.0 / f64::from(fps)).round() as i64;
    let mut out_base_hns = 0i64;
    let mut last_ts = -1i64;
    let mut frames = 0u64;

    for seg in segs {
        check_cancel(cancel)?;
        let start_hns = (seg.start_ms.min(i64::MAX as u64 / 10_000) as i64) * 10_000;
        let end_hns = (seg.end_ms.min(i64::MAX as u64 / 10_000) as i64) * 10_000;
        let seg_len_hns = end_hns.saturating_sub(start_hns).max(1);
        seek_hns(&reader, start_hns)?;
        if let Some(a) = slicer.as_mut() {
            a.begin_segment(start_hns, end_hns, out_base_hns);
        }
        let mut emitted_any = false;
        let mut hold_pre: Option<(screenit_raster::Raster, i64)> = None;
        loop {
            check_cancel(cancel)?;
            // SAFETY: reads decoded video sample from owned source reader.
            let (flags, ts, dur, sample) = unsafe {
                let (mut flags, mut ts) = (0u32, 0i64);
                let mut sample: Option<IMFSample> = None;
                reader
                    .ReadSample(
                        MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                        0,
                        None,
                        Some(&mut flags),
                        Some(&mut ts),
                        Some(&mut sample),
                    )
                    .map_err(err)?;
                let dur = sample
                    .as_ref()
                    .and_then(|s| s.GetSampleDuration().ok())
                    .filter(|&d| d > 0)
                    .unwrap_or(default_dur);
                (flags, ts, dur, sample)
            };
            if flags & FLAG_ERROR != 0 {
                return Err(err("video stream error during trim"));
            }
            if let Some(s) = sample {
                if ts < start_hns {
                    // Keep the latest pre-roll frame in case the next frame jumps past start_hns.
                    if let Ok(r) = mf::decode_sample_to_raster(&reader, &s, w, h) {
                        hold_pre = Some((r, dur));
                    }
                } else if ts >= end_hns {
                    break;
                } else {
                    if !emitted_any
                        && ts > start_hns.saturating_add(default_dur)
                        && let Some((pre, _)) = hold_pre.take()
                    {
                        let out_ts = out_base_hns.max(last_ts + 1);
                        let out_sample = mf::make_sample_sized(&pre, w, h, out_ts, default_dur)?;
                        // SAFETY: stream 0 exists and writer is active.
                        unsafe { writer.WriteSample(0, &out_sample).map_err(err)? };
                        last_ts = out_ts;
                        frames += 1;
                        emitted_any = true;
                    }
                    let raster = mf::decode_sample_to_raster(&reader, &s, w, h)?;
                    let rel = if !emitted_any {
                        0
                    } else {
                        ts.saturating_sub(start_hns)
                    };
                    let out_ts = out_base_hns.saturating_add(rel).max(last_ts + 1);
                    let out_sample = mf::make_sample_sized(&raster, w, h, out_ts, dur)?;
                    // SAFETY: stream 0 exists and writer is active.
                    unsafe { writer.WriteSample(0, &out_sample).map_err(err)? };
                    last_ts = out_ts;
                    frames += 1;
                    emitted_any = true;
                    if let Some(a) = slicer.as_mut() {
                        a.pump_until(&writer, out_ts.saturating_add(2_000_000))?;
                    }
                    if frames % 5 == 0 {
                        let done_ms = (out_ts.max(0) / 10_000) as u64;
                        progress((done_ms as f32 / total_kept_ms as f32).clamp(0.0, 0.99));
                    }
                }
            }
            if flags & FLAG_EOS != 0 {
                break;
            }
        }
        if !emitted_any && let Some((pre, _)) = hold_pre.take() {
            let out_ts = out_base_hns.max(last_ts + 1);
            let out_sample = mf::make_sample_sized(&pre, w, h, out_ts, seg_len_hns)?;
            // SAFETY: stream 0 exists and writer is active.
            unsafe { writer.WriteSample(0, &out_sample).map_err(err)? };
            last_ts = out_ts;
            frames += 1;
        }
        if let Some(a) = slicer.as_mut() {
            a.pump_until(&writer, out_base_hns.saturating_add(seg_len_hns))?;
        }
        out_base_hns = out_base_hns.saturating_add(seg_len_hns);
    }
    if frames == 0 {
        return Err(err("no frames matched the kept segments"));
    }
    // SAFETY: finalizes the MP4 container (moov atom).
    unsafe { writer.Finalize().map_err(err)? };
    Ok(RecordingResult {
        path: tmp_out.to_path_buf(),
        duration_ms: (out_base_hns.max(0) / 10_000) as u64,
        frames,
        width: w,
        height: h,
        has_audio: slicer.is_some(),
    })
}

fn open_native_reader(path: &Path) -> Result<IMFSourceReader, RecordError> {
    let p = wide(path);
    // SAFETY: standard MF source reader creation without video decoding.
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1).map_err(err)?;
        let attrs = attrs.ok_or_else(|| err("no attributes"))?;
        let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 0);
        MFCreateSourceReaderFromURL(PCWSTR(p.as_ptr()), &attrs).map_err(err)
    }
}

fn native_media_type(reader: &IMFSourceReader, stream: u32) -> Option<IMFMediaType> {
    // SAFETY: queries the stream's native compressed media type.
    unsafe { reader.GetNativeMediaType(stream, 0).ok() }
}

#[allow(clippy::cognitive_complexity)]
fn trim_fast_copy(
    input: &Path,
    tmp_out: &Path,
    segs: &[TrimSegment],
    cancel: &AtomicBool,
    progress: &dyn Fn(f32),
) -> Result<RecordingResult, RecordError> {
    let reader = open_native_reader(input)?;
    let v_stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let a_stream = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
    let v_mt = native_media_type(&reader, v_stream)
        .ok_or_else(|| err("Fast copy failed: no native video stream."))?;
    let a_mt = native_media_type(&reader, a_stream);
    // SAFETY: reads frame size attribute from compressed media type.
    let (w, h) = unsafe {
        let packed = v_mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
        ((packed >> 32) as u32, packed as u32)
    };
    let p = wide(tmp_out);
    // SAFETY: configures a passthrough sink writer with identical compressed media types.
    let (writer, out_v, out_a) = unsafe {
        let writer = MFCreateSinkWriterFromURL(PCWSTR(p.as_ptr()), None, None).map_err(err)?;
        let ov = writer.AddStream(&v_mt).map_err(|e| {
            err(format!(
                "Fast copy unsupported for this video ({e}); try Accurate mode."
            ))
        })?;
        writer.SetInputMediaType(ov, &v_mt, None).map_err(|e| {
            err(format!(
                "Fast copy unsupported for this video ({e}); try Accurate mode."
            ))
        })?;
        let oa = if let Some(am) = &a_mt {
            let s = writer.AddStream(am).map_err(|e| {
                err(format!(
                    "Fast copy unsupported for audio ({e}); try Accurate mode."
                ))
            })?;
            writer.SetInputMediaType(s, am, None).map_err(|e| {
                err(format!(
                    "Fast copy unsupported for audio ({e}); try Accurate mode."
                ))
            })?;
            Some(s)
        } else {
            None
        };
        writer.BeginWriting().map_err(err)?;
        (writer, ov, oa)
    };

    let total_kept_ms: u64 = segs
        .iter()
        .map(|s| s.end_ms.saturating_sub(s.start_ms))
        .sum::<u64>()
        .max(1);
    let mut out_base_hns = 0i64;
    let mut frames = 0u64;

    for (seg_idx, seg) in segs.iter().enumerate() {
        check_cancel(cancel)?;
        let start_hns = (seg.start_ms.min(i64::MAX as u64 / 10_000) as i64) * 10_000;
        let end_hns = (seg.end_ms.min(i64::MAX as u64 / 10_000) as i64) * 10_000;
        seek_hns(&reader, start_hns)?;
        let mut origin_ts: Option<i64> = None;
        let mut seg_end_seen = 0i64;
        let mut v_done = false;
        let mut a_done = out_a.is_none();
        let mut need_v_disc = seg_idx > 0;
        let mut need_a_disc = seg_idx > 0;

        while !(v_done && a_done) {
            check_cancel(cancel)?;
            // SAFETY: reads compressed samples from MF_SOURCE_READER_ANY_STREAM (0xFFFFFFFE).
            const ANY_STREAM: u32 = 0xFFFF_FFFE;
            let (stream_idx, flags, ts, sample) = unsafe {
                let (mut s_idx, mut flags, mut ts) = (0u32, 0u32, 0i64);
                let mut sample: Option<IMFSample> = None;
                reader
                    .ReadSample(
                        ANY_STREAM,
                        0,
                        Some(&mut s_idx),
                        Some(&mut flags),
                        Some(&mut ts),
                        Some(&mut sample),
                    )
                    .map_err(err)?;
                (s_idx, flags, ts, sample)
            };
            if flags & FLAG_ERROR != 0 {
                return Err(err("stream error during fast copy"));
            }
            let is_video = stream_idx == v_stream;
            let is_audio = stream_idx == a_stream;
            if flags & FLAG_EOS != 0 {
                if is_video {
                    v_done = true;
                } else if is_audio {
                    a_done = true;
                } else {
                    break;
                }
                continue;
            }
            let Some(s) = sample else { continue };
            if is_video && !v_done {
                if origin_ts.is_none() {
                    // Wait for a keyframe so the decoder starts cleanly.
                    // SAFETY: queries CleanPoint attribute on compressed sample.
                    let key = unsafe {
                        s.GetUINT32(&MFSampleExtension_CleanPoint)
                            .is_ok_and(|v| v != 0)
                    };
                    if !key {
                        continue;
                    }
                    origin_ts = Some(ts);
                }
                if ts >= end_hns {
                    v_done = true;
                    continue;
                }
                let origin = origin_ts.unwrap_or(ts);
                let rel = ts.saturating_sub(origin);
                // Preserve relative presentation timestamps so B-frame display order stays valid.
                let out_ts = out_base_hns.saturating_add(rel);
                // SAFETY: updates sample timestamp and writes to passthrough video stream.
                let dur = unsafe {
                    let _ = s.SetSampleTime(out_ts);
                    if need_v_disc {
                        let _ = s.SetUINT32(&MFSampleExtension_Discontinuity, 1);
                        need_v_disc = false;
                    }
                    let d = s.GetSampleDuration().unwrap_or(0).max(0);
                    writer.WriteSample(out_v, &s).map_err(err)?;
                    d
                };
                seg_end_seen = seg_end_seen.max(rel.saturating_add(dur));
                frames += 1;
                if frames % 10 == 0 {
                    let done_ms = (out_ts.max(0) / 10_000) as u64;
                    progress((done_ms as f32 / total_kept_ms as f32).clamp(0.0, 0.99));
                }
            } else if is_audio
                && !a_done
                && let Some(oa) = out_a
            {
                let Some(origin) = origin_ts else {
                    continue;
                };
                if ts < origin {
                    continue;
                }
                if ts >= end_hns {
                    a_done = true;
                    continue;
                }
                let out_ts = out_base_hns.saturating_add(ts.saturating_sub(origin));
                // SAFETY: updates sample timestamp and writes to passthrough audio stream.
                unsafe {
                    let _ = s.SetSampleTime(out_ts);
                    if need_a_disc {
                        let _ = s.SetUINT32(&MFSampleExtension_Discontinuity, 1);
                        need_a_disc = false;
                    }
                    writer.WriteSample(oa, &s).map_err(err)?;
                }
            }
        }
        out_base_hns = out_base_hns.saturating_add(seg_end_seen.max(10_000));
    }
    if frames == 0 {
        return Err(err(
            "Fast copy found no keyframes in the kept range; try Accurate mode.",
        ));
    }
    // SAFETY: finalizes the MP4 container.
    unsafe { writer.Finalize().map_err(err)? };
    Ok(RecordingResult {
        path: tmp_out.to_path_buf(),
        duration_ms: (out_base_hns.max(0) / 10_000) as u64,
        frames,
        width: w,
        height: h,
        has_audio: out_a.is_some(),
    })
}
