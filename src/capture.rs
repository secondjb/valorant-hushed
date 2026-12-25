use std::slice;
use std::time::Instant;

use anyhow::{bail, Context};
use windows::core::Interface;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{HMODULE, S_OK};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter, IDXGIDevice, IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication,
    IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, HMONITOR, MONITORINFO, MONITORINFOEXW,
    MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

use crate::frame::{Frame, FrameSource};

const CANONICAL_WIDTH: u32 = 1920;
const CANONICAL_HEIGHT: u32 = 1080;
const DEFAULT_ACQUIRE_TIMEOUT_MS: u32 = 50;

/// Canonical 1080p HUD ROI packed into a single staging atlas.
/// `banners (690, 122, 1230, 304)` is completely contained inside `center (420, 120, 1500, 900)`,
/// so 7 non-overlapping copies cover 100% of `HudDetector::analyze()`.
#[derive(Clone, Copy)]
struct AtlasRoi {
    x1: u32,
    y1: u32,
    x2: u32,
    y2: u32,
    dst_x: u32,
    dst_y: u32,
}

impl AtlasRoi {
    const fn w(self) -> u32 {
        self.x2 - self.x1
    }

    const fn h(self) -> u32 {
        self.y2 - self.y1
    }
}

const ATLAS_W_1080: u32 = 1080;
const ATLAS_H_1080: u32 = 1100;

const PACKED_ROIS: [AtlasRoi; 7] = [
    AtlasRoi { x1: 420, y1: 120, x2: 1500, y2: 900, dst_x: 0, dst_y: 0 },     // center (1080x780)
    AtlasRoi { x1: 1514, y1: 298, x2: 1896, y2: 618, dst_x: 0, dst_y: 780 },  // killed_by (382x320)
    AtlasRoi { x1: 38, y1: 48, x2: 362, y2: 362, dst_x: 382, dst_y: 780 },    // minimap (324x314)
    AtlasRoi { x1: 568, y1: 1004, x2: 712, y2: 1066, dst_x: 706, dst_y: 780 },// alive_hud (144x62)
    AtlasRoi { x1: 898, y1: 14, x2: 1022, y2: 82, dst_x: 850, dst_y: 780 },   // top_timer (124x68)
    AtlasRoi { x1: 1850, y1: 26, x2: 1888, y2: 64, dst_x: 974, dst_y: 780 },  // buy_menu_x (38x38)
    AtlasRoi { x1: 116, y1: 848, x2: 278, y2: 878, dst_x: 706, dst_y: 850 },  // spectator (162x30)
];

/// Fast FP16 -> linear 14-bit -> sRGB 8-bit lookup tables.
/// Total memory: 128 KB + 16 KB = 144 KB. Eliminates `f16_to_f32` and `powf()` from the hot loop.
pub(crate) struct Fp16Lut {
    fp16_to_lin14: Box<[u16; 65536]>,
    lin14_to_srgb: Box<[u8; 16385]>,
}

impl Fp16Lut {
    pub(crate) fn new(sdr_white_scale: f32) -> Self {
        let scale = normalize_sdr_white_scale(sdr_white_scale);
        let mut fp16_to_lin14 = vec![0u16; 65536].into_boxed_slice();
        for bits in 0u32..=65535 {
            let lin = sanitize_scrgb(f16_to_f32(bits as u16), scale);
            fp16_to_lin14[bits as usize] = (lin * 16383.0).round() as u16;
        }
        let mut lin14_to_srgb = vec![0u8; 16385].into_boxed_slice();
        for i in 0u32..=16384 {
            let lin = (i as f32) / 16383.0;
            lin14_to_srgb[i as usize] = linear01_to_srgb_u8(lin);
        }
        Self {
            fp16_to_lin14: fp16_to_lin14.try_into().unwrap(),
            lin14_to_srgb: lin14_to_srgb.try_into().unwrap(),
        }
    }

    #[inline]
    pub(crate) fn tonemap_u16(&self, bits: u16) -> u8 {
        self.lin14_to_srgb[self.fp16_to_lin14[bits as usize] as usize]
    }

    #[inline]
    pub(crate) fn tonemap_avg4(&self, p0: u16, p1: u16, p2: u16, p3: u16) -> u8 {
        let sum = u32::from(self.fp16_to_lin14[p0 as usize])
            + u32::from(self.fp16_to_lin14[p1 as usize])
            + u32::from(self.fp16_to_lin14[p2 as usize])
            + u32::from(self.fp16_to_lin14[p3 as usize]);
        let avg = ((sum + 2) >> 2) as usize;
        self.lin14_to_srgb[avg]
    }
}

/// Converts an IEEE-754 binary16 (half-precision) bit pattern into `f32`.
/// Handles normal numbers, subnormals, signed zero, infinities, and NaNs.
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1F);
    let mant = u32::from(bits & 0x03FF);

    let f32_bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // Subnormal binary16 -> normalized binary32.
            let mut m = mant;
            let mut e = -14i32;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03FF;
            sign | (((e + 127) as u32) << 23) | (m << 13)
        }
    } else if exp == 31 {
        // Infinity or NaN.
        sign | 0x7F80_0000 | (mant << 13)
    } else {
        // Normal number.
        sign | ((exp + 112) << 23) | (mant << 13)
    };

    f32::from_bits(f32_bits)
}

#[inline]
fn normalize_sdr_white_scale(sdr_white_scale: f32) -> f32 {
    if sdr_white_scale.is_finite() && (0.5..=20.0).contains(&sdr_white_scale) {
        sdr_white_scale
    } else {
        1.0
    }
}

#[inline]
fn sanitize_scrgb(raw: f32, sdr_white_scale: f32) -> f32 {
    if raw.is_nan() || raw <= 0.0 {
        0.0
    } else if raw.is_infinite() {
        1.0
    } else {
        let scale = normalize_sdr_white_scale(sdr_white_scale);
        let scaled = raw / scale;
        if scaled >= 1.0 {
            // Clamp HDR specular peaks above SDR white (1.0 after dividing by sdr_white_scale)
            // so SDR colors remain faithful and highlights never overflow.
            1.0
        } else {
            scaled
        }
    }
}

#[inline]
fn linear01_to_srgb_u8(c: f32) -> u8 {
    let clamped = c.clamp(0.0, 1.0);
    let srgb = if clamped <= 0.0031308 {
        12.92 * clamped
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0).round().clamp(0.0, 255.0) as u8
}

#[inline]
fn linear_to_srgb_u8(raw: f32, sdr_white_scale: f32) -> u8 {
    linear01_to_srgb_u8(sanitize_scrgb(raw, sdr_white_scale))
}

