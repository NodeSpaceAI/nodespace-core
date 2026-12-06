use anyhow::Result;
use clap::Args;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::skill;
#[cfg(windows)]
use super::uninstall_windows;

#[derive(Args, Debug)]
pub struct UninstallArgs {}

/// Where the app is installed, on the one platform that installs one.
#[cfg(target_os = "macos")]
const INSTALLED_APP: Option<&str> = Some("/Applications/NodeSpace.app");
#[cfg(not(target_os = "macos"))]
const INSTALLED_APP: Option<&str> = None;

/// The `Info.plist` key an app bundle declares its product in (ADR-084), and
/// the value the free NodeSpace declares.
const PRODUCT_KEY: &str = "NodeSpaceProduct";
const COMMUNITY_PRODUCT: &str = "community";

/// What the macOS `.pkg` installer puts outside the user's home, all
/// root-owned: the machine-wide LaunchAgent and the two binaries.
#[cfg(target_os = "macos")]
const PKG_INSTALLED_PATHS: &[&str] = &[
    "/Library/LaunchAgents/app.nodespace.daemon.plist",
    "/usr/local/bin/nodespace",
    "/usr/local/bin/nodespaced",
    // The daemon's bundle (a package built with the team's provisioning
    // profile installs it, and makes the path above a link to it).
    "/usr/local/lib/nodespace/NodeSpaceDaemon.app",
];
#[cfg(not(target_os = "macos"))]
const PKG_INSTALLED_PATHS: &[&str] = &[];

const NOT_COMMUNITY_MESSAGE: &str = "The NodeSpace app on this Mac is a different NodeSpace \
    product, or an older NodeSpace that does not say which product it is. This command removes \
    only the free NodeSpace. To remove that app, move /Applications/NodeSpace.app to the Trash, \
    then run this command again to remove the rest.";

pub fn run(_args: UninstallArgs) -> Result<()> {
    // The state directory comes from the daemon's own resolver, so it follows
    // `NODESPACE_HOME`.
    let state_dir = nodespace_daemon::nodespace_dir()?;
    let redirected = nodespace_daemon::nodespace_home_override().is_some();

    let leftovers = root_owned_leftovers(PKG_INSTALLED_PATHS);
    uninstall_deferring(
        &state_dir,
        redirected,
        INSTALLED_APP.map(Path::new),
        &leftovers,
        || {
            let problems = stop_daemon(&state_dir);
            // Before the bin directory goes: the skill installer sits in it.
            report_skill_removal(&mut std::io::stdout(), skill::resolve_installer());
            report_desktop_client_removal(&mut std::io::stdout(), skill::resolve_installer());
            problems
        },
        running_image().as_deref(),
        remove_after_exit,
    )
}

/// The executable this command is running from, where Windows will not let it
/// delete itself. Only Windows needs it: elsewhere a running file can be
/// unlinked, so there is no image to wait for.
#[cfg(windows)]
fn running_image() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

#[cfg(not(windows))]
fn running_image() -> Option<PathBuf> {
    None
}

/// Hands the files this process holds open to a helper that removes them once
/// this process has exited.
#[cfg(windows)]
fn remove_after_exit(paths: &[PathBuf]) -> Result<()> {
    uninstall_windows::remove_after_exit(std::process::id(), paths)
}

#[cfg(not(windows))]
fn remove_after_exit(_paths: &[PathBuf]) -> Result<()> {
    Ok(())
}

/// Uninstalls the NodeSpace whose state directory is `state_dir`.
///
/// The service registration and the agent skills live in the user's own
/// home, not the NodeSpace home, and belong to the install there;
/// `remove_from_user_home` removes them. A run `redirected` by
/// `NODESPACE_HOME` removes only what is under its own home, so it never
/// calls it.
///
/// `installed_app` is the app bundle that install's daemon and per-user files
/// belong to. This command removes only the free NodeSpace: beside any other
/// app it would stop that app's daemon and delete its per-user files while
/// leaving the app itself behind, so it refuses before touching anything (see
/// [`uninstall_blocker`]). A redirected run is not checked, because it leaves
/// the daemon and everything else outside its own home alone, whichever app is
/// installed.
///
/// `root_owned_leftovers` are the machine-wide files a `.pkg` install put
/// outside the user's home (see [`root_owned_leftovers`]). They need
/// administrator rights, which this command never asks for: everything the
/// user owns is removed, then the command fails with the commands to run, in
/// place of reporting an uninstall that did not happen. A redirected run
/// leaves them alone, so it does not report them.
///
/// `remove_from_user_home` returns the steps it could not complete (the
/// daemon would not stop, the autorun entry would not go). They fail the
/// command together with any directory that could not be removed, in place of
/// the success line.
#[cfg(test)]
fn uninstall(
    state_dir: &Path,
    redirected: bool,
    installed_app: Option<&Path>,
    root_owned_leftovers: &[PathBuf],
    remove_from_user_home: impl FnOnce() -> Vec<String>,
) -> Result<()> {
    uninstall_deferring(
        state_dir,
        redirected,
        installed_app,
        root_owned_leftovers,
        remove_from_user_home,
        None,
        |_| Ok(()),
    )
}

