//! The NodeSpace PATH line in shell rc files on macOS and Linux: which file
//! the login shell reads, the block NodeSpace writes there, and removing it
//! again. Windows has no rc file to edit; it keeps the PATH in the registry
//! (`crate::windows_path`).

use super::onboarding::{PathConfigResult, PathFileOutcome, PathFileReport};
use std::path::{Path, PathBuf};

/// The comment line that opens the block NodeSpace writes into an rc file.
const BLOCK_COMMENT: &str = "# NodeSpace CLI";
/// The sidecar directory a build installs the CLI into: `bin` for a release
/// build, `bin-dev` for a debug build, so the PATH line must follow the build.
fn bin_dir_name() -> &'static str {
    nodespace_proto::socket::daemon_bin_dir_name(cfg!(debug_assertions))
}

/// The one line that follows [`BLOCK_COMMENT`], per shell family, for the
/// sidecar directory `dir`.
fn posix_export(dir: &str) -> String {
    format!("export PATH=\"$HOME/.nodespace/{dir}:$PATH\"")
}

fn fish_export(dir: &str) -> String {
    format!("fish_add_path $HOME/.nodespace/{dir}")
}

fn export_block(export: &str) -> String {
    format!("\n{BLOCK_COMMENT}\n{export}\n")
}

/// True when `line` is an export line NodeSpace writes for either build flavour.
fn is_export_line(line: &str) -> bool {
    nodespace_proto::socket::DAEMON_BIN_DIR_NAMES
        .iter()
        .any(|dir| line == posix_export(dir) || line == fish_export(dir))
}

/// Byte ranges of every block NodeSpace wrote into `content`: the
/// [`BLOCK_COMMENT`] line immediately followed by one of the exact export
/// lines (line endings and trailing blanks ignored), plus the single blank
/// separator line written before it. Anything else mentioning the path (a
/// commented-out line, the user's own export, a line inside an `if`) is not
/// ours and is never matched.
fn nodespace_blocks(content: &str) -> Vec<std::ops::Range<usize>> {
    let mut lines = Vec::new();
    let mut offset = 0;
    for raw in content.split_inclusive('\n') {
        lines.push((offset, raw.len(), raw.trim_end()));
        offset += raw.len();
    }
    let mut blocks = Vec::new();
    let mut i = 0;
    while i + 1 < lines.len() {
        let (start, _, text) = lines[i];
        let (next_start, next_len, next) = lines[i + 1];
        if text == BLOCK_COMMENT && is_export_line(next) {
            let mut from = start;
            if i > 0
                && lines[i - 1].2.is_empty()
                && !blocks
                    .iter()
                    .any(|b: &std::ops::Range<usize>| b.end > lines[i - 1].0)
            {
                from = lines[i - 1].0;
            }
            blocks.push(from..next_start + next_len);
            i += 2;
        } else {
            i += 1;
        }
    }
    blocks
}

/// True when the file has at least one newline and every one is `\r\n`; a
/// mixed or LF file gets LF.
fn all_newlines_are_crlf(content: &str) -> bool {
    let newlines = content.matches('\n').count();
    newlines > 0 && newlines == content.matches("\r\n").count()
}

/// Resolve a symlinked dotfile to the file it points at, so an edit lands on
/// the real target instead of replacing the link with a regular file.
fn resolve_symlink(path: &Path) -> std::path::PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    // A dangling link: follow it one hop at a time, without requiring the end
    // to exist.
    let mut current = path.to_path_buf();
    for _ in 0..40 {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => match std::fs::read_link(&current) {
                Ok(target) => {
                    current = current
                        .parent()
                        .map_or(target.clone(), |parent| parent.join(&target));
                }
                Err(_) => break,
            },
            _ => break,
        }
    }
    current
}

