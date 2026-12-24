//! AAC-LC encoding through the Media Foundation AAC encoder (software MFT, about 1% of one core for stereo).

use crate::ring::Packet;
use windows::core::Result;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

pub const RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
/// One AAC frame is 1024 samples per channel.
pub const FRAME: usize = 1024;
const FRAME_DUR: i64 = FRAME as i64 * 10_000_000 / RATE as i64;

pub struct Aac {
    mft: IMFTransform,
    /// Output type including the AudioSpecificConfig; handed to the MP4 writer.
    pub out_type: IMFMediaType,
    out_sample: IMFSample,
    out_buffer: IMFMediaBuffer,
    base: Option<i64>,
    produced: i64,
}

impl Aac {
    pub fn new(kbps: u32) -> Result<Self> {
        // SAFETY: standard synchronous MFT setup; every call is checked.
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)?;

            let out = MFCreateMediaType()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
            out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS)?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, kbps * 1000 / 8)?;
            out.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 1)?;
            out.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?; // raw AAC, as MP4 wants
            out.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
            mft.SetOutputType(0, &out, 0)?;

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, CHANNELS * 2)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * CHANNELS * 2)?;
            mft.SetInputType(0, &input, 0)?;

            // The encoder fills in the AudioSpecificConfig (MF_MT_USER_DATA) on its current output type.
            let out_type = mft.GetOutputCurrentType(0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let info = mft.GetOutputStreamInfo(0)?;
            let out_buffer = MFCreateMemoryBuffer(info.cbSize.max(4096))?;
            let out_sample = MFCreateSample()?;
            out_sample.AddBuffer(&out_buffer)?;
            Ok(Self {
                mft,
                out_type,
                out_sample,
                out_buffer,
                base: None,
                produced: 0,
            })
        }
    }

    /// Encode interleaved 16-bit stereo PCM (a multiple of one AAC frame) whose first sample is at `pts`.
    /// Output timestamps are continuous from the first call: the mixer already guarantees gap-free input.
    pub fn encode(&mut self, pcm: &[i16], pts: i64, mut emit: impl FnMut(Packet)) -> Result<()> {
        let base = *self.base.get_or_insert(pts);
        let bytes = std::mem::size_of_val(pcm);
        // SAFETY: the memory buffer is allocated with `bytes` capacity and filled before use.
        unsafe {
            let buffer = MFCreateMemoryBuffer(bytes as u32)?;
            let (mut ptr, mut max) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut ptr, Some(&mut max), None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr().cast::<u8>(), ptr, bytes);
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(
                (pcm.len() / CHANNELS as usize) as i64 * 10_000_000 / RATE as i64,
            )?;
            self.mft.ProcessInput(0, &sample, 0)?;

            loop {
                self.out_buffer.SetCurrentLength(0)?;
                let mut out = [MFT_OUTPUT_DATA_BUFFER {
                    pSample: std::mem::ManuallyDrop::new(Some(self.out_sample.clone())),
                    ..Default::default()
                }];
                let mut status = 0;
                let r = self.mft.ProcessOutput(0, &mut out, &mut status);
                drop(std::mem::ManuallyDrop::take(&mut out[0].pSample));
                drop(std::mem::ManuallyDrop::take(&mut out[0].pEvents));
                match r {
                    Ok(()) => {
                        let (mut p, mut len) = (std::ptr::null_mut(), 0);
                        self.out_buffer.Lock(&mut p, None, Some(&mut len))?;
                        let data: std::sync::Arc<[u8]> =
                            std::sync::Arc::from(std::slice::from_raw_parts(p, len as usize));
                        self.out_buffer.Unlock()?;
                        emit(Packet {
                            data,
                            pts: base + self.produced * FRAME_DUR,
                            duration: FRAME_DUR,
                            key: true,
                        });
                        self.produced += 1;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }
}
