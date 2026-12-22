//! Grabbing monitors that are in HDR mode.
//!
//! GDI's BitBlt doesn't understand an HDR desktop, so with HDR on its snips come out
//! blown-out white. For those monitors Marq reads the real HDR image through DXGI
//! desktop duplication (half-float scRGB, the same source Windows' own Snipping Tool
//! uses) and tone-maps it to a normal picture (see tone.rs). Monitors not in HDR, and
//! anything that fails here, keep using BitBlt.

use windows::core::Interface;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

use crate::tone;

/// Windows' default "SDR content brightness", if it can't be read.
const DEFAULT_WHITE_NITS: f32 = 200.0;

/// A monitor showing HDR right now.
pub struct HdrOutput {
    pub rect: RECT,
    adapter: IDXGIAdapter1,
    output: IDXGIOutput6,
    white_nits: f32,
}

/// Every attached monitor in HDR mode (upright only: rotated ones use BitBlt).
pub fn hdr_outputs() -> Vec<HdrOutput> {
    let mut out = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return out };
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            i += 1;
            let mut j = 0;
            while let Ok(output) = adapter.EnumOutputs(j) {
                j += 1;
                let Ok(o6) = output.cast::<IDXGIOutput6>() else { continue };
                let Ok(d) = o6.GetDesc1() else { continue };
                let hdr = d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                let upright = d.Rotation == DXGI_MODE_ROTATION_IDENTITY || d.Rotation == DXGI_MODE_ROTATION_UNSPECIFIED;
                if hdr && upright && d.AttachedToDesktop.as_bool() {
                    out.push(HdrOutput {
                        rect: d.DesktopCoordinates,
                        adapter: adapter.clone(),
                        output: o6,
                        white_nits: sdr_white_nits(&d.DeviceName),
                    });
                }
            }
        }
    }
    out
}

/// Names like "\\.\DISPLAY1", compared up to their terminating NUL.
fn same_name(a: &[u16; 32], b: &[u16; 32]) -> bool {
    let end = |s: &[u16; 32]| s.iter().position(|&c| c == 0).unwrap_or(32);
    a[..end(a)] == b[..end(b)]
}

/// The "SDR content brightness" slider for this monitor, in nits.
fn sdr_white_nits(gdi_name: &[u16; 32]) -> f32 {
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) != ERROR_SUCCESS {
            return DEFAULT_WHITE_NITS;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None) != ERROR_SUCCESS {
            return DEFAULT_WHITE_NITS;
        }
        for p in &paths[..(np as usize).min(paths.len())] {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            src.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: p.sourceInfo.adapterId,
                id: p.sourceInfo.id,
            };
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 || !same_name(&src.viewGdiDeviceName, gdi_name) {
                continue;
            }
            let mut level = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: p.targetInfo.adapterId,
                    id: p.targetInfo.id,
                },
                SDRWhiteLevel: 0,
            };
            if DisplayConfigGetDeviceInfo(&mut level.header) == 0 && level.SDRWhiteLevel > 0 {
                // In thousandths of 80 nits.
                return level.SDRWhiteLevel as f32 / 1000.0 * 80.0;
            }
        }
    }
    DEFAULT_WHITE_NITS
}

/// A live view of one HDR monitor.
pub struct Capture {
    pub rect: RECT,
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    size: (usize, usize),
    have_frame: bool,
    white_nits: f32,
    lut: Option<Vec<u8>>,
    /// Keep the brightness mapping from the first frame (scrolling capture: every
    /// frame must look the same to line up).
    pub fixed_lut: bool,
}

impl Capture {
    pub fn new(o: &HdrOutput) -> Option<Capture> {
        unsafe {
            let (mut dev, mut ctx) = (None, None);
            D3D11CreateDevice(
                &o.adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )
            .ok()?;
            let (dev, ctx) = (dev?, ctx?);
            let dupl = o.output.DuplicateOutput1(&dev, 0, &[DXGI_FORMAT_R16G16B16A16_FLOAT]).ok()?;
            Some(Capture {
                rect: o.rect,
                dev,
                ctx,
                dupl,
                staging: None,
                size: (0, 0),
                have_frame: false,
                white_nits: o.white_nits,
                lut: None,
                fixed_lut: false,
            })
        }
    }

