//! A video made small enough to send whole (plan 4.4: Qwen takes a video inline up to 20 MiB),
//! with what is built into Windows: Media Foundation decodes it (on the graphics card when it
//! can, `video::open_reader`), keeps one frame every `interval_ms` at no more than `max_width`,
//! and writes H.264 in an MP4 with the sound. A model watching a video samples it at a fixed
//! rate (Qwen 2 frames a second), so frames between are only bytes. One stretch at a time
//! (`from_ms`, `window_ms`), as the budget takes it (`watch::WATCH_BUDGET_S`). Measured by
//! `eval::compress_live` (plan 4.4, "Windows 转码").

use anyhow::{anyhow, Context, Result};
use windows::core::HSTRING;
use windows::Win32::Media::MediaFoundation::*;

use super::video::MfSession;

/// The app sends MP3 (`Settings::for_model`); the eval tries the others.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub enum Sound {
    /// AAC in the MP4, 44.1 kHz mono at the encoder's lowest rate (96 kbit/s).
    Aac,
    /// MP3 in the MP4, 16 kHz mono 32 kbit/s, as the transcript's pieces are made.
    Mp3,
    /// No sound.
    None,
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub max_width: u32,
    pub interval_ms: u64,
    pub video_bps: u32,
    pub sound: Sound,
    /// Let Windows use the graphics card's encoder.
    pub hardware: bool,
    /// Quality-based rate control, 1-100, in place of the steady `video_bps`.
    pub quality: Option<u32>,
    /// Frames between key frames.
    pub gop: Option<u32>,
    /// The stretch made: from `from_ms`, at most `window_ms` (None: to the end).
    pub from_ms: u64,
    pub window_ms: Option<u64>,
}

impl Settings {
    /// What a model is sent (plan 4.4): two frames a second, 1280 wide, quality 50 with a key frame
    /// every five minutes (Windows' default puts one every few frames and the text blurs), MP3
    /// sound, the processor's encoder (the card's was no better and differs between machines).
    pub fn for_model(max_width: u32, quality: u32, from_ms: u64, window_ms: u64) -> Self {
        Settings {
            max_width,
            interval_ms: 500,
            video_bps: 150_000,
            sound: Sound::Mp3,
            hardware: false,
            quality: Some(quality),
            gop: Some(600),
            from_ms,
            window_ms: Some(window_ms),
        }
    }
}

#[derive(Debug)]
pub struct Made {
    pub frames: usize,
    /// The last frame read, from the start of the video.
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    /// The video goes on past the stretch made.
    pub cut: bool,
    /// The whole video's length, when the file says.
    pub length_ms: Option<u64>,
}

const HNS: i64 = 10_000;

