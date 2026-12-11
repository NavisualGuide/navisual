//! A tutorial video, read on this machine (plan 4.4, the general way): the frames where the
//! screen changes, each with its time, and the sound as 16 kHz mono for a transcript.
//!
//! Media Foundation decodes it (built into Windows: MP4/H.264, WebM/VP9 and the rest Windows
//! plays), every frame in order -- a frame between two key frames cannot be decoded alone, so
//! seeking would decode more, not less. Two frames a second are compared, and the frame picker
//! the GIFs use keeps a screen once it has held still for a second.

use anyhow::{anyhow, Context, Result};
use image::RgbaImage;
use windows::core::HSTRING;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use super::animation::{self, Kept};
use super::images::{self, Picture};
use super::transcribe::{self, clock, Segment};
use super::{Block, ImageRef, Source, TutorialDoc};

/// Frames compared per second of video.
const SAMPLE_MS: u64 = 500;
/// A screen held this long has settled; a narrated tutorial stays on one for seconds.
const SETTLED_MS: u32 = 1000;
/// Frames kept at most: a long tutorial's steps, each a picture the digest may read.
pub(super) const MAX_KEPT: usize = 40;
/// Frames are decoded no wider than this; a 4K recording is read at 1080p.
const MAX_WIDTH: u32 = 1920;
/// The sound, as a transcript service wants it.
pub(super) const AUDIO_RATE: u32 = 16_000;
/// Video read at a time, the same stretch Gemini watches (`watch::WATCH_BUDGET_S`); the rest is
/// left for the card's "watch on", and the document says so.
const WINDOW_MS: u64 = super::watch::WATCH_BUDGET_S * 1000;
/// The files read as video.
pub const EXTENSIONS: &[&str] = &["mp4", "m4v", "mov", "webm", "mkv", "avi", "wmv"];

pub(super) struct Video {
    /// Each kept frame as a JPEG: dozens of full-screen frames would not fit as pixels.
    pub kept: Vec<Kept<Vec<u8>>>,
    /// Frames compared.
    pub sampled: usize,
    /// Where this stretch starts, and the last frame read (both from the start of the video).
    pub start_ms: u64,
    pub duration_ms: u64,
    /// The whole video's length, when the file says.
    pub length_ms: Option<u64>,
    /// 16 kHz mono; empty when the video has no sound.
    pub audio: Vec<i16>,
    /// Goes on past this stretch (`WINDOW_MS`); only that much was read.
    pub cut: bool,
}

pub(super) struct MfSession;

impl MfSession {
    pub(super) fn start() -> Result<Self> {
        crate::locator::ocr::keep_mta();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup")?;
        }
        Ok(MfSession)
    }
}

impl Drop for MfSession {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}


/// A source reader for `path`, decoding and scaling on the graphics card when one can (a D3D11
/// device handed to Media Foundation), on the processor otherwise. The reader converts colour
/// and size itself either way (advanced video processing). A 4K VP9 recording read on the
/// processor took 23 s a minute of video (2026-12-08).
pub(super) fn open_reader(path: &std::path::Path) -> Result<IMFSourceReader> {
    let open = |gpu: Option<&IMFDXGIDeviceManager>| -> Result<IMFSourceReader> {
        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 3)?;
            let attrs = attrs.ok_or_else(|| anyhow!("no attributes"))?;
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            if let Some(m) = gpu {
                attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, m)?;
            }
            MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs).context("open video")
        }
    };
    if gpu_wanted() {
        match gpu_manager() {
            Ok((m, card)) => match open(Some(&m)) {
                Ok(r) => {
                    // Which card, so a slow read on another machine can be told apart (AMD,
                    // Intel's integrated graphics and NVIDIA decode different formats).
                    log::info!("[tutorial] video on the graphics card: {card}");
                    return Ok(r);
                }
                Err(e) => log::info!("[tutorial] video on the graphics card failed ({e:#}); on the processor"),
            },
            Err(e) => log::info!("[tutorial] no graphics card for video ({e:#}); on the processor"),
        }
    }
    open(None)
}

/// The eval can measure the processor alone (`NAVISUAL_VIDEO_CPU`); the app always tries the card.
fn gpu_wanted() -> bool {
    !(cfg!(test) && std::env::var_os("NAVISUAL_VIDEO_CPU").is_some())
}

