//! Writes already-encoded packets into an MP4 without re-encoding (pass-through sink writer).
//! `write` dumps a finished snapshot; `Stream` writes a match as packets arrive.

use crate::ring::Packet;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use windows::core::{Error, Result, HSTRING};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
};

fn rename_part(part: &Path, final_path: &Path) -> Result<()> {
    let mut last_err = None;
    for attempt in 0..12 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if final_path.exists() {
            let _ = std::fs::remove_file(final_path);
        }
        match std::fs::rename(part, final_path) {
            Ok(()) => return Ok(()),
            Err(e) => last_err = Some(e),
        }
    }
    Err(Error::new(
        E_FAIL,
        format!(
            "rename failed: {}",
            last_err.map_or_else(|| "unknown".into(), |e| e.to_string())
        ),
    ))
}

fn sample_of(p: &Packet, time: i64) -> Result<IMFSample> {
    // SAFETY: the memory buffer is allocated with the packet's size and filled before use.
    unsafe {
        let buffer = MFCreateMemoryBuffer(p.data.len() as u32)?;
        let (mut ptr, mut max) = (std::ptr::null_mut(), 0);
        buffer.Lock(&mut ptr, Some(&mut max), None)?;
        std::ptr::copy_nonoverlapping(p.data.as_ptr(), ptr, p.data.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(p.data.len() as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(p.duration)?;
        if p.key {
            sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
        }
        Ok(sample)
    }
}

pub fn write(
    video: &[Packet],
    vtype: &IMFMediaType,
    audio: &[Packet],
    atype: Option<&IMFMediaType>,
    final_path: &Path,
) -> Result<()> {
    // SAFETY: joins the process MTA for this thread.
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        );
    }
    let first = video
        .iter()
        .position(|p| p.key)
        .ok_or_else(|| Error::new(E_FAIL, "no keyframe in buffer"))?;
    let video = &video[first..];
    let base = video[0].pts;
    let end = video.last().map_or(base, |p| p.pts + p.duration);
    // Audio frames are independent, so cutting at the video start loses at most one 21 ms frame.
    let audio: Vec<&Packet> = if atype.is_some() {
        audio
            .iter()
            .filter(|p| p.pts >= base && p.pts < end)
            .collect()
    } else {
        Vec::new()
    };
    let part = final_path.with_extension("mp4.part");

    // SAFETY: pass-through writing; every sample owns its memory buffer.
    unsafe {
        // Background mode lowers CPU, disk and memory priority for this writer thread only.
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);

        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 2)?;
        let attrs = attrs.ok_or_else(Error::empty)?;
        attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(part.as_os_str()), None, &attrs)?;
        let vs = writer.AddStream(vtype)?;
        writer.SetInputMediaType(vs, vtype, None)?;
        let astream = match (atype, audio.is_empty()) {
            (Some(t), false) => {
                let s = writer.AddStream(t)?;
                writer.SetInputMediaType(s, t, None)?;
                Some(s)
            }
            _ => None,
        };
        writer.BeginWriting()?;

        let (mut vi, mut ai) = (0usize, 0usize);
        while vi < video.len() || ai < audio.len() {
            let take_video = match (video.get(vi), audio.get(ai)) {
                (Some(v), Some(a)) => v.pts <= a.pts,
                (Some(_), None) => true,
                _ => false,
            };
            if take_video {
                let p = &video[vi];
                writer.WriteSample(vs, &sample_of(p, p.pts - base)?)?;
                vi += 1;
            } else if let Some(s) = astream {
                let p = audio[ai];
                writer.WriteSample(s, &sample_of(p, p.pts - base)?)?;
                ai += 1;
            }
        }
        writer.Finalize()?;
    }
    rename_part(&part, final_path)?;
    Ok(())
}

/// Incremental MP4 writer. Packets are written as they arrive; RAM only holds a short reorder window.
pub struct Stream {
    writer: Option<IMFSinkWriter>,
    vs: u32,
    astream: Option<u32>,
    part: PathBuf,
    final_path: PathBuf,
    video: VecDeque<Packet>,
    audio: VecDeque<Packet>,
    started: bool,
    base: i64,
    last_video_end: i64,
    last_v_ts: Option<i64>,
    last_a_ts: Option<i64>,
    wrote_video: u64,
    wrote_audio: u64,
}

