#![allow(clippy::collapsible_if)]
//! Media Foundation: H.264/H.265 MP4 screen recorder (`Recorder`) and a frame reader
//! (`VideoReader`). Capture is GDI-polled at the target frame rate; no external binaries.

use crate::audio::{AudioCapture, AudioKind};
use screenit_capture::ScreenSource;
use screenit_geom::{Point, Rect};
use screenit_raster::Raster;
use screenit_record::audio::{AudioChunk, AudioMixer, CHANNELS, RATE};
use screenit_record::{
    CameraSource, Codec, OutputSize, PipLayout, RecordConfig, RecordError, Recorder,
    RecordingResult, VideoInfo, VideoReader, VideoWriter, composite_webcam, draw_cursor_effects,
};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonQuality, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, ICodecAPI, IMF2DBuffer2,
    IMFAttributes, IMFMediaType, IMFSample, IMFSinkWriter, IMFSourceReader,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_MPEG2_LEVEL, MF_MT_MPEG2_PROFILE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX,
    MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION, MF2DBuffer_LockFlags_Read, MFAudioFormat_AAC,
    MFAudioFormat_PCM, MFCreateAttributes, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateSinkWriterFromURL, MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video,
    MFNominalRange_0_255, MFNominalRange_16_235, MFSTARTUP_FULL, MFStartup, MFVideoFormat_H264,
    MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoFormat_RGB32, MFVideoInterlace_Progressive,
    MFVideoTransferMatrix_BT601, MFVideoTransferMatrix_BT709, eAVEncCommonRateControlMode_Quality,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_UI4};
use windows::core::{GUID, Interface, PCWSTR};

fn err<E: std::fmt::Display>(e: E) -> RecordError {
    RecordError::Platform(e.to_string())
}

pub(crate) fn wide(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub(crate) fn init_mf() -> Result<(), RecordError> {
    // SAFETY: COM/MF initialisation; repeated calls are reference-counted and harmless.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(err)
    }
}

fn set_size(t: &IMFMediaType, key: &GUID, a: u32, b: u32) -> windows::core::Result<()> {
    // SAFETY: MF packs two u32 into one u64 attribute (MFSetAttributeSize/Ratio).
    unsafe { t.SetUINT64(key, (u64::from(a) << 32) | u64::from(b)) }
}

/// Raises the system timer resolution to 1 ms while alive so frame pacing sleeps are accurate
/// (the default 15.6 ms tick makes a 30 fps loop drift to ~24 fps).
struct FineTimer;

impl FineTimer {
    fn start() -> Self {
        // SAFETY: plain winmm call, undone by timeEndPeriod in Drop.
        unsafe { windows::Win32::Media::timeBeginPeriod(1) };
        Self
    }
}

impl Drop for FineTimer {
    fn drop(&mut self) {
        // SAFETY: matches the timeBeginPeriod(1) in start.
        unsafe { windows::Win32::Media::timeEndPeriod(1) };
    }
}

/// The sink writer is free-threaded: the video thread writes stream 0 while the capture thread
/// writes the audio stream and finalises only after the video thread has been joined.
struct SharedWriter(IMFSinkWriter);

// SAFETY: see above; MF sink writers serialise calls internally and are not thread-affine.
unsafe impl Send for SharedWriter {}

type Webcam = Option<(Arc<dyn CameraSource>, Arc<Mutex<PipLayout>>)>;

struct Shared {
    stop: AtomicBool,
    paused: AtomicBool,
    /// Top-left of the captured area. The capture thread reads it every frame.
    origin_x: AtomicI32,
    origin_y: AtomicI32,
}

pub struct MfRecorder {
    screen: Arc<dyn ScreenSource>,
    shared: Arc<Shared>,
    webcam: Webcam,
    worker: Option<JoinHandle<Result<RecordingResult, RecordError>>>,
}

impl MfRecorder {
    pub fn new(screen: Arc<dyn ScreenSource>) -> Self {
        Self {
            screen,
            shared: Arc::new(Shared {
                stop: AtomicBool::new(false),
                paused: AtomicBool::new(false),
                origin_x: AtomicI32::new(0),
                origin_y: AtomicI32::new(0),
            }),
            webcam: None,
            worker: None,
        }
    }
}

/// Adds the AAC output stream (fed with 48 kHz stereo 16-bit PCM) and returns its index.
fn add_audio_stream(writer: &IMFSinkWriter) -> Result<u32, RecordError> {
    let block = u32::from(CHANNELS) * 2;
    // SAFETY: media type construction on fresh COM objects.
    unsafe {
        let out = MFCreateMediaType().map_err(err)?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(err)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
            .map_err(err)?;
        out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
            .map_err(err)?;
        out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)
            .map_err(err)?;
        out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(CHANNELS))
            .map_err(err)?;
        // 16000 bytes/s = 128 kbit/s AAC (33% smaller audio files, clear speech/UI sounds).
        out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 16_000)
            .map_err(err)?;
        let stream = writer.AddStream(&out).map_err(err)?;
        let input = MFCreateMediaType().map_err(err)?;
        input
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(err)?;
        input
            .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
            .map_err(err)?;
        input
            .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
            .map_err(err)?;
        input
            .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)
            .map_err(err)?;
        input
            .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(CHANNELS))
            .map_err(err)?;
        input
            .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block)
            .map_err(err)?;
        input
            .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * block)
            .map_err(err)?;
        writer
            .SetInputMediaType(stream, &input, None)
            .map_err(err)?;
        Ok(stream)
    }
}

pub(crate) fn make_audio_sample(c: &AudioChunk) -> Result<IMFSample, RecordError> {
    let len = c
        .pcm
        .len()
        .checked_mul(2)
        .ok_or_else(|| err("audio buffer overflow"))?;
    let len_u32 = u32::try_from(len).map_err(|_| err("audio buffer exceeds 4 GiB"))?;
    if len_u32 == 0 {
        return Err(err("empty audio buffer"));
    }
    // SAFETY: the buffer is locked for the copy and sized exactly `len` bytes.
    unsafe {
        let buf = MFCreateMemoryBuffer(len_u32).map_err(err)?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        buf.Lock(&mut ptr, None, None).map_err(err)?;
        if ptr.is_null() {
            let _ = buf.Unlock();
            return Err(err("buffer lock returned null"));
        }
        let dst = std::slice::from_raw_parts_mut(ptr, len);
        for (d, s) in dst.chunks_exact_mut(2).zip(&c.pcm) {
            d.copy_from_slice(&s.to_le_bytes());
        }
        buf.Unlock().map_err(err)?;
        buf.SetCurrentLength(len_u32).map_err(err)?;
        let sample = MFCreateSample().map_err(err)?;
        sample.AddBuffer(&buf).map_err(err)?;
        sample.SetSampleTime(c.ts_100ns).map_err(err)?;
        sample.SetSampleDuration(c.dur_100ns).map_err(err)?;
        Ok(sample)
    }
}

/// Live audio sources for one recording, mixed onto the video clock.
struct Audio {
    sources: Vec<AudioCapture>,
    mixer: AudioMixer,
    stream: u32,
}

impl Audio {
    fn open(cfg: &RecordConfig) -> Result<Option<Vec<AudioCapture>>, RecordError> {
        let mut sources = Vec::new();
        if let Some(name) = &cfg.mic {
            sources.push(
                AudioCapture::open(AudioKind::Mic(Some(name.clone())))
                    .map_err(|e| err(format!("microphone: {e}")))?,
            );
        }
        if cfg.system_audio {
            sources.push(
                AudioCapture::open(AudioKind::System)
                    .map_err(|e| err(format!("system audio: {e}")))?,
            );
        }
        Ok((!sources.is_empty()).then_some(sources))
    }

    fn collect(&mut self) {
        for (i, s) in self.sources.iter().enumerate() {
            while let Ok(p) = s.rx.try_recv() {
                self.mixer.push(i, &p);
            }
        }
    }

    fn write(&self, writer: &IMFSinkWriter, chunks: Vec<AudioChunk>) -> Result<(), RecordError> {
        for c in chunks {
            let sample = make_audio_sample(&c)?;
            // SAFETY: the audio stream was added before BeginWriting.
            unsafe { writer.WriteSample(self.stream, &sample).map_err(err)? };
        }
        Ok(())
    }

    fn pump(&mut self, writer: &IMFSinkWriter, media_ms: u64) -> Result<(), RecordError> {
        self.collect();
        let mut chunks = Vec::new();
        while let Some(c) = self.mixer.take_due(media_ms) {
            chunks.push(c);
        }
        self.write(writer, chunks)
    }
}

/// `eAVEncH264VProfile_High`.
const H264_PROFILE_HIGH: u32 = 100;

/// Fallback average bitrate tuned for screen recordings: ~0.031 bits per pixel per frame
/// (H.265 uses 55% of that), clamped to 0.35..=32 Mbit/s (~1.9 Mbps at 1080p30 H.264). Primary
/// rate control uses `eAVEncCommonRateControlMode_Quality` so static desktop frames take almost
/// no bits while keeping text razor sharp.
fn bitrate_for(w: u32, h: u32, fps: u32, codec: Codec) -> u32 {
    let bits = u64::from(w) * u64::from(h) * u64::from(fps) / 32;
    let bits = if codec == Codec::H265 {
        bits * 11 / 20
    } else {
        bits
    };
    bits.clamp(350_000, 32_000_000) as u32
}

fn variant_u32(v: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: v },
            }),
        },
    }
}