/// The device manager, and the name of the card it runs on.
fn gpu_manager() -> Result<(IMFDXGIDeviceManager, String)> {
    use windows::core::Interface as _;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::*;
    unsafe {
        let mut device: Option<ID3D11Device> = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .context("D3D11 device")?;
        let device = device.ok_or_else(|| anyhow!("no device"))?;
        let card = device
            .cast::<windows::Win32::Graphics::Dxgi::IDXGIDevice>()
            .and_then(|d| d.GetAdapter())
            .and_then(|a| a.GetDesc())
            .map(|d| String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_string())
            .unwrap_or_else(|_| "unknown".into());
        // Media Foundation uses the device from its own threads.
        let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
        let (mut token, mut manager) = (0u32, None);
        MFCreateDXGIDeviceManager(&mut token, &mut manager).context("device manager")?;
        let manager = manager.ok_or_else(|| anyhow!("no device manager"))?;
        manager.ResetDevice(&device, token).context("hand over the device")?;
        Ok((manager, card))
    }
}

/// The video's length in ms, when the file says; None when it cannot be opened.
pub(super) fn length_ms(path: &std::path::Path) -> Option<u64> {
    let _mf = MfSession::start().ok()?;
    let reader = open_reader(path).ok()?;
    unsafe { reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION) }
        .ok()
        .and_then(|v| u64::try_from(&v).ok())
        .map(|t| t / 10_000)
        .filter(|&ms| ms > 0)
}

/// Read `path` from `from_ms` on, one stretch (`WINDOW_MS`): the screens to keep and the sound.
/// Blocking; minutes of video take seconds.
pub(super) fn read(path: &std::path::Path, from_ms: u64, progress: &dyn Fn(u64) -> bool) -> Result<Video> {
    let _mf = MfSession::start()?;
    let reader = open_reader(path)?;
    // The first picture and the first sound, by their index in the file, which is how
    // `ReadSample` says which one a sample came from.
    let (mut video, mut audio) = (None, None);
    for i in 0..16u32 {
        let Ok(t) = (unsafe { reader.GetNativeMediaType(i, 0) }) else { break };
        let major = unsafe { t.GetGUID(&MF_MT_MAJOR_TYPE)? };
        if major == MFMediaType_Video && video.is_none() {
            video = Some(i);
        } else if major == MFMediaType_Audio && audio.is_none() {
            audio = Some(i);
        }
    }
    let video = video.ok_or_else(|| anyhow!("no picture in this file"))?;
    let (w, h) = unsafe {
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(video, true)?;
        let native = reader.GetNativeMediaType(video, 0)?;
        let size = native.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (nw, nh) = ((size >> 32) as u32, size as u32);
        let (w, h) = if nw > MAX_WIDTH { (MAX_WIDTH, ((nh as u64 * MAX_WIDTH as u64 / nw as u64) as u32) & !1) } else { (nw, nh) };
        let out = MFCreateMediaType()?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        out.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
        reader.SetCurrentMediaType(video, None, &out).context("decode the picture")?;
        (w, h)
    };
    let audio = audio.filter(|&a| unsafe {
        reader.SetStreamSelection(a, true).is_ok() && {
            let Ok(out) = MFCreateMediaType() else { return false };
            let _ = out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
            let _ = out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM);
            let _ = out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 1);
            let _ = out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE);
            let _ = out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16);
            let _ = out.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 2);
            let _ = out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_RATE * 2);
            match reader.SetCurrentMediaType(a, None, &out) {
                Ok(()) => true,
                Err(e) => {
                    log::debug!("[tutorial] video sound not decoded: {e}");
                    let _ = reader.SetStreamSelection(a, false);
                    false
                }
            }
        }
    });
    let stride = unsafe {
        let cur = reader.GetCurrentMediaType(video)?;
        cur.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).unwrap_or(w as i32 * 4)
    };
    // 100-ns units, as Media Foundation counts.
    let length_ms = unsafe { reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION) }
        .ok()
        .and_then(|v| u64::try_from(&v).ok())
        .map(|t| t / 10_000)
        .filter(|&ms| ms > 0);
    if from_ms > 0 {
        // Lands on the key frame before; what comes before `from_ms` is dropped as it is read.
        let at = windows::Win32::System::Com::StructuredStorage::PROPVARIANT::from((from_ms * 10_000) as i64);
        unsafe { reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &at) }.context("seek")?;
    }

    let mut frames = Frames {
        reader: &reader,
        video,
        w,
        h,
        stride,
        from_ms,
        end_ms: from_ms + WINDOW_MS,
        next_ms: from_ms,
        progress,
        picked_ms: None,
        last_ms: from_ms,
        audio: Vec::new(),
        audio_on: audio.is_some(),
        video_on: true,
        cut: false,
        error: None,
    };
    let (kept, sampled) = animation::key_frames(&mut frames, SETTLED_MS, MAX_KEPT, |f| jpeg(&f, 90));
    if let Some(e) = frames.error.take() {
        return Err(e);
    }
    // The sound may run past the last frame.
    while let (true, Some(a), false) = (frames.audio_on, audio, frames.cut) {
        frames.read_one(a)?;
        if frames.audio.len() as u64 > WINDOW_MS * AUDIO_RATE as u64 / 1000 {
            break;
        }
    }
    let mut kept = animation::trim(kept, MAX_KEPT);
    animation::rebox(&mut kept);
    Ok(Video { kept, sampled, start_ms: from_ms, duration_ms: frames.last_ms, length_ms, audio: frames.audio, cut: frames.cut })
}

