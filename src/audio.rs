use std::collections::HashMap;
use std::path::Path;

use windows::core::{Interface, PWSTR};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    eMultimedia, eRender, IAudioSessionControl2, IAudioSessionEnumerator, IAudioSessionManager2,
    IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

#[derive(Debug, Clone)]
pub struct SavedVolume {
    pub volume: f32,
    pub muted: bool,
}

fn process_image_stem(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // SAFETY: Queries full image path for a running PID and closes the handle immediately.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let path_str = String::from_utf16_lossy(&buf[..len as usize]);
        let stem = Path::new(&path_str)
            .file_stem()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())?;
        Some(stem)
    }
}

fn matches_target_app(proc_stem: &str, targets: &[String]) -> bool {
    if proc_stem.is_empty() {
        return false;
    }
    targets.iter().any(|target| {
        let lower_target = target.to_ascii_lowercase();
        let target_no_ext = lower_target.strip_suffix(".exe").unwrap_or(&lower_target);
        lower_target.contains(proc_stem) || target_no_ext.contains(proc_stem)
    })
}

fn with_audio_session_enumerator<T, F>(f: F) -> anyhow::Result<T>
where
    F: FnOnce(&IAudioSessionEnumerator) -> anyhow::Result<T>,
{
    // SAFETY: Initializes COM for this thread (ignoring RPC_E_CHANGED_MODE if already STA),
    // enumerates default render device audio sessions, and invokes the callback.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
        let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
        let sessions = manager.GetSessionEnumerator()?;
        f(&sessions)
    }
}

/// Lowers (or mutes if `volume_pct == 0`) every active audio session matching `target_app_ids`.
/// Returns a map of `pid -> original (volume, muted)` for sessions that were changed.
pub fn duck_sessions(
    target_app_ids: &[String],
    volume_pct: u8,
) -> anyhow::Result<HashMap<u32, SavedVolume>> {
    let target_vol = (volume_pct.min(100) as f32) / 100.0;
    let should_mute = volume_pct == 0;
    let mut saved = HashMap::new();

    with_audio_session_enumerator(|sessions| unsafe {
        let count = sessions.GetCount()?;
        for i in 0..count {
            let Ok(control) = sessions.GetSession(i) else {
                continue;
            };
            let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(pid) = control2.GetProcessId() else {
                continue;
            };
            let Some(stem) = process_image_stem(pid) else {
                continue;
            };
            if !matches_target_app(&stem, target_app_ids) {
                continue;
            }
            let Ok(simple_vol) = control.cast::<ISimpleAudioVolume>() else {
                continue;
            };
            let Ok(orig_vol) = simple_vol.GetMasterVolume() else {
                continue;
            };
            let Ok(orig_mute) = simple_vol.GetMute() else {
                continue;
            };

            let _ = saved.entry(pid).or_insert(SavedVolume {
                volume: orig_vol,
                muted: orig_mute.as_bool(),
            });

            if should_mute {
                let _ = simple_vol.SetMute(true, std::ptr::null());
            } else {
                let _ = simple_vol.SetMasterVolume(orig_vol.min(target_vol), std::ptr::null());
            }
        }
        Ok(saved)
    })
}

/// Restores previously saved per-PID audio volumes/mute states.
pub fn restore_sessions(saved: &HashMap<u32, SavedVolume>) -> anyhow::Result<()> {
    if saved.is_empty() {
        return Ok(());
    }

    with_audio_session_enumerator(|sessions| unsafe {
        let count = sessions.GetCount()?;
        for i in 0..count {
            let Ok(control) = sessions.GetSession(i) else {
                continue;
            };
            let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(pid) = control2.GetProcessId() else {
                continue;
            };
            let Some(orig) = saved.get(&pid) else {
                continue;
            };
            let Ok(simple_vol) = control.cast::<ISimpleAudioVolume>() else {
                continue;
            };
            let _ = simple_vol.SetMasterVolume(orig.volume.clamp(0.0, 1.0), std::ptr::null());
            let _ = simple_vol.SetMute(orig.muted, std::ptr::null());
        }
        Ok(())
    })
}