/// Converts a tightly packed linear scRGB FP16 RGBA buffer (`[R, G, B, A]` per
/// pixel as `u16` bits) to SDR 8-bit `BGRA` (`[B, G, R, 255]`), dividing linear
/// scRGB values by `sdr_white_scale` (from `DISPLAYCONFIG_SDR_WHITE_LEVEL / 1000.0`).
pub fn tonemap_fp16_to_bgra8_with_sdr_white(
    fp16_rgba: &[u16],
    width: u32,
    height: u32,
    sdr_white_scale: f32,
) -> Vec<u8> {
    let pixel_count = (width as usize).saturating_mul(height as usize);
    let required_u16 = pixel_count.saturating_mul(4);
    assert!(
        fp16_rgba.len() >= required_u16,
        "fp16_rgba buffer too small: got {} u16s, need {} for {}x{}",
        fp16_rgba.len(),
        required_u16,
        width,
        height
    );

    let scale = normalize_sdr_white_scale(sdr_white_scale);
    let mut out = Vec::with_capacity(required_u16);
    for px in fp16_rgba[..required_u16].chunks_exact(4) {
        let r = linear_to_srgb_u8(f16_to_f32(px[0]), scale);
        let g = linear_to_srgb_u8(f16_to_f32(px[1]), scale);
        let b = linear_to_srgb_u8(f16_to_f32(px[2]), scale);
        out.extend_from_slice(&[b, g, r, 255]);
    }
    out
}

/// Converts a tightly packed linear scRGB FP16 RGBA buffer assuming `sdr_white_scale = 1.0`.
pub fn tonemap_fp16_to_bgra8(fp16_rgba: &[u16], width: u32, height: u32) -> Vec<u8> {
    tonemap_fp16_to_bgra8_with_sdr_white(fp16_rgba, width, height, 1.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcquireOutcome {
    FrameReady,
    TimeoutReuseLast,
    AccessLostReacquire,
    Fatal,
}

/// Classifies the `HRESULT` returned by `IDXGIOutputDuplication::AcquireNextFrame`.
pub fn classify_acquire_hresult(hr: i32) -> AcquireOutcome {
    if hr == S_OK.0 {
        AcquireOutcome::FrameReady
    } else if hr == DXGI_ERROR_WAIT_TIMEOUT.0 {
        AcquireOutcome::TimeoutReuseLast
    } else if hr == DXGI_ERROR_ACCESS_LOST.0 || hr == DXGI_ERROR_INVALID_CALL.0 {
        AcquireOutcome::AccessLostReacquire
    } else {
        AcquireOutcome::Fatal
    }
}

#[derive(Debug, Clone)]
pub struct OutputDiag {
    pub index: u32,
    pub device_name: String,
    pub attached_to_desktop: bool,
    pub rect: (i32, i32, i32, i32),
    pub is_foreground_monitor: bool,
    pub sdr_white_level: Option<u32>,
    pub sdr_white_scale: Option<f32>,
}

#[derive(Debug, Clone)]
pub struct Fp16Stats {
    pub sample_count: usize,
    pub min: f32,
    pub p10: f32,
    pub p50: f32,
    pub p90: f32,
    pub p99: f32,
    pub max: f32,
    pub gt1_frac: f32,
    pub neg_frac: f32,
    pub nan_count: usize,
}

#[derive(Debug, Clone)]
pub struct CaptureSnapshot {
    pub frame: Frame,
    pub adapter_name: String,
    pub outputs: Vec<OutputDiag>,
    pub selected_output_index: u32,
    pub raw_width: u32,
    pub raw_height: u32,
    pub format: DXGI_FORMAT,
    pub fp16_stats: Option<Fp16Stats>,
    pub sdr_white_scale_used: Option<f32>,
}

pub fn format_dxgi_format(fmt: DXGI_FORMAT) -> String {
    if fmt == DXGI_FORMAT_B8G8R8A8_UNORM {
        "DXGI_FORMAT_B8G8R8A8_UNORM".to_string()
    } else if fmt == DXGI_FORMAT_R16G16B16A16_FLOAT {
        "DXGI_FORMAT_R16G16B16A16_FLOAT".to_string()
    } else {
        format!("DXGI_FORMAT({})", fmt.0)
    }
}

fn wide_zstr_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn query_sdr_white_levels() -> Vec<(String, u32, f32)> {
    let mut results = Vec::new();
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    // SAFETY: Valid pointers for GetDisplayConfigBufferSizes.
    if unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) }
        != windows::Win32::Foundation::ERROR_SUCCESS
    {
        return results;
    }

    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    // SAFETY: Buffers sized by GetDisplayConfigBufferSizes.
    if unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    } != windows::Win32::Foundation::ERROR_SUCCESS
    {
        return results;
    }

    for path in &paths[..path_count as usize] {
        let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        src_name.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        };
        // SAFETY: Header type and size match struct.
        let src_ok = unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) } == 0;
        let gdi_name = if src_ok {
            wide_zstr_to_string(&src_name.viewGdiDeviceName)
        } else {
            String::new()
        };

        let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
        white.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
            size: std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        };
        // SAFETY: Header type and size match struct.
        let white_ok = unsafe { DisplayConfigGetDeviceInfo(&mut white.header) } == 0;
        if white_ok && !gdi_name.is_empty() {
            let level = white.SDRWhiteLevel;
            results.push((gdi_name, level, level as f32 / 1000.0));
        }
    }

    results
}

fn foreground_monitor_name() -> Option<(HMONITOR, String)> {
    // SAFETY: Standard Win32 monitor query on foreground window.
    unsafe {
        let hwnd = GetForegroundWindow();
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY);
        if hmon.0.is_null() {
            return None;
        }
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut _).as_bool() {
            Some((hmon, wide_zstr_to_string(&info.szDevice)))
        } else {
            None
        }
    }
}

fn compute_fp16_stats(raw_bytes: &[u8], row_pitch: usize, width: u32, height: u32) -> Fp16Stats {
    let mut vals: Vec<f32> = Vec::new();
    let mut gt1 = 0usize;
    let mut neg = 0usize;
    let mut nans = 0usize;
    let mut min_v = f32::INFINITY;
    let mut max_v = f32::NEG_INFINITY;

    let step_y = ((height / 135).max(1)) as usize;
    let step_x = ((width / 240).max(1)) as usize;

    for y in (0..height as usize).step_by(step_y) {
        let row_start = y * row_pitch;
        let row = &raw_bytes[row_start..row_start + (width as usize) * 8];
        for x in (0..width as usize).step_by(step_x) {
            let off = x * 8;
            for c in 0..3 {
                let bits = u16::from_ne_bytes([row[off + c * 2], row[off + c * 2 + 1]]);
                let v = f16_to_f32(bits);
                if v.is_nan() {
                    nans += 1;
                    continue;
                }
                if v < 0.0 {
                    neg += 1;
                }
                if v > 1.0 {
                    gt1 += 1;
                }
                if v < min_v {
                    min_v = v;
                }
                if v > max_v {
                    max_v = v;
                }
                vals.push(v);
            }
        }
    }

    let n = vals.len();
    if n == 0 {
        return Fp16Stats {
            sample_count: 0,
            min: 0.0,
            p10: 0.0,
            p50: 0.0,
            p90: 0.0,
            p99: 0.0,
            max: 0.0,
            gt1_frac: 0.0,
            neg_frac: 0.0,
            nan_count: nans,
        };
    }

    vals.sort_by(|a, b| a.total_cmp(b));
    let pct = |p: f32| -> f32 {
        let idx = ((n - 1) as f32 * p).round() as usize;
        vals[idx.min(n - 1)]
    };

    Fp16Stats {
        sample_count: n,
        min: min_v,
        p10: pct(0.10),
        p50: pct(0.50),
        p90: pct(0.90),
        p99: pct(0.99),
        max: max_v,
        gt1_frac: gt1 as f32 / n as f32,
        neg_frac: neg as f32 / n as f32,
        nan_count: nans,
    }
}

