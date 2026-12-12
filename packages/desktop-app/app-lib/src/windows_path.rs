//! The user's `Path` on Windows: whether a newly opened terminal can run
//! `nodespace`, and adding or removing the CLI directory there.
//!
//! A new terminal's `PATH` is the machine `Path` followed by the user `Path`,
//! both read from the registry when Explorer starts the terminal. Running
//! `nodespace --version` from the app cannot answer that question: Windows
//! searches the directory the running executable loaded from before `PATH`,
//! and the installer puts `nodespace.exe` beside `nodespace-app.exe`, so the
//! probe always succeeds. Resolution here reads the two registry values
//! instead and never looks at the app's own directory.
//!
//! The string logic is platform-independent so it is tested on every
//! platform; only the registry and broadcast calls are Windows-only.

use std::path::{Path, PathBuf};

/// The extensions `cmd` and PowerShell try when `PATHEXT` is not set.
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// The entries of a `Path` value, without surrounding quotes or blanks.
fn entries(path_value: &str) -> impl Iterator<Item = &str> {
    path_value
        .split(';')
        .map(|entry| entry.trim().trim_matches('"'))
        .filter(|entry| !entry.is_empty())
}

/// Whether two directory spellings name the same directory, as Windows
/// compares them: case-insensitive, either separator, any trailing separator.
fn same_dir(a: &str, b: &str) -> bool {
    fn normalized(dir: &str) -> String {
        dir.replace('/', "\\").trim_end_matches('\\').to_lowercase()
    }
    normalized(a) == normalized(b)
}

/// Whether `program` resolves in one of the directories of `path_value`
/// (already expanded), trying each extension of `pathext`. `exists` is the
/// file check, passed in so the search is testable without real files.
pub(crate) fn resolves_in(
    path_value: &str,
    pathext: &str,
    program: &str,
    exists: impl Fn(&Path) -> bool,
) -> bool {
    let extensions: Vec<&str> = pathext
        .split(';')
        .map(str::trim)
        .filter(|ext| !ext.is_empty())
        .collect();
    entries(path_value).any(|dir| {
        extensions
            .iter()
            .any(|ext| exists(&Path::new(dir).join(format!("{program}{ext}"))))
    })
}

/// Whether `path_value` holds `dir`. Each entry is passed through `expand`
/// first, so `%USERPROFILE%\.nodespace\bin` matches the absolute directory.
pub(crate) fn contains_dir(path_value: &str, dir: &str, expand: impl Fn(&str) -> String) -> bool {
    entries(path_value).any(|entry| same_dir(&expand(entry), dir))
}

/// `path_value` with `dir` appended as its last entry.
pub(crate) fn with_dir_appended(path_value: &str, dir: &str) -> String {
    let kept = path_value.trim_end_matches(';');
    if kept.trim().is_empty() {
        dir.to_string()
    } else {
        format!("{kept};{dir}")
    }
}

/// `path_value` without any entry naming `dir`, every other entry kept as it
/// was written; `None` when no entry names it.
pub(crate) fn without_dir(
    path_value: &str,
    dir: &str,
    expand: impl Fn(&str) -> String,
) -> Option<String> {
    let mut removed = false;
    let kept: Vec<&str> = path_value
        .split(';')
        .filter(|raw| {
            let entry = raw.trim().trim_matches('"');
            let matches = !entry.is_empty() && same_dir(&expand(entry), dir);
            removed |= matches;
            !matches
        })
        .collect();
    removed.then(|| kept.join(";"))
}

/// The directory NodeSpace adds to the user `Path`: the CLI install
/// directory under `home` (`~/.nodespace/bin`, `bin-dev` for a debug build).
pub(crate) fn cli_dir(home: &Path) -> PathBuf {
    home.join(".nodespace")
        .join(nodespace_proto::socket::daemon_bin_dir_name(cfg!(
            debug_assertions
        )))
}

#[cfg(windows)]
pub(crate) use registry::{
    add_cli_dir, cli_dir_on_user_path, cli_on_new_terminal_path, remove_cli_dir,
};