/// Replace `path`'s content atomically: write a temp file in the same
/// directory, flush it, copy the original's permissions, and rename it over
/// the target (following a symlink). A failure at any step leaves the
/// original file untouched and removes the temp file.
fn write_rc_atomically(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let target = resolve_symlink(path);
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "rc".to_string());
    let tmp = target.with_file_name(format!(".{name}.nodespace-tmp-{}", std::process::id()));
    let staged = (|| {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(content)?;
        if let Ok(meta) = std::fs::metadata(&target) {
            file.set_permissions(meta.permissions())?;
        }
        file.sync_all()
    })();
    if let Err(e) = staged.and_then(|()| std::fs::rename(&tmp, &target)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    #[cfg(unix)]
    if let Some(dir) = target.parent() {
        // Best effort: the content is already in place.
        let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    }
    Ok(())
}

async fn write_rc_file(path: &Path, content: String) -> Result<(), String> {
    let owned = path.to_path_buf();
    tokio::task::spawn_blocking(move || write_rc_atomically(&owned, content.as_bytes()))
        .await
        .map_err(|e| format!("Failed to write {}: {e}", path.display()))?
        .map_err(|e| format!("Failed to write {}: {e}", path.display()))
}

/// The user's login shell, as far as PATH setup needs to tell them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoginShell {
    Zsh,
    Bash,
    Fish,
    /// Anything else (sh, dash, ksh, unset): the POSIX `~/.profile`.
    Other,
}

impl LoginShell {
    pub(super) fn from_env(shell: Option<&str>) -> Self {
        let name = shell
            .and_then(|s| Path::new(s).file_name())
            .and_then(|n| n.to_str());
        match name {
            Some("zsh") => Self::Zsh,
            Some("bash") => Self::Bash,
            Some("fish") => Self::Fish,
            _ => Self::Other,
        }
    }

    /// The block to write for the sidecar directory `dir`.
    fn export_line(self, dir: &str) -> String {
        match self {
            Self::Fish => export_block(&fish_export(dir)),
            _ => export_block(&posix_export(dir)),
        }
    }
}

/// Every file NodeSpace may have written its PATH line to: what the app's
/// wizard writes and what the installer script writes. Detection, writing and
/// removal all use this one set, so a second run never duplicates the line and
/// an uninstall leaves none behind.
pub(super) fn known_rc_files(home: &Path) -> Vec<PathBuf> {
    vec![
        home.join(".zshrc"),
        home.join(".bash_profile"),
        home.join(".bashrc"),
        home.join(".profile"),
        home.join(".config").join("fish").join("config.fish"),
    ]
}

/// The one file the line is written to for `shell` when no known file has it.
fn target_rc_file(home: &Path, shell: LoginShell) -> PathBuf {
    match shell {
        LoginShell::Zsh => home.join(".zshrc"),
        LoginShell::Fish => home.join(".config").join("fish").join("config.fish"),
        LoginShell::Bash => bash_target(home, cfg!(target_os = "macos")),
        LoginShell::Other => home.join(".profile"),
    }
}

/// Bash reads `~/.bash_profile` in a login shell and `~/.bashrc` otherwise.
/// macOS terminals always open login shells, which never read `~/.bashrc`, so
/// it is always `~/.bash_profile` there; elsewhere `~/.bashrc`, unless the
/// user already keeps a `~/.bash_profile`.
fn bash_target(home: &Path, macos: bool) -> PathBuf {
    let bash_profile = home.join(".bash_profile");
    if macos || bash_profile.exists() {
        bash_profile
    } else {
        home.join(".bashrc")
    }
}

/// Return true if the PATH export line is already present in the given file.
async fn file_contains_nodespace_path(path: &Path) -> bool {
    match tokio::fs::read_to_string(path).await {
        Ok(content) => !nodespace_blocks(&content).is_empty(),
        Err(_) => false,
    }
}

/// True when any known rc file carries the NodeSpace PATH line.
pub(super) async fn any_rc_file_has_path(home: &Path) -> bool {
    for file in known_rc_files(home) {
        if file_contains_nodespace_path(&file).await {
            return true;
        }
    }
    false
}