/// Live DXGI Desktop Duplication capture supporting dynamic HDR (FP16 scRGB) and
/// SDR (`B8G8R8A8_UNORM`) desktop surfaces, normalized to canonical `1920x1080` BGRA8.
///
/// Field order ensures child COM interfaces (`duplication`, `staging`) are released
/// before `context` and `device` on `Drop`.
pub struct DxgiCapture {
    duplication: Option<IDXGIOutputDuplication>,
    staging: Option<ID3D11Texture2D>,
    staging_desc: Option<(u32, u32, DXGI_FORMAT)>,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    has_valid_frame: bool,
    start_instant: Instant,
    acquire_timeout_ms: u32,
    selected_output_index: u32,
    sdr_white_scale: f32,
    fp16_lut: Fp16Lut,
}

// SAFETY: `DxgiCapture` owns its D3D11/DXGI interfaces exclusively and only uses
// them through `&mut self` (single-threaded access at a time).
unsafe impl Send for DxgiCapture {}

impl DxgiCapture {
    pub fn new() -> anyhow::Result<Self> {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;

        // SAFETY: Valid pointers and flags for creating a hardware D3D11 device.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice failed")?;
        }

        let device = device.context("D3D11CreateDevice returned null device")?;
        let context = context.context("D3D11CreateDevice returned null immediate context")?;

