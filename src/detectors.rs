use std::ops::Deref;

use anyhow::{bail, Context};

use crate::config::HudBoxes;
use crate::frame::Frame;
use crate::state_machine::{GameState, RawDetection};

const CANONICAL_W: u32 = 1920;
const CANONICAL_H: u32 = 1080;

const DIGIT_W: usize = 20;
const DIGIT_H: usize = 28;
const DIGIT_LEN: usize = DIGIT_W * DIGIT_H;

/// Canonical 1080p top-timer digit slot coordinates: y=[33..61), x=[slot_x..slot_x+20).
const TIMER_Y: usize = 33;
const TIMER_SLOT_MIN_X: usize = 927;
const TIMER_SLOT_TENS_X: usize = 953;
const TIMER_SLOT_ONES_X: usize = 971;

const MAX_ROUND_TIMER_SEC: u32 = 105;
const MIN_DIGIT_NCC: f32 = 0.40;
const MIN_DIGIT_MARGIN: f32 = 0.08;
const MIN_PATCH_STD: f32 = 8.0;

const DIGIT_TEMPLATE_BYTES: [&[u8]; 10] = [
    include_bytes!("../assets/templates/digit_0.png"),
    include_bytes!("../assets/templates/digit_1.png"),
    include_bytes!("../assets/templates/digit_2.png"),
    include_bytes!("../assets/templates/digit_3.png"),
    include_bytes!("../assets/templates/digit_4.png"),
    include_bytes!("../assets/templates/digit_5.png"),
    include_bytes!("../assets/templates/digit_6.png"),
    include_bytes!("../assets/templates/digit_7.png"),
    include_bytes!("../assets/templates/digit_8.png"),
    include_bytes!("../assets/templates/digit_9.png"),
];

struct DigitTemplate {
    zero_mean: [f32; DIGIT_LEN],
    norm: f32,
}

impl DigitTemplate {
    fn from_png_bytes(bytes: &[u8], digit: usize) -> anyhow::Result<Self> {
        let img = image::load_from_memory(bytes)
            .with_context(|| format!("failed to decode embedded digit_{digit}.png"))?
            .to_luma8();
        let (w, h) = img.dimensions();
        if w as usize != DIGIT_W || h as usize != DIGIT_H {
            bail!(
                "digit_{digit}.png has dimensions {w}x{h}, expected {DIGIT_W}x{DIGIT_H}"
            );
        }

        let raw = img.as_raw();
        let mut sum = 0.0f32;
        for &px in raw {
            sum += f32::from(px);
        }
        let mean = sum / (DIGIT_LEN as f32);

        let mut zero_mean = [0.0f32; DIGIT_LEN];
        let mut sq_sum = 0.0f32;
        for (i, &px) in raw.iter().enumerate() {
            let v = f32::from(px) - mean;
            zero_mean[i] = v;
            sq_sum += v * v;
        }
        let norm = sq_sum.sqrt();
        if norm < 1e-6 {
            bail!("digit_{digit}.png has zero variance");
        }

        Ok(Self { zero_mean, norm })
    }
}

enum CanonicalFrame<'a> {
    Borrowed(&'a Frame),
    Owned(Frame),
}

impl Deref for CanonicalFrame<'_> {
    type Target = Frame;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(f) => f,
            Self::Owned(f) => f,
        }
    }
}

fn canonicalize(frame: &Frame) -> CanonicalFrame<'_> {
    if frame.width == CANONICAL_W && frame.height == CANONICAL_H {
        CanonicalFrame::Borrowed(frame)
    } else {
        CanonicalFrame::Owned(frame.downsample_to_1080p())
    }
}

#[derive(Clone, Copy)]
struct PxRect {
    x1: usize,
    y1: usize,
    x2: usize,
    y2: usize,
}

fn norm_to_px(rect: crate::frame::NormRect, w: u32, h: u32) -> PxRect {
    let x1 = ((rect.x1.clamp(0.0, 1.0) * w as f32).round() as usize).min(w as usize);
    let y1 = ((rect.y1.clamp(0.0, 1.0) * h as f32).round() as usize).min(h as usize);
    let x2 = ((rect.x2.clamp(0.0, 1.0) * w as f32).round() as usize).clamp(x1, w as usize);
    let y2 = ((rect.y2.clamp(0.0, 1.0) * h as f32).round() as usize).clamp(y1, h as usize);
    PxRect { x1, y1, x2, y2 }
}

/// Convert RGB (0..=255) to OpenCV-convention HSV: H in [0..180), S in [0..255], V in [0..255].
#[inline]
fn rgb_to_hsv_u8(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let rf = f32::from(r);
    let gf = f32::from(g);
    let bf = f32::from(b);
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let diff = max - min;

    let h = if diff <= 1e-4 {
        0.0
    } else if (max - rf).abs() <= 1e-4 {
        (60.0 * ((gf - bf) / diff) + 360.0) % 360.0
    } else if (max - gf).abs() <= 1e-4 {
        (60.0 * ((bf - rf) / diff) + 120.0) % 360.0
    } else {
        (60.0 * ((rf - gf) / diff) + 240.0) % 360.0
    };

    let s = if max > 1e-4 {
        (diff / max) * 255.0
    } else {
        0.0
    };

    (h * 0.5, s, max)
}

#[inline]
fn bgra_luma(px: &[u8]) -> f32 {
    0.114 * f32::from(px[0]) + 0.587 * f32::from(px[1]) + 0.299 * f32::from(px[2])
}

