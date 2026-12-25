use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use image::{ImageFormat, RgbaImage};
use serde::{Deserialize, Serialize};

const CANONICAL_WIDTH: u32 = 1920;
const CANONICAL_HEIGHT: u32 = 1080;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct NormRect {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
}

impl NormRect {
    pub const fn new(x1: f32, y1: f32, x2: f32, y2: f32) -> Self {
        Self { x1, y1, x2, y2 }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub timestamp_sec: f64,
}

impl Frame {
    pub fn pixel_bgra(&self, x: u32, y: u32) -> [u8; 4] {
        assert!(
            x < self.width && y < self.height,
            "pixel coordinates ({x}, {y}) out of bounds for {}x{} frame",
            self.width,
            self.height
        );
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        [
            self.bgra[idx],
            self.bgra[idx + 1],
            self.bgra[idx + 2],
            self.bgra[idx + 3],
        ]
    }

    pub fn crop_norm(&self, rect: NormRect) -> Frame {
        if self.width == 0 || self.height == 0 {
            return Frame {
                width: 0,
                height: 0,
                bgra: Vec::new(),
                timestamp_sec: self.timestamp_sec,
            };
        }

        let x1 = (rect.x1.clamp(0.0, 1.0) * self.width as f32).round() as u32;
        let y1 = (rect.y1.clamp(0.0, 1.0) * self.height as f32).round() as u32;
        let x2 = (rect.x2.clamp(0.0, 1.0) * self.width as f32).round() as u32;
        let y2 = (rect.y2.clamp(0.0, 1.0) * self.height as f32).round() as u32;

        let x1 = x1.min(self.width);
        let y1 = y1.min(self.height);
        let x2 = x2.clamp(x1, self.width);
        let y2 = y2.clamp(y1, self.height);

        let crop_w = x2 - x1;
        let crop_h = y2 - y1;
        if crop_w == 0 || crop_h == 0 {
            return Frame {
                width: 0,
                height: 0,
                bgra: Vec::new(),
                timestamp_sec: self.timestamp_sec,
            };
        }

        let src_stride = (self.width as usize) * 4;
        let row_bytes = (crop_w as usize) * 4;
        let x_off = (x1 as usize) * 4;
        let mut out = Vec::with_capacity(row_bytes * (crop_h as usize));

        for y in y1..y2 {
            let start = (y as usize) * src_stride + x_off;
            out.extend_from_slice(&self.bgra[start..start + row_bytes]);
        }

        Frame {
            width: crop_w,
            height: crop_h,
            bgra: out,
            timestamp_sec: self.timestamp_sec,
        }
    }