fn jpeg(img: &RgbaImage, quality: u8) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = image::DynamicImage::ImageRgba8(img.clone())
        .to_rgb8()
        .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality));
    out
}

/// The kept frames as the digest's pictures, numbered from `first` (1, or on from an earlier
/// part's): each one's time, and its text --
/// all of the first screen's, then only what is inside the part that changed, with that part's
/// box (0-1000 of the frame), as for a GIF. Blocking (OCR).
/// `read_one` hears how many frames are done, for the panel's percent.
pub(super) fn pictures(v: &Video, first: usize, ocr_hint: Option<&str>, read_one: &(dyn Fn(usize) + Sync)) -> Vec<Picture> {
    // Four at a time: OCR is most of it, and each call has its own recognizer.
    let next = std::sync::atomic::AtomicUsize::new(0);
    let finished = std::sync::atomic::AtomicUsize::new(0);
    let done = parking_lot::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(k) = v.kept.get(i) else { break };
                    if let Some(p) = picture(first + i, k, ocr_hint) {
                        done.lock().push(p);
                    }
                    read_one(finished.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1);
                }
            });
        }
    });
    let mut out = done.into_inner();
    out.sort_by_key(|p| p.n);
    out
}

fn picture(n: usize, k: &Kept<Vec<u8>>, ocr_hint: Option<&str>) -> Option<Picture> {
    let frame = image::load_from_memory(&k.frame).ok()?.to_rgba8();
    let (fw, fh) = k.size;
    let mut text = Vec::new();
    let lines = match k.change {
        None => {
            text.push(format!("Screen at {}:", clock(k.at_ms)));
            animation::read_text(&frame, [0, 0, fw, fh], ocr_hint).unwrap_or_default()
        }
        Some(c) => {
            let to1000 = |v: u32, of: u32| ((v as f64 / of as f64) * 1000.0).round() as u32;
            let b = [to1000(c[0], fw), to1000(c[1], fh), to1000(c[2], fw), to1000(c[3], fh)];
            text.push(format!("Screen at {}, changed in [{},{},{},{}]:", clock(k.at_ms), b[0], b[1], b[2], b[3]));
            let m = fw.max(fh) / 30;
            let area = [c[0].saturating_sub(m), c[1].saturating_sub(m), (c[2] + m).min(fw), (c[3] + m).min(fh)];
            animation::read_text(&frame, area, ocr_hint)
                .unwrap_or_default()
                .into_iter()
                .filter(|l| l.b[0] < b[2] && l.b[2] > b[0] && l.b[1] < b[3] && l.b[3] > b[1])
                .collect()
        }
    };
    if lines.is_empty() && k.change.is_some() {
        text.push("  (no text in the part that changed)".into());
    }
    text.extend(lines.iter().map(|l| format!("  {l}")));
    let jpeg = images::send_jpeg(&frame).ok()?;
    Some(Picture { n, width: fw, height: fh, jpeg, text })
}

