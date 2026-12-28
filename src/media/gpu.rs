use windows::core::{Interface, Result};
use windows::Win32::Foundation::{HMODULE, HWND, LUID, POINT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{
    MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTOPRIMARY,
};

/// Marks a COM object as safe to move between threads. Only used for objects documented as free-threaded
/// (D3D11 device with multithread protection on, textures, Media Foundation attribute stores).
#[derive(Clone)]
pub struct Sendable<T>(pub T);
// SAFETY: see the type's documentation; every use site is one of those object kinds.
unsafe impl<T> Send for Sendable<T> {}
unsafe impl<T> Sync for Sendable<T> {}

/// The output slot textures shared by capture (writes) and encoder (reads), handed back through a free list.
pub struct Slots(pub Vec<ID3D11Texture2D>);
// SAFETY: textures are free-threaded; access is serialised by the free-list protocol.
unsafe impl Send for Slots {}
unsafe impl Sync for Slots {}

pub struct Gpu {
    pub name: String,
    pub luid: LUID,
    pub monitor: HMONITOR,
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

/// Device on the adapter that drives the target monitor (the right one on hybrid laptops).
// SAFETY: the device has multithread protection enabled; the immediate context is only used by the capture thread.
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

pub fn for_window(hwnd: Option<isize>, gpu_priority: i32) -> Result<Gpu> {
    // SAFETY: all pointers are valid locals; enumeration stops at the first error.
    unsafe {
        let monitor = match hwnd {
            Some(h) => MonitorFromWindow(HWND(h as *mut _), MONITOR_DEFAULTTONEAREST),
            None => MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY),
        };
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        for adapter in (0..).map_while(|i| factory.EnumAdapters1(i).ok()) {
            for output in (0..).map_while(|i| adapter.EnumOutputs(i).ok()) {
                let desc = output.GetDesc()?;
                if desc.Monitor != monitor {
                    continue;
                }
                let info = adapter.GetDesc1()?;
                let (mut device, mut context) = (None, None);
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )?;
                let device: ID3D11Device = device.ok_or_else(windows::core::Error::empty)?;
                // The capture thread and the encoder's internal threads share this device.
                let _ = device
                    .cast::<ID3D11Multithread>()?
                    .SetMultithreadProtected(true);
                // -7..=7, default 0 (Windows normal GPU scheduling priority).
                let p = gpu_priority.clamp(-7, 7);
                let dxgi: IDXGIDevice = device.cast()?;
                if p != 0 {
                    let _ = dxgi.SetGPUThreadPriority(p);
                }
                if let Ok(dxgi1) = dxgi.cast::<IDXGIDevice1>() {
                    let _ = dxgi1.SetMaximumFrameLatency(1);
                }
                return Ok(Gpu {
                    name: String::from_utf16_lossy(&info.Description)
                        .trim_end_matches('\0')
                        .to_string(),
                    luid: info.AdapterLuid,
                    monitor,
                    device,
                    context: context.ok_or_else(windows::core::Error::empty)?,
                });
            }
        }
        Err(windows::core::Error::from_hresult(DXGI_ERROR_NOT_FOUND))
    }
}

pub fn texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        ..Default::default()
    };
    let mut out = None;
    // SAFETY: desc and out are valid for the call.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut out))? };
    out.ok_or_else(windows::core::Error::empty)
}

/// CPU-readable copy of a GPU texture. Used only for the small Apex detection sample.
pub fn staging(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..Default::default()
    };
    let mut out = None;
    // SAFETY: desc and out are valid for the call.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut out))? };
    out.ok_or_else(windows::core::Error::empty)
}