        let mut capture = Self {
            duplication: None,
            staging: None,
            staging_desc: None,
            context,
            device,
            has_valid_frame: false,
            start_instant: Instant::now(),
            acquire_timeout_ms: DEFAULT_ACQUIRE_TIMEOUT_MS,
            selected_output_index: 0,
            sdr_white_scale: 1.0,
            fp16_lut: Fp16Lut::new(1.0),
        };
        capture.reacquire()?;
        Ok(capture)
    }

    pub fn capture_snapshot(&mut self) -> anyhow::Result<CaptureSnapshot> {
        let dxgi_device: IDXGIDevice = self
            .device
            .cast()
            .context("failed to query IDXGIDevice from D3D11 device")?;
        // SAFETY: Valid DXGI device interface.
        let adapter: IDXGIAdapter = unsafe {
            dxgi_device
                .GetAdapter()
                .context("IDXGIDevice::GetAdapter failed")?
        };
        let adapter_name = unsafe {
            adapter
                .GetDesc()
                .map(|d| wide_zstr_to_string(&d.Description))
                .unwrap_or_else(|_| "<unknown>".to_string())
        };
        let fg_mon = foreground_monitor_name();
        let sdr_levels = query_sdr_white_levels();

        let mut outputs = Vec::new();
        let mut idx = 0u32;
        while let Ok(output) = unsafe { adapter.EnumOutputs(idx) } {
            if let Ok(desc) = unsafe { output.GetDesc() } {
                let device_name = wide_zstr_to_string(&desc.DeviceName);
                let is_fg = fg_mon
                    .as_ref()
                    .is_some_and(|(hmon, name)| *hmon == desc.Monitor || name == &device_name);
                let white_entry = sdr_levels.iter().find(|(n, _, _)| n == &device_name);
                outputs.push(OutputDiag {
                    index: idx,
                    device_name,
                    attached_to_desktop: desc.AttachedToDesktop.as_bool(),
                    rect: (
                        desc.DesktopCoordinates.left,
                        desc.DesktopCoordinates.top,
                        desc.DesktopCoordinates.right,
                        desc.DesktopCoordinates.bottom,
                    ),
                    is_foreground_monitor: is_fg,
                    sdr_white_level: white_entry.map(|(_, l, _)| *l),
                    sdr_white_scale: white_entry.map(|(_, _, s)| *s),
                });
            }
            idx += 1;
        }

        let Some(duplication) = self.duplication.clone() else {
            bail!("duplication not initialized");
        };

        let mut acquired = false;
        let mut staging_info = None;
        for _ in 0..20 {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            let acquire_res = unsafe { duplication.AcquireNextFrame(250, &mut frame_info, &mut resource) };
            let hr = match acquire_res {
                Ok(()) => S_OK.0,
                Err(ref err) => err.code().0,
            };
            match classify_acquire_hresult(hr) {
                AcquireOutcome::TimeoutReuseLast => continue,
                AcquireOutcome::AccessLostReacquire => {
                    self.reacquire()?;
                    continue;
                }
                AcquireOutcome::Fatal => {
                    if let Err(err) = acquire_res {
                        return Err(err).context("AcquireNextFrame failed in snapshot");
                    }
                    bail!("AcquireNextFrame failed in snapshot: 0x{hr:08X}");
                }
                AcquireOutcome::FrameReady => {
                    let resource = resource.context("AcquireNextFrame returned null resource")?;
                    let src_tex: ID3D11Texture2D = resource.cast()?;
                    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe { src_tex.GetDesc(&mut src_desc) };
                    let staging = self.create_temp_staging(
                        src_desc.Width,
                        src_desc.Height,
                        src_desc.Format,
                    )?;
                    unsafe { self.context.CopyResource(&staging, &src_tex) };
                    let _ = unsafe { duplication.ReleaseFrame() };
                    if frame_info.LastPresentTime == 0 {
                        continue;
                    }
                    staging_info = Some((staging, src_desc.Width, src_desc.Height, src_desc.Format));
                    acquired = true;
                    break;
                }
            }
        }

        if !acquired {
            bail!("timed out waiting for a live desktop frame");
        }

        let (staging, width, height, format) = staging_info.unwrap();
        let fp16_stats = if format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                self.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .context("Map failed for FP16 stats")?;
            }
            let row_pitch = mapped.RowPitch as usize;
            let total_bytes = row_pitch * (height as usize);
            let raw_bytes = unsafe { slice::from_raw_parts(mapped.pData as *const u8, total_bytes) };
            let stats = compute_fp16_stats(raw_bytes, row_pitch, width, height);
            unsafe { self.context.Unmap(&staging, 0) };
            Some(stats)
        } else {
            None
        };

        let timestamp_sec = self.start_instant.elapsed().as_secs_f64();
        let frame = self.read_staging_to_1080p(&staging, width, height, format, timestamp_sec)?;

        Ok(CaptureSnapshot {
            frame,
            adapter_name,
            outputs,
            selected_output_index: self.selected_output_index,
            raw_width: width,
            raw_height: height,
            format,
            fp16_stats,
            sdr_white_scale_used: (format == DXGI_FORMAT_R16G16B16A16_FLOAT)
                .then_some(self.sdr_white_scale),
        })
    }

    fn reacquire(&mut self) -> anyhow::Result<()> {
        // Release old duplication and staging texture before acquiring a fresh one.
        self.duplication = None;
        self.staging = None;
        self.staging_desc = None;

        let dxgi_device: IDXGIDevice = self
            .device
            .cast()
            .context("failed to query IDXGIDevice from D3D11 device")?;
        // SAFETY: Valid DXGI device interface.
        let adapter: IDXGIAdapter = unsafe {
            dxgi_device
                .GetAdapter()
                .context("IDXGIDevice::GetAdapter failed")?
        };

        let fg_mon = foreground_monitor_name();
        let mut fallback: Option<(u32, IDXGIOutput, String)> = None;
        let mut selected: Option<(u32, IDXGIOutput, String)> = None;
        let mut idx = 0u32;
        // SAFETY: Enumerates DXGI outputs until DXGI_ERROR_NOT_FOUND.
        while let Ok(candidate) = unsafe { adapter.EnumOutputs(idx) } {
            if let Ok(desc) = unsafe { candidate.GetDesc() } {
                let device_name = wide_zstr_to_string(&desc.DeviceName);
                let attached = desc.AttachedToDesktop.as_bool();
                if attached && fallback.is_none() {
                    fallback = Some((idx, candidate.clone(), device_name.clone()));
                }
                if attached
                    && fg_mon
                        .as_ref()
                        .is_some_and(|(hmon, name)| *hmon == desc.Monitor || name == &device_name)
                {
                    selected = Some((idx, candidate, device_name));
                    break;
                }
            }
            idx += 1;
        }

        let (output_idx, output, device_name) = match selected.or(fallback) {
            Some(entry) => entry,
            None => {
                // SAFETY: Primary output index 0 fallback.
                let out = unsafe {
                    adapter
                        .EnumOutputs(0)
                        .context("IDXGIAdapter::EnumOutputs(0) failed")?
                };
                let name = unsafe {
                    out.GetDesc()
                        .map(|d| wide_zstr_to_string(&d.DeviceName))
                        .unwrap_or_default()
                };
                (0, out, name)
            }
        };

        let sdr_levels = query_sdr_white_levels();
        self.sdr_white_scale = sdr_levels
            .iter()
            .find(|(n, _, _)| n == &device_name)
            .map(|(_, _, s)| normalize_sdr_white_scale(*s))
            .unwrap_or(1.0);
        self.fp16_lut = Fp16Lut::new(self.sdr_white_scale);
        self.selected_output_index = output_idx;

        let supported_formats = [DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM];
        let duplication = match output.cast::<IDXGIOutput5>() {
            Ok(output5) => {
                // SAFETY: `supported_formats` slice is valid for the duration of the call.
                match unsafe { output5.DuplicateOutput1(&self.device, 0, &supported_formats) } {
                    Ok(dupl) => dupl,
                    Err(_) => fallback_duplicate_output(&output, &self.device)?,
                }
            }
            Err(_) => fallback_duplicate_output(&output, &self.device)?,
        };

        self.duplication = Some(duplication);
        Ok(())
    }

    fn create_temp_staging(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> anyhow::Result<ID3D11Texture2D> {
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
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };

        let mut staging: Option<ID3D11Texture2D> = None;
        // SAFETY: Valid `D3D11_TEXTURE2D_DESC` and output pointer.
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .context("ID3D11Device::CreateTexture2D (staging) failed")?;
        }
        staging.context("CreateTexture2D returned null staging texture")
    }

    fn ensure_staging(
        &mut self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> anyhow::Result<ID3D11Texture2D> {
        if let Some(tex) = &self.staging {
            if self.staging_desc == Some((width, height, format)) {
                return Ok(tex.clone());
            }
        }

        let staging = self.create_temp_staging(width, height, format)?;
        self.staging = Some(staging.clone());
        self.staging_desc = Some((width, height, format));
        Ok(staging)
    }

    fn read_atlas_into_1080p(
        &self,
        staging: &ID3D11Texture2D,
        src_w: u32,
        src_h: u32,
        format: DXGI_FORMAT,
        buf: &mut Frame,
    ) -> anyhow::Result<()> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` is a CPU-readable staging texture owned by `self`.
        unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("ID3D11DeviceContext::Map failed")?;
        }

        let res = (|| -> anyhow::Result<()> {
            let row_pitch = mapped.RowPitch as usize;
            let data_ptr = mapped.pData as *const u8;
            if data_ptr.is_null() {
                bail!("mapped staging texture returned null pointer");
            }

            let out_w = CANONICAL_WIDTH as usize;

            if src_w == CANONICAL_WIDTH * 2 && src_h == CANONICAL_HEIGHT * 2 {
                let atlas_h = (ATLAS_H_1080 * 2) as usize;
                let total_bytes = row_pitch
                    .checked_mul(atlas_h)
                    .context("staging buffer size overflow")?;
                let raw_bytes = unsafe { slice::from_raw_parts(data_ptr, total_bytes) };

                if format == DXGI_FORMAT_B8G8R8A8_UNORM {
                    for roi in PACKED_ROIS {
                        let sx_w = roi.w() as usize;
                        let sy_h = roi.h() as usize;
                        let ax_byte = (roi.dst_x * 2) as usize * 4;
                        let ay_base = (roi.dst_y * 2) as usize;
                        for oy in 0..sy_h {
                            let row0 = (ay_base + oy * 2) * row_pitch + ax_byte;
                            let row1 = row0 + row_pitch;
                            let dst_row =
                                ((roi.y1 as usize) + oy) * out_w * 4 + (roi.x1 as usize) * 4;
                            for ox in 0..sx_w {
                                let sx = ox * 8;
                                let dst = dst_row + ox * 4;
                                for c in 0..4 {
                                    let sum = u32::from(raw_bytes[row0 + sx + c])
                                        + u32::from(raw_bytes[row0 + sx + 4 + c])
                                        + u32::from(raw_bytes[row1 + sx + c])
                                        + u32::from(raw_bytes[row1 + sx + 4 + c]);
                                    buf.bgra[dst + c] = ((sum + 2) / 4) as u8;
                                }
                            }
                        }
                    }
                    Ok(())
                } else if format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                    for roi in PACKED_ROIS {
                        let sx_w = roi.w() as usize;
                        let sy_h = roi.h() as usize;
                        let ax_byte = (roi.dst_x * 2) as usize * 8;
                        let ay_base = (roi.dst_y * 2) as usize;
                        for oy in 0..sy_h {
                            let r0_start = (ay_base + oy * 2) * row_pitch + ax_byte;
                            let r1_start = (ay_base + oy * 2 + 1) * row_pitch + ax_byte;
                            let row0 = &raw_bytes[r0_start..r0_start + sx_w * 16];
                            let row1 = &raw_bytes[r1_start..r1_start + sx_w * 16];
                            let dst_row =
                                ((roi.y1 as usize) + oy) * out_w * 4 + (roi.x1 as usize) * 4;
                            for ox in 0..sx_w {
                                let sx = ox * 16;
                                let r00 = u16::from_ne_bytes([row0[sx], row0[sx + 1]]);
                                let g00 = u16::from_ne_bytes([row0[sx + 2], row0[sx + 3]]);
                                let b00 = u16::from_ne_bytes([row0[sx + 4], row0[sx + 5]]);
                                let r10 = u16::from_ne_bytes([row0[sx + 8], row0[sx + 9]]);
                                let g10 = u16::from_ne_bytes([row0[sx + 10], row0[sx + 11]]);
                                let b10 = u16::from_ne_bytes([row0[sx + 12], row0[sx + 13]]);
                                let r01 = u16::from_ne_bytes([row1[sx], row1[sx + 1]]);
                                let g01 = u16::from_ne_bytes([row1[sx + 2], row1[sx + 3]]);
                                let b01 = u16::from_ne_bytes([row1[sx + 4], row1[sx + 5]]);
                                let r11 = u16::from_ne_bytes([row1[sx + 8], row1[sx + 9]]);
                                let g11 = u16::from_ne_bytes([row1[sx + 10], row1[sx + 11]]);
                                let b11 = u16::from_ne_bytes([row1[sx + 12], row1[sx + 13]]);

                                let dst = dst_row + ox * 4;
                                buf.bgra[dst] = self.fp16_lut.tonemap_avg4(b00, b10, b01, b11);
                                buf.bgra[dst + 1] = self.fp16_lut.tonemap_avg4(g00, g10, g01, g11);
                                buf.bgra[dst + 2] = self.fp16_lut.tonemap_avg4(r00, r10, r01, r11);
                                buf.bgra[dst + 3] = 255;
                            }
                        }
                    }
                    Ok(())
                } else {
                    bail!("unsupported DXGI desktop format: {:?}", format);
                }
            } else if src_w == CANONICAL_WIDTH && src_h == CANONICAL_HEIGHT {
                let total_bytes = row_pitch
                    .checked_mul(ATLAS_H_1080 as usize)
                    .context("staging buffer size overflow")?;
                let raw_bytes = unsafe { slice::from_raw_parts(data_ptr, total_bytes) };

                if format == DXGI_FORMAT_B8G8R8A8_UNORM {
                    for roi in PACKED_ROIS {
                        let sx_w = roi.w() as usize;
                        let sy_h = roi.h() as usize;
                        let row_bytes = sx_w * 4;
                        let ax_byte = (roi.dst_x as usize) * 4;
                        let ay_base = roi.dst_y as usize;
                        for oy in 0..sy_h {
                            let src_start = (ay_base + oy) * row_pitch + ax_byte;
                            let dst_start =
                                ((roi.y1 as usize) + oy) * out_w * 4 + (roi.x1 as usize) * 4;
                            buf.bgra[dst_start..dst_start + row_bytes]
                                .copy_from_slice(&raw_bytes[src_start..src_start + row_bytes]);
                        }
                    }
                    Ok(())
                } else if format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                    for roi in PACKED_ROIS {
                        let sx_w = roi.w() as usize;
                        let sy_h = roi.h() as usize;
                        let ax_byte = (roi.dst_x as usize) * 8;
                        let ay_base = roi.dst_y as usize;
                        for oy in 0..sy_h {
                            let r_start = (ay_base + oy) * row_pitch + ax_byte;
                            let row = &raw_bytes[r_start..r_start + sx_w * 8];
                            let dst_row =
                                ((roi.y1 as usize) + oy) * out_w * 4 + (roi.x1 as usize) * 4;
                            for ox in 0..sx_w {
                                let sx = ox * 8;
                                let r = u16::from_ne_bytes([row[sx], row[sx + 1]]);
                                let g = u16::from_ne_bytes([row[sx + 2], row[sx + 3]]);
                                let b = u16::from_ne_bytes([row[sx + 4], row[sx + 5]]);
                                let dst = dst_row + ox * 4;
                                buf.bgra[dst] = self.fp16_lut.tonemap_u16(b);
                                buf.bgra[dst + 1] = self.fp16_lut.tonemap_u16(g);
                                buf.bgra[dst + 2] = self.fp16_lut.tonemap_u16(r);
                                buf.bgra[dst + 3] = 255;
                            }
                        }
                    }
                    Ok(())
                } else {
                    bail!("unsupported DXGI desktop format: {:?}", format);
                }
            } else {
                bail!("unexpected source resolution {src_w}x{src_h} for ROI copy");
            }
        })();

        // SAFETY: Matches the successful `Map` call above.
        unsafe {
            self.context.Unmap(staging, 0);
        }
        res
    }

    fn read_staging_to_1080p(
        &self,
        staging: &ID3D11Texture2D,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        timestamp_sec: f64,
    ) -> anyhow::Result<Frame> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` is a CPU-readable staging texture owned by `self`.
        unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("ID3D11DeviceContext::Map failed")?;
        }

        let result = (|| -> anyhow::Result<Frame> {
            let row_pitch = mapped.RowPitch as usize;
            let data_ptr = mapped.pData as *const u8;
            if data_ptr.is_null() {
                bail!("mapped staging texture returned null pointer");
            }
            let total_bytes = row_pitch
                .checked_mul(height as usize)
                .context("staging buffer size overflow")?;
            // SAFETY: Valid mapped subresource covering `row_pitch * height` bytes.
            let raw_bytes = unsafe { slice::from_raw_parts(data_ptr, total_bytes) };

            if format == DXGI_FORMAT_B8G8R8A8_UNORM {
                if width == CANONICAL_WIDTH * 2 && height == CANONICAL_HEIGHT * 2 {
                    Ok(downsample_bgra8_4k_to_1080p(raw_bytes, row_pitch, timestamp_sec))
                } else {
                    let row_bytes = (width as usize) * 4;
                    let mut bgra = Vec::with_capacity(row_bytes * (height as usize));
                    for y in 0..(height as usize) {
                        let start = y * row_pitch;
                        bgra.extend_from_slice(&raw_bytes[start..start + row_bytes]);
                    }
                    let frame = Frame {
                        width,
                        height,
                        bgra,
                        timestamp_sec,
                    };
                    Ok(frame.downsample_to_1080p())
                }
            } else if format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                if width == CANONICAL_WIDTH * 2 && height == CANONICAL_HEIGHT * 2 {
                    Ok(tonemap_and_downsample_fp16_4k_to_1080p(
                        raw_bytes,
                        row_pitch,
                        self.sdr_white_scale,
                        timestamp_sec,
                    ))
                } else {
                    let row_u16s = (width as usize) * 4;
                    let row_bytes = row_u16s * 2;
                    let mut packed = Vec::with_capacity(row_u16s * (height as usize));
                    for y in 0..(height as usize) {
                        let start = y * row_pitch;
                        let row = &raw_bytes[start..start + row_bytes];
                        for chunk in row.chunks_exact(2) {
                            packed.push(u16::from_ne_bytes([chunk[0], chunk[1]]));
                        }
                    }
                    let bgra = tonemap_fp16_to_bgra8_with_sdr_white(
                        &packed,
                        width,
                        height,
                        self.sdr_white_scale,
                    );
                    let frame = Frame {
                        width,
                        height,
                        bgra,
                        timestamp_sec,
                    };
                    Ok(frame.downsample_to_1080p())
                }
            } else {
                bail!("unsupported DXGI desktop format: {:?}", format);
            }
        })();

        // SAFETY: Matches the successful `Map` call above.
        unsafe {
            self.context.Unmap(staging, 0);
        }

        result
    }

    fn try_acquire_into(&mut self, buf: &mut Frame, timestamp_sec: f64) -> anyhow::Result<AcquireStep> {
        let Some(duplication) = self.duplication.clone() else {
            return Ok(AcquireStep::NeedsReacquire);
        };

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;

        // SAFETY: Valid output pointers for `AcquireNextFrame`.
        let acquire_res = unsafe {
            duplication.AcquireNextFrame(self.acquire_timeout_ms, &mut frame_info, &mut resource)
        };

        let hr = match acquire_res {
            Ok(()) => S_OK.0,
            Err(ref err) => err.code().0,
        };

        match classify_acquire_hresult(hr) {
            AcquireOutcome::TimeoutReuseLast => {
                if self.has_valid_frame {
                    buf.timestamp_sec = timestamp_sec;
                    return Ok(AcquireStep::Frame(true));
                }
                return Ok(AcquireStep::Frame(false));
            }
            AcquireOutcome::AccessLostReacquire => {
                return Ok(AcquireStep::NeedsReacquire);
            }
            AcquireOutcome::Fatal => {
                if let Err(err) = acquire_res {
                    return Err(err).context("AcquireNextFrame failed with fatal HRESULT");
                }
                bail!("AcquireNextFrame failed with HRESULT 0x{hr:08X}");
            }
            AcquireOutcome::FrameReady => {}
        }

        // Ignore cursor/metadata-only updates (including the initial zeroed frame right after attach).
        if frame_info.LastPresentTime == 0 {
            // SAFETY: Releases the frame acquired above.
            let _ = unsafe { duplication.ReleaseFrame() };
            if self.has_valid_frame {
                buf.timestamp_sec = timestamp_sec;
                return Ok(AcquireStep::Frame(true));
            }
            return Ok(AcquireStep::Frame(false));
        }

        let mut atlas_job: Option<(ID3D11Texture2D, u32, u32, DXGI_FORMAT)> = None;
        let mut fallback_job: Option<(ID3D11Texture2D, u32, u32, DXGI_FORMAT)> = None;

        let copy_res = (|| -> anyhow::Result<()> {
            let resource = resource.context("AcquireNextFrame returned null resource")?;
            let src_tex: ID3D11Texture2D = resource
                .cast()
                .context("failed to cast desktop resource to ID3D11Texture2D")?;

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: Valid descriptor pointer.
            unsafe {
                src_tex.GetDesc(&mut src_desc);
            }

            let is_4k = src_desc.Width == CANONICAL_WIDTH * 2
                && src_desc.Height == CANONICAL_HEIGHT * 2;
            let is_1080p =
                src_desc.Width == CANONICAL_WIDTH && src_desc.Height == CANONICAL_HEIGHT;

            if is_4k || is_1080p {
                let scale = if is_4k { 2u32 } else { 1u32 };
                let staging = self.ensure_staging(
                    ATLAS_W_1080 * scale,
                    ATLAS_H_1080 * scale,
                    src_desc.Format,
                )?;

                for roi in PACKED_ROIS {
                    let src_box = D3D11_BOX {
                        left: roi.x1 * scale,
                        top: roi.y1 * scale,
                        front: 0,
                        right: roi.x2 * scale,
                        bottom: roi.y2 * scale,
                        back: 1,
                    };
                    // SAFETY: `src_box` lies within `src_tex` and fits non-overlappingly in `staging`.
                    unsafe {
                        self.context.CopySubresourceRegion(
                            &staging,
                            0,
                            roi.dst_x * scale,
                            roi.dst_y * scale,
                            0,
                            &src_tex,
                            0,
                            Some(&src_box),
                        );
                    }
                }
                atlas_job = Some((staging, src_desc.Width, src_desc.Height, src_desc.Format));
                Ok(())
            } else {
                // Fallback for non-1080p/non-4K desktop resolutions.
                let staging = self.create_temp_staging(
                    src_desc.Width,
                    src_desc.Height,
                    src_desc.Format,
                )?;
                unsafe {
                    self.context.CopyResource(&staging, &src_tex);
                }
                fallback_job = Some((staging, src_desc.Width, src_desc.Height, src_desc.Format));
                Ok(())
            }
        })();

        // Release the DXGI frame immediately after queueing GPU copies so DWM/Valorant is never blocked.
        // SAFETY: Releases the frame acquired above.
        let release_res = unsafe { duplication.ReleaseFrame() };
        if let Err(err) = release_res {
            if classify_acquire_hresult(err.code().0) == AcquireOutcome::AccessLostReacquire {
                return Ok(AcquireStep::NeedsReacquire);
            }
        }

        copy_res?;

        if let Some((staging, width, height, format)) = atlas_job {
            ensure_canonical_buf(buf, timestamp_sec);
            self.read_atlas_into_1080p(&staging, width, height, format, buf)?;
        } else if let Some((staging, width, height, format)) = fallback_job {
            *buf = self.read_staging_to_1080p(&staging, width, height, format, timestamp_sec)?;
        }

        buf.timestamp_sec = timestamp_sec;
        self.has_valid_frame = true;
        Ok(AcquireStep::Frame(true))
    }
}