/// Append `line` to `path`, creating the file (and its directory) when it does
/// not exist. A file that already has the PATH line is left alone.
async fn append_path_to_file(path: &Path, line: &str) -> Result<PathFileOutcome, String> {
    let existing = match tokio::fs::read_to_string(path).await {
        Ok(content) => Some(content),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("Failed to read {}: {e}", path.display())),
    };
    if existing
        .as_deref()
        .is_some_and(|content| !nodespace_blocks(content).is_empty())
    {
        return Ok(PathFileOutcome::Unchanged);
    }
    let created = existing.is_none();
    let mut content = existing.unwrap_or_default();
    if created {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
        }
        content.push_str(line.trim_start_matches('\n'));
    } else if all_newlines_are_crlf(&content) {
        content.push_str(&line.replace('\n', "\r\n"));
    } else {
        content.push_str(line);
    }
    write_rc_file(path, content).await?;
    Ok(if created {
        PathFileOutcome::Created
    } else {
        PathFileOutcome::Written
    })
}

/// Put the PATH line where `shell` will read it, unless a known rc file
/// already has it (never a second export). Fails, naming the file, rather than
/// reporting a write that did not happen.
async fn apply_path_config(home: &Path, shell: LoginShell) -> Result<Vec<PathFileReport>, String> {
    let mut present = Vec::new();
    for file in known_rc_files(home) {
        if file_contains_nodespace_path(&file).await {
            present.push(PathFileReport {
                path: file.display().to_string(),
                outcome: PathFileOutcome::Unchanged,
            });
        }
    }
    if !present.is_empty() {
        return Ok(present);
    }
    let target = target_rc_file(home, shell);
    let outcome = append_path_to_file(&target, &shell.export_line(bin_dir_name())).await?;
    Ok(vec![PathFileReport {
        path: target.display().to_string(),
        outcome,
    }])
}

/// The decision behind [`configure_path`], with the machine-dependent inputs
/// (home, login shell, whether the CLI already resolves) passed in.
pub(super) async fn configure_path_at(
    home: &Path,
    shell: LoginShell,
    cli_on_path: bool,
) -> Result<PathConfigResult, String> {
    if cli_on_path {
        return Ok(PathConfigResult {
            already_on_path: true,
            files: Vec::new(),
            restart_required: false,
        });
    }
    let files = apply_path_config(home, shell).await?;
    Ok(PathConfigResult {
        already_on_path: false,
        files,
        restart_required: true,
    })
}