/// [`uninstall`] for a process that may be running from a file it has to
/// remove. `running_image` is that file (Windows cannot delete an executable
/// while it runs). When it is the ONLY thing that could not be removed and no
/// step failed, the command has done everything it can: `defer_removal` is
/// handed the file, and the directories that held it, to remove once this
/// process has exited, the user is told so, and the command succeeds. Anything
/// else left behind still fails the command, the running file included.
fn uninstall_deferring(
    state_dir: &Path,
    redirected: bool,
    installed_app: Option<&Path>,
    root_owned_leftovers: &[PathBuf],
    remove_from_user_home: impl FnOnce() -> Vec<String>,
    running_image: Option<&Path>,
    defer_removal: impl FnOnce(&[PathBuf]) -> Result<()>,
) -> Result<()> {
    let mut problems = Vec::new();
    if redirected {
        println!(
            "NODESPACE_HOME is set: the daemon service and agent skills in your own home were left in place."
        );
    } else {
        if let Some(message) = installed_app.and_then(uninstall_blocker) {
            anyhow::bail!(message);
        }
        problems = remove_from_user_home();
    }
    let mut failures = remove_bin_dir(state_dir);
    remove_sock(state_dir);
    let mut deferred = None;
    if problems.is_empty() && only_the_running_image_remains(&failures, running_image) {
        let mut targets: Vec<PathBuf> = failures.iter().map(|(path, _)| path.clone()).collect();
        targets.extend(
            nodespace_proto::socket::DAEMON_BIN_DIR_NAMES
                .iter()
                .map(|name| state_dir.join(name)),
        );
        match defer_removal(&targets) {
            Ok(()) => {
                deferred = Some(failures.remove(0).0);
                failures.clear();
            }
            Err(e) => problems.push(format!("{e:#}")),
        }
    }
    if !failures.is_empty() || !problems.is_empty() {
        anyhow::bail!(incomplete_message(&problems, &failures, state_dir));
    }
    if let Some(image) = &deferred {
        println!(
            "{} is in use by this command and will be removed when it exits.",
            image.display()
        );
    }

    if !redirected && !root_owned_leftovers.is_empty() {
        anyhow::bail!(leftovers_message(root_owned_leftovers, state_dir));
    }

    println!(
        "NodeSpace uninstalled. Your data at {} has been preserved.",
        state_dir.join("database").display()
    );

    Ok(())
}

/// Whether the one thing that could not be removed is `running_image`, the
/// executable this process runs from. Paths compare as Windows does: ignoring
/// ASCII case and the `\\?\` verbatim prefix, with `/` and `\` alike. Any
/// other failure, or a second one beside it, is not expected and returns
/// `false`.
fn only_the_running_image_remains(
    failures: &[(PathBuf, std::io::Error)],
    running_image: Option<&Path>,
) -> bool {
    let Some(image) = running_image else {
        return false;
    };
    let [(path, _)] = failures else {
        return false;
    };
    fn normal(path: &Path) -> String {
        let text = path.to_string_lossy().replace('/', "\\");
        text.strip_prefix("\\\\?\\")
            .unwrap_or(&text)
            .to_ascii_lowercase()
    }
    normal(path) == normal(image)
}

/// The failure printed when part of the uninstall did not happen: the steps
/// that failed and the install directories that could not be removed, with
/// why, in place of a success line.
fn incomplete_message(
    problems: &[String],
    failures: &[(PathBuf, std::io::Error)],
    state_dir: &Path,
) -> String {
    let mut message = String::from("NodeSpace was not fully uninstalled.");
    if !problems.is_empty() {
        message.push_str(&format!(
            " These steps failed:\n  {}",
            problems.join("\n  ")
        ));
    }
    if !failures.is_empty() {
        let listed = failures
            .iter()
            .map(|(path, e)| format!("{}: {e}", path.display()))
            .collect::<Vec<_>>()
            .join("\n  ");
        message.push_str(&format!(
            " These paths could not be removed:\n  {listed}\n\
             Close anything using them and remove them yourself."
        ));
    }
    message.push_str(&format!(
        " Your data at {} has been preserved.",
        state_dir.join("database").display()
    ));
    message
}

/// The members of `candidates` that exist on this machine and belong to the
/// install rather than to a package manager. A symlink into a Homebrew
/// `Cellar` or `Caskroom` is Homebrew's to remove (`brew uninstall`), not a
/// `.pkg` leftover.
fn root_owned_leftovers(candidates: &[&str]) -> Vec<PathBuf> {
    candidates
        .iter()
        .map(PathBuf::from)
        .filter(|path| path.symlink_metadata().is_ok() && !is_homebrew_link(path))
        .collect()
}

fn is_homebrew_link(path: &Path) -> bool {
    fs::read_link(path).is_ok_and(|target| {
        target
            .components()
            .any(|c| matches!(c.as_os_str().to_str(), Some("Cellar" | "Caskroom")))
    })
}

/// The failure printed when `.pkg` files remain: what was removed, which files
/// were left because they need administrator rights, and the exact commands
/// that remove them. The commands are only printed; this command never runs
/// them.
fn leftovers_message(leftovers: &[PathBuf], state_dir: &Path) -> String {
    let listed = leftovers
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>();
    let quoted = listed
        .iter()
        .map(|p| format!("'{p}'"))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "NodeSpace was not fully uninstalled.\n\
         Removed: the daemon service and files in your own home. Your data at {} has been preserved.\n\
         These files need administrator rights and were left in place:\n  {}\n\
         To remove them, run:\n  sudo rm -r -- {}\n\
         Until they are removed, launchd starts the daemon again at the next login.\n\
         /Applications/NodeSpace.app and the installer receipt also remain: move the app to the \
         Trash, and run `sudo pkgutil --forget com.nodespace.pkg` to drop the receipt.",
        state_dir.join("database").display(),
        listed.join("\n  "),
        quoted
    )
}

/// Why `uninstall` must not run with the app bundle at `app_bundle`
/// installed, or `None` when it may.
///
/// No bundle means a headless install, which is the free NodeSpace. A bundle
/// may proceed only when its `Contents/Info.plist` (XML or binary) declares
/// [`PRODUCT_KEY`] = [`COMMUNITY_PRODUCT`]. Anything else refuses: another
/// value, no key (an app built before the key existed, which cannot say what
/// it is), a value that isn't a string, or a plist that can't be read.
fn uninstall_blocker(app_bundle: &Path) -> Option<String> {
    if let Ok(false) = app_bundle.try_exists() {
        return None;
    }
    let info = plist::Value::from_file(app_bundle.join("Contents").join("Info.plist")).ok();
    let product = info
        .as_ref()
        .and_then(plist::Value::as_dictionary)
        .and_then(|info| info.get(PRODUCT_KEY))
        .and_then(plist::Value::as_string);
    if product == Some(COMMUNITY_PRODUCT) {
        None
    } else {
        Some(NOT_COMMUNITY_MESSAGE.to_owned())
    }
}

