//! GPU BGRA -> NV12 plus downscale in one video-processor blit. Nothing touches the CPU.
//! Apex detection uses a second blit that shrinks BGRA on the GPU before a small CPU readback.

use super::gpu::{self, Gpu};
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use windows::core::{Interface, Result};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;

const RGB_FULL: D3D11_VIDEO_PROCESSOR_COLOR_SPACE =
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
// Bit layout: Usage:1 RGB_Range:1 YCbCr_Matrix:1 xvYCC:1 Nominal_Range:2.
// BT.709, limited range 16-235, matching the colour tags on the encoder output type.
const BT709_LIMITED: D3D11_VIDEO_PROCESSOR_COLOR_SPACE = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
    _bitfield: (1 << 2) | (1 << 4),
};

struct VideoBlt {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    in_views: HashMap<usize, ID3D11VideoProcessorInputView>,
    out_views: HashMap<usize, ID3D11VideoProcessorOutputView>,
}

impl VideoBlt {
    fn new(
        gpu: &Gpu,
        src_w: u32,
        src_h: u32,
        out_w: u32,
        out_h: u32,
        out_cs: D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
        usage: D3D11_VIDEO_USAGE,
    ) -> Result<Self> {
        // SAFETY: descriptor and colour-space values are fully initialised.
        unsafe {
            let device: ID3D11VideoDevice = gpu.device.cast()?;
            let context: ID3D11VideoContext = gpu.context.cast()?;
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputWidth: src_w,
                InputHeight: src_h,
                OutputWidth: out_w,
                OutputHeight: out_h,
                Usage: usage,
                ..Default::default()
            };
            let enumerator = device.CreateVideoProcessorEnumerator(&desc)?;
            let processor = device.CreateVideoProcessor(&enumerator, 0)?;
            // Disable automatic driver post-processing (deinterlace/denoise/edge-enhance) so
            // the 3D shader engine spends the minimum time on capture.
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            context.VideoProcessorSetStreamColorSpace(&processor, 0, &RGB_FULL);
            context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            Ok(Self {
                device,
                context,
                enumerator,
                processor,
                in_views: HashMap::new(),
                out_views: HashMap::new(),
            })
        }
    }

    fn input_view(&mut self, tex: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorInputView> {
        let key = tex.as_raw() as usize;
        if let Some(v) = self.in_views.get(&key) {
            return Ok(v.clone());
        }
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut view = None;
        // SAFETY: desc/out are valid; texture belongs to the same device.
        unsafe {
            self.device.CreateVideoProcessorInputView(
                tex,
                &self.enumerator,
                &desc,
                Some(&mut view),
            )?
        };
        let view = view.ok_or_else(windows::core::Error::empty)?;
        if self.in_views.len() >= 8 {
            self.in_views.clear();
        }
        self.in_views.insert(key, view.clone());
        Ok(view)
    }

    fn output_view(&mut self, tex: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorOutputView> {
        let key = tex.as_raw() as usize;
        if let Some(v) = self.out_views.get(&key) {
            return Ok(v.clone());
        }
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut view = None;
        // SAFETY: desc/out are valid; texture belongs to the same device.
        unsafe {
            self.device.CreateVideoProcessorOutputView(
                tex,
                &self.enumerator,
                &desc,
                Some(&mut view),
            )?
        };
        let view = view.ok_or_else(windows::core::Error::empty)?;
        self.out_views.insert(key, view.clone());
        Ok(view)
    }

    fn blit(&mut self, src: &ID3D11Texture2D, dst: &ID3D11Texture2D) -> Result<()> {
        let input = self.input_view(src)?;
        let out = self.output_view(dst)?;
        // SAFETY: the stream owns one reference to the input view, released right after the blit.
        unsafe {
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(input)),
                ..Default::default()
            };
            let r = self.context.VideoProcessorBlt(
                &self.processor,
                &out,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            r
        }
    }
}

pub struct Converter(VideoBlt);

impl Converter {
    pub fn new(gpu: &Gpu, src_w: u32, src_h: u32, out_w: u32, out_h: u32) -> Result<Self> {
        Ok(Self(VideoBlt::new(
            gpu,
            src_w,
            src_h,
            out_w,
            out_h,
            BT709_LIMITED,
            D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        )?))
    }

    /// Convert `src` (BGRA) into the NV12 `dst` slot.
    pub fn convert(&mut self, src: &ID3D11Texture2D, dst: &ID3D11Texture2D) -> Result<()> {
        self.0.blit(src, dst)
    }
}

/// GPU downscale of the capture frame to a small BGRA image for periodic HUD checks.
/// The capture thread kicks a copy, then reads it later with DO_NOT_WAIT so Map never stalls encoding.
pub struct Sampler {
    blt: VideoBlt,
    gpu_context: ID3D11DeviceContext,
    dst_w: u32,
    dst_h: u32,
    dst: ID3D11Texture2D,
    staging: ID3D11Texture2D,
    pending: bool,
}