fn ensure_canonical_buf(buf: &mut Frame, timestamp_sec: f64) {
    let needed = (CANONICAL_WIDTH as usize) * (CANONICAL_HEIGHT as usize) * 4;
    if buf.width != CANONICAL_WIDTH || buf.height != CANONICAL_HEIGHT || buf.bgra.len() != needed {
        buf.width = CANONICAL_WIDTH;
        buf.height = CANONICAL_HEIGHT;
        buf.bgra.resize(needed, 0);
    }
    buf.timestamp_sec = timestamp_sec;
}

enum AcquireStep {
    Frame(bool),
    NeedsReacquire,
}

fn fallback_duplicate_output(
    output: &IDXGIOutput,
    device: &ID3D11Device,
) -> anyhow::Result<IDXGIOutputDuplication> {
    let output1: IDXGIOutput1 = output
        .cast()
        .context("failed to query IDXGIOutput1 from primary output")?;
    // SAFETY: Valid D3D11 device reference.
    unsafe {
        output1
            .DuplicateOutput(device)
            .context("IDXGIOutput1::DuplicateOutput failed")
    }
}

fn downsample_bgra8_4k_to_1080p(raw_bytes: &[u8], row_pitch: usize, timestamp_sec: f64) -> Frame {
    let out_w = CANONICAL_WIDTH as usize;
    let out_h = CANONICAL_HEIGHT as usize;
    let mut out = vec![0u8; out_w * out_h * 4];

    for oy in 0..out_h {
        let row0 = (oy * 2) * row_pitch;
        let row1 = row0 + row_pitch;
        let dst_row = oy * out_w * 4;

        for ox in 0..out_w {
            let sx = ox * 8;
            let dst = dst_row + ox * 4;
            for c in 0..4 {
                let sum = u32::from(raw_bytes[row0 + sx + c])
                    + u32::from(raw_bytes[row0 + sx + 4 + c])
                    + u32::from(raw_bytes[row1 + sx + c])
                    + u32::from(raw_bytes[row1 + sx + 4 + c]);
                out[dst + c] = ((sum + 2) / 4) as u8;
            }
        }
    }

    Frame {
        width: CANONICAL_WIDTH,
        height: CANONICAL_HEIGHT,
        bgra: out,
        timestamp_sec,
    }
}