#[inline]
fn px_at(frame: &Frame, x: usize, y: usize) -> &[u8] {
    let idx = (y * (frame.width as usize) + x) * 4;
    &frame.bgra[idx..idx + 4]
}

fn has_valid_dims(frame: &Frame) -> bool {
    frame.width > 0
        && frame.height > 0
        && frame.bgra.len() == (frame.width as usize) * (frame.height as usize) * 4
}

pub struct HudDetector {
    boxes: HudBoxes,
    templates: Vec<DigitTemplate>,
}

impl HudDetector {
    pub fn new(boxes: HudBoxes) -> anyhow::Result<Self> {
        let mut templates = Vec::with_capacity(10);
        for (digit, bytes) in DIGIT_TEMPLATE_BYTES.iter().enumerate() {
            templates.push(DigitTemplate::from_png_bytes(bytes, digit)?);
        }
        Ok(Self { boxes, templates })
    }

    pub fn analyze(&self, frame: &Frame) -> RawDetection {
        if !has_valid_dims(frame) {
            return RawDetection {
                state: GameState::Unknown,
                timer_sec: None,
            };
        }

        let cf = canonicalize(frame);
        let f = &*cf;

        if self.is_flashed_or_obscured(f)
            || self.is_scoreboard_open(f)
            || self.is_buy_menu_open(f)
            || self.is_megamap_open(f)
        {
            return RawDetection {
                state: GameState::MenuOverlay,
                timer_sec: None,
            };
        }

        if self.is_round_end(f) {
            return RawDetection {
                state: GameState::RoundEnd,
                timer_sec: self.detect_timer_seconds(f),
            };
        }

        if self.is_buy_phase(f) {
            return RawDetection {
                state: GameState::BuyPhase,
                timer_sec: self.detect_timer_seconds(f),
            };
        }

        if self.is_spike_planted(f) {
            let state = if self.is_alive(f) {
                GameState::SpikePlantedAlive
            } else {
                GameState::SpikePlantedDead
            };
            return RawDetection {
                state,
                timer_sec: None,
            };
        }

        if let Some(sec) = self.detect_timer_seconds(f) {
            let state = if self.is_alive(f) {
                GameState::LiveAlive
            } else {
                GameState::LiveDead
            };
            return RawDetection {
                state,
                timer_sec: Some(sec),
            };
        }

        RawDetection {
            state: GameState::Unknown,
            timer_sec: None,
        }
    }

    pub fn detect_timer_seconds(&self, frame: &Frame) -> Option<u32> {
        if !has_valid_dims(frame) {
            return None;
        }
        let cf = canonicalize(frame);
        let f = &*cf;

        if self.is_spike_planted(f) {
            return None;
        }

        let (min_digit, min_score) = self.match_digit_slot(f, TIMER_SLOT_MIN_X, TIMER_Y)?;
        let (tens_digit, tens_score) = self.match_digit_slot(f, TIMER_SLOT_TENS_X, TIMER_Y)?;
        let (ones_digit, ones_score) = self.match_digit_slot(f, TIMER_SLOT_ONES_X, TIMER_Y)?;

        if min_score < MIN_DIGIT_NCC || tens_score < MIN_DIGIT_NCC || ones_score < MIN_DIGIT_NCC {
            return None;
        }
        if min_digit > 1 || tens_digit > 5 {
            return None;
        }

        let total = min_digit * 60 + tens_digit * 10 + ones_digit;
        if total <= MAX_ROUND_TIMER_SEC {
            Some(total)
        } else {
            None
        }
    }

    pub fn is_spike_planted(&self, frame: &Frame) -> bool {
        if !has_valid_dims(frame) {
            return false;
        }
        let cf = canonicalize(frame);
        let f = &*cf;
        let roi = norm_to_px(self.boxes.top_timer, f.width, f.height);
        let total = (roi.x2 - roi.x1) * (roi.y2 - roi.y1);
        if total == 0 {
            return false;
        }

        let mut red_count = 0usize;
        for y in roi.y1..roi.y2 {
            for x in roi.x1..roi.x2 {
                let px = px_at(f, x, y);
                let (h, s, v) = rgb_to_hsv_u8(px[2], px[1], px[0]);
                if (h <= 12.0 || h >= 168.0) && s >= 150.0 && v >= 130.0 {
                    red_count += 1;
                }
            }
        }

        (red_count as f32) / (total as f32) >= 0.08
    }

    pub fn is_buy_phase(&self, frame: &Frame) -> bool {
        if !has_valid_dims(frame) {
            return false;
        }
        let cf = canonicalize(frame);
        let f = &*cf;
        if self.is_round_end(f) {
            return false;
        }

        let stats = banner_stats(f);
        stats.w_mid >= 0.48
            && (stats.w_top < 0.25 || (stats.w_mid - stats.w_bot) >= 0.40)
            && (stats.w_mid - stats.w_bot) >= 0.15
            && stats.h_trans >= 600
    }

    pub fn is_round_end(&self, frame: &Frame) -> bool {
        if !has_valid_dims(frame) {
            return false;
        }
        let cf = canonicalize(frame);
        let f = &*cf;

        // Round-end banners only appear during the post-round celebration (<= 6s or faded timer),
        // never mid-BuyPhase (0:10..0:45) against warm orange/teal map walls.
        if let Some(sec) = self.detect_timer_seconds(f) {
            if sec > 6 {
                return false;
            }
        }

        let stats = banner_stats(f);
        if stats.w_mid < 0.22 || stats.w_top >= 0.25 || stats.h_trans < 250 {
            return false;
        }

        // WON (sage/teal) and LOST (crimson/magenta) render a uniform translucent box behind text.
        let (pad_std, won_tint, lost_tint) = round_end_box_stats(f);
        pad_std <= 42.0 && (won_tint >= 0.25 || lost_tint >= 0.30)
    }