/// Remove the NodeSpace skill from every detected agent harness (Claude
/// Code, Codex, Antigravity, OpenCode, Pi), with the plugin or the
/// instructions block installed beside it, via the same cross-harness
/// installer `nodespace skill uninstall` uses, rather than hardcoding a
/// single Claude-Code-specific path. Best-effort and never
/// fatal to the rest of the uninstall: a missing or failing installer
/// (a source checkout with no built sidecar/script, or neither `bun` nor
/// `node` on `$PATH`) prints a clear, explicit message instead of silently
/// leaving harness skill files behind.
///
/// Takes `installer` as an already-resolved `Result` (rather than calling
/// [`skill::resolve_installer`] itself) and writes through a generic `w`
/// (rather than `println!` directly) so a test can exercise every branch —
/// installer missing, installer failing, and a real multi-agent outcome —
/// against a fake installer and a captured buffer instead of the real `$HOME`.
fn report_skill_removal(w: &mut impl std::io::Write, installer: Result<skill::Installer>) {
    let installer = match installer {
        Ok(installer) => installer,
        Err(e) => {
            let _ = writeln!(
                w,
                "⚠ Could not locate the skill installer — skill files were not removed from any agent harness: {e}"
            );
            return;
        }
    };

    let outcome = match skill::run_installer_subcommand(&installer, "uninstall") {
        Ok(outcome) => outcome,
        Err(e) => {
            let _ = writeln!(
                w,
                "⚠ Skill uninstall failed — skill files were not removed from any agent harness: {e}"
            );
            return;
        }
    };

    if outcome.installed.is_empty() && outcome.skipped.is_empty() {
        let _ = writeln!(w, "No installed NodeSpace skills found.");
        return;
    }
    // "removed" (not "skill removed") to match `commands::skill::uninstall`'s
    // own wording exactly — `nodespace skill uninstall` and this code path
    // now report the same underlying outcome and should read identically.
    for agent in &outcome.installed {
        let _ = writeln!(w, "✓ {agent}: removed");
    }
    for skipped in &outcome.skipped {
        let _ = writeln!(w, "⚠ {}: {}", skipped.agent, skipped.reason);
    }
}

/// Remove NodeSpace's entry from every desktop MCP client's config (Claude
/// Desktop), which would otherwise keep launching a binary this command
/// deletes. Best-effort like [`report_skill_removal`], and says nothing when no
/// client held an entry.
fn report_desktop_client_removal(w: &mut impl std::io::Write, installer: Result<skill::Installer>) {
    let outcome = installer
        .and_then(|installer| skill::run_installer_subcommand(&installer, "mcp-uninstall"));
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(e) => {
            let _ = writeln!(
                w,
                "⚠ Desktop client entries were not removed — delete the `nodespace` entry under \
                 `mcpServers` in Claude Desktop's claude_desktop_config.json: {e}"
            );
            return;
        }
    };
    for client in &outcome.installed {
        let _ = writeln!(w, "✓ {client}: MCP config removed");
    }
    for skipped in &outcome.skipped {
        let _ = writeln!(w, "⚠ {}: {}", skipped.agent, skipped.reason);
    }
}

#[cfg(target_os = "macos")]
fn stop_daemon(_state_dir: &Path) -> Vec<String> {
    let uid = unsafe { libc::getuid() };
    let _ = Command::new("launchctl")
        .args(["bootout", &format!("gui/{uid}"), "app.nodespace.daemon"])
        .status();

    if let Ok(home) = std::env::var("HOME") {
        let plist = Path::new(&home)
            .join("Library")
            .join("LaunchAgents")
            .join("app.nodespace.daemon.plist");
        let _ = fs::remove_file(&plist);
    }
    Vec::new()
}

#[cfg(target_os = "linux")]
fn stop_daemon(_state_dir: &Path) -> Vec<String> {
    let _ = Command::new("systemctl")
        .args(["--user", "stop", "nodespace"])
        .status();
    let _ = Command::new("systemctl")
        .args(["--user", "disable", "nodespace"])
        .status();

    if let Ok(home) = std::env::var("HOME") {
        let service = Path::new(&home)
            .join(".config")
            .join("systemd")
            .join("user")
            .join("nodespace.service");
        let _ = fs::remove_file(&service);
    }
    Vec::new()
}

/// The daemon's process image name on Windows.
#[cfg(windows)]
const DAEMON_IMAGE_NAME: &str = "nodespaced.exe";

/// Windows has no service manager here: the app spawns the daemon directly and
/// registers it in the `HKCU` `Run` key. Removes that entry first, so nothing
/// starts the daemon again, then stops the daemon running from this install's
/// `bin`/`bin-dev` directories. Both steps run whatever the other does; each
/// failure is returned, not printed over.
#[cfg(windows)]
fn stop_daemon(state_dir: &Path) -> Vec<String> {
    use nodespace_proto::socket::{
        DAEMON_BIN_DIR_NAMES, WINDOWS_AUTORUN_KEY, WINDOWS_AUTORUN_VALUE,
    };
    let mut problems = Vec::new();
    if let Err(e) = uninstall_windows::remove_autorun(WINDOWS_AUTORUN_KEY, WINDOWS_AUTORUN_VALUE) {
        problems.push(format!("{e:#}"));
    }
    let bin_dirs: Vec<PathBuf> = DAEMON_BIN_DIR_NAMES
        .iter()
        .map(|name| state_dir.join(name))
        .collect();
    if let Err(e) = uninstall_windows::stop_daemons(&[DAEMON_IMAGE_NAME], &bin_dirs) {
        problems.push(format!("{e:#}"));
    }
    problems
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn stop_daemon(_state_dir: &Path) -> Vec<String> {
    Vec::new()
}

/// Remove both build flavours' sidecar install directories, for the same
/// reason as [`remove_sock`]: this binary cannot tell which flavour installed
/// what is on disk.
///
/// Returns every directory that exists but could not be removed; a directory
/// that is already gone is not a failure.
fn remove_bin_dir(state_dir: &Path) -> Vec<(PathBuf, std::io::Error)> {
    let mut failures = Vec::new();
    for name in nodespace_proto::socket::DAEMON_BIN_DIR_NAMES {
        let dir = state_dir.join(name);
        // Windows cannot delete an executable that is running, and
        // `remove_dir_all` stops at the first file it cannot delete, leaving
        // everything after it. Walk the tree instead so only the files in use
        // remain, each named.
        #[cfg(windows)]
        failures.extend(remove_tree_collecting(&dir));
        #[cfg(not(windows))]
        if let Err(e) = fs::remove_dir_all(&dir) {
            if e.kind() != std::io::ErrorKind::NotFound {
                failures.push((dir, e));
            }
        }
    }
    failures
}

/// Removes everything under `dir` it can, then `dir` itself, and returns each
/// path it could not remove with why. A path that is already gone is not a
/// failure. A directory is reported only when it is itself the problem: one
/// that is merely not empty because a child failed is not listed twice.
#[cfg(any(windows, test))]
fn remove_tree_collecting(dir: &Path) -> Vec<(PathBuf, std::io::Error)> {
    let mut failures = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return failures,
        Err(e) => return vec![(dir.to_path_buf(), e)],
    };
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(e) => {
                failures.push((dir.to_path_buf(), e));
                continue;
            }
        };
        // `symlink_metadata`: a link is removed, never followed.
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => failures.extend(remove_tree_collecting(&path)),
            Ok(_) => {
                if let Err(e) = fs::remove_file(&path) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        failures.push((path, e));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => failures.push((path, e)),
        }
    }
    if failures.is_empty() {
        if let Err(e) = fs::remove_dir(dir) {
            if e.kind() != std::io::ErrorKind::NotFound {
                failures.push((dir.to_path_buf(), e));
            }
        }
    }
    failures
}