#[inline]
fn read_fp16_rgb_sanitized(row: &[u8], byte_offset: usize, sdr_white_scale: f32) -> (f32, f32, f32) {
    let r = u16::from_ne_bytes([row[byte_offset], row[byte_offset + 1]]);
    let g = u16::from_ne_bytes([row[byte_offset + 2], row[byte_offset + 3]]);
    let b = u16::from_ne_bytes([row[byte_offset + 4], row[byte_offset + 5]]);
    (
        sanitize_scrgb(f16_to_f32(r), sdr_white_scale),
        sanitize_scrgb(f16_to_f32(g), sdr_white_scale),
        sanitize_scrgb(f16_to_f32(b), sdr_white_scale),
    )
}

fn tonemap_and_downsample_fp16_4k_to_1080p(
    raw_bytes: &[u8],
    row_pitch: usize,
    sdr_white_scale: f32,
    timestamp_sec: f64,
) -> Frame {
    let scale = normalize_sdr_white_scale(sdr_white_scale);
    let out_w = CANONICAL_WIDTH as usize;
    let out_h = CANONICAL_HEIGHT as usize;
    let mut out = vec![0u8; out_w * out_h * 4];

    for oy in 0..out_h {
        let row0_start = (oy * 2) * row_pitch;
        let row1_start = row0_start + row_pitch;
        let row0 = &raw_bytes[row0_start..row0_start + row_pitch];
        let row1 = &raw_bytes[row1_start..row1_start + row_pitch];
        let dst_row = oy * out_w * 4;

        for ox in 0..out_w {
            let sx = ox * 16; // 2 FP16 RGBA pixels = 16 bytes
            let (r00, g00, b00) = read_fp16_rgb_sanitized(row0, sx, scale);
            let (r10, g10, b10) = read_fp16_rgb_sanitized(row0, sx + 8, scale);
            let (r01, g01, b01) = read_fp16_rgb_sanitized(row1, sx, scale);
            let (r11, g11, b11) = read_fp16_rgb_sanitized(row1, sx + 8, scale);

            let r = (r00 + r10 + r01 + r11) * 0.25;
            let g = (g00 + g10 + g01 + g11) * 0.25;
            let b = (b00 + b10 + b01 + b11) * 0.25;

            let dst = dst_row + ox * 4;
            out[dst] = linear01_to_srgb_u8(b);
            out[dst + 1] = linear01_to_srgb_u8(g);
            out[dst + 2] = linear01_to_srgb_u8(r);
            out[dst + 3] = 255;
        }
    }

    Frame {
        width: CANONICAL_WIDTH,
        height: CANONICAL_HEIGHT,
        bgra: out,
        timestamp_sec,
    }
}