    pub fn is_alive(&self, frame: &Frame) -> bool {
        if !has_valid_dims(frame) {
            return false;
        }
        let cf = canonicalize(frame);
        let f = &*cf;

        !self.has_spectator_banner(f) && !self.has_killed_by_panel(f) && self.has_hp_digits(f)
    }

    pub fn is_scoreboard_open(&self, frame: &Frame) -> bool {
        if !has_valid_dims(frame) {
            return false;
        }
        let cf = canonicalize(frame);
        let f = &*cf;
        let roi = norm_to_px(self.boxes.scoreboard_overlay, f.width, f.height);
        if roi.x2 <= roi.x1 || roi.y2 <= roi.y1 {
            return false;
        }

        // Top 5 ally rows are tinted teal/green; bottom 5 enemy rows are tinted coral/red;
        // ATK/DEF divider / highlight band is gold/yellow-tan.
        // Dark neutral frames (e.g. smokes) have ~0 for all three.
        let x1 = 580usize.clamp(roi.x1, roi.x2);
        let x2 = 1340usize.clamp(x1, roi.x2);
        if x2 <= x1 {
            return false;
        }

        let mut ally_total = 0usize;
        let mut ally_teal = 0usize;
        for y in (380usize.max(roi.y1)..530usize.min(roi.y2)).step_by(2) {
            for x in (x1..x2).step_by(4) {
                let px = px_at(f, x, y);
                let (h, s, v) = rgb_to_hsv_u8(px[2], px[1], px[0]);
                ally_total += 1;
                if (55.0..=100.0).contains(&h) && s >= 20.0 && (50.0..=200.0).contains(&v) {
                    ally_teal += 1;
                }
            }
        }

        let mut enemy_total = 0usize;
        let mut enemy_red = 0usize;
        for y in (575usize.max(roi.y1)..725usize.min(roi.y2)).step_by(2) {
            for x in (x1..x2).step_by(4) {
                let px = px_at(f, x, y);
                let (h, s, v) = rgb_to_hsv_u8(px[2], px[1], px[0]);
                enemy_total += 1;
                if (h <= 20.0 || h >= 160.0) && s >= 25.0 && (50.0..=200.0).contains(&v) {
                    enemy_red += 1;
                }
            }
        }

        if ally_total == 0 || enemy_total == 0 {
            return false;
        }
        let ally_frac = (ally_teal as f32) / (ally_total as f32);
        let enemy_frac = (enemy_red as f32) / (enemy_total as f32);
        if ally_frac < 0.35 || enemy_frac < 0.35 {
            return false;
        }

        // Confirm horizontal gold/yellow-green self-row or ATK/DEF divider band.
        // Green/teal walls behind the translucent "Me" highlight can shift H up to ~65 and lower S.
        let mut max_gold_row = 0.0f32;
        for y in (370usize.max(roi.y1)..725usize.min(roi.y2)).step_by(2) {
            let mut row_total = 0usize;
            let mut row_gold = 0usize;
            for x in (x1..x2).step_by(4) {
                let px = px_at(f, x, y);
                let (h, s, v) = rgb_to_hsv_u8(px[2], px[1], px[0]);
                row_total += 1;
                if (15.0..=65.0).contains(&h) && s >= 40.0 && v >= 85.0 {
                    row_gold += 1;
                }
            }
            if row_total > 0 {
                let frac = (row_gold as f32) / (row_total as f32);
                if frac > max_gold_row {
                    max_gold_row = frac;
                }
            }
        }

        max_gold_row >= 0.45
    }

    pub fn is_buy_menu_open(&self, frame: &Frame) -> bool {
        if !has_valid_dims(frame) {
            return false;
        }
        let cf = canonicalize(frame);
        let f = &*cf;

        // Top-right close 'X' icon centered around (1868.5, 44.5) in 1920x1080.
        // Both diagonals are strongly brighter than surrounding dark scrim.
        let mut d1_sum = 0.0f32;
        let mut d1_cnt = 0usize;
        let mut d2_sum = 0.0f32;
        let mut d2_cnt = 0usize;
        let mut off_sum = 0.0f32;
        let mut off_cnt = 0usize;

        for y in 29usize..=60 {
            let dy = (y as f32) - 44.5;
            for x in 1853usize..=1884 {
                let dx = (x as f32) - 1868.5;
                let lum = bgra_luma(px_at(f, x, y));
                let on_d1 = (dx - dy).abs() <= 2.5;
                let on_d2 = (dx + dy).abs() <= 2.5;
                if on_d1 {
                    d1_sum += lum;
                    d1_cnt += 1;
                }
                if on_d2 {
                    d2_sum += lum;
                    d2_cnt += 1;
                }
                if !on_d1 && !on_d2 {
                    off_sum += lum;
                    off_cnt += 1;
                }
            }
        }

        if d1_cnt == 0 || d2_cnt == 0 || off_cnt == 0 {
            return false;
        }
        let d1_mean = d1_sum / (d1_cnt as f32);
        let d2_mean = d2_sum / (d2_cnt as f32);
        let off_mean = off_sum / (off_cnt as f32);
        if (d1_mean - off_mean) < 35.0 || (d2_mean - off_mean) < 35.0 {
            return false;
        }

        // Confirm full-screen buy menu dark scrim (prevents accidental X-shaped scene geometry).
        let mut dark = 0usize;
        let mut total = 0usize;
        for y in (120usize..900).step_by(16) {
            for x in (420usize..1500).step_by(16) {
                total += 1;
                if bgra_luma(px_at(f, x, y)) <= 105.0 {
                    dark += 1;
                }
            }
        }
        total > 0 && (dark as f32) / (total as f32) >= 0.70
    }

