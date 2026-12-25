use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::Interface;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter3, IDXGIFactory1, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
    DXGI_QUERY_VIDEO_MEMORY_INFO,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

use crate::lockfile::GateStatus;
use crate::state_machine::GameState;

const FLUSH_INTERVAL_SEC: f64 = 5.0;
const CSV_HEADER: &str = "timestamp_utc,gate,state,cpu_total_pct,cpu_1core_pct,ram_ws_mb,ram_private_mb,gpu_vram_mb,frames_5s,capture_avg_ms,capture_max_ms,detect_avg_ms,detect_max_ms";

pub fn default_benchmark_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("ValMusicPauser").join("benchmark.csv")
}

pub fn default_benchmark_summary_path(csv_path: &Path) -> PathBuf {
    csv_path
        .parent()
        .map(|p| p.join("benchmark_summary.txt"))
        .unwrap_or_else(|| PathBuf::from("benchmark_summary.txt"))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessMetrics {
    pub cpu_total_pct: f64,
    pub cpu_1core_pct: f64,
    pub ram_ws_mb: f64,
    pub ram_private_mb: f64,
    pub gpu_vram_mb: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct CpuBaseline {
    proc_ticks: u64,
    wall_sec: f64,
}

#[derive(Debug, Clone, Default)]
struct BucketStats {
    intervals: u64,
    cpu_total_sum: f64,
    cpu_total_max: f64,
    cpu_1core_sum: f64,
    cpu_1core_max: f64,
    ram_ws_sum: f64,
    ram_ws_max: f64,
    ram_priv_sum: f64,
    ram_priv_max: f64,
    vram_sum: f64,
    vram_max: f64,
    frames: u64,
    capture_ms_sum: f64,
    capture_ms_max: f64,
    detect_ms_sum: f64,
    detect_ms_max: f64,
}

impl BucketStats {
    fn record_interval(&mut self, m: &ProcessMetrics) {
        self.intervals += 1;
        self.cpu_total_sum += m.cpu_total_pct;
        if m.cpu_total_pct > self.cpu_total_max {
            self.cpu_total_max = m.cpu_total_pct;
        }
        self.cpu_1core_sum += m.cpu_1core_pct;
        if m.cpu_1core_pct > self.cpu_1core_max {
            self.cpu_1core_max = m.cpu_1core_pct;
        }
        self.ram_ws_sum += m.ram_ws_mb;
        if m.ram_ws_mb > self.ram_ws_max {
            self.ram_ws_max = m.ram_ws_mb;
        }
        self.ram_priv_sum += m.ram_private_mb;
        if m.ram_private_mb > self.ram_priv_max {
            self.ram_priv_max = m.ram_private_mb;
        }
        self.vram_sum += m.gpu_vram_mb;
        if m.gpu_vram_mb > self.vram_max {
            self.vram_max = m.gpu_vram_mb;
        }
    }

    fn record_frame(&mut self, capture_ms: f64, detect_ms: f64) {
        self.frames += 1;
        self.capture_ms_sum += capture_ms;
        if capture_ms > self.capture_ms_max {
            self.capture_ms_max = capture_ms;
        }
        self.detect_ms_sum += detect_ms;
        if detect_ms > self.detect_ms_max {
            self.detect_ms_max = detect_ms;
        }
    }

    fn format_section(&self, title: &str) -> String {
        if self.intervals == 0 {
            return format!("{title}: (no samples)\n");
        }
        let n = self.intervals as f64;
        let cap_avg = if self.frames > 0 {
            self.capture_ms_sum / self.frames as f64
        } else {
            0.0
        };
        let det_avg = if self.frames > 0 {
            self.detect_ms_sum / self.frames as f64
        } else {
            0.0
        };
        format!(
            "{title} ({} intervals, {} frames):\n\
             \x20 CPU total : avg {:.3}%  peak {:.3}%\n\
             \x20 CPU 1-core: avg {:.3}%  peak {:.3}%\n\
             \x20 RAM WS    : avg {:.2} MB  peak {:.2} MB\n\
             \x20 RAM Priv  : avg {:.2} MB  peak {:.2} MB\n\
             \x20 GPU VRAM  : avg {:.2} MB  peak {:.2} MB\n\
             \x20 Capture   : avg {:.3} ms  peak {:.3} ms\n\
             \x20 Detect    : avg {:.3} ms  peak {:.3} ms\n",
            self.intervals,
            self.frames,
            self.cpu_total_sum / n,
            self.cpu_total_max,
            self.cpu_1core_sum / n,
            self.cpu_1core_max,
            self.ram_ws_sum / n,
            self.ram_ws_max,
            self.ram_priv_sum / n,
            self.ram_priv_max,
            self.vram_sum / n,
            self.vram_max,
            cap_avg,
            self.capture_ms_max,
            det_avg,
            self.detect_ms_max,
        )
    }
}

pub struct BenchmarkTracker {
    enabled: bool,
    csv_path: PathBuf,
    summary_path: PathBuf,
    cpu_baseline: Option<CpuBaseline>,
    window_start_sec: Option<f64>,
    window_frames: u64,
    window_capture_sum: f64,
    window_capture_max: f64,
    window_detect_sum: f64,
    window_detect_max: f64,
    idle_stats: BucketStats,
    active_stats: BucketStats,
    last_gate: GateStatus,
    last_state: GameState,
}

impl BenchmarkTracker {
    pub fn new(enabled: bool, csv_path: PathBuf) -> Self {
        let summary_path = default_benchmark_summary_path(&csv_path);
        Self {
            enabled,
            csv_path,
            summary_path,
            cpu_baseline: None,
            window_start_sec: None,
            window_frames: 0,
            window_capture_sum: 0.0,
            window_capture_max: 0.0,
            window_detect_sum: 0.0,
            window_detect_max: 0.0,
            idle_stats: BucketStats::default(),
            active_stats: BucketStats::default(),
            last_gate: GateStatus::Inactive,
            last_state: GameState::Inactive,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn csv_path(&self) -> &Path {
        &self.csv_path
    }

    pub fn summary_path(&self) -> &Path {
        &self.summary_path
    }

    pub fn set_enabled(&mut self, enabled: bool, now_sec: f64) {
        if self.enabled == enabled {
            return;
        }
        if !enabled {
            // Flush summary on disable.
            let _ = self.write_summary();
            self.cpu_baseline = None;
            self.window_start_sec = None;
            self.reset_window();
        } else {
            self.cpu_baseline = current_process_cpu_ticks().map(|ticks| CpuBaseline {
                proc_ticks: ticks,
                wall_sec: now_sec,
            });
            self.window_start_sec = Some(now_sec);
            self.reset_window();
        }
        self.enabled = enabled;
    }

    /// Record a step/frame and return the formatted CSV line if a 5s flush happened.
    pub fn record(
        &mut self,
        now_sec: f64,
        gate: &GateStatus,
        state: GameState,
        capture_ms: Option<f64>,
        detect_ms: Option<f64>,
    ) -> Option<String> {
        if !self.enabled {
            return None;
        }

        self.last_gate = gate.clone();
        self.last_state = state;

        if self.window_start_sec.is_none() {
            self.window_start_sec = Some(now_sec);
            self.cpu_baseline = current_process_cpu_ticks().map(|ticks| CpuBaseline {
                proc_ticks: ticks,
                wall_sec: now_sec,
            });
        }

        if let (Some(cap), Some(det)) = (capture_ms, detect_ms) {
            self.window_frames += 1;
            self.window_capture_sum += cap;
            if cap > self.window_capture_max {
                self.window_capture_max = cap;
            }
            self.window_detect_sum += det;
            if det > self.window_detect_max {
                self.window_detect_max = det;
            }
            if matches!(gate, GateStatus::Active { .. }) {
                self.active_stats.record_frame(cap, det);
            } else {
                self.idle_stats.record_frame(cap, det);
            }
        }

        let start = self.window_start_sec.unwrap_or(now_sec);
        if now_sec - start < FLUSH_INTERVAL_SEC {
            return None;
        }

        Some(self.flush_inner(now_sec))
    }

    /// Force-flush the current window (useful for shutdown or tests).
    pub fn flush(&mut self, now_sec: f64) -> Option<String> {
        if !self.enabled {
            return None;
        }
        Some(self.flush_inner(now_sec))
    }

    fn flush_inner(&mut self, now_sec: f64) -> String {
        let metrics = sample_process_metrics(&mut self.cpu_baseline, now_sec);
        let is_active = matches!(self.last_gate, GateStatus::Active { .. });
        if is_active {
            self.active_stats.record_interval(&metrics);
        } else {
            self.idle_stats.record_interval(&metrics);
        }

        let cap_avg = if self.window_frames > 0 {
            self.window_capture_sum / self.window_frames as f64
        } else {
            0.0
        };
        let det_avg = if self.window_frames > 0 {
            self.window_detect_sum / self.window_frames as f64
        } else {
            0.0
        };

        let gate_str = match &self.last_gate {
            GateStatus::Inactive => "Inactive".to_string(),
            GateStatus::UnfocusedHold { queue_id } => format!("Hold({queue_id})"),
            GateStatus::Active { queue_id } => format!("Active({queue_id})"),
        };

        let row = format!(
            "{},{},{:?},{:.3},{:.3},{:.2},{:.2},{:.2},{},{:.3},{:.3},{:.3},{:.3}",
            format_utc_iso(),
            gate_str,
            self.last_state,
            metrics.cpu_total_pct,
            metrics.cpu_1core_pct,
            metrics.ram_ws_mb,
            metrics.ram_private_mb,
            metrics.gpu_vram_mb,
            self.window_frames,
            cap_avg,
            self.window_capture_max,
            det_avg,
            self.window_detect_max,
        );

        let _ = self.append_csv_row(&row);
        let _ = self.write_summary();

        self.window_start_sec = Some(now_sec);
        self.reset_window();
        row
    }

    fn reset_window(&mut self) {
        self.window_frames = 0;
        self.window_capture_sum = 0.0;
        self.window_capture_max = 0.0;
        self.window_detect_sum = 0.0;
        self.window_detect_max = 0.0;
    }

    fn append_csv_row(&self, row: &str) -> std::io::Result<()> {
        if let Some(parent) = self.csv_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let need_header = !self.csv_path.exists()
            || fs::metadata(&self.csv_path)
                .map(|m| m.len() == 0)
                .unwrap_or(true);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.csv_path)?;
        if need_header {
            writeln!(file, "{CSV_HEADER}")?;
        }
        writeln!(file, "{row}")?;
        Ok(())
    }

    pub fn write_summary(&self) -> std::io::Result<()> {
        if let Some(parent) = self
            .summary_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let text = format!(
            "ValMusicPauser Benchmark Summary (updated {})\n\
             CSV log: {}\n\n\
             {}\n\
             {}",
            format_utc_iso(),
            self.csv_path.display(),
            self.idle_stats.format_section("Idle / Unfocused"),
            self.active_stats.format_section("Active (in-match)"),
        );
        fs::write(&self.summary_path, text)
    }
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn current_process_cpu_ticks() -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: GetCurrentProcess returns a pseudo-handle; output pointers are valid stack locals.
    unsafe {
        if GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
        .is_ok()
        {
            Some(filetime_to_u64(kernel).saturating_add(filetime_to_u64(user)))
        } else {
            None
        }
    }
}

fn query_process_ram_mb() -> (f64, f64) {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    counters.cb = size;
    // SAFETY: GetCurrentProcess returns a pseudo-handle; counters pointer and cb match the struct size.
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
            size,
        )
        .is_ok()
    };
    if ok {
        const MB: f64 = 1024.0 * 1024.0;
        (
            counters.WorkingSetSize as f64 / MB,
            counters.PrivateUsage as f64 / MB,
        )
    } else {
        (0.0, 0.0)
    }
}

fn query_process_vram_mb() -> f64 {
    // SAFETY: Standard DXGI factory creation and adapter memory query; released immediately on return.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return 0.0;
        };
        let Ok(adapter) = factory.EnumAdapters1(0) else {
            return 0.0;
        };
        let Ok(adapter3) = adapter.cast::<IDXGIAdapter3>() else {
            return 0.0;
        };
        let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        if adapter3
            .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info)
            .is_ok()
        {
            info.CurrentUsage as f64 / (1024.0 * 1024.0)
        } else {
            0.0
        }
    }
}

