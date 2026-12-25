//! GPU BGRA -> NV12 plus downscale in one video-processor blit. Nothing touches the CPU.
//! Apex detection uses a second blit that shrinks BGRA on the GPU before a small CPU readback.

use crate::gpu::{self, Gpu};
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use windows::core::{Interface, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;

fn set_source_rect(
    context: &ID3D11VideoContext,
    processor: &ID3D11VideoProcessor,
    rect: Option<RECT>,
) {
    // SAFETY: processor belongs to this context; a missing rect restores the full input frame.
    unsafe {
        match rect {
            Some(r) => context.VideoProcessorSetStreamSourceRect(processor, 0, true, Some(&r)),
            None => {
                context.VideoProcessorSetStreamSourceRect(processor, 0, false, None::<*const RECT>)
            }
        }
    }
}

pub struct Converter {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    gpu_device: ID3D11Device,
    gpu_context: ID3D11DeviceContext,
    src_w: u32,
    src_h: u32,
    // Views are keyed by texture pointer; the capture pool recycles a few textures forever.
    in_views: HashMap<usize, ID3D11VideoProcessorInputView>,
    out_views: HashMap<usize, ID3D11VideoProcessorOutputView>,
    /// Only used if the capture texture cannot be a processor input directly.
    staging: Option<ID3D11Texture2D>,
}

impl Converter {
    pub fn new(gpu: &Gpu, src_w: u32, src_h: u32, out_w: u32, out_h: u32) -> Result<Self> {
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
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                ..Default::default()
            };
            let enumerator = device.CreateVideoProcessorEnumerator(&desc)?;
            let processor = device.CreateVideoProcessor(&enumerator, 0)?;
            // Bit layout of D3D11_VIDEO_PROCESSOR_COLOR_SPACE: Usage:1 RGB_Range:1 YCbCr_Matrix:1
            // xvYCC:1 Nominal_Range:2. Input is full-range RGB; output is BT.709, limited range 16-235,
            // which matches the colour tags we put on the encoder output type.
            let rgb_full = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            let bt709_limited = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: (1 << 2) | (1 << 4),
            };
            context.VideoProcessorSetStreamColorSpace(&processor, 0, &rgb_full);
            context.VideoProcessorSetOutputColorSpace(&processor, &bt709_limited);
            Ok(Self {
                device,
                context,
                enumerator,
                processor,
                gpu_device: gpu.device.clone(),
                gpu_context: gpu.context.clone(),
                src_w,
                src_h,
                in_views: HashMap::new(),
                out_views: HashMap::new(),
                staging: None,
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
        // SAFETY: as above.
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

    /// Convert `src` (BGRA) into the NV12 `dst` slot. `crop` selects a sub-rectangle of `src`.
    pub fn convert(
        &mut self,
        src: &ID3D11Texture2D,
        dst: &ID3D11Texture2D,
        crop: Option<RECT>,
    ) -> Result<()> {
        let out = self.output_view(dst)?;
        let input = match self.input_view(src) {
            Ok(v) => v,
            Err(_) => {
                // Fallback: one extra GPU-side copy into a texture we created ourselves.
                if self.staging.is_none() {
                    crate::util::log("capture: desktop texture needs a GPU copy before convert");
                    self.staging = Some(gpu::texture(
                        &self.gpu_device,
                        self.src_w,
                        self.src_h,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                    )?);
                }
                let staging = self
                    .staging
                    .clone()
                    .ok_or_else(windows::core::Error::empty)?;
                // SAFETY: both textures are on this device with identical size/format.
                unsafe { self.gpu_context.CopyResource(&staging, src) };
                self.input_view(&staging)?
            }
        };
        set_source_rect(&self.context, &self.processor, crop);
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

/// GPU downscale of the capture frame to a small BGRA image for 1 Hz HUD checks.
/// The capture thread kicks a copy, then reads it later with DO_NOT_WAIT so Map never stalls encoding.
pub struct Sampler {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    gpu_device: ID3D11Device,
    gpu_context: ID3D11DeviceContext,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    in_views: HashMap<usize, ID3D11VideoProcessorInputView>,
    out_view: ID3D11VideoProcessorOutputView,
    dst: ID3D11Texture2D,
    staging: ID3D11Texture2D,
    fallback: Option<ID3D11Texture2D>,
    pending: bool,
}

impl Sampler {
    pub fn new(gpu: &Gpu, src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Result<Self> {
        // SAFETY: descriptor and colour-space values are fully initialised.
        unsafe {
            let device: ID3D11VideoDevice = gpu.device.cast()?;
            let context: ID3D11VideoContext = gpu.context.cast()?;
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputWidth: src_w,
                InputHeight: src_h,
                OutputWidth: dst_w,
                OutputHeight: dst_h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                ..Default::default()
            };
            let enumerator = device.CreateVideoProcessorEnumerator(&desc)?;
            let processor = device.CreateVideoProcessor(&enumerator, 0)?;
            let rgb_full = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            context.VideoProcessorSetStreamColorSpace(&processor, 0, &rgb_full);
            context.VideoProcessorSetOutputColorSpace(&processor, &rgb_full);
            let dst = gpu::texture(&gpu.device, dst_w, dst_h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
            let staging = gpu::staging(&gpu.device, dst_w, dst_h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
            let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut out_view = None;
            device.CreateVideoProcessorOutputView(
                &dst,
                &enumerator,
                &view_desc,
                Some(&mut out_view),
            )?;
            Ok(Self {
                device,
                context,
                enumerator,
                processor,
                gpu_device: gpu.device.clone(),
                gpu_context: gpu.context.clone(),
                src_w,
                src_h,
                dst_w,
                dst_h,
                in_views: HashMap::new(),
                out_view: out_view.ok_or_else(windows::core::Error::empty)?,
                dst,
                staging,
                fallback: None,
                pending: false,
            })
        }
    }

    pub fn pending(&self) -> bool {
        self.pending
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

    /// Shrink `src` on the GPU and start a copy into the staging texture. Does not wait for the GPU.
    pub fn kick(&mut self, src: &ID3D11Texture2D, crop: Option<RECT>) -> Result<()> {
        let input = match self.input_view(src) {
            Ok(v) => v,
            Err(_) => {
                if self.fallback.is_none() {
                    self.fallback = Some(gpu::texture(
                        &self.gpu_device,
                        self.src_w,
                        self.src_h,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                    )?);
                }
                let fallback = self
                    .fallback
                    .clone()
                    .ok_or_else(windows::core::Error::empty)?;
                // SAFETY: both textures are on this device with identical size/format.
                unsafe { self.gpu_context.CopyResource(&fallback, src) };
                self.input_view(&fallback)?
            }
        };
        set_source_rect(&self.context, &self.processor, crop);
        // SAFETY: the stream owns one reference to the input view, released right after the blit.
        unsafe {
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(input)),
                ..Default::default()
            };
            let blit = self.context.VideoProcessorBlt(
                &self.processor,
                &self.out_view,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            blit?;
            self.gpu_context.CopyResource(&self.staging, &self.dst);
        }
        self.pending = true;
        Ok(())
    }

    /// Read the last kick if the GPU has finished. Returns None while the copy is still in flight.
    pub fn try_take(&mut self) -> Option<(u32, u32, Vec<u8>)> {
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
        let packed = pack_bgra(&mapped, self.dst_w, self.dst_h);
        // SAFETY: Map succeeded above.
        unsafe { self.gpu_context.Unmap(&self.staging, 0) };
        self.pending = false;
        packed.map(|bgra| (self.dst_w, self.dst_h, bgra))
    }
}

fn pack_bgra(mapped: &D3D11_MAPPED_SUBRESOURCE, w: u32, h: u32) -> Option<Vec<u8>> {
    let pitch = mapped.RowPitch;
    if w < 2 || h < 2 || pitch < w.saturating_mul(4) || mapped.pData.is_null() {
        return None;
    }
    let row = (w * 4) as usize;
    let mut bgra = vec![0u8; row * h as usize];
    // SAFETY: Map returned a pointer to at least pitch * h bytes.
    unsafe {
        let src = mapped.pData.cast::<u8>();
        for y in 0..h as usize {
            std::ptr::copy_nonoverlapping(
                src.add(y * pitch as usize),
                bgra[y * row..].as_mut_ptr(),
                row,
            );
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
        let Ok(gpu) = crate::gpu::primary(Some(-3)) else {
            eprintln!("skipping GPU sampler test: no D3D11 video device");
            return;
        };
        let src = gpu::texture(&gpu.device, 2560, 1440, DXGI_FORMAT_B8G8R8A8_UNORM).expect("src");
        let mut sampler = Sampler::new(&gpu, 2560, 1440, 1280, 720).expect("sampler");
        sampler.kick(&src, None).expect("kick");
        // SAFETY: flush so the staging copy can complete before the wait loop.
        unsafe { gpu.context.Flush() };
        let mut got = None;
        for _ in 0..50 {
            if let Some(frame) = sampler.try_take() {
                got = Some(frame);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (w, h, bgra) = got.expect("GPU sample");
        assert_eq!((w, h, bgra.len()), (1280, 720, 1280 * 720 * 4));
    }
}