    pub fn is_megamap_open(&self, frame: &Frame) -> bool {
        if !has_valid_dims(frame) {
            return false;
        }
        let cf = canonicalize(frame);
        let f = &*cf;

        // Top-left minimap ROI: x=[40..360), y=[50..360).
        // When megamap is open, the corner minimap is hidden.
        let mm_x1 = 40usize.min(f.width as usize);
        let mm_x2 = 360usize.min(f.width as usize);
        let mm_y1 = 50usize.min(f.height as usize);
        let mm_y2 = 360usize.min(f.height as usize);
        if mm_x2 <= mm_x1 + 1 || mm_y2 <= mm_y1 + 1 {
            return false;
        }

        let mut mm_white = 0usize;
        let mut mm_edges = 0usize;
        let mut mm_total = 0usize;
        for y in mm_y1..mm_y2 {
            for x in mm_x1..mm_x2 {
                let px = px_at(f, x, y);
                let (b, g, r) = (px[0], px[1], px[2]);
                if r >= 210 && g >= 210 && b >= 210 {
                    mm_white += 1;
                }
                if x + 1 < mm_x2 && y + 1 < mm_y2 {
                    let l0 = bgra_luma(px);
                    let lx = bgra_luma(px_at(f, x + 1, y));
                    let ly = bgra_luma(px_at(f, x, y + 1));
                    if (l0 - lx).abs() >= 35.0 || (l0 - ly).abs() >= 35.0 {
                        mm_edges += 1;
                    }
                }
                mm_total += 1;
            }
        }
        if mm_total == 0 {
            return false;
        }
        let mm_white_frac = (mm_white as f32) / (mm_total as f32);
        let mm_edge_frac = (mm_edges as f32) / (mm_total as f32);
        if mm_white_frac >= 0.001 || mm_edge_frac >= 0.025 {
            return false;
        }

        // Center megamap ROI: x=[660..1260), y=[200..820).
        let cm_x1 = 660usize.min(f.width as usize);
        let cm_x2 = 1260usize.min(f.width as usize);
        let cm_y1 = 200usize.min(f.height as usize);
        let cm_y2 = 820usize.min(f.height as usize);
        if cm_x2 <= cm_x1 || cm_y2 <= cm_y1 {
            return false;
        }

        let mut cm_white = 0usize;
        let mut cm_gray = 0usize;
        let mut cm_total = 0usize;
        for y in (cm_y1..cm_y2).step_by(2) {
            for x in (cm_x1..cm_x2).step_by(2) {
                let px = px_at(f, x, y);
                let (b, g, r) = (px[0], px[1], px[2]);
                let min_c = b.min(g).min(r);
                let max_c = b.max(g).max(r);
                let spread = max_c - min_c;
                if r >= 210 && g >= 210 && b >= 210 && spread <= 35 {
                    cm_white += 1;
                }
                let lum = bgra_luma(px);
                if (45.0..=145.0).contains(&lum) && spread <= 22 {
                    cm_gray += 1;
                }
                cm_total += 1;
            }
        }
        if cm_total == 0 {
            return false;
        }
        let cm_white_frac = (cm_white as f32) / (cm_total as f32);
        let cm_gray_frac = (cm_gray as f32) / (cm_total as f32);
        cm_white_frac >= 0.015 && cm_gray_frac >= 0.30
    }

    pub fn is_flashed_or_obscured(&self, frame: &Frame) -> bool {
        if !has_valid_dims(frame) {
            return false;
        }
        let cf = canonicalize(frame);
        let f = &*cf;

        let mut lum_sum = 0.0f32;
        let mut bright_count = 0usize;
        let mut total = 0usize;

        for y in (0..f.height as usize).step_by(16) {
            for x in (0..f.width as usize).step_by(16) {
                let lum = bgra_luma(px_at(f, x, y));
                lum_sum += lum;
                if lum >= 215.0 {
                    bright_count += 1;
                }
                total += 1;
            }
        }

        if total == 0 {
            return false;
        }
        let mean_lum = lum_sum / (total as f32);
        let bright_frac = (bright_count as f32) / (total as f32);
        mean_lum >= 225.0 && bright_frac >= 0.88
    }

    fn has_spectator_banner(&self, f: &Frame) -> bool {
        // "< [mouse] > SWITCH PLAYER" bar strictly inside default spectator_banner.
        // Threshold at 220 preserves crisp glyph transitions even over bright beige walls or sky.
        let roi = norm_to_px(self.boxes.spectator_banner, f.width, f.height);
        let x1 = 118usize.max(roi.x1);
        let x2 = 276usize.min(roi.x2);
        let y1 = 850usize.max(roi.y1);
        let y2 = 876usize.min(roi.y2);
        if x2 <= x1 + 1 || y2 <= y1 {
            return false;
        }

        let mut white_count = 0usize;
        let mut total = 0usize;
        let mut transitions = 0usize;

        for y in y1..y2 {
            let mut prev_hi = bgra_luma(px_at(f, x1, y)) >= 220.0;
            for x in x1..x2 {
                let px = px_at(f, x, y);
                let min_c = px[0].min(px[1]).min(px[2]);
                if min_c >= 200 {
                    white_count += 1;
                }
                total += 1;

                if x > x1 {
                    let hi = bgra_luma(px) >= 220.0;
                    if hi != prev_hi {
                        transitions += 1;
                        prev_hi = hi;
                    }
                }
            }
        }

        total > 0 && (white_count as f32) / (total as f32) >= 0.03 && transitions >= 180
    }

