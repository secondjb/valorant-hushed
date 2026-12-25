use std::slice;
use std::time::Instant;

use anyhow::{bail, Context};
use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, S_OK};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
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

use crate::frame::{Frame, FrameSource};

const CANONICAL_WIDTH: u32 = 1920;
const CANONICAL_HEIGHT: u32 = 1080;
const DEFAULT_ACQUIRE_TIMEOUT_MS: u32 = 50;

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
fn sanitize_scrgb(raw: f32) -> f32 {
    if raw.is_nan() || raw <= 0.0 {
        0.0
    } else if raw.is_infinite() || raw > 1.0 {
        // Clamp HDR specular peaks above SDR white (1.0 scRGB) so SDR colors
        // remain faithful (1.0 -> 255) and highlights never overflow.
        1.0
    } else {
        raw
    }
}

#[inline]
fn linear_to_srgb_u8(raw: f32) -> u8 {
    let c = sanitize_scrgb(raw);
    let srgb = if c <= 0.0031308 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Converts a tightly packed linear scRGB FP16 RGBA buffer (`[R, G, B, A]` per
/// pixel as `u16` bits) to SDR 8-bit `BGRA` (`[B, G, R, 255]`).
pub fn tonemap_fp16_to_bgra8(fp16_rgba: &[u16], width: u32, height: u32) -> Vec<u8> {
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

    let mut out = Vec::with_capacity(required_u16);
    for px in fp16_rgba[..required_u16].chunks_exact(4) {
        let r = linear_to_srgb_u8(f16_to_f32(px[0]));
        let g = linear_to_srgb_u8(f16_to_f32(px[1]));
        let b = linear_to_srgb_u8(f16_to_f32(px[2]));
        out.extend_from_slice(&[b, g, r, 255]);
    }
    out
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
    last_frame: Option<Frame>,
    start_instant: Instant,
    acquire_timeout_ms: u32,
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
            last_frame: None,
            start_instant: Instant::now(),
            acquire_timeout_ms: DEFAULT_ACQUIRE_TIMEOUT_MS,
        };
        capture.reacquire()?;
        Ok(capture)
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
        // SAFETY: Primary output index 0.
        let output: IDXGIOutput = unsafe {
            adapter
                .EnumOutputs(0)
                .context("IDXGIAdapter::EnumOutputs(0) failed")?
        };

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
        let staging = staging.context("CreateTexture2D returned null staging texture")?;
        self.staging = Some(staging.clone());
        self.staging_desc = Some((width, height, format));
        Ok(staging)
    }

    fn reuse_last_frame(&mut self, timestamp_sec: f64) -> Option<Frame> {
        self.last_frame.as_mut().map(|frame| {
            frame.timestamp_sec = timestamp_sec;
            frame.clone()
        })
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
                    let bgra = tonemap_fp16_to_bgra8(&packed, width, height);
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

    fn try_acquire_once(&mut self, timestamp_sec: f64) -> anyhow::Result<AcquireStep> {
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
                return Ok(AcquireStep::Frame(self.reuse_last_frame(timestamp_sec)));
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

        // If only cursor/metadata changed and we already have a frame, reuse it.
        if frame_info.LastPresentTime == 0 && self.last_frame.is_some() {
            // SAFETY: Releases the frame acquired above.
            let _ = unsafe { duplication.ReleaseFrame() };
            return Ok(AcquireStep::Frame(self.reuse_last_frame(timestamp_sec)));
        }

        let copy_res = (|| -> anyhow::Result<(ID3D11Texture2D, u32, u32, DXGI_FORMAT)> {
            let resource = resource.context("AcquireNextFrame returned null resource")?;
            let src_tex: ID3D11Texture2D = resource
                .cast()
                .context("failed to cast desktop resource to ID3D11Texture2D")?;

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: Valid descriptor pointer.
            unsafe {
                src_tex.GetDesc(&mut src_desc);
            }

            let staging = self.ensure_staging(src_desc.Width, src_desc.Height, src_desc.Format)?;
            // SAFETY: Both textures have matching dimensions and format.
            unsafe {
                self.context.CopyResource(&staging, &src_tex);
            }
            Ok((staging, src_desc.Width, src_desc.Height, src_desc.Format))
        })();

        // Release the DXGI frame promptly before CPU-side mapping/tonemapping.
        // SAFETY: Releases the frame acquired above.
        let release_res = unsafe { duplication.ReleaseFrame() };
        if let Err(err) = release_res {
            if classify_acquire_hresult(err.code().0) == AcquireOutcome::AccessLostReacquire {
                return Ok(AcquireStep::NeedsReacquire);
            }
        }

        let (staging, width, height, format) = copy_res?;
        let frame = self.read_staging_to_1080p(&staging, width, height, format, timestamp_sec)?;
        self.last_frame = Some(frame.clone());
        Ok(AcquireStep::Frame(Some(frame)))
    }
}

enum AcquireStep {
    Frame(Option<Frame>),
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
fn read_fp16_rgb_sanitized(row: &[u8], byte_offset: usize) -> (f32, f32, f32) {
    let r = u16::from_ne_bytes([row[byte_offset], row[byte_offset + 1]]);
    let g = u16::from_ne_bytes([row[byte_offset + 2], row[byte_offset + 3]]);
    let b = u16::from_ne_bytes([row[byte_offset + 4], row[byte_offset + 5]]);
    (
        sanitize_scrgb(f16_to_f32(r)),
        sanitize_scrgb(f16_to_f32(g)),
        sanitize_scrgb(f16_to_f32(b)),
    )
}

fn tonemap_and_downsample_fp16_4k_to_1080p(
    raw_bytes: &[u8],
    row_pitch: usize,
    timestamp_sec: f64,
) -> Frame {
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
            let (r00, g00, b00) = read_fp16_rgb_sanitized(row0, sx);
            let (r10, g10, b10) = read_fp16_rgb_sanitized(row0, sx + 8);
            let (r01, g01, b01) = read_fp16_rgb_sanitized(row1, sx);
            let (r11, g11, b11) = read_fp16_rgb_sanitized(row1, sx + 8);

            let r = (r00 + r10 + r01 + r11) * 0.25;
            let g = (g00 + g10 + g01 + g11) * 0.25;
            let b = (b00 + b10 + b01 + b11) * 0.25;

            let dst = dst_row + ox * 4;
            out[dst] = linear_to_srgb_u8(b);
            out[dst + 1] = linear_to_srgb_u8(g);
            out[dst + 2] = linear_to_srgb_u8(r);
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
        let timestamp_sec = self.start_instant.elapsed().as_secs_f64();

        match self.try_acquire_once(timestamp_sec)? {
            AcquireStep::Frame(frame) => Ok(frame),
            AcquireStep::NeedsReacquire => {
                if self.reacquire().is_err() {
                    return Ok(self.reuse_last_frame(timestamp_sec));
                }
                match self.try_acquire_once(timestamp_sec)? {
                    AcquireStep::Frame(frame) => Ok(frame),
                    AcquireStep::NeedsReacquire => Ok(self.reuse_last_frame(timestamp_sec)),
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
}
