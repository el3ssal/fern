//! "Start with Windows": per-user autostart into the notification area.
//!
//! Windows only. The switch state lives in the registry value
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` → `Fern`, holding
//! `"<current_exe>" --tray`; there is no second copy in the app database, so
//! what Settings shows is always what Windows will actually run. The registry
//! is written first and any failure is returned to the caller — the UI never
//! flips optimistically.
//!
//! Debug/dev builds never write the value (a dev binary path must not become
//! the user's autostart entry) and report the feature as unavailable, which
//! hides the Settings row. Other platforms are unavailable too.
//!
//! Not covered by tests (needs a real Windows session): the registry
//! round-trip itself, Windows launching the value at sign-in, and the
//! `--tray` hidden start it triggers. The command-string building and the
//! availability rule are unit-tested on every platform.

use std::path::Path;

use anyhow::{Result, ensure};

/// Whether the autostart switch can be offered at all: release Windows only.
pub fn available() -> bool {
    cfg!(all(windows, not(debug_assertions))) && !desktop_common::is_dev_state()
}

/// Builds the Run-key command for `exe`: the quoted path plus `--tray`, so a
/// sign-in launch starts hidden in the notification area.
///
/// A path containing `"` is rejected: Windows paths cannot contain one, and
/// quoting it anyway would let the remainder of the path be parsed as extra
/// arguments. Non-UTF-8 paths are rejected for the same reason — a lossy
/// conversion would register a command that does not point at this binary.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn run_command(exe: &Path) -> Result<String> {
    let exe = exe
        .to_str()
        .filter(|path| !path.is_empty())
        .ok_or_else(|| anyhow::anyhow!("executable path is empty or not valid UTF-8"))?;
    ensure!(
        !exe.contains('"') && !exe.contains('\0'),
        "executable path cannot be quoted safely for autostart: {exe}"
    );
    Ok(format!("\"{}\" --tray", normalize_exe_path(exe)))
}

/// `current_exe` on Windows may return an extended-length path
/// (`\\?\C:\...`). Written verbatim into the Run key, Explorer does not
/// surface or launch it like a normal path, so the entry effectively does
/// not exist in Startup. Strip the prefix (and its UNC form) before use.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn normalize_exe_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\?\UNC\") {
        format!(r"\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\?\") {
        rest.to_owned()
    } else {
        path.to_owned()
    }
}

/// The executable path inside a Run-key command we wrote
/// (`"<exe>" --tray`), or `None` for anything else.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn parse_run_command(value: &str) -> Option<String> {
    let rest = value.trim().strip_prefix('"')?;
    let (exe, args) = rest.split_once('"')?;
    (args.trim() == "--tray").then(|| normalize_exe_path(exe))
}

/// Whether `value` is an autostart entry for a binary with `exe`'s file
/// name, wherever it currently lives. A downloaded test build moves
/// (Downloads, `fern (1).exe`, a new folder per version); the entry the
/// user opted into must follow it instead of silently reading as off and
/// vanishing from Startup.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn value_is_ours(value: &str, exe: &Path) -> bool {
    let Some(entry_exe) = parse_run_command(value) else {
        return false;
    };
    let file_name = |path: &str| {
        path.rsplit(['\\', '/'])
            .next()
            .unwrap_or(path)
            .to_ascii_lowercase()
    };
    exe.to_str().is_some_and(|exe| {
        file_name(&entry_exe) == file_name(&normalize_exe_path(exe))
    })
}