    pub fn downsample_to_1080p(&self) -> Frame {
        if self.width == CANONICAL_WIDTH && self.height == CANONICAL_HEIGHT {
            return self.clone();
        }
        if self.width == 0 || self.height == 0 {
            return self.clone();
        }

        if self.width == CANONICAL_WIDTH * 2 && self.height == CANONICAL_HEIGHT * 2 {
            let out_w = CANONICAL_WIDTH as usize;
            let out_h = CANONICAL_HEIGHT as usize;
            let src_stride = (self.width as usize) * 4;
            let mut out = vec![0u8; out_w * out_h * 4];

            for oy in 0..out_h {
                let row0 = (oy * 2) * src_stride;
                let row1 = row0 + src_stride;
                let dst_row = oy * out_w * 4;

                for ox in 0..out_w {
                    let sx = ox * 8;
                    let dst = dst_row + ox * 4;
                    for c in 0..4 {
                        let sum = u32::from(self.bgra[row0 + sx + c])
                            + u32::from(self.bgra[row0 + sx + 4 + c])
                            + u32::from(self.bgra[row1 + sx + c])
                            + u32::from(self.bgra[row1 + sx + 4 + c]);
                        out[dst + c] = ((sum + 2) / 4) as u8;
                    }
                }
            }

            return Frame {
                width: CANONICAL_WIDTH,
                height: CANONICAL_HEIGHT,
                bgra: out,
                timestamp_sec: self.timestamp_sec,
            };
        }

        // General bilinear resize fallback to 1920x1080.
        let out_w = CANONICAL_WIDTH as usize;
        let out_h = CANONICAL_HEIGHT as usize;
        let src_w = self.width as usize;
        let src_h = self.height as usize;
        let mut out = vec![0u8; out_w * out_h * 4];

        let scale_x = if out_w > 1 {
            (src_w.saturating_sub(1) as f32) / ((out_w - 1) as f32)
        } else {
            0.0
        };
        let scale_y = if out_h > 1 {
            (src_h.saturating_sub(1) as f32) / ((out_h - 1) as f32)
        } else {
            0.0
        };

        for oy in 0..out_h {
            let fy = (oy as f32) * scale_y;
            let y0 = (fy.floor() as usize).min(src_h - 1);
            let y1 = (y0 + 1).min(src_h - 1);
            let wy = fy - y0 as f32;

            for ox in 0..out_w {
                let fx = (ox as f32) * scale_x;
                let x0 = (fx.floor() as usize).min(src_w - 1);
                let x1 = (x0 + 1).min(src_w - 1);
                let wx = fx - x0 as f32;

                let i00 = (y0 * src_w + x0) * 4;
                let i10 = (y0 * src_w + x1) * 4;
                let i01 = (y1 * src_w + x0) * 4;
                let i11 = (y1 * src_w + x1) * 4;
                let dst = (oy * out_w + ox) * 4;

                let w00 = (1.0 - wx) * (1.0 - wy);
                let w10 = wx * (1.0 - wy);
                let w01 = (1.0 - wx) * wy;
                let w11 = wx * wy;

                for c in 0..4 {
                    let v = f32::from(self.bgra[i00 + c]) * w00
                        + f32::from(self.bgra[i10 + c]) * w10
                        + f32::from(self.bgra[i01 + c]) * w01
                        + f32::from(self.bgra[i11 + c]) * w11;
                    out[dst + c] = v.round().clamp(0.0, 255.0) as u8;
                }
            }
        }

        Frame {
            width: CANONICAL_WIDTH,
            height: CANONICAL_HEIGHT,
            bgra: out,
            timestamp_sec: self.timestamp_sec,
        }
    }

    pub fn from_png(path: &Path, timestamp_sec: f64) -> anyhow::Result<Self> {
        let img = image::open(path)
            .with_context(|| format!("failed to open PNG frame at {}", path.display()))?
            .to_rgba8();
        let (width, height) = img.dimensions();
        let mut bgra = img.into_raw();
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        Ok(Self {
            width,
            height,
            bgra,
            timestamp_sec,
        })
    }

    pub fn save_png(&self, path: &Path) -> anyhow::Result<()> {
        let expected = (self.width as usize) * (self.height as usize) * 4;
        if self.bgra.len() != expected {
            bail!(
                "invalid BGRA buffer length: got {}, expected {} for {}x{}",
                self.bgra.len(),
                expected,
                self.width,
                self.height
            );
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory {}", parent.display()))?;
        }
        let mut rgba = self.bgra.clone();
        for px in rgba.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let img = RgbaImage::from_raw(self.width, self.height, rgba)
            .context("failed to build RGBA image buffer")?;
        img.save_with_format(path, ImageFormat::Png)
            .with_context(|| format!("failed to save PNG frame to {}", path.display()))?;
        Ok(())
    }
}

pub trait FrameSource: Send {
    fn next_frame(&mut self) -> anyhow::Result<Option<Frame>>;