    fn has_killed_by_panel(&self, f: &Frame) -> bool {
        // Right-side "KILLED BY" / "COMBAT REPORT" card has a thin solid crimson killer-name bar
        // (12..=45 rows tall) directly above a dark translucent card.
        let x1 = 1515usize.min(f.width as usize);
        let x2 = 1895usize.min(f.width as usize);
        let y1 = 300usize.min(f.height as usize);
        let y2 = 550usize.min(f.height as usize);
        if x2 <= x1 || y2 <= y1 {
            return false;
        }

        let row_len = ((x2 - x1 + 1) / 2) as f32;
        let mut run_start: Option<usize> = None;
        let mut run_end = 0usize;

        for y in y1..=y2 {
            let is_crimson_row = if y < y2 {
                let mut red = 0usize;
                for x in (x1..x2).step_by(2) {
                    let px = px_at(f, x, y);
                    let (b, g, r) = (px[0] as i16, px[1] as i16, px[2] as i16);
                    let gb = g - b;
                    if r >= 200
                        && g <= 120
                        && b <= 130
                        && (r - g) >= 110
                        && (-35..=10).contains(&gb)
                    {
                        red += 1;
                    }
                }
                (red as f32) / row_len >= 0.70
            } else {
                false
            };

            match (run_start, is_crimson_row) {
                (None, true) => {
                    run_start = Some(y);
                    run_end = y;
                }
                (Some(_), true) => {
                    run_end = y;
                }
                (Some(start), false) => {
                    let run_h = run_end - start + 1;
                    if (12..=45).contains(&run_h) && has_dark_card_below(f, run_end) {
                        return true;
                    }
                    run_start = None;
                }
                (None, false) => {}
            }
        }
        false
    }

    fn has_hp_digits(&self, f: &Frame) -> bool {
        // Bottom-center HP digits strictly inside alive_hud.
        // Separate crisp white HP digits from low-HP crimson digits so bright glare/suppression
        // behind the HP HUD never exceeds an upper pixel cap.
        let roi = norm_to_px(self.boxes.alive_hud, f.width, f.height);
        let x1 = 570usize.max(roi.x1);
        let x2 = 710usize.min(roi.x2);
        let y1 = 1005usize.max(roi.y1);
        let y2 = 1065usize.min(roi.y2);
        if x2 <= x1 || y2 <= y1 {
            return false;
        }

        let mut white_px = 0usize;
        let mut red_px = 0usize;
        let mut pink_px = 0usize;
        for y in y1..y2 {
            for x in x1..x2 {
                let px = px_at(f, x, y);
                let (b, g, r) = (px[0], px[1], px[2]);
                let min_c = b.min(g).min(r);
                let max_c = b.max(g).max(r);
                if min_c >= 225 && (max_c - min_c) <= 25 {
                    white_px += 1;
                } else if r >= 190
                    && g <= 135
                    && (r as i16 - g as i16) >= 65
                    && (r as i16 - b as i16) >= 65
                {
                    red_px += 1;
                } else if r >= 200
                    && g >= 135
                    && b >= 135
                    && (r as i16 - g as i16) >= 15
                    && (r as i16 - b as i16) >= 15
                {
                    pink_px += 1;
                }
            }
        }

        white_px >= 150 || red_px >= 80 || pink_px >= 120
    }

    fn match_digit_slot(&self, f: &Frame, slot_x: usize, slot_y: usize) -> Option<(u32, f32)> {
        let mut best_digit = 0usize;
        let mut best_score = f32::NEG_INFINITY;
        let mut second_score = f32::NEG_INFINITY;

        // Track best NCC per digit across a small local shift window (+/-2px x, +/-1px y).
        let mut digit_best = [f32::NEG_INFINITY; 10];
        let mut patch_zm = [0.0f32; DIGIT_LEN];

        for dy in -1isize..=1 {
            let py = (slot_y as isize + dy) as usize;
            if py + DIGIT_H > f.height as usize {
                continue;
            }
            for dx in -2isize..=2 {
                let px0 = (slot_x as isize + dx) as usize;
                if px0 + DIGIT_W > f.width as usize {
                    continue;
                }

                let mut sum = 0.0f32;
                let mut idx = 0usize;
                for r in 0..DIGIT_H {
                    let row_start = ((py + r) * (f.width as usize) + px0) * 4;
                    for c in 0..DIGIT_W {
                        let lum = bgra_luma(&f.bgra[row_start + c * 4..row_start + c * 4 + 4]);
                        patch_zm[idx] = lum;
                        sum += lum;
                        idx += 1;
                    }
                }
                let mean = sum / (DIGIT_LEN as f32);
                let mut sq_sum = 0.0f32;
                for v in &mut patch_zm {
                    *v -= mean;
                    sq_sum += *v * *v;
                }
                let variance = sq_sum / (DIGIT_LEN as f32);
                if variance.sqrt() < MIN_PATCH_STD {
                    continue;
                }
                let patch_norm = sq_sum.sqrt();

                for (digit, tpl) in self.templates.iter().enumerate() {
                    let mut dot = 0.0f32;
                    for i in 0..DIGIT_LEN {
                        dot += patch_zm[i] * tpl.zero_mean[i];
                    }
                    let score = dot / (patch_norm * tpl.norm);
                    if score > digit_best[digit] {
                        digit_best[digit] = score;
                    }
                }
            }
        }

        for (digit, &score) in digit_best.iter().enumerate() {
            if score > best_score {
                second_score = best_score;
                best_score = score;
                best_digit = digit;
            } else if score > second_score {
                second_score = score;
            }
        }

        if best_score < MIN_DIGIT_NCC {
            return None;
        }
        if second_score.is_finite() && (best_score - second_score) < MIN_DIGIT_MARGIN {
            return None;
        }

        Some((best_digit as u32, best_score))
    }
}