impl Stream {
    pub fn create(
        vtype: &IMFMediaType,
        atype: Option<&IMFMediaType>,
        final_path: &Path,
    ) -> Result<Self> {
        // SAFETY: joins the process MTA for this thread.
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_MULTITHREADED,
            );
        }
        let part = final_path.with_extension("mp4.part");
        let _ = std::fs::remove_file(&part);
        // SAFETY: same pass-through setup as `write`.
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 2)?;
            let attrs = attrs.ok_or_else(Error::empty)?;
            attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
            attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
            let writer = MFCreateSinkWriterFromURL(&HSTRING::from(part.as_os_str()), None, &attrs)?;
            let vs = writer.AddStream(vtype)?;
            writer.SetInputMediaType(vs, vtype, None)?;
            let astream = if let Some(t) = atype {
                let s = writer.AddStream(t)?;
                writer.SetInputMediaType(s, t, None)?;
                Some(s)
            } else {
                None
            };
            writer.BeginWriting()?;
            Ok(Self {
                writer: Some(writer),
                vs,
                astream,
                part,
                final_path: final_path.to_path_buf(),
                video: VecDeque::new(),
                audio: VecDeque::new(),
                started: false,
                base: 0,
                last_video_end: 0,
                last_v_ts: None,
                last_a_ts: None,
                wrote_video: 0,
                wrote_audio: 0,
            })
        }
    }

    pub fn push_video(&mut self, p: Packet) -> Result<()> {
        if !self.started {
            if !p.key {
                return Ok(());
            }
            self.started = true;
            self.base = p.pts;
        }
        self.last_video_end = p.pts + p.duration;
        self.video.push_back(p);
        self.drain(false)
    }

    pub fn push_audio(&mut self, p: Packet) -> Result<()> {
        if self.astream.is_none() {
            return Ok(());
        }
        self.audio.push_back(p);
        self.drain(false)
    }

    fn drain(&mut self, flush: bool) -> Result<()> {
        if !self.started {
            return Ok(());
        }
        // Keep a short tail so late audio can still be interleaved with video.
        const HOLD: i64 = 3_000_000; // 300 ms
        loop {
            let v = self.video.front();
            let a = self.audio.front();
            match (v, a) {
                (_, Some(a)) if a.pts + a.duration < self.base => {
                    self.audio.pop_front();
                }
                (Some(v), Some(a)) if a.pts <= v.pts => {
                    let p = self.audio.pop_front().unwrap();
                    self.write_audio(&p)?;
                }
                (Some(v), _) if flush || v.pts + HOLD < self.last_video_end => {
                    let p = self.video.pop_front().unwrap();
                    self.write_video(&p)?;
                }
                (None, Some(a)) if flush && a.pts < self.last_video_end => {
                    let p = self.audio.pop_front().unwrap();
                    if p.pts >= self.base {
                        self.write_audio(&p)?;
                    }
                }
                _ => break,
            }
        }
        Ok(())
    }

    fn write_video(&mut self, p: &Packet) -> Result<()> {
        let Some(writer) = self.writer.as_ref() else {
            return Err(Error::new(E_FAIL, "writer closed"));
        };
        let mut rel = (p.pts - self.base).max(0);
        if let Some(prev) = self.last_v_ts {
            if rel <= prev {
                rel = prev + 1;
            }
        }
        // SAFETY: writer is live until finish/abort.
        unsafe {
            writer.WriteSample(self.vs, &sample_of(p, rel)?)?;
        }
        self.last_v_ts = Some(rel);
        self.wrote_video += 1;
        Ok(())
    }

    fn write_audio(&mut self, p: &Packet) -> Result<()> {
        let (Some(writer), Some(s)) = (self.writer.as_ref(), self.astream) else {
            return Ok(());
        };
        if p.pts < self.base {
            return Ok(());
        }
        let rel = p.pts - self.base;
        if let Some(prev) = self.last_a_ts {
            if rel <= prev {
                return Ok(());
            }
        }
        // SAFETY: as above.
        unsafe {
            writer.WriteSample(s, &sample_of(p, rel)?)?;
        }
        self.last_a_ts = Some(rel);
        self.wrote_audio += 1;
        Ok(())
    }

    pub fn counts(&self) -> (u64, u64) {
        (self.wrote_video, self.wrote_audio)
    }

    pub fn finish(mut self) -> Result<PathBuf> {
        self.drain(true)?;
        if let Some(writer) = self.writer.take() {
            // SAFETY: Finalize writes the MP4 moov header; dropping `writer` immediately after
            // releases Media Foundation's file handle before renaming `.mp4.part` -> `.mp4`.
            unsafe {
                writer.Finalize()?;
            }
            drop(writer);
        }
        rename_part(&self.part, &self.final_path)?;
        Ok(self.final_path)
    }

    pub fn abort(mut self) {
        drop(self.writer.take());
        let _ = std::fs::remove_file(&self.part);
    }
}