impl Sampler {
    pub fn new(gpu: &Gpu, src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Result<Self> {
        // Use normal playback filtering (matching apex.rs) so thin HUD health bars and small OCR
        // text stay sharp when downscaled from 1440p/4K.
        let blt = VideoBlt::new(
            gpu,
            src_w,
            src_h,
            dst_w,
            dst_h,
            RGB_FULL,
            D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        )?;
        let dst = gpu::texture(&gpu.device, dst_w, dst_h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        let staging = gpu::staging(&gpu.device, dst_w, dst_h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        Ok(Self {
            blt,
            gpu_context: gpu.context.clone(),
            dst_w,
            dst_h,
            dst,
            staging,
            pending: false,
        })
    }

    pub fn pending(&self) -> bool {
        self.pending
    }

    /// Shrink `src` on the GPU and start a copy into the staging texture. Does not wait for the GPU.
    pub fn kick(&mut self, src: &ID3D11Texture2D) -> Result<()> {
        self.blt.blit(src, &self.dst)?;
        // SAFETY: both textures belong to this device with identical size and format.
        unsafe { self.gpu_context.CopyResource(&self.staging, &self.dst) };
        self.pending = true;
        Ok(())
    }

    /// Read the last kick if the GPU has finished, reusing `reuse` when provided to avoid allocations.
    pub fn try_take(&mut self, reuse: Option<Vec<u8>>) -> Option<(u32, u32, Vec<u8>)> {
        if !self.pending {
            return None;
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: staging is a CPU-readable BGRA texture created by this sampler.
        let mapped_ok = unsafe {
            self.gpu_context.Map(
                &self.staging,
                0,
                D3D11_MAP_READ,
                D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                Some(&mut mapped),
            )
        };
        match mapped_ok {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => return None,
            Err(_) => {
                self.pending = false;
                return None;
            }
        }
        let packed = pack_bgra(&mapped, self.dst_w, self.dst_h, reuse);
        // SAFETY: Map succeeded above.
        unsafe { self.gpu_context.Unmap(&self.staging, 0) };
        self.pending = false;
        packed.map(|bgra| (self.dst_w, self.dst_h, bgra))
    }
}

fn pack_bgra(
    mapped: &D3D11_MAPPED_SUBRESOURCE,
    w: u32,
    h: u32,
    reuse: Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    let pitch = mapped.RowPitch;
    if w < 2 || h < 2 || pitch < w.saturating_mul(4) || mapped.pData.is_null() {
        return None;
    }
    let row = (w * 4) as usize;
    let total = row * h as usize;
    let mut bgra = reuse.unwrap_or_default();
    bgra.resize(total, 0);
    // SAFETY: Map returned a pointer to at least pitch * h bytes.
    unsafe {
        let src = mapped.pData.cast::<u8>();
        if pitch as usize == row {
            std::ptr::copy_nonoverlapping(src, bgra.as_mut_ptr(), total);
        } else {
            for y in 0..h as usize {
                std::ptr::copy_nonoverlapping(
                    src.add(y * pitch as usize),
                    bgra[y * row..].as_mut_ptr(),
                    row,
                );
            }
        }
    }
    Some(bgra)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampler_downscales_bgra_on_gpu() {
        // GitHub-hosted Windows runners have no D3D11 video device, so this check only runs on a real GPU.
        let Ok(gpu) = super::gpu::for_window(None, 0) else {
            eprintln!("skipping GPU sampler test: no D3D11 video device");
            return;
        };
        let (sw, sh) = (2560u32, 1440u32);
        let src = gpu::texture(&gpu.device, sw, sh, DXGI_FORMAT_B8G8R8A8_UNORM).expect("src");
        // Paint a dark combat panel with a white health bar inside the Apex health ROI and verify
        // the GPU downscale preserves it accurately.
        let mut pixels = vec![20u8; (sw * sh * 4) as usize];
        for y in 1315..1330 {
            for x in 140..440 {
                let i = ((y * sw + x) * 4) as usize;
                pixels[i] = 235;
                pixels[i + 1] = 235;
                pixels[i + 2] = 235;
                pixels[i + 3] = 255;
            }
        }
        // SAFETY: `pixels` holds `sw * sh * 4` BGRA bytes matching `src`.
        unsafe {
            gpu.context
                .UpdateSubresource(&src, 0, None, pixels.as_ptr().cast(), sw * 4, 0);
        }
        let mut sampler = Sampler::new(&gpu, sw, sh, 1280, 720).expect("sampler");
        sampler.kick(&src).expect("kick");
        // SAFETY: flush so the staging copy can complete before the wait loop.
        unsafe { gpu.context.Flush() };
        let mut got = None;
        for _ in 0..50 {
            if let Some(frame) = sampler.try_take(None) {
                got = Some(frame);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (w, h, bgra) = got.expect("GPU sample");
        assert_eq!((w, h, bgra.len()), (1280, 720, 1280 * 720 * 4));
        let sample = crate::detect::match_detect::SampleFrame {
            width: w,
            height: h,
            bgra,
        };
        let roi = crate::detect::match_detect::Roi {
            x0: 0.05,
            y0: 0.90,
            x1: 0.18,
            y1: 0.95,
        };
        assert!(
            crate::detect::match_detect::health_bar_present(&sample, roi),
            "GPU-downscaled white health bar must pass health_bar_present"
        );
    }
}