#[cfg(windows)]
mod registry {
    use super::{
        cli_dir, contains_dir, resolves_in, with_dir_appended, without_dir, DEFAULT_PATHEXT,
    };
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, RegSetKeyValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, REG_EXPAND_SZ,
        REG_VALUE_TYPE, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
    };

    const USER_KEY: &str = "Environment";
    const MACHINE_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// A `Path` value as stored, unexpanded, with its registry type; `None`
    /// when the value does not exist.
    fn read_path(root: HKEY, subkey: &str) -> Result<Option<(String, REG_VALUE_TYPE)>, String> {
        let subkey = wide(subkey);
        let name = wide("Path");
        let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
        let mut kind: REG_VALUE_TYPE = 0;
        // The first read gives the size when the value does not fit; a value
        // that grows between two reads (another program writing it) is read
        // again at its new size.
        let mut bytes: u32 = 0;
        for _ in 0..3 {
            let mut buffer = vec![0u16; (bytes as usize).div_ceil(2) + 1];
            let mut size = (buffer.len() * 2) as u32;
            // SAFETY: the key and value names are NUL-terminated UTF-16
            // buffers and `buffer` holds `size` bytes; all outlive the call.
            let status = unsafe {
                RegGetValueW(
                    root,
                    subkey.as_ptr(),
                    name.as_ptr(),
                    flags,
                    &mut kind,
                    buffer.as_mut_ptr().cast(),
                    &mut size,
                )
            };
            match status {
                ERROR_SUCCESS => {
                    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
                    return Ok(Some((String::from_utf16_lossy(&buffer[..len]), kind)));
                }
                ERROR_FILE_NOT_FOUND => return Ok(None),
                ERROR_MORE_DATA => bytes = size,
                _ => {
                    return Err(format!(
                        "Could not read Path from the registry (error {status})"
                    ))
                }
            }
        }
        Err("Could not read Path from the registry: it kept changing while read".to_string())
    }

    /// `value` with its `%NAME%` references expanded from this process's
    /// environment, or unchanged when expansion fails.
    fn expand(value: &str) -> String {
        if !value.contains('%') {
            return value.to_string();
        }
        let source = wide(value);
        // SAFETY: a null destination of size 0 asks for the length needed.
        let needed = unsafe { ExpandEnvironmentStringsW(source.as_ptr(), std::ptr::null_mut(), 0) };
        if needed == 0 {
            return value.to_string();
        }
        let mut buffer = vec![0u16; needed as usize];
        // SAFETY: `buffer` holds `needed` UTF-16 units and outlives the call.
        let written =
            unsafe { ExpandEnvironmentStringsW(source.as_ptr(), buffer.as_mut_ptr(), needed) };
        if written == 0 || written > needed {
            return value.to_string();
        }
        String::from_utf16_lossy(&buffer[..written as usize - 1])
    }

    /// The machine `Path` followed by the user `Path`, expanded: what a
    /// terminal opened now gets, before any profile script adds to it.
    fn new_terminal_path() -> Result<String, String> {
        let machine = read_path(HKEY_LOCAL_MACHINE, MACHINE_KEY)?.map(|(value, _)| value);
        let user = read_path(HKEY_CURRENT_USER, USER_KEY)?.map(|(value, _)| value);
        Ok([machine, user]
            .into_iter()
            .flatten()
            .map(|value| expand(&value))
            .collect::<Vec<_>>()
            .join(";"))
    }

    /// Whether `nodespace` runs from a newly opened terminal. A registry
    /// that cannot be read counts as not found, so the step offers to add it.
    pub(crate) fn cli_on_new_terminal_path() -> bool {
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| DEFAULT_PATHEXT.to_string());
        match new_terminal_path() {
            Ok(path) => resolves_in(&path, &pathext, "nodespace", Path::is_file),
            Err(e) => {
                tracing::warn!("{e}");
                false
            }
        }
    }

    /// Whether the user `Path` holds NodeSpace's CLI directory.
    pub(crate) fn cli_dir_on_user_path(home: &Path) -> bool {
        let dir = cli_dir(home).display().to_string();
        matches!(
            read_path(HKEY_CURRENT_USER, USER_KEY),
            Ok(Some((value, _))) if contains_dir(&value, &dir, expand)
        )
    }

    fn write_user_path(value: &str, kind: REG_VALUE_TYPE) -> Result<(), String> {
        let subkey = wide(USER_KEY);
        let name = wide("Path");
        let data = wide(value);
        // SAFETY: every buffer is NUL-terminated UTF-16 and outlives the call;
        // the byte count covers `data` including its terminator.
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                name.as_ptr(),
                kind,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!("Could not write your user Path (error {status})"));
        }
        broadcast_environment_change();
        Ok(())
    }

    /// Tell running programs, Explorer above all, that the environment in
    /// the registry changed, so the terminals they start next get the new
    /// `Path`. Waits at most five seconds for a window that does not answer.
    fn broadcast_environment_change() {
        let area = wide("Environment");
        let mut result = 0usize;
        // SAFETY: `area` is a NUL-terminated UTF-16 buffer that outlives the
        // call, which returns once every top-level window answered or timed out.
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0,
                area.as_ptr() as isize,
                SMTO_ABORTIFHUNG,
                5000,
                &mut result,
            );
        }
    }

    /// Append the CLI directory to the user `Path`. Returns `false` when it
    /// is already there and nothing was written.
    pub(crate) fn add_cli_dir(home: &Path) -> Result<bool, String> {
        let dir = cli_dir(home).display().to_string();
        let (value, kind) =
            read_path(HKEY_CURRENT_USER, USER_KEY)?.unwrap_or((String::new(), REG_EXPAND_SZ));
        if contains_dir(&value, &dir, expand) {
            return Ok(false);
        }
        write_user_path(&with_dir_appended(&value, &dir), kind)?;
        Ok(true)
    }

    /// Remove the CLI directory from the user `Path`, keeping every other
    /// entry. Returns `false` when it was not there.
    pub(crate) fn remove_cli_dir(home: &Path) -> Result<bool, String> {
        let dir = cli_dir(home).display().to_string();
        let Some((value, kind)) = read_path(HKEY_CURRENT_USER, USER_KEY)? else {
            return Ok(false);
        };
        match without_dir(&value, &dir, expand) {
            Some(rest) => write_user_path(&rest, kind).map(|()| true),
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_expand(entry: &str) -> String {
        entry.to_string()
    }

    #[test]
    fn resolves_only_in_a_listed_directory_with_a_pathext_extension() {
        let present = Path::new(r"C:\Users\me\.nodespace\bin").join("nodespace.EXE");
        let exists = |p: &Path| p == present;
        assert!(resolves_in(
            r"C:\Windows;C:\Users\me\.nodespace\bin",
            DEFAULT_PATHEXT,
            "nodespace",
            exists
        ));
        // Only WindowsApps on the Path, as on a fresh install: not found,
        // whatever sits beside the app's own executable.
        assert!(!resolves_in(
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps",
            DEFAULT_PATHEXT,
            "nodespace",
            exists
        ));
        assert!(!resolves_in(
            r"C:\Users\me\.nodespace\bin",
            ".BAT",
            "nodespace",
            exists
        ));
    }

    #[test]
    fn resolves_in_a_quoted_entry() {
        let present = Path::new(r"C:\Program Files\x").join("nodespace.exe");
        assert!(resolves_in(
            r#""C:\Program Files\x";C:\Windows"#,
            ".exe",
            "nodespace",
            |p| p == present
        ));
    }

    #[test]
    fn contains_dir_ignores_case_trailing_separator_and_expands_entries() {
        let dir = r"C:\Users\me\.nodespace\bin";
        assert!(contains_dir(
            r"C:\A;c:\users\ME\.nodespace\bin\",
            dir,
            no_expand
        ));
        assert!(contains_dir(r"C:/Users/me/.nodespace/bin", dir, no_expand));
        assert!(!contains_dir(
            r"C:\Users\me\.nodespace\bin-dev",
            dir,
            no_expand
        ));
        let expand = |entry: &str| entry.replace("%USERPROFILE%", r"C:\Users\me");
        assert!(contains_dir(r"%USERPROFILE%\.nodespace\bin", dir, expand));
    }

    #[test]
    fn appending_adds_one_entry_at_the_end() {
        assert_eq!(with_dir_appended("", r"C:\d"), r"C:\d");
        assert_eq!(with_dir_appended(r"C:\a;", r"C:\d"), r"C:\a;C:\d");
        assert_eq!(
            with_dir_appended(r"%USERPROFILE%\x;C:\a", r"C:\d"),
            r"%USERPROFILE%\x;C:\a;C:\d"
        );
    }

    #[test]
    fn removing_keeps_every_other_entry_as_written() {
        let dir = r"C:\Users\me\.nodespace\bin";
        assert_eq!(
            without_dir(r"%A%\x;C:\Users\me\.nodespace\bin;;C:\b", dir, no_expand).as_deref(),
            Some(r"%A%\x;;C:\b")
        );
        assert_eq!(without_dir(r"C:\a;C:\b", dir, no_expand), None);
    }

    #[test]
    fn append_then_remove_restores_the_value() {
        let original = r"%USERPROFILE%\AppData\Local\Microsoft\WindowsApps";
        let dir = r"C:\Users\me\.nodespace\bin";
        let added = with_dir_appended(original, dir);
        assert!(contains_dir(&added, dir, no_expand));
        assert_eq!(
            without_dir(&added, dir, no_expand).as_deref(),
            Some(original)
        );
    }

    #[test]
    fn cli_dir_is_the_sidecar_install_directory() {
        let home = Path::new("/home/me");
        let name = nodespace_proto::socket::daemon_bin_dir_name(cfg!(debug_assertions));
        assert_eq!(cli_dir(home), home.join(".nodespace").join(name));
    }
}