/// Write `output` from `input` as `s` says. `progress` is told each frame's time (ms from the
/// start of the video) and stops the work by answering false ([`super::Cancelled`]).
pub fn compress(input: &std::path::Path, output: &std::path::Path, s: Settings, progress: &dyn Fn(u64) -> bool) -> Result<Made> {
    let _mf = MfSession::start()?;
    unsafe {
        let reader = super::video::open_reader(input)?;
        let (mut video, mut audio) = (None, None);
        for i in 0..16u32 {
            let Ok(t) = reader.GetNativeMediaType(i, 0) else { break };
            let major = t.GetGUID(&MF_MT_MAJOR_TYPE)?;
            if major == MFMediaType_Video && video.is_none() {
                video = Some(i);
            } else if major == MFMediaType_Audio && audio.is_none() {
                audio = Some(i);
            }
        }
        let video = video.ok_or_else(|| anyhow!("no picture"))?;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(video, true)?;
        let native = reader.GetNativeMediaType(video, 0)?;
        let size = native.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (nw, nh) = ((size >> 32) as u32, size as u32);
        let (w, h) = if nw > s.max_width {
            (s.max_width & !1, ((nh as u64 * s.max_width as u64 / nw as u64) as u32) & !1)
        } else {
            (nw & !1, nh & !1)
        };
        let fps = (1000 / s.interval_ms.max(1)) as u32;
        let frame_rate = ((fps.max(1) as u64) << 32) | 1;
        let nv12 = MFCreateMediaType()?;
        nv12.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        nv12.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        nv12.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
        reader.SetCurrentMediaType(video, None, &nv12).context("decode to NV12")?;
        let length_ms = reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .ok()
            .and_then(|v| u64::try_from(&v).ok())
            .map(|t| t / HNS as u64)
            .filter(|&ms| ms > 0);

        let (rate, sub, bps) = match s.sound {
            Sound::Aac => (44_100u32, MFAudioFormat_AAC, 12_000u32),
            Sound::Mp3 => (16_000, MFAudioFormat_MP3, 4_000),
            Sound::None => (0, MFAudioFormat_PCM, 0),
        };
        let audio = audio.filter(|_| !matches!(s.sound, Sound::None));
        let pcm = MFCreateMediaType()?;
        pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        pcm.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 1)?;
        pcm.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate.max(1))?;
        pcm.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        pcm.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 2)?;
        pcm.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate.max(1) * 2)?;
        if let Some(a) = audio {
            reader.SetStreamSelection(a, true)?;
            reader.SetCurrentMediaType(a, None, &pcm).context("decode the sound")?;
        }

        let mut wattrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut wattrs, 2)?;
        let wattrs = wattrs.ok_or_else(|| anyhow!("no attributes"))?;
        wattrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        wattrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, s.hardware as u32)?;
        let _ = std::fs::remove_file(output);
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(output.as_os_str()), None, &wattrs).context("mp4 writer")?;
        let h264 = MFCreateMediaType()?;
        h264.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        h264.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        h264.SetUINT32(&MF_MT_AVG_BITRATE, s.video_bps)?;
        h264.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        h264.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
        h264.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
        h264.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        h264.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
        let vout = writer.AddStream(&h264).context("h264 stream")?;
        let vin = MFCreateMediaType()?;
        vin.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        vin.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        vin.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        vin.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
        vin.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
        vin.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        let mut enc: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut enc, 3)?;
        let enc = enc.ok_or_else(|| anyhow!("no attributes"))?;
        if let Some(q) = s.quality {
            enc.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_Quality.0 as u32)?;
            enc.SetUINT32(&CODECAPI_AVEncCommonQuality, q)?;
        }
        if let Some(g) = s.gop {
            enc.SetUINT32(&CODECAPI_AVEncMPVGOPSize, g)?;
        }
        writer.SetInputMediaType(vout, &vin, &enc).context("h264 input")?;
        let aout = match audio {
            Some(_) => {
                let enc = MFCreateMediaType()?;
                enc.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                enc.SetGUID(&MF_MT_SUBTYPE, &sub)?;
                enc.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 1)?;
                enc.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
                enc.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bps)?;
                if matches!(s.sound, Sound::Aac) {
                    enc.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                }
                let a = writer.AddStream(&enc).context("sound stream")?;
                writer.SetInputMediaType(a, &pcm, None).context("sound input")?;
                Some(a)
            }
            None => None,
        };
        if s.from_ms > 0 {
            // Lands on the key frame before; what comes before `from_ms` is dropped as it is read.
            let at = windows::Win32::System::Com::StructuredStorage::PROPVARIANT::from(s.from_ms as i64 * HNS);
            reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &at).context("seek")?;
        }
        let end_ms = s.window_ms.map(|w| s.from_ms + w);
        writer.BeginWriting().context("begin")?;

        let (mut next_ms, mut frames, mut last_ms, mut cut) = (s.from_ms, 0usize, s.from_ms, false);
        let (mut video_on, mut audio_on) = (true, aout.is_some());
        while video_on || audio_on {
            let (mut index, mut flags, mut ts) = (0u32, 0u32, 0i64);
            let mut sample: Option<IMFSample> = None;
            reader.ReadSample(
                MF_SOURCE_READER_ANY_STREAM.0 as u32,
                0,
                Some(&mut index),
                Some(&mut flags),
                Some(&mut ts),
                Some(&mut sample),
            ).context("read")?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                if index == video {
                    video_on = false;
                } else {
                    audio_on = false;
                }
            }
            let Some(sample) = sample else { continue };
            let ms = (ts.max(0) / HNS) as u64;
            if index == video {
                if end_ms.is_some_and(|e| ms >= e) {
                    // The rest is the next stretch's.
                    cut = true;
                    break;
                }
                if ms + 10 < next_ms {
                    continue;
                }
                last_ms = last_ms.max(ms);
                if !progress(ms) {
                    return Err(super::Cancelled.into());
                }
                // Stamped on the grid, so each frame stands until the next one; the stretch's own
                // clock starts at 0.
                let at = ((ms + 10) / s.interval_ms) * s.interval_ms;
                next_ms = at + s.interval_ms;
                let frame = plain_frame(&sample, w, h).with_context(|| format!("copy frame at {ms} ms"))?;
                frame.SetSampleTime(at.saturating_sub(s.from_ms) as i64 * HNS)?;
                frame.SetSampleDuration(s.interval_ms as i64 * HNS)?;
                writer.WriteSample(vout, &frame).with_context(|| format!("write frame at {ms} ms"))?;
                frames += 1;
            } else if let Some(a) = aout {
                // Sound from before the stretch (the seek lands early) or past its end is not the
                // stretch's.
                if ms + 10 < s.from_ms || end_ms.is_some_and(|e| ms >= e) {
                    continue;
                }
                sample.SetSampleTime(ts - s.from_ms as i64 * HNS)?;
                writer.WriteSample(a, &sample).with_context(|| format!("write sound at {ms} ms"))?;
            }
        }
        writer.Finalize().context("finish")?;
        Ok(Made { frames, duration_ms: last_ms, width: w, height: h, cut, length_ms })
    }
}

