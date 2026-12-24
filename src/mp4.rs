//! Writes a snapshot of already-encoded packets into an MP4 without re-encoding (pass-through sink writer).
//! Video and audio are interleaved by timestamp; audio is cut to the video's time range.

use crate::ring::Packet;
use std::path::Path;
use windows::core::{Error, Result, HSTRING};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
};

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
    std::fs::rename(&part, final_path)
        .map_err(|e| Error::new(E_FAIL, format!("rename failed: {e}")))?;
    Ok(())
}