/// Keyframe spacing tuned for fast timeline scrubbing without bloating static screen VBR files:
/// 1 second at 30 fps (30 frames) and 0.5 seconds at 60 fps (30 frames).
fn gop_for(fps: u32) -> u32 {
    fps.clamp(15, 30)
}

/// Quality-based VBR settings with a short scrub-friendly GOP and B-frames for sharp, compact
/// screen video.
fn encoder_params(fps: u32, codec: Codec) -> Option<IMFAttributes> {
    let quality = if codec == Codec::H265 { 74u32 } else { 76u32 };
    let gop = gop_for(fps);
    // SAFETY: creates and populates a fresh MF attribute store with u32 codec settings.
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 4).ok()?;
        let attrs = attrs?;
        let _ = attrs.SetUINT32(
            &CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_Quality.0 as u32,
        );
        let _ = attrs.SetUINT32(&CODECAPI_AVEncCommonQuality, quality);
        let _ = attrs.SetUINT32(&CODECAPI_AVEncMPVGOPSize, gop);
        let _ = attrs.SetUINT32(&CODECAPI_AVEncMPVDefaultBPictureCount, 2);
        Some(attrs)
    }
}

/// Best-effort `ICodecAPI` tuning on the live encoder MFT behind `writer`.
fn tune_writer_codec(writer: &IMFSinkWriter, stream: u32, fps: u32, codec: Codec) {
    let quality = if codec == Codec::H265 { 74u32 } else { 76u32 };
    let gop = gop_for(fps);
    // SAFETY: queries optional ICodecAPI service on the configured video stream.
    unsafe {
        let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        if writer
            .GetServiceForStream(stream, &GUID::zeroed(), &ICodecAPI::IID, &mut ptr)
            .is_err()
            || ptr.is_null()
        {
            return;
        }
        let api = ICodecAPI::from_raw(ptr);
        let mode = variant_u32(eAVEncCommonRateControlMode_Quality.0 as u32);
        let q = variant_u32(quality);
        let g = variant_u32(gop);
        let b = variant_u32(2);
        let _ = api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &mode);
        let _ = api.SetValue(&CODECAPI_AVEncCommonQuality, &q);
        let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &g);
        let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &b);
    }
}

/// Smallest H.264 level (`eAVEncH264VLevel*`, level × 10) that covers the frame size and the
/// macroblock rate: 4.0 for 1080p30 up to 5.2 for 4K60.
fn h264_level(w: u32, h: u32, fps: u32) -> u32 {
    let mbs = u64::from(w.div_ceil(16)) * u64::from(h.div_ceil(16));
    let rate = mbs * u64::from(fps);
    // (level, max frame macroblocks, max macroblocks per second)
    const LEVELS: [(u32, u64, u64); 6] = [
        (40, 8_192, 245_760),
        (42, 8_704, 522_240),
        (50, 22_080, 589_824),
        (51, 36_864, 983_040),
        (52, 36_864, 2_073_600),
        (62, 139_264, 16_711_680),
    ];
    LEVELS
        .iter()
        .find(|(_, frame, per_s)| mbs <= *frame && rate <= *per_s)
        .map_or(62, |l| l.0)
}

/// Try a hardware encoder first (NVENC/QSV/AMF) at every resolution for lower CPU usage and
/// smaller/faster output; fall back cleanly to software if hardware init fails.
pub(crate) fn open_writer(
    cfg: &RecordConfig,
    w: u32,
    h: u32,
    audio: bool,
) -> Result<(IMFSinkWriter, Option<u32>), RecordError> {
    if let Ok(v) = make_writer(cfg, w, h, audio, true) {
        return Ok(v);
    }
    // A failed hardware attempt can hold the output file for a moment: retry a few times.
    let mut last = err("no attempt");
    for _ in 0..10 {
        match make_writer(cfg, w, h, audio, false) {
            Ok(v) => return Ok(v),
            Err(e) if e.to_string().contains("0x80070020") => {
                last = e;
                std::thread::sleep(Duration::from_millis(150));
            }
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

fn make_writer(
    cfg: &RecordConfig,
    w: u32,
    h: u32,
    audio: bool,
    hardware: bool,
) -> Result<(IMFSinkWriter, Option<u32>), RecordError> {
    // SAFETY: straightforward MF calls; every COM object is reference-counted by the wrappers.
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 2).map_err(err)?;
        let attrs = attrs.ok_or_else(|| err("no attributes"))?;
        attrs
            .SetUINT32(
                &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
                u32::from(hardware),
            )
            .map_err(err)?;
        let path = wide(&cfg.output);
        let writer = MFCreateSinkWriterFromURL(PCWSTR(path.as_ptr()), None, &attrs).map_err(err)?;

        let out = MFCreateMediaType().map_err(err)?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(err)?;
        let codec = match cfg.codec {
            Codec::H264 => MFVideoFormat_H264,
            Codec::H265 => MFVideoFormat_HEVC,
        };
        out.SetGUID(&MF_MT_SUBTYPE, &codec).map_err(err)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_for(w, h, cfg.fps, cfg.codec))
            .map_err(err)?;
        if cfg.codec == Codec::H264 {
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, H264_PROFILE_HIGH)
                .map_err(err)?;
            out.SetUINT32(&MF_MT_MPEG2_LEVEL, h264_level(w, h, cfg.fps))
                .map_err(err)?;
        }
        out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(err)?;
        set_size(&out, &MF_MT_FRAME_SIZE, w, h).map_err(err)?;
        set_size(&out, &MF_MT_FRAME_RATE, cfg.fps, 1).map_err(err)?;
        set_size(&out, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1).map_err(err)?;
        let stream = writer.AddStream(&out).map_err(err)?;

        let input = MFCreateMediaType().map_err(err)?;
        input
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(err)?;
        input
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(err)?;
        input
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(err)?;
        set_size(&input, &MF_MT_FRAME_SIZE, w, h).map_err(err)?;
        set_size(&input, &MF_MT_FRAME_RATE, cfg.fps, 1).map_err(err)?;
        set_size(&input, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1).map_err(err)?;
        let stride = w
            .checked_mul(4)
            .ok_or_else(|| err("video stride overflow"))?;
        // Positive default stride = top-down rows, the Raster layout.
        input
            .SetUINT32(&MF_MT_DEFAULT_STRIDE, stride)
            .map_err(err)?;
        let enc_attrs = encoder_params(cfg.fps, cfg.codec);
        if writer
            .SetInputMediaType(stream, &input, enc_attrs.as_ref())
            .is_err()
        {
            writer
                .SetInputMediaType(stream, &input, None)
                .map_err(err)?;
        }
        tune_writer_codec(&writer, stream, cfg.fps, cfg.codec);
        let audio_stream = if audio {
            Some(add_audio_stream(&writer)?)
        } else {
            None
        };
        writer.BeginWriting().map_err(err)?;
        Ok((writer, audio_stream))
    }
}

/// Bilinear-scale an RGBA frame into BGRA bytes of `dw`×`dh` (alpha forced opaque). Rows are
/// split across threads so a 4K output stays within a frame interval.
fn scale_to_bgra(frame: &Raster, dst: &mut [u8], dw: usize, dh: usize) {
    let (sw, sh) = (frame.width() as usize, frame.height() as usize);
    let src = frame.data();
    if sw == 0
        || sh == 0
        || dw == 0
        || dh == 0
        || dst.len() < dw * dh * 4
        || src.len() < sw * sh * 4
    {
        return;
    }
    // Per output column: left/right source columns and the right weight (0..=256).
    let axis = |dn: usize, sn: usize| -> Vec<(usize, usize, u32)> {
        (0..dn)
            .map(|i| {
                let f =
                    ((i as f64 + 0.5) * sn as f64 / dn as f64 - 0.5).clamp(0.0, (sn - 1) as f64);
                let a = f.floor() as usize;
                let b = (a + 1).min(sn - 1);
                (a, b, ((f - a as f64) * 256.0) as u32)
            })
            .collect()
    };
    let (xs, ys) = (axis(dw, sw), axis(dh, sh));
    let scale_band = |rows: &mut [u8], y_start: usize| {
        for (ri, row) in rows.chunks_exact_mut(dw * 4).enumerate() {
            let (y0, y1, wy) = ys[y_start + ri];
            let (r0, r1) = (&src[y0 * sw * 4..], &src[y1 * sw * 4..]);
            for (px, &(x0, x1, wx)) in row.chunks_exact_mut(4).zip(xs.iter()) {
                let mix = |c: usize| {
                    let top =
                        u32::from(r0[x0 * 4 + c]) * (256 - wx) + u32::from(r0[x1 * 4 + c]) * wx;
                    let bot =
                        u32::from(r1[x0 * 4 + c]) * (256 - wx) + u32::from(r1[x1 * 4 + c]) * wx;
                    ((top * (256 - wy) + bot * wy) >> 16) as u8
                };
                px.copy_from_slice(&[mix(2), mix(1), mix(0), 255]);
            }
        }
    };
    if dw.saturating_mul(dh) < 2_000_000 {
        scale_band(&mut dst[..dw * dh * 4], 0);
        return;
    }
    let band = dh.div_ceil(4).max(1);
    std::thread::scope(|scope| {
        for (bi, rows) in dst[..dw * dh * 4].chunks_mut(band * dw * 4).enumerate() {
            scope.spawn(move || scale_band(rows, bi * band));
        }
    });
}

fn make_sample(frame: &Raster, ts_100ns: i64, dur_100ns: i64) -> Result<IMFSample, RecordError> {
    make_sample_sized(frame, frame.width(), frame.height(), ts_100ns, dur_100ns)
}