fn has_dark_card_below(f: &Frame, y_end: usize) -> bool {
    let cx1 = 1530usize.min(f.width as usize);
    let cx2 = 1880usize.min(f.width as usize);
    let cy1 = (y_end + 4).min(f.height as usize);
    let cy2 = (y_end + 64).min(f.height as usize);
    if cx2 <= cx1 || cy2 <= cy1 {
        return false;
    }
    let mut sum = 0.0f32;
    let mut cnt = 0usize;
    for y in (cy1..cy2).step_by(2) {
        for x in (cx1..cx2).step_by(4) {
            sum += bgra_luma(px_at(f, x, y));
            cnt += 1;
        }
    }
    cnt > 0 && (sum / (cnt as f32)) <= 105.0
}

struct BannerStats {
    w_top: f32,
    w_mid: f32,
    w_bot: f32,
    h_trans: usize,
}

fn banner_stats(f: &Frame) -> BannerStats {
    let x1 = 835usize;
    let x2 = 1085usize;
    let width = x2 - x1;

    let white_frac = |y1: usize, y2: usize| -> f32 {
        let mut white = 0usize;
        let total = width * (y2 - y1);
        for y in y1..y2 {
            for x in x1..x2 {
                let px = px_at(f, x, y);
                let (_, s, v) = rgb_to_hsv_u8(px[2], px[1], px[0]);
                if s <= 35.0 && v >= 220.0 {
                    white += 1;
                }
            }
        }
        (white as f32) / (total as f32)
    };

    let w_top = white_frac(120, 155);
    let w_mid = white_frac(170, 228);
    let w_bot = white_frac(235, 268);

    let mut h_trans = 0usize;
    for y in 175usize..220 {
        let mut prev_hi = bgra_luma(px_at(f, x1, y)) >= 200.0;
        for x in (x1 + 1)..x2 {
            let hi = bgra_luma(px_at(f, x, y)) >= 200.0;
            if hi != prev_hi {
                h_trans += 1;
                prev_hi = hi;
            }
        }
    }

    BannerStats {
        w_top,
        w_mid,
        w_bot,
        h_trans,
    }
}

