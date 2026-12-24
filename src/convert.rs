//! GPU BGRA -> NV12 plus downscale in one video-processor blit. Nothing touches the CPU.

use crate::gpu::{self, Gpu};
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use windows::core::{Interface, Result};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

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

    /// Convert `src` (BGRA, capture size) into the NV12 `dst` slot texture.
    pub fn convert(&mut self, src: &ID3D11Texture2D, dst: &ID3D11Texture2D) -> Result<()> {
        let out = self.output_view(dst)?;
        let input = match self.input_view(src) {
            Ok(v) => v,
            Err(_) => {
                // Fallback: one extra GPU-side copy into a texture we created ourselves.
                if self.staging.is_none() {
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