/// Sample of `w`×`h` BGRA pixels; the frame is scaled when its size differs.
pub(crate) fn make_sample_sized(
    frame: &Raster,
    w: u32,
    h: u32,
    ts_100ns: i64,
    dur_100ns: i64,
) -> Result<IMFSample, RecordError> {
    let scaled = frame.width() != w || frame.height() != h;
    let (w, h) = (w as usize, h as usize);
    let len = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| err("video frame size overflow"))?;
    let len_u32 = u32::try_from(len).map_err(|_| err("video frame exceeds 4 GiB"))?;
    if len_u32 == 0 {
        return Err(err("empty video frame"));
    }
    // SAFETY: the memory buffer is locked for the duration of the copy and sized exactly `len`.
    unsafe {
        let buf = MFCreateMemoryBuffer(len_u32).map_err(err)?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        buf.Lock(&mut ptr, None, None).map_err(err)?;
        if ptr.is_null() {
            let _ = buf.Unlock();
            return Err(err("buffer lock returned null"));
        }
        let dst = std::slice::from_raw_parts_mut(ptr, len);
        if scaled {
            scale_to_bgra(frame, dst, w, h);
        } else {
            for (dp, sp) in dst.chunks_exact_mut(4).zip(frame.data().chunks_exact(4)) {
                dp.copy_from_slice(&[sp[2], sp[1], sp[0], 255]);
            }
        }
        buf.Unlock().map_err(err)?;
        buf.SetCurrentLength(len_u32).map_err(err)?;
        let sample = MFCreateSample().map_err(err)?;
        sample.AddBuffer(&buf).map_err(err)?;
        sample.SetSampleTime(ts_100ns).map_err(err)?;
        sample.SetSampleDuration(dur_100ns).map_err(err)?;
        Ok(sample)
    }
}