/// Whether autostart is on, read from the registry: an entry for this
/// binary counts even if it points at the folder a previous copy ran from
/// (`refresh_if_enabled` repoints it at startup).
pub fn enabled() -> bool {
    #[cfg(windows)]
    {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        platform::read().is_some_and(|value| value_is_ours(&value, &exe))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Self-heal at startup: if the user opted into autostart but the Run
/// value points at a moved/replaced copy of the binary, rewrite it to
/// this executable so the Startup entry always targets a real file.
/// Never creates an entry the user did not ask for.
pub fn refresh_if_enabled() {
    #[cfg(windows)]
    {
        if !available() {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let Ok(expected) = run_command(&exe) else {
            return;
        };
        if let Some(value) = platform::read()
            && value != expected
            && value_is_ours(&value, &exe)
            && let Err(err) = platform::write(&expected)
        {
            desktop_common::logging::log_error(
                "autostart",
                format!("failed to refresh the autostart entry to the current executable: {err:#}"),
            );
        }
    }
}

/// Writes or removes the Run-key value. Errors are returned, never swallowed,
/// so the Settings switch can stay on the registry's truth.
pub fn set_enabled(on: bool) -> Result<()> {
    ensure!(
        available(),
        "autostart is only available in release Windows builds"
    );
    #[cfg(windows)]
    {
        if on {
            let exe = std::env::current_exe()?;
            let command = run_command(&exe)?;
            platform::write(&command)?;
            // Read back: the switch must never claim on while the Run key
            // holds something else (or nothing).
            ensure!(
                platform::read().as_deref() == Some(command.as_str()),
                "autostart entry did not persist in the registry"
            );
            Ok(())
        } else {
            platform::remove()
        }
    }
    #[cfg(not(windows))]
    {
        let _ = on;
        anyhow::bail!("autostart is only available on Windows")
    }
}

#[cfg(windows)]
mod platform {
    use anyhow::Result;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
        REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW,
        RegQueryValueExW, RegSetValueExW,
    };
    use windows::core::HSTRING;

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "Fern";

    struct RegKey(HKEY);

    impl Drop for RegKey {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                let _ = unsafe { RegCloseKey(self.0) };
            }
        }
    }

    fn open(create: bool) -> Result<Option<RegKey>> {
        let subkey = HSTRING::from(RUN_KEY);
        let mut key = HKEY::default();
        let code = unsafe {
            if create {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    &subkey,
                    None,
                    None,
                    REG_OPTION_NON_VOLATILE,
                    KEY_QUERY_VALUE | KEY_SET_VALUE,
                    None,
                    &mut key,
                    None,
                )
            } else {
                RegOpenKeyExW(HKEY_CURRENT_USER, &subkey, None, KEY_QUERY_VALUE, &mut key)
            }
        };
        if code == ERROR_FILE_NOT_FOUND && !create {
            return Ok(None);
        }
        code.ok()?;
        Ok(Some(RegKey(key)))
    }

    /// The current `Fern` value, or `None` when absent/unreadable/not a string.
    pub(super) fn read() -> Option<String> {
        let key = open(false).ok()??;
        let name = HSTRING::from(VALUE_NAME);
        let mut kind = REG_VALUE_TYPE::default();
        let mut len = 0u32;
        let code =
            unsafe { RegQueryValueExW(key.0, &name, None, Some(&mut kind), None, Some(&mut len)) };
        if code != ERROR_SUCCESS || kind != REG_SZ || len == 0 || !len.is_multiple_of(2) {
            return None;
        }
        let mut data = vec![0u16; len as usize / 2];
        let code = unsafe {
            RegQueryValueExW(
                key.0,
                &name,
                None,
                Some(&mut kind),
                Some(data.as_mut_ptr().cast()),
                Some(&mut len),
            )
        };
        if code != ERROR_SUCCESS {
            return None;
        }
        data.truncate(len as usize / 2);
        let value = String::from_utf16(&data).ok()?;
        Some(value.trim_end_matches('\0').to_owned())
    }

    pub(super) fn write(command: &str) -> Result<()> {
        let key = open(true)?.expect("RegCreateKeyExW always yields a key on success");
        let name = HSTRING::from(VALUE_NAME);
        let bytes: Vec<u8> = command
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        unsafe { RegSetValueExW(key.0, &name, None, REG_SZ, Some(&bytes)) }.ok()?;
        Ok(())
    }

    pub(super) fn remove() -> Result<()> {
        let Some(key) = open(true)? else {
            return Ok(());
        };
        let name = HSTRING::from(VALUE_NAME);
        let code = unsafe { RegDeleteValueW(key.0, &name) };
        // Already absent is the desired end state, not a failure.
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        code.ok()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_command_quotes_the_exe_and_adds_tray() {
        assert_eq!(
            run_command(Path::new(r"C:\Program Files\Fern\fern.exe")).unwrap(),
            r#""C:\Program Files\Fern\fern.exe" --tray"#
        );
        assert_eq!(
            run_command(Path::new(r"C:\Users\Ahmed\AppData\Local\Fern\fern.exe")).unwrap(),
            r#""C:\Users\Ahmed\AppData\Local\Fern\fern.exe" --tray"#
        );
    }

    #[test]
    fn run_command_rejects_unquotable_paths() {
        assert!(run_command(Path::new("")).is_err());
        assert!(run_command(Path::new(r#"C:\Fern" --evil\fern.exe"#)).is_err());
    }

    #[test]
    fn extended_length_exe_paths_are_normalized_for_the_run_key() {
        assert_eq!(
            run_command(Path::new(r"\?\C:\Users\Ahmed\Downloads\fern.exe")).unwrap(),
            r#""C:\Users\Ahmed\Downloads\fern.exe" --tray"#
        );
        assert_eq!(
            normalize_exe_path(r"\?\UNC\server\share\fern.exe"),
            r"\server\share\fern.exe"
        );
        assert_eq!(
            normalize_exe_path(r"C:\Fern\fern.exe"),
            r"C:\Fern\fern.exe"
        );
    }

    #[test]
    fn a_moved_copy_still_counts_as_our_autostart_entry() {
        let exe = Path::new(r"C:\Users\Ahmed\Downloads\fern.exe");
        // Written by a previous copy in another folder: still ours, so the
        // switch stays on and startup refresh repoints it.
        assert!(value_is_ours(
            r#""C:\Users\Ahmed\AppData\Local\Fern\fern.exe" --tray"#,
            exe
        ));
        assert!(value_is_ours(
            r#""\?\C:\Users\Ahmed\Downloads\fern.exe" --tray"#,
            exe
        ));
        // Someone else's entry, or ours without the tray flag: not ours.
        assert!(!value_is_ours(r#""C:\Other\other.exe" --tray"#, exe));
        assert!(!value_is_ours(r#""C:\Fern\fern.exe""#, exe));
        assert!(!value_is_ours("fern.exe --tray", exe));
    }

    #[test]
    fn autostart_is_unavailable_in_debug_and_off_windows() {
        // Tests always run in a debug build, so the switch must never be
        // offered (and the registry never written) from here.
        assert!(!available());
        assert!(set_enabled(true).is_err());
        assert!(set_enabled(false).is_err());
    }
}
