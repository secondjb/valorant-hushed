#![windows_subsystem = "windows"]

use std::fs;
use std::process::Command;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tray_icon::menu::{
    CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, TrayIconBuilder};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, VK_F10, VK_F9, VK_M,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, KillTimer, PostThreadMessageW, SetTimer, TranslateMessage, MSG,
    WM_APP, WM_HOTKEY, WM_TIMER,
};

use val_music::capture::DxgiCapture;
use val_music::config::{default_config_path, AppConfig, PauseStyle};
use val_music::detectors::HudDetector;
use val_music::frame::FrameSource;
use val_music::lockfile::{GateStatus, RiotLockfileGate};
use val_music::media::{list_media_sessions, GsmtcController};
use val_music::runner::{RuntimeLoop, RuntimeStatus};
use val_music::startup::{is_startup_enabled, set_startup_enabled};
use val_music::state_machine::GameState;

const WM_MENU_EVENT: u32 = WM_APP + 1;
const STATUS_REFRESH_MS: u32 = 1000;
const TOGGLE_HOTKEY_ID: i32 = 1;
const SINGLE_INSTANCE_MUTEX_NAME: &str = "Local\\HushedValMusicPauserSingleInstance";

struct SingleInstanceGuard(HANDLE);

impl SingleInstanceGuard {
    fn acquire(name: &str) -> Option<Self> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string; returned handle is owned by `SingleInstanceGuard`
        // and closed immediately on duplicate or on `Drop`.
        unsafe {
            let handle = CreateMutexW(None, false, PCWSTR(wide.as_ptr())).ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Self(handle))
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        // SAFETY: Handle was created by `CreateMutexW` and is owned exclusively by `self`.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

const GAME_MODES: &[(&str, &str)] = &[
    ("Competitive", "competitive"),
    ("Unrated", "unrated"),
    ("Swiftplay", "swiftplay"),
    ("Premier", "premier"),
    ("Spike Rush", "spikerush"),
    ("Custom Game", "custom"),
    ("Team Deathmatch", "hurm"),
    ("Deathmatch", "deathmatch"),
];

const PRE_PAUSE_PRESETS: &[(&str, u32)] = &[
    ("5s before round", 5),
    ("3s before round", 3),
    ("1s before round", 1),
    ("0s (at barrier drop)", 0),
];

const DEATH_DELAY_PRESETS: &[(&str, f32)] = &[
    ("Instant (0s)", 0.0),
    ("0.5s", 0.5),
    ("1.0s", 1.0),
    ("2.0s", 2.0),
];

const PAUSE_STYLE_PRESETS: &[(&str, PauseStyle, u8)] = &[
    ("Pause & Resume", PauseStyle::Pause, 15),
    ("Lower Volume to 20%", PauseStyle::Duck, 20),
    ("Lower Volume to 10%", PauseStyle::Duck, 10),
    ("Mute Audio (0%)", PauseStyle::Duck, 0),
];

const HOTKEY_PRESETS: &[(&str, &str)] = &[
    ("None", ""),
    ("Ctrl+Shift+M", "Ctrl+Shift+M"),
    ("Ctrl+Alt+M", "Ctrl+Alt+M"),
    ("F9", "F9"),
    ("F10", "F10"),
];

enum WorkerCommand {
    SetEnabled(bool),
    SetBenchmarkEnabled(bool),
    ReloadConfig(AppConfig),
    Stop,
}

fn main() {
    let Some(_instance_guard) = SingleInstanceGuard::acquire(SINGLE_INSTANCE_MUTEX_NAME) else {
        return;
    };
    let _ = run_tray();
}

fn run_tray() -> anyhow::Result<()> {
    let config_path = default_config_path();
    let mut cfg = AppConfig::load_or_create(&config_path)?;
    let detector = HudDetector::new(cfg.hud_boxes.clone())?;

    let initial_status = RuntimeStatus {
        enabled: true,
        gate: GateStatus::Inactive,
        state: GameState::Inactive,
        we_paused: false,
    };
    let shared_status = Arc::new(Mutex::new(initial_status.clone()));
    let worker_status = Arc::clone(&shared_status);

    let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCommand>();
    let worker_cfg = cfg.clone();

    let worker = thread::spawn(move || {
        let gate = RiotLockfileGate::default();
        let media = GsmtcController::new(
            worker_cfg.preferred_media_apps.clone(),
            worker_cfg.ignored_media_apps.clone(),
        )
        .with_style(worker_cfg.pause_style, worker_cfg.duck_volume_pct);
        let capture_factory = || -> anyhow::Result<Box<dyn FrameSource>> {
            Ok(Box::new(DxgiCapture::new()?))
        };

        let mut runtime =
            RuntimeLoop::new(worker_cfg, gate, detector, media, capture_factory, false);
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
                Ok(WorkerCommand::ReloadConfig(new_cfg)) => {
                    let _ = runtime.reload_config(new_cfg);
                    if let Ok(mut st) = worker_status.lock() {
                        *st = runtime.status();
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

    // Top-level menu
    let menu = Menu::new();
    let status_item = MenuItem::new(format_status_label(&initial_status), false, None);
    let enabled_item = CheckMenuItem::new("Enabled", true, true, None);

    // Pause Timing submenu
    let timing_menu = Submenu::new("Pause Timing", true);
    let mut timing_items: Vec<(MenuId, u32, CheckMenuItem)> = Vec::new();
    for (label, sec) in PRE_PAUSE_PRESETS {
        let item = CheckMenuItem::new(*label, true, cfg.pre_pause_buy_phase_sec == *sec, None);
        timing_menu.append(&item)?;
        timing_items.push((item.id().clone(), *sec, item));
    }

    // Game Modes submenu
    let modes_menu = Submenu::new("Game Modes", true);
    let mut mode_items: Vec<(MenuId, &'static str, CheckMenuItem)> = Vec::new();
    for (label, queue_id) in GAME_MODES {
        let item = CheckMenuItem::new(*label, true, cfg.is_queue_allowed(queue_id), None);
        modes_menu.append(&item)?;
        mode_items.push((item.id().clone(), *queue_id, item));
    }

    // Pause Style submenu
    let style_menu = Submenu::new("Pause Style", true);
    let mut style_items: Vec<(MenuId, PauseStyle, u8, CheckMenuItem)> = Vec::new();
    for (label, style, vol) in PAUSE_STYLE_PRESETS {
        let checked = matches_style(&cfg, *style, *vol);
        let item = CheckMenuItem::new(*label, true, checked, None);
        style_menu.append(&item)?;
        style_items.push((item.id().clone(), *style, *vol, item));
    }

    // Resume Delay on Death submenu
    let death_delay_menu = Submenu::new("Resume Delay on Death", true);
    let mut death_delay_items: Vec<(MenuId, f32, CheckMenuItem)> = Vec::new();
    for (label, sec) in DEATH_DELAY_PRESETS {
        let checked = (cfg.death_resume_delay_sec - *sec).abs() < 0.01;
        let item = CheckMenuItem::new(*label, true, checked, None);
        death_delay_menu.append(&item)?;
        death_delay_items.push((item.id().clone(), *sec, item));
    }

    // Music Player submenu (dynamic list of detected GSMTC sessions + Auto)
    let player_menu = Submenu::new("Music Player", true);
    let auto_player_item = CheckMenuItem::new(
        "Auto (Any Playing App)",
        true,
        cfg.preferred_media_apps.is_empty(),
        None,
    );
    let auto_player_id = auto_player_item.id().clone();
    player_menu.append(&auto_player_item)?;
    let mut dynamic_player_items: Vec<(MenuId, String, CheckMenuItem)> = Vec::new();
    let mut last_detected_apps: Vec<String> = Vec::new();
    refresh_player_menu(
        &player_menu,
        &cfg,
        &mut dynamic_player_items,
        &mut last_detected_apps,
    );

    // Toggle Hotkey submenu
    let hotkey_menu = Submenu::new("Toggle Hotkey", true);
    let mut hotkey_items: Vec<(MenuId, &'static str, CheckMenuItem)> = Vec::new();
    for (label, hk) in HOTKEY_PRESETS {
        let checked = cfg.toggle_hotkey.eq_ignore_ascii_case(hk);
        let item = CheckMenuItem::new(*label, true, checked, None);
        hotkey_menu.append(&item)?;
        hotkey_items.push((item.id().clone(), *hk, item));
    }

    // Standalone toggles
    let spectate_item = CheckMenuItem::new(
        "Keep music paused while spectating",
        true,
        cfg.keep_paused_while_spectating,
        None,
    );
    let alt_tab_item = CheckMenuItem::new(
        "Don't change music when Alt-Tabbed",
        true,
        cfg.only_when_focused,
        None,
    );
    let startup_item = CheckMenuItem::new("Start with Windows", true, is_startup_enabled(), None);
    let benchmark_item =
        CheckMenuItem::new("Benchmark Logging", true, cfg.benchmark_logging, None);
    let open_config_item = MenuItem::new("Open Config Folder", true, None);
    let reload_config_item = MenuItem::new("Reload Config", true, None);
    let exit_item = MenuItem::new("Exit", true, None);

    // Assemble menu
    menu.append(&status_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&enabled_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&timing_menu)?;
    menu.append(&modes_menu)?;
    menu.append(&style_menu)?;
    menu.append(&death_delay_menu)?;
    menu.append(&player_menu)?;
    menu.append(&spectate_item)?;
    menu.append(&alt_tab_item)?;
    menu.append(&hotkey_menu)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&startup_item)?;
    menu.append(&benchmark_item)?;
    menu.append(&open_config_item)?;
    menu.append(&reload_config_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&exit_item)?;

    let enabled_id = enabled_item.id().clone();
    let spectate_id = spectate_item.id().clone();
    let alt_tab_id = alt_tab_item.id().clone();
    let startup_id = startup_item.id().clone();
    let benchmark_id = benchmark_item.id().clone();
    let open_config_id = open_config_item.id().clone();
    let reload_config_id = reload_config_item.id().clone();
    let exit_id = exit_item.id().clone();

    apply_hotkey(&cfg.toggle_hotkey);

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

    // SAFETY: Creates a thread-local periodic timer for status label & player list updates.
    let timer_id = unsafe { SetTimer(None, 0, STATUS_REFRESH_MS, None) };
    let mut last_status_text = format_status_label(&initial_status);
    let mut last_tooltip = format_tooltip(&initial_status);
    let mut is_enabled = true;
    let mut tick_count: u64 = 0;

    let mut msg = MSG::default();
    // SAFETY: Standard Win32 message pump for tray-icon event & hotkey delivery.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).into() {
            if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == TOGGLE_HOTKEY_ID {
                is_enabled = !is_enabled;
                enabled_item.set_checked(is_enabled);
                let _ = cmd_tx.send(WorkerCommand::SetEnabled(is_enabled));
            } else if msg.message == WM_MENU_EVENT {
                let mut should_quit = false;
                let mut config_changed = false;

                while let Ok(event) = menu_rx.try_recv() {
                    if event.id == enabled_id {
                        is_enabled = enabled_item.is_checked();
                        let _ = cmd_tx.send(WorkerCommand::SetEnabled(is_enabled));
                    } else if event.id == spectate_id {
                        cfg.keep_paused_while_spectating = spectate_item.is_checked();
                        config_changed = true;
                    } else if event.id == alt_tab_id {
                        cfg.only_when_focused = alt_tab_item.is_checked();
                        config_changed = true;
                    } else if event.id == startup_id {
                        let want = startup_item.is_checked();
                        if set_startup_enabled(want).is_err() {
                            startup_item.set_checked(!want);
                        }
                    } else if event.id == benchmark_id {
                        let is_bench = benchmark_item.is_checked();
                        cfg.benchmark_logging = is_bench;
                        let _ = cfg.save(&config_path);
                        let _ = cmd_tx.send(WorkerCommand::SetBenchmarkEnabled(is_bench));
                    } else if event.id == open_config_id {
                        open_config_folder(&config_path);
                    } else if event.id == reload_config_id {
                        if let Ok(reloaded) = AppConfig::load_or_create(&config_path) {
                            cfg = reloaded;
                            sync_menu_from_config(
                                &cfg,
                                &timing_items,
                                &mode_items,
                                &style_items,
                                &death_delay_items,
                                &hotkey_items,
                                &auto_player_item,
                                &dynamic_player_items,
                                &spectate_item,
                                &alt_tab_item,
                                &benchmark_item,
                            );
                            apply_hotkey(&cfg.toggle_hotkey);
                            let _ = cmd_tx.send(WorkerCommand::ReloadConfig(cfg.clone()));
                        }
                    } else if event.id == exit_id {
                        should_quit = true;
                    } else if event.id == auto_player_id {
                        cfg.preferred_media_apps.clear();
                        auto_player_item.set_checked(true);
                        for (_, _, item) in &dynamic_player_items {
                            item.set_checked(false);
                        }
                        config_changed = true;
                    } else if let Some((_, sec, _)) =
                        timing_items.iter().find(|(id, _, _)| *id == event.id)
                    {
                        cfg.pre_pause_buy_phase_sec = *sec;
                        for (_, s, item) in &timing_items {
                            item.set_checked(*s == *sec);
                        }
                        config_changed = true;
                    } else if let Some((_, queue_id, item)) =
                        mode_items.iter().find(|(id, _, _)| *id == event.id)
                    {
                        cfg.set_queue_allowed(queue_id, item.is_checked());
                        config_changed = true;
                    } else if let Some((_, style, vol, _)) =
                        style_items.iter().find(|(id, _, _, _)| *id == event.id)
                    {
                        cfg.pause_style = *style;
                        cfg.duck_volume_pct = *vol;
                        for (_, s, v, item) in &style_items {
                            item.set_checked(matches_style(&cfg, *s, *v));
                        }
                        config_changed = true;
                    } else if let Some((_, sec, _)) =
                        death_delay_items.iter().find(|(id, _, _)| *id == event.id)
                    {
                        cfg.death_resume_delay_sec = *sec;
                        for (_, s, item) in &death_delay_items {
                            item.set_checked((*s - *sec).abs() < 0.01);
                        }
                        config_changed = true;
                    } else if let Some((_, hk, _)) =
                        hotkey_items.iter().find(|(id, _, _)| *id == event.id)
                    {
                        cfg.toggle_hotkey = (*hk).to_string();
                        for (_, h, item) in &hotkey_items {
                            item.set_checked(cfg.toggle_hotkey.eq_ignore_ascii_case(h));
                        }
                        apply_hotkey(&cfg.toggle_hotkey);
                        config_changed = true;
                    } else if let Some((_, app_key, _)) =
                        dynamic_player_items.iter().find(|(id, _, _)| *id == event.id)
                    {
                        cfg.preferred_media_apps = vec![app_key.clone()];
                        auto_player_item.set_checked(false);
                        for (_, key, item) in &dynamic_player_items {
                            item.set_checked(key == app_key);
                        }
                        config_changed = true;
                    }
                }

                if config_changed {
                    let _ = cfg.save(&config_path);
                    let _ = cmd_tx.send(WorkerCommand::ReloadConfig(cfg.clone()));
                }
                if should_quit {
                    break;
                }
            } else if msg.message == WM_TIMER {
                tick_count = tick_count.wrapping_add(1);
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
                // Refresh detected media apps every 5 seconds.
                if tick_count % 5 == 0 {
                    refresh_player_menu(
                        &player_menu,
                        &cfg,
                        &mut dynamic_player_items,
                        &mut last_detected_apps,
                    );
                }
            }

            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = UnregisterHotKey(None, TOGGLE_HOTKEY_ID);
        if timer_id != 0 {
            let _ = KillTimer(None, timer_id);
        }
    }

    let _ = cmd_tx.send(WorkerCommand::Stop);
    let _ = worker.join();
    drop(tray_icon);
    Ok(())
}

fn matches_style(cfg: &AppConfig, style: PauseStyle, vol: u8) -> bool {
    match (cfg.pause_style, style) {
        (PauseStyle::Pause, PauseStyle::Pause) => true,
        (PauseStyle::Duck, PauseStyle::Duck) => cfg.duck_volume_pct == vol,
        _ => false,
    }
}

fn friendly_app_name(app_id: &str) -> String {
    let lower = app_id.to_ascii_lowercase();
    if lower.contains("prism") {
        return "Prism Music Player".to_string();
    }
    if lower.contains("spotify") {
        return "Spotify".to_string();
    }
    if lower.contains("chrome") {
        return "Chrome".to_string();
    }
    if lower.contains("msedge") || lower.contains("edge") {
        return "Edge".to_string();
    }
    if lower.contains("firefox") {
        return "Firefox".to_string();
    }
    if lower.contains("brave") {
        return "Brave".to_string();
    }
    if lower.contains("opera") {
        return "Opera".to_string();
    }
    if lower.contains("vlc") {
        return "VLC".to_string();
    }
    if lower.contains("youtube") {
        return "YouTube Music".to_string();
    }
    if lower.contains("apple") || lower.contains("itunes") {
        return "Apple Music".to_string();
    }
    app_id
        .rsplit(['!', '\\', '/'])
        .next()
        .unwrap_or(app_id)
        .trim_end_matches(".exe")
        .to_string()
}

fn app_key_for(app_id: &str) -> String {
    let lower = app_id.to_ascii_lowercase();
    for known in [
        "prism", "spotify", "chrome", "msedge", "firefox", "brave", "opera", "vlc",
    ] {
        if lower.contains(known) {
            return known.to_string();
        }
    }
    app_id
        .rsplit(['!', '\\', '/'])
        .next()
        .unwrap_or(app_id)
        .trim_end_matches(".exe")
        .to_ascii_lowercase()
}

fn is_app_preferred(cfg: &AppConfig, key: &str) -> bool {
    cfg.preferred_media_apps
        .iter()
        .any(|p| p.eq_ignore_ascii_case(key))
}

fn refresh_player_menu(
    menu: &Submenu,
    cfg: &AppConfig,
    items: &mut Vec<(MenuId, String, CheckMenuItem)>,
    last_keys: &mut Vec<String>,
) {
    let mut keys: Vec<(String, String)> = Vec::new();
    // Always show Prism as a convenient default option.
    keys.push(("prism".to_string(), "Prism Music Player".to_string()));

    for snap in list_media_sessions() {
        let key = app_key_for(&snap.app_id);
        if !key.is_empty() && !keys.iter().any(|(k, _)| k == &key) {
            keys.push((key, friendly_app_name(&snap.app_id)));
        }
    }

    let key_only: Vec<String> = keys.iter().map(|(k, _)| k.clone()).collect();
    if key_only == *last_keys {
        return;
    }

    for (_, _, item) in items.drain(..) {
        let _ = menu.remove(&item);
    }
    for (key, label) in keys {
        let checked = is_app_preferred(cfg, &key);
        let item = CheckMenuItem::new(format!("Prefer: {label}"), true, checked, None);
        if menu.append(&item).is_ok() {
            items.push((item.id().clone(), key, item));
        }
    }
    *last_keys = key_only;
}

#[allow(clippy::too_many_arguments)]
fn sync_menu_from_config(
    cfg: &AppConfig,
    timing_items: &[(MenuId, u32, CheckMenuItem)],
    mode_items: &[(MenuId, &str, CheckMenuItem)],
    style_items: &[(MenuId, PauseStyle, u8, CheckMenuItem)],
    death_delay_items: &[(MenuId, f32, CheckMenuItem)],
    hotkey_items: &[(MenuId, &str, CheckMenuItem)],
    auto_player_item: &CheckMenuItem,
    dynamic_player_items: &[(MenuId, String, CheckMenuItem)],
    spectate_item: &CheckMenuItem,
    alt_tab_item: &CheckMenuItem,
    benchmark_item: &CheckMenuItem,
) {
    for (_, s, item) in timing_items {
        item.set_checked(cfg.pre_pause_buy_phase_sec == *s);
    }
    for (_, q, item) in mode_items {
        item.set_checked(cfg.is_queue_allowed(q));
    }
    for (_, s, v, item) in style_items {
        item.set_checked(matches_style(cfg, *s, *v));
    }
    for (_, d, item) in death_delay_items {
        item.set_checked((cfg.death_resume_delay_sec - *d).abs() < 0.01);
    }
    for (_, hk, item) in hotkey_items {
        item.set_checked(cfg.toggle_hotkey.eq_ignore_ascii_case(hk));
    }
    auto_player_item.set_checked(cfg.preferred_media_apps.is_empty());
    for (_, key, item) in dynamic_player_items {
        item.set_checked(is_app_preferred(cfg, key));
    }
    spectate_item.set_checked(cfg.keep_paused_while_spectating);
    alt_tab_item.set_checked(cfg.only_when_focused);
    benchmark_item.set_checked(cfg.benchmark_logging);
}

fn apply_hotkey(hotkey: &str) {
    // SAFETY: Standard Win32 thread hotkey registration/unregistration.
    unsafe {
        let _ = UnregisterHotKey(None, TOGGLE_HOTKEY_ID);
        let spec = match hotkey.trim().to_ascii_lowercase().as_str() {
            "ctrl+shift+m" => Some((MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT, VK_M.0 as u32)),
            "ctrl+alt+m" => Some((MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_M.0 as u32)),
            "f9" => Some((HOT_KEY_MODIFIERS(MOD_NOREPEAT.0), VK_F9.0 as u32)),
            "f10" => Some((HOT_KEY_MODIFIERS(MOD_NOREPEAT.0), VK_F10.0 as u32)),
            _ => None,
        };
        if let Some((mods, vk)) = spec {
            let _ = RegisterHotKey(None, TOGGLE_HOTKEY_ID, mods, vk);
        }
    }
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
        GateStatus::Inactive => "Status: Idle (waiting for match)".to_string(),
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
        return "Hushed — Disabled".to_string();
    }
    match &status.gate {
        GateStatus::Inactive => "Hushed — Idle".to_string(),
        GateStatus::UnfocusedHold { queue_id } => {
            format!("Hushed — Hold ({queue_id})")
        }
        GateStatus::Active { queue_id } => {
            format!("Hushed — {queue_id}: {:?}", status.state)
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

#[cfg(test)]
mod tests {
    use super::SingleInstanceGuard;

    #[test]
    fn single_instance_guard_blocks_second_acquire_until_dropped() {
        let name = format!("Local\\HushedTestSingleInstance_{}", std::process::id());
        let first = SingleInstanceGuard::acquire(&name);
        assert!(first.is_some(), "first acquire should succeed");
        assert!(
            SingleInstanceGuard::acquire(&name).is_none(),
            "second acquire while first is held should fail"
        );
        drop(first);
        let third = SingleInstanceGuard::acquire(&name);
        assert!(third.is_some(), "acquire after drop should succeed");
    }
}