fn round_end_box_stats(f: &Frame) -> (f32, f32, f32) {
    // Left and right padding bands of WON/LOST translucent box.
    let mut sum_r = 0.0f64;
    let mut sum_g = 0.0f64;
    let mut sum_b = 0.0f64;
    let mut sum_r2 = 0.0f64;
    let mut sum_g2 = 0.0f64;
    let mut sum_b2 = 0.0f64;
    let mut pad_cnt = 0usize;

    for y in (150usize..260).step_by(2) {
        for x_range in [820usize..855, 1065usize..1100] {
            for x in x_range.step_by(2) {
                let px = px_at(f, x, y);
                let b = f64::from(px[0]);
                let g = f64::from(px[1]);
                let r = f64::from(px[2]);
                sum_r += r;
                sum_g += g;
                sum_b += b;
                sum_r2 += r * r;
                sum_g2 += g * g;
                sum_b2 += b * b;
                pad_cnt += 1;
            }
        }
    }

    let n = pad_cnt as f64;
    let std_ch = |s: f64, s2: f64| -> f32 {
        let mean = s / n;
        ((s2 / n) - mean * mean).max(0.0).sqrt() as f32
    };
    let pad_std = (std_ch(sum_r, sum_r2) + std_ch(sum_g, sum_g2) + std_ch(sum_b, sum_b2)) / 3.0;

    // Tint fractions across the banner box (y=[140..275), x=[820..1100)).
    let mut total = 0usize;
    let mut won_cnt = 0usize;
    let mut lost_cnt = 0usize;
    for y in (140usize..275).step_by(2) {
        for x in (820usize..1100).step_by(2) {
            let px = px_at(f, x, y);
            let (b, g, r) = (px[0], px[1], px[2]);
            let v = r.max(g).max(b);
            total += 1;
            if g > r.saturating_add(5) && g > b.saturating_add(3) && (80..=220).contains(&v) {
                won_cnt += 1;
            }
            if r > g.saturating_add(25) && r > b.saturating_add(10) && (70..=220).contains(&v) {
                lost_cnt += 1;
            }
        }
    }

    let denom = total as f32;
    (pad_std, (won_cnt as f32) / denom, (lost_cnt as f32) / denom)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Instant;

    fn detector() -> HudDetector {
        HudDetector::new(HudBoxes::default()).expect("detector should initialize")
    }

    fn load_fixture(name: &str) -> Frame {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(name);
        Frame::from_png(&path, 0.0).unwrap_or_else(|e| panic!("failed to load {name}: {e}"))
    }

    fn solid_1080p(bgra: [u8; 4]) -> Frame {
        let mut buf = Vec::with_capacity((CANONICAL_W * CANONICAL_H * 4) as usize);
        for _ in 0..(CANONICAL_W * CANONICAL_H) {
            buf.extend_from_slice(&bgra);
        }
        Frame {
            width: CANONICAL_W,
            height: CANONICAL_H,
            bgra: buf,
            timestamp_sec: 0.0,
        }
    }

    #[test]
    fn fixture_buy_phase() {
        let det = detector();
        let frame = load_fixture("buy_phase.png");
        let start = Instant::now();
        let res = det.analyze(&frame);
        let elapsed = start.elapsed();
        println!("buy_phase.png -> {:?} ({:?})", res, elapsed);
        assert_eq!(res.state, GameState::BuyPhase);
        assert_eq!(res.timer_sec, Some(26));
        assert!(det.is_buy_phase(&frame));
        assert!(det.is_alive(&frame));
        assert!(!det.is_round_end(&frame));
        assert!(!det.is_spike_planted(&frame));
        assert!(!det.is_scoreboard_open(&frame));
        assert!(!det.is_buy_menu_open(&frame));
    }

    #[test]
    fn fixture_buy_phase_003() {
        let det = detector();
        let frame = load_fixture("buy_phase_003.png");
        let res = det.analyze(&frame);
        println!("buy_phase_003.png -> {:?}", res);
        assert_eq!(res.state, GameState::BuyPhase);
        assert_eq!(res.timer_sec, Some(3));
        assert!(det.is_buy_phase(&frame));
        assert!(det.is_alive(&frame));
    }

    #[test]
    fn fixture_live_alive() {
        let det = detector();
        let frame = load_fixture("live_alive.png");
        let start = Instant::now();
        let res = det.analyze(&frame);
        println!("live_alive.png -> {:?} ({:?})", res, start.elapsed());
        assert_eq!(res.state, GameState::LiveAlive);
        assert_eq!(res.timer_sec, Some(72));
        assert!(det.is_alive(&frame));
        assert!(!det.is_buy_phase(&frame));
        assert!(!det.is_round_end(&frame));
        assert!(!det.is_spike_planted(&frame));
        assert!(!det.is_scoreboard_open(&frame));
        assert!(!det.is_buy_menu_open(&frame));
    }

    #[test]
    fn fixture_live_alive_bright_sky() {
        let det = detector();
        let frame = load_fixture("live_alive_bright_sky.png");
        let res = det.analyze(&frame);
        println!("live_alive_bright_sky.png -> {:?}", res);
        assert_eq!(res.state, GameState::LiveAlive);
        assert_eq!(res.timer_sec, Some(89));
        assert!(det.is_alive(&frame));
        assert!(!det.is_buy_phase(&frame));
        assert!(!det.is_round_end(&frame));
        assert!(!det.is_scoreboard_open(&frame));
        assert!(!det.is_buy_menu_open(&frame));
    }

    #[test]
    fn fixture_live_dead_spectating() {
        let det = detector();
        let frame = load_fixture("live_dead_spectating.png");
        let res = det.analyze(&frame);
        println!("live_dead_spectating.png -> {:?}", res);
        assert_eq!(res.state, GameState::LiveDead);
        assert_eq!(res.timer_sec, Some(77));
        assert!(!det.is_alive(&frame));
        assert!(!det.is_spike_planted(&frame));
        assert!(!det.is_scoreboard_open(&frame));
        assert!(!det.is_buy_menu_open(&frame));
    }

    #[test]
    fn fixture_live_dead_0vx() {
        let det = detector();
        let frame = load_fixture("live_dead_0vx.png");
        let res = det.analyze(&frame);
        println!("live_dead_0vx.png -> {:?}", res);
        // The fixture shows a planted spike (red triangle in top_timer) during 0vX death free-cam.
        assert_eq!(res.state, GameState::SpikePlantedDead);
        assert_eq!(res.timer_sec, None);
        assert!(!det.is_alive(&frame));
        assert!(det.is_spike_planted(&frame));
    }

    #[test]
    fn fixture_spike_planted() {
        let det = detector();
        let frame = load_fixture("spike_planted.png");
        let res = det.analyze(&frame);
        println!("spike_planted.png -> {:?}", res);
        assert_eq!(res.state, GameState::SpikePlantedDead);
        assert_eq!(res.timer_sec, None);
        assert!(det.is_spike_planted(&frame));
        assert!(!det.is_alive(&frame));
    }

    #[test]
    fn fixture_round_won() {
        let det = detector();
        let frame = load_fixture("round_won.png");
        let res = det.analyze(&frame);
        println!("round_won.png -> {:?}", res);
        assert_eq!(res.state, GameState::RoundEnd);
        assert!(det.is_round_end(&frame));
        assert!(!det.is_buy_phase(&frame));
    }

    #[test]
    fn fixture_round_lost() {
        let det = detector();
        let frame = load_fixture("round_lost.png");
        let res = det.analyze(&frame);
        println!("round_lost.png -> {:?}", res);
        assert_eq!(res.state, GameState::RoundEnd);
        assert!(det.is_round_end(&frame));
        assert!(!det.is_buy_phase(&frame));
    }

    #[test]
    fn fixture_scoreboard_open() {
        let det = detector();
        let frame = load_fixture("scoreboard_open.png");
        let res = det.analyze(&frame);
        println!("scoreboard_open.png -> {:?}", res);
        assert_eq!(res.state, GameState::MenuOverlay);
        assert!(det.is_scoreboard_open(&frame));
        assert!(!det.is_buy_menu_open(&frame));
    }

    #[test]
    fn fixture_buy_menu() {
        let det = detector();
        let frame = load_fixture("buy_menu.png");
        let res = det.analyze(&frame);
        println!("buy_menu.png -> {:?}", res);
        assert_eq!(res.state, GameState::MenuOverlay);
        assert!(det.is_buy_menu_open(&frame));
        assert!(!det.is_scoreboard_open(&frame));
    }

    #[test]
    fn dark_smoke_does_not_trigger_scoreboard() {
        let det = detector();
        let smoke = solid_1080p([42, 42, 45, 255]);
        assert!(!det.is_scoreboard_open(&smoke));
        assert!(!det.is_buy_menu_open(&smoke));
        assert!(!det.is_flashed_or_obscured(&smoke));
    }

    #[test]
    fn bright_white_flash_triggers_menu_overlay_hold() {
        let det = detector();
        let flash = solid_1080p([250, 250, 250, 255]);
        assert!(det.is_flashed_or_obscured(&flash));
        assert_eq!(det.analyze(&flash).state, GameState::MenuOverlay);
    }

    #[test]
    fn non_1080p_frame_is_normalized_before_analysis() {
        let det = detector();
        let mut small = Frame {
            width: 320,
            height: 180,
            bgra: vec![250u8; 320 * 180 * 4],
            timestamp_sec: 1.0,
        };
        for px in small.bgra.chunks_exact_mut(4) {
            px[3] = 255;
        }
        assert_eq!(det.analyze(&small).state, GameState::MenuOverlay);
    }

    #[test]
    fn fixture_megamap_buy_phase() {
        let det = detector();
        let frame = load_fixture("megamap_buy_phase.png");
        let res = det.analyze(&frame);
        println!("megamap_buy_phase.png -> {:?}", res);
        assert!(det.is_megamap_open(&frame));
        assert_eq!(res.state, GameState::MenuOverlay);
    }

    #[test]
    fn fixture_megamap_plus_scoreboard() {
        let det = detector();
        let frame = load_fixture("megamap_plus_scoreboard.png");
        let res = det.analyze(&frame);
        println!("megamap_plus_scoreboard.png -> {:?}", res);
        assert!(det.is_megamap_open(&frame));
        assert_eq!(res.state, GameState::MenuOverlay);
    }

    #[test]
    fn fixture_low_hp_pulsing_alive() {
        let det = detector();
        let frame = load_fixture("low_hp_pulsing_alive.png");
        let res = det.analyze(&frame);
        println!("low_hp_pulsing_alive.png -> {:?}", res);
        assert!(det.is_alive(&frame));
        assert_eq!(res.state, GameState::LiveAlive);
    }

    #[test]
    fn fixture_suppressed_alive() {
        let det = detector();
        let frame = load_fixture("suppressed_alive.png");
        let res = det.analyze(&frame);
        println!("suppressed_alive.png -> {:?}", res);
        assert!(!det.is_megamap_open(&frame));
        assert!(det.is_alive(&frame));
        assert_eq!(res.state, GameState::LiveAlive);
    }

    #[test]
    fn fixture_breeze_orange_container_alive() {
        let det = detector();
        let frame = load_fixture("breeze_orange_container_alive.png");
        let res = det.analyze(&frame);
        println!("breeze_orange_container_alive.png -> {:?}", res);
        assert!(!det.is_megamap_open(&frame));
        assert!(!det.has_killed_by_panel(&frame));
        assert!(det.is_alive(&frame));
        assert_eq!(res.state, GameState::LiveAlive);
    }

    #[test]
    fn fixture_breeze_sunlit_hp_alive() {
        let det = detector();
        let frame = load_fixture("breeze_sunlit_hp_alive.png");
        let res = det.analyze(&frame);
        println!("breeze_sunlit_hp_alive.png -> {:?}", res);
        assert!(!det.is_megamap_open(&frame));
        assert!(det.is_alive(&frame));
        assert_eq!(res.state, GameState::SpikePlantedAlive);
    }

    #[test]
    fn fixture_killed_by_real_dead() {
        let det = detector();
        let frame = load_fixture("killed_by_real_dead.png");
        let res = det.analyze(&frame);
        println!("killed_by_real_dead.png -> {:?}", res);
        assert!(!det.is_megamap_open(&frame));
        assert!(det.has_killed_by_panel(&frame));
        assert!(!det.is_alive(&frame));
        assert!(matches!(
            res.state,
            GameState::LiveDead | GameState::SpikePlantedDead
        ));
    }

    #[test]
    fn fixture_iso_magenta_alive() {
        let det = detector();
        let frame = load_fixture("iso_magenta_alive.png");
        let res = det.analyze(&frame);
        println!("iso_magenta_alive.png -> {:?}", res);
        assert!(!det.is_megamap_open(&frame));
        assert!(!det.has_killed_by_panel(&frame));
        assert!(det.is_alive(&frame));
        assert_eq!(res.state, GameState::LiveAlive);
    }

    #[test]
    fn fixture_buy_phase_bright_wall() {
        let det = detector();
        let frame = load_fixture("buy_phase_bright_wall.png");
        let s = banner_stats(&frame);
        let res = det.analyze(&frame);
        println!(
            "buy_phase_bright_wall.png -> {:?} (w_top={:.3}, w_mid={:.3}, w_bot={:.3}, h_trans={})",
            res, s.w_top, s.w_mid, s.w_bot, s.h_trans
        );
        assert!(!det.is_megamap_open(&frame));
        assert!(det.is_buy_phase(&frame));
        assert_eq!(res.state, GameState::BuyPhase);
    }
}
