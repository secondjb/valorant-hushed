#![windows_subsystem = "windows"]

use std::fs;
use std::process::Command;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, KillTimer, PostThreadMessageW, SetTimer, TranslateMessage, MSG,
    WM_APP, WM_TIMER,
};

use val_music::capture::DxgiCapture;
use val_music::config::{default_config_path, AppConfig};
use val_music::detectors::HudDetector;
use val_music::frame::FrameSource;
use val_music::lockfile::{GateStatus, RiotLockfileGate};
use val_music::media::GsmtcController;
use val_music::runner::{RuntimeLoop, RuntimeStatus};
use val_music::state_machine::GameState;

const WM_MENU_EVENT: u32 = WM_APP + 1;
const STATUS_REFRESH_MS: u32 = 1000;

enum WorkerCommand {
    SetEnabled(bool),
    SetBenchmarkEnabled(bool),
    ReloadConfig,
    Stop,
}

fn main() {
    let _ = run_tray();
}

fn run_tray() -> anyhow::Result<()> {
    let config_path = default_config_path();
    let cfg = AppConfig::load_or_create(&config_path)?;
    let detector = HudDetector::new(cfg.hud_boxes.clone())?;

    let initial_benchmark_enabled = cfg.benchmark_logging;
    let initial_status = RuntimeStatus {
        enabled: true,
        gate: GateStatus::Inactive,
        state: GameState::Inactive,
        we_paused: false,
    };
    let shared_status = Arc::new(Mutex::new(initial_status.clone()));
    let worker_status = Arc::clone(&shared_status);

    let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCommand>();
    let worker_config_path = config_path.clone();

    let worker = thread::spawn(move || {
        let gate = RiotLockfileGate::default();
        let media = GsmtcController::new(
            cfg.preferred_media_apps.clone(),
            cfg.ignored_media_apps.clone(),
        );
        let capture_factory = || -> anyhow::Result<Box<dyn FrameSource>> {
            Ok(Box::new(DxgiCapture::new()?))
        };

        let mut runtime = RuntimeLoop::new(cfg, gate, detector, media, capture_factory, false);
        let start = Instant::now();

        loop {
            let sleep_dur = runtime
                .step(start.elapsed().as_secs_f64())
                .unwrap_or(Duration::from_secs(1));
            if let Ok(mut st) = worker_status.lock() {
                *st = runtime.status();
            }

            match cmd_rx.recv_timeout(sleep_dur) {
                Ok(WorkerCommand::SetEnabled(enabled)) => {
                    runtime.set_enabled(enabled);
                    if let Ok(mut st) = worker_status.lock() {
                        *st = runtime.status();
                    }
                }
                Ok(WorkerCommand::SetBenchmarkEnabled(enabled)) => {
                    runtime.set_benchmark_enabled(enabled);
                }
                Ok(WorkerCommand::ReloadConfig) => {
                    if let Ok(new_cfg) = AppConfig::load_or_create(&worker_config_path) {
                        let _ = runtime.reload_config(new_cfg);
                        if let Ok(mut st) = worker_status.lock() {
                            *st = runtime.status();
                        }
                    }
                }
                Ok(WorkerCommand::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    runtime.shutdown();
                    if let Ok(mut st) = worker_status.lock() {
                        *st = runtime.status();
                    }
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    });

    let menu = Menu::new();
    let status_item = MenuItem::new(format_status_label(&initial_status), false, None);
    let enabled_item = CheckMenuItem::new("Enabled", true, true, None);
    let benchmark_item =
        CheckMenuItem::new("Benchmark Logging", true, initial_benchmark_enabled, None);
    let open_config_item = MenuItem::new("Open Config Folder", true, None);
    let reload_config_item = MenuItem::new("Reload Config", true, None);
    let exit_item = MenuItem::new("Exit", true, None);

    menu.append(&status_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&enabled_item)?;
    menu.append(&benchmark_item)?;
    menu.append(&open_config_item)?;
    menu.append(&reload_config_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&exit_item)?;

    let enabled_id = enabled_item.id().clone();
    let benchmark_id = benchmark_item.id().clone();
    let open_config_id = open_config_item.id().clone();
    let reload_config_id = reload_config_item.id().clone();
    let exit_id = exit_item.id().clone();

    let icon = build_tray_icon()?;
    let tray_icon = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip(format_tooltip(&initial_status))
        .with_icon(icon)
        .build()?;

    let (menu_tx, menu_rx) = mpsc::channel::<MenuEvent>();
    // SAFETY: Returns the current Win32 thread identifier.
    let main_tid = unsafe { GetCurrentThreadId() };
    MenuEvent::set_event_handler(Some(move |event| {
        let _ = menu_tx.send(event);
        // SAFETY: Posting a custom WM_APP message wakes GetMessageW immediately.
        unsafe {
            let _ = PostThreadMessageW(
                main_tid,
                WM_MENU_EVENT,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }));

    // SAFETY: Creates a thread-local periodic timer for status label updates.
    let timer_id = unsafe { SetTimer(None, 0, STATUS_REFRESH_MS, None) };
    let mut last_status_text = format_status_label(&initial_status);
    let mut last_tooltip = format_tooltip(&initial_status);

    let mut msg = MSG::default();
    // SAFETY: Standard Win32 message pump for tray-icon event delivery.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).into() {
            if msg.message == WM_MENU_EVENT {
                let mut should_quit = false;
                while let Ok(event) = menu_rx.try_recv() {
                    if event.id == enabled_id {
                        let is_enabled = enabled_item.is_checked();
                        let _ = cmd_tx.send(WorkerCommand::SetEnabled(is_enabled));
                    } else if event.id == benchmark_id {
                        let is_bench = benchmark_item.is_checked();
                        let _ = cmd_tx.send(WorkerCommand::SetBenchmarkEnabled(is_bench));
                    } else if event.id == open_config_id {
                        open_config_folder(&config_path);
                    } else if event.id == reload_config_id {
                        let _ = cmd_tx.send(WorkerCommand::ReloadConfig);
                    } else if event.id == exit_id {
                        should_quit = true;
                    }
                }
                if should_quit {
                    break;
                }
            } else if msg.message == WM_TIMER {
                if let Ok(st) = shared_status.lock() {
                    let next_label = format_status_label(&st);
                    if next_label != last_status_text {
                        status_item.set_text(&next_label);
                        last_status_text = next_label;
                    }
                    let next_tip = format_tooltip(&st);
                    if next_tip != last_tooltip {
                        let _ = tray_icon.set_tooltip(Some(&next_tip));
                        last_tooltip = next_tip;
                    }
                }
            }

            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if timer_id != 0 {
            let _ = KillTimer(None, timer_id);
        }
    }

    let _ = cmd_tx.send(WorkerCommand::Stop);
    let _ = worker.join();
    drop(tray_icon);
    Ok(())
}

fn open_config_folder(config_path: &std::path::Path) {
    if let Some(dir) = config_path.parent() {
        let _ = fs::create_dir_all(dir);
        let _ = Command::new("explorer.exe").arg(dir).spawn();
    }
}

fn format_status_label(status: &RuntimeStatus) -> String {
    if !status.enabled {
        return "Status: Disabled".to_string();
    }
    match &status.gate {
        GateStatus::Inactive => "Status: Idle (Valorant not running)".to_string(),
        GateStatus::UnfocusedHold { queue_id } => {
            format!("Status: Hold ({queue_id}, alt-tabbed) — {:?}", status.state)
        }
        GateStatus::Active { queue_id } => {
            let music = if status.we_paused {
                " [paused]"
            } else {
                ""
            };
            format!("Status: Active ({queue_id}) — {:?}{music}", status.state)
        }
    }
}

fn format_tooltip(status: &RuntimeStatus) -> String {
    if !status.enabled {
        return "ValMusicPauser — Disabled".to_string();
    }
    match &status.gate {
        GateStatus::Inactive => "ValMusicPauser — Idle".to_string(),
        GateStatus::UnfocusedHold { queue_id } => {
            format!("ValMusicPauser — Hold ({queue_id})")
        }
        GateStatus::Active { queue_id } => {
            format!("ValMusicPauser — {queue_id}: {:?}", status.state)
        }
    }
}

/// Generates a crisp 32x32 RGBA rounded-square tray icon with a Valorant-red
/// border and teal eighth-note glyph so no external `.ico` file is required.
fn build_tray_icon() -> anyhow::Result<Icon> {
    const SIZE: usize = 32;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];

    for y in 0..SIZE {
        for x in 0..SIZE {
            let idx = (y * SIZE + x) * 4;
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let half = SIZE as f32 * 0.5;
            let radius = 6.0f32;
            let inset = 1.0f32;

            // Signed distance to rounded square.
            let qx = (fx - half).abs() - (half - inset - radius);
            let qy = (fy - half).abs() - (half - inset - radius);
            let ox = qx.max(0.0);
            let oy = qy.max(0.0);
            let dist = (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - radius;

            if dist > 0.5 {
                continue;
            }

            let alpha = ((0.5 - dist).clamp(0.0, 1.0) * 255.0).round() as u8;
            let mut color = if dist > -1.75 {
                // Valorant red border (#FF4655)
                [255u8, 70, 85, alpha]
            } else {
                // Deep Valorant slate fill (#0F1923)
                [15u8, 25, 35, alpha]
            };

            // Stylized eighth-note glyph in bright teal/white (#00F5D4).
            let dx_head = (fx - 13.0) / 4.2;
            let dy_head = (fy - 21.5) / 3.2;
            let in_head = dx_head * dx_head + dy_head * dy_head <= 1.0;
            let in_stem = (15.2..=18.0).contains(&fx) && (7.0..=21.5).contains(&fy);
            let in_flag = (17.5..=24.5).contains(&fx)
                && fy >= 7.0 + (fx - 17.5) * 0.55
                && fy <= 11.2 + (fx - 17.5) * 0.65;

            if in_head || in_stem || in_flag {
                color = [0u8, 245, 212, 255];
            }

            rgba[idx..idx + 4].copy_from_slice(&color);
        }
    }

    Ok(Icon::from_rgba(rgba, SIZE as u32, SIZE as u32)?)
}