/// The sound in pieces of at most `transcribe::PIECE_MS`, each as MP3: (where it starts in the
/// video, `start_ms` being where `pcm` does; how long it is; the MP3). Empty when nothing in it is
/// loud enough to be speech.
pub(super) fn sound_pieces(pcm: &[i16], start_ms: u64) -> Result<Vec<(u64, u64, Vec<u8>)>> {
    if !transcribe::has_sound(pcm) {
        return Ok(Vec::new());
    }
    let per_piece = (transcribe::PIECE_MS * AUDIO_RATE as u64 / 1000) as usize;
    let mut out = Vec::new();
    for (i, piece) in pcm.chunks(per_piece).enumerate() {
        let ms = piece.len() as u64 * 1000 / AUDIO_RATE as u64;
        out.push((start_ms + i as u64 * transcribe::PIECE_MS, ms, mp3(piece)?));
    }
    Ok(out)
}

/// The video as a tutorial: what is said, each part with its time, and the screens where
/// something changed, each with its time, in the order they happen, the pictures numbered from
/// `first` as [`pictures`] numbers them. `name` is the file's.
pub(super) fn doc(name: &str, v: &Video, first: usize, said: &transcribe::Heard) -> TutorialDoc {
    let stem = std::path::Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or(name).to_string();
    let length = v.length_ms.unwrap_or(v.duration_ms);
    let mut intro = format!(
        "A video, {} long, read on this computer: what is said in it, each part with when, and the screens where something changed, each picture with when, in the order they happen.",
        clock(length)
    );
    if v.start_ms > 0 || v.cut {
        intro.push_str(&format!(" This is the part from {} to {}.", clock(v.start_ms), clock(v.duration_ms)));
    }
    match said {
        transcribe::Heard::Said { .. } => {}
        transcribe::Heard::NothingSaid => intro.push_str(" Nothing is said in it: the screens show the steps."),
        transcribe::Heard::CannotHear => {
            intro.push_str(" Its sound was not written down (the AI model in use cannot hear): only the screens and their text are here.")
        }
        transcribe::Heard::Failed => intro.push_str(" Its sound could not be written down: only the screens and their text are here."),
    }
    let mut blocks = vec![Block::Heading { level: 1, text: stem.clone() }, Block::Para { text: intro }];
    let segments: &[Segment] = match said {
        transcribe::Heard::Said { segments, .. } => segments,
        _ => &[],
    };
    let (mut s, mut f) = (segments.iter().peekable(), v.kept.iter().enumerate().peekable());
    loop {
        let next_said = s.peek().map(|x| x.at_ms);
        let next_frame = f.peek().map(|(_, k)| k.at_ms);
        match (next_said, next_frame) {
            (None, None) => break,
            (Some(a), b) if b.is_none_or(|b| a < b) => {
                let x = s.next().expect("peeked");
                blocks.push(Block::Para { text: format!("[{}] {}", clock(x.at_ms), x.text) });
            }
            _ => {
                let (i, k) = f.next().expect("peeked");
                blocks.push(Block::Image(ImageRef {
                    n: first + i,
                    url: format!("video:{stem}#t={}", k.at_ms),
                    alt: None,
                    caption: Some(format!("Screen at {}", clock(k.at_ms))),
                }));
            }
        }
    }
    let lang = match said {
        transcribe::Heard::Said { lang, .. } => lang.clone(),
        _ => None,
    };
    TutorialDoc { source: Source { url: String::new(), title: Some(stem), lang }, blocks }
}