/// A decoded frame as a plain NV12 sample in memory, `w` x `h` with no padding: a decoder may
/// hand out a padded or GPU surface the encoder will not take (VP9 did, 0x80070057).
unsafe fn plain_frame(sample: &IMFSample, w: u32, h: u32) -> Result<IMFSample> {
    use windows::core::Interface as _;
    let len = w * h * 3 / 2;
    let out = MFCreateMemoryBuffer(len)?;
    let buffer = sample.GetBufferByIndex(0)?;
    let mut dst = std::ptr::null_mut();
    out.Lock(&mut dst, None, None)?;
    let copied = (|| -> Result<()> {
        if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
            let (mut scan0, mut pitch) = (std::ptr::null_mut(), 0i32);
            b2.Lock2D(&mut scan0, &mut pitch)?;
            let pitch_abs = pitch.unsigned_abs() as usize;
            for row in 0..(h as usize * 3 / 2) {
                let src_row = if row < h as usize { row } else {
                    // The chroma plane starts after the padded luma rows.
                    let padded = buffer_padded_rows(&buffer, pitch_abs, h as usize);
                    padded + (row - h as usize)
                };
                std::ptr::copy_nonoverlapping(scan0.add(src_row * pitch_abs), dst.add(row * w as usize), w as usize);
            }
            b2.Unlock2D()?;
        } else {
            let (mut src, mut n) = (std::ptr::null_mut(), 0u32);
            buffer.Lock(&mut src, None, Some(&mut n))?;
            std::ptr::copy_nonoverlapping(src, dst, (len as usize).min(n as usize));
            buffer.Unlock()?;
        }
        Ok(())
    })();
    out.Unlock()?;
    copied?;
    out.SetCurrentLength(len)?;
    let frame = MFCreateSample()?;
    frame.AddBuffer(&out)?;
    Ok(frame)
}

/// Rows of luma before the chroma plane: the buffer's length over one and a half rows of pitch.
unsafe fn buffer_padded_rows(buffer: &IMFMediaBuffer, pitch: usize, h: usize) -> usize {
    let n = buffer.GetCurrentLength().unwrap_or(0) as usize;
    let rows = n / pitch;
    if rows >= h * 3 / 2 { rows * 2 / 3 } else { h }
}