/// Sample current process CPU %, RAM MB (working set & private), and GPU VRAM MB.
pub fn sample_process_metrics(baseline: &mut Option<CpuBaseline>, now_sec: f64) -> ProcessMetrics {
    let (ram_ws_mb, ram_private_mb) = query_process_ram_mb();
    let gpu_vram_mb = query_process_vram_mb();

    let mut cpu_1core_pct = 0.0;
    let mut cpu_total_pct = 0.0;
    if let Some(ticks_now) = current_process_cpu_ticks() {
        if let Some(prev) = *baseline {
            let wall_dt = (now_sec - prev.wall_sec).max(0.001);
            let proc_dt_sec = ticks_now.saturating_sub(prev.proc_ticks) as f64 / 10_000_000.0;
            cpu_1core_pct = (proc_dt_sec / wall_dt) * 100.0;
            let cores = std::thread::available_parallelism()
                .map(|n| n.get() as f64)
                .unwrap_or(1.0);
            cpu_total_pct = cpu_1core_pct / cores;
        }
        *baseline = Some(CpuBaseline {
            proc_ticks: ticks_now,
            wall_sec: now_sec,
        });
    }

    ProcessMetrics {
        cpu_total_pct,
        cpu_1core_pct,
        ram_ws_mb,
        ram_private_mb,
        gpu_vram_mb,
    }
}