    fn next_frame_into(&mut self, buf: &mut Frame) -> anyhow::Result<bool> {
        match self.next_frame()? {
            Some(frame) => {
                *buf = frame;
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

pub struct PngFixtureSource {
    fixtures: Vec<(PathBuf, f64)>,
    index: usize,
}

impl PngFixtureSource {
    pub fn from_paths(
        paths: impl IntoIterator<Item = PathBuf>,
        start_sec: f64,
        step_sec: f64,
    ) -> Self {
        let fixtures = paths
            .into_iter()
            .enumerate()
            .map(|(i, p)| (p, start_sec + (i as f64) * step_sec))
            .collect();
        Self { fixtures, index: 0 }
    }

    pub fn from_timed_paths(fixtures: Vec<(PathBuf, f64)>) -> Self {
        Self { fixtures, index: 0 }
    }
}

impl FrameSource for PngFixtureSource {
    fn next_frame(&mut self) -> anyhow::Result<Option<Frame>> {
        let Some((path, timestamp_sec)) = self.fixtures.get(self.index).cloned() else {
            return Ok(None);
        };
        self.index += 1;
        let frame = Frame::from_png(&path, timestamp_sec)?;
        Ok(Some(frame))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn crop_norm_and_downsample_4k_to_1080p_preserves_pixel_colors() {
        let width = 3840u32;
        let height = 2160u32;
        let color = [12u8, 128u8, 240u8, 255u8]; // BGRA
        let mut bgra = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            bgra.extend_from_slice(&color);
        }
        let frame_4k = Frame {
            width,
            height,
            bgra,
            timestamp_sec: 12.5,
        };

        let frame_1080p = frame_4k.downsample_to_1080p();
        assert_eq!(frame_1080p.width, 1920);
        assert_eq!(frame_1080p.height, 1080);
        assert_eq!(frame_1080p.timestamp_sec, 12.5);
        assert_eq!(frame_1080p.pixel_bgra(0, 0), color);
        assert_eq!(frame_1080p.pixel_bgra(1919, 1079), color);

        let cropped = frame_1080p.crop_norm(NormRect::new(0.5, 0.5, 1.0, 1.0));
        assert_eq!(cropped.width, 960);
        assert_eq!(cropped.height, 540);
        assert_eq!(cropped.timestamp_sec, 12.5);
        assert_eq!(cropped.pixel_bgra(0, 0), color);
        assert_eq!(cropped.pixel_bgra(959, 539), color);

        // Already 1080p should return identical copy.
        let same = frame_1080p.downsample_to_1080p();
        assert_eq!(same, frame_1080p);
    }

    #[test]
    fn png_fixture_source_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "val_music_frame_test_{}_{}",
            std::process::id(),
            nanos
        ));
        let path_a = dir.join("a.png");
        let path_b = dir.join("b.png");

        let frame_a = Frame {
            width: 2,
            height: 2,
            bgra: vec![
                10, 20, 30, 255, // (0,0)
                40, 50, 60, 255, // (1,0)
                70, 80, 90, 255, // (0,1)
                100, 110, 120, 255, // (1,1)
            ],
            timestamp_sec: 0.0,
        };
        let frame_b = Frame {
            width: 2,
            height: 2,
            bgra: vec![255, 0, 128, 255].repeat(4),
            timestamp_sec: 0.25,
        };

        frame_a.save_png(&path_a).expect("save a");
        frame_b.save_png(&path_b).expect("save b");

        let mut source = PngFixtureSource::from_paths(vec![path_a, path_b], 1.0, 0.25);
        let got_a = source.next_frame().unwrap().expect("first frame");
        assert_eq!(got_a.width, 2);
        assert_eq!(got_a.height, 2);
        assert_eq!(got_a.bgra, frame_a.bgra);
        assert_eq!(got_a.timestamp_sec, 1.0);
        assert_eq!(got_a.pixel_bgra(1, 0), [40, 50, 60, 255]);

        let got_b = source.next_frame().unwrap().expect("second frame");
        assert_eq!(got_b.bgra, frame_b.bgra);
        assert_eq!(got_b.timestamp_sec, 1.25);

        assert!(source.next_frame().unwrap().is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