fn run_capture(
    screen: Arc<dyn ScreenSource>,
    cfg: RecordConfig,
    shared: Arc<Shared>,
    webcam: Webcam,
    ready: std::sync::mpsc::Sender<Result<(), RecordError>>,
) -> Result<RecordingResult, RecordError> {
    let setup = (|| {
        init_mf()?;
        let (w, h) = cfg.encode_size();
        let sources = Audio::open(&cfg)?;
        let (writer, stream) = open_writer(&cfg, w, h, sources.is_some())?;
        let audio = match (sources, stream) {
            (Some(sources), Some(stream)) => Some(Audio {
                mixer: AudioMixer::new(sources.len()),
                sources,
                stream,
            }),
            _ => None,
        };
        Ok::<_, RecordError>((writer, w, h, audio))
    })();
    let (writer, w, h, mut audio) = match setup {
        Ok(v) => {
            let _ = ready.send(Ok(()));
            v
        }
        Err(e) => {
            let _ = ready.send(Err(RecordError::Platform(e.to_string())));
            return Err(e);
        }
    };
    let _timer = FineTimer::start();
    let frame_dt = Duration::from_secs_f64(1.0 / f64::from(cfg.fps));
    let dur_100ns = (10_000_000.0 / f64::from(cfg.fps)) as i64;
    let start = Instant::now();
    let mut paused_total = Duration::ZERO;
    let mut paused_since: Option<Instant> = None;
    let mut next = start;
    let mut frames = 0u64;
    // Stage two of the pipeline: pixel conversion (and scaling) plus the encoder hand-off.
    let (tx, rx) = std::sync::mpsc::sync_channel::<(Raster, i64)>(2);
    let video = {
        let shared = SharedWriter(writer.clone());
        std::thread::spawn(move || -> Result<(), RecordError> {
            let writer = shared;
            for (frame, ts) in rx {
                let sample = make_sample_sized(&frame, w, h, ts, dur_100ns)?;
                // SAFETY: stream 0 exists; the sink writer accepts samples from any thread.
                unsafe { writer.0.WriteSample(0, &sample).map_err(err)? };
            }
            Ok(())
        })
    };
    let (sw, sh) = cfg.source_size();
    let mut region = Rect::new(
        shared.origin_x.load(Ordering::Relaxed),
        shared.origin_y.load(Ordering::Relaxed),
        sw,
        sh,
    );
    let mut ripples: Vec<(Point, u64)> = Vec::new();
    let mut was_down = false;
    let mut sampler = cfg
        .event_log
        .then(|| screenit_record::events::EventSampler::new(region));
    if let Some(a) = &mut audio {
        a.collect();
        a.mixer.discard(); // packets captured while the encoder was being set up
    }

    while !shared.stop.load(Ordering::SeqCst) {
        let now = Instant::now();
        if shared.paused.load(Ordering::SeqCst) {
            paused_since.get_or_insert(now);
            if let Some(a) = &mut audio {
                a.collect();
                a.mixer.discard();
            }
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        if let Some(p) = paused_since.take() {
            paused_total += now - p;
            next = now;
        }
        if let Some(a) = &mut audio {
            let media_ms = now
                .saturating_duration_since(start)
                .saturating_sub(paused_total)
                .as_millis() as u64;
            if let Err(e) = a.pump(&writer, media_ms) {
                drop(tx);
                let _ = video.join();
                return Err(e);
            }
        }
        if now < next {
            std::thread::sleep((next - now).min(Duration::from_millis(5)));
            continue;
        }
        next += frame_dt;
        if next < now {
            next = now + frame_dt; // fell behind: do not burst
        }
        // A drag of the on-screen frame moves the area; the size stays fixed.
        region.x = shared.origin_x.load(Ordering::Relaxed);
        region.y = shared.origin_y.load(Ordering::Relaxed);
        // Follow a window as it moves (size stays fixed so the encoder keeps its geometry).
        if let Some(id) = cfg.window {
            if let Ok(wins) = screen.windows() {
                if let Some(win) = wins.iter().find(|x| x.id == id) {
                    region = Rect::new(win.rect.x, win.rect.y, sw, sh);
                }
            }
        }
        let Ok(mut frame) = screen.grab_stream(region) else {
            continue;
        };
        if frame.width() != sw || frame.height() != sh {
            continue; // region partly off-screen this tick
        }
        let t_ms = now
            .saturating_duration_since(start)
            .saturating_sub(paused_total)
            .as_millis() as u64;
        let cursor = screen.cursor();
        if let Some(sm) = &mut sampler {
            let sample = screenit_record::events::InputSample {
                pos: cursor.map(|c| c.pos),
                buttons: crate::input::button_mask(),
                keys: crate::input::keys_down(),
            };
            sm.feed(t_ms, &sample, &|p| screen.object_at(p).map(|w| w.rect));
        }
        if cfg.click_ripples {
            let down = crate::input::left_button_down();
            if down && !was_down {
                if let Some(c) = cursor {
                    ripples.push((c.pos, t_ms));
                }
            }
            was_down = down;
            ripples.retain(|(_, at)| t_ms.saturating_sub(*at) < 600);
        }
        if cfg.cursor_highlight || cfg.click_ripples {
            if let Some(c) = cursor {
                let local = Point::new(c.pos.x - region.x, c.pos.y - region.y);
                draw_cursor_effects(
                    &mut frame,
                    local,
                    cfg.cursor_highlight,
                    &ripples
                        .iter()
                        .map(|(p, at)| (Point::new(p.x - region.x, p.y - region.y), *at))
                        .collect::<Vec<_>>(),
                    t_ms,
                );
            }
        }
        if let Some((cam, layout)) = &webcam {
            if let (Some(cf), Ok(l)) = (cam.frame(), layout.lock()) {
                frame = composite_webcam(&frame, &cf, &l);
            }
        }
        let ts = (t_ms as i64) * 10_000;
        // Converting/scaling and encoding overlap with grabbing the next frame.
        if tx.send((frame, ts)).is_err() {
            break; // the video thread stopped on an error; reported when it is joined
        }
        frames += 1;
    }
    drop(tx);
    video.join().map_err(|_| err("video thread panicked"))??;
    if let Some(p) = paused_since.take() {
        paused_total += Instant::now().saturating_duration_since(p);
    }
    let elapsed = start.elapsed().saturating_sub(paused_total);
    let has_audio = audio.is_some();
    if let Some(mut a) = audio {
        a.collect();
        let tail = a.mixer.flush(elapsed.as_millis() as u64);
        a.write(&writer, tail)?;
    }
    if frames == 0 {
        drop(writer);
        let _ = std::fs::remove_file(&cfg.output);
        return Err(err("no video frames were captured"));
    }
    // SAFETY: finalise writes the moov atom; required for a playable MP4.
    unsafe { writer.Finalize().map_err(err)? };
    if let Some(sm) = sampler {
        // The sidecar is a bonus: a failed write must not lose the recording.
        let _ = sm.finish(elapsed.as_millis() as u64).save(&cfg.output);
    }
    Ok(RecordingResult {
        path: cfg.output.clone(),
        duration_ms: elapsed.as_millis() as u64,
        frames,
        width: w,
        height: h,
        has_audio,
    })
}

impl Recorder for MfRecorder {
    fn start(&mut self, cfg: &RecordConfig) -> Result<(), RecordError> {
        cfg.validate()?;
        if self.worker.is_some() {
            return Err(err("already recording"));
        }
        if let Some(dir) = cfg.output.parent() {
            std::fs::create_dir_all(dir).map_err(err)?;
        }
        self.shared.stop.store(false, Ordering::SeqCst);
        self.shared.paused.store(false, Ordering::SeqCst);
        self.shared.origin_x.store(cfg.region.x, Ordering::SeqCst);
        self.shared.origin_y.store(cfg.region.y, Ordering::SeqCst);
        let webcam = self.webcam.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let (screen, cfg, shared) = (self.screen.clone(), cfg.clone(), self.shared.clone());
        self.worker = Some(std::thread::spawn(move || {
            run_capture(screen, cfg, shared, webcam, tx)
        }));
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                self.shared.stop.store(true, Ordering::SeqCst);
                if let Some(w) = self.worker.take() {
                    let _ = w.join();
                }
                Err(e)
            }
            Err(_) => {
                self.shared.stop.store(true, Ordering::SeqCst);
                self.worker.take();
                Err(err("recorder did not start"))
            }
        }
    }

    fn attach_webcam(
        &mut self,
        cam: Arc<dyn CameraSource>,
        layout: PipLayout,
    ) -> Result<(), RecordError> {
        self.webcam = Some((cam, Arc::new(Mutex::new(layout))));
        Ok(())
    }

    fn set_pip_layout(&mut self, layout: PipLayout) -> Result<(), RecordError> {
        let (_, l) = self
            .webcam
            .as_ref()
            .ok_or_else(|| err("no webcam attached"))?;
        *l.lock().map_err(|_| err("layout lock poisoned"))? = layout;
        Ok(())
    }

    fn move_region(&mut self, x: i32, y: i32) -> Result<(), RecordError> {
        self.shared.origin_x.store(x, Ordering::SeqCst);
        self.shared.origin_y.store(y, Ordering::SeqCst);
        Ok(())
    }

    fn pause(&mut self) -> Result<(), RecordError> {
        self.shared.paused.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn resume(&mut self) -> Result<(), RecordError> {
        self.shared.paused.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn stop(&mut self) -> Result<RecordingResult, RecordError> {
        self.shared.stop.store(true, Ordering::SeqCst);
        let worker = self.worker.take().ok_or_else(|| err("not recording"))?;
        worker.join().map_err(|_| err("recorder thread panicked"))?
    }
}

impl Drop for MfRecorder {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

// ------------------------------------------------------------------ reader

const FRAME_CACHE_BUDGET: usize = 96 * 1024 * 1024;
/// Minimum timestamp spacing between opportunistic GOP preview snapshots (15 fps).
const SNAPSHOT_GAP_HNS: i64 = 660_000;
const FLAG_ERROR: u32 = 0x0000_0001;
const FLAG_EOS: u32 = 0x0000_0002;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PixelFmt {
    Nv12,
    Rgb32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct YuvSpec {
    bt709: bool,
    full_range: bool,
}

struct CachedFrame {
    ts: i64,
    /// `u32::MAX` denotes a full native-resolution decode.
    max_w: u32,
    bytes: usize,
    frame: Raster,
}

struct Cached {
    path: std::path::PathBuf,
    reader: IMFSourceReader,
    fmt: PixelFmt,
    /// Timestamp (100 ns) of the last sample read. The reader sits just after that sample.
    at: Option<i64>,
    last: Option<Raster>,
    /// Ring buffer of preview frames across recently decoded GOPs so dragging backward and
    /// oscillating on the timeline hits RAM instead of re-decoding from a keyframe.
    frames: VecDeque<CachedFrame>,
    cached_bytes: usize,
}
// SAFETY: the wrapped COM object is only touched while holding the reader's mutexes.
unsafe impl Send for Cached {}

impl Cached {
    fn new(path: std::path::PathBuf, reader: IMFSourceReader, fmt: PixelFmt) -> Self {
        Self {
            path,
            reader,
            fmt,
            at: None,
            last: None,
            frames: VecDeque::new(),
            cached_bytes: 0,
        }
    }

    fn find_near(&self, target: i64, req_w: u32, tol_hns: u64) -> Option<Raster> {
        let mut best_exact: Option<(u64, &Raster)> = None;
        let mut best_larger: Option<(u64, &Raster)> = None;
        for f in &self.frames {
            let dist = f.ts.abs_diff(target);
            if dist > tol_hns {
                continue;
            }
            let exact = f.max_w == req_w || (f.max_w == u32::MAX && f.frame.width() <= req_w);
            if exact {
                if best_exact.is_none_or(|(bd, _)| dist < bd) {
                    best_exact = Some((dist, &f.frame));
                }
            } else if req_w < u32::MAX
                && f.frame.width() >= req_w
                && f.frame.width() <= 1280
                && best_larger.is_none_or(|(bd, _)| dist < bd)
            {
                best_larger = Some((dist, &f.frame));
            }
        }
        best_exact.or(best_larger).map(|(_, r)| r.clone())
    }

    fn store(&mut self, ts: i64, max_w: u32, frame: Raster) {
        let bytes = frame.data().len();
        if bytes == 0 || bytes > FRAME_CACHE_BUDGET {
            return;
        }
        if let Some(pos) = self
            .frames
            .iter()
            .position(|f| f.ts.abs_diff(ts) < 100_000 && f.max_w == max_w)
            && let Some(old) = self.frames.remove(pos)
        {
            self.cached_bytes = self.cached_bytes.saturating_sub(old.bytes);
        }
        while self.cached_bytes.saturating_add(bytes) > FRAME_CACHE_BUDGET {
            let Some(old) = self.frames.pop_front() else {
                break;
            };
            self.cached_bytes = self.cached_bytes.saturating_sub(old.bytes);
        }
        self.cached_bytes = self.cached_bytes.saturating_add(bytes);
        self.frames.push_back(CachedFrame {
            ts,
            max_w,
            bytes,
            frame,
        });
    }
}

#[derive(Default)]
pub struct MfVideoReader {
    lock: Mutex<()>,
    cache: Mutex<Option<Cached>>,
}

impl MfVideoReader {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Prefer native NV12 output (zero MF Video Processor color-conversion MFT on skipped frames)
/// for scrubbing and filmstrip decoding; fall back cleanly to RGB32 if NV12 is refused.
fn open_reader_fast(path: &Path) -> Result<(IMFSourceReader, PixelFmt), RecordError> {
    init_mf()?;
    if let Ok(r) = open_reader_nv12(path, true).or_else(|_| open_reader_nv12(path, false)) {
        return Ok((r, PixelFmt::Nv12));
    }
    open_reader(path).map(|r| (r, PixelFmt::Rgb32))
}

fn open_reader_nv12(path: &Path, hardware: bool) -> Result<IMFSourceReader, RecordError> {
    // SAFETY: attributes and reader are COM objects owned by the wrappers.
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 2).map_err(err)?;
        let attrs = attrs.ok_or_else(|| err("no attributes"))?;
        let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 0);
        let _ = attrs.SetUINT32(
            &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
            u32::from(hardware),
        );
        let p = wide(path);
        let reader = MFCreateSourceReaderFromURL(PCWSTR(p.as_ptr()), &attrs).map_err(err)?;
        let want = MFCreateMediaType().map_err(err)?;
        want.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(err)?;
        want.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(err)?;
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        reader
            .SetCurrentMediaType(stream, None, &want)
            .map_err(err)?;
        let actual = reader.GetCurrentMediaType(stream).map_err(err)?;
        let sub = actual.GetGUID(&MF_MT_SUBTYPE).map_err(err)?;
        if sub != MFVideoFormat_NV12 {
            return Err(err("decoder did not negotiate NV12"));
        }
        Ok(reader)
    }
}

pub(crate) fn open_reader(path: &Path) -> Result<IMFSourceReader, RecordError> {
    init_mf()?;
    open_reader_inner(path, true).or_else(|_| open_reader_inner(path, false))
}

fn open_reader_inner(path: &Path, hardware: bool) -> Result<IMFSourceReader, RecordError> {
    // SAFETY: attributes and reader are COM objects owned by the wrappers.
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 2).map_err(err)?;
        let attrs = attrs.ok_or_else(|| err("no attributes"))?;
        attrs
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
            .map_err(err)?;
        let _ = attrs.SetUINT32(
            &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
            u32::from(hardware),
        );
        let p = wide(path);
        let reader = MFCreateSourceReaderFromURL(PCWSTR(p.as_ptr()), &attrs).map_err(err)?;
        let want = MFCreateMediaType().map_err(err)?;
        want.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(err)?;
        want.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(err)?;
        reader
            .SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &want)
            .map_err(err)?;
        Ok(reader)
    }
}

pub(crate) fn frame_size(reader: &IMFSourceReader) -> Result<(u32, u32, i32), RecordError> {
    frame_size_fmt(reader, PixelFmt::Rgb32)
}

fn frame_size_fmt(reader: &IMFSourceReader, fmt: PixelFmt) -> Result<(u32, u32, i32), RecordError> {
    // SAFETY: attribute reads on a valid media type.
    unsafe {
        let mt = reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            .map_err(err)?;
        let packed = mt.GetUINT64(&MF_MT_FRAME_SIZE).map_err(err)?;
        let (w, h) = ((packed >> 32) as u32, packed as u32);
        let default_stride = match fmt {
            PixelFmt::Nv12 => w as i32,
            PixelFmt::Rgb32 => w.saturating_mul(4) as i32,
        };
        let stride = mt
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|s| s as i32)
            .unwrap_or(default_stride);
        Ok((w, h, stride))
    }
}