    /// Pick up the newest desktop image, waiting up to `wait_ms` for one. If nothing
    /// changed, the last one still stands. False if there's no image at all.
    pub fn refresh(&mut self, wait_ms: u32) -> bool {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            match self.dupl.AcquireNextFrame(wait_ms, &mut info, &mut res) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return self.have_frame,
                Err(_) => return false,
            }
            let copied = self.copy_frame(res);
            let _ = self.dupl.ReleaseFrame();
            if copied {
                self.have_frame = true;
            }
            self.have_frame
        }
    }

    unsafe fn copy_frame(&mut self, res: Option<IDXGIResource>) -> bool {
        unsafe {
            let Some(tex) = res.and_then(|r| r.cast::<ID3D11Texture2D>().ok()) else { return false };
            if self.staging.is_none() {
                let mut d = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut d);
                d.MipLevels = 1;
                d.ArraySize = 1;
                d.SampleDesc = DXGI_SAMPLE_DESC { Count: 1, Quality: 0 };
                d.Usage = D3D11_USAGE_STAGING;
                d.BindFlags = 0;
                d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                d.MiscFlags = 0;
                let mut staging = None;
                if self.dev.CreateTexture2D(&d, None, Some(&mut staging)).is_err() {
                    return false;
                }
                self.staging = staging;
                self.size = (d.Width as usize, d.Height as usize);
            }
            let Some(staging) = self.staging.as_ref() else { return false };
            self.ctx.CopyResource(staging, &tex);
            true
        }
    }

    /// Read the part of `r` (screen coordinates) on this monitor as normal BGRA pixels,
    /// row by row: `row(y, pixels)` with y counted from the top of the clipped part.
    /// Returns the clipped rectangle, or None if nothing could be read.
    pub fn read(&mut self, r: RECT, mut row: impl FnMut(usize, &[u32])) -> Option<RECT> {
        if !self.have_frame {
            return None;
        }
        let m = self.rect;
        let c = RECT { left: r.left.max(m.left), top: r.top.max(m.top), right: r.right.min(m.right), bottom: r.bottom.min(m.bottom) };
        if c.right <= c.left || c.bottom <= c.top {
            return None;
        }
        let (tw, th) = self.size;
        let (x0, y0) = ((c.left - m.left) as usize, (c.top - m.top) as usize);
        let (w, h) = ((c.right - c.left) as usize, (c.bottom - c.top) as usize);
        if x0 + w > tw || y0 + h > th {
            return None;
        }
        unsafe {
            let staging = self.staging.as_ref()?;
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map)).ok()?;
            let pitch = map.RowPitch as usize;
            let base = map.pData as *const u8;
            let line = |y: usize| std::slice::from_raw_parts(base.add(y * pitch) as *const u16, tw * 4);
            if self.lut.is_none() || !self.fixed_lut {
                // How bright the brightest part of the whole monitor is decides the mapping.
                let mut peak = 0u16;
                for y in 0..th {
                    peak = peak.max(tone::peak_bits(line(y)));
                }
                if peak == 0 {
                    // An all-black frame: the image isn't really there yet.
                    self.ctx.Unmap(staging, 0);
                    return None;
                }
                self.lut = Some(tone::build_lut(self.white_nits, peak));
            }
            let lut = self.lut.as_deref().unwrap_or(&[]);
            let mut buf = vec![0u32; w];
            for y in 0..h {
                let src = &line(y0 + y)[x0 * 4..(x0 + w) * 4];
                tone::convert_row(src, &mut buf, lut);
                row(y, &buf);
            }
            self.ctx.Unmap(staging, 0);
        }
        Some(c)
    }
}

/// Paint every HDR monitor's real image over a BitBlt grab of the desktop.
/// `px`: the grab, `w`×`h`, whose top-left is `origin` in screen coordinates.
pub fn fix_desktop(px: &mut [u32], w: i32, h: i32, origin: (i32, i32)) {
    let whole = RECT { left: origin.0, top: origin.1, right: origin.0 + w, bottom: origin.1 + h };
    for o in hdr_outputs() {
        let Some(mut cap) = Capture::new(&o) else { continue };
        // The first image comes straight away; allow a little time just in case.
        if !(0..3).any(|_| cap.refresh(100)) {
            continue;
        }
        // Where this monitor sits in the grab (the same clipping `read` does).
        let (dx, dy) = ((o.rect.left.max(whole.left) - origin.0) as usize, (o.rect.top.max(whole.top) - origin.1) as usize);
        let _ = cap.read(whole, |y, r| {
            let start = (dy + y) * w as usize + dx;
            if let Some(dst) = px.get_mut(start..start + r.len()) {
                dst.copy_from_slice(r);
            }
        });
    }
}
