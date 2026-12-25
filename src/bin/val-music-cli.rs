use std::fs;
use std::path::PathBuf;

use anyhow::{bail, Context};
use clap::{Parser, Subcommand};

use val_music::config::HudBoxes;
use val_music::frame::{Frame, NormRect};
use val_music::video_source::FfmpegVideoSource;

#[derive(Parser)]
#[command(name = "val-music-cli", about = "Valorant Auto-Music-Pauser CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Extract 1080p calibration PNGs (raw + HudBoxes overlay) from a video recording.
    Calibrate {
        /// Path to the video file.
        video: PathBuf,
        /// Directory where extracted PNGs are saved.
        #[arg(long)]
        out_dir: PathBuf,
        /// Comma-separated timestamps in seconds (e.g. "210,222,275").
        #[arg(long)]
        timestamps: Option<String>,
        /// Also save cropped top_timer regions for digit template extraction.
        #[arg(long)]
        extract_digits: bool,
    },
}

const DEFAULT_TIMESTAMPS: &[f64] = &[
    15.0, 210.0, 222.0, 270.0, 282.0, 390.0, 462.0, 608.0,
];

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Calibrate {
            video,
            out_dir,
            timestamps,
            extract_digits,
        } => cmd_calibrate(video, out_dir, timestamps, extract_digits),
    }
}

fn cmd_calibrate(
    video: PathBuf,
    out_dir: PathBuf,
    timestamps_arg: Option<String>,
    extract_digits: bool,
) -> anyhow::Result<()> {
    fs::create_dir_all(&out_dir)
        .with_context(|| format!("failed to create out_dir {}", out_dir.display()))?;

    let timestamps: Vec<f64> = match timestamps_arg {
        Some(csv) => csv
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse::<f64>()
                    .with_context(|| format!("invalid timestamp '{s}'"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?,
        None => DEFAULT_TIMESTAMPS.to_vec(),
    };

    if timestamps.is_empty() {
        bail!("no timestamps provided");
    }

    let boxes = HudBoxes::default();

    for ts in timestamps {
        let frame = FfmpegVideoSource::grab_single_frame(&video, ts)
            .with_context(|| format!("failed to extract frame at {ts}s"))?;

        let label = format_ts(ts);
        let raw_path = out_dir.join(format!("frame_{label}.png"));
        frame.save_png(&raw_path)?;

        let mut annotated = frame.clone();
        draw_hud_boxes(&mut annotated, &boxes);
        let annotated_path = out_dir.join(format!("annotated_{label}.png"));
        annotated.save_png(&annotated_path)?;

        if extract_digits {
            let timer_crop = frame.crop_norm(boxes.top_timer);
            let crop_path = out_dir.join(format!("top_timer_{label}.png"));
            timer_crop.save_png(&crop_path)?;
        }

        println!("saved {} ({}s)", raw_path.display(), ts);
    }

    Ok(())
}

fn format_ts(ts: f64) -> String {
    if (ts.fract()).abs() < 1e-6 {
        format!("{:04}", ts.round() as i64)
    } else {
        format!("{:06.1}", ts).replace('.', "_")
    }
}

fn draw_hud_boxes(frame: &mut Frame, boxes: &HudBoxes) {
    // BGRA colors
    draw_rect_outline(frame, boxes.top_timer, [0, 255, 255, 255], 2); // yellow
    draw_rect_outline(frame, boxes.buy_phase_banner, [255, 255, 0, 255], 2); // cyan
    draw_rect_outline(frame, boxes.round_end_banner, [255, 0, 255, 255], 2); // magenta
    draw_rect_outline(frame, boxes.alive_hud, [0, 255, 0, 255], 2); // green
    draw_rect_outline(frame, boxes.spectator_banner, [0, 140, 255, 255], 2); // orange
    draw_rect_outline(frame, boxes.scoreboard_overlay, [255, 100, 0, 255], 2); // blue
}

fn draw_rect_outline(frame: &mut Frame, rect: NormRect, bgra: [u8; 4], thickness: u32) {
    if frame.width == 0 || frame.height == 0 {
        return;
    }
    let x1 = ((rect.x1.clamp(0.0, 1.0) * frame.width as f32).round() as u32)
        .min(frame.width.saturating_sub(1));
    let y1 = ((rect.y1.clamp(0.0, 1.0) * frame.height as f32).round() as u32)
        .min(frame.height.saturating_sub(1));
    let x2 = ((rect.x2.clamp(0.0, 1.0) * frame.width as f32).round() as u32)
        .clamp(x1, frame.width.saturating_sub(1));
    let y2 = ((rect.y2.clamp(0.0, 1.0) * frame.height as f32).round() as u32)
        .clamp(y1, frame.height.saturating_sub(1));

    let w = frame.width as usize;
    let h = frame.height as usize;

    let mut set_px = |x: u32, y: u32| {
        if (x as usize) < w && (y as usize) < h {
            let idx = ((y as usize) * w + (x as usize)) * 4;
            frame.bgra[idx..idx + 4].copy_from_slice(&bgra);
        }
    };

    for t in 0..thickness {
        let yt = y1.saturating_add(t).min(y2);
        let yb = y2.saturating_sub(t).max(y1);
        for x in x1..=x2 {
            set_px(x, yt);
            set_px(x, yb);
        }
        let xl = x1.saturating_add(t).min(x2);
        let xr = x2.saturating_sub(t).max(x1);
        for y in y1..=y2 {
            set_px(xl, y);
            set_px(xr, y);
        }
    }
}