fn yuv_spec(reader: &IMFSourceReader, height: u32) -> YuvSpec {
    // SAFETY: optional attribute reads on a valid media type.
    unsafe {
        let Ok(mt) = reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
        else {
            return YuvSpec {
                bt709: height >= 720,
                full_range: false,
            };
        };
        let bt709 = match mt.GetUINT32(&MF_MT_YUV_MATRIX).ok() {
            Some(m) if m == MFVideoTransferMatrix_BT709.0 as u32 => true,
            Some(m) if m == MFVideoTransferMatrix_BT601.0 as u32 => false,
            _ => height >= 720,
        };
        let full_range = match mt.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).ok() {
            Some(r) if r == MFNominalRange_0_255.0 as u32 => true,
            Some(r) if r == MFNominalRange_16_235.0 as u32 => false,
            _ => false,
        };
        YuvSpec { bt709, full_range }
    }
}

impl VideoReader for MfVideoReader {
    fn probe(&self, path: &Path) -> Result<VideoInfo, RecordError> {
        let _g = self.lock.lock().map_err(|_| err("reader lock poisoned"))?;
        let (reader, fmt) = open_reader_fast(path)?;
        let (width, height, _) = frame_size_fmt(&reader, fmt)?;
        // SAFETY: PROPVARIANT read of a VT_UI8 duration (100 ns units) and a media type query.
        let (duration_100ns, has_audio) = unsafe {
            let v = reader
                .GetPresentationAttribute(0xFFFF_FFFF_u32, &MF_PD_DURATION)
                .map_err(err)?;
            let audio = reader
                .GetNativeMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, 0)
                .is_ok();
            (u64::try_from(&v).unwrap_or(0), audio)
        };
        Ok(VideoInfo {
            duration_ms: duration_100ns / 10_000,
            width,
            height,
            has_audio,
        })
    }

    fn audio_pcm(&self, path: &Path) -> Result<Vec<i16>, RecordError> {
        crate::playback::decode_all(path)
    }

    fn frame_at(&self, path: &Path, ms: u64) -> Result<Raster, RecordError> {
        self.decode_at(path, ms, None, false)
    }

    fn frame_at_scaled(&self, path: &Path, ms: u64, max_w: u32) -> Result<Raster, RecordError> {
        let cap = (max_w >= 16).then_some(max_w);
        self.decode_at(path, ms, cap, false)
    }

    fn frame_at_scrub(&self, path: &Path, ms: u64, max_w: u32) -> Result<Raster, RecordError> {
        let cap = (max_w >= 16).then_some(max_w);
        self.decode_at(path, ms, cap, true)
    }

    fn filmstrip(
        &self,
        path: &Path,
        count: usize,
        max_w: u32,
    ) -> Result<Vec<(usize, Raster)>, RecordError> {
        use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
        let count = count.clamp(1, 24);
        let (reader, fmt) = open_reader_fast(path)?;
        let (nw, nh, _) = frame_size_fmt(&reader, fmt)?;
        // SAFETY: reads presentation duration in 100-ns units.
        let dur_hns = unsafe {
            reader
                .GetPresentationAttribute(0xFFFF_FFFF_u32, &MF_PD_DURATION)
                .ok()
                .and_then(|v| u64::try_from(&v).ok())
                .unwrap_or(0)
        } as i64;
        let dur_ms = (dur_hns.max(0) / 10_000) as u64;
        let cap = (max_w >= 16).then_some(max_w);
        let fast_keyframes = dur_ms > 5_000;
        let mut out = Vec::with_capacity(count);
        let mut last_img: Option<Raster> = None;
        for i in 0..count {
            let ms = dur_ms.saturating_mul(i as u64) / (count as u64);
            let target = (ms.min(i64::MAX as u64 / 10_000) as i64).saturating_mul(10_000);
            // SAFETY: seeks and reads samples from the dedicated filmstrip reader.
            let decoded = unsafe {
                if fast_keyframes && i > 0 {
                    let _ = reader.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(target));
                }
                let mut picked: Option<IMFSample> = None;
                for _ in 0..8_000 {
                    let (mut flags, mut ts) = (0u32, 0i64);
                    let mut sample: Option<IMFSample> = None;
                    if reader
                        .ReadSample(
                            MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                            0,
                            None,
                            Some(&mut flags),
                            Some(&mut ts),
                            Some(&mut sample),
                        )
                        .is_err()
                    {
                        break;
                    }
                    if flags & (FLAG_ERROR | FLAG_EOS) != 0 {
                        break;
                    }
                    if let Some(s) = sample {
                        picked = Some(s);
                        // For clips > 5s, accept the first decoded frame after each direct seek
                        // so 16 thumbnails decode ~16 frames instead of the entire video.
                        if fast_keyframes || ts >= target {
                            break;
                        }
                    }
                }
                picked
            };
            if let Some(sample) = decoded
                && let Ok(r) = extract_sample_scaled(&reader, fmt, &sample, nw, nh, cap)
            {
                last_img = Some(r.clone());
                out.push((i, r));
                continue;
            }
            if let Some(prev) = &last_img {
                out.push((i, prev.clone()));
            }
        }
        if out.is_empty() {
            return Err(err("no filmstrip frames decoded"));
        }
        Ok(out)
    }
}

struct ReadOutcome {
    frame: Raster,
    delivered_ts: i64,
    snapshots: Vec<(i64, Raster)>,
}

fn read_until_target(
    reader: &IMFSourceReader,
    fmt: PixelFmt,
    nw: u32,
    nh: u32,
    target: i64,
    max_w: Option<u32>,
    warm_cache: bool,
) -> Result<(Option<ReadOutcome>, bool), RecordError> {
    let mut last: Option<IMFSample> = None;
    let mut last_ts = target;
    let mut hit_eof = false;
    let mut snapshots = Vec::new();
    let mut last_snap_ts: Option<i64> = None;
    for _ in 0..8_000 {
        let (mut flags, mut ts) = (0u32, 0i64);
        let mut sample: Option<IMFSample> = None;
        // SAFETY: reads next decoded sample from the reader locked by caller.
        unsafe {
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
        }
        if flags & FLAG_ERROR != 0 {
            return Err(err("video stream error"));
        }
        if flags & FLAG_EOS != 0 {
            hit_eof = true;
            break;
        }
        let Some(s) = sample else { continue };
        last_ts = ts;
        if ts >= target {
            let frame = extract_sample_scaled(reader, fmt, &s, nw, nh, max_w)?;
            return Ok((
                Some(ReadOutcome {
                    frame,
                    delivered_ts: ts,
                    snapshots,
                }),
                hit_eof,
            ));
        }
        // Snapshot sparse preview frames across the GOP while advancing so dragging back
        // hits RAM immediately without decoding from the keyframe again.
        if warm_cache
            && last_snap_ts.is_none_or(|prev| ts.saturating_sub(prev) >= SNAPSHOT_GAP_HNS)
            && let Ok(snap) = extract_sample_scaled(reader, fmt, &s, nw, nh, max_w)
        {
            snapshots.push((ts, snap));
            last_snap_ts = Some(ts);
        }
        last = Some(s);
    }
    let Some(sample) = last else {
        return Ok((None, hit_eof));
    };
    let frame = extract_sample_scaled(reader, fmt, &sample, nw, nh, max_w)?;
    Ok((
        Some(ReadOutcome {
            frame,
            delivered_ts: last_ts,
            snapshots,
        }),
        hit_eof,
    ))
}

impl MfVideoReader {
    fn decode_at(
        &self,
        path: &Path,
        ms: u64,
        max_w: Option<u32>,
        fast_scrub: bool,
    ) -> Result<Raster, RecordError> {
        use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
        let _g = self.lock.lock().map_err(|_| err("reader lock poisoned"))?;
        let target = (ms.min(i64::MAX as u64 / 10_000) as i64).saturating_mul(10_000);
        let req_w = max_w.unwrap_or(u32::MAX);
        let tol_hns = if fast_scrub { 380_000 } else { 200_000 };
        let (reader, fmt, forward) = {
            let mut cache = self.cache.lock().map_err(|_| err("cache lock poisoned"))?;
            if cache.as_ref().is_none_or(|c| c.path != path) {
                let (r, f) = open_reader_fast(path)?;
                *cache = Some(Cached::new(path.to_path_buf(), r, f));
            }
            let c = cache.as_ref().ok_or_else(|| err("no reader"))?;
            if let Some(hit) = c.find_near(target, req_w, tol_hns) {
                return Ok(hit);
            }
            let short_fwd =
                c.at.is_some_and(|at| target > at && target.abs_diff(at) <= 15_000_000);
            (c.reader.clone(), c.fmt, short_fwd)
        };
        let (nw, nh, _) = frame_size_fmt(&reader, fmt)?;
        if !forward {
            let pos = PROPVARIANT::from(target);
            // SAFETY: seeks reader to the nearest preceding keyframe for `target`.
            unsafe {
                reader
                    .SetCurrentPosition(&GUID::zeroed(), &pos)
                    .map_err(err)?;
            }
        }
        let warm_cache = max_w.is_some() && fmt == PixelFmt::Nv12;
        let (outcome, hit_eof) =
            read_until_target(&reader, fmt, nw, nh, target, max_w, warm_cache)?;
        let Some(out) = outcome else {
            if hit_eof
                && let Ok(mut cache) = self.cache.lock()
                && let Some(c) = cache.as_mut()
                && c.path == path
            {
                c.at = None;
            }
            return self.held_frame(path);
        };
        if let Ok(mut cache) = self.cache.lock()
            && let Some(c) = cache.as_mut()
            && c.path == path
        {
            c.at = Some(out.delivered_ts);
            c.last = Some(out.frame.clone());
            for (sts, snap) in out.snapshots {
                c.store(sts, req_w, snap);
            }
            c.store(out.delivered_ts, req_w, out.frame.clone());
        }
        Ok(out.frame)
    }