/// Remove the blocks NodeSpace wrote from a shell file (see
/// [`nodespace_blocks`]); every other line, including its line endings, is
/// kept byte for byte. Returns `true` if modified.
pub(super) async fn remove_path_from_file(path: &Path) -> Result<bool, String> {
    let content = match tokio::fs::read_to_string(path).await {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("Failed to read {}: {e}", path.display())),
    };
    let blocks = nodespace_blocks(&content);
    if blocks.is_empty() {
        return Ok(false);
    }
    let mut result = String::with_capacity(content.len());
    let mut cursor = 0;
    for block in blocks {
        result.push_str(&content[cursor..block.start]);
        cursor = block.end;
    }
    result.push_str(&content[cursor..]);
    write_rc_file(path, result).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    const POSIX_EXPORT: &str = "export PATH=\"$HOME/.nodespace/bin:$PATH\"";
    const POSIX_EXPORT_LINE: &str =
        "\n# NodeSpace CLI\nexport PATH=\"$HOME/.nodespace/bin:$PATH\"\n";
    const FISH_EXPORT_LINE: &str = "\n# NodeSpace CLI\nfish_add_path $HOME/.nodespace/bin\n";

    #[test]
    fn the_export_line_follows_the_build_flavour() {
        assert_eq!(
            LoginShell::Zsh.export_line("bin-dev"),
            "\n# NodeSpace CLI\nexport PATH=\"$HOME/.nodespace/bin-dev:$PATH\"\n"
        );
        assert_eq!(
            LoginShell::Fish.export_line("bin-dev"),
            "\n# NodeSpace CLI\nfish_add_path $HOME/.nodespace/bin-dev\n"
        );
        assert_eq!(LoginShell::Zsh.export_line("bin"), POSIX_EXPORT_LINE);
        assert_eq!(LoginShell::Fish.export_line("bin"), FISH_EXPORT_LINE);
    }

    #[test]
    fn blocks_of_either_flavour_are_recognised() {
        for dir in ["bin", "bin-dev"] {
            for block in [
                LoginShell::Zsh.export_line(dir),
                LoginShell::Fish.export_line(dir),
            ] {
                let content = format!("keep\n{block}after\n");
                let ranges = nodespace_blocks(&content);
                assert_eq!(ranges.len(), 1, "{dir}: {content:?}");
                let mut rest = content.clone();
                rest.replace_range(ranges[0].clone(), "");
                assert_eq!(rest, "keep\nafter\n");
            }
        }
        assert!(nodespace_blocks(
            "# NodeSpace CLI\nexport PATH=\"$HOME/.nodespace/bin-x:$PATH\"\n"
        )
        .is_empty());
    }

    fn export_count(content: &str) -> usize {
        content.matches("$HOME/.nodespace/bin").count()
    }

    #[tokio::test]
    async fn missing_rc_file_is_created_and_reported() {
        let home = tempfile::tempdir().expect("tempdir");
        let result = configure_path_at(home.path(), LoginShell::Zsh, false)
            .await
            .expect("configure");

        let zshrc = home.path().join(".zshrc");
        assert_eq!(
            result.files,
            vec![PathFileReport {
                path: zshrc.display().to_string(),
                outcome: PathFileOutcome::Created,
            }]
        );
        assert!(result.restart_required);
        assert!(!result.already_on_path);
        let written = std::fs::read_to_string(&zshrc).expect("read");
        assert_eq!(export_count(&written), 1);
    }

    #[tokio::test]
    async fn existing_rc_file_is_appended_to_and_keeps_its_content() {
        let home = tempfile::tempdir().expect("tempdir");
        let zshrc = home.path().join(".zshrc");
        std::fs::write(&zshrc, "alias ll='ls -l'\n").expect("seed");

        let result = configure_path_at(home.path(), LoginShell::Zsh, false)
            .await
            .expect("configure");

        assert_eq!(result.files[0].outcome, PathFileOutcome::Written);
        let written = std::fs::read_to_string(&zshrc).expect("read");
        assert!(written.starts_with("alias ll='ls -l'\n"));
        assert_eq!(export_count(&written), 1);
    }

    #[tokio::test]
    async fn a_second_run_leaves_one_export_line() {
        let home = tempfile::tempdir().expect("tempdir");
        configure_path_at(home.path(), LoginShell::Zsh, false)
            .await
            .expect("first");
        let second = configure_path_at(home.path(), LoginShell::Zsh, false)
            .await
            .expect("second");

        assert_eq!(second.files[0].outcome, PathFileOutcome::Unchanged);
        let written = std::fs::read_to_string(home.path().join(".zshrc")).expect("read");
        assert_eq!(export_count(&written), 1);
    }

    #[tokio::test]
    async fn a_line_the_installer_wrote_elsewhere_is_not_duplicated() {
        let home = tempfile::tempdir().expect("tempdir");
        let bashrc = home.path().join(".bashrc");
        std::fs::write(&bashrc, POSIX_EXPORT_LINE).expect("seed");

        let result = configure_path_at(home.path(), LoginShell::Zsh, false)
            .await
            .expect("configure");

        assert_eq!(result.files.len(), 1);
        assert_eq!(result.files[0].outcome, PathFileOutcome::Unchanged);
        assert!(!home.path().join(".zshrc").exists());
    }

    #[tokio::test]
    async fn nothing_is_touched_when_the_cli_already_resolves() {
        let home = tempfile::tempdir().expect("tempdir");
        let result = configure_path_at(home.path(), LoginShell::Zsh, true)
            .await
            .expect("configure");

        assert!(result.already_on_path);
        assert!(result.files.is_empty());
        assert!(!result.restart_required);
        assert!(!home.path().join(".zshrc").exists());
    }

    #[tokio::test]
    async fn other_shells_get_their_own_file_and_syntax() {
        let fish_home = tempfile::tempdir().expect("tempdir");
        configure_path_at(fish_home.path(), LoginShell::Fish, false)
            .await
            .expect("fish");
        let fish = std::fs::read_to_string(fish_home.path().join(".config/fish/config.fish"))
            .expect("config.fish");
        assert!(fish.contains("fish_add_path $HOME/.nodespace/bin"));
        assert!(!fish.contains("export PATH"));

        let other_home = tempfile::tempdir().expect("tempdir");
        configure_path_at(
            other_home.path(),
            LoginShell::from_env(Some("/bin/dash")),
            false,
        )
        .await
        .expect("other");
        assert!(other_home.path().join(".profile").exists());
    }

    #[test]
    fn bash_writes_bash_profile_on_macos_and_bashrc_elsewhere() {
        let home = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            bash_target(home.path(), true),
            home.path().join(".bash_profile")
        );
        // A `.bashrc` alone must not win on macOS: login shells skip it.
        std::fs::write(home.path().join(".bashrc"), "").expect("seed");
        assert_eq!(
            bash_target(home.path(), true),
            home.path().join(".bash_profile")
        );
        assert_eq!(bash_target(home.path(), false), home.path().join(".bashrc"));
        std::fs::write(home.path().join(".bash_profile"), "").expect("seed");
        assert_eq!(
            bash_target(home.path(), false),
            home.path().join(".bash_profile")
        );
    }

    #[test]
    fn the_login_shell_comes_from_shell_env() {
        assert_eq!(LoginShell::from_env(Some("/bin/zsh")), LoginShell::Zsh);
        assert_eq!(
            LoginShell::from_env(Some("/opt/homebrew/bin/bash")),
            LoginShell::Bash
        );
        assert_eq!(
            LoginShell::from_env(Some("/usr/bin/fish")),
            LoginShell::Fish
        );
        assert_eq!(LoginShell::from_env(None), LoginShell::Other);
    }

    #[tokio::test]
    async fn commented_or_user_written_lines_are_not_a_nodespace_block() {
        let home = tempfile::tempdir().expect("tempdir");
        let rc = home.path().join(".zshrc");
        let user = "# export PATH=\"$HOME/.nodespace/bin:$PATH\"\n\
                    export PATH=\"$HOME/.nodespace/bin:$HOME/bin:$PATH\"\n\
                    if [ -d \"$HOME/.nodespace/bin\" ]; then\n  echo $HOME/.nodespace/bin\nfi\n";
        std::fs::write(&rc, user).expect("seed");
        assert!(!file_contains_nodespace_path(&rc).await);
        assert!(!remove_path_from_file(&rc).await.expect("remove"));
        assert_eq!(std::fs::read_to_string(&rc).expect("read"), user);

        // The wizard now writes its own block instead of reporting success.
        let outcome = append_path_to_file(&rc, POSIX_EXPORT_LINE)
            .await
            .expect("append");
        assert_eq!(outcome, PathFileOutcome::Written);
        assert!(file_contains_nodespace_path(&rc).await);

        // Removal takes only that block and restores the user's content.
        assert!(remove_path_from_file(&rc).await.expect("remove"));
        assert_eq!(std::fs::read_to_string(&rc).expect("read"), user);
    }

    #[tokio::test]
    async fn crlf_files_keep_their_line_endings() {
        let home = tempfile::tempdir().expect("tempdir");
        let rc = home.path().join(".bashrc");
        std::fs::write(&rc, "keep one\r\nkeep two\r\n").expect("seed");
        append_path_to_file(&rc, POSIX_EXPORT_LINE)
            .await
            .expect("append");
        let written = std::fs::read_to_string(&rc).expect("read");
        assert!(
            written.contains("\r\n# NodeSpace CLI\r\nexport PATH"),
            "{written:?}"
        );
        assert!(!written.replace("\r\n", "").contains('\n'));
        assert!(file_contains_nodespace_path(&rc).await);

        assert!(remove_path_from_file(&rc).await.expect("remove"));
        assert_eq!(
            std::fs::read_to_string(&rc).expect("read"),
            "keep one\r\nkeep two\r\n"
        );
    }

    #[tokio::test]
    async fn a_mixed_line_ending_file_gets_lf() {
        let home = tempfile::tempdir().expect("tempdir");
        let rc = home.path().join(".bashrc");
        std::fs::write(&rc, "one\r\ntwo\n").expect("seed");
        append_path_to_file(&rc, POSIX_EXPORT_LINE)
            .await
            .expect("append");
        let written = std::fs::read_to_string(&rc).expect("read");
        assert!(
            written.ends_with("\n# NodeSpace CLI\nexport PATH=\"$HOME/.nodespace/bin:$PATH\"\n")
        );
        assert!(!written.ends_with("\r\n"));
    }

    #[tokio::test]
    async fn fish_block_and_duplicates_are_removed_exactly() {
        let home = tempfile::tempdir().expect("tempdir");
        let rc = home.path().join("rc");
        std::fs::write(
            &rc,
            format!(
                "a\n{FISH_EXPORT_LINE}b\n{POSIX_EXPORT_LINE}c\n# NodeSpace CLI\nsomething else\n"
            ),
        )
        .expect("seed");
        assert!(remove_path_from_file(&rc).await.expect("remove"));
        // A lone "# NodeSpace CLI" comment not followed by our export is kept.
        assert_eq!(
            std::fs::read_to_string(&rc).expect("read"),
            "a\nb\nc\n# NodeSpace CLI\nsomething else\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_rc_file_is_edited_at_its_target_and_keeps_its_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let home = tempfile::tempdir().expect("tempdir");
        let dotfiles = home.path().join("dotfiles");
        std::fs::create_dir(&dotfiles).expect("mkdir");
        let real = dotfiles.join("zshrc");
        std::fs::write(&real, "keep\n").expect("seed");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let link = home.path().join(".zshrc");
        symlink(&real, &link).expect("symlink");

        append_path_to_file(&link, POSIX_EXPORT_LINE)
            .await
            .expect("append");
        assert!(std::fs::symlink_metadata(&link)
            .expect("meta")
            .file_type()
            .is_symlink());
        assert!(std::fs::read_to_string(&real)
            .expect("read")
            .contains(POSIX_EXPORT));
        let mode = std::fs::metadata(&real).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        assert!(remove_path_from_file(&link).await.expect("remove"));
        assert!(std::fs::symlink_metadata(&link)
            .expect("meta")
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&real).expect("read"), "keep\n");
        let leftovers: Vec<_> = std::fs::read_dir(&dotfiles).expect("ls").collect();
        assert_eq!(leftovers.len(), 1, "no temp file left behind");
    }

    /// A write that cannot complete (here: the directory refuses a new temp
    /// file) must leave the original rc file untouched, not truncated.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_write_leaves_the_original_file_intact() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().expect("tempdir");
        let rc = home.path().join(".zshrc");
        let original = format!("keep\n{POSIX_EXPORT_LINE}");
        std::fs::write(&rc, &original).expect("seed");
        std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o555))
            .expect("chmod dir");
        let probe = std::fs::File::create(home.path().join("probe"));
        let can_write_anyway = probe.is_ok();

        let removed = remove_path_from_file(&rc).await;

        std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o755))
            .expect("restore");
        if can_write_anyway {
            return; // running as root: directory modes are not enforced
        }
        assert!(removed.is_err(), "removal must report the failed write");
        assert_eq!(std::fs::read_to_string(&rc).expect("read"), original);
    }

    #[tokio::test]
    async fn removal_clears_every_known_file() {
        let home = tempfile::tempdir().expect("tempdir");
        for name in [".zshrc", ".bashrc", ".profile"] {
            std::fs::write(
                home.path().join(name),
                format!("keep me\n{POSIX_EXPORT_LINE}"),
            )
            .expect("seed");
        }
        for file in known_rc_files(home.path()) {
            remove_path_from_file(&file).await.expect("remove");
        }
        assert!(!any_rc_file_has_path(home.path()).await);
        let kept = std::fs::read_to_string(home.path().join(".zshrc")).expect("read");
        assert_eq!(kept, "keep me\n");
    }
}
