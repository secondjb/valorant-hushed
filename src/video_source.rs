use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};

use anyhow::{bail, Context};

use crate::frame::{Frame, FrameSource};

pub const VIDEO_FRAME_WIDTH: u32 = 1920;
pub const VIDEO_FRAME_HEIGHT: u32 = 1080;
pub const VIDEO_FRAME_BYTES: usize = (VIDEO_FRAME_WIDTH as usize) * (VIDEO_FRAME_HEIGHT as usize) * 4;

pub struct FfmpegVideoSource {
    child: Child,
    stdout: ChildStdout,
    fps: f32,
    start_sec: f64,
    frame_idx: u64,
    eof: bool,
}

impl FfmpegVideoSource {
    pub fn open(
        video_path: &Path,
        fps: f32,
        start_sec: Option<f64>,
        duration_sec: Option<f64>,
    ) -> anyhow::Result<Self> {
        if !fps.is_finite() || fps <= 0.0 {
            bail!("fps must be a positive finite number, got {fps}");
        }
        if !video_path.exists() {
            bail!("video file does not exist: {}", video_path.display());
        }

        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "error"]);

        if let Some(start) = start_sec {
            cmd.args(["-ss", &format!("{start:.3}")]);
        }
        if let Some(dur) = duration_sec {
            cmd.args(["-t", &format!("{dur:.3}")]);
        }

        cmd.arg("-i").arg(video_path);
        cmd.args([
            "-vf",
            &format!("fps={fps},scale={VIDEO_FRAME_WIDTH}:{VIDEO_FRAME_HEIGHT}"),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgra",
            "-",
        ]);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn ffmpeg for {}", video_path.display()))?;
        let stdout = child
            .stdout
            .take()
            .context("failed to capture ffmpeg stdout")?;

        Ok(Self {
            child,
            stdout,
            fps,
            start_sec: start_sec.unwrap_or(0.0),
            frame_idx: 0,
            eof: false,
        })
    }

    pub fn grab_single_frame(video_path: &Path, timestamp_sec: f64) -> anyhow::Result<Frame> {
        if !video_path.exists() {
            bail!("video file does not exist: {}", video_path.display());
        }

        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &format!("{timestamp_sec:.3}"),
            "-i",
        ]);
        cmd.arg(video_path);
        cmd.args([
            "-frames:v",
            "1",
            "-vf",
            &format!("scale={VIDEO_FRAME_WIDTH}:{VIDEO_FRAME_HEIGHT}"),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgra",
            "-",
        ]);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn ffmpeg for {}", video_path.display()))?;
        let mut stdout = child
            .stdout
            .take()
            .context("failed to capture ffmpeg stdout")?;

        let mut buf = vec![0u8; VIDEO_FRAME_BYTES];
        let read = read_exact_or_eof(&mut stdout, &mut buf)?;
        let _ = child.wait();

        if read != VIDEO_FRAME_BYTES {
            bail!(
                "expected {VIDEO_FRAME_BYTES} bytes for frame at {timestamp_sec:.3}s, got {read}"
            );
        }

        Ok(Frame {
            width: VIDEO_FRAME_WIDTH,
            height: VIDEO_FRAME_HEIGHT,
            bgra: buf,
            timestamp_sec,
        })
    }
}

impl FrameSource for FfmpegVideoSource {
    fn next_frame(&mut self) -> anyhow::Result<Option<Frame>> {
        if self.eof {
            return Ok(None);
        }

        let mut buf = vec![0u8; VIDEO_FRAME_BYTES];
        let read = read_exact_or_eof(&mut self.stdout, &mut buf)?;

        if read == 0 {
            self.eof = true;
            return Ok(None);
        }
        if read < VIDEO_FRAME_BYTES {
            self.eof = true;
            bail!(
                "truncated rawvideo frame from ffmpeg: got {read} of {VIDEO_FRAME_BYTES} bytes at frame {}",
                self.frame_idx
            );
        }

        let timestamp_sec = self.start_sec + (self.frame_idx as f64) / (self.fps as f64);
        self.frame_idx += 1;

        Ok(Some(Frame {
            width: VIDEO_FRAME_WIDTH,
            height: VIDEO_FRAME_HEIGHT,
            bgra: buf,
            timestamp_sec,
        }))
    }
}

impl Drop for FfmpegVideoSource {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_exact_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> anyhow::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).context("failed to read rawvideo frame from ffmpeg stdout"),
        }
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const SAMPLE_VIDEO: &str =
        r"C:\Users\b1a7e\Videos\Insights Capture\VALORANT - 2026-12-20T22-15-51.mp4";

    #[test]
    fn ffmpeg_video_source_reads_1s_slice_at_4fps() {
        let path = PathBuf::from(SAMPLE_VIDEO);
        if !path.exists() {
            eprintln!("skipping test: sample video not found at {}", path.display());
            return;
        }

        let mut source =
            FfmpegVideoSource::open(&path, 4.0, Some(210.0), Some(1.0)).expect("open video");

        let mut timestamps = Vec::new();
        while let Some(frame) = source.next_frame().expect("next frame") {
            assert_eq!(frame.width, 1920);
            assert_eq!(frame.height, 1080);
            assert_eq!(frame.bgra.len(), 1920 * 1080 * 4);
            timestamps.push(frame.timestamp_sec);
        }

        assert_eq!(timestamps.len(), 4, "expected 4 frames in 1s at 4 fps, got {timestamps:?}");
        for pair in timestamps.windows(2) {
            assert!(
                pair[1] > pair[0],
                "timestamps must strictly increase: {timestamps:?}"
            );
        }
        assert!((timestamps[0] - 210.0).abs() < 1e-6);
    }
}