    fn held_frame(&self, path: &Path) -> Result<Raster, RecordError> {
        self.cache
            .lock()
            .map_err(|_| err("cache lock poisoned"))?
            .as_ref()
            .filter(|c| c.path == path)
            .and_then(|c| c.last.clone())
            .ok_or_else(|| err("no frame at that position"))
    }
}

/// Extract a decoded RGB32 MF sample directly into a full-resolution RGBA `Raster`.
pub(crate) fn decode_sample_to_raster(
    reader: &IMFSourceReader,
    sample: &IMFSample,
    nw: u32,
    nh: u32,
) -> Result<Raster, RecordError> {
    extract_sample_scaled(reader, PixelFmt::Rgb32, sample, nw, nh, None)
}

struct FrameGeom {
    cw: u32,
    ch: u32,
    stride: i32,
    ox: u32,
    oy: u32,
    w: u32,
    h: u32,
    spec: YuvSpec,
}

fn sample_geom(
    reader: &IMFSourceReader,
    fmt: PixelFmt,
    nw: u32,
    nh: u32,
) -> Result<FrameGeom, RecordError> {
    let (cw, ch, stride) = frame_size_fmt(reader, fmt)?;
    let (ox, oy, w, h) = display_area(reader)
        .map(|(x, y, dw, dh)| {
            (
                x.min(cw),
                y.min(ch),
                dw.min(cw.saturating_sub(x)),
                dh.min(ch.saturating_sub(y)),
            )
        })
        .filter(|&(_, _, dw, dh)| dw > 0 && dh > 0)
        .unwrap_or((0, 0, cw.min(nw), ch.min(nh)));
    let spec = match fmt {
        PixelFmt::Nv12 => yuv_spec(reader, h),
        PixelFmt::Rgb32 => YuvSpec {
            bt709: true,
            full_range: true,
        },
    };
    Ok(FrameGeom {
        cw,
        ch,
        stride,
        ox,
        oy,
        w,
        h,
        spec,
    })
}

fn extract_sample_scaled(
    reader: &IMFSourceReader,
    fmt: PixelFmt,
    sample: &IMFSample,
    nw: u32,
    nh: u32,
    max_w: Option<u32>,
) -> Result<Raster, RecordError> {
    // The decoder renegotiates its output type (padded size, stride) once it sees the stream.
    let g = sample_geom(reader, fmt, nw, nh)?;
    // SAFETY: buffers are locked only while copying/scaling pixels into an owned Vec.
    unsafe {
        let buf = sample.GetBufferByIndex(0).map_err(err)?;
        if let Ok(b2) = buf.cast::<IMF2DBuffer2>() {
            let (mut scan0, mut pitch) = (std::ptr::null_mut::<u8>(), 0i32);
            let (mut start, mut len) = (std::ptr::null_mut::<u8>(), 0u32);
            b2.Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut scan0,
                &mut pitch,
                &mut start,
                &mut len,
            )
            .map_err(err)?;
            let res = if start.is_null() || scan0.is_null() {
                Err(err("2D buffer lock returned null"))
            } else {
                let s_addr = start as usize;
                let p_addr = scan0 as usize;
                let end = s_addr.saturating_add(len as usize);
                if p_addr < s_addr || p_addr > end {
                    Err(err("2D buffer scan0 out of range"))
                } else {
                    let data = std::slice::from_raw_parts(start, len as usize);
                    let top = (p_addr - s_addr) as isize;
                    convert_fit(data, top, pitch as isize, &g, fmt, max_w)
                }
            };
            b2.Unlock2D().map_err(err)?;
            res
        } else {
            let buf = sample.ConvertToContiguousBuffer().map_err(err)?;
            let (mut ptr, mut len) = (std::ptr::null_mut::<u8>(), 0u32);
            buf.Lock(&mut ptr, None, Some(&mut len)).map_err(err)?;
            let res = if ptr.is_null() {
                Err(err("buffer lock returned null"))
            } else {
                let data = std::slice::from_raw_parts(ptr, len as usize);
                let min_row = match fmt {
                    PixelFmt::Nv12 => g.cw as usize,
                    PixelFmt::Rgb32 => g.cw as usize * 4,
                };
                let row = (g.stride.unsigned_abs() as usize).max(min_row) as isize;
                // Positive stride = top-down rows; negative = last row comes first in memory.
                let (top, pitch) = if fmt == PixelFmt::Rgb32 && g.stride < 0 {
                    (row.saturating_mul(g.ch as isize - 1), -row)
                } else {
                    (0, row)
                };
                convert_fit(data, top, pitch, &g, fmt, max_w)
            };
            buf.Unlock().map_err(err)?;
            res
        }
    }
}

fn convert_fit(
    data: &[u8],
    top: isize,
    pitch: isize,
    g: &FrameGeom,
    fmt: PixelFmt,
    max_w: Option<u32>,
) -> Result<Raster, RecordError> {
    match fmt {
        PixelFmt::Nv12 => copy_nv12_fit(data, top, pitch, g, max_w),
        PixelFmt::Rgb32 => copy_bgra_fit(data, top, pitch, g.ox, g.oy, g.w, g.h, max_w),
    }
}

fn fit_dims(w: u32, h: u32, max_w: Option<u32>) -> (u32, u32) {
    match max_w.filter(|&mw| mw >= 16 && w > mw) {
        Some(mw) => {
            let scaled_h = (u64::from(h) * u64::from(mw) / u64::from(w)).clamp(1, 4096) as u32;
            (mw, scaled_h)
        }
        None => (w, h),
    }
}

fn yuv_to_rgb(y: u8, u: u8, v: u8, spec: YuvSpec) -> [u8; 3] {
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    let (r, g, b) = match (spec.bt709, spec.full_range) {
        (true, false) => {
            let c = (i32::from(y) - 16).max(0) * 298;
            (
                (c + 459 * e + 128) >> 8,
                (c - 55 * d - 136 * e + 128) >> 8,
                (c + 541 * d + 128) >> 8,
            )
        }
        (false, false) => {
            let c = (i32::from(y) - 16).max(0) * 298;
            (
                (c + 409 * e + 128) >> 8,
                (c - 100 * d - 208 * e + 128) >> 8,
                (c + 516 * d + 128) >> 8,
            )
        }
        (true, true) => {
            let y256 = i32::from(y) << 8;
            (
                (y256 + 403 * e + 128) >> 8,
                (y256 - 48 * d - 120 * e + 128) >> 8,
                (y256 + 475 * d + 128) >> 8,
            )
        }
        (false, true) => {
            let y256 = i32::from(y) << 8;
            (
                (y256 + 359 * e + 128) >> 8,
                (y256 - 88 * d - 183 * e + 128) >> 8,
                (y256 + 454 * d + 128) >> 8,
            )
        }
    };
    [
        r.clamp(0, 255) as u8,
        g.clamp(0, 255) as u8,
        b.clamp(0, 255) as u8,
    ]
}

/// Convert (and optionally downscale in one pass) an NV12 frame straight into RGBA so
/// intermediate skipped frames never touch MF's Video Processor MFT.
fn copy_nv12_fit(
    data: &[u8],
    top: isize,
    pitch: isize,
    g: &FrameGeom,
    max_w: Option<u32>,
) -> Result<Raster, RecordError> {
    let short = || err("short NV12 frame buffer");
    if g.w == 0
        || g.h == 0
        || g.w > screenit_raster::MAX_EDGE
        || g.h > screenit_raster::MAX_EDGE
        || u64::from(g.w) * u64::from(g.h) > screenit_raster::MAX_PIXELS
    {
        return Err(err("frame size out of bounds"));
    }
    if pitch < g.cw as isize {
        return Err(short());
    }
    let uv_base = top
        .checked_add(pitch.checked_mul(g.ch as isize).ok_or_else(short)?)
        .ok_or_else(short)?;
    let (tw, th) = fit_dims(g.w, g.h, max_w);
    let out_row = (tw as usize).checked_mul(4).ok_or_else(short)?;
    let total = out_row.checked_mul(th as usize).ok_or_else(short)?;
    let mut rgba = Vec::new();
    rgba.try_reserve_exact(total)
        .map_err(|_| err("frame allocation failed"))?;
    rgba.resize(total, 255);
    let xs: Vec<(usize, usize)> = (0..tw as usize)
        .map(|x| {
            let sx = g.ox as usize + ((x * g.w as usize) / tw as usize).min(g.w as usize - 1);
            (sx, (sx / 2) * 2)
        })
        .collect();
    let row_slice = |base: isize, y: usize, len: usize| -> Result<&[u8], RecordError> {
        let at = base
            .checked_add(pitch.checked_mul(y as isize).ok_or_else(short)?)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(short)?;
        let end = at.checked_add(len).ok_or_else(short)?;
        data.get(at..end).ok_or_else(short)
    };
    let cw_usize = g.cw as usize;
    for (y, dst_row) in rgba.chunks_exact_mut(out_row).enumerate() {
        let sy = g.oy as usize + ((y * g.h as usize) / th as usize).min(g.h as usize - 1);
        let y_line = row_slice(top, sy, cw_usize)?;
        let uv_line = row_slice(uv_base, sy / 2, cw_usize)?;
        for (dp, &(sx, uv_x)) in dst_row.chunks_exact_mut(4).zip(xs.iter()) {
            if let (Some(&yv), Some(uv)) = (y_line.get(sx), uv_line.get(uv_x..uv_x + 2)) {
                let rgb = yuv_to_rgb(yv, uv[0], uv[1], g.spec);
                dp[0] = rgb[0];
                dp[1] = rgb[1];
                dp[2] = rgb[2];
            }
        }
    }
    Raster::from_rgba(tw, th, rgba).map_err(err)
}