/// `pcm` (16 kHz mono) as MP3, small enough to send: about 0.25 MB a minute. Windows' own
/// encoder, through a file in the temp folder that is deleted at once.
pub(super) fn mp3(pcm: &[i16]) -> Result<Vec<u8>> {
    let _mf = MfSession::start()?;
    let path = std::env::temp_dir().join(format!("navisual-sound-{}-{}.mp3", std::process::id(), rand_suffix()));
    let written = (|| -> Result<()> {
        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.ok_or_else(|| anyhow!("no attributes"))?;
            attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MP3)?;
            let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attrs).context("mp3 writer")?;
            let out = MFCreateMediaType()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_MP3)?;
            out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 1)?;
            out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 4_000)?;
            let stream = writer.AddStream(&out).context("mp3 stream")?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 1)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
            input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 2)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_RATE * 2)?;
            writer.SetInputMediaType(stream, &input, None).context("mp3 input")?;
            writer.BeginWriting()?;
            for (i, chunk) in pcm.chunks(AUDIO_RATE as usize).enumerate() {
                let bytes = chunk.len() as u32 * 2;
                let buffer = MFCreateMemoryBuffer(bytes)?;
                let mut ptr = std::ptr::null_mut();
                buffer.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(chunk.as_ptr() as *const u8, ptr, bytes as usize);
                buffer.Unlock()?;
                buffer.SetCurrentLength(bytes)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buffer)?;
                sample.SetSampleTime(i as i64 * 10_000_000)?;
                sample.SetSampleDuration(chunk.len() as i64 * 10_000_000 / AUDIO_RATE as i64)?;
                writer.WriteSample(stream, &sample)?;
            }
            writer.Finalize().context("mp3 finish")?;
        }
        Ok(())
    })();
    let bytes = written.and_then(|_| std::fs::read(&path).context("read mp3"));
    let _ = std::fs::remove_file(&path);
    bytes
}

fn rand_suffix() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

/// The frames to compare, one every `SAMPLE_MS`, each with how long it stands for; the sound
/// collected on the way.
struct Frames<'a> {
    reader: &'a IMFSourceReader,
    video: u32,
    w: u32,
    h: u32,
    stride: i32,
    /// The stretch read: frames and sound before `from_ms` are dropped, `end_ms` stops it.
    from_ms: u64,
    end_ms: u64,
    next_ms: u64,
    /// Told each compared frame's time; false stops the read ([`super::Cancelled`]).
    progress: &'a dyn Fn(u64) -> bool,
    picked_ms: Option<u64>,
    last_ms: u64,
    audio: Vec<i16>,
    audio_on: bool,
    video_on: bool,
    /// Stopped at `end_ms`.
    cut: bool,
    error: Option<anyhow::Error>,
}

impl Frames<'_> {
    /// One sample from `stream`: a frame when it is video and due (with the time since the
    /// frame compared before it), else `None`. Frames not compared are never copied out.
    fn read_one(&mut self, stream: u32) -> Result<Option<(RgbaImage, u32, u64)>> {
        let (mut index, mut flags, mut ts) = (0u32, 0u32, 0i64);
        let mut sample: Option<IMFSample> = None;
        unsafe {
            self.reader.ReadSample(stream, 0, Some(&mut index), Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            if index == self.video {
                self.video_on = false;
            } else {
                self.audio_on = false;
            }
        }
        let Some(sample) = sample else { return Ok(None) };
        let ms = (ts.max(0) / 10_000) as u64;
        let video = index == self.video;
        if video {
            if ms >= self.end_ms {
                self.video_on = false;
                self.audio_on = false;
                self.cut = true;
                return Ok(None);
            }
            self.last_ms = self.last_ms.max(ms);
            // Due at each half second; a frame a few ms early counts (29.97 fps drifts).
            if ms + 10 < self.next_ms {
                return Ok(None);
            }
            if !(self.progress)(ms) {
                return Err(super::Cancelled.into());
            }
        } else if ms + 10 < self.from_ms {
            // Sound from before the stretch, read since the seek landed on an earlier key frame.
            return Ok(None);
        }
        let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
        let (mut ptr, mut len) = (std::ptr::null_mut(), 0u32);
        unsafe { buffer.Lock(&mut ptr, None, Some(&mut len))? };
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        let out = if video {
            let since = ms.saturating_sub(self.picked_ms.unwrap_or(ms)).max(1) as u32;
            self.picked_ms = Some(ms);
            self.next_ms = (ms / SAMPLE_MS + 1) * SAMPLE_MS;
            Some((bgrx_to_rgba(bytes, self.w, self.h, self.stride), since, ms))
        } else {
            self.audio.extend(bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)));
            None
        };
        unsafe { buffer.Unlock()? };
        Ok(out)
    }
}