/// Remove both build flavours' sockets, not just the release one. A single
/// `nodespace` binary uninstalls whichever build is installed, and it cannot
/// tell from its own build which flavour left a socket behind — a stale dev
/// socket file would otherwise survive an uninstall.
///
/// Each socket's single-instance lock file goes with it. Windows has no lock
/// files: its named pipe admits one server by itself.
fn remove_sock(state_dir: &Path) {
    for name in nodespace_proto::socket::DAEMON_SOCKET_NAMES {
        let socket = state_dir.join(name);
        let _ = fs::remove_file(&socket);
        #[cfg(unix)]
        let _ = fs::remove_file(nodespace_daemon::single_instance::lock_path_for(&socket));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Creates `<dir>/NodeSpace.app/Contents` and returns the bundle path.
    /// Every bundle lives in a tempdir; no test reads the real install.
    fn app_bundle(dir: &Path) -> PathBuf {
        let bundle = dir.join("NodeSpace.app");
        fs::create_dir_all(bundle.join("Contents")).expect("create bundle");
        bundle
    }

    fn info_plist(bundle: &Path) -> PathBuf {
        bundle.join("Contents").join("Info.plist")
    }

    /// An `Info.plist` like the app's, with `product` under [`PRODUCT_KEY`]
    /// when given.
    fn info(product: Option<plist::Value>) -> plist::Value {
        let mut info = plist::Dictionary::new();
        info.insert("CFBundleIdentifier".into(), "com.nodespace.desktop".into());
        if let Some(product) = product {
            info.insert(PRODUCT_KEY.into(), product);
        }
        plist::Value::Dictionary(info)
    }

    /// The blocker for a bundle whose XML `Info.plist` is `info`.
    fn blocker_for_xml(info: plist::Value) -> Option<String> {
        let dir = tempfile::tempdir().expect("tempdir");
        let bundle = app_bundle(dir.path());
        info.to_file_xml(info_plist(&bundle))
            .expect("write Info.plist");
        uninstall_blocker(&bundle)
    }

    fn refused() -> Option<String> {
        Some(NOT_COMMUNITY_MESSAGE.to_owned())
    }

    /// Written out whole, so a change to the constant cannot pass unnoticed:
    /// ADR-084 fixes this wording.
    #[test]
    fn the_refusal_is_the_decided_wording() {
        assert_eq!(
            NOT_COMMUNITY_MESSAGE,
            "The NodeSpace app on this Mac is a different NodeSpace product, or an older \
             NodeSpace that does not say which product it is. This command removes only the \
             free NodeSpace. To remove that app, move /Applications/NodeSpace.app to the \
             Trash, then run this command again to remove the rest."
        );
    }

    /// A headless install has no app, and uninstalls as it always has.
    #[test]
    fn uninstall_blocker_allows_no_app() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(uninstall_blocker(&dir.path().join("NodeSpace.app")), None);
    }

    #[test]
    fn uninstall_blocker_allows_an_app_declaring_community() {
        assert_eq!(blocker_for_xml(info(Some(COMMUNITY_PRODUCT.into()))), None);
    }

    /// Built bundles can carry a binary plist; the check reads both formats.
    #[test]
    fn uninstall_blocker_allows_a_binary_plist_declaring_community() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bundle = app_bundle(dir.path());
        info(Some(COMMUNITY_PRODUCT.into()))
            .to_file_binary(info_plist(&bundle))
            .expect("write binary Info.plist");
        assert!(fs::read(info_plist(&bundle))
            .expect("read back")
            .starts_with(b"bplist00"));

        assert_eq!(uninstall_blocker(&bundle), None);
    }

    #[test]
    fn uninstall_blocker_refuses_an_app_declaring_another_product() {
        for product in ["other-product", ""] {
            assert_eq!(
                blocker_for_xml(info(Some(product.into()))),
                refused(),
                "{PRODUCT_KEY} = {product:?}"
            );
        }
    }

    /// An app built before the key existed can't say which product it is.
    #[test]
    fn uninstall_blocker_refuses_an_app_without_the_key() {
        assert_eq!(blocker_for_xml(info(None)), refused());
    }

    #[test]
    fn uninstall_blocker_refuses_a_product_that_is_not_a_string() {
        assert_eq!(blocker_for_xml(info(Some(true.into()))), refused());
    }

    #[test]
    fn uninstall_blocker_refuses_an_unparseable_info_plist() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bundle = app_bundle(dir.path());
        fs::write(info_plist(&bundle), "not a property list").expect("write Info.plist");
        assert_eq!(uninstall_blocker(&bundle), refused());
    }

    #[test]
    fn uninstall_blocker_refuses_an_app_without_an_info_plist() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(uninstall_blocker(&app_bundle(dir.path())), refused());
    }

    /// A state directory holding an installed binary, and that binary's path.
    fn installed_state_dir(home: &Path) -> (PathBuf, PathBuf) {
        let state_dir = home.join(nodespace_proto::socket::STATE_DIR);
        let binary = state_dir.join("bin").join("nodespace");
        fs::create_dir_all(binary.parent().expect("bin dir")).expect("create bin dir");
        fs::write(&binary, "").expect("write binary");
        (state_dir, binary)
    }

    /// A bundle [`uninstall_blocker`] refuses: its `Info.plist` has no
    /// [`PRODUCT_KEY`].
    fn app_without_the_key(dir: &Path) -> PathBuf {
        let bundle = app_bundle(dir);
        info(None)
            .to_file_xml(info_plist(&bundle))
            .expect("write Info.plist");
        bundle
    }

    /// Beside an app that is not the free NodeSpace the command stops before
    /// it removes anything, in the user's home or the state directory.
    #[test]
    fn uninstall_refuses_beside_another_app_and_removes_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state_dir, binary) = installed_state_dir(dir.path());
        let app = app_without_the_key(dir.path());
        let mut removed_from_user_home = false;

        let error = uninstall(&state_dir, false, Some(&app), &[], || {
            removed_from_user_home = true;
            Vec::new()
        })
        .expect_err("refused");

        assert_eq!(error.to_string(), NOT_COMMUNITY_MESSAGE);
        assert!(!removed_from_user_home, "the service and skills must stay");
        assert!(binary.exists(), "the state directory must be left alone");
    }

    /// Beside the free NodeSpace's app, or with no app at all (a headless
    /// install, and every platform but macOS), the whole install goes.
    #[test]
    fn uninstall_proceeds_beside_the_community_app_and_with_no_app() {
        let dir = tempfile::tempdir().expect("tempdir");
        let community = app_bundle(dir.path());
        info(Some(COMMUNITY_PRODUCT.into()))
            .to_file_xml(info_plist(&community))
            .expect("write Info.plist");
        let absent = dir.path().join("absent").join("NodeSpace.app");

        for app in [Some(community.as_path()), Some(absent.as_path()), None] {
            let home = tempfile::tempdir().expect("tempdir");
            let (state_dir, binary) = installed_state_dir(home.path());
            let mut removed_from_user_home = false;

            uninstall(&state_dir, false, app, &[], || {
                removed_from_user_home = true;
                Vec::new()
            })
            .expect("uninstalled");

            assert!(removed_from_user_home, "app: {app:?}");
            assert!(!binary.exists(), "app: {app:?}");
        }
    }

    /// A run redirected by `NODESPACE_HOME` touches only its own home, so the
    /// app installed on the machine neither stops it nor is affected by it.
    #[test]
    fn a_redirected_uninstall_is_not_checked_against_the_installed_app() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state_dir, binary) = installed_state_dir(dir.path());
        let app = app_without_the_key(dir.path());
        let mut removed_from_user_home = false;

        uninstall(&state_dir, true, Some(&app), &[], || {
            removed_from_user_home = true;
            Vec::new()
        })
        .expect("uninstalled");

        assert!(!removed_from_user_home, "the service and skills must stay");
        assert!(!binary.exists(), "the redirected install must go");
    }

    /// `run` is the one caller that names the real install, and no test may
    /// run it against this machine's app, so its hand-off is checked in the
    /// source: the installed app goes to [`uninstall`], whose refusal the
    /// tests above cover.
    #[test]
    fn run_hands_the_installed_app_to_the_checked_uninstall() {
        let source = include_str!("uninstall.rs");
        let run = &source[source.find("pub fn run(").expect("run")..];
        let run = &run[..run.find("\n}\n").expect("end of run")];
        let compact: String = run.split_whitespace().collect();
        assert!(
            compact.contains(
                "uninstall_deferring(&state_dir,redirected,INSTALLED_APP.map(Path::new),&leftovers,"
            ),
            "run no longer passes the installed app to uninstall:\n{run}"
        );
        #[cfg(target_os = "macos")]
        assert_eq!(INSTALLED_APP, Some("/Applications/NodeSpace.app"));
    }

    /// Both flavours' install directories go, and nothing beside them.
    #[test]
    fn remove_bin_dir_removes_both_flavours_directories_only() {
        let home = tempfile::tempdir().expect("tempdir");
        let state_dir = home.path().join(nodespace_proto::socket::STATE_DIR);
        let bystander = state_dir.join("database");
        fs::create_dir_all(&bystander).expect("create bystander");
        for name in nodespace_proto::socket::DAEMON_BIN_DIR_NAMES {
            let dir = state_dir.join(name);
            fs::create_dir_all(&dir).expect("create bin dir");
            fs::write(dir.join("nodespaced"), "").expect("write binary");
        }

        assert!(remove_bin_dir(&state_dir).is_empty());

        for name in nodespace_proto::socket::DAEMON_BIN_DIR_NAMES {
            assert!(!state_dir.join(name).exists(), "{name} survived");
        }
        assert!(bystander.exists(), "unrelated state must be left alone");
    }

    /// Every flavour's socket and lock file must go, and nothing beside them.
    /// The daemon leaves its lock file behind on every exit, so a lock that
    /// survived an uninstall would sit in `~/.nodespace` forever.
    #[cfg(unix)]
    #[test]
    fn remove_sock_removes_both_flavours_sockets_and_lock_files_only() {
        let home = tempfile::tempdir().expect("tempdir");
        let state_dir = home.path().join(nodespace_proto::socket::STATE_DIR);
        fs::create_dir_all(&state_dir).expect("create state dir");
        let bystander = state_dir.join("databases.toml");
        fs::write(&bystander, "").expect("write bystander");
        let mut leftovers = Vec::new();
        for name in nodespace_proto::socket::DAEMON_SOCKET_NAMES {
            let socket = state_dir.join(name);
            let lock = nodespace_daemon::single_instance::lock_path_for(&socket);
            fs::write(&socket, "").expect("write socket stand-in");
            fs::write(&lock, "1234").expect("write lock file");
            leftovers.extend([socket, lock]);
        }

        remove_sock(&state_dir);

        for leftover in leftovers {
            assert!(!leftover.exists(), "{} survived", leftover.display());
        }
        assert!(bystander.exists(), "unrelated state must be left alone");
    }

    /// Writes an executable shell script at `dir/installer.sh` and wraps it
    /// as an `Installer::Compiled` — a fake standing in for the real
    /// compiled sidecar so `report_skill_removal` can be exercised against
    /// controlled output without needing a real installer built or any
    /// agent harness actually present on this machine.
    #[cfg(unix)]
    fn fake_installer(dir: &std::path::Path, script_body: &str) -> skill::Installer {
        use std::os::unix::fs::PermissionsExt;

        let binary = dir.join("installer.sh");
        fs::write(&binary, format!("#!/bin/sh\n{script_body}\n")).expect("write fake installer");
        let mut perms = fs::metadata(&binary)
            .expect("stat fake installer")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&binary, perms).expect("chmod fake installer");

        skill::Installer::Compiled {
            binary,
            // Unused by the fake script; the real installer's
            // `--resource-root` resolution is `skill.rs`'s own concern.
            resource_root: dir.join("skill"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_removes_desktop_client_entries_and_reports_a_refusal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let installer = fake_installer(
            dir.path(),
            r#"
            [ "$1" = "mcp-uninstall" ] || exit 1
            echo '✓ claude-desktop: MCP config removed'
            echo '⚠ other-client: could not parse'
            "#,
        );

        let mut buf = Vec::new();
        report_desktop_client_removal(&mut buf, Ok(installer));
        let out = String::from_utf8(buf).unwrap();

        assert!(
            out.contains("✓ claude-desktop: MCP config removed"),
            "got: {out}"
        );
        assert!(
            out.contains("⚠ other-client: could not parse"),
            "got: {out}"
        );
    }

    /// The command that would remove the entry is itself being uninstalled, so
    /// the fallback names what to delete by hand.
    #[test]
    fn a_desktop_client_entry_left_behind_is_named() {
        let mut buf = Vec::new();
        report_desktop_client_removal(&mut buf, Err(anyhow::anyhow!("no installer")));
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("claude_desktop_config.json"), "got: {out}");
        assert!(out.contains("no installer"), "got: {out}");
    }

    /// A missing installer (no compiled sidecar staged, no built
    /// `dist/install.js`) must degrade to a clear, explicit message rather
    /// than uninstall silently completing with harness skill files left
    /// behind.
    #[test]
    fn report_skill_removal_explains_when_the_installer_cannot_be_located() {
        let mut buf = Vec::new();
        report_skill_removal(
            &mut buf,
            Err(anyhow::anyhow!("no sidecar or built script found")),
        );
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("Could not locate the skill installer"));
        assert!(out.contains("no sidecar or built script found"));
    }

    /// An installer that runs but exits non-zero (mirroring a real failure
    /// mode: a corrupt sidecar, a broken `bun`/`node` invocation) must also
    /// degrade to a clear message, not a silent partial uninstall.
    #[cfg(unix)]
    #[test]
    fn report_skill_removal_explains_when_the_installer_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let installer = fake_installer(dir.path(), "echo boom 1>&2; exit 1");

        let mut buf = Vec::new();
        report_skill_removal(&mut buf, Ok(installer));
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("Skill uninstall failed"));
        assert!(out.contains("boom"));
    }

    /// The core fix this issue exists for: `uninstall` must invoke the same
    /// cross-harness removal `nodespace skill uninstall` uses (proven here by
    /// the fake script asserting it was called with the `uninstall`
    /// subcommand, not e.g. `install`) and report every agent's outcome —
    /// installed-and-removed and skipped-with-reason alike — not just a
    /// single hardcoded Claude Code path.
    #[cfg(unix)]
    #[test]
    fn report_skill_removal_invokes_cross_harness_uninstall_and_reports_every_agent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let installer = fake_installer(
            dir.path(),
            r#"
            if [ "$1" != "uninstall" ]; then
                echo "expected 'uninstall' subcommand, got '$1'" 1>&2
                exit 1
            fi
            echo '✓ claude-code: removed 3 file(s)'
            echo '✓ codex: removed 2 file(s)'
            echo '⚠ opencode: not installed, nothing to remove'
            "#,
        );

        let mut buf = Vec::new();
        report_skill_removal(&mut buf, Ok(installer));
        let out = String::from_utf8(buf).unwrap();

        assert!(out.contains("✓ claude-code: removed"), "got: {out}");
        assert!(out.contains("✓ codex: removed"), "got: {out}");
        assert!(
            out.contains("⚠ opencode: not installed, nothing to remove"),
            "got: {out}"
        );
    }

    /// No agent harnesses detected at all (a machine with none of the
    /// supported harnesses installed) must say so plainly rather than
    /// printing nothing.
    #[cfg(unix)]
    #[test]
    fn report_skill_removal_reports_when_nothing_was_installed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let installer = fake_installer(dir.path(), "true");

        let mut buf = Vec::new();
        report_skill_removal(&mut buf, Ok(installer));
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("No installed NodeSpace skills found."));
    }

    /// A `.pkg` install leaves root-owned files: everything the user owns is
    /// removed, then the command fails, names the files and the commands, and
    /// never prints the success line.
    #[test]
    fn uninstall_fails_with_the_commands_when_root_owned_files_remain() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state_dir, binary) = installed_state_dir(dir.path());
        let leftovers = vec![
            PathBuf::from("/Library/LaunchAgents/app.nodespace.daemon.plist"),
            PathBuf::from("/usr/local/bin/nodespace"),
        ];
        let mut removed_from_user_home = false;

        let error = uninstall(&state_dir, false, None, &leftovers, || {
            removed_from_user_home = true;
            Vec::new()
        })
        .expect_err("a .pkg install cannot be fully removed without administrator rights");

        assert!(removed_from_user_home, "the user's own files still go");
        assert!(!binary.exists(), "the user's own files still go");
        let message = error.to_string();
        assert!(message.contains("need administrator rights and were left in place"));
        assert!(message.contains(
            "sudo rm -r -- '/Library/LaunchAgents/app.nodespace.daemon.plist' '/usr/local/bin/nodespace'"
        ));
        assert!(!message.contains("/usr/local/bin/nodespaced"));
        assert!(!message.contains("NodeSpace uninstalled."));
        assert!(message.contains("sudo pkgutil --forget com.nodespace.pkg"));
        assert!(message.contains("/Applications/NodeSpace.app"));
    }

    /// A redirected run never touches the machine-wide install, so it does not
    /// fail over it.
    #[test]
    fn a_redirected_uninstall_ignores_root_owned_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state_dir, _binary) = installed_state_dir(dir.path());
        let leftovers = vec![PathBuf::from("/usr/local/bin/nodespace")];

        uninstall(&state_dir, true, None, &leftovers, Vec::new).expect("uninstalled");
    }

    /// A step the user-home removal could not complete (the daemon would not
    /// stop, the autorun entry would not go) fails the command with that step
    /// named, still removes the directories, and never prints the success line.
    #[test]
    fn uninstall_fails_and_names_a_step_that_could_not_complete() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state_dir, binary) = installed_state_dir(dir.path());

        let error = uninstall(&state_dir, false, None, &[], || {
            vec!["Could not stop the daemon: access denied".to_owned()]
        })
        .expect_err("an unfinished step must fail the uninstall");

        assert!(!binary.exists(), "what can be removed still goes");
        let message = error.to_string();
        assert!(message.contains("not fully uninstalled"));
        assert!(message.contains("These steps failed:"));
        assert!(message.contains("Could not stop the daemon: access denied"));
        assert!(!message.contains("These paths could not be removed"));
        assert!(!message.contains("NodeSpace uninstalled."));
    }

    /// A failed step and an undeletable directory are both reported.
    #[test]
    fn incomplete_message_lists_steps_and_paths() {
        let state_dir = Path::new("state");
        let failures = vec![(
            state_dir.join("bin"),
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        )];
        let message = incomplete_message(&["step one".to_owned()], &failures, state_dir);
        assert!(message.contains("These steps failed:\n  step one"));
        assert!(message.contains("These paths could not be removed:"));
        assert!(message.contains(&state_dir.join("bin").display().to_string()));
        assert!(message.contains("has been preserved"));
    }

    /// Files that cannot be removed do not stop the rest of the tree from
    /// going: each is reported, and their directories stay.
    #[cfg(unix)]
    #[test]
    fn remove_tree_collecting_keeps_going_past_a_file_it_cannot_remove() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("bin");
        let locked = root.join("a-locked");
        fs::create_dir_all(&locked).expect("locked dir");
        fs::write(locked.join("stuck"), "").expect("stuck file");
        fs::write(locked.join("stuck-too"), "").expect("second stuck file");
        fs::create_dir_all(root.join("sub")).expect("sub");
        fs::write(root.join("sub").join("gone"), "").expect("file");
        fs::write(root.join("z-after"), "").expect("file");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).expect("chmod");

        let failures = remove_tree_collecting(&root);

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("restore");
        let mut paths: Vec<_> = failures.iter().map(|(p, _)| p.clone()).collect();
        paths.sort();
        assert_eq!(paths, vec![locked.join("stuck"), locked.join("stuck-too")]);
        assert!(!root.join("sub").exists(), "removable directories go");
        assert!(!root.join("z-after").exists(), "files after the failure go");
        assert!(locked.join("stuck").exists());
    }

    #[test]
    fn remove_tree_collecting_removes_a_whole_tree_and_ignores_a_missing_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("bin");
        fs::create_dir_all(root.join("a").join("b")).expect("dirs");
        fs::write(root.join("a").join("b").join("f"), "").expect("file");
        fs::write(root.join("g"), "").expect("file");

        assert!(remove_tree_collecting(&root).is_empty());
        assert!(!root.exists());
        assert!(remove_tree_collecting(&root).is_empty(), "already gone");
    }

    fn failure(path: &str) -> (PathBuf, std::io::Error) {
        (
            PathBuf::from(path),
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        )
    }

    /// The running image alone is expected; anything else is not.
    #[test]
    fn only_the_running_image_remains_classifies_the_leftovers() {
        let image = Path::new(r"C:\Users\a\.nodespace\bin\nodespace.exe");
        let same = |path: &str| only_the_running_image_remains(&[failure(path)], Some(image));
        assert!(same(r"C:\Users\a\.nodespace\bin\nodespace.exe"));
        assert!(same(r"c:\users\A\.NodeSpace\bin\NODESPACE.EXE"));
        assert!(same(r"\\?\C:\Users\a\.nodespace\bin\nodespace.exe"));
        assert!(same("C:/Users/a/.nodespace/bin/nodespace.exe"));
        // Another file, even beside it, is a real failure.
        assert!(!same(r"C:\Users\a\.nodespace\bin\nodespaced.exe"));
        assert!(!same(r"C:\Users\a\.nodespace\bin"));
        // The image plus anything else fails.
        assert!(!only_the_running_image_remains(
            &[
                failure(r"C:\Users\a\.nodespace\bin\nodespace.exe"),
                failure(r"C:\Users\a\.nodespace\bin\nodespaced.exe"),
            ],
            Some(image)
        ));
        // Nothing failed, or no image is known: nothing is deferred.
        assert!(!only_the_running_image_remains(&[], Some(image)));
        assert!(!only_the_running_image_remains(
            &[failure(r"C:\Users\a\.nodespace\bin\nodespace.exe")],
            None
        ));
    }

    /// Makes `<state_dir>/<name>/locked/f` undeletable and returns the
    /// directory to restore afterwards.
    #[cfg(unix)]
    fn lock_bin(state_dir: &Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let inner = state_dir.join(name).join("locked");
        fs::create_dir_all(&inner).expect("inner");
        fs::write(inner.join("f"), "").expect("file");
        fs::set_permissions(&inner, fs::Permissions::from_mode(0o500)).expect("chmod");
        inner
    }

    #[cfg(unix)]
    fn unlock(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).expect("restore");
    }

    /// When the running image is the only thing left, the removal is handed
    /// off with it and the directories, and the command succeeds. (On Unix the
    /// path that fails is the directory, so it stands in for the image.)
    #[cfg(unix)]
    #[test]
    fn uninstall_defers_the_running_image_when_it_is_all_that_is_left() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state_dir, _binary) = installed_state_dir(dir.path());
        let inner = lock_bin(&state_dir, "bin");
        let image = state_dir.join("bin");
        let mut handed = Vec::new();

        let result = uninstall_deferring(
            &state_dir,
            false,
            None,
            &[],
            Vec::new,
            Some(&image),
            |paths| {
                handed = paths.to_vec();
                Ok(())
            },
        );

        unlock(&inner);
        result.expect("the running image alone must not fail the uninstall");
        assert_eq!(handed[0], image);
        assert!(handed.contains(&state_dir.join("bin")));
        assert!(handed.contains(&state_dir.join("bin-dev")));
    }

    /// Anything beside the running image fails the command and defers nothing.
    #[cfg(unix)]
    #[test]
    fn uninstall_still_fails_when_something_else_is_left_beside_the_image() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state_dir, _binary) = installed_state_dir(dir.path());
        let first = lock_bin(&state_dir, "bin");
        let second = lock_bin(&state_dir, "bin-dev");
        let image = state_dir.join("bin");
        let mut deferred = false;

        let result =
            uninstall_deferring(&state_dir, false, None, &[], Vec::new, Some(&image), |_| {
                deferred = true;
                Ok(())
            });

        unlock(&first);
        unlock(&second);
        let message = result.expect_err("a second leftover must fail").to_string();
        assert!(!deferred, "nothing is deferred when something else failed");
        assert!(message.contains(&state_dir.join("bin").display().to_string()));
        assert!(message.contains(&state_dir.join("bin-dev").display().to_string()));
        assert!(!message.contains("NodeSpace uninstalled."));
    }

    /// A failed step beside the running image also fails the command.
    #[cfg(unix)]
    #[test]
    fn uninstall_does_not_defer_when_a_step_failed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state_dir, _binary) = installed_state_dir(dir.path());
        let inner = lock_bin(&state_dir, "bin");
        let image = state_dir.join("bin");
        let mut deferred = false;

        let result = uninstall_deferring(
            &state_dir,
            false,
            None,
            &[],
            || vec!["step failed".to_owned()],
            Some(&image),
            |_| {
                deferred = true;
                Ok(())
            },
        );

        unlock(&inner);
        assert!(result.is_err());
        assert!(!deferred);
    }

    /// If the helper cannot be started the file is not reported as handled.
    #[cfg(unix)]
    #[test]
    fn uninstall_fails_when_the_deferred_removal_cannot_be_scheduled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (state_dir, _binary) = installed_state_dir(dir.path());
        let inner = lock_bin(&state_dir, "bin");
        let image = state_dir.join("bin");

        let result =
            uninstall_deferring(&state_dir, false, None, &[], Vec::new, Some(&image), |_| {
                anyhow::bail!("no helper")
            });

        unlock(&inner);
        let message = result
            .expect_err("an unscheduled removal must fail")
            .to_string();
        assert!(message.contains("no helper"));
        assert!(!message.contains("NodeSpace uninstalled."));
    }

    /// A bin directory that cannot be removed fails the command with the path,
    /// and no success line.
    #[cfg(unix)]
    #[test]
    fn uninstall_fails_when_a_bin_dir_cannot_be_removed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let (state_dir, _binary) = installed_state_dir(dir.path());
        let bin = state_dir.join("bin");
        let inner = bin.join("locked");
        fs::create_dir_all(&inner).expect("inner");
        fs::write(inner.join("f"), "").expect("file");
        fs::set_permissions(&inner, fs::Permissions::from_mode(0o500)).expect("chmod");
        let result = uninstall(&state_dir, true, None, &[], Vec::new);
        fs::set_permissions(&inner, fs::Permissions::from_mode(0o700)).expect("restore");
        let error = result.expect_err("an undeletable directory must fail the uninstall");
        let message = error.to_string();
        assert!(message.contains("could not be removed"));
        assert!(message.contains(&bin.display().to_string()));
        assert!(!message.contains("NodeSpace uninstalled."));
    }

    #[test]
    fn root_owned_leftovers_lists_only_existing_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let present = dir.path().join("nodespace");
        fs::write(&present, "").expect("write");
        let absent = dir.path().join("nodespaced");

        let found = root_owned_leftovers(&[
            present.to_str().expect("utf8"),
            absent.to_str().expect("utf8"),
        ]);

        assert_eq!(found, vec![present]);
    }

    /// A link into a Homebrew prefix belongs to `brew`, not to a `.pkg`.
    #[cfg(unix)]
    #[test]
    fn root_owned_leftovers_skips_a_homebrew_link() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cellar = dir
            .path()
            .join("Cellar")
            .join("nodespace")
            .join("nodespace");
        fs::create_dir_all(cellar.parent().expect("parent")).expect("mkdir");
        fs::write(&cellar, "").expect("write");
        let link = dir.path().join("nodespace");
        std::os::unix::fs::symlink(&cellar, &link).expect("symlink");

        assert!(root_owned_leftovers(&[link.to_str().expect("utf8")]).is_empty());
    }

    /// The daemon's bundle is a directory and its old path a link: both are
    /// listed (a dangling link too), and the printed command can remove a
    /// directory.
    #[cfg(unix)]
    #[test]
    fn a_daemon_bundle_and_a_link_to_it_are_leftovers_and_the_command_removes_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bundle = dir.path().join("NodeSpaceDaemon.app");
        fs::create_dir_all(bundle.join("Contents")).expect("mkdir");
        let dangling = dir.path().join("nodespaced");
        std::os::unix::fs::symlink(bundle.join("Contents/MacOS/nodespaced"), &dangling)
            .expect("symlink");

        let found = root_owned_leftovers(&[
            bundle.to_str().expect("utf8"),
            dangling.to_str().expect("utf8"),
        ]);
        assert_eq!(found, vec![bundle.clone(), dangling.clone()]);

        let message = leftovers_message(&found, dir.path());
        assert!(message.contains("sudo rm -r -- "));
        assert!(message.contains(bundle.to_str().expect("utf8")));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_installed_paths_name_the_daemon_bundle() {
        assert!(PKG_INSTALLED_PATHS.contains(&"/usr/local/lib/nodespace/NodeSpaceDaemon.app"));
    }
}