/// Visible area of the decoded frame (`MF_MT_MINIMUM_DISPLAY_APERTURE`): x, y, width, height.
pub(crate) fn display_area(reader: &IMFSourceReader) -> Option<(u32, u32, u32, u32)> {
    // SAFETY: blob read into a 16-byte buffer (sizeof MFVideoArea) on a valid media type.
    unsafe {
        let mt = reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            .ok()?;
        let mut b = [0u8; 16];
        let mut n = 0u32;
        mt.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut b, Some(&mut n))
            .ok()?;
        if n != 16 {
            return None;
        }
        let ox = i16::from_le_bytes([b[2], b[3]]).max(0) as u32;
        let oy = i16::from_le_bytes([b[6], b[7]]).max(0) as u32;
        let w = i32::from_le_bytes([b[8], b[9], b[10], b[11]]);
        let h = i32::from_le_bytes([b[12], b[13], b[14], b[15]]);
        (w > 0 && h > 0).then_some((ox, oy, w as u32, h as u32))
    }
}

/// Copy (and optionally downscale in one pass) a `w`×`h` window at (`ox`, `oy`) out of a BGRA
/// frame whose top row starts at byte `top` of `data` and whose rows are `pitch` bytes apart
/// (negative for bottom-up memory).
#[allow(clippy::too_many_arguments)]
fn copy_bgra_fit(
    data: &[u8],
    top: isize,
    pitch: isize,
    ox: u32,
    oy: u32,
    w: u32,
    h: u32,
    max_w: Option<u32>,
) -> Result<Raster, RecordError> {
    let short = || err("short frame buffer");
    if w == 0
        || h == 0
        || w > screenit_raster::MAX_EDGE
        || h > screenit_raster::MAX_EDGE
        || u64::from(w) * u64::from(h) > screenit_raster::MAX_PIXELS
    {
        return Err(err("frame size out of bounds"));
    }
    let row_off = |y: isize| -> Result<&[u8], RecordError> {
        let row_bytes = (w as usize).checked_mul(4).ok_or_else(short)?;
        let at = top
            .checked_add(pitch.checked_mul(y + oy as isize).ok_or_else(short)?)
            .and_then(|v| v.checked_add(ox as isize * 4))
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(short)?;
        let end = at.checked_add(row_bytes).ok_or_else(short)?;
        data.get(at..end).ok_or_else(short)
    };
    let (tw, th) = match max_w.filter(|&mw| mw >= 16 && w > mw) {
        Some(mw) => {
            let scaled_h = (u64::from(h) * u64::from(mw) / u64::from(w)).clamp(1, 4096) as u32;
            (mw, scaled_h)
        }
        None => (w, h),
    };
    let out_row = (tw as usize).checked_mul(4).ok_or_else(short)?;
    let total = out_row.checked_mul(th as usize).ok_or_else(short)?;
    let mut rgba = Vec::new();
    rgba.try_reserve_exact(total)
        .map_err(|_| err("frame allocation failed"))?;
    rgba.resize(total, 255);
    if tw == w && th == h {
        for (y, dst_row) in rgba.chunks_exact_mut(out_row).enumerate() {
            let line = row_off(y as isize)?;
            for (dp, sp) in dst_row.chunks_exact_mut(4).zip(line.chunks_exact(4)) {
                dp[0] = sp[2];
                dp[1] = sp[1];
                dp[2] = sp[0];
            }
        }
    } else {
        // Single-pass box/bilinear-nearest downscale during BGRA->RGBA copy avoids allocating
        // a full-resolution intermediate Raster during timeline scrubbing and thumbnail decoding.
        let xs: Vec<usize> = (0..tw as usize)
            .map(|x| ((x * w as usize) / tw as usize).min(w as usize - 1) * 4)
            .collect();
        for (y, dst_row) in rgba.chunks_exact_mut(out_row).enumerate() {
            let sy = ((y * h as usize) / th as usize).min(h as usize - 1) as isize;
            let line = row_off(sy)?;
            for (dp, &sx) in dst_row.chunks_exact_mut(4).zip(xs.iter()) {
                if let Some(sp) = line.get(sx..sx + 3) {
                    dp[0] = sp[2];
                    dp[1] = sp[1];
                    dp[2] = sp[0];
                }
            }
        }
    }
    Raster::from_rgba(tw, th, rgba).map_err(err)
}

// ------------------------------------------------------------------ writer (video editing output)

pub struct MfVideoWriter;

/// Write `piece` samples of `audio` from `at` as one AAC input sample; returns the new offset.
fn write_audio_piece(
    writer: &IMFSinkWriter,
    stream: u32,
    audio: &[i16],
    at: usize,
    piece: usize,
) -> Result<usize, RecordError> {
    let end = (at + piece).min(audio.len());
    let Some(pcm) = audio.get(at..end) else {
        return Ok(audio.len());
    };
    let ch = usize::from(CHANNELS);
    let ts = (at / ch) as u64 * 10_000_000 / u64::from(RATE);
    let dur = (pcm.len() / ch) as u64 * 10_000_000 / u64::from(RATE);
    let chunk = AudioChunk {
        ts_100ns: ts as i64,
        dur_100ns: dur as i64,
        pcm: pcm.to_vec(),
    };
    let sample = make_audio_sample(&chunk)?;
    // SAFETY: the audio stream was added before BeginWriting.
    unsafe { writer.WriteSample(stream, &sample).map_err(err)? };
    Ok(end)
}

impl VideoWriter for MfVideoWriter {
    fn write(
        &self,
        out: &Path,
        width: u32,
        height: u32,
        fps: u32,
        frames: &mut dyn Iterator<Item = Result<Raster, RecordError>>,
    ) -> Result<RecordingResult, RecordError> {
        self.write_with_audio(out, width, height, fps, frames, &[])
    }