impl Iterator for &mut Frames<'_> {
    type Item = (RgbaImage, u32, u64);
    fn next(&mut self) -> Option<Self::Item> {
        while self.video_on {
            let stream = MF_SOURCE_READER_ANY_STREAM.0 as u32;
            match self.read_one(if self.audio_on { stream } else { self.video }) {
                Ok(Some(f)) => return Some(f),
                Ok(None) => {}
                Err(e) => {
                    self.error = Some(e);
                    return None;
                }
            }
        }
        None
    }
}

/// Media Foundation's RGB32 (blue, green, red, unused; rows `stride` apart, bottom-up when the
/// stride is negative) as RGBA.
fn bgrx_to_rgba(bytes: &[u8], w: u32, h: u32, stride: i32) -> RgbaImage {
    let row = stride.unsigned_abs() as usize;
    let mut out = RgbaImage::new(w, h);
    for y in 0..h as usize {
        let src_y = if stride < 0 { h as usize - 1 - y } else { y };
        let Some(line) = bytes.get(src_y * row..src_y * row + w as usize * 4) else { break };
        for (x, px) in line.as_chunks::<4>().0.iter().enumerate() {
            out.put_pixel(x as u32, y as u32, image::Rgba([px[2], px[1], px[0], 255]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    /// Live: read videos and print what was kept.
    /// `$env:NAVISUAL_VIDEO="a.mp4;b.webm"; cargo test --release --lib video_live -- --ignored --nocapture`
    /// With `NAVISUAL_VIDEO_DUMP` set to a folder, the kept frames are saved there.
    #[test]
    #[ignore]
    fn video_live() {
        match super::gpu_manager() {
            Ok((_, card)) => println!("graphics card: {card}"),
            Err(e) => println!("no graphics card: {e:#}"),
        }
        for path in std::env::var("NAVISUAL_VIDEO").expect("NAVISUAL_VIDEO").split(';') {
            let t0 = std::time::Instant::now();
            let from = std::env::var("NAVISUAL_VIDEO_FROM_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
            match super::read(std::path::Path::new(path), from, &|_| true) {
                Ok(v) => {
                    println!(
                        "=== {path}: {:.1} to {:.1} s of {:?} ms (cut {}), {} frames compared, {} kept, {:.1} s of sound, read in {} ms",
                        v.start_ms as f64 / 1000.0,
                        v.duration_ms as f64 / 1000.0,
                        v.length_ms,
                        v.cut,
                        v.sampled,
                        v.kept.len(),
                        v.audio.len() as f64 / super::AUDIO_RATE as f64,
                        t0.elapsed().as_millis()
                    );
                    let t1 = std::time::Instant::now();
                    match super::mp3(&v.audio) {
                        Ok(m) => println!("  mp3: {} KB in {} ms", m.len() / 1024, t1.elapsed().as_millis()),
                        Err(e) => println!("  mp3: {e:#}"),
                    }
                    let dump = std::env::var("NAVISUAL_VIDEO_DUMP").ok();
                    if let (Some(d), Ok(m)) = (&dump, super::mp3(&v.audio)) {
                        let stem = std::path::Path::new(path).file_stem().unwrap().to_string_lossy().to_string();
                        std::fs::write(format!("{d}/{stem}.mp3"), m).ok();
                    }
                    if std::env::var("NAVISUAL_VIDEO_OCR").is_ok() {
                        let t2 = std::time::Instant::now();
                        let p = super::pictures(&v, 1, None, &|_| {});
                        println!("  text of {} frames read in {} ms", p.len(), t2.elapsed().as_millis());
                    }
                    let stem = std::path::Path::new(path).file_stem().unwrap().to_string_lossy().to_string();
                    for (i, k) in v.kept.iter().enumerate() {
                        println!("  {:>2} {:>6.1} s  {:?}", i + 1, k.at_ms as f64 / 1000.0, k.change);
                        if let Some(d) = &dump {
                            std::fs::write(format!("{d}/{stem}-{:02}.jpg", i + 1), &k.frame).expect("save frame");
                        }
                    }
                }
                Err(e) => println!("=== {path}: {e:#}"),
            }
        }
    }
}