fn format_utc_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Simple UTC timestamp without pulling in chrono.
    let days = secs / 86400;
    let sod = secs % 86400;
    let h = sod / 3600;
    let m = (sod % 3600) / 60;
    let s = sod % 60;
    let (y, mo, d) = civil_from_days(days as i64);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Howard Hinnant's civil_from_days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_process_metrics_and_write_csv_and_summary() {
        let mut baseline = None;
        let _ = sample_process_metrics(&mut baseline, 0.0);
        let m = sample_process_metrics(&mut baseline, 1.0);
        assert!(m.ram_ws_mb > 0.1 && m.ram_ws_mb < 4096.0, "ws={}", m.ram_ws_mb);
        assert!(m.cpu_total_pct.is_finite() && m.cpu_total_pct >= 0.0);
        assert!(m.cpu_1core_pct.is_finite() && m.cpu_1core_pct >= 0.0);

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "val_music_bench_test_{}_{}",
            std::process::id(),
            nanos
        ));
        let csv = dir.join("benchmark.csv");
        let mut tracker = BenchmarkTracker::new(true, csv.clone());
        let row = tracker.record(
            0.0,
            &GateStatus::Active {
                queue_id: "competitive".to_string(),
            },
            GameState::LiveAlive,
            Some(1.5),
            Some(0.4),
        );
        assert!(row.is_none());
        let row = tracker.record(
            5.1,
            &GateStatus::Active {
                queue_id: "competitive".to_string(),
            },
            GameState::LiveAlive,
            Some(2.0),
            Some(0.6),
        );
        assert!(row.is_some());

        let csv_text = fs::read_to_string(&csv).expect("csv should exist");
        assert!(csv_text.starts_with(CSV_HEADER));
        assert_eq!(csv_text.lines().count(), 2);

        let summary_text =
            fs::read_to_string(tracker.summary_path()).expect("summary should exist");
        assert!(summary_text.contains("Active (in-match)"));
        assert!(summary_text.contains("Idle / Unfocused"));

        let _ = fs::remove_dir_all(&dir);
    }
}