    fn write_with_audio(
        &self,
        out: &Path,
        width: u32,
        height: u32,
        fps: u32,
        frames: &mut dyn Iterator<Item = Result<Raster, RecordError>>,
        audio: &[i16],
    ) -> Result<RecordingResult, RecordError> {
        if !(1..=120).contains(&fps) {
            return Err(err("fps must be 1..=120"));
        }
        if width == 0
            || height == 0
            || width % 2 != 0
            || height % 2 != 0
            || width > 16_384
            || height > 16_384
        {
            return Err(err("video dimensions must be non-zero even and <= 16384"));
        }
        let ch = usize::from(CHANNELS);
        let audio = &audio[..audio.len() / ch * ch];
        init_mf()?;
        let cfg = RecordConfig {
            region: Rect::new(0, 0, width, height),
            window: None,
            fps,
            codec: Codec::H264,
            size: OutputSize::Native,
            mic: None,
            system_audio: false,
            cursor_highlight: false,
            click_ripples: false,
            event_log: false,
            output: out.to_path_buf(),
        };
        let (writer, audio_stream) = open_writer(&cfg, width, height, !audio.is_empty())?;
        let dur = (10_000_000.0 / f64::from(fps)) as i64;
        let mut n = 0u64;
        // Audio is written in 200 ms pieces a little ahead of the picture so the muxer
        // interleaves the two streams.
        let piece = (RATE as usize / 5) * usize::from(CHANNELS);
        let mut audio_at = 0usize;
        for f in frames {
            let f = f?;
            if f.width() != width || f.height() != height {
                return Err(err("frame size changed mid-stream"));
            }
            let sample = make_sample(&f, n as i64 * dur, dur)?;
            // SAFETY: stream 0 exists for the writer created above.
            unsafe { writer.WriteSample(0, &sample).map_err(err)? };
            n += 1;
            if let Some(stream) = audio_stream {
                let video_ms = n * 1000 / u64::from(fps);
                let due =
                    (video_ms as usize + 200) * (RATE as usize / 1000) * usize::from(CHANNELS);
                while audio_at < audio.len() && audio_at < due {
                    audio_at = write_audio_piece(&writer, stream, audio, audio_at, piece)?;
                }
            }
        }
        if let Some(stream) = audio_stream {
            while audio_at < audio.len() {
                audio_at = write_audio_piece(&writer, stream, audio, audio_at, piece)?;
            }
        }
        // SAFETY: finalise so the MP4 is playable.
        unsafe { writer.Finalize().map_err(err)? };
        Ok(RecordingResult {
            path: out.to_path_buf(),
            duration_ms: n * 1000 / u64::from(fps),
            frames: n,
            width,
            height,
            has_audio: audio_stream.is_some(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use screenit_capture::{CaptureError, CursorInfo, MonitorInfo, WindowInfo};
    use screenit_record::OutputSize;

    #[test]
    fn h264_level_and_bitrate_cover_1080p_to_4k60() {
        assert_eq!(h264_level(1920, 1080, 30), 40);
        assert_eq!(h264_level(1920, 1080, 60), 42);
        assert_eq!(h264_level(2560, 1440, 30), 50);
        assert_eq!(h264_level(3840, 2160, 30), 51);
        assert_eq!(h264_level(3840, 2160, 60), 52);
        assert_eq!(bitrate_for(1920, 1080, 30, Codec::H264), 1_944_000);
        assert_eq!(bitrate_for(3840, 2160, 60, Codec::H264), 15_552_000);
        assert_eq!(bitrate_for(7680, 4320, 120, Codec::H264), 32_000_000);
        assert_eq!(bitrate_for(2, 2, 1, Codec::H264), 350_000);
        assert!(
            bitrate_for(3840, 2160, 30, Codec::H265) < bitrate_for(3840, 2160, 30, Codec::H264)
        );
    }

    #[test]
    fn scaling_keeps_flat_colour_and_maps_edges() {
        let src = Raster::new(4, 4, [10, 20, 30, 255]).unwrap();
        let mut dst = vec![0u8; 8 * 6 * 4];
        scale_to_bgra(&src, &mut dst, 8, 6);
        assert!(dst.chunks_exact(4).all(|p| p == [30, 20, 10, 255]));
        // Left half black, right half white stays split down the middle after upscaling.
        let mut half = Raster::new(4, 2, [0, 0, 0, 255]).unwrap();
        for y in 0..2 {
            for x in 2..4 {
                half.put(x, y, [255, 255, 255, 255]);
            }
        }
        let mut out = vec![0u8; 8 * 4 * 4];
        scale_to_bgra(&half, &mut out, 8, 4);
        assert_eq!(out[0], 0);
        assert_eq!(out[(8 * 4 - 1) * 4], 255);
        // Degenerate sizes are ignored rather than panicking.
        scale_to_bgra(&half, &mut out, 0, 4);
        scale_to_bgra(&half, &mut [], 8, 4);
    }

    /// Frame with a bright vertical bar at x = w/4 and a bright horizontal bar at y = h/4 on a
    /// dark gradient: a sheared or mis-strided decode would move or smear them.
    fn bars(w: u32, h: u32, shift: u32) -> Raster {
        let mut data = vec![0u8; w as usize * h as usize * 4];
        let (vx, hy) = (w / 4 + shift, h / 4);
        for y in 0..h {
            for x in 0..w {
                let on = (vx..vx + 24).contains(&x) || (hy..hy + 24).contains(&y);
                let v = if on { 255 } else { 20 + (x * 40 / w) as u8 };
                let i = (y as usize * w as usize + x as usize) * 4;
                data[i..i + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        Raster::from_rgba(w, h, data).unwrap()
    }

    fn assert_bars(frame: &Raster, w: u32, h: u32) {
        assert_eq!((frame.width(), frame.height()), (w, h));
        let lum = |x: u32, y: u32| u32::from(frame.get(x as i32, y as i32).unwrap()[0]);
        let (vx, hy) = (w / 4, h / 4);
        // Bar centres bright, a clear margin either side dark.
        assert!(lum(vx + 12, h / 2) > 200, "vertical bar missing");
        assert!(lum(vx - 40, h / 2) < 90, "vertical bar smeared left");
        assert!(lum(vx + 70, h / 2) < 90, "vertical bar smeared right");
        assert!(lum(w / 2, hy + 12) > 200, "horizontal bar missing");
        assert!(lum(w / 2, hy - 40) < 90, "horizontal bar smeared up");
        assert!(lum(w / 2, hy + 70) < 90, "horizontal bar smeared down");
    }

    fn temp_mp4(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("screenit-{name}-{}.mp4", std::process::id()))
    }

    fn write_and_check(w: u32, h: u32) {
        let out = temp_mp4(&format!("enc{w}x{h}"));
        let mut frames = (0..12).map(|i| Ok(bars(w, h, i)));
        let res = MfVideoWriter
            .write(&out, w, h, 30, &mut frames)
            .expect("encode");
        assert_eq!((res.width, res.height, res.frames), (w, h, 12));
        let frame = MfVideoReader::new().frame_at(&out, 0).expect("decode");
        assert_bars(&frame, w, h);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn encodes_and_decodes_1920x1128_without_shear() {
        write_and_check(1920, 1128);
    }

    #[test]
    fn encodes_and_decodes_2560x1440_without_shear() {
        write_and_check(2560, 1440);
    }

    #[test]
    fn encodes_and_decodes_3840x2160_without_shear() {
        write_and_check(3840, 2160);
    }

    #[test]
    fn gop_for_bounds_seek_distance() {
        assert_eq!(gop_for(1), 15);
        assert_eq!(gop_for(24), 24);
        assert_eq!(gop_for(30), 30);
        assert_eq!(gop_for(60), 30);
        assert_eq!(gop_for(120), 30);
    }

    #[test]
    fn nv12_to_rgba_preserves_colors_and_padded_height() {
        let (cw, ch, w, h) = (8u32, 16u32, 8u32, 6u32);
        let pitch = 16usize;
        let mut data = vec![0u8; pitch * (ch as usize + ch as usize / 2)];
        // Fill visible 8x6 region with limited-range BT.709 red (left half) and white (right half).
        for y in 0..h as usize {
            for x in 0..w as usize {
                let (yv, uv) = if x < 4 {
                    (63u8, (102u8, 240u8))
                } else {
                    (235u8, (128u8, 128u8))
                };
                data[y * pitch + x] = yv;
                let uv_row = pitch * ch as usize + (y / 2) * pitch;
                let uv_col = (x / 2) * 2;
                data[uv_row + uv_col] = uv.0;
                data[uv_row + uv_col + 1] = uv.1;
            }
        }
        let g = FrameGeom {
            cw,
            ch,
            stride: pitch as i32,
            ox: 0,
            oy: 0,
            w,
            h,
            spec: YuvSpec {
                bt709: true,
                full_range: false,
            },
        };
        let r = copy_nv12_fit(&data, 0, pitch as isize, &g, None).unwrap();
        let red = r.get(1, 2).unwrap();
        let white = r.get(6, 2).unwrap();
        assert!(red[0] > 245 && red[1] < 10 && red[2] < 10, "{red:?}");
        assert!(
            white[0] > 245 && white[1] > 245 && white[2] > 245,
            "{white:?}"
        );
        // Short buffer returns Err instead of panicking.
        assert!(copy_nv12_fit(&data[..16], 0, pitch as isize, &g, None).is_err());
    }

    #[test]
    fn scrub_cache_handles_forward_and_backward_steps() {
        let out = temp_mp4("scrub-cache");
        let mut frames = (0..35).map(|i| Ok(bars(320, 180, i * 2)));
        MfVideoWriter
            .write(&out, 320, 180, 30, &mut frames)
            .expect("encode");
        let reader = MfVideoReader::new();
        for ms in [0u64, 200, 600, 900, 500, 250, 100, 700, 0] {
            let f = reader.frame_at_scrub(&out, ms, 320).expect("scrub");
            assert_eq!((f.width(), f.height()), (320, 180));
        }
        let _ = std::fs::remove_file(&out);
    }

    /// A screen that always shows the same synthetic 1920x1080 picture.
    struct Synthetic(Raster);

    impl ScreenSource for Synthetic {
        fn monitors(&self) -> Result<Vec<MonitorInfo>, CaptureError> {
            Ok(vec![MonitorInfo {
                id: 0,
                name: "synthetic".into(),
                rect: Rect::new(0, 0, self.0.width(), self.0.height()),
                dpi: 96,
                primary: true,
            }])
        }
        fn windows(&self) -> Result<Vec<WindowInfo>, CaptureError> {
            Ok(Vec::new())
        }
        fn grab(&self, rect: Rect) -> Result<Raster, CaptureError> {
            self.0.crop(rect).ok_or(CaptureError::Empty)
        }
        fn grab_window(&self, id: u64) -> Result<Raster, CaptureError> {
            Err(CaptureError::NoWindow(id))
        }
        fn cursor(&self) -> Option<CursorInfo> {
            None
        }
        fn foreground(&self) -> Option<WindowInfo> {
            None
        }
    }

    #[test]
    fn recorder_scales_a_1080p_region_to_each_output_preset() {
        for (size, (w, h)) in [
            (OutputSize::P1440, (2560, 1440)),
            (OutputSize::P2160, (3840, 2160)),
            (OutputSize::P1080, (1920, 1080)),
        ] {
            let mut rec = MfRecorder::new(Arc::new(Synthetic(bars(1920, 1080, 0))));
            let out = temp_mp4(&format!("scale{}", size.as_str()));
            let cfg = RecordConfig {
                region: Rect::new(0, 0, 1920, 1080),
                window: None,
                fps: 15,
                codec: Codec::H264,
                size,
                mic: None,
                system_audio: false,
                cursor_highlight: false,
                click_ripples: false,
                event_log: false,
                output: out.clone(),
            };
            rec.start(&cfg).expect("start");
            std::thread::sleep(Duration::from_millis(1200));
            let res = rec.stop().expect("stop");
            assert_eq!((res.width, res.height), (w, h), "{size:?}");
            assert!(res.frames >= 5, "{size:?}: only {} frames", res.frames);
            let frame = MfVideoReader::new().frame_at(&out, 100).expect("decode");
            assert_bars(&frame, w, h);
            let _ = std::fs::remove_file(&out);
        }
    }

    #[test]
    #[ignore = "timing benchmark; flaky on shared CI runners"]
    fn scaling_1080p_to_4k_fits_a_frame_interval() {
        let src = bars(1920, 1080, 0);
        let mut dst = vec![0u8; 3840 * 2160 * 4];
        let t = Instant::now();
        for _ in 0..5 {
            scale_to_bgra(&src, &mut dst, 3840, 2160);
        }
        let ms = t.elapsed().as_secs_f64() * 200.0; // per frame, in ms
        eprintln!("scale 1080p -> 4K: {ms:.1} ms/frame");
        // Budget in perf/budgets.toml is 60 ms; allow noise on shared machines.
        assert!(ms < 150.0, "scaling took {ms:.1} ms per frame");
    }
}
