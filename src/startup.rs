use windows::core::PCWSTR;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ,
};

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE_NAME: &str = "Hushed";

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn is_startup_enabled() -> bool {
    let subkey = to_wide_null(RUN_KEY);
    let name = to_wide_null(VALUE_NAME);
    let mut hkey = HKEY::default();
    // SAFETY: Standard Win32 registry read on HKCU\...\Run.
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let mut data_len = 0u32;
        let exists = RegQueryValueExW(
            hkey,
            PCWSTR(name.as_ptr()),
            None,
            None,
            None,
            Some(&mut data_len),
        )
        .is_ok()
            && data_len > 0;
        let _ = RegCloseKey(hkey);
        exists
    }
}

pub fn set_startup_enabled(enabled: bool) -> anyhow::Result<()> {
    let subkey = to_wide_null(RUN_KEY);
    let name = to_wide_null(VALUE_NAME);
    let mut hkey = HKEY::default();
    // SAFETY: Standard Win32 registry write/delete on HKCU\...\Run.
    unsafe {
        let res = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if res.is_err() {
            anyhow::bail!("failed to open Windows startup registry key");
        }

        let op_result = if enabled {
            let exe = std::env::current_exe()?;
            let cmd = format!("\"{}\"", exe.display());
            let wide = to_wide_null(&cmd);
            let bytes =
                std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2);
            RegSetValueExW(hkey, PCWSTR(name.as_ptr()), 0, REG_SZ, Some(bytes))
        } else {
            RegDeleteValueW(hkey, PCWSTR(name.as_ptr()))
        };
        let _ = RegCloseKey(hkey);

        if enabled && op_result.is_err() {
            anyhow::bail!("failed to write Windows startup entry");
        }
    }
    Ok(())
}