impl FrameSource for DxgiCapture {
    fn next_frame(&mut self) -> anyhow::Result<Option<Frame>> {
        let mut buf = Frame {
            width: 0,
            height: 0,
            bgra: Vec::new(),
            timestamp_sec: 0.0,
        };
        if self.next_frame_into(&mut buf)? {
            Ok(Some(buf))
        } else {
            Ok(None)
        }
    }

    fn next_frame_into(&mut self, buf: &mut Frame) -> anyhow::Result<bool> {
        let timestamp_sec = self.start_instant.elapsed().as_secs_f64();

        match self.try_acquire_into(buf, timestamp_sec)? {
            AcquireStep::Frame(ok) => Ok(ok),
            AcquireStep::NeedsReacquire => {
                if self.reacquire().is_err() {
                    if self.has_valid_frame {
                        buf.timestamp_sec = timestamp_sec;
                        return Ok(true);
                    }
                    return Ok(false);
                }
                match self.try_acquire_into(buf, timestamp_sec)? {
                    AcquireStep::Frame(ok) => Ok(ok),
                    AcquireStep::NeedsReacquire => {
                        if self.has_valid_frame {
                            buf.timestamp_sec = timestamp_sec;
                            Ok(true)
                        } else {
                            Ok(false)
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP16_ZERO: u16 = 0x0000;
    const FP16_ONE: u16 = 0x3C00;
    const FP16_QUARTER: u16 = 0x3400;
    const FP16_HALF: u16 = 0x3800;
    const FP16_FOUR: u16 = 0x4400;
    const FP16_NEG_ONE: u16 = 0xBC00;
    const FP16_POS_INF: u16 = 0x7C00;
    const FP16_NEG_INF: u16 = 0xFC00;
    const FP16_NAN: u16 = 0x7E00;
    const FP16_MIN_SUBNORMAL: u16 = 0x0001;

    #[test]
    fn f16_to_f32_handles_normal_subnormal_inf_and_nan() {
        assert_eq!(f16_to_f32(FP16_ZERO), 0.0);
        assert_eq!(f16_to_f32(FP16_ONE), 1.0);
        assert_eq!(f16_to_f32(FP16_HALF), 0.5);
        assert_eq!(f16_to_f32(FP16_FOUR), 4.0);
        assert_eq!(f16_to_f32(FP16_NEG_ONE), -1.0);
        assert!(f16_to_f32(FP16_POS_INF).is_infinite() && f16_to_f32(FP16_POS_INF) > 0.0);
        assert!(f16_to_f32(FP16_NEG_INF).is_infinite() && f16_to_f32(FP16_NEG_INF) < 0.0);
        assert!(f16_to_f32(FP16_NAN).is_nan());
        let expected_sub = 2.0f32.powi(-24);
        assert!((f16_to_f32(FP16_MIN_SUBNORMAL) - expected_sub).abs() < 1e-12);
    }

    #[test]
    fn tonemap_fp16_to_bgra8_maps_black_sdr_white_hdr_peak_and_nan() {
        let pixels: Vec<u16> = vec![
            // (0,0): black
            FP16_ZERO, FP16_ZERO, FP16_ZERO, FP16_ONE,
            // (1,0): SDR white (1.0, 1.0, 1.0)
            FP16_ONE, FP16_ONE, FP16_ONE, FP16_ONE,
            // (2,0): distinct R, G, B -> verify BGRA ordering
            FP16_ONE, FP16_HALF, FP16_QUARTER, FP16_ONE,
            // (3,0): HDR peak (4.0, 4.0, 4.0)
            FP16_FOUR, FP16_FOUR, FP16_FOUR, FP16_ONE,
            // (4,0): negative, NaN, -inf
            FP16_NEG_ONE, FP16_NAN, FP16_NEG_INF, FP16_ONE,
        ];

        let bgra = tonemap_fp16_to_bgra8(&pixels, 5, 1);
        assert_eq!(bgra.len(), 5 * 4);

        // Black
        assert_eq!(&bgra[0..4], &[0, 0, 0, 255]);

        // SDR white -> >= 235 (255 with exact SDR white preservation)
        assert_eq!(bgra[7], 255);
        assert!(bgra[4] >= 235 && bgra[5] >= 235 && bgra[6] >= 235);
        assert_eq!(&bgra[4..8], &[255, 255, 255, 255]);

        // Distinct RGB (R=1.0, G=0.5, B=0.25) -> BGRA [b, g, r, 255]
        let b_ch = bgra[8];
        let g_ch = bgra[9];
        let r_ch = bgra[10];
        let a_ch = bgra[11];
        assert_eq!(a_ch, 255);
        assert!(b_ch < g_ch && g_ch < r_ch, "expected B < G < R, got [{b_ch}, {g_ch}, {r_ch}]");
        assert_eq!(r_ch, 255);

        // HDR peak -> clamped cleanly to <= 255
        assert_eq!(&bgra[12..16], &[255, 255, 255, 255]);

        // Negative / NaN / -inf -> 0 without panicking
        assert_eq!(&bgra[16..20], &[0, 0, 0, 255]);
    }

    #[test]
    fn tonemap_fp16_to_bgra8_with_sdr_white_scale() {
        // scRGB 3.0 = 0x4200, scRGB 0.642 ~= 0x3923 (0.64208984375), scRGB 12.0 = 0x4A00
        let fp16_three: u16 = 0x4200;
        let fp16_0642: u16 = 0x3923;
        let fp16_twelve: u16 = 0x4A00;
        let pixels: Vec<u16> = vec![
            // (0,0): black
            FP16_ZERO, FP16_ZERO, FP16_ZERO, FP16_ONE,
            // (1,0): mid-gray at 240 nits (0.642 / 3.0 = 0.214 -> sRGB ~127)
            fp16_0642, fp16_0642, fp16_0642, FP16_ONE,
            // (2,0): SDR white at 240 nits (3.0 / 3.0 = 1.0 -> 255)
            fp16_three, fp16_three, fp16_three, FP16_ONE,
            // (3,0): HDR specular peak (12.0 / 3.0 = 4.0 -> clamped to 255)
            fp16_twelve, fp16_twelve, fp16_twelve, FP16_ONE,
            // (4,0): invalid values
            FP16_NEG_ONE, FP16_NAN, FP16_POS_INF, FP16_ONE,
        ];

        let bgra = tonemap_fp16_to_bgra8_with_sdr_white(&pixels, 5, 1, 3.0);
        assert_eq!(&bgra[0..4], &[0, 0, 0, 255]);
        assert!(
            (124..=132).contains(&bgra[4])
                && bgra[4] == bgra[5]
                && bgra[5] == bgra[6]
                && bgra[7] == 255,
            "expected mid-gray ~127 for scRGB 0.642 at scale 3.0, got {:?}",
            &bgra[4..8]
        );
        assert_eq!(&bgra[8..12], &[255, 255, 255, 255]);
        assert_eq!(&bgra[12..16], &[255, 255, 255, 255]);
        assert_eq!(&bgra[16..20], &[255, 0, 0, 255]);

        // Invalid scale falls back safely to 1.0.
        assert_eq!(sanitize_scrgb(0.5, 0.0), 0.5);
        assert_eq!(sanitize_scrgb(0.5, f32::NAN), 0.5);
    }

    #[test]
    fn should_reacquire_on_access_lost_hresult() {
        assert_eq!(classify_acquire_hresult(S_OK.0), AcquireOutcome::FrameReady);
        assert_eq!(
            classify_acquire_hresult(0x887A_0027u32 as i32),
            AcquireOutcome::TimeoutReuseLast
        );
        assert_eq!(
            classify_acquire_hresult(DXGI_ERROR_WAIT_TIMEOUT.0),
            AcquireOutcome::TimeoutReuseLast
        );
        assert_eq!(
            classify_acquire_hresult(0x887A_0026u32 as i32),
            AcquireOutcome::AccessLostReacquire
        );
        assert_eq!(
            classify_acquire_hresult(DXGI_ERROR_ACCESS_LOST.0),
            AcquireOutcome::AccessLostReacquire
        );
        assert_eq!(
            classify_acquire_hresult(DXGI_ERROR_INVALID_CALL.0),
            AcquireOutcome::AccessLostReacquire
        );
        assert_eq!(
            classify_acquire_hresult(0x8000_4005u32 as i32), // E_FAIL
            AcquireOutcome::Fatal
        );
    }

    #[test]
    fn fp16_lut_matches_exact_tonemap_within_1_lsb() {
        let scales = [1.0f32, 2.5f32, 3.0f32];
        let samples: [u16; 7] = [
            FP16_ZERO,
            0x3923, // ~0.642 (mid-gray at 240 nits)
            FP16_HALF,
            FP16_ONE,
            FP16_FOUR,
            FP16_NEG_ONE,
            FP16_NAN,
        ];

        for scale in scales {
            let lut = Fp16Lut::new(scale);
            for &s in &samples {
                let px = [s, s, s, FP16_ONE];
                let exact = tonemap_fp16_to_bgra8_with_sdr_white(&px, 1, 1, scale)[0];
                let fast = lut.tonemap_u16(s);
                let diff = (i16::from(exact) - i16::from(fast)).abs();
                assert!(
                    diff <= 1,
                    "scale={scale} bits=0x{s:04X}: exact={exact}, fast={fast}, diff={diff}"
                );
            }
        }
    }

    #[test]
    fn packed_atlas_rois_fit_without_overlap() {
        for (i, a) in PACKED_ROIS.iter().enumerate() {
            let ax2 = a.dst_x + a.w();
            let ay2 = a.dst_y + a.h();
            assert!(
                ax2 <= ATLAS_W_1080 && ay2 <= ATLAS_H_1080,
                "ROI {i} exceeds atlas bounds: ({}, {})..({}, {}) > ({ATLAS_W_1080}, {ATLAS_H_1080})",
                a.dst_x, a.dst_y, ax2, ay2
            );
            for (j, b) in PACKED_ROIS.iter().enumerate().skip(i + 1) {
                let bx2 = b.dst_x + b.w();
                let by2 = b.dst_y + b.h();
                let overlaps =
                    a.dst_x < bx2 && ax2 > b.dst_x && a.dst_y < by2 && ay2 > b.dst_y;
                assert!(
                    !overlaps,
                    "ROI {i} ({}, {})..({}, {}) overlaps ROI {j} ({}, {})..({}, {})",
                    a.dst_x, a.dst_y, ax2, ay2, b.dst_x, b.dst_y, bx2, by2
                );
            }
        }

        // Verify `banners` (690, 122, 1230, 304) is completely covered by `center` (PACKED_ROIS[0]).
        let center = PACKED_ROIS[0];
        assert!(center.x1 <= 690 && center.y1 <= 122 && center.x2 >= 1230 && center.y2 >= 304);
    }
}
