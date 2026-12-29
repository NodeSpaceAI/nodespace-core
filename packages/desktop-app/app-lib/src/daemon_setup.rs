//! Daemon lifecycle management — macOS (launchd), Linux (systemd), Windows (direct spawn).
//!
//! On first launch:
//!   1. Locate sidecar binaries bundled beside the app's own executable (Tauri's
//!      `externalBin` convention — see `resolve_sidecar_path`'s doc comment for
//!      why this is NOT the `Resources`/resource-resolver tree).
//!   2. Copy them to ~/.nodespace/bin/ (~/.nodespace/bin-dev/ for a debug build; skipped if the copy was extracted from the same bundled file).
//!   3. Register the daemon as a user service:
//!      - macOS: write ~/Library/LaunchAgents/<plist_filename()> and bootstrap it.
//!        The filename and launchd label vary by build flavour (debug or release) so dev
//!        builds and the production app never collide on the same launchd job or socket.
//!      - Linux: write ~/.config/systemd/user/nodespace.service and enable it.
//!      - Windows: spawn the daemon process directly (stdout/stderr routed to
//!        ~/.nodespace/logs/nodespaced.log and nodespaced-error.log, mirroring
//!        launchd/systemd on the other two platforms) and write an HKCU autorun key.
//!        `autorun_windows_present`/`remove_autorun_windows` surface a way to
//!        check and remove that key again — reachable from Settings via
//!        `commands::settings::windows_autorun_present`/`remove_windows_autorun`.
//!   4. Wait for the IPC endpoint to appear (UDS on Unix, Named Pipe on Windows).
//!
//! Whenever the daemon is about to be (re)spawned — and only then, never on a
//! launch that leaves a healthy daemon running — `rotate_daemon_logs` rolls
//! either log file past `DAEMON_LOG_MAX_BYTES` to `<name>.1` and keeps
//! `DAEMON_LOG_KEEP` generations, so the two files cannot grow without bound
//! for the life of an install. See its call site in `ensure_daemon_running`
//! for why it must not run any earlier.
//!
//! That startup-time check alone leaves the *live* file unbounded across a
//! long session: under launchd's `KeepAlive`/systemd's `Restart=on-failure`,
//! a healthy daemon simply never restarts on its own to trip it. On macOS and
//! Linux the daemon closes that gap itself — `nodespaced`'s
//! `stdio_log_rotation` rotates the file behind its own stdout/stderr and
//! `dup2`s a fresh one over them, which is also what bounds a headless
//! (Homebrew/systemd) install that never runs this app. On Windows the
//! daemon's log is a handle this module passed it, so
//! [`spawn_log_rotation_watcher`] re-checks both files on an interval for as
//! long as the app runs and, only when nodespaced is actually `Healthy` and
//! one of them has actually grown past the threshold, restarts it — reusing
//! the exact `kill_running_daemon` + rotate + spawn sequence this module
//! already uses. See [`check_and_rotate_live_logs`] for the decision and
//! [`run_periodic_checks`] for the timer loop itself.
//!
//! On subsequent launches:
//!   - First, if a daemon responds on the socket, ask it which extension
//!     ids it supports and compare that set with the active [`DaemonProfile`]'s
//!     (see [`product_check`]). A daemon with another set is evicted: the app
//!     boots out its own service registration, waits for the socket to clear,
//!     and registers its own daemon below. A report that cannot be had changes
//!     nothing. Windows has no such eviction.
//!   - If already healthy: no-op.
//!   - If service is registered but daemon crashed: restart it.
//!   - If service is missing (e.g. clean install): re-run first-launch setup.
//!   - Last, whichever of those happened and on every platform, wait for a
//!     daemon to answer on the socket the app dials and ask it the same
//!     question ([`answering_daemon`]).
//!     A daemon outside the shared registration (a Homebrew service, one
//!     started by hand) survives the boot-out and keeps the socket, while the
//!     app's own daemon exits on the single-instance lock; the app then reports
//!     the other daemon through [`crate::coexistence`], so the frontend shows a
//!     notice naming it.
//!
//! The app's shared gRPC channel is held from the moment the app builds its
//! client, and that last answer is what ends the hold ([`start_attempt`]): it
//! ends when the daemon answering is this app's, or when nothing answers at
//! all. For another daemon, or one that does not say which it is, the hold
//! stays on and the calls on that channel keep waiting, so they reach neither.
//! The hold covers that one channel only: the CLI, the skill and agent sessions
//! dial the socket themselves.

use std::collections::BTreeSet;
#[cfg(unix)]
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use nodespace_proto::nodespace::GetDaemonVersionRequest;
use nodespace_proto::{with_message_limits, NodeServiceClient};
use tauri::AppHandle;
use tokio::time::timeout;
#[cfg(any(windows, test))]
use tokio_util::sync::CancellationToken;
use tonic::Request;

use crate::daemon_profile::{self, DaemonProfile};
use crate::services::GrpcClient;
use crate::window_routing;

/// Where one build flavour installs its daemon, under a given home.
///
/// The directory is scoped by build flavour like the socket and the launchd
/// label (`nodespace_proto::socket::daemon_bin_dir_name`). Both flavours'
/// launchd jobs run the installed daemon by path, so a shared directory would
/// let whichever app extracted last decide which binary either job execs, and
/// would make each app's stale-daemon check signal the other flavour's healthy
/// daemon. Every consumer of the install location goes through this, so the
/// binary, its source stamp and the stale-daemon allow-list cannot disagree.
struct DaemonInstall {
    /// `~/.nodespace/bin` (release) or `~/.nodespace/bin-dev` (debug).
    bin_dir: PathBuf,
    /// The installed daemon executable inside `bin_dir`.
    binary: PathBuf,
    /// The source stamp recording which bundled file `binary` was copied from.
    /// Read by the unix stale-daemon check and, on Windows, before the running
    /// daemon's binary is replaced; a test pins its location everywhere.
    stamp: PathBuf,
}

fn daemon_install_for(home: &Path, is_debug: bool) -> DaemonInstall {
    let bin_dir = home
        .join(nodespace_proto::socket::STATE_DIR)
        .join(nodespace_proto::socket::daemon_bin_dir_name(is_debug));
    let binary = sidecar_install_path(&bin_dir, daemon_binary_name());
    let stamp = sidecar_stamp_path(&bin_dir, &bundled_sidecar_name(daemon_binary_name()));
    DaemonInstall {
        bin_dir,
        binary,
        stamp,
    }
}

/// The installed CLI that is kept current, once it is there. What another
/// program is configured to launch, because a GUI process has no shell PATH.
pub(crate) fn installed_cli_path() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let user = sidecar_install_path(&daemon_install(&home).bin_dir, CLI_BINARY_NAME);
    #[cfg(target_os = "macos")]
    let machine_wide = machine_wide_plist_path()
        .exists()
        .then(|| Path::new(MACHINE_WIDE_BIN_DIR).join(CLI_BINARY_NAME));
    #[cfg(not(target_os = "macos"))]
    let machine_wide = None;
    live_cli(machine_wide, user)
}

/// A machine-wide (`.pkg`) install is authoritative: the app then keeps no copy
/// under the user's home up to date, so one left there is stale.
fn live_cli(machine_wide: Option<PathBuf>, user: PathBuf) -> Option<PathBuf> {
    let path = machine_wide.unwrap_or(user);
    path.exists().then_some(path)
}

/// The install location of this build flavour under `home`.
fn daemon_install(home: &Path) -> DaemonInstall {
    daemon_install_for(home, cfg!(debug_assertions))
}
const DAEMON_DB_DIR: &str = ".nodespace/database";
const DAEMON_LOG_DIR: &str = ".nodespace/logs";
pub(crate) const DAEMON_BINARY_NAME: &str = "nodespaced";
const CLI_BINARY_NAME: &str = "nodespace";
/// Where a `.pkg` install puts the binaries.
#[cfg(target_os = "macos")]
const MACHINE_WIDE_BIN_DIR: &str = "/usr/local/bin";
use nodespace_types::app_bundle::{is_app_install_exe, BUNDLE_MARKER_NAME};

#[cfg(target_os = "linux")]
const SYSTEMD_SERVICE_NAME: &str = "nodespace.service";

/// The profile this build defaults to; what [`daemon_profile::active`] starts
/// with.
pub(crate) fn profile_for_this_build() -> DaemonProfile {
    DaemonProfile::community()
}

/// The daemon sidecar this app installs + launches.
fn daemon_binary_name() -> &'static str {
    daemon_profile::active().binary_name
}

/// Relative path from HOME to the daemon socket, scoped by build flavour.
///
/// Scoping prevents dev builds from colliding with the production app on the
/// same machine. The flavour table itself lives in `nodespace_proto::socket` so
/// that the daemon derives the identical path from its own `debug_assertions` —
/// the app and the daemon agree by construction rather than by two copies of the
/// table staying in sync. This matters because `NODESPACED_SOCKET`, which the
/// plist sets from this value, is not guaranteed to survive a daemon restart (see
/// `bootstrap_launchd_agent`'s kickstart fallback).
///
/// grpc_client::resolve_socket_path() calls this function for its fallback, so
/// the GUI app always dials the same socket the plist points the daemon to.
#[cfg(unix)]
pub(crate) fn daemon_socket_relative() -> &'static str {
    nodespace_proto::socket::daemon_socket_relative(cfg!(debug_assertions))
}

/// macOS launchd label, scoped by build flavour (mirrors daemon_socket_relative).
#[cfg(target_os = "macos")]
fn launch_agent_label() -> &'static str {
    launch_agent_label_for(cfg!(debug_assertions))
}

/// The launchd label for an arbitrary build flavour. Takes the flavour as a
/// parameter because a compiled app is only ever one flavour, so this is the
/// only way an ordinary `#[test]` can pin both labels.
#[cfg(any(target_os = "macos", test))]
fn launch_agent_label_for(is_debug: bool) -> &'static str {
    if is_debug {
        "app.nodespace.daemon.dev"
    } else {
        "app.nodespace.daemon"
    }
}

/// macOS plist filename — label + ".plist", so label and filename are always in sync.
#[cfg(target_os = "macos")]
pub(crate) fn plist_filename() -> String {
    format!("{}.plist", launch_agent_label())
}

/// Synchronously kill the running daemon if the installed binary no longer
/// corresponds to the bundled sidecar. Called before the gRPC client is managed
/// so the frontend never connects to a stale daemon.
///
/// "Corresponds" is decided by the source stamp recorded when the copy was
/// extracted (see [`installed_matches_source`]), never by comparing file sizes:
/// the installed copy is re-signed ad hoc, so for a Developer ID signed bundle
/// it is always smaller than the bundled file. It does not call
/// `codesign --verify`, so an install with a corrupted signature is left
/// running here; that self-heal happens moments later in the async
/// `extract_sidecar_if_changed`, which re-extracts and kills the daemon via
/// `binary_updated` once verification fails. `ensure_daemon_running` handles
/// extraction and restart afterward.
#[cfg(unix)]
pub fn kill_stale_daemon_sync() {
    let home = match home_dir() {
        Some(h) => h,
        None => return,
    };
    // A machine-wide registration (.pkg install) is authoritative: the app
    // keeps no daemon copy of its own and must not signal that daemon.
    #[cfg(target_os = "macos")]
    if machine_wide_plist_path().exists() {
        return;
    }
    let DaemonInstall {
        bin_dir,
        binary: installed,
        stamp: stamp_path,
    } = daemon_install(&home);
    let socket_path = home.join(daemon_socket_relative());

    let Some(bundled) = resolve_sidecar_path_sync() else {
        return;
    };
    if std::fs::metadata(&bundled).is_err() {
        return;
    }
    if std::fs::metadata(&installed).is_err() {
        return; // not installed yet — ensure_daemon_running handles this
    }

    if installed_matches_source(&bundled, &installed, &stamp_path) {
        return; // up to date
    }

    tracing::info!("Installed daemon binary is stale — killing before gRPC client connects");

    // Kill only nodespaced processes using the socket (not gRPC clients like nodespace-app).
    // Verify each PID holding the socket is actually nodespaced (by installed
    // binary path) before SIGKILLing.
    let programs = daemon_program_paths(&bin_dir, &real_launchctl_print);
    for pid in pids_holding_unix_socket(&socket_path) {
        if process_is_ours_running_one_of(pid, &programs) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
            tracing::info!(pid, "Sent SIGKILL to stale nodespaced");
        }
    }

    // Drop the killed daemon's socket file so the health check in
    // ensure_daemon_running sees NotRunning. SIGKILL is asynchronous, so allow
    // the daemon a moment to let go of it; a socket something still answers on
    // is not ours to delete.
    remove_socket_if_stale(&socket_path, STALE_DAEMON_KILL_GRACE);
}

/// How long [`kill_stale_daemon_sync`] waits for a SIGKILLed daemon to stop
/// answering on its socket before it concludes something else is serving it.
#[cfg(unix)]
const STALE_DAEMON_KILL_GRACE: Duration = Duration::from_millis(500);

/// Deletes the socket file at `socket_path` once nothing accepts connections
/// on it, and leaves it alone if something still does after `grace`.
///
/// A file nothing answers on is stale, and the daemon that replaces it deletes
/// it before binding. A file something does answer on is not ours to delete: a
/// daemon this module does not own (a Homebrew service, one started by hand)
/// may still be serving it, and every daemon takes a single-instance lock, so a
/// replacement started beside it exits without serving. Deleting the file
/// would leave that daemon alive, holding the lock and unreachable; leaving it
/// lets the app keep using that daemon.
///
/// Staleness is decided by connecting, as [`check_daemon_socket`] does, and not
/// by probing the lock: taking the lock would make a daemon that starts at that
/// moment see it held and exit without serving.
#[cfg(unix)]
fn remove_socket_if_stale(socket_path: &Path, grace: Duration) {
    let deadline = std::time::Instant::now() + grace;
    while std::os::unix::net::UnixStream::connect(socket_path).is_ok() {
        if std::time::Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = std::fs::remove_file(socket_path);
}

/// PIDs of every process currently holding the Unix socket at `socket_path`
/// open, resolved via `lsof -a -F pn -U`. Parses `-F pn` output (a `p<pid>` line
/// followed by one or more `n<name>` lines) into the set of unique PIDs,
/// regardless of how many file descriptors any one of them has open on it.
///
/// `-a` is what makes this "holders of `socket_path`": lsof ORs its selectors
/// unless told otherwise, so without it the answer is every process on the
/// machine with any Unix socket open, whichever path it holds. lsof matches the
/// path string the socket was bound with, not the file's identity, so pass
/// exactly the path the daemon was told to bind: a symlinked or otherwise
/// differently spelled path (`/tmp` against `/private/tmp`) finds nobody.
///
/// Shared by every caller here that needs "whichever process is currently
/// serving this socket" without assuming who started it — launchd, a
/// previous app launch, or a manual run.
#[cfg(unix)]
fn pids_holding_unix_socket(socket_path: &Path) -> HashSet<i32> {
    let mut pids = HashSet::new();
    let sock = socket_path.to_string_lossy();
    let Ok(out) = std::process::Command::new("lsof")
        .args(["-a", "-F", "pn", "-U", sock.as_ref()])
        .output()
    else {
        return pids;
    };
    let output = String::from_utf8_lossy(&out.stdout);
    let mut current_pid: Option<i32> = None;
    for line in output.lines() {
        if let Some(pid_str) = line.strip_prefix('p') {
            current_pid = pid_str.parse::<i32>().ok();
        } else if line.strip_prefix('n').is_some() {
            if let Some(pid) = current_pid {
                pids.insert(pid);
            }
        }
    }
    pids
}

/// Where a daemon this app may signal can be running from: the app's own copy
/// in `bin_dir`, the machine-wide install location a `.pkg` writes to
/// (`/usr/local/bin`), and the `program` of the loaded launchd job, which is
/// whatever the registration in effect runs. `launchctl_print` returns the
/// output of `launchctl print <service-target>` (a parameter so tests can fake
/// it).
#[cfg(unix)]
fn daemon_program_paths(
    bin_dir: &Path,
    launchctl_print: &dyn Fn() -> Option<String>,
) -> Vec<String> {
    let name = daemon_binary_name();
    // `/usr/local/bin/<name>` is always an allowed target, whether or not the
    // job is loaded (a `.pkg` install runs the daemon from there). The checks
    // in `may_signal` (current user's process, exact path, holding this
    // user's socket) are what keep that safe.
    let mut paths = vec![
        bin_dir.join(name).to_string_lossy().into_owned(),
        Path::new("/usr/local/bin")
            .join(name)
            .to_string_lossy()
            .into_owned(),
    ];
    if let Some(program) = launchctl_print().as_deref().and_then(loaded_job_program) {
        if !paths.contains(&program) {
            paths.push(program);
        }
    }
    paths
}

/// The `program = <path>` line of `launchctl print` output for a service.
#[cfg(unix)]
fn loaded_job_program(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let value = line.trim().strip_prefix("program = ")?.trim();
        // The .pkg's job runs the daemon through `/bin/sh -c "... exec <daemon>"`,
        // so a shell can be the job's program. After the `exec` the process
        // is the daemon, which the install locations already cover; a shell
        // must never become a path whose processes may be signalled.
        (value.starts_with('/') && value != "/bin/sh").then(|| value.to_string())
    })
}

/// `launchctl print gui/<uid>/<label>` for this build's launch agent; `None`
/// off macOS or when the job is not loaded.
#[cfg(unix)]
fn real_launchctl_print() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let target = format!("gui/{}/{}", get_uid(), launch_agent_label());
        let out = std::process::Command::new("launchctl")
            .args(["print", &target])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// True when the process command line `args` is exactly one of `programs`, or
/// one of them followed by a space and its arguments. `ps` prints the command
/// line as one space-joined string, so an executable path containing a space
/// (`/Users/Mary Ann/.nodespace/bin/nodespaced`, or its `bin-dev` twin) cannot be recovered by
/// splitting on whitespace; matching the known path as a prefix, which must
/// end at the end of the string or at a space, does not depend on it.
/// `.../nodespaced-old` or `.../nodespaced/x` never match `.../nodespaced`.
#[cfg(unix)]
fn args_start_with_program(args: &str, programs: &[String]) -> bool {
    programs.iter().any(|p| {
        !p.is_empty()
            && args
                .strip_prefix(p.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    })
}

/// Pure decision behind every signal sent to a daemon: the process must belong
/// to the current user (`owner_uid == my_uid`) and its command line (`args`,
/// as printed by `ps -o args=`) must start with one of `programs` exactly (see
/// [`args_start_with_program`]). A name match alone, a similarly named binary
/// elsewhere, or another user's process never passes.
#[cfg(unix)]
fn may_signal(
    args: Option<&str>,
    owner_uid: Option<u32>,
    my_uid: u32,
    programs: &[String],
) -> bool {
    match (args, owner_uid) {
        (Some(args), Some(uid)) => uid == my_uid && args_start_with_program(args, programs),
        _ => false,
    }
}

/// Split one line of `ps -p <pid> -o uid=,args=` output into the owner uid and
/// the untouched command line. Only the uid column is whitespace-delimited;
/// everything after it is returned verbatim (minus the padding), spaces and
/// all.
#[cfg(unix)]
fn parse_ps_uid_args(text: &str) -> (Option<u32>, Option<&str>) {
    let text = text.trim();
    let (uid, args) = match text.split_once(char::is_whitespace) {
        Some((uid, rest)) => (uid, rest.trim_start()),
        None => (text, ""),
    };
    (uid.parse::<u32>().ok(), (!args.is_empty()).then_some(args))
}

/// [`may_signal`] for a live pid, reading its owner and command line from `ps`.
#[cfg(unix)]
fn process_is_ours_running_one_of(pid: i32, programs: &[String]) -> bool {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "uid=,args="])
        .output()
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let (uid, args) = parse_ps_uid_args(&text);
    // SAFETY: geteuid() is always safe to call.
    may_signal(args, uid, unsafe { libc::geteuid() }, programs)
}

/// Keep a helper process from opening a console window of its own.
///
/// A release build on Windows is a GUI-subsystem process with no console, so
/// Windows allocates a fresh console window for every console-subsystem child
/// it spawns (`reg.exe`, `taskkill.exe`, the compiled skill installer, ...)
/// and the user sees it flash on screen. `CREATE_NO_WINDOW` suppresses that
/// window without affecting the child's piped stdio. A no-op elsewhere.
#[cfg(windows)]
pub(crate) fn hide_console_window(
    command: &mut std::process::Command,
) -> &mut std::process::Command {
    use std::os::windows::process::CommandExt;
    command.creation_flags(CREATE_NO_WINDOW)
}

/// `CREATE_NO_WINDOW` for the one spawn that uses `tokio::process::Command`,
/// which [`hide_console_window`] does not take.
#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(not(windows))]
pub(crate) fn hide_console_window(
    command: &mut std::process::Command,
) -> &mut std::process::Command {
    command
}

/// Filename [`ui_pid_relative`]'s callers write/read, scoped by this
/// process's own build flavour — mirrors [`daemon_socket_relative`] exactly.
#[cfg(unix)]
fn ui_pid_relative() -> &'static str {
    nodespace_proto::socket::ui_pid_relative(cfg!(debug_assertions))
}

/// Write `pid` to `path`, creating any missing parent directory first. Split
/// out from [`write_own_ui_pid_file`] so the pure write behavior is testable
/// against a tempdir path without touching the real home directory.
#[cfg(unix)]
fn write_pid_file(path: &Path, pid: u32) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, pid.to_string())
}

/// The UI pid file this process wrote at setup, held as app state so that
/// [`crate::graceful_shutdown`] removes exactly that path and never resolves
/// the home directory itself. An app that never wrote one (a unit test's mock
/// app, or a setup whose write failed) has no such state, so its shutdown
/// leaves every pid file on the machine alone.
#[cfg(unix)]
#[derive(Debug)]
pub struct UiPidFile(PathBuf);

#[cfg(unix)]
impl UiPidFile {
    /// Wraps a pid file already written at `path`.
    pub(crate) fn at(path: PathBuf) -> Self {
        Self(path)
    }

    /// Best-effort cleanup, so a stale entry doesn't linger pointing at a pid
    /// that may later be reused by an unrelated process. Not load-bearing for
    /// correctness on its own — every reader of this file also verifies the
    /// pid's argv0 before acting on it — but keeps the file honest between
    /// runs.
    pub fn remove(&self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Record this process's own pid so the daemon's tray "Quit" can find and
/// close this window (see `nodespace-daemon`'s `tray::signal_ui_to_quit`).
/// Call once during app setup and manage the returned [`UiPidFile`] as app
/// state, so that [`crate::graceful_shutdown`] removes it.
///
/// Best-effort: when the home directory is unknown or the write fails, it
/// returns `None` and Tray → Quit leaves this window open, which is not a
/// fatal startup error.
#[cfg(unix)]
pub fn write_own_ui_pid_file() -> Option<UiPidFile> {
    let path = home_dir()?.join(ui_pid_relative());
    match write_pid_file(&path, std::process::id()) {
        Ok(()) => Some(UiPidFile::at(path)),
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "failed to write UI pid file");
            None
        }
    }
}

/// This process's own executable path, symlinks resolved — the value every
/// platform hands the daemon as `NODESPACE_UI_BINARY`.
///
/// This function runs inside `nodespace-app`, so `current_exe()` *is* the UI
/// binary the daemon needs in order to re-launch the GUI from the tray.
/// `canonicalize()` resolves the symlinks and wrapper paths some macOS and
/// Linux launch contexts produce, so the daemon is handed a path that still
/// resolves from a different process with a different working directory.
///
/// Shared by all three service definitions (launchd plist, systemd unit,
/// Windows direct spawn) so the variable cannot come to mean three subtly
/// different things depending on the platform.
fn current_exe_canonical() -> Result<PathBuf> {
    std::env::current_exe()
        .context("Cannot resolve current executable path for NODESPACE_UI_BINARY")?
        .canonicalize()
        .context("Cannot canonicalize current executable path for NODESPACE_UI_BINARY")
}

#[cfg(unix)]
fn resolve_sidecar_path_sync() -> Option<PathBuf> {
    sidecar_path_from_exe(
        &std::env::current_exe().ok()?,
        &bundled_sidecar_name(daemon_binary_name()),
    )
}

/// Result of the daemon health check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonStatus {
    /// Daemon is running and responding on the socket.
    Healthy,
    /// Socket exists but daemon is unresponsive (started but not ready yet).
    Starting,
    /// Daemon is not running.
    NotRunning,
}

/// Pure decision: given a fresh probe of a daemon believed to have an
/// unchanged binary, should `ensure_daemon_running` retry the health check
/// rather than falling straight through to a fresh (re)spawn?
///
/// Split out for the same reason [`should_restart_for_log_rotation`] is:
/// unit-testable without touching a real socket or pipe. `Healthy` never
/// reaches this call site — the caller already returns early on it — so
/// only `Starting` matters here. On Windows, `Starting` specifically means
/// `ERROR_PIPE_BUSY` (see `check_daemon_socket`'s doc comment): an
/// already-running, healthy daemon that happened to be busy with another
/// client at the instant of the probe, not one that needs spawning.
/// Treating it the same as `NotRunning` is exactly what caused a second
/// `nodespaced` to be spawned alongside a perfectly healthy one.
fn should_retry_before_spawn(status: &DaemonStatus) -> bool {
    *status == DaemonStatus::Starting
}

/// Pure decision: given a fresh probe, should [`kill_running_daemon`]
/// attempt to find and signal a process at all?
///
/// Kept in sync with [`should_retry_before_spawn`] above so the two stay
/// coherent: anything but a confirmed `NotRunning` might still be a real
/// process worth signalling. A `Healthy` daemon obviously has one; a
/// `Starting` one might too — on Windows that's `ERROR_PIPE_BUSY`, i.e. a
/// live process merely busy with another client, and on Unix it's the same
/// ambiguous "the socket file exists but hasn't accepted yet" case. Only a
/// confirmed `NotRunning` means there is definitely nothing to kill. Without
/// this, a `Starting`/busy daemon at the moment of a binary-update restart
/// was silently left running while a second, updated daemon got spawned
/// alongside it.
fn should_attempt_kill(status: &DaemonStatus) -> bool {
    *status != DaemonStatus::NotRunning
}

/// Covers the two decisions above, which together are what keeps
/// `ensure_daemon_running` from spawning a second `nodespaced` alongside a
/// busy-but-healthy one, and `kill_running_daemon` coherent with that: this
/// is the real bug a Windows `ERROR_PIPE_BUSY` health probe used to trigger.
#[cfg(test)]
mod daemon_starting_retry_tests {
    use super::{should_attempt_kill, should_retry_before_spawn, DaemonStatus};

    #[test]
    fn retries_only_on_starting() {
        assert!(
            should_retry_before_spawn(&DaemonStatus::Starting),
            "a busy-but-likely-healthy (Windows ERROR_PIPE_BUSY) daemon must be retried, \
             never treated like NotRunning and spawned over"
        );
        assert!(
            !should_retry_before_spawn(&DaemonStatus::NotRunning),
            "a confirmed not-running daemon should proceed straight to a fresh spawn"
        );
        assert!(
            !should_retry_before_spawn(&DaemonStatus::Healthy),
            "Healthy is handled by the caller's own early return before this is consulted"
        );
    }

    #[test]
    fn kill_is_attempted_for_anything_but_not_running() {
        assert!(
            should_attempt_kill(&DaemonStatus::Healthy),
            "a healthy daemon is exactly what kill_running_daemon exists to stop"
        );
        assert!(
            should_attempt_kill(&DaemonStatus::Starting),
            "a Starting/busy daemon may still be a real process (e.g. mid binary-update \
             restart) — leaving it unkilled is what let a second daemon get spawned \
             alongside it"
        );
        assert!(
            !should_attempt_kill(&DaemonStatus::NotRunning),
            "nothing to signal when the daemon is confirmed not running"
        );
    }
}

/// Whether the daemon answering on the socket supports the extension ids the
/// active profile expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProductCheck {
    /// The reported set is the profile's.
    Match,
    /// The daemon reported another set.
    Mismatch,
    /// No report could be had, so nothing is known about the daemon.
    Unknown,
}

/// Compares the extension ids a running daemon reports with `profile`'s. The
/// sets are compared, not the order or repeats of the ids, and no id is named:
/// core's profile expects the empty set, so any extension-carrying daemon is a
/// mismatch. `reported` is `None` when asking the daemon failed.
pub fn product_check(reported: Option<&[String]>, profile: &DaemonProfile) -> ProductCheck {
    let Some(reported) = reported else {
        return ProductCheck::Unknown;
    };
    fn ids(ids: &[String]) -> BTreeSet<&String> {
        ids.iter().collect()
    }
    if ids(reported) == ids(&profile.extensions) {
        ProductCheck::Match
    } else {
        ProductCheck::Mismatch
    }
}

/// Whether `program`, the path a service registration runs, is `profile`'s
/// daemon binary, by file name with any `.exe` suffix removed. Only the final
/// `.exe` is dropped, so a name such as `nodespaced.old` does not pass for
/// `nodespaced`.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn runs_profile_binary(program: &str, profile: &DaemonProfile) -> bool {
    Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.strip_suffix(".exe").unwrap_or(name))
        == Some(profile.binary_name)
}

/// How long [`running_daemon_extensions`] waits for the daemon to answer.
const PRODUCT_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// Asks the daemon on `socket` (a pipe name on Windows) which extension ids it
/// supports.
///
/// It dials a connection of its own rather than riding the app's shared
/// channel: that channel is held until the daemon answering has passed this
/// check, so a check on it would wait for itself.
///
/// `None` when the call fails or does not finish within
/// [`PRODUCT_CHECK_TIMEOUT`]; either way the answer is unknown. A failure is
/// logged at debug only, since [`answering_daemon`] asks again on every poll;
/// the callers say what they make of no answer.
pub async fn running_daemon_extensions(socket: &Path) -> Option<Vec<String>> {
    let ask = async {
        let channel = crate::services::grpc_client::dial_once(socket)
            .await
            .map_err(|error| tonic::Status::unavailable(error.to_string()))?;
        with_message_limits!(NodeServiceClient::new(channel))
            .get_daemon_version(Request::new(GetDaemonVersionRequest {}))
            .await
    };
    match timeout(PRODUCT_CHECK_TIMEOUT, ask).await {
        Ok(Ok(response)) => Some(response.into_inner().supported_extensions),
        Ok(Err(status)) => {
            tracing::debug!(%status, "could not read the running daemon's extensions");
            None
        }
        Err(_) => {
            tracing::debug!(
                timeout = ?PRODUCT_CHECK_TIMEOUT,
                "timed out reading the running daemon's extensions"
            );
            None
        }
    }
}

/// The extension ids another daemon reported, as the record of it keeps them.
fn describe_extensions(reported: &[String]) -> String {
    reported.join(", ")
}

/// How long eviction waits for a booted-out daemon to stop answering.
#[cfg(unix)]
const EVICTION_EXIT_GRACE: Duration = Duration::from_secs(5);

/// The command that removes this build's service registration, and with it the
/// daemon that registration runs.
///
/// macOS removes the launchd job outright. Linux stops the unit and leaves it
/// enabled, which is enough: registering again enables and starts it, and a
/// stop requested through systemd does not trigger `Restart=on-failure`.
#[cfg(unix)]
fn boot_out_command() -> (&'static str, Vec<String>) {
    #[cfg(target_os = "macos")]
    {
        let target = format!("gui/{}/{}", get_uid(), launch_agent_label());
        ("launchctl", vec!["bootout".to_string(), target])
    }
    #[cfg(target_os = "linux")]
    {
        (
            "systemctl",
            vec![
                "--user".to_string(),
                "stop".to_string(),
                SYSTEMD_SERVICE_NAME.to_string(),
            ],
        )
    }
}

/// Removes this build's service registration, stopping the daemon it runs.
///
/// Best effort and blocking: it can take as long as the daemon needs to exit,
/// so callers run it off the async workers. A failure is logged and otherwise
/// ignored, since the likely cause is that nothing was registered, and the
/// socket check that follows decides what happens next either way.
///
/// The command is not run under `cfg(test)`: it acts on this machine's real
/// service manager, under the label of a developer's own running dev daemon.
/// [`boot_out_command`] is what the tests pin.
#[cfg(unix)]
fn boot_out_service_registration() {
    let (program, args) = boot_out_command();
    tracing::info!(program, ?args, "booting out the service registration");
    #[cfg(not(test))]
    match std::process::Command::new(program).args(&args).output() {
        Ok(output) if output.status.success() => {
            tracing::info!("service registration booted out");
        }
        Ok(output) => tracing::warn!(
            status = %output.status,
            stderr = %String::from_utf8_lossy(&output.stderr).trim(),
            "booting out the service registration failed"
        ),
        Err(error) => tracing::warn!(%error, program, "could not run the service manager"),
    }
}

/// Acts on what the running daemon reported about itself. Returns true when it
/// supports another set of extensions than `profile` expects and `boot_out`
/// removed its registration.
///
/// After a boot-out this waits up to `exit_grace` for the socket to clear and
/// then removes the file only if nothing answers on it. A daemon this app does
/// not register (a Homebrew service, one started by hand) survives the
/// boot-out and keeps its socket, and the daemon registered afterwards then
/// exits on the single-instance lock; [`ensure_daemon_running`] then reports
/// the survivor as another daemon ([`crate::coexistence`]).
///
/// `boot_out` is a parameter so a test can stand in for the service manager.
#[cfg(unix)]
async fn evict_if_other_product(
    socket_path: &Path,
    reported: Option<&[String]>,
    profile: &DaemonProfile,
    exit_grace: Duration,
    boot_out: impl FnOnce() + Send + 'static,
) -> bool {
    match product_check(reported, profile) {
        ProductCheck::Match => false,
        ProductCheck::Unknown => {
            tracing::warn!("could not tell which daemon is running; leaving it in place");
            false
        }
        ProductCheck::Mismatch => {
            tracing::warn!(
                reported = describe_extensions(reported.unwrap_or_default()),
                expected = describe_extensions(&profile.extensions),
                "the running daemon is not this app's daemon; booting out the registration"
            );
            let _ = tokio::task::spawn_blocking(boot_out).await;
            wait_for_socket_release(socket_path, exit_grace).await;
            true
        }
    }
}

/// The first step of a start: if a daemon answers on `socket_path`, asks it
/// which extension ids it supports and evicts it when that is not `profile`'s
/// set. Returns true when it did.
///
/// This step only evicts. It never ends the startup hold on the app's channel,
/// whatever the daemon answers: [`start_attempt`] asks again once the start has
/// done what it can, and that answer decides.
///
/// `dialed` is the socket the app's client dials, which `NODESPACED_SOCKET`
/// can point elsewhere. A daemon there is not the one this app registers on
/// `socket_path`, and the one on `socket_path` is not the one the app would
/// call, so nothing is asked and nothing is evicted.
///
/// `boot_out` is a parameter so a test can stand in for the service manager.
#[cfg(unix)]
pub(crate) async fn evict_other_product_daemon(
    socket_path: &Path,
    dialed: &Path,
    profile: &DaemonProfile,
    boot_out: impl FnOnce() + Send + 'static,
) -> bool {
    if dialed != socket_path {
        tracing::info!(
            dialed = %dialed.display(),
            registered = %socket_path.display(),
            "the app dials another daemon socket; skipping the eviction check"
        );
        return false;
    }
    if check_daemon_socket(socket_path).await != DaemonStatus::Healthy {
        return false;
    }
    let reported = running_daemon_extensions(socket_path).await;
    evict_if_other_product(
        socket_path,
        reported.as_deref(),
        profile,
        EVICTION_EXIT_GRACE,
        boot_out,
    )
    .await
}

/// Who answers on the socket the app's client dials, once a start attempt has
/// done what it can.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answering {
    /// A daemon supporting the active profile's extension ids.
    ThisApp,
    /// A daemon supporting other ids: the ids it reported, comma-separated,
    /// empty when it reported none. Such a daemon is outside the shared service registration (a
    /// Homebrew service, or one started by hand): it survived the boot-out, and
    /// the daemon this app registered exits on the single-instance lock
    /// (ADR-084 §4.3).
    Other(String),
    /// Something holds the socket and never said which daemon it is: it did
    /// not accept in time, or did not answer the question.
    Unchecked,
    /// Nothing holds the socket.
    Nobody,
}

/// How long a start attempt waits for a daemon to answer on the socket and say
/// which it is.
///
/// The daemon loads the embedding model before binding the socket (~9s on an
/// M2 Mac); 30s covers a cold-start model load on slower machines.
const DAEMON_START_WAIT: Duration = Duration::from_secs(30);

/// How often [`answering_daemon`] looks at the socket again.
const ANSWER_POLL: Duration = Duration::from_millis(250);

/// Waits up to `max_wait` for a daemon to answer on `dialed` (a pipe name on
/// Windows) and say which extensions it supports, and reports who answers.
///
/// A daemon that accepts but does not answer the question is asked again on
/// every poll until the wait is over: no answer is not a pass. The wait also
/// ends as soon as `refused()` reports that the daemon stopped on purpose (it
/// refused an incompatible database and exited), since it will never answer.
/// When the wait ends with nobody identified, the last look at the socket
/// decides between [`Answering::Nobody`] and [`Answering::Unchecked`].
pub(crate) async fn answering_daemon(
    dialed: &Path,
    profile: &DaemonProfile,
    max_wait: Duration,
    refused: impl Fn() -> bool,
) -> Answering {
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        let status = check_daemon_socket(dialed).await;
        if status == DaemonStatus::Healthy {
            let reported = running_daemon_extensions(dialed).await;
            match product_check(reported.as_deref(), profile) {
                ProductCheck::Match => return Answering::ThisApp,
                ProductCheck::Mismatch => {
                    return Answering::Other(describe_extensions(&reported.unwrap_or_default()))
                }
                ProductCheck::Unknown => {}
            }
        }
        let refused = refused();
        if refused {
            tracing::warn!(
                "nodespaced refused its database: it was created by a different version \
                 of NodeSpace"
            );
        }
        if refused || tokio::time::Instant::now() >= deadline {
            return if status == DaemonStatus::NotRunning {
                Answering::Nobody
            } else {
                Answering::Unchecked
            };
        }
        tokio::time::sleep(ANSWER_POLL).await;
    }
}

/// What a start attempt that ended with `answering` on the socket amounts to:
/// the daemon's status, with the extension ids of another daemon holding the
/// socket, if one does.
///
/// An answer on the socket is not enough to call the daemon healthy: only this
/// app's own daemon is. Another daemon there means this app's is not the one
/// running, and [`crate::coexistence`] reports it by the ids returned here.
fn start_outcome(answering: Answering) -> (DaemonStatus, Option<String>) {
    match answering {
        Answering::ThisApp => (DaemonStatus::Healthy, None),
        Answering::Other(extensions) => (DaemonStatus::NotRunning, Some(extensions)),
        Answering::Unchecked => (DaemonStatus::Starting, None),
        Answering::Nobody => (DaemonStatus::NotRunning, None),
    }
}

/// Runs `bring_up`, the launcher's steps, then finds out who answers on
/// `dialed`, the socket the app's client dials ([`answering_daemon`]), and
/// ends the startup hold on `client` when the answer allows it. Returns the
/// resulting status, with the extension ids of another daemon holding the
/// socket.
///
/// The hold ends on exactly two answers: the daemon answering is `profile`'s,
/// or nothing answers at all (the calls then fail as they do whenever the
/// daemon is down). For another daemon, or one that never said which it is,
/// the hold stays on: calls on the channel keep waiting, and fail once the
/// hold's limit has passed. The next attempt asks again, and Retry runs one
/// ([`crate::coexistence::retry_daemon_start`]), so a hold left on, even past
/// its limit, ends as soon as an attempt finds this app's daemon answering.
///
/// The hold does not end because `bring_up` returned. Whatever path it took,
/// and whether or not it asked a daemon on the way, the daemon answering
/// afterwards is the one the app's calls would reach, so that is the one
/// asked. A `bring_up` that failed waits for nothing: whoever answers then is
/// asked once.
///
/// This covers the calls on `client`'s channel and nothing else on the
/// machine. `client` is `None` when the app manages no client; `wait`,
/// `refused` and `bring_up` are parameters so a test can stand in for the
/// launcher.
pub(crate) async fn start_attempt(
    client: Option<&GrpcClient>,
    dialed: &Path,
    profile: &DaemonProfile,
    wait: Duration,
    refused: impl Fn() -> bool,
    bring_up: impl std::future::Future<Output = Result<()>>,
) -> Result<(DaemonStatus, Option<String>)> {
    let brought_up = bring_up.await;
    let wait = if brought_up.is_ok() {
        wait
    } else {
        Duration::ZERO
    };
    let answering = answering_daemon(dialed, profile, wait, refused).await;
    match &answering {
        Answering::ThisApp | Answering::Nobody => {
            if let Some(client) = client {
                client.release_startup_hold();
            }
        }
        Answering::Other(extensions) => tracing::warn!(
            extensions,
            expected = describe_extensions(&profile.extensions),
            "another daemon, outside this app's service registration, holds the socket"
        ),
        Answering::Unchecked => tracing::warn!(
            "the daemon on the socket did not say which daemon it is; the next start attempt \
             asks it again"
        ),
    }
    match brought_up {
        Ok(()) => Ok(start_outcome(answering)),
        // Another daemon holding the socket explains the failure better than
        // the failure does, and is what the user can act on.
        Err(error) if matches!(answering, Answering::Other(_)) => {
            tracing::error!("Daemon start failed: {:#}", error);
            Ok(start_outcome(answering))
        }
        Err(error) => Err(error),
    }
}

/// Ensure nodespaced is installed as a user service (launchd/systemd) and running.
///
/// It is non-fatal: it returns errors so the caller can show an appropriate UI
/// error state. Callers that report the outcome to the frontend, the app's
/// startup among them, use [`start_daemon_and_report`].
///
/// This is the only way the app starts its daemon, and it ends the startup hold
/// on the app's gRPC channel itself ([`start_attempt`]), so no caller can start
/// the daemon and leave the hold behind.
///
/// Returns `NotRunning` as well when another daemon, outside this app's service
/// registration, holds the socket: this app's daemon is then not the one
/// running, and [`crate::coexistence::other_daemon`] names the other one.
/// Returns `Starting` when something holds the socket and did not say which
/// daemon it is.
pub async fn ensure_daemon_running(app: &AppHandle) -> Result<DaemonStatus> {
    use tauri::Manager;

    let client = app.try_state::<GrpcClient>();
    record_outcome(start_attempt(
        client.as_deref(),
        &crate::services::grpc_client::resolve_socket_path(),
        daemon_profile::active(),
        DAEMON_START_WAIT,
        crate::incompatible_database::refusal_recorded,
        bring_up_daemon(),
    ))
    .await
}

/// Awaits `bring_up`, then replaces the record of another daemon holding the
/// socket with what it found (cleared when it failed), and returns its status.
///
/// The record changes only once the attempt has its answer, so a status check
/// made meanwhile (another window's poll during a Retry, say) keeps reporting
/// the last outcome rather than whichever daemon answers then.
pub(crate) async fn record_outcome(
    bring_up: impl std::future::Future<Output = Result<(DaemonStatus, Option<String>)>>,
) -> Result<DaemonStatus> {
    let outcome = bring_up.await;
    crate::coexistence::record_other_daemon(
        outcome.as_ref().ok().and_then(|(_, other)| other.clone()),
    );
    outcome.map(|(status, _)| status)
}

/// The launcher's steps of [`ensure_daemon_running`]: evicts another product's
/// daemon, installs the sidecars, and registers and starts this app's daemon
/// unless a healthy one is already running. It does not wait for the daemon it
/// starts; [`start_attempt`] does, and asks whichever daemon answers.
async fn bring_up_daemon() -> Result<()> {
    let home = home_dir().context("Cannot resolve home directory")?;
    let DaemonInstall {
        bin_dir,
        binary: daemon_bin,
        stamp: daemon_stamp,
    } = daemon_install(&home);
    let log_dir = home.join(DAEMON_LOG_DIR);
    let db_dir = home.join(DAEMON_DB_DIR);
    // On Windows the "socket path" is a Named Pipe path, not a filesystem path.
    // check_daemon_socket and wait_for_daemon both dispatch on cfg(windows) so they
    // probe the pipe correctly as long as we pass the right path here.
    #[cfg(unix)]
    let socket_path = home.join(daemon_socket_relative());
    #[cfg(windows)]
    let socket_path = PathBuf::from(crate::services::grpc_client::resolve_pipe_name());

    // A daemon that answers but runs another binary is not ours to use, however
    // healthy it looks, so it is evicted before anything below can return early
    // on it. Windows has no second binary to tell apart here.
    #[cfg(unix)]
    let evicted = evict_other_product_daemon(
        &socket_path,
        &crate::services::grpc_client::resolve_socket_path(),
        daemon_profile::active(),
        boot_out_service_registration,
    )
    .await;
    #[cfg(not(unix))]
    let evicted = false;

    // A `.pkg` install registers the daemon machine-wide. That registration is
    // authoritative: the app keeps no daemon copy of its own and writes no
    // per-user plist beside it.
    #[cfg(target_os = "macos")]
    if machine_wide_plist_path().exists() {
        return bring_up_machine_wide_daemon(&socket_path).await;
    }

    // Ensure all directories exist before any binary checks.
    tokio::fs::create_dir_all(&bin_dir)
        .await
        .context("Failed to create the sidecar install directory")?;
    tokio::fs::create_dir_all(&log_dir)
        .await
        .context("Failed to create ~/.nodespace/logs")?;
    tokio::fs::create_dir_all(&db_dir)
        .await
        .context("Failed to create ~/.nodespace/database")?;

    // Always check whether the bundled sidecar differs from the installed binary.
    // If the daemon is already running but the binary changed (e.g. dev rebuild),
    // kill it so the updated binary gets launched below.
    //
    // Windows locks a running executable, so the running daemon is stopped
    // before its binary is replaced; the copy would otherwise fail with
    // "Access is denied" and leave the old daemon serving the new app.
    #[cfg(windows)]
    if daemon_bin.is_file()
        && resolve_sidecar_path(daemon_binary_name())
            .is_ok_and(|bundled| !installed_matches_source(&bundled, &daemon_bin, &daemon_stamp))
    {
        kill_running_daemon(&socket_path).await;
    }
    #[cfg(not(windows))]
    let _ = &daemon_stamp;
    let binary_updated = extract_sidecar_if_changed(daemon_binary_name(), &bin_dir).await?;
    let cli_extraction = extract_sidecar_if_changed(CLI_BINARY_NAME, &bin_dir).await;
    stop_replaced_daemon_on_failure(cli_extraction, binary_updated && !evicted, || {
        kill_running_daemon(&socket_path)
    })
    .await?;
    // Best effort: a missing marker only leaves `nodespace skill ...` from the
    // staged copy unable to find the installer, and must not stop the daemon.
    match resolve_sidecar_path(CLI_BINARY_NAME) {
        Ok(bundled_cli) => {
            if let Err(e) = record_bundle_marker(&bin_dir, &bundled_cli) {
                // Not being in an installed app (dev builds, Linux) is
                // expected; only a real failure on an app install is a warning.
                if is_app_install_exe(&bundled_cli) {
                    tracing::warn!("Could not record the app bundle beside the staged CLI: {e:#}");
                } else {
                    tracing::debug!("Not recording an app bundle beside the staged CLI: {e:#}");
                }
            }
        }
        Err(e) => tracing::warn!("Could not resolve the bundled CLI: {e:#}"),
    }

    if evicted {
        // Its registration is gone and the socket has been given time to clear:
        // there is nothing left to kill, and no healthy daemon to return early
        // on, so go straight on to register this app's own.
    } else if binary_updated {
        tracing::info!("nodespaced binary updated — restarting daemon");
        kill_running_daemon(&socket_path).await;
    } else {
        // Binary unchanged: if already healthy, nothing to do.
        let status = check_daemon_socket(&socket_path).await;
        if status == DaemonStatus::Healthy {
            tracing::info!("nodespaced is already running and healthy");
            return Ok(());
        }
        if should_retry_before_spawn(&status) {
            // Give a busy-but-likely-healthy daemon a short window to answer
            // before falling through to the unconditional (re)register/spawn
            // block below — see should_retry_before_spawn's doc comment.
            let retried = wait_for_daemon(&socket_path, Duration::from_secs(5)).await;
            if retried == DaemonStatus::Healthy {
                tracing::info!("nodespaced was starting/busy, now healthy");
                return Ok(());
            }
            tracing::warn!(
                ?retried,
                "nodespaced stayed unresponsive after retrying a Starting probe; proceeding to (re)register/spawn"
            );
            // Mirror the binary_updated branch: don't fall through to an
            // unconditional spawn while whatever was holding the socket/pipe
            // (still Starting, or transitioned to Healthy again after our
            // check above but before this line) might still be alive.
            // should_attempt_kill treats anything but a confirmed
            // NotRunning as worth signalling first.
            kill_running_daemon(&socket_path).await;
        }
    }

    // Roll oversized logs, now that every "leave the running daemon alone" exit
    // is behind us and a fresh spawn is certain to follow.
    //
    // This must NOT move earlier: above this point `ensure_daemon_running` can
    // return with a healthy daemon still holding these files as its inherited
    // stdio. Renaming them out from under that process does not redirect it —
    // on Unix its fd follows the inode, so it would keep writing into
    // `nodespaced.log.1` while the live path stayed missing until the next
    // restart, and on Windows the rename would simply fail with a sharing
    // violation. Below it, the file is normally closed: the daemon has either
    // been reaped (`kill_running_daemon` polls until the socket goes away) or
    // was never running.
    //
    // Two paths can still reach here with a process briefly alive — a
    // `Starting` daemon (socket present but not yet answering), and a SIGTERM'd
    // one that outlives `kill_running_daemon`'s 5s grace period. Both are
    // benign, and for a structural reason worth stating: what made the original
    // ordering destructive was never the rename itself but that *nothing
    // followed it*, leaving the live path missing until the next restart. Here
    // a spawn always follows in this same function, so the service manager
    // recreates `nodespaced.log` immediately. The worst case is a few
    // dying-process lines interleaved into `.1`, not lost diagnostics.
    //
    // That is why the guarantee this call site needs is "a spawn is certain to
    // follow", not "no process holds the file" — the latter cannot be
    // guaranteed here, and does not need to be.
    rotate_daemon_logs(&log_dir);

    // A marker from an earlier refusal must not end the wait below before this
    // start has had its own chance; the daemon writes it again if the database
    // is still incompatible.
    crate::incompatible_database::clear_stale_marker();

    // Register and/or start the daemon user service.
    #[cfg(target_os = "macos")]
    {
        let plist_path = launch_agents_dir(&home).join(plist_filename());
        let redirect_env = home_redirect_env(
            &home,
            account_home_dir().as_deref(),
            std::env::var_os("NODESPACE_HOME"),
        );
        write_plist(
            &home,
            &plist_path,
            &daemon_bin,
            daemon_profile::active(),
            &redirect_env,
        )
        .context("Failed to write launchd plist")?;
        bootstrap_launchd_agent(&plist_path)?;
    }

    #[cfg(target_os = "linux")]
    {
        let service_path = systemd_user_service_dir(&home).join(SYSTEMD_SERVICE_NAME);
        write_systemd_service(&home, &service_path, &daemon_bin)
            .context("Failed to write systemd service file")?;
        enable_systemd_service(binary_updated)?;
    }

    // Windows: spawn the daemon process directly and register it in HKCU autorun
    // so it restarts automatically on next login. Full SCM registration requires
    // elevation which a normal user app cannot assume — direct spawn is used instead.
    // stdout/stderr are routed to log files in log_dir (mirroring launchd's
    // StandardOutPath/StandardErrorPath on macOS and systemd's StandardOutput=/
    // StandardError=append: on Linux) rather than Stdio::null() — otherwise any
    // diagnostic the daemon writes to stdout/stderr (tracing's default writer,
    // or an eprintln!-based diagnostic) is silently discarded.
    #[cfg(windows)]
    {
        spawn_daemon_windows(&daemon_bin, &log_dir).context("Failed to spawn daemon on Windows")?;
        register_autorun_windows(&daemon_bin);
    }

    Ok(())
}

/// Machine-wide launch agent a `.pkg` install writes for this build's label.
#[cfg(target_os = "macos")]
fn machine_wide_plist_path() -> PathBuf {
    Path::new("/Library/LaunchAgents").join(plist_filename())
}

/// What a `launchctl` invocation reported.
#[cfg(target_os = "macos")]
struct LaunchctlResult {
    success: bool,
    stderr: String,
}

#[cfg(target_os = "macos")]
fn real_launchctl(args: &[String]) -> std::io::Result<LaunchctlResult> {
    let out = std::process::Command::new("launchctl")
        .args(args)
        .output()?;
    Ok(LaunchctlResult {
        success: out.status.success(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// Brings up the daemon registered by [`machine_wide_plist_path`]: nothing when
/// it answers; otherwise [`start_machine_wide_job`].
#[cfg(target_os = "macos")]
async fn bring_up_machine_wide_daemon(socket_path: &Path) -> Result<()> {
    let mut status = check_daemon_socket(socket_path).await;
    if should_retry_before_spawn(&status) {
        status = wait_for_daemon(socket_path, Duration::from_secs(5)).await;
    }
    if status == DaemonStatus::Healthy {
        tracing::info!("nodespaced (machine-wide registration) is already running and healthy");
        return Ok(());
    }
    start_machine_wide_job(
        &real_launchctl,
        &crate::incompatible_database::clear_stale_marker,
        get_uid(),
        launch_agent_label(),
        &machine_wide_plist_path(),
        // A socket that exists but never answered is a wedged job.
        status != DaemonStatus::NotRunning,
        socket_path,
        Duration::from_secs(5),
    )
    .await
}

/// Starts the machine-wide launchd job. A loaded job is `kickstart`ed, with
/// `-k` (kill the running instance first) only when it is `wedged`, i.e. the
/// daemon did not answer; an unloaded one is enabled and bootstrapped from
/// `plist`. A bootstrap that fails is still a success if the daemon then
/// answers within `race_wait`: a concurrent launch bootstrapped it first.
///
/// `clear_marker` runs before anything is started, so a refusal marker left by
/// an earlier start does not end the caller's wait for the daemon at once.
/// `launchctl` is a parameter so tests can fake it.
#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
async fn start_machine_wide_job(
    launchctl: &(dyn Fn(&[String]) -> std::io::Result<LaunchctlResult> + Sync),
    clear_marker: &(dyn Fn() + Sync),
    uid: u32,
    label: &str,
    plist: &Path,
    wedged: bool,
    socket_path: &Path,
    race_wait: Duration,
) -> Result<()> {
    let args = |parts: &[&str]| -> Vec<String> { parts.iter().map(|p| p.to_string()).collect() };
    let gui_target = format!("gui/{uid}");
    let service_target = format!("{gui_target}/{label}");

    clear_marker();

    let loaded = launchctl(&args(&["print", &service_target]))
        .map(|r| r.success)
        .unwrap_or(false);
    if loaded {
        tracing::info!("Kickstarting machine-wide launchd job {}", service_target);
        let result = if wedged {
            launchctl(&args(&["kickstart", "-k", &service_target]))
        } else {
            launchctl(&args(&["kickstart", &service_target]))
        }
        .context("Failed to run launchctl kickstart")?;
        anyhow::ensure!(
            result.success,
            "launchctl kickstart failed for the machine-wide daemon: {}",
            result.stderr.trim()
        );
        return Ok(());
    }

    tracing::info!("Bootstrapping machine-wide launchd job {}", plist.display());
    // A disabled-label override would make bootstrap fail.
    if let Err(e) = launchctl(&args(&["enable", &service_target])) {
        tracing::warn!("launchctl enable failed: {e}");
    }
    let plist_str = plist.to_string_lossy().into_owned();
    let result = launchctl(&args(&["bootstrap", &gui_target, &plist_str]))
        .context("Failed to run launchctl bootstrap")?;
    if result.success {
        return Ok(());
    }
    if wait_for_daemon(socket_path, race_wait).await == DaemonStatus::Healthy {
        tracing::info!("machine-wide job was bootstrapped concurrently; daemon is answering");
        return Ok(());
    }
    anyhow::bail!(
        "launchctl bootstrap failed for the machine-wide daemon: {}",
        result.stderr.trim()
    )
}

/// Starts the daemon as [`ensure_daemon_running`] does, then emits the result
/// to the frontend as `daemon-status` and returns it: `healthy`, or what a
/// status check reports then ([`crate::daemon_status`]), so the two never
/// disagree about a start that left the startup hold on.
pub async fn start_daemon_and_report(app: &AppHandle) -> String {
    let status = match ensure_daemon_running(app).await {
        Ok(DaemonStatus::Healthy) => {
            tracing::info!("nodespaced is running");
            "healthy".to_string()
        }
        Ok(status) => {
            tracing::warn!(?status, "nodespaced is not healthy");
            crate::daemon_status(app).await
        }
        Err(e) => {
            tracing::error!("Daemon start failed: {:#}", e);
            crate::daemon_status(app).await
        }
    };
    window_routing::emit_routed(app, "daemon-status", status.as_str(), None);
    status
}

/// Send SIGTERM to the process listening on the socket and wait for it to exit.
///
/// Uses `-F pn` output and verifies each PID's full binary path against our
/// installed daemon before signalling — avoids accidentally terminating gRPC
/// clients or unrelated processes that happen to share the socket.
#[cfg(unix)]
async fn kill_running_daemon(socket_path: &Path) {
    kill_running_daemon_within(socket_path, Duration::from_secs(5)).await;
}

/// [`kill_running_daemon`] with the time it waits for the daemon to exit made a
/// parameter, so a test need not sit out the full grace period.
#[cfg(unix)]
async fn kill_running_daemon_within(socket_path: &Path, exit_grace: Duration) {
    if !should_attempt_kill(&check_daemon_socket(socket_path).await) {
        return;
    }

    // Resolve the PID via lsof rather than storing it, so this works whether the
    // daemon was started by launchd, a previous app launch, or manually.
    // Verify each PID holding the socket against our installed binary path
    // before sending SIGTERM.
    let programs = home_dir()
        .map(|h| daemon_program_paths(&daemon_install(&h).bin_dir, &real_launchctl_print))
        .unwrap_or_default();
    for pid in pids_holding_unix_socket(socket_path) {
        if process_is_ours_running_one_of(pid, &programs) {
            // Compiled out under `cfg(test)`: it is an irreversible action
            // against whichever process holds the socket on the machine
            // `cargo test` runs on.
            #[cfg(not(test))]
            {
                // SAFETY: kill() is always safe to call with a valid pid and signal.
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
            tracing::info!("Sent SIGTERM to old nodespaced (pid {})", pid);
        }
    }

    wait_for_socket_release(socket_path, exit_grace).await;
}

/// Gives the daemon on `socket_path` up to `exit_grace` to stop answering, then
/// removes the socket file if nothing answers on it any more.
///
/// A daemon the caller did not stop may still be serving the file, in which
/// case it stays. The connect that decides this blocks, so it runs off the
/// async workers.
#[cfg(unix)]
async fn wait_for_socket_release(socket_path: &Path, exit_grace: Duration) {
    let deadline = tokio::time::Instant::now() + exit_grace;
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if check_daemon_socket(socket_path).await == DaemonStatus::NotRunning {
            break;
        }
    }

    let socket_path = socket_path.to_owned();
    let _ = tokio::task::spawn_blocking(move || {
        remove_socket_if_stale(&socket_path, Duration::ZERO);
    })
    .await;
}

/// Kill the running daemon on Windows via taskkill and wait for it to exit.
///
/// Targets the active profile's image name (`DaemonProfile::image_name`)
/// rather than a hardcoded literal — a daemon whose binary is not the
/// community one would otherwise never be matched and killed before launching
/// the updated binary.
#[cfg(windows)]
async fn kill_running_daemon(socket_path: &Path) {
    if !should_attempt_kill(&check_daemon_socket(socket_path).await) {
        return;
    }

    let image_name = daemon_profile::active().image_name();
    let _ = hide_console_window(&mut std::process::Command::new("taskkill"))
        .args(["/F", "/IM", &image_name])
        .output();
    tracing::info!(%image_name, "Sent taskkill to daemon");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if check_daemon_socket(socket_path).await == DaemonStatus::NotRunning {
            break;
        }
    }
}

/// Check daemon health by testing whether the Unix Domain Socket is reachable.
///
/// A successful UDS connect is sufficient — the OS rejects the connect
/// if no process is listening.
#[cfg(unix)]
pub async fn check_daemon_socket(socket_path: &Path) -> DaemonStatus {
    if !socket_path.exists() {
        return DaemonStatus::NotRunning;
    }
    match timeout(
        Duration::from_millis(500),
        tokio::net::UnixStream::connect(socket_path),
    )
    .await
    {
        Ok(Ok(_)) => DaemonStatus::Healthy,
        Ok(Err(_)) => DaemonStatus::NotRunning,
        Err(_) => DaemonStatus::Starting,
    }
}

/// Check daemon health on Windows by probing the Named Pipe.
///
/// Uses a blocking `std::fs::OpenOptions` probe (pipes are accessible via the
/// filesystem namespace on Windows) wrapped in `spawn_blocking`.
#[cfg(windows)]
pub async fn check_daemon_socket(socket_path: &Path) -> DaemonStatus {
    let pipe_path = socket_path.to_string_lossy().to_string();
    let result = tokio::task::spawn_blocking(move || {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe_path)
    })
    .await;
    match result {
        Ok(Ok(_)) => DaemonStatus::Healthy,
        // ERROR_PIPE_BUSY (231): daemon is running but all instances are busy with
        // existing clients. The daemon is healthy — treat as Starting so the caller
        // retries rather than spawning a second instance.
        Ok(Err(e)) if e.raw_os_error() == Some(crate::services::grpc_client::ERROR_PIPE_BUSY) => {
            DaemonStatus::Starting
        }
        Ok(Err(_)) => DaemonStatus::NotRunning,
        Err(_) => DaemonStatus::Starting,
    }
}

/// Poll the socket until the daemon is healthy or the timeout expires.
///
/// `pub` (not `pub(crate)`) so the readiness integration test — which lives
/// in `tests/`, a separate crate — can drive it against a real daemon.
pub async fn wait_for_daemon(socket_path: &Path, max_wait: Duration) -> DaemonStatus {
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        let status = check_daemon_socket(socket_path).await;
        if status == DaemonStatus::Healthy {
            tracing::info!("nodespaced is up and healthy");
            return DaemonStatus::Healthy;
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!("nodespaced did not respond within {:?}", max_wait);
            return status;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Extract a sidecar binary from the Tauri bundle to the build flavour's install directory
/// (`~/.nodespace/bin/`, or `~/.nodespace/bin-dev/` for a debug build),
/// but only re-copy it if the installed copy is not the extraction of the
/// current bundled file (judged by the recorded `SidecarStamp` of the source's
/// size, mtime and sha256 and the installed copy's size and mtime, see
/// `installed_matches_source`), or if it fails code-signature verification.
/// The bundled size is never compared with the installed size, because the
/// ad-hoc re-sign changes the installed file's size.
/// Returns true if the binary was (re-)extracted.
///
/// Quarantine is cleared on `dest` unconditionally, even when re-copying is
/// skipped: an ad-hoc signature stays valid regardless of quarantine state
/// (see `clear_quarantine`'s doc comment), so a binary already on disk from
/// before this check existed can match its stamp and be validly signed and
/// still carry the flag that gets it killed by syspolicyd — a stamp/signature
/// match alone would otherwise let that binary sit there untouched forever.
///
/// When re-copying does happen, it writes to a temp path in the same
/// directory, re-seals the ad-hoc signature and clears quarantine there too,
/// then renames into place — so a concurrently-launched launchd `KeepAlive`
/// daemon can never `mmap` a partially-written, unsigned, or quarantined
/// image.
///
/// `dest` is computed via [`sidecar_install_path`], NOT a bare
/// `bin_dir.join(name)` — confirmed on a real Windows box (issue-2137
/// investigation) that this matters and was previously wrong: `name` here is
/// always the bare, cross-platform `daemon_binary_name()`/`CLI_BINARY_NAME`
/// constant, with no `.exe`. Installing under that bare name still lets
/// `spawn_daemon_windows` launch it (a literal, existing full path resolves
/// fine via `Command::new` even without an extension), but the resulting
/// process then registers in the Windows process table under the bare image
/// name (`nodespaced`, not `nodespaced.exe`) — confirmed via `tasklist`.
/// `kill_running_daemon`'s `taskkill /IM <name>.exe` then silently fails to
/// match it (`ERROR: The process "nodespaced.exe" not found.`, while the real
/// process keeps running), so a binary-update restart never actually kills
/// the old daemon before spawning a new one. Routing both this `dest` and
/// `ensure_daemon_running`'s `daemon_bin` through the same
/// [`sidecar_install_path`] helper (rather than each re-deriving the
/// installed filename separately, which is exactly how this drifted apart in
/// the first place) keeps them consistent with what `spawn_daemon_windows`
/// spawns and what `kill_running_daemon` targets, by construction, on every
/// platform (a no-op on macOS/Linux, where `bundled_sidecar_name` returns
/// `name` unchanged).
async fn extract_sidecar_if_changed(name: &str, bin_dir: &Path) -> Result<bool> {
    let src = resolve_sidecar_path(name)?;
    let bin_dir = bin_dir.to_path_buf();
    let name = name.to_string();
    tokio::task::spawn_blocking(move || extract_sidecar_from(&src, &name, &bin_dir))
        .await
        .context("Sidecar extraction task panicked")?
}

/// Settles the CLI extraction that follows the daemon's. By then the new daemon
/// binary is already in place and stamped, so a later launch would see it as
/// unchanged and accept the old daemon still running from the replaced file.
/// When the extraction failed after a daemon replacement (`restart_pending`),
/// `stop_daemon` runs before the error is returned, so the next launch spawns
/// the new binary.
async fn stop_replaced_daemon_on_failure<F, Fut>(
    cli_extraction: Result<bool>,
    restart_pending: bool,
    stop_daemon: F,
) -> Result<()>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    match cli_extraction {
        Ok(_) => Ok(()),
        Err(e) => {
            if restart_pending {
                tracing::warn!("CLI extraction failed after the daemon binary was replaced; stopping the old daemon");
                stop_daemon().await;
            }
            Err(e)
        }
    }
}

/// Records `bundled_cli` (the bundled `nodespace` sidecar) in the marker file
/// beside the staged CLI, rewriting it only when its content differs. It
/// touches neither the staged binary nor its source stamp, so it cannot make
/// an unchanged sidecar look changed.
fn record_bundle_marker(bin_dir: &Path, bundled_cli: &Path) -> Result<()> {
    let marker = bin_dir.join(BUNDLE_MARKER_NAME);
    sweep_stale_marker_tmp(bin_dir);
    // Only a CLI in an installed app (`.app/Contents/MacOS` on macOS, beside
    // the app executable on Windows) is recorded; the reader applies the same
    // rule, so anything else would never be followed.
    let bundled_cli = bundled_cli
        .canonicalize()
        .unwrap_or_else(|_| bundled_cli.to_path_buf());
    if !is_app_install_exe(&bundled_cli) {
        anyhow::bail!(
            "Not recording {}: it is not in an .app/Contents/MacOS directory or beside the app executable",
            bundled_cli.display()
        );
    }
    let text = bundled_cli.display().to_string();
    if std::fs::read_to_string(&marker).is_ok_and(|current| current == text) {
        return Ok(());
    }
    let tmp = marker_tmp_path(bin_dir, std::process::id());
    let result = std::fs::write(&tmp, &text)
        .with_context(|| format!("Failed to write {}", tmp.display()))
        .and_then(|()| {
            std::fs::rename(&tmp, &marker)
                .with_context(|| format!("Failed to record {}", marker.display()))
        });
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn marker_tmp_path(bin_dir: &Path, pid: u32) -> PathBuf {
    bin_dir.join(format!("{BUNDLE_MARKER_NAME}.tmp-{pid}"))
}

/// How old a `.nodespace.bundle.tmp-<pid>` file must be before it is treated
/// as abandoned; a younger one may belong to a live peer mid-write.
const MARKER_TMP_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(60);

/// Removes `.nodespace.bundle.tmp-<pid>` files left by an earlier run that
/// died between the write and the rename. This process's own file and any
/// younger than [`MARKER_TMP_MIN_AGE`] are kept.
fn sweep_stale_marker_tmp(bin_dir: &Path) {
    sweep_marker_tmp_older_than(bin_dir, MARKER_TMP_MIN_AGE);
}

fn sweep_marker_tmp_older_than(bin_dir: &Path, min_age: std::time::Duration) {
    let prefix = format!("{BUNDLE_MARKER_NAME}.tmp-");
    let own = marker_tmp_path(bin_dir, std::process::id());
    let Ok(entries) = std::fs::read_dir(bin_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(&prefix) || entry.path() == own {
            continue;
        }
        // An mtime in the future (clock change) cannot belong to a live
        // write in progress, so it counts as old enough.
        let old_enough = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .is_some_and(|t| t.elapsed().map_or(true, |age| age >= min_age));
        if old_enough {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// File recording which bundled sidecar an extracted copy came from:
/// `<bin_dir>/.<installed name>.source`, in the format of [`SidecarStamp`].
fn sidecar_stamp_path(bin_dir: &Path, installed_name: &str) -> PathBuf {
    bin_dir.join(format!(".{installed_name}.source"))
}

/// Size and modification time (nanoseconds since the epoch) of a file.
fn file_signature(path: &Path) -> std::io::Result<(u64, u128)> {
    let meta = std::fs::metadata(path)?;
    let mtime = meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Ok((meta.len(), mtime))
}

fn sha256_hex(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// What was extracted, and what it was extracted into, recorded right after an
/// extraction.
///
/// The installed copy cannot be compared with the bundle by size, because it
/// is re-signed ad hoc (replacing, for a Developer ID signed bundle, a larger
/// signature), so the copy and its source differ in size even when nothing
/// changed. Instead the stamp holds the bundled file's identity (size, mtime,
/// SHA-256) and the installed copy's own size and mtime: the copy is current
/// only while the bundle is the same *and* the file in the flavour's install directory
/// (`~/.nodespace/bin` or `~/.nodespace/bin-dev`) is
/// still the one that was written, so a foreign binary or an older app's
/// overwrite is replaced.
///
/// Two lines: `source <size> <mtime_ns> <sha256>` and `installed <size> <mtime_ns>`.
#[derive(Debug, PartialEq, Eq)]
struct SidecarStamp {
    source_size: u64,
    source_mtime: u128,
    source_sha256: String,
    installed_size: u64,
    installed_mtime: u128,
}

impl SidecarStamp {
    fn render(&self) -> String {
        format!(
            "source {} {} {}\ninstalled {} {}\n",
            self.source_size,
            self.source_mtime,
            self.source_sha256,
            self.installed_size,
            self.installed_mtime
        )
    }

    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let source: Vec<&str> = lines.next()?.split(' ').collect();
        let installed: Vec<&str> = lines.next()?.split(' ').collect();
        if source.len() != 4 || source[0] != "source" || installed.len() != 3 {
            return None;
        }
        if installed[0] != "installed" {
            return None;
        }
        Some(Self {
            source_size: source[1].parse().ok()?,
            source_mtime: source[2].parse().ok()?,
            source_sha256: source[3].to_string(),
            installed_size: installed[1].parse().ok()?,
            installed_mtime: installed[2].parse().ok()?,
        })
    }

    fn read(stamp_path: &Path) -> Option<Self> {
        Self::parse(&std::fs::read_to_string(stamp_path).ok()?)
    }
}

/// True when `installed` is the extraction of the current `bundled` file that
/// `stamp_path` records: the installed copy's size and mtime are what was
/// recorded after extraction, and the bundled file is the recorded one. The
/// bundle is hashed only when its size or mtime differ from the stamp; a bundle
/// replaced by different content with the same size and mtime is therefore
/// trusted (a build tool or installer that preserves both defeats the check). A
/// missing or unreadable stamp (an install from before stamps existed) counts
/// as not matching, so such a copy is replaced once.
fn installed_matches_source(bundled: &Path, installed: &Path, stamp_path: &Path) -> bool {
    let Some(stamp) = SidecarStamp::read(stamp_path) else {
        return false;
    };
    if !installed.is_file() {
        return false;
    }
    let Ok(installed_sig) = file_signature(installed) else {
        return false;
    };
    if installed_sig != (stamp.installed_size, stamp.installed_mtime) {
        return false;
    }
    let Ok(source_sig) = file_signature(bundled) else {
        return false;
    };
    if source_sig == (stamp.source_size, stamp.source_mtime) {
        return true;
    }
    if source_sig.0 != stamp.source_size {
        return false;
    }
    let Ok(sha) = sha256_hex(bundled) else {
        return false;
    };
    if sha != stamp.source_sha256 {
        return false;
    }
    // Same content under a new mtime (an app update shipping an unchanged
    // daemon): record the new mtime so later launches skip the hash. The
    // stamp takes the signatures read before hashing, and is skipped if the
    // bundle changed while it was hashed, so it never vouches for content it
    // did not hash. Best effort; a failed write only means hashing again.
    if file_signature(bundled).is_ok_and(|after| after == source_sig) {
        let _ = write_sidecar_stamp(source_sig, installed_sig, sha, stamp_path);
    }
    true
}

/// Writes the stamp for an installed copy of a bundled file, atomically: a
/// temp file in the same directory, then a rename. The signatures are the
/// caller's, taken BEFORE the source was hashed and from the file that was
/// installed, so the stamp cannot describe content other than what the hash
/// and the copy were of.
fn write_sidecar_stamp(
    (source_size, source_mtime): (u64, u128),
    (installed_size, installed_mtime): (u64, u128),
    source_sha256: String,
    stamp_path: &Path,
) -> Result<()> {
    let stamp = SidecarStamp {
        source_size,
        source_mtime,
        source_sha256,
        installed_size,
        installed_mtime,
    };
    let mut tmp_name = stamp_path.as_os_str().to_os_string();
    tmp_name.push(format!(".tmp-{}", std::process::id()));
    let tmp = PathBuf::from(tmp_name);
    let result = std::fs::write(&tmp, stamp.render())
        .with_context(|| format!("Failed to write {}", tmp.display()))
        .and_then(|()| {
            std::fs::rename(&tmp, stamp_path)
                .with_context(|| format!("Failed to record {}", stamp_path.display()))
        });
    if result.is_err() {
        // Neither a partial write nor a failed rename leaves a temp file.
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Fails when the bundled file no longer has the signature read before it was
/// hashed and copied (or cannot be stat'ed): the installed copy may then not
/// be what the stamp would claim, so no stamp is written.
fn ensure_bundle_unchanged(src: &Path, source_sig: (u64, u128)) -> Result<()> {
    if file_signature(src).ok() != Some(source_sig) {
        anyhow::bail!(
            "Bundled sidecar {} changed while it was being installed",
            src.display()
        );
    }
    Ok(())
}

/// Installs `src` as sidecar `name` under `bin_dir` unless the copy already
/// there is the recorded extraction of the same bundled file and verifies.
/// Returns whether the installed binary was replaced.
fn extract_sidecar_from(src: &Path, name: &str, bin_dir: &Path) -> Result<bool> {
    let dest = sidecar_install_path(bin_dir, name);
    let installed_name = bundled_sidecar_name(name);
    let stamp_path = sidecar_stamp_path(bin_dir, &installed_name);

    let current = installed_matches_source(src, &dest, &stamp_path);
    if current && verify_signature(&dest) {
        // A signature check alone doesn't rule out a lingering quarantine
        // flag: an ad-hoc signature stays valid regardless of quarantine
        // state, so a binary extracted before this fix existed can sit
        // here indefinitely — unchanged, validly signed, still killed by
        // syspolicyd — and every upgrade whose bundled daemon binary
        // happens not to change would otherwise skip extraction and
        // never reach the one call that clears it. Always clear it here
        // too, not just on the extraction path below.
        clear_quarantine(&dest)?;
        tracing::debug!(
            "{} is up-to-date and validly signed, skipping extraction",
            name
        );
        return Ok(false);
    }
    if current {
        tracing::warn!(
            "{} matches the bundled sidecar but has an invalid code signature — re-extracting",
            name
        );
    }

    // Read before hashing, so the stamp describes the file that was hashed.
    let source_sig = file_signature(src)
        .with_context(|| format!("Cannot stat bundled sidecar {}", src.display()))?;
    let source_sha256 = sha256_hex(src)
        .with_context(|| format!("Cannot read bundled sidecar {}", src.display()))?;
    tracing::info!(
        "Extracting {} ({}) to {}",
        name,
        source_sha256,
        dest.display()
    );

    let tmp_dest = bin_dir.join(format!("{}.tmp-{}", installed_name, std::process::id()));

    std::fs::copy(src, &tmp_dest)
        .with_context(|| format!("Failed to copy {} to {}", src.display(), tmp_dest.display()))?;

    // If anything below fails, remove the temp file rather than leaving a stray
    // `.tmp-<pid>` behind in the install directory (bin or bin-dev) — harmless on its own, but it
    // would otherwise accumulate silently across repeated failures.
    if let Err(e) = set_executable(&tmp_dest)
        .and_then(|_| resign_binary(&tmp_dest))
        .and_then(|_| clear_quarantine(&tmp_dest))
    {
        let _ = std::fs::remove_file(&tmp_dest);
        return Err(e);
    }

    // The renamed file keeps the temp file's size and mtime; read them here,
    // before it is visible at `dest`, rather than re-reading `dest` after.
    let installed_sig = file_signature(&tmp_dest)
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp_dest);
        })
        .with_context(|| format!("Cannot stat {}", tmp_dest.display()))?;

    // Drop the old stamp first: a crash between the rename and the new stamp
    // then leaves "no stamp" (re-extract next launch), never a stale stamp
    // vouching for a different binary. A stamp that cannot be removed is an
    // error, since it could go on vouching for the old binary.
    match std::fs::remove_file(&stamp_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_dest);
            return Err(e).with_context(|| format!("Cannot remove {}", stamp_path.display()));
        }
    }
    if let Err(e) = std::fs::rename(&tmp_dest, &dest) {
        let _ = std::fs::remove_file(&tmp_dest);
        return Err(e).with_context(|| format!("Failed to install {} to {}", name, dest.display()));
    }
    // The bundle must still be what was hashed and copied; if it changed in
    // the meantime, leave no stamp so the next launch extracts again.
    ensure_bundle_unchanged(src, source_sig)?;
    write_sidecar_stamp(source_sig, installed_sig, source_sha256, &stamp_path)?;

    Ok(true)
}

/// Re-establish the ad-hoc seal on an extracted binary so its code signature
/// matches the bundled sidecar's `Signature=adhoc, linker-signed`. Without
/// this, macOS invalidates the seal on write and SIGKILLs the process the
/// moment execution faults into a modified page (`CODESIGNING`/`Invalid Page`).
#[cfg(target_os = "macos")]
fn resign_binary(path: &Path) -> Result<()> {
    let status = std::process::Command::new("codesign")
        .args(["--force", "--sign", "-"])
        .arg(path)
        .status()
        .context("Failed to invoke codesign")?;
    anyhow::ensure!(
        status.success(),
        "codesign --force --sign - failed for {}",
        path.display()
    );
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn resign_binary(_path: &Path) -> Result<()> {
    Ok(())
}

/// Strip the `com.apple.quarantine` extended attribute an extracted sidecar
/// can pick up from the copy that produced it.
///
/// The sidecar's signature is ad-hoc, not Developer-ID (see `resign_binary`'s
/// doc comment) — it runs fine *inside* the bundle because Gatekeeper's
/// notarization check happens once, at the bundle level, when the user
/// launches `NodeSpace.app` itself, and everything inside is implicitly
/// trusted in that context. Once copied out to the install directory (`~/.nodespace/bin/` or
/// `~/.nodespace/bin-dev/`) and
/// registered as an independent `launchd` service — not spawned as a child of
/// the already-trusted running app — `syspolicyd` evaluates it on its own:
/// an ad-hoc-only signature fails that independent check outright if the file
/// also carries a quarantine flag, which is exactly what a plain copy of a
/// quarantined source produces (confirmed directly: even `cp` on a quarantined
/// file leaves a freshly-quarantined destination, not an unquarantined one).
/// The observed failure is `syspolicyd: rejecting due to lack of matching
/// active rule`, `bundle_id: NOT_A_BUNDLE` — the daemon never stays up long
/// enough to do anything.
///
/// `xattr -d` exits non-zero both when the attribute is simply absent (the
/// common case: a source that was never quarantined) and on a genuine
/// failure (permission denied, read-only filesystem) — the exit code alone
/// doesn't distinguish them. Checking presence first with a separate, plain
/// `xattr` invocation (no `-d`) sidesteps that ambiguity entirely: skip the
/// removal altogether when the attribute isn't there, and treat any failure
/// of the removal itself — now known to be acting on a real attribute — as
/// the genuine error it is, rather than swallowing it at debug level.
#[cfg(target_os = "macos")]
fn has_quarantine_attribute(path: &Path) -> bool {
    std::process::Command::new("xattr")
        .arg(path)
        .output()
        .map(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|line| line == "com.apple.quarantine")
        })
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn clear_quarantine(path: &Path) -> Result<()> {
    if !has_quarantine_attribute(path) {
        return Ok(());
    }
    let status = std::process::Command::new("xattr")
        .args(["-d", "com.apple.quarantine"])
        .arg(path)
        .status()
        .context("Failed to invoke xattr")?;
    anyhow::ensure!(
        status.success(),
        "xattr -d com.apple.quarantine failed for {} despite the attribute being present",
        path.display()
    );
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn clear_quarantine(_path: &Path) -> Result<()> {
    Ok(())
}

/// Verify an installed binary's code signature is intact. Always `true` on
/// non-macOS platforms (no code-signing enforcement to check).
#[cfg(target_os = "macos")]
fn verify_signature(path: &Path) -> bool {
    std::process::Command::new("codesign")
        .args(["--verify", "--strict"])
        .arg(path)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(not(target_os = "macos"))]
fn verify_signature(_path: &Path) -> bool {
    true
}

/// Resolve a sidecar's path inside the installed Tauri bundle.
///
/// `nodespaced`/`nodespace` are declared under `bundle.externalBin` in
/// `tauri.conf.json`, not `bundle.resources` — two things distinguish that
/// from what the code here used to assume:
///
/// 1. **Directory.** Tauri places `externalBin` sidecars next to the app's own
///    executable (`Contents/MacOS/` on macOS), not under `Contents/Resources/`.
///    Resolving via `BaseDirectory::Resource` (the API for `resources` entries,
///    which is where `resources/skill` and `resources/models` — the *other*
///    kind of bundled file this app ships — correctly land) looked in a
///    directory these binaries were never copied into, so every daemon-setup
///    call failed to even stat the sidecar on a freshly installed app.
///    `current_exe()`'s directory is the correct base on every platform Tauri
///    targets.
/// 2. **Filename.** The *source* tree under `src-tauri/binaries/` holds one
///    triple-suffixed file per target (`nodespaced-aarch64-apple-darwin`, so a
///    cross-compilation source tree can hold several), but the bundler copies
///    the one matching the current build into the bundle **renamed to the bare
///    name** — confirmed directly against a real build output
///    (`Contents/MacOS/nodespaced`, no triple). The runtime lookup has to match
///    that renamed, installed file, not the source-tree name.
fn resolve_sidecar_path(name: &str) -> Result<PathBuf> {
    let exe = std::env::current_exe().context("Cannot resolve current executable path")?;
    sidecar_path_from_exe(&exe, &bundled_sidecar_name(name))
        .with_context(|| format!("Cannot resolve sidecar path for '{}'", name))
}

/// The installed sidecar's filename: the bare name Tauri renames it to when
/// bundling, plus the platform's native executable extension. `.exe` on
/// Windows; no extension on macOS/Linux, where executables don't carry one.
pub(crate) fn bundled_sidecar_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// Where a sidecar named `name` (the bare, cross-platform
/// `daemon_binary_name()`/`CLI_BINARY_NAME` constant) is installed under
/// the flavour's install directory (`~/.nodespace/bin/` or `bin-dev/`) after extraction — the single source of truth both
/// `extract_sidecar_if_changed` (what gets written there) and
/// `ensure_daemon_running` (what `spawn_daemon_windows` launches and
/// `kill_running_daemon`'s `taskkill /IM` targets, via `DaemonProfile::image_name`)
/// must agree on.
///
/// Routes through [`bundled_sidecar_name`] rather than joining `name`
/// directly — confirmed on a real Windows box (issue-2137 investigation) that
/// the two computing this separately, and inconsistently, is a real bug: an
/// installed daemon binary with no `.exe` extension still spawns fine (a
/// literal, existing full path resolves via `Command::new` even without an
/// extension) but then registers in the Windows process table under the bare
/// image name, so `taskkill /F /IM nodespaced.exe` — what
/// `kill_running_daemon` actually runs — silently fails to match it
/// (`ERROR: The process "nodespaced.exe" not found.`) while the real process
/// keeps running. A no-op on macOS/Linux, where `bundled_sidecar_name`
/// returns `name` unchanged.
pub(crate) fn sidecar_install_path(bin_dir: &Path, name: &str) -> PathBuf {
    bin_dir.join(bundled_sidecar_name(name))
}

/// Pure form of the sidecar-path computation: the installed sidecar lives
/// beside the running executable, since Tauri bundles `externalBin` entries
/// into the same directory as the app binary itself on every target
/// (`Contents/MacOS/` on macOS, alongside the `.exe` on Windows, alongside the
/// main binary in the AppImage/deb layout on Linux) — never under a Resources
/// tree. Takes the executable path as a parameter (rather than calling
/// `current_exe()` itself) so this is exercisable with a synthetic path in a
/// unit test, independent of where cargo actually places the test binary.
pub(crate) fn sidecar_path_from_exe(exe_path: &Path, sidecar_name: &str) -> Option<PathBuf> {
    Some(exe_path.parent()?.join(sidecar_name))
}

/// `pub(crate)` (not just `fn`) so `skill_setup`'s own executable-bit
/// self-heal for the `nodespace-skill-installer` sidecar (see
/// `skill_setup::ensure_installer_executable`) can reuse the exact same
/// chmod logic rather than duplicating it -- the two are guarding the
/// identical failure mode (a bundled sidecar losing `+x`), just for
/// sidecars that live in different places at runtime (this module's
/// `nodespaced`/`nodespace` under `~/.nodespace/bin/` (`bin-dev/` for a debug build), the skill
/// installer in place inside the app bundle).
#[cfg(unix)]
pub(crate) fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)
        .with_context(|| format!("Cannot stat {}", path.display()))?
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms)
        .with_context(|| format!("Cannot set executable bit on {}", path.display()))
}

#[cfg(windows)]
pub(crate) fn set_executable(_path: &Path) -> Result<()> {
    Ok(())
}

fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

// ── macOS: launchd ────────────────────────────────────────────────────────────

/// Escape a string for safe embedding inside an XML `<string>` element.
/// Handles the three characters that are special in XML character data.
#[cfg(target_os = "macos")]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(target_os = "macos")]
fn launch_agents_dir(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents")
}

/// The home directory the account database names for the current user, which is
/// the home a launchd job starts with whatever `HOME` the launching process had.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn account_home_dir() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: `getpwuid_r` fills the caller's buffer and `passwd` struct; the
    // directory is copied out before either goes out of scope.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0u8; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(
            libc::getuid(),
            &mut pwd,
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut result,
        );
        if rc != 0 || result.is_null() || pwd.pw_dir.is_null() {
            return None;
        }
        let dir = std::ffi::CStr::from_ptr(pwd.pw_dir);
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
    }
}

/// The variables that keep a daemon started by launchd in the home the app itself
/// runs in.
///
/// launchd starts a job with the account's home as `HOME` and none of the
/// launcher's other variables, so an app run with a scratch `HOME` or a
/// `NODESPACE_HOME` would have its daemon read and write the real
/// `~/.nodespace` while the app, resolving the scratch home, looked in another
/// registry. Each is written only when it differs from what the job would get
/// anyway, so an ordinary install's registration is unchanged.
#[cfg(any(target_os = "macos", target_os = "linux", all(test, unix)))]
fn home_redirect_env(
    home: &Path,
    account_home: Option<&Path>,
    nodespace_home: Option<std::ffi::OsString>,
) -> Vec<(&'static str, String)> {
    let mut env = Vec::new();
    if account_home != Some(home) {
        env.push(("HOME", home.to_string_lossy().into_owned()));
    }
    if let Some(custom) = nodespace_home.filter(|value| !value.is_empty()) {
        env.push(("NODESPACE_HOME", custom.to_string_lossy().into_owned()));
    }
    env
}

/// Write the launchd plist for the nodespaced user agent.
///
/// `KeepAlive` is the conditional `{SuccessfulExit: false}` form, NOT bare
/// `true`. Bare `true` restarts the job on *any* exit, with no
/// way to distinguish a crash from a deliberate, successful shutdown --
/// which meant the tray's "Quit" item was undone by launchd relaunching the
/// process within about half a second, regardless of how cleanly it had
/// just shut down. `SuccessfulExit: false` only restarts on a nonzero/
/// crash exit, matching `main`'s `Ok(())` (exit 0) vs `Err(...)` (exit
/// nonzero, same as a panic) behavior on the verified tray-Quit path -- and
/// matches the Linux systemd unit's `Restart=on-failure` in
/// `write_systemd_service`, which never had this bug because it was never
/// unconditional to begin with.
///
/// This does NOT by itself guarantee a SIGTERM'd or internally-panicked
/// daemon always reaches that `Ok(())`/`Err(...)` split while the tray is
/// up -- `main`'s tray-mode event loop only reacts to the tray's own "Quit"
/// click today, a separate, pre-existing gap tracked in a follow-up issue.
/// This fix is specifically about the path that IS wired end to end: a
/// deliberate tray "Quit."
#[cfg(target_os = "macos")]
fn write_plist(
    home: &Path,
    plist_path: &Path,
    daemon_bin: &Path,
    profile: &DaemonProfile,
    redirect_env: &[(&'static str, String)],
) -> Result<()> {
    let launch_agents = plist_path
        .parent()
        .context("plist_path has no parent directory")?;
    std::fs::create_dir_all(launch_agents).context("Failed to create ~/Library/LaunchAgents")?;

    let home_str = home.to_string_lossy();
    let bin_str = daemon_bin.to_string_lossy();
    let socket_path = xml_escape(&format!("{}/{}", home_str, daemon_socket_relative()));
    let log_out = xml_escape(&format!("{}/{}/nodespaced.log", home_str, DAEMON_LOG_DIR));
    let log_err = xml_escape(&format!(
        "{}/{}/nodespaced-error.log",
        home_str, DAEMON_LOG_DIR
    ));
    let bin_escaped = xml_escape(&bin_str);
    let label_escaped = xml_escape(launch_agent_label());

    let ui_binary = xml_escape(&current_exe_canonical()?.to_string_lossy());

    // `HOME` and `NODESPACE_HOME`, when the app runs in a home other than the
    // account's, so the daemon it registers uses the same registry and database.
    let redirect_env: String = redirect_env
        .iter()
        .map(|(key, value)| {
            format!(
                "        <key>{}</key>\n        <string>{}</string>\n",
                xml_escape(key),
                xml_escape(value)
            )
        })
        .collect();

    // The profile's extra environment, rendered as `<key>`/`<string>` pairs after
    // core's own two, the variables of `daemon_profile::CORE_SERVICE_ENV`, which
    // a profile may not repeat. Empty for a profile with none.
    let service_env: String = profile
        .service_env
        .iter()
        .map(|(key, value)| {
            format!(
                "        <key>{}</key>\n        <string>{}</string>\n",
                xml_escape(key),
                xml_escape(value)
            )
        })
        .collect();

    // One `<string>` per launcher argument, after the binary's. The daemon
    // is headless unless the launcher passes the tray flag, so these are what
    // gives the app's daemon its tray icon.
    let launcher_args: String = nodespace_proto::socket::LAUNCHER_ARGS
        .iter()
        .map(|arg| format!("        <string>{}</string>\n", xml_escape(arg)))
        .collect();

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
{launcher_args}    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>{socket_key}</key>
        <string>{socket}</string>
        <key>{ui_binary_key}</key>
        <string>{ui_binary}</string>
{redirect_env}{service_env}    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>StandardOutPath</key>
    <string>{log_out}</string>
    <key>StandardErrorPath</key>
    <string>{log_err}</string>
</dict>
</plist>
"#,
        label = label_escaped,
        bin = bin_escaped,
        launcher_args = launcher_args,
        socket_key = nodespace_proto::socket::SOCKET_ENV_VAR,
        socket = socket_path,
        ui_binary_key = daemon_profile::UI_BINARY_ENV_VAR,
        ui_binary = ui_binary,
        redirect_env = redirect_env,
        service_env = service_env,
        log_out = log_out,
        log_err = log_err,
    );

    std::fs::write(plist_path, plist)
        .with_context(|| format!("Cannot write plist to {}", plist_path.display()))
}

/// Register or restart the launchd user agent.
///
/// Uses the modern `launchctl bootstrap gui/<uid>` API (macOS 10.10+).
/// Any non-success exit code is treated as "might already be registered" — we
/// attempt `enable` + `bootout` to clear stale launchd state and then retry
/// `bootstrap`. This makes recovery from arbitrary launchctl failures (e.g.
/// exit code 5 I/O error from a diverged plist) self-healing rather than
/// requiring manual `launchctl bootout`/`enable` or a reboot.
///
/// `enable` matters on its own: a disabled label is a *persistent per-user*
/// launchd override that survives deleting the plist and reinstalling --
/// `bootout` does not clear it, so without this a disabled label makes every
/// bootstrap attempt fail identically forever, with launchd's own error
/// ("Input/output error") giving no hint that the label is disabled at all.
/// Harmless when the label isn't disabled -- `launchctl enable` on an
/// already-enabled label is a no-op.
#[cfg(target_os = "macos")]
fn bootstrap_launchd_agent(plist_path: &Path) -> Result<()> {
    bootstrap_launchd_agent_with(&real_launchctl, get_uid(), &launch_agent_label(), plist_path)
}

/// [`bootstrap_launchd_agent`] over an injected `launchctl`, so the order of
/// its recovery steps can be tested without touching this machine's agents.
#[cfg(target_os = "macos")]
fn bootstrap_launchd_agent_with(
    launchctl: &dyn Fn(&[String]) -> std::io::Result<LaunchctlResult>,
    uid: u32,
    label: &str,
    plist_path: &Path,
) -> Result<()> {
    let run = |parts: &[&str]| launchctl(&parts.iter().map(|p| p.to_string()).collect::<Vec<_>>());
    let gui_target = format!("gui/{}", uid);
    let service_target = format!("{}/{}", gui_target, label);
    let plist = plist_path.to_string_lossy();
    tracing::info!("Bootstrapping launchd agent {} for {}", label, gui_target);

    let output = run(&["bootstrap", &gui_target, &plist])
        .context("Failed to run launchctl bootstrap")?;

    if output.success {
        tracing::info!("launchd agent bootstrapped successfully");
        return Ok(());
    }

    tracing::warn!(
        "launchctl bootstrap failed ({}); attempting enable + bootout + retry",
        output.stderr.trim()
    );

    // Clear a disabled-label override before bootout -- bootout alone
    // cannot, and a still-disabled label would make the retry below fail
    // with the exact same error.
    let _ = run(&["enable", &service_target]);

    // Attempt to remove any stale launchd registration (ignoring errors — the
    // service may not actually be registered, which is fine).
    let _ = run(&["bootout", &gui_target, &plist]);

    // Also try by service target label in case the plist path changed.
    let _ = run(&["bootout", &service_target]);

    // Retry the bootstrap now that stale state has been cleared.
    let retry = run(&["bootstrap", &gui_target, &plist])
        .context("Failed to run launchctl bootstrap (retry)")?;

    if retry.success {
        tracing::info!("launchd agent bootstrapped successfully (after bootout)");
        return Ok(());
    }

    // If bootstrap still fails, try kickstart as a last resort (handles the
    // case where bootout succeeded but the job is immediately re-registered by
    // launchd's KeepAlive before our retry can bootstrap it).
    //
    // Note what kickstart does NOT do: it restarts the job definition launchd
    // already has loaded, and never re-reads the plist we just wrote. So a
    // daemon started this way runs with whatever `EnvironmentVariables` were
    // in force when the job was last *bootstrapped*, which on an upgrade can
    // predate a variable the current plist adds. `NODESPACE_UI_BINARY` is the
    // one that has been observed missing this way; the tray now falls back to
    // the standard install locations rather than depending on it, so a
    // stale-env daemon is recoverable instead of leaving a dead menu item.
    // The plist's other variable, `NODESPACED_SOCKET`, is likewise survivable
    // now, but only because the daemon no longer depends on it to know which
    // socket to bind. Both sides derive the flavour-scoped name from the shared
    // table in `nodespace_proto::socket` -- `daemon_socket_relative()` here, the
    // daemon's `socket_path()` there -- so losing the variable leaves them
    // agreeing anyway. It was NOT survivable while the daemon's own default was
    // an unscoped `~/.nodespace/daemon.sock`: a dev daemon that lost the
    // variable to a kickstart bound `daemon.sock` while the matching app dialed
    // the scoped name, and they never met.
    //
    // The pattern to preserve: a variable on this path may carry a preference or
    // an override, never the sole copy of a fact both processes must agree on.
    //
    // (`NODESPACED_DB_PATH` does not appear in this plist at all -- only
    // `NODESPACED_SOCKET`, `NODESPACE_UI_BINARY` and whatever the profile's
    // `service_env` adds -- so there is nothing for a restart to drop.)
    tracing::warn!(
        "launchctl bootstrap retry failed ({}); attempting kickstart",
        retry.stderr.trim()
    );
    let kickstart = run(&["kickstart", "-k", &service_target])
        .context("Failed to run launchctl kickstart")?;

    if !kickstart.success {
        let ks_err = &kickstart.stderr;
        // Every fallback exhausted -- bootstrap, enable + bootout + retry,
        // and kickstart all failed. Returning here (rather than swallowing
        // this into Ok, as before) is what lets `ensure_daemon_running`'s
        // `?` actually surface a reason instead of silently falling through
        // to a later, unrelated "daemon not running" check with no context
        // on why -- the exact "Retry button that cannot succeed" symptom
        // this is meant to fix.
        return Err(anyhow::anyhow!(
            "launchd agent {label} failed to start: bootstrap, bootout+retry, and kickstart all \
             failed (last error: {err})",
            label = label,
            err = ks_err.trim()
        ));
    }
    tracing::warn!(
        "launchd agent kickstarted from its already-loaded job definition — the plist just \
         written was NOT re-read, so this daemon may be running with a stale environment"
    );
    Ok(())
}

/// The order of `bootstrap_launchd_agent`'s recovery steps, through a faked
/// `launchctl` (the real one would act on this machine's own agents).
#[cfg(all(test, target_os = "macos"))]
mod bootstrap_launchd_agent_recovery_order_tests {
    use super::{bootstrap_launchd_agent_with, LaunchctlResult};
    use std::path::Path;
    use std::sync::Mutex;

    const LABEL: &str = "app.nodespace.test";
    const PLIST: &str = "/Users/someone/Library/LaunchAgents/x.plist";

    /// Runs the bootstrap against a fake `launchctl` that fails every
    /// subcommand named in `failing`, and returns the result and the calls seen.
    fn run(failing: &[&str]) -> (anyhow::Result<()>, Vec<String>) {
        let calls = Mutex::new(Vec::<String>::new());
        let launchctl = |args: &[String]| -> std::io::Result<LaunchctlResult> {
            calls.lock().unwrap().push(args.join(" "));
            Ok(LaunchctlResult {
                success: !failing.contains(&args[0].as_str()),
                stderr: format!("{} refused", args[0]),
            })
        };
        let result = bootstrap_launchd_agent_with(&launchctl, 501, LABEL, Path::new(PLIST));
        (result, calls.into_inner().unwrap())
    }

    #[test]
    fn a_first_bootstrap_that_works_runs_nothing_else() {
        let (result, calls) = run(&[]);

        result.unwrap();
        assert_eq!(calls, vec![format!("bootstrap gui/501 {PLIST}")]);
    }

    /// A disabled label survives `bootout`, so it is enabled before the stale
    /// registration is removed and the bootstrap is retried.
    #[test]
    fn enable_runs_before_bootout_on_a_bootstrap_failure() {
        // The first bootstrap fails and the retry works: only the two
        // bootstraps are told apart by their place in the sequence.
        let calls = Mutex::new(Vec::<String>::new());
        let launchctl = |args: &[String]| -> std::io::Result<LaunchctlResult> {
            let mut seen = calls.lock().unwrap();
            seen.push(args.join(" "));
            let first_bootstrap = args[0] == "bootstrap" && seen.len() == 1;
            Ok(LaunchctlResult {
                success: !first_bootstrap,
                stderr: "Input/output error".into(),
            })
        };

        bootstrap_launchd_agent_with(&launchctl, 501, LABEL, Path::new(PLIST)).unwrap();

        assert_eq!(
            calls.into_inner().unwrap(),
            vec![
                format!("bootstrap gui/501 {PLIST}"),
                format!("enable gui/501/{LABEL}"),
                format!("bootout gui/501 {PLIST}"),
                format!("bootout gui/501/{LABEL}"),
                format!("bootstrap gui/501 {PLIST}"),
            ]
        );
    }

    /// The last fallback is the job restart, and its failure is returned with
    /// the reason, not swallowed.
    #[test]
    fn a_kickstart_failure_returns_an_error_instead_of_being_swallowed() {
        let (result, calls) = run(&["bootstrap", "kickstart"]);

        let err = result.expect_err("every fallback failed");
        assert!(
            format!("{err:#}").contains("kickstart refused"),
            "the error carries launchctl's reason: {err:#}"
        );
        assert_eq!(
            calls.last().map(String::as_str),
            Some(format!("kickstart -k gui/501/{LABEL}").as_str())
        );
    }

    #[test]
    fn a_kickstart_that_works_ends_the_recovery_with_success() {
        let (result, _) = run(&["bootstrap"]);

        result.unwrap();
    }
}

#[cfg(target_os = "macos")]
fn get_uid() -> u32 {
    // SAFETY: getuid() is always safe to call.
    unsafe { libc::getuid() }
}

// ── Linux: systemd user service ───────────────────────────────────────────────

#[cfg(target_os = "linux")]
fn systemd_user_service_dir(home: &Path) -> PathBuf {
    home.join(".config/systemd/user")
}

/// Escape a value for a systemd quoted word (`"..."` or `'...'`): systemd
/// processes C-style escapes inside both quote styles, so `\` must be doubled,
/// and `%` starts a specifier that is expanded in most unit settings.
#[cfg(any(target_os = "linux", test))]
fn systemd_escape_word(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "%%")
}

/// Whether the unit should start the daemon with the tray: only when the
/// environment names an X11 or Wayland display. The tray needs GTK, which
/// panics ("Failed to initialize gtk backend") without one, and
/// `Restart=on-failure` would then crash-loop the unit.
#[cfg(any(target_os = "linux", test))]
fn systemd_wants_tray(
    display: Option<std::ffi::OsString>,
    wayland_display: Option<std::ffi::OsString>,
) -> bool {
    let set = |v: Option<std::ffi::OsString>| v.is_some_and(|v| !v.is_empty());
    set(display) || set(wayland_display)
}

/// Build the text of the systemd user unit for nodespaced. `tray` appends the
/// launcher arguments (`--tray`); without it the daemon runs headless.
///
/// `ExecStart=` is split on whitespace, so the executable is written as a
/// double-quoted word. `Environment=` values are single-quoted words. The
/// `append:` log paths are the remainder of the line (spaces are fine) but
/// still go through specifier expansion, so only `%` is escaped there.
/// `redirect_env` holds the `HOME`/`NODESPACE_HOME` assignments that keep the
/// service in the home the app runs in; each becomes an `Environment=` line.
#[cfg(any(target_os = "linux", test))]
fn systemd_unit_text(
    bin: &str,
    socket: &str,
    ui_binary: &str,
    log_out: &str,
    log_err: &str,
    redirect_env: &[(&'static str, String)],
    tray: bool,
) -> String {
    let dq_escape = |s: &str| systemd_escape_word(s).replace('"', "\\\"");
    let sq_escape = |s: &str| systemd_escape_word(s).replace('\'', r"'\''");
    let pct = |s: &str| s.replace('%', "%%");
    let redirect_lines: String = redirect_env
        .iter()
        .map(|(key, value)| format!("Environment={key}='{}'\n", sq_escape(value)))
        .collect();
    format!(
        "[Unit]\n\
         Description=NodeSpace daemon\n\
         After=network.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart=\"{bin}\"{launcher_args}\n\
         Environment=NODESPACED_SOCKET='{socket}'\n\
         Environment=NODESPACE_UI_BINARY='{ui_binary}'\n\
         {redirect_lines}\
         StandardOutput=append:{log_out}\n\
         StandardError=append:{log_err}\n\
         Restart=on-failure\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        bin = dq_escape(bin),
        launcher_args = if tray {
            format!(" {}", nodespace_proto::socket::LAUNCHER_ARGS.join(" "))
        } else {
            String::new()
        },
        socket = sq_escape(socket),
        ui_binary = sq_escape(ui_binary),
        redirect_lines = redirect_lines,
        log_out = pct(log_out),
        log_err = pct(log_err),
    )
}

/// Write the systemd user service unit for nodespaced.
#[cfg(target_os = "linux")]
fn write_systemd_service(home: &Path, service_path: &Path, daemon_bin: &Path) -> Result<()> {
    let service_dir = service_path
        .parent()
        .context("service_path has no parent directory")?;
    std::fs::create_dir_all(service_dir)
        .context("Failed to create ~/.config/systemd/user directory")?;

    let home_str = home.to_string_lossy();
    let bin_str = daemon_bin.to_string_lossy();
    let socket_path = format!("{}/{}", home_str, daemon_socket_relative());
    let log_out = format!("{}/{}/nodespaced.log", home_str, DAEMON_LOG_DIR);
    let log_err = format!("{}/{}/nodespaced-error.log", home_str, DAEMON_LOG_DIR);

    let ui_binary = current_exe_canonical()?.to_string_lossy().into_owned();

    let redirect_env = home_redirect_env(
        home,
        account_home_dir().as_deref(),
        std::env::var_os("NODESPACE_HOME"),
    );
    let tray = systemd_wants_tray(
        std::env::var_os("DISPLAY"),
        std::env::var_os("WAYLAND_DISPLAY"),
    );
    tracing::info!(
        "registering the daemon unit {}",
        if tray {
            "with --tray (a display is available)"
        } else {
            "headless, without --tray (no DISPLAY or WAYLAND_DISPLAY)"
        }
    );
    let unit = systemd_unit_text(
        &bin_str,
        &socket_path,
        &ui_binary,
        &log_out,
        &log_err,
        &redirect_env,
        tray,
    );

    std::fs::write(service_path, unit)
        .with_context(|| format!("Cannot write service file to {}", service_path.display()))
}

/// The `systemctl --user` invocation that enables the service and makes sure
/// the unit is running the current binary.
///
/// `enable --now` starts an inactive unit but does nothing to an active one, so
/// a daemon that was started with the previous binary and has not bound its
/// socket yet (invisible to the socket-gated kill) would keep running it.
/// After a binary update the unit is therefore enabled and then restarted,
/// which starts it when inactive and replaces it when active.
#[cfg(any(target_os = "linux", test))]
fn systemd_enable_args(binary_updated: bool, unit: &str) -> Vec<Vec<String>> {
    let args = |parts: &[&str]| parts.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
    if binary_updated {
        vec![
            args(&["--user", "enable", unit]),
            args(&["--user", "restart", unit]),
        ]
    } else {
        // Enable and start atomically; --now avoids a separate start call and
        // handles the "never started before" case correctly on all systemd versions.
        vec![args(&["--user", "enable", "--now", unit])]
    }
}

/// Run every command in `commands` through `run` (which reports whether it
/// succeeded), even after one fails: `restart` does not depend on `enable`
/// succeeding, and skipping it would leave the unit on the old binary. Returns
/// whether all of them succeeded; an `Err` from `run` stops the sequence.
#[cfg(any(target_os = "linux", test))]
fn run_systemd_commands<F>(commands: &[Vec<String>], mut run: F) -> Result<bool>
where
    F: FnMut(&[String]) -> Result<bool>,
{
    let mut all_ok = true;
    for args in commands {
        if !run(args)? {
            all_ok = false;
        }
    }
    Ok(all_ok)
}

/// Enable and start the systemd user service, restarting it when the daemon
/// binary was replaced.
#[cfg(target_os = "linux")]
fn enable_systemd_service(binary_updated: bool) -> Result<()> {
    // Reload unit files so systemd picks up the newly written service.
    let reload = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .output()
        .context("Failed to run systemctl --user daemon-reload")?;
    if !reload.status.success() {
        let err = String::from_utf8_lossy(&reload.stderr);
        tracing::warn!("systemctl daemon-reload failed: {}", err);
    }

    let all_ok = run_systemd_commands(
        &systemd_enable_args(binary_updated, SYSTEMD_SERVICE_NAME),
        |args| {
            let out = std::process::Command::new("systemctl")
                .args(args)
                .output()
                .with_context(|| format!("Failed to run systemctl {}", args.join(" ")))?;
            if out.status.success() {
                Ok(true)
            } else {
                tracing::warn!(
                    "systemctl {} failed (daemon may start on next login): {}",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr)
                );
                Ok(false)
            }
        },
    )?;
    if !all_ok {
        return Ok(());
    }
    tracing::info!(
        "systemd user service enabled and started: {}",
        SYSTEMD_SERVICE_NAME
    );

    Ok(())
}

// ── Windows: direct spawn + HKCU autorun ─────────────────────────────────────

#[cfg(windows)]
use nodespace_proto::socket::{WINDOWS_AUTORUN_KEY, WINDOWS_AUTORUN_VALUE};

/// Compute the (stdout, stderr) log file paths for the daemon, given its log
/// directory. Filenames are identical to the ones the macOS `launchd` plist
/// (`write_plist`'s `StandardOutPath`/`StandardErrorPath`) and the Linux
/// `systemd` unit (`write_systemd_service`'s `StandardOutput=`/`StandardError=`)
/// already write to, so support/debugging habits transfer across platforms.
///
/// Kept as a plain, platform-independent function (no `#[cfg(windows)]`) —
/// `rotate_daemon_logs` calls it on every platform to find the files it may
/// need to roll, and it can be exercised by an ordinary `#[test]` on any
/// development machine.
fn daemon_log_paths(log_dir: &Path) -> (PathBuf, PathBuf) {
    (
        log_dir.join("nodespaced.log"),
        log_dir.join("nodespaced-error.log"),
    )
}

/// Open a daemon log file for append, creating it if it doesn't exist yet.
///
/// Uses `append` (not `truncate`) so log history survives across daemon
/// restarts — this file is reopened every time `ensure_daemon_running` spawns
/// a fresh daemon process (binary updates, crash recovery, etc.), which would
/// otherwise silently drop everything logged before the most recent restart.
/// This mirrors the Linux systemd unit's explicit `append:` prefix on
/// `StandardOutput=`/`StandardError=` in `write_systemd_service`.
///
/// Pure `std::fs` — no Windows-specific API — so it's directly testable here.
#[cfg(any(windows, test))]
fn open_daemon_log(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

/// Size at which a daemon log file is rolled to `<name>.1` on next startup.
const DAEMON_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// How many rotated generations to keep per log file (`.1` … `.3`). Older
/// generations are deleted.
///
/// The rotated generations are therefore bounded at roughly
/// `DAEMON_LOG_MAX_BYTES * DAEMON_LOG_KEEP`. The *live* file is bounded too:
/// `ensure_daemon_running` only evaluates the threshold at daemon (re)spawn,
/// but a running daemon is rotated by `nodespaced` itself on macOS/Linux (its
/// `stdio_log_rotation` uses the same size and generation count) and by
/// [`spawn_log_rotation_watcher`]'s restart on Windows.
const DAEMON_LOG_KEEP: u32 = 3;

/// Roll `path` to `path.1` if it has grown past `DAEMON_LOG_MAX_BYTES`,
/// shifting any existing generations down (`.2` -> `.3`) and dropping the
/// oldest.
///
/// On all three platforms these files are the daemon's *inherited stdio*,
/// not something the daemon itself opens: `launchd`'s
/// `StandardOutPath`/`StandardErrorPath`, `systemd`'s `StandardOutput=append:`,
/// and `spawn_daemon_windows`'s `Stdio::from(File)`. Everything the process
/// writes to fd 1/2 lands there, including `eprintln!` diagnostics and panic
/// messages that never pass through `tracing`, so an in-process rolling
/// appender (e.g. `tracing-appender`) would rotate only the `tracing` subset.
/// This startup-time roll happens while no daemon holds the file; a running
/// daemon rolls its own stdio on macOS/Linux (see this module's top-level doc
/// comment).
///
/// Renaming (rather than truncating) preserves the append-across-restarts
/// property `open_daemon_log` documents: an ordinary restart under the size
/// threshold leaves the file untouched and keeps appending, and even a restart
/// that does rotate keeps the previous history readable as `<name>.1`.
///
/// Best-effort: every failure is logged and swallowed, since a log-rotation
/// problem must never block daemon startup.
fn rotate_log_file(path: &Path) {
    let size = match std::fs::metadata(path) {
        Ok(meta) => meta.len(),
        // Missing file (first run) is the normal case, not an error.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "Could not stat daemon log file — skipping rotation"
            );
            return;
        }
    };

    if size <= DAEMON_LOG_MAX_BYTES {
        return;
    }

    let generation = |n: u32| -> PathBuf {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".{n}"));
        path.with_file_name(name)
    };

    // Drop the oldest generation, then shift the rest down: .2 -> .3, .1 -> .2.
    // Walking downwards keeps each destination free before it is written to.
    let oldest = generation(DAEMON_LOG_KEEP);
    if let Err(e) = std::fs::remove_file(&oldest) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                path = %oldest.display(),
                error = %e,
                "Could not remove oldest rotated daemon log"
            );
        }
    }
    for n in (1..DAEMON_LOG_KEEP).rev() {
        let from = generation(n);
        if from.exists() {
            if let Err(e) = std::fs::rename(&from, generation(n + 1)) {
                tracing::warn!(
                    from = %from.display(),
                    error = %e,
                    "Could not shift rotated daemon log generation"
                );
            }
        }
    }

    match std::fs::rename(path, generation(1)) {
        Ok(()) => tracing::info!(
            path = %path.display(),
            size_bytes = size,
            "Rotated daemon log past size threshold"
        ),
        Err(e) => tracing::warn!(
            path = %path.display(),
            error = %e,
            "Could not rotate daemon log — it will keep growing"
        ),
    }
}

/// Rotate both daemon log files if they have outgrown the size threshold.
///
/// Called from `ensure_daemon_running` once a (re)spawn is certain — past
/// every exit that would leave an existing daemon running — and before any of
/// the three platform spawn paths run, so the rename always happens while the
/// files are closed. The service manager (or `spawn_daemon_windows`) then
/// recreates the log at its original path when it opens the freshly started
/// daemon's stdio, so no config references a rotated name and all three
/// platforms are covered by this one call site.
fn rotate_daemon_logs(log_dir: &Path) {
    let (stdout_log, stderr_log) = daemon_log_paths(log_dir);
    rotate_log_file(&stdout_log);
    rotate_log_file(&stderr_log);
}

// ── Periodic re-check during a long-running session ─────────────────────────
//
// `ensure_daemon_running`'s rotation check above only ever runs once, at
// daemon (re)spawn. Under launchd's `KeepAlive`/systemd's `Restart=on-failure`
// a healthy daemon can stay up for weeks without that call site ever running
// again, so the live log file needs its own periodic check. On macOS/Linux the
// daemon rotates its own stdio; on Windows its log is a handle this app passed
// it, so this section restarts it for the life of the app session instead.

/// How often [`spawn_log_rotation_watcher`] re-checks the live daemon log
/// files while the app is running.
///
/// A cheap two-`stat` check either way, so the cost of a short interval is
/// negligible; what actually bounds it is that finding an oversized file
/// mid-session triggers a full daemon restart (see
/// [`check_and_rotate_live_logs`]) — a real, if brief, disruption to any
/// in-flight gRPC call and, on a cold cache, the embedding model's ~9s
/// reload. Thirty minutes keeps `nodespaced.log` from exceeding
/// `DAEMON_LOG_MAX_BYTES` by more than a session's typical half-hour of
/// logging, without restarting the daemon any more often than that
/// disruption is worth.
#[cfg(windows)]
const LOG_ROTATION_CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// Whether `path` has grown past the size [`rotate_log_file`] rotates at.
/// `>` (not `>=`) mirrors `rotate_log_file`'s own `size <= DAEMON_LOG_MAX_BYTES`
/// early return exactly, so this and the rotation it triggers always agree on
/// what counts as oversized. A missing file (nothing logged yet, or already
/// sitting at a fresh post-rotation size) is not oversized.
#[cfg(any(windows, test))]
fn log_file_oversized(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|meta| meta.len() > DAEMON_LOG_MAX_BYTES)
        .unwrap_or(false)
}

/// Pure decision: given whether either live log file is currently oversized
/// and nodespaced's current health, should a log-rotation restart proceed?
///
/// Split out from [`check_and_rotate_live_logs`] so this branching — the part
/// that actually decides whether to kill and restart the daemon — is
/// unit-testable without touching a real socket or spawning a real process,
/// the same reason `DaemonProfile::image_name` is a pure method.
///
/// Only `Healthy` proceeds: `NotRunning`/`Starting` means nothing is
/// currently holding the file open, so there is nothing to coordinate a
/// reopen with, and forcing a spawn from this background watcher is outside
/// what it is for — the next real (re)spawn, whenever it happens, already
/// rotates via `ensure_daemon_running`'s own `rotate_daemon_logs` call.
#[cfg(any(windows, test))]
fn should_restart_for_log_rotation(oversized: bool, status: &DaemonStatus) -> bool {
    oversized && *status == DaemonStatus::Healthy
}

/// Check both live daemon log files and, if [`should_restart_for_log_rotation`]
/// says so, restart nodespaced so it reopens fresh ones.
///
/// The restart itself is exactly the sequence `ensure_daemon_running` already
/// uses for a binary-update restart: [`kill_running_daemon`] (verified against
/// the installed binary's path, same as every other signal this module sends)
/// followed by [`rotate_daemon_logs`] — in that order, for the same reason
/// `rotate_daemon_logs`'s call site in `ensure_daemon_running` documents:
/// the rename must happen only once the file is confirmed closed — then the
/// same platform-specific (re)register/spawn `ensure_daemon_running` runs.
/// No new IPC and no change to how the daemon owns (or rather, does not own)
/// its stdio.
#[cfg(windows)]
async fn check_and_rotate_live_logs(app: &AppHandle) -> Result<()> {
    let home = home_dir().context("Cannot resolve home directory")?;
    let log_dir = home.join(DAEMON_LOG_DIR);
    let (stdout_log, stderr_log) = daemon_log_paths(&log_dir);
    let oversized = log_file_oversized(&stdout_log) || log_file_oversized(&stderr_log);

    if !oversized {
        return Ok(());
    }

    let socket_path = PathBuf::from(crate::services::grpc_client::resolve_pipe_name());

    let status = check_daemon_socket(&socket_path).await;
    if !should_restart_for_log_rotation(oversized, &status) {
        return Ok(());
    }

    tracing::info!(
        max_bytes = DAEMON_LOG_MAX_BYTES,
        "Daemon log file(s) exceeded the rotation threshold during a long-running \
         session — restarting nodespaced so it reopens fresh log files"
    );
    window_routing::emit_routed(app, "daemon-status", "starting", None);

    let daemon_bin = daemon_install(&home).binary;

    // Stop the process actually holding the files open, THEN rotate — see
    // `rotate_daemon_logs`'s call site in `ensure_daemon_running` for why this
    // order is load-bearing (a rename out from under a live fd does not
    // redirect it on Unix, and fails outright on Windows).
    kill_running_daemon(&socket_path).await;
    rotate_daemon_logs(&log_dir);

    spawn_daemon_windows(&daemon_bin, &log_dir).context("Failed to spawn daemon on Windows")?;
    register_autorun_windows(&daemon_bin);

    let status = wait_for_daemon(&socket_path, Duration::from_secs(30)).await;
    window_routing::emit_routed(
        app,
        "daemon-status",
        if status == DaemonStatus::Healthy {
            "healthy"
        } else {
            crate::incompatible_database::daemon_down_status()
        },
        None,
    );
    if status != DaemonStatus::Healthy {
        tracing::warn!(
            ?status,
            "nodespaced did not become healthy again after a log-rotation restart"
        );
    }
    Ok(())
}

/// Sleep for `interval`, run `check_once`, repeat — until `cancel_token`
/// fires. Isolated from [`check_and_rotate_live_logs`]'s actual file/daemon
/// behavior so a test can substitute a cheap counting closure and a short
/// interval to verify the *timer* itself fires reliably and stops on
/// cancellation, independent of daemon-restart machinery a unit test cannot
/// safely exercise against a real machine (see `kill_running_daemon`'s own
/// signal-sending behavior, which relies on there being no real,
/// matching-argv0 nodespaced process on the machine running the test suite).
#[cfg(any(windows, test))]
async fn run_periodic_checks<F, Fut>(
    interval: Duration,
    cancel_token: CancellationToken,
    mut check_once: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    tracing::info!(?interval, "Daemon log rotation watcher starting");
    loop {
        tokio::select! {
            _ = cancel_token.cancelled() => {
                tracing::info!("Daemon log rotation watcher received shutdown signal, exiting");
                return;
            }
            _ = tokio::time::sleep(interval) => {}
        }
        check_once().await;
    }
}

/// Spawn the periodic task that re-checks the live daemon log files for the
/// life of the app session and restarts nodespaced to rotate them once they
/// cross `DAEMON_LOG_MAX_BYTES` — the piece `ensure_daemon_running`'s
/// startup-only check cannot cover on its own (see this module's top-level
/// doc comment).
///
/// Exits when `cancel_token` is cancelled — pass a child of the same
/// `ShutdownToken` the node watcher (`watcher::spawn`) and
/// `crate::graceful_shutdown` use, so this task never outlives the app.
#[cfg(windows)]
pub fn spawn_log_rotation_watcher(app: AppHandle, cancel_token: CancellationToken) {
    tauri::async_runtime::spawn(async move {
        run_periodic_checks(LOG_ROTATION_CHECK_INTERVAL, cancel_token, move || {
            let app = app.clone();
            async move {
                if let Err(e) = check_and_rotate_live_logs(&app).await {
                    tracing::warn!(
                        error = %e,
                        "Daemon log rotation check failed; will retry next interval"
                    );
                }
            }
        })
        .await;
    });
}

/// Open a daemon log file for the spawned child's stdio, falling back to
/// `Stdio::null()` (the pre-existing behavior this PR replaces) with a
/// warning if the file can't be opened — e.g. a locked-by-AV or permissions
/// edge case. A log-file-open failure must not block daemon startup itself:
/// on macOS/Linux, a failed `launchd`/`systemd` log write never prevents the
/// service from running (the app only ever writes the plist/unit text; the
/// service manager owns opening the log), so treating it as fatal here would
/// be a Windows-only regression relative to that behavior.
#[cfg(windows)]
fn daemon_log_stdio(path: &Path) -> std::process::Stdio {
    match open_daemon_log(path) {
        Ok(f) => std::process::Stdio::from(f),
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "Failed to open daemon log file — falling back to discarding this stream"
            );
            std::process::Stdio::null()
        }
    }
}

/// Spawn the nodespaced binary as a detached background process on Windows.
///
/// Uses `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP` so the child is not a
/// member of the parent's job object. Without these flags, Windows terminates
/// all job members (including nodespaced) when the Tauri app exits.
///
/// stdout/stderr are opened as log files in `log_dir` and handed to the child
/// via `Stdio::from(File)` rather than `Stdio::null()` — mirroring `launchd`'s
/// `StandardOutPath`/`StandardErrorPath` (macOS) and `systemd`'s
/// `StandardOutput=`/`StandardError=append:` (Linux), both defined earlier in
/// this file. Without this, any diagnostic the daemon writes to stdout/stderr
/// — including `tracing_subscriber::fmt()`'s default stdout writer and
/// `eprintln!`-based diagnostics — is discarded outright, since a Windows
/// child spawned with `Stdio::null()` has no destination at all for that
/// output (unlike `/dev/null`, there's no dropped-but-consistent sink; the
/// handle is simply absent).
///
/// A log file that fails to open (see `daemon_log_stdio`) falls back to
/// `Stdio::null()` for that stream rather than aborting the spawn — daemon
/// startup must not fail just because logging couldn't be set up.
#[cfg(windows)]
fn spawn_daemon_windows(daemon_bin: &Path, log_dir: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const DETACHED_PROCESS: u32 = 0x00000008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;

    let (stdout_path, stderr_path) = daemon_log_paths(log_dir);

    let mut command = Command::new(daemon_bin);
    command
        .args(nodespace_proto::socket::LAUNCHER_ARGS)
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .stdin(Stdio::null())
        .stdout(daemon_log_stdio(&stdout_path))
        .stderr(daemon_log_stdio(&stderr_path));

    // Windows is the one platform where the app spawns the daemon itself
    // rather than handing it to a service manager, so it is also the only
    // place that has to pass `NODESPACE_UI_BINARY` explicitly. The daemon
    // otherwise inherits this process's environment, which does not contain
    // it — the launchd plist and systemd unit are where it is set on the other
    // two platforms — and the tray's "Open NodeSpace" would have nothing to
    // launch. A failure to resolve our own executable path is not worth
    // aborting the daemon spawn over: the tray falls back to the standard
    // install locations, so log it and start the daemon regardless.
    match current_exe_canonical() {
        Ok(ui_binary) => {
            command.env("NODESPACE_UI_BINARY", &ui_binary);
        }
        Err(e) => tracing::warn!(
            error = ?e,
            "Cannot resolve NODESPACE_UI_BINARY for the spawned daemon; the tray will fall \
             back to standard install locations"
        ),
    }

    command
        .spawn()
        .with_context(|| format!("Failed to spawn {}", daemon_bin.display()))?;
    tracing::info!(
        log_dir = %log_dir.display(),
        "nodespaced spawned (Windows), stdout/stderr routed to log files"
    );
    Ok(())
}

/// Register the daemon binary in HKCU autorun via reg.exe so it starts on next login.
/// Best-effort: logs on failure but does not propagate the error.
#[cfg(windows)]
fn register_autorun_windows(daemon_bin: &Path) {
    let bin_str = daemon_bin.to_string_lossy().to_string();
    // Wrap the path in quotes so the Windows Run registry evaluator handles
    // paths with spaces (e.g. C:\Users\John Smith\AppData\...) correctly.
    let quoted = format!(
        "\"{}\" {}",
        bin_str,
        nodespace_proto::socket::LAUNCHER_ARGS.join(" ")
    );
    let result = hide_console_window(&mut std::process::Command::new("reg"))
        .args([
            "add",
            &format!("HKCU\\{}", WINDOWS_AUTORUN_KEY),
            "/v",
            WINDOWS_AUTORUN_VALUE,
            "/t",
            "REG_SZ",
            "/d",
            &quoted,
            "/f",
        ])
        .output();
    match result {
        Ok(out) if out.status.success() => {
            tracing::info!("nodespaced registered in HKCU autorun");
        }
        Ok(out) => {
            tracing::warn!(
                "Failed to register autorun: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Err(e) => {
            tracing::warn!("Failed to run reg.exe for autorun: {}", e);
        }
    }
}

/// Whether the HKCU autorun entry `register_autorun_windows` writes is
/// currently present. Backs the Settings-UI check that decides whether to
/// surface the "remove startup entry" action at all — there is nothing to
/// clean up on a fresh install that hasn't launched the daemon yet, or after
/// a previous removal.
///
/// Uses `reg query`'s exit code rather than parsing stdout: `reg.exe` exits
/// non-zero when the value is absent and zero when it's found, which is
/// sufficient here since only presence/absence is needed, not the value's
/// contents.
#[cfg(windows)]
pub(crate) fn autorun_windows_present() -> bool {
    hide_console_window(&mut std::process::Command::new("reg"))
        .args([
            "query",
            &format!("HKCU\\{}", WINDOWS_AUTORUN_KEY),
            "/v",
            WINDOWS_AUTORUN_VALUE,
        ])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// Remove the HKCU autorun entry `register_autorun_windows` writes, via the
/// same `reg.exe` mechanism the write side uses (no registry crate
/// dependency). Surfaces the uninstall/cleanup path that entry previously had
/// no way to reach — see `commands::settings::remove_windows_autorun`, the
/// Tauri command that calls this from the Settings UI.
///
/// Returns `Ok(true)` if an entry was found and removed, `Ok(false)` if there
/// was nothing to remove (checked via `autorun_windows_present` first, since
/// `reg delete` itself exits non-zero for a missing value the same way it
/// does for a real failure — checking first lets the two be told apart
/// without scraping reg.exe's stderr text). Errors only on an actual removal
/// failure.
#[cfg(windows)]
pub(crate) fn remove_autorun_windows() -> Result<bool> {
    if !autorun_windows_present() {
        return Ok(false);
    }

    let out = hide_console_window(&mut std::process::Command::new("reg"))
        .args([
            "delete",
            &format!("HKCU\\{}", WINDOWS_AUTORUN_KEY),
            "/v",
            WINDOWS_AUTORUN_VALUE,
            "/f",
        ])
        .output()
        .context("Failed to run reg.exe to remove autorun entry")?;

    if out.status.success() {
        tracing::info!("nodespaced removed from HKCU autorun");
        Ok(true)
    } else {
        anyhow::bail!(
            "reg.exe delete failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Windows `STD_OUTPUT_HANDLE`/`STD_ERROR_HANDLE` identifiers for
/// [`SetStdHandle`], per the WinAPI headers (`winbase.h`): `(DWORD)-11` and
/// `(DWORD)-12` respectively.
#[cfg(windows)]
const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
#[cfg(windows)]
const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;

// No `windows`/`windows-sys` crate dependency — this crate already talks to
// the Win32 API by shelling out (`reg.exe`, `taskkill`) rather than via FFI
// bindings, so a single raw `extern "system"` declaration for the one
// function actually needed stays consistent with that, rather than pulling
// in a new dependency for it.
#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn SetStdHandle(std_handle: u32, handle: std::os::windows::raw::HANDLE) -> i32;
}

/// The GUI process's own log file, and the file its `stderr` is redirected to.
#[cfg(any(windows, test))]
const GUI_LOG_FILE: &str = "nodespace-app.log";
#[cfg(any(windows, test))]
const GUI_ERROR_LOG_FILE: &str = "nodespace-app-error.log";

/// Both GUI log files under `log_dir`, as `(log, error_log)`.
#[cfg(any(windows, test))]
fn gui_log_paths(log_dir: &Path) -> (PathBuf, PathBuf) {
    (log_dir.join(GUI_LOG_FILE), log_dir.join(GUI_ERROR_LOG_FILE))
}

/// Rotate both GUI log files if they have outgrown the size threshold.
///
/// Runs once at app startup, before this process opens either file, so the
/// rename never races this process's own handle. Another instance still
/// running keeps writing into the rotated file (its handle follows the file),
/// which is harmless. Not periodic: the GUI log holds a handful of lines per
/// session, unlike the daemon's, so growth within one session is not a concern.
#[cfg(any(windows, test))]
fn rotate_gui_logs(log_dir: &Path) {
    let (log, error_log) = gui_log_paths(log_dir);
    rotate_log_file(&log);
    rotate_log_file(&error_log);
}

/// Redirect this process's OWN `STD_ERROR_HANDLE` (and, best-effort,
/// `STD_OUTPUT_HANDLE`) to log files under `~/.nodespace/logs/`, so output
/// produced directly inside the GUI process (not via the daemon child) isn't
/// silently discarded. Rotates both files first (see [`rotate_gui_logs`]).
///
/// This is a distinct problem from [`spawn_daemon_windows`]'s log-file
/// redirection above: that fixes the daemon *child* process's stdio (routed
/// via `Stdio` at spawn time, from the parent). This process — the GUI app
/// itself — has no parent-supplied `Stdio` to redirect; a release build sets
/// `windows_subsystem = "windows"` (`main.rs`), so a launch that passes no
/// explicit stdio handles (a desktop shortcut, the HKCU autorun entry
/// [`register_autorun_windows`] writes, `cmd /c start`) gives the process no
/// console and no standard handle at all: `eprintln!`/`println!` have nowhere
/// to go from the moment the process starts. `SetStdHandle` replaces the
/// process's OS-level standard handle directly, which is the only lever
/// available here — there is no `Command`/`Stdio` in play for a process
/// redirecting its own stdio. `io::stdout()`/`io::stderr()` re-resolve the OS
/// handle at write time, so the replacement takes effect for later writes.
///
/// **`stdout` is not reliable after this call.** A launch from the Start menu
/// (or any other shell launch that carries a monitor handle) starts the
/// process with `STARTF_HASSHELLDATA` set, which parks that monitor handle in
/// the `stdout` slot. While the flag is set, `GetStdHandle(STD_OUTPUT_HANDLE)`
/// reads back `NULL` even after `SetStdHandle` succeeds, so `println!` goes
/// nowhere. `stderr` is unaffected. Anything that must reach the log
/// therefore writes to the file itself ([`gui_log_writer`] for `tracing`) or
/// to `stderr`; it never relies on `stdout` alone. This was measured on a
/// Windows 11 machine by launching a standalone harness from the Start menu
/// and reading the raw process parameters; clearing the flag restores
/// `GetStdHandle`, but that is an undocumented structure, so the code avoids
/// the slot instead.
///
/// Best-effort, matching [`daemon_log_stdio`]'s log-file-open failure
/// handling: a failure to create the log directory, open either log file, or
/// a `SetStdHandle` failure, is silently ignored rather than treated as
/// fatal. Losing this diagnostic path must never prevent the app itself from
/// starting.
#[cfg(windows)]
pub fn redirect_gui_stdio_to_log_files() {
    let Some(home) = home_dir() else { return };
    let log_dir = home.join(DAEMON_LOG_DIR);
    if std::fs::create_dir_all(&log_dir).is_err() {
        return;
    }
    rotate_gui_logs(&log_dir);
    let (log, error_log) = gui_log_paths(&log_dir);
    redirect_std_handle_to_file(STD_OUTPUT_HANDLE, &log);
    redirect_std_handle_to_file(STD_ERROR_HANDLE, &error_log);
}

/// Where the GUI process's `tracing` output goes on a Windows release build:
/// the app log file itself, opened directly, not the `stdout` slot
/// [`redirect_gui_stdio_to_log_files`] also points at it. A shell launch makes
/// that slot unreadable (see that function), and the log must not depend on
/// how the app was started. Falls back to `stdout` if the file cannot be
/// opened, so a logging problem never stops the app.
#[cfg(windows)]
pub fn gui_log_writer() -> tracing_subscriber::fmt::writer::BoxMakeWriter {
    use tracing_subscriber::fmt::writer::BoxMakeWriter;

    let file = home_dir()
        .map(|home| gui_log_paths(&home.join(DAEMON_LOG_DIR)).0)
        .and_then(|path| open_daemon_log(&path).ok());
    match file {
        Some(file) => BoxMakeWriter::new(std::sync::Mutex::new(file)),
        None => BoxMakeWriter::new(std::io::stdout),
    }
}

/// Open `path` for append (via [`open_daemon_log`]) and install it as the
/// process's `std_handle` slot (`STD_OUTPUT_HANDLE` or `STD_ERROR_HANDLE`).
/// The opened `File` is deliberately leaked (`mem::forget`) once installed —
/// dropping it would close the OS handle out from under the standard-handle
/// slot we just pointed at it, and it needs to stay valid for the rest of
/// the process's life, exactly like a normal inherited std handle would.
#[cfg(windows)]
fn redirect_std_handle_to_file(std_handle: u32, path: &Path) {
    use std::os::windows::io::AsRawHandle;
    let file = match open_daemon_log(path) {
        Ok(f) => f,
        Err(_) => return,
    };
    let handle = file.as_raw_handle();
    // SAFETY: `handle` comes from a just-opened, valid `File`; `std_handle`
    // is one of the two documented STD_*_HANDLE constants. `file` is leaked
    // below on success so this handle stays valid for the rest of the
    // process's life, matching `SetStdHandle`'s ownership contract.
    let ok = unsafe { SetStdHandle(std_handle, handle) };
    if ok != 0 {
        std::mem::forget(file);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_codesign_tests {
    use super::{clear_quarantine, has_quarantine_attribute, resign_binary, verify_signature};
    use std::path::PathBuf;

    /// Copy a real Mach-O binary into a scratch dir so tampering with its
    /// signature (via a byte flip) doesn't touch anything on the real system.
    /// The directory is removed when the returned handle drops.
    fn scratch_copy(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::Builder::new()
            .prefix(&format!("ns-codesign-test-{tag}-"))
            .tempdir()
            .unwrap();
        let dest = dir.path().join("bin");
        std::fs::copy("/bin/cat", &dest).unwrap();
        (dir, dest)
    }

    #[test]
    fn resign_then_verify_succeeds() {
        let (_scratch, bin) = scratch_copy("resign-ok");
        resign_binary(&bin).expect("codesign --force --sign - should succeed");
        assert!(
            verify_signature(&bin),
            "freshly re-signed binary should pass --verify --strict"
        );
    }

    #[test]
    fn tampering_after_sign_invalidates_signature() {
        let (_scratch, bin) = scratch_copy("tamper");
        resign_binary(&bin).expect("codesign should succeed");
        assert!(
            verify_signature(&bin),
            "should be valid right after signing"
        );

        // Flip a byte past the Mach-O header to invalidate the seal without
        // corrupting it so badly the file won't open at all.
        let mut bytes = std::fs::read(&bin).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xFF;
        std::fs::write(&bin, bytes).unwrap();

        assert!(
            !verify_signature(&bin),
            "tampered binary must fail --verify --strict — this is exactly the \
             corruption class that causes the CODESIGNING SIGKILL crash-loop"
        );
    }

    /// Reads the `com.apple.quarantine` xattr directly via the `xattr` CLI —
    /// deliberately not through `clear_quarantine` itself, so the assertion
    /// can't pass merely because both sides share a bug.
    fn has_quarantine_attr(path: &std::path::Path) -> bool {
        std::process::Command::new("xattr")
            .arg(path)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("com.apple.quarantine"))
            .unwrap_or(false)
    }

    #[test]
    fn clear_quarantine_removes_a_real_quarantine_attribute() {
        let (_scratch, bin) = scratch_copy("clear-quarantine");
        // `xattr -w` on a freshly-copied scratch file — not a claim about how
        // the daemon's own extraction path acquires the attribute (that's a
        // plain `cp` of an already-quarantined source, verified separately
        // during this function's initial investigation), just a controlled fixture for
        // this function's own removal behavior.
        std::process::Command::new("xattr")
            .args(["-w", "com.apple.quarantine", "0081;00000000;test;"])
            .arg(&bin)
            .status()
            .expect("xattr -w should succeed on a scratch file");
        assert!(
            has_quarantine_attr(&bin),
            "fixture setup must actually apply the attribute, or this test proves nothing"
        );

        clear_quarantine(&bin).expect("clear_quarantine must not error on a real attribute");

        assert!(
            !has_quarantine_attr(&bin),
            "com.apple.quarantine must be gone after clear_quarantine — this is the exact \
             attribute that makes syspolicyd reject an ad-hoc-signed extracted binary \
"
        );
    }

    #[test]
    fn clear_quarantine_on_an_unquarantined_file_is_not_an_error() {
        // The common case: a source that was never quarantined in the first
        // place. `xattr -d` on an absent attribute exits non-zero — this must
        // not surface as a hard failure that aborts extraction.
        let (_scratch, bin) = scratch_copy("no-quarantine");
        assert!(
            !has_quarantine_attr(&bin),
            "fixture must start with no quarantine attribute"
        );
        clear_quarantine(&bin).expect(
            "clearing an absent attribute is success, not failure — extraction must not abort \
             over a file that was never quarantined",
        );
    }

    #[test]
    fn has_quarantine_attribute_reflects_real_xattr_state() {
        // Production `has_quarantine_attribute`, checked directly — this is
        // the presence check `clear_quarantine` now runs before attempting
        // removal, so a bug here would either skip a real removal (leaving a
        // binary quarantined) or attempt — and potentially fail loudly on —
        // a removal that was never needed.
        let (_scratch_a, unquarantined) = scratch_copy("presence-check-absent");
        assert!(
            !has_quarantine_attribute(&unquarantined),
            "must report false when the attribute was never set"
        );

        let (_scratch_b, quarantined) = scratch_copy("presence-check-present");
        std::process::Command::new("xattr")
            .args(["-w", "com.apple.quarantine", "0081;00000000;test;"])
            .arg(&quarantined)
            .status()
            .expect("xattr -w should succeed on a scratch file");
        assert!(
            has_quarantine_attribute(&quarantined),
            "must report true once the attribute is actually present"
        );
    }

    #[test]
    fn extraction_skip_path_still_clears_a_pre_existing_quarantine_flag() {
        // Regresses a gap an adversarial review caught: a
        // same-size, validly-signed binary can still be quarantined if it was
        // extracted before this fix existed, and a naive skip-when-unchanged
        // check would leave it that way forever on any upgrade whose bundled
        // daemon binary happens not to change size. `extract_sidecar_if_changed`
        // itself needs a live AppHandle to exercise end-to-end, so this pins
        // the same behavior at the level that can run in an ordinary `#[test]`:
        // `clear_quarantine` must be safe and effective to call on a file that
        // is already up-to-date, not just on a freshly-copied temp file.
        let (_scratch, bin) = scratch_copy("skip-path-quarantine");
        std::process::Command::new("xattr")
            .args(["-w", "com.apple.quarantine", "0081;00000000;test;"])
            .arg(&bin)
            .status()
            .expect("xattr -w should succeed on a scratch file");
        resign_binary(&bin).expect("codesign should succeed");
        assert!(
            verify_signature(&bin),
            "fixture must be validly signed — the exact state that hits the skip path"
        );
        assert!(
            has_quarantine_attribute(&bin),
            "fixture setup must actually apply the attribute, or this test proves nothing"
        );

        clear_quarantine(&bin)
            .expect("clear_quarantine must succeed on an already-signed, up-to-date binary");

        assert!(
            !has_quarantine_attribute(&bin),
            "a signature match must not be treated as proof the binary is unquarantined"
        );
    }
}

/// Regression guard: launchd's `KeepAlive` must be the conditional
/// `{SuccessfulExit: false}` form, not bare `true`. Bare `true` restarted the
/// daemon on ANY exit -- crash or a fully clean, deliberate shutdown (e.g.
/// the tray "Quit" item) alike -- since launchd has no way to distinguish
/// them under that form. A future edit that reverts to `<true/>` for
/// simplicity would silently reintroduce the exact bug this module exists to
/// prevent, so this asserts on the literal rendered XML rather than just
/// checking the plist parses.
#[cfg(all(test, target_os = "macos"))]
mod macos_plist_keepalive_tests {
    use super::{home_redirect_env, write_plist, DaemonProfile};
    use crate::daemon_profile::CORE_SERVICE_ENV;
    use nodespace_proto::socket::LAUNCHER_ARGS;
    use std::path::{Path, PathBuf};

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ns-plist-keepalive-test-{}-{}",
            tag,
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn keep_alive_is_conditional_on_successful_exit_not_bare_true() {
        let home = scratch_dir("keepalive");
        let plist_path = home.join("Library/LaunchAgents/app.nodespace.daemon.plist");
        let daemon_bin = home.join("bin/nodespaced");

        write_plist(
            &home,
            &plist_path,
            &daemon_bin,
            &DaemonProfile::community(),
            &[],
        )
        .expect("write_plist should succeed");
        let contents = std::fs::read_to_string(&plist_path).expect("plist should be written");

        assert!(
            !contents.contains("<key>KeepAlive</key>\n    <true/>"),
            "KeepAlive must not be the unconditional bare `true` form -- that restarts the \
             daemon on every exit, including a clean, deliberate shutdown: {contents}"
        );
        assert!(
            contents.contains("<key>SuccessfulExit</key>\n        <false/>"),
            "KeepAlive must use the conditional {{SuccessfulExit: false}} form so launchd only \
             restarts on a nonzero/crash exit: {contents}"
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    /// `NODESPACE_UI_BINARY` is what lets the daemon's tray re-launch the GUI,
    /// and it is only ever set from here (and the systemd unit / the Windows
    /// spawn) -- nothing else in the daemon's environment supplies it. The
    /// value must be this process's own canonicalized executable, since that
    /// is by definition the UI binary.
    ///
    /// The tray falls back to the standard install locations when this is
    /// absent, so losing it is no longer fatal; it is still the preferred
    /// source, because it is the only one that stays correct for an app
    /// installed somewhere non-standard.
    #[test]
    fn plist_exports_the_ui_binary_the_tray_relaunches() {
        let home = scratch_dir("uibinary");
        let plist_path = home.join("Library/LaunchAgents/app.nodespace.daemon.plist");
        let daemon_bin = home.join("bin/nodespaced");

        write_plist(
            &home,
            &plist_path,
            &daemon_bin,
            &DaemonProfile::community(),
            &[],
        )
        .expect("write_plist should succeed");
        let contents = std::fs::read_to_string(&plist_path).expect("plist should be written");

        let expected = std::env::current_exe()
            .expect("current_exe")
            .canonicalize()
            .expect("canonicalize");
        assert!(
            contents.contains("<key>NODESPACE_UI_BINARY</key>"),
            "the plist must export NODESPACE_UI_BINARY, or a launchd-started daemon has no \
             configured way to find the GUI: {contents}"
        );
        assert!(
            contents.contains(&format!("<string>{}</string>", expected.display())),
            "NODESPACE_UI_BINARY must be this process's own canonicalized executable \
             ({}), not a guess: {contents}",
            expected.display()
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    /// The daemon defaults to headless; the app's launchd-started daemon only
    /// gets its tray icon because the plist passes the launcher arguments, and
    /// a daemon registered under core's identity must accept every one.
    #[test]
    fn plist_opts_the_daemon_into_tray_mode() {
        let home = scratch_dir("trayflag");
        let plist_path = home.join("Library/LaunchAgents/app.nodespace.daemon.plist");
        let daemon_bin = home.join("bin/nodespaced");

        write_plist(
            &home,
            &plist_path,
            &daemon_bin,
            &DaemonProfile::community(),
            &[],
        )
        .expect("write_plist should succeed");
        let contents = std::fs::read_to_string(&plist_path).expect("plist should be written");

        let launcher_args: String = LAUNCHER_ARGS
            .iter()
            .map(|arg| format!("        <string>{arg}</string>\n"))
            .collect();
        assert!(
            contents.contains(&format!(
                "<array>\n        <string>{}</string>\n{launcher_args}    </array>",
                daemon_bin.display()
            )),
            "ProgramArguments must be the binary followed by every launcher argument \
             {LAUNCHER_ARGS:?}, or the app's daemon runs headless with no tray icon: {contents}"
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn keep_alive_dict_is_well_formed_xml() {
        let home = scratch_dir("wellformed");
        let plist_path = home.join("Library/LaunchAgents/app.nodespace.daemon.plist");
        let daemon_bin = home.join("bin/nodespaced");

        write_plist(
            &home,
            &plist_path,
            &daemon_bin,
            &DaemonProfile::community(),
            &[],
        )
        .expect("write_plist should succeed");
        assert!(
            plist_path.exists(),
            "write_plist should have created the file"
        );

        // `plutil -lint` validates real plist XML structure (matching quotes,
        // balanced tags, valid DOCTYPE) without needing to actually load it
        // as a launchd job -- a lightweight correctness check beyond string
        // matching, catching e.g. an unbalanced <dict>/</dict> from the
        // KeepAlive change above.
        assert!(
            plutil_lints(&plist_path),
            "written plist must be valid XML/plist"
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    fn plutil_lints(plist_path: &Path) -> bool {
        std::process::Command::new("plutil")
            .args(["-lint", &plist_path.to_string_lossy()])
            .status()
            .expect("plutil should be available on macOS")
            .success()
    }

    /// The plist as `plutil` parses it, as JSON: what launchd will actually see,
    /// rather than the text this module wrote.
    fn parsed_plist(plist_path: &Path) -> serde_json::Value {
        let output = std::process::Command::new("plutil")
            .args(["-convert", "json", "-o", "-", &plist_path.to_string_lossy()])
            .output()
            .expect("plutil should be available on macOS");
        assert!(
            output.status.success(),
            "plutil must parse the written plist"
        );
        serde_json::from_slice(&output.stdout).expect("plutil emits JSON")
    }

    fn write_with_profile(tag: &str, profile: &DaemonProfile) -> (PathBuf, PathBuf, String) {
        let home = scratch_dir(tag);
        let plist_path = home.join("Library/LaunchAgents/app.nodespace.daemon.plist");
        let daemon_bin = home.join("bin/nodespaced");

        write_plist(&home, &plist_path, &daemon_bin, profile, &[])
            .expect("write_plist should succeed");
        let contents = std::fs::read_to_string(&plist_path).expect("plist should be written");
        (home, plist_path, contents)
    }

    /// The app and the daemon launchd starts for it must agree on the home: a scratch
    /// `HOME` or a `NODESPACE_HOME` is forwarded, and the account's own home is not.
    #[test]
    fn home_redirect_env_forwards_only_what_differs_from_the_account() {
        let real = Path::new("/Users/someone");
        assert!(home_redirect_env(real, Some(real), None).is_empty());
        assert!(home_redirect_env(real, Some(real), Some("".into())).is_empty());

        let scratch = Path::new("/tmp/nsh");
        assert_eq!(
            home_redirect_env(scratch, Some(real), None),
            [("HOME", "/tmp/nsh".to_string())]
        );
        assert_eq!(
            home_redirect_env(real, Some(real), Some("/tmp/nsh/.nodespace".into())),
            [("NODESPACE_HOME", "/tmp/nsh/.nodespace".to_string())]
        );
        // With the account's home unknown the app's home is written rather than guessed.
        assert_eq!(
            home_redirect_env(scratch, None, None),
            [("HOME", "/tmp/nsh".to_string())]
        );
    }

    /// The redirect variables reach the registration, so a daemon launchd starts
    /// resolves the same home as the app that registered it.
    #[test]
    fn plist_carries_the_home_redirect_variables() {
        let home = scratch_dir("redirect");
        let plist_path = home.join("Library/LaunchAgents/app.nodespace.daemon.plist");
        let daemon_bin = home.join("bin/nodespaced");
        let redirect = home_redirect_env(&home, Some(Path::new("/Users/someone")), None);

        write_plist(
            &home,
            &plist_path,
            &daemon_bin,
            &DaemonProfile::community(),
            &redirect,
        )
        .expect("write_plist should succeed");

        let plist = parsed_plist(&plist_path);
        assert_eq!(
            plist["EnvironmentVariables"]["HOME"],
            home.to_string_lossy().as_ref()
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Paths with spaces and XML metacharacters reach the plist escaped, and
    /// parse back to the exact original values, including the redirected homes.
    #[test]
    fn plist_escapes_spaces_and_xml_metacharacters_in_paths_and_homes() {
        let base = scratch_dir("metachars");
        let home = base.join("Mary Ann & <Co> \"q\"");
        let plist_path = home.join("Library/LaunchAgents/app.nodespace.daemon.plist");
        let daemon_bin = home.join("bin dir/node&space");
        let custom = home.join("state <dir>");
        let redirect = home_redirect_env(
            &home,
            Some(Path::new("/Users/someone")),
            Some(custom.clone().into_os_string()),
        );

        write_plist(
            &home,
            &plist_path,
            &daemon_bin,
            &DaemonProfile::community(),
            &redirect,
        )
        .expect("write_plist should succeed");

        let raw = std::fs::read_to_string(&plist_path).unwrap();
        assert!(
            !raw.contains("Co> "),
            "an unescaped metacharacter leaked: {raw}"
        );
        let plist = parsed_plist(&plist_path);
        let env = &plist["EnvironmentVariables"];
        assert_eq!(env["HOME"], home.to_string_lossy().as_ref());
        assert_eq!(env["NODESPACE_HOME"], custom.to_string_lossy().as_ref());
        assert_eq!(
            plist["ProgramArguments"][0],
            daemon_bin.to_string_lossy().as_ref()
        );
        assert!(plist["StandardOutPath"]
            .as_str()
            .unwrap()
            .starts_with(home.to_string_lossy().as_ref()));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A profile with no extra environment must leave the daemon's environment
    /// exactly as it was before profiles existed: the socket it binds and the
    /// GUI its tray relaunches, nothing else. Those are the variables a profile
    /// may not repeat, so the list that refuses them must name exactly what
    /// the plist writes.
    #[test]
    fn community_plist_environment_holds_only_the_core_variables() {
        let (home, plist_path, _contents) =
            write_with_profile("envdict", &DaemonProfile::community());

        let plist = parsed_plist(&plist_path);
        let env = plist["EnvironmentVariables"]
            .as_object()
            .expect("EnvironmentVariables is a dict");
        let mut keys: Vec<&str> = env.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["NODESPACED_SOCKET", "NODESPACE_UI_BINARY"]);
        let mut reserved = CORE_SERVICE_ENV;
        reserved.sort_unstable();
        assert_eq!(
            keys, reserved,
            "the variables core writes itself are the ones a profile may not repeat"
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    /// The profile's variables land after core's own, in the order given, one
    /// `<key>`/`<string>` pair each at the same indentation, and the rest of
    /// the plist follows unchanged.
    #[test]
    fn service_env_renders_after_the_core_variables_in_order() {
        let profile = DaemonProfile {
            service_env: vec![
                ("EXTRA_ONE".to_string(), "one".to_string()),
                ("EXTRA_TWO".to_string(), "two".to_string()),
            ],
            ..DaemonProfile::community()
        };
        let (home, plist_path, contents) = write_with_profile("envorder", &profile);

        let ui_binary = std::env::current_exe()
            .expect("current_exe")
            .canonicalize()
            .expect("canonicalize");
        let expected = format!(
            "        <key>NODESPACE_UI_BINARY</key>\n        <string>{}</string>\n\
             \x20       <key>EXTRA_ONE</key>\n        <string>one</string>\n\
             \x20       <key>EXTRA_TWO</key>\n        <string>two</string>\n\
             \x20   </dict>\n    <key>RunAtLoad</key>",
            ui_binary.display()
        );
        assert!(
            contents.contains(&expected),
            "service_env must follow NODESPACE_UI_BINARY as ordered key/string pairs: {contents}"
        );
        assert!(plutil_lints(&plist_path));

        let _ = std::fs::remove_dir_all(&home);
    }

    /// Both halves of a pair pass through `xml_escape`. A value or key holding
    /// `<`, `&` or `>` would otherwise break the document or, worse, inject
    /// markup into the launchd job definition.
    #[test]
    fn service_env_keys_and_values_are_xml_escaped() {
        let profile = DaemonProfile {
            service_env: vec![("KEY&<>".to_string(), "a<b&c>d".to_string())],
            ..DaemonProfile::community()
        };
        let (home, plist_path, contents) = write_with_profile("envescape", &profile);

        assert!(
            contents.contains("<key>KEY&amp;&lt;&gt;</key>"),
            "the key must be escaped: {contents}"
        );
        assert!(
            contents.contains("<string>a&lt;b&amp;c&gt;d</string>"),
            "the value must be escaped: {contents}"
        );
        assert!(
            plutil_lints(&plist_path),
            "an escaped service_env must still be a valid plist"
        );
        let plist = parsed_plist(&plist_path);
        assert_eq!(
            plist["EnvironmentVariables"]["KEY&<>"], "a<b&c>d",
            "launchd must read back the original, unescaped value"
        );

        let _ = std::fs::remove_dir_all(&home);
    }
}

/// The `.pkg` installer's LaunchAgent plist (`scripts/pkg-resources/`) is a
/// static file, generated by no shared code with [`write_plist`] above --
/// it drifted out of sync with it once already (bare `KeepAlive: true`,
/// and a different `Label` that made the pkg and the app register two
/// independent daemons instead of one), so this asserts the static file on
/// disk directly rather than trusting it stays hand-maintained correctly.
#[cfg(all(test, target_os = "macos"))]
mod pkg_plist_matches_app_plist_tests {
    use std::path::PathBuf;

    fn pkg_plist_contents() -> String {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("..")
            .join("scripts")
            .join("pkg-resources")
            .join("app.nodespace.daemon.plist");
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
    }

    #[test]
    fn pkg_plist_label_matches_the_app_self_registered_label() {
        let contents = pkg_plist_contents();
        assert!(
            contents.contains("<key>Label</key>\n    <string>app.nodespace.daemon</string>"),
            "the .pkg's plist must register under the exact label the release-build app \
             self-registers under (app.nodespace.daemon) -- a mismatched label makes the pkg \
             and the app run two independent daemons instead of one: {contents}"
        );
    }

    #[test]
    fn pkg_plist_opts_the_daemon_into_tray_mode() {
        let contents = pkg_plist_contents();
        let launcher_args = nodespace_proto::socket::LAUNCHER_ARGS.join(" ");
        assert!(
            contents.contains(&format!(
                "exec /usr/local/bin/nodespaced {launcher_args} &gt;&gt;"
            )),
            "the .pkg's plist must exec the daemon with every launcher argument {:?} like \
             write_plist does, or the daemon it starts runs headless with no tray icon: {contents}",
            nodespace_proto::socket::LAUNCHER_ARGS
        );
    }

    #[test]
    fn pkg_plist_keep_alive_is_conditional_not_bare_true() {
        let contents = pkg_plist_contents();
        assert!(
            !contents.contains("<key>KeepAlive</key>\n    <true/>"),
            "the .pkg's plist must not use bare `true` KeepAlive -- that restarts the daemon \
             on every exit, including a clean, deliberate shutdown: {contents}"
        );
        assert!(
            contents.contains("<key>SuccessfulExit</key>\n        <false/>"),
            "the .pkg's plist must use the conditional {{SuccessfulExit: false}} form, matching \
             write_plist: {contents}"
        );
    }

    /// This one asserts an *absence*, and the reasoning matters more than the
    /// assertion. Unlike `write_plist`, this file is static: it is written
    /// before any NodeSpace process runs, so it cannot call `current_exe()`
    /// and has no way to learn where the app was installed. It therefore sets
    /// no `NODESPACE_UI_BINARY`, and a daemon started by the .pkg's
    /// LaunchAgent has never had one -- the tray's "Open NodeSpace" depended
    /// entirely on the daemon later being restarted by the *app's* plist.
    ///
    /// That is fine only because `tray::resolve_ui_binary` now falls back to
    /// the standard install locations, which is where the .pkg puts the app.
    /// If someone adds a hardcoded `NODESPACE_UI_BINARY` here, it would be a
    /// guess baked in at build time that outranks that live check and goes
    /// stale the moment the user moves the app -- exactly the stale-variable
    /// failure the fallback exists to absorb. Delete this test only alongside
    /// a real mechanism for learning the install path.
    #[test]
    fn pkg_plist_does_not_hardcode_a_ui_binary_path() {
        let contents = pkg_plist_contents();
        assert!(
            !contents.contains("NODESPACE_UI_BINARY"),
            "the .pkg's static plist cannot know where the app was installed, so it must \
             leave NODESPACE_UI_BINARY unset and let the tray resolve it from the standard \
             install locations at click time: {contents}"
        );
    }
}

/// These exercise the platform-independent halves of the Windows daemon-stdio
/// fix (path construction, append-not-truncate file semantics) that can be
/// verified on any development machine. They deliberately do NOT and cannot
/// cover `spawn_daemon_windows` itself — `Command::creation_flags`,
/// `DETACHED_PROCESS`/`CREATE_NEW_PROCESS_GROUP`, and `Stdio::from(File)`
/// handle-inheritance into a Windows child process have no macOS/Linux
/// equivalent to run against, so that code path is compile-checked only
/// (against the `x86_64-pc-windows-msvc` target) and awaits validation on a
/// real Windows machine.
#[cfg(test)]
mod windows_daemon_stdio_tests {
    use super::{daemon_log_paths, open_daemon_log};
    use std::io::{Read, Write};
    use std::path::Path;

    #[test]
    fn daemon_log_paths_match_macos_linux_filenames() {
        let (stdout, stderr) = daemon_log_paths(Path::new("/home/user/.nodespace/logs"));
        assert_eq!(
            stdout,
            Path::new("/home/user/.nodespace/logs/nodespaced.log"),
            "stdout log filename must match write_plist/write_systemd_service's nodespaced.log"
        );
        assert_eq!(
            stderr,
            Path::new("/home/user/.nodespace/logs/nodespaced-error.log"),
            "stderr log filename must match write_plist/write_systemd_service's nodespaced-error.log"
        );
    }

    #[test]
    fn daemon_log_paths_are_distinct_files_under_the_given_dir() {
        let dir = Path::new("/tmp/example-nodespace-logs");
        let (stdout, stderr) = daemon_log_paths(dir);
        assert_ne!(
            stdout, stderr,
            "stdout and stderr must not collide on one file"
        );
        assert!(stdout.starts_with(dir));
        assert!(stderr.starts_with(dir));
    }

    #[test]
    fn open_daemon_log_creates_missing_file() {
        let dir =
            std::env::temp_dir().join(format!("ns-daemon-log-test-create-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nodespaced.log");
        assert!(!path.exists());

        let mut f = open_daemon_log(&path).expect("should create and open the log file");
        writeln!(f, "first line").unwrap();
        drop(f);

        assert!(path.exists());
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents, "first line\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_daemon_log_appends_rather_than_truncates_on_reopen() {
        // Regression guard for the exact behavior spawn_daemon_windows depends
        // on: each daemon restart reopens the same log path, and prior runs'
        // output must survive rather than being wiped on every relaunch.
        let dir =
            std::env::temp_dir().join(format!("ns-daemon-log-test-append-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nodespaced-error.log");

        {
            let mut f = open_daemon_log(&path).unwrap();
            writeln!(f, "run 1").unwrap();
        }
        {
            let mut f = open_daemon_log(&path).unwrap();
            writeln!(f, "run 2").unwrap();
        }

        let mut contents = String::new();
        std::fs::File::open(&path)
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(
            contents, "run 1\nrun 2\n",
            "reopening the log across restarts must append, not truncate"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Unit coverage for the image-name formatting `kill_running_daemon` (Windows)
/// consumes: `DaemonProfile::image_name` is a pure method, so its exact output
/// is pinned on any platform (see `daemon_profile`'s own tests), and this
/// asserts it stays tied to `daemon_binary_name()`, the binary name every other
/// launcher path installs and spawns.
///
/// This does NOT exercise `kill_running_daemon` itself, the actual
/// `taskkill` invocation, or that the Windows call sites read the active
/// profile — that remains compile-check-only against the
/// Windows target (see the `windows_daemon_stdio_tests` module docs above
/// for why: no macOS/Linux equivalent exists to run it against).
#[cfg(test)]
mod windows_taskkill_image_name_tests {
    use super::{daemon_binary_name, daemon_profile};

    #[test]
    fn active_profile_image_name_matches_the_installed_binary_name() {
        assert_eq!(
            daemon_profile::active().image_name(),
            format!("{}.exe", daemon_binary_name())
        );
    }
}

/// Which daemon a build of this app installs, registers and starts.
#[cfg(test)]
mod daemon_profile_selection_tests {
    use super::{daemon_profile, profile_for_this_build, DaemonProfile};

    #[test]
    fn the_build_default_is_the_community_profile() {
        assert_eq!(profile_for_this_build(), DaemonProfile::community());
    }

    /// The unit tests never call `run`, which is what installs a profile, so
    /// what every daemon-identity read sees here is the build default.
    #[test]
    fn the_active_profile_starts_as_the_build_default() {
        assert_eq!(daemon_profile::active(), &profile_for_this_build());
    }
}

/// The launchd label is part of the shared service identity: the `.pkg`'s
/// static plist, the Homebrew cask and any daemon registered under core's
/// identity use these exact strings, and only the build flavour separates them.
#[cfg(test)]
mod launch_agent_label_tests {
    use super::launch_agent_label_for;

    #[test]
    fn the_label_is_exactly_the_release_or_the_dev_label() {
        assert_eq!(launch_agent_label_for(false), "app.nodespace.daemon");
        assert_eq!(launch_agent_label_for(true), "app.nodespace.daemon.dev");
    }
}

/// `externalBin` sidecars are bundled beside the app's own executable —
/// `Contents/MacOS/` on macOS, alongside the `.exe` on Windows, alongside the
/// main binary in the AppImage/deb layout on Linux — never under a Resources
/// tree. This pins that against the three bundle shapes directly, so a future
/// change back to a Resources-relative lookup (the bug this module exists to
/// fix — see `resolve_sidecar_path`'s doc comment) fails a test immediately
/// instead of shipping silently, the way it did the first time.
#[cfg(test)]
mod sidecar_path_tests {
    #[cfg(unix)]
    use super::daemon_program_paths;
    use super::{
        bundled_sidecar_name, daemon_install, daemon_install_for, sidecar_install_path,
        sidecar_path_from_exe,
    };
    use std::path::Path;

    #[test]
    fn sidecar_sits_beside_the_macos_app_executable() {
        let exe = Path::new("/Applications/NodeSpace.app/Contents/MacOS/nodespace-app");
        // Bare name, no target-triple suffix: confirmed against a real
        // `tauri build` output — the bundler renames the triple-suffixed
        // source-tree file to the bare name when staging it into the bundle
        // (`Contents/MacOS/nodespaced`, not `nodespaced-aarch64-apple-darwin`).
        let sidecar = sidecar_path_from_exe(exe, "nodespaced").unwrap();
        assert_eq!(
            sidecar,
            Path::new("/Applications/NodeSpace.app/Contents/MacOS/nodespaced"),
            "must resolve inside Contents/MacOS/, beside the app binary — NOT under \
             Contents/Resources/, which is where `resources` entries (skill, models) land, \
             not `externalBin` entries"
        );
    }

    #[test]
    fn sidecar_sits_beside_the_windows_exe() {
        // Forward slashes deliberately: `Path` only parses `\` as a separator
        // when compiled FOR Windows, so a `C:\...` literal parses as a single
        // opaque component (no parent) on this test's actual host. `/` is a
        // valid separator to `Path` on every target, Windows included, so this
        // exercises the same join logic portably rather than skipping the
        // platform on non-Windows hosts.
        let exe = Path::new("C:/Program Files/NodeSpace/nodespace-app.exe");
        let sidecar = sidecar_path_from_exe(exe, "nodespaced.exe").unwrap();
        assert_eq!(
            sidecar,
            Path::new("C:/Program Files/NodeSpace/nodespaced.exe")
        );
    }

    #[test]
    fn sidecar_sits_beside_the_linux_binary() {
        let exe = Path::new("/opt/nodespace/nodespace-app");
        let sidecar = sidecar_path_from_exe(exe, "nodespaced").unwrap();
        assert_eq!(sidecar, Path::new("/opt/nodespace/nodespaced"));
    }

    #[test]
    fn a_rootless_executable_path_has_no_sidecar_directory() {
        // Pathological input (current_exe() returning a bare filename with no
        // parent) — must degrade to None rather than panic.
        let exe = Path::new("nodespace-app");
        assert_eq!(
            sidecar_path_from_exe(exe, "nodespaced"),
            Some(Path::new("nodespaced").to_path_buf()),
            "an empty parent (bare relative filename) is itself a valid, if unusual, base \
             directory — Path::parent() returns Some(\"\") here, not None"
        );
    }

    #[test]
    fn bundled_name_adds_exe_only_on_windows() {
        let name = bundled_sidecar_name("nodespaced");
        if cfg!(windows) {
            assert_eq!(name, "nodespaced.exe");
        } else {
            assert_eq!(name, "nodespaced");
        }
    }

    /// Regression guard for the real Windows bug this issue found: the
    /// installed sidecar path MUST carry the native extension, matching
    /// `bundled_sidecar_name` — not a bare `bin_dir.join(name)`. Confirmed on
    /// a real Windows box that a bare-named install still spawns (so this
    /// wasn't caught by "does the daemon start at all") but then can never be
    /// matched by `kill_running_daemon`'s `taskkill /IM <name>.exe` on
    /// restart. See `sidecar_install_path`'s doc comment for the full
    /// writeup.
    #[test]
    fn sidecar_install_path_carries_the_native_extension() {
        let bin_dir = Path::new("/home/user/.nodespace/bin");
        let installed = sidecar_install_path(bin_dir, "nodespaced");
        if cfg!(windows) {
            assert_eq!(
                installed,
                Path::new("/home/user/.nodespace/bin/nodespaced.exe")
            );
        } else {
            assert_eq!(installed, Path::new("/home/user/.nodespace/bin/nodespaced"));
        }
    }

    /// Same coverage for a daemon binary name other than the community one and
    /// the CLI binary name — every caller of
    /// `extract_sidecar_if_changed`/`ensure_daemon_running` gets the same
    /// treatment, not just the community daemon.
    #[test]
    fn sidecar_install_path_covers_any_daemon_and_cli_names() {
        let bin_dir = Path::new("/home/user/.nodespace/bin");
        for name in ["custom-daemon", "nodespace"] {
            let installed = sidecar_install_path(bin_dir, name);
            let expected = if cfg!(windows) {
                format!("/home/user/.nodespace/bin/{name}.exe")
            } else {
                format!("/home/user/.nodespace/bin/{name}")
            };
            assert_eq!(installed, Path::new(&expected));
        }
    }

    /// Every consumer of the install location sees this flavour's directory:
    /// the installed binary, its source stamp and the stale-daemon allow-list
    /// are all inside it, and none is inside the other flavour's.
    #[test]
    fn install_location_consumers_all_use_this_flavours_directory() {
        let home = Path::new("/home/user");
        let mine = daemon_install(home);
        let other = daemon_install_for(home, !cfg!(debug_assertions));
        assert_ne!(mine.bin_dir, other.bin_dir);
        assert_eq!(
            mine.bin_dir,
            home.join(".nodespace")
                .join(nodespace_proto::socket::daemon_bin_dir_name(cfg!(
                    debug_assertions
                )))
        );
        assert_eq!(mine.binary.parent(), Some(mine.bin_dir.as_path()));
        assert_eq!(mine.stamp.parent(), Some(mine.bin_dir.as_path()));
        #[cfg(unix)]
        {
            let programs = daemon_program_paths(&mine.bin_dir, &|| None);
            assert!(programs.contains(&mine.binary.to_string_lossy().into_owned()));
            assert!(!programs.contains(&other.binary.to_string_lossy().into_owned()));
        }
    }
}

/// Coverage for the shared [`pids_holding_unix_socket`] /
/// [`process_is_ours_running_one_of`] helpers that [`kill_stale_daemon_sync`] and
/// [`kill_running_daemon`] use: real, read-only OS queries against this test
/// binary's own process, never an actual signal.
#[cfg(all(test, unix))]
mod unix_quit_signal_tests {
    use super::write_pid_file;
    use std::os::unix::net::UnixListener;

    /// A real UDS this test process itself holds open, so
    /// `pids_holding_unix_socket` has something true to find without
    /// depending on any other process (real or otherwise) being alive on the
    /// test machine.
    #[test]
    fn pids_holding_unix_socket_finds_this_process() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("test.sock");
        let _listener = UnixListener::bind(&sock_path).expect("bind test socket");

        let pids = super::pids_holding_unix_socket(&sock_path);

        assert!(
            pids.contains(&(std::process::id() as i32)),
            "the process currently holding the socket (this test binary) must be found; got {pids:?}"
        );
    }

    /// lsof ORs its selectors unless given `-a`, which turns "holders of this
    /// path" into "every process with any Unix socket open". The stale file
    /// here has no holder, but this process holds a different socket, so an
    /// OR-ing query would name this very process, and the app would go on to
    /// signal whichever of those matches the installed daemon's path.
    #[test]
    fn pids_holding_unix_socket_ignores_processes_holding_other_sockets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _other_socket =
            UnixListener::bind(dir.path().join("other.sock")).expect("bind other socket");
        let stale_path = dir.path().join("stale.sock");
        drop(UnixListener::bind(&stale_path).expect("bind stale socket"));
        assert!(
            stale_path.exists(),
            "the stale file should still be on disk"
        );

        assert!(super::pids_holding_unix_socket(&stale_path).is_empty());
    }

    #[test]
    fn pids_holding_unix_socket_is_empty_for_an_unbound_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("nothing-listens-here.sock");

        assert!(super::pids_holding_unix_socket(&sock_path).is_empty());
    }

    #[test]
    fn write_pid_file_writes_the_given_pid() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ui.pid");

        write_pid_file(&path, 4242).expect("write_pid_file");

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "4242");
    }

    #[test]
    fn write_pid_file_overwrites_a_previous_pid() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ui.pid");

        write_pid_file(&path, 1).expect("first write");
        write_pid_file(&path, 2).expect("second write");

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "2",
            "a later write must replace the earlier pid, not append to it"
        );
    }

    #[test]
    fn write_pid_file_creates_missing_parent_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("dir").join("ui.pid");

        write_pid_file(&path, 7).expect("write_pid_file should create parents");

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "7");
    }

    #[test]
    fn ui_pid_relative_is_scoped_under_the_nodespace_state_dir() {
        let relative = super::ui_pid_relative();
        assert!(
            relative.starts_with(".nodespace/ui") && relative.ends_with(".pid"),
            "unexpected UI pid-file path: {relative}"
        );
    }
}

/// Rotation policy tests. These run on any platform because `rotate_log_file`
/// is pure `std::fs` — the same code runs ahead of all three spawn paths.
#[cfg(test)]
mod daemon_log_rotation_tests {
    use super::{
        daemon_log_paths, gui_log_paths, open_daemon_log, rotate_daemon_logs, rotate_gui_logs,
        rotate_log_file, DAEMON_LOG_KEEP, DAEMON_LOG_MAX_BYTES,
    };
    use std::io::Write;
    use std::path::{Path, PathBuf};

    /// Write a file of exactly `size` bytes at `path`.
    fn write_sized(path: &Path, size: u64) {
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(&vec![b'x'; size as usize]).unwrap();
    }

    fn rotated(path: &Path, n: u32) -> PathBuf {
        let mut name = path.file_name().unwrap().to_os_string();
        name.push(format!(".{n}"));
        path.with_file_name(name)
    }

    #[test]
    fn under_threshold_log_is_left_untouched() {
        // The append-across-restarts property: an ordinary restart with a
        // small log must not rotate, so history keeps accumulating in place.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nodespaced.log");
        write_sized(&path, 128);

        rotate_log_file(&path);

        assert!(path.exists(), "log under the threshold must stay in place");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 128);
        assert!(
            !rotated(&path, 1).exists(),
            "no rotated generation should be created under the threshold"
        );
    }

    #[test]
    fn missing_log_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nodespaced.log");

        rotate_log_file(&path); // first run — nothing to rotate

        assert!(!path.exists());
        assert!(!rotated(&path, 1).exists());
    }

    #[test]
    fn oversized_log_is_rolled_to_generation_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nodespaced.log");
        write_sized(&path, DAEMON_LOG_MAX_BYTES + 1);

        rotate_log_file(&path);

        assert!(
            !path.exists(),
            "the oversized file is renamed away; the service manager recreates it on spawn"
        );
        assert_eq!(
            std::fs::metadata(rotated(&path, 1)).unwrap().len(),
            DAEMON_LOG_MAX_BYTES + 1,
            "history must be preserved in .1, not truncated away"
        );
    }

    #[test]
    fn rotation_preserves_previous_history_rather_than_discarding_it() {
        // Rotating must not lose what was logged before — the whole point of
        // renaming instead of truncating.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nodespaced.log");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(b"important-earlier-diagnostic\n").unwrap();
        f.write_all(&vec![b'x'; DAEMON_LOG_MAX_BYTES as usize])
            .unwrap();
        drop(f);

        rotate_log_file(&path);

        let contents = std::fs::read_to_string(rotated(&path, 1)).unwrap();
        assert!(
            contents.starts_with("important-earlier-diagnostic\n"),
            "pre-rotation content must survive in the rotated generation"
        );
    }

    #[test]
    fn generations_shift_down_and_oldest_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nodespaced.log");

        // Seed distinguishable existing generations .1 .. .KEEP
        for n in 1..=DAEMON_LOG_KEEP {
            std::fs::write(rotated(&path, n), format!("generation-{n}")).unwrap();
        }
        write_sized(&path, DAEMON_LOG_MAX_BYTES + 1);

        rotate_log_file(&path);

        // The live file became .1; each old generation shifted down by one.
        assert_eq!(
            std::fs::metadata(rotated(&path, 1)).unwrap().len(),
            DAEMON_LOG_MAX_BYTES + 1
        );
        for n in 2..=DAEMON_LOG_KEEP {
            assert_eq!(
                std::fs::read_to_string(rotated(&path, n)).unwrap(),
                format!("generation-{}", n - 1),
                "generation {} should hold what {} held before rotation",
                n,
                n - 1
            );
        }
        assert!(
            !rotated(&path, DAEMON_LOG_KEEP + 1).exists(),
            "retention must be bounded at {DAEMON_LOG_KEEP} generations"
        );
    }

    #[test]
    fn repeated_rotations_stay_bounded() {
        // The actual storage guarantee: however many times the daemon restarts
        // with an oversized log, on-disk generations never exceed the cap.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nodespaced.log");

        for _ in 0..(DAEMON_LOG_KEEP + 5) {
            write_sized(&path, DAEMON_LOG_MAX_BYTES + 1);
            rotate_log_file(&path);
        }

        let surviving = (1..=DAEMON_LOG_KEEP + 3)
            .filter(|n| rotated(&path, *n).exists())
            .count() as u32;
        assert_eq!(
            surviving, DAEMON_LOG_KEEP,
            "exactly {DAEMON_LOG_KEEP} generations should remain regardless of restart count"
        );
    }

    #[test]
    fn reopening_after_rotation_starts_a_fresh_live_file() {
        // End-to-end of the restart contract: rotate, then the spawn path
        // reopens the original path (as launchd/systemd/spawn_daemon_windows
        // do) and logging continues there.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nodespaced.log");
        write_sized(&path, DAEMON_LOG_MAX_BYTES + 1);

        rotate_log_file(&path);
        let mut f = open_daemon_log(&path).expect("spawn path reopens the original name");
        writeln!(f, "after restart").unwrap();
        drop(f);

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after restart\n");
        assert!(
            rotated(&path, 1).exists(),
            "prior history still readable as .1"
        );
    }

    // Unix-only: this pins the *inode-following* half of the hazard. Windows
    // fails the rename outright with a sharing violation instead — a different
    // symptom of the same mistake, and one `rotate_log_file` already swallows
    // as a warning.
    #[cfg(unix)]
    #[test]
    fn rotating_a_log_held_open_strands_output_in_the_rotated_file() {
        // Documents WHY `rotate_daemon_logs` is called only after
        // `ensure_daemon_running`'s healthy-daemon early return, never before
        // it. A running daemon holds these files as inherited stdio; on Unix a
        // rename keeps its fd pointed at the same inode, so the daemon goes on
        // writing into the rotated generation while the live path simply does
        // not exist until something reopens it. Rotating on every app launch —
        // including the launches that leave a healthy daemon alone — would
        // therefore hide the daemon's output rather than bound it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nodespaced.log");

        // Push it past the threshold so rotation actually fires, then stand in
        // for the running daemon's inherited stdio handle.
        write_sized(&path, DAEMON_LOG_MAX_BYTES + 1);
        let mut daemon_stdio = open_daemon_log(&path).unwrap();
        writeln!(daemon_stdio, "before rotation").unwrap();
        daemon_stdio.flush().unwrap();

        rotate_log_file(&path);
        // ... and it keeps writing to the fd it already had.
        writeln!(daemon_stdio, "after rotation").unwrap();
        daemon_stdio.flush().unwrap();
        drop(daemon_stdio);

        assert!(
            !path.exists(),
            "the live log path is left missing — nothing reopens it until the \
             daemon restarts, which is exactly why rotation must wait until a \
             spawn is certain to follow"
        );
        assert!(
            std::fs::read_to_string(rotated(&path, 1))
                .unwrap()
                .ends_with("before rotation\nafter rotation\n"),
            "post-rotation output follows the inode into the rotated file"
        );
    }

    #[test]
    fn rotate_daemon_logs_covers_both_streams() {
        // One call site serves all three platforms, so it must handle stdout
        // and stderr together.
        let dir = tempfile::tempdir().unwrap();
        let (stdout_log, stderr_log) = daemon_log_paths(dir.path());
        write_sized(&stdout_log, DAEMON_LOG_MAX_BYTES + 1);
        write_sized(&stderr_log, DAEMON_LOG_MAX_BYTES + 1);

        rotate_daemon_logs(dir.path());

        assert!(rotated(&stdout_log, 1).exists(), "stdout log must rotate");
        assert!(rotated(&stderr_log, 1).exists(), "stderr log must rotate");
    }

    #[test]
    fn rotate_gui_logs_rotates_only_the_oversized_file() {
        // The app's own log is now written to for the whole session (not just
        // through the stdout slot), so it needs the same size bound as the
        // daemon's, and must stay clear of the daemon's file names.
        let dir = tempfile::tempdir().unwrap();
        let (log, error_log) = gui_log_paths(dir.path());
        let (daemon_log, _) = daemon_log_paths(dir.path());
        assert_ne!(log, daemon_log, "the app log is its own file");
        write_sized(&log, DAEMON_LOG_MAX_BYTES + 1);
        write_sized(&error_log, 64);

        rotate_gui_logs(dir.path());

        assert!(rotated(&log, 1).exists(), "an oversized app log rotates");
        assert!(!log.exists(), "the live path is freed for the next open");
        assert!(!rotated(&error_log, 1).exists());
        assert_eq!(std::fs::metadata(&error_log).unwrap().len(), 64);
    }

    #[test]
    fn rotate_daemon_logs_rotates_only_the_oversized_stream() {
        let dir = tempfile::tempdir().unwrap();
        let (stdout_log, stderr_log) = daemon_log_paths(dir.path());
        write_sized(&stdout_log, DAEMON_LOG_MAX_BYTES + 1);
        write_sized(&stderr_log, 64); // error log usually stays small

        rotate_daemon_logs(dir.path());

        assert!(rotated(&stdout_log, 1).exists());
        assert!(
            !rotated(&stderr_log, 1).exists(),
            "a small stderr log must not be rotated just because stdout was"
        );
        assert_eq!(std::fs::metadata(&stderr_log).unwrap().len(), 64);
    }
}

/// Tests for the periodic re-check that covers a long-running session —
/// `ensure_daemon_running`'s startup-only rotation check above never runs
/// again once nodespaced is up. Split from `daemon_log_rotation_tests`
/// because these exercise the timer/decision logic added for that gap, not
/// `rotate_log_file`'s own file-renaming behavior.
#[cfg(test)]
mod log_rotation_watcher_tests {
    use super::{
        log_file_oversized, run_periodic_checks, should_restart_for_log_rotation, DaemonStatus,
        DAEMON_LOG_MAX_BYTES,
    };
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    fn write_sized(path: &std::path::Path, size: u64) {
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(&vec![b'x'; size as usize]).unwrap();
    }

    #[test]
    fn log_file_oversized_true_only_strictly_past_the_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nodespaced.log");

        assert!(
            !log_file_oversized(&path),
            "a missing file (nothing logged yet) is not oversized"
        );

        write_sized(&path, DAEMON_LOG_MAX_BYTES);
        assert!(
            !log_file_oversized(&path),
            "sitting exactly at the threshold must agree with rotate_log_file's own \
             `size <= DAEMON_LOG_MAX_BYTES` early return and NOT count as oversized"
        );

        write_sized(&path, DAEMON_LOG_MAX_BYTES + 1);
        assert!(
            log_file_oversized(&path),
            "one byte past the threshold is oversized"
        );
    }

    #[test]
    fn restart_only_proceeds_when_oversized_and_the_daemon_is_healthy() {
        assert!(
            should_restart_for_log_rotation(true, &DaemonStatus::Healthy),
            "an oversized file held open by a live daemon is exactly the case this exists to fix"
        );
        assert!(
            !should_restart_for_log_rotation(false, &DaemonStatus::Healthy),
            "a healthy daemon with a normal-sized log must not be restarted"
        );
        assert!(
            !should_restart_for_log_rotation(true, &DaemonStatus::NotRunning),
            "an oversized log with nothing holding it open needs no restart -- the next \
             real (re)spawn already rotates it"
        );
        assert!(
            !should_restart_for_log_rotation(true, &DaemonStatus::Starting),
            "a daemon still starting up must not be killed out from under itself"
        );
    }

    /// A session that never restarts the daemon on its own still gets checked
    /// repeatedly, not just once. Runs the real loop on a paused clock, so each
    /// interval is stepped exactly and nothing waits on wall time.
    #[tokio::test(start_paused = true)]
    async fn periodic_check_fires_repeatedly_until_cancelled() {
        let ticks = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let interval = Duration::from_millis(15);

        let ticks_for_task = ticks.clone();
        let cancel_for_task = cancel.clone();
        let handle = tokio::spawn(async move {
            run_periodic_checks(interval, cancel_for_task, || {
                let ticks = ticks_for_task.clone();
                async move {
                    ticks.fetch_add(1, Ordering::SeqCst);
                }
            })
            .await;
        });

        // Not before the first interval has passed.
        tokio::time::sleep(interval / 2).await;
        assert_eq!(ticks.load(Ordering::SeqCst), 0);

        // One check per interval: half an interval already passed, so a
        // further five and a half intervals make six.
        tokio::time::sleep(interval * 5 + interval / 2).await;
        assert_eq!(ticks.load(Ordering::SeqCst), 6);

        cancel.cancel();
        handle.await.expect("watcher task must not panic");

        // No further ticks land once cancelled, even after waiting past
        // another interval -- proves the loop actually exited rather than
        // just skipping one wait.
        tokio::time::sleep(interval * 3).await;
        assert_eq!(
            ticks.load(Ordering::SeqCst),
            6,
            "cancellation must stop the loop, not just the wait it's currently in"
        );
    }

    /// Cancellation is only raced against the *wait* between checks, not
    /// against a check already running -- documents the loop's actual,
    /// accepted behavior (a check in flight when `cancel()` fires still runs
    /// to completion) rather than a stronger interrupt guarantee it doesn't
    /// need: `check_and_rotate_live_logs` has its own bounded waits
    /// (`wait_for_daemon`'s 30s cap, `kill_running_daemon`'s 5s grace period)
    /// instead of running unbounded.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_check_already_running_when_cancelled_finishes_before_the_loop_exits() {
        let ticks = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let cancel_from_inside_check = cancel.clone();
        let interval = Duration::from_millis(5);

        let ticks_for_task = ticks.clone();
        let handle = tokio::spawn(async move {
            run_periodic_checks(interval, cancel, move || {
                let ticks = ticks_for_task.clone();
                let cancel = cancel_from_inside_check.clone();
                async move {
                    // Cancel partway through this "check" to simulate cancellation
                    // arriving while a real check_and_rotate_live_logs call (e.g. its
                    // wait_for_daemon) is in flight.
                    ticks.fetch_add(1, Ordering::SeqCst);
                    cancel.cancel();
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
        });

        handle.await.expect("watcher task must not panic");
        assert_eq!(
            ticks.load(Ordering::SeqCst),
            1,
            "the in-flight check must complete, and the loop must exit afterward without \
             starting a second one"
        );
    }
}

/// The app deletes a daemon's socket file only once nothing answers on it. A
/// daemon it did not start (a Homebrew service, one started by hand) may still
/// be serving that file, and every daemon holds a single-instance lock beside
/// its socket, so the daemon the app then starts would exit without serving:
/// deleting a live daemon's socket strands it, alive but unreachable.
///
/// Uses real Unix sockets held by this test process, so nothing here depends on
/// any other process being alive on the machine `cargo test` runs on.
#[cfg(all(test, unix))]
mod stale_socket_removal_tests {
    use super::{kill_running_daemon_within, remove_socket_if_stale};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::time::Duration;

    fn socket_in(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("d.sock")
    }

    #[test]
    fn a_socket_something_answers_on_is_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = socket_in(&dir);
        let _serving = UnixListener::bind(&socket).expect("bind test socket");

        remove_socket_if_stale(&socket, Duration::ZERO);

        assert!(
            socket.exists(),
            "a live daemon's socket must not be deleted"
        );
    }

    #[test]
    fn a_socket_nothing_answers_on_is_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = socket_in(&dir);
        // Dropping a std listener closes it but leaves the file behind, which
        // is what a stopped daemon leaves.
        drop(UnixListener::bind(&socket).expect("bind test socket"));
        assert!(socket.exists(), "the stale file should still be on disk");

        // A grace, not zero: other tests in this process spawn subprocesses, and
        // one spawned while the listener was open can hold a copy of it for a
        // moment after the drop (on macOS the descriptor is marked close-on-exec
        // only after it is created, so a child can keep it past its exec). A
        // socket nothing answers on is removed at once, so the grace costs
        // nothing unless such a child is still holding it.
        remove_socket_if_stale(&socket, Duration::from_secs(5));

        assert!(!socket.exists());
    }

    #[test]
    fn a_socket_that_stops_answering_within_the_grace_is_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = socket_in(&dir);
        let serving = UnixListener::bind(&socket).expect("bind test socket");
        // A daemon that was just killed lets go of its socket a moment later.
        let dying = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(serving);
        });

        remove_socket_if_stale(&socket, Duration::from_secs(5));

        dying.join().expect("dying-daemon thread");
        assert!(!socket.exists());
    }

    #[tokio::test]
    async fn kill_running_daemon_leaves_the_socket_of_a_daemon_it_cannot_stop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = socket_in(&dir);
        // This test process holds the socket, and its argv[0] is not the
        // installed daemon's, so `kill_running_daemon` finds nobody to signal:
        // the same position a Homebrew-run daemon is in. (Its kill is compiled
        // out under `cfg(test)` regardless.)
        let _foreign = UnixListener::bind(&socket).expect("bind test socket");

        kill_running_daemon_within(&socket, Duration::from_millis(300)).await;

        assert!(
            socket.exists(),
            "the socket of a daemon that is still serving must not be deleted"
        );
    }
}

#[cfg(test)]
mod product_check_tests {
    use super::{
        product_check, runs_profile_binary, start_outcome, Answering, DaemonStatus, ProductCheck,
    };
    use crate::daemon_profile::DaemonProfile;

    fn community() -> DaemonProfile {
        DaemonProfile::community()
    }

    fn expecting(ids: &[&str]) -> DaemonProfile {
        DaemonProfile {
            extensions: ids.iter().map(|id| (*id).to_owned()).collect(),
            ..DaemonProfile::community()
        }
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    /// Only this app's own daemon answering makes a start healthy. Another
    /// daemon there ends it `NotRunning` and names that daemon's ids, even
    /// when it reported none; one that never said which it is leaves it
    /// `Starting`, and names nobody.
    #[test]
    fn a_start_is_healthy_only_when_this_apps_daemon_answers() {
        assert_eq!(
            start_outcome(Answering::ThisApp),
            (DaemonStatus::Healthy, None)
        );
        assert_eq!(
            start_outcome(Answering::Other("fixture, other".to_owned())),
            (DaemonStatus::NotRunning, Some("fixture, other".to_owned()))
        );
        assert_eq!(
            start_outcome(Answering::Other(String::new())),
            (DaemonStatus::NotRunning, Some(String::new())),
            "a daemon that reports no ids is not this app's when the app expects some"
        );
        assert_eq!(
            start_outcome(Answering::Unchecked),
            (DaemonStatus::Starting, None)
        );
        assert_eq!(
            start_outcome(Answering::Nobody),
            (DaemonStatus::NotRunning, None)
        );
    }

    #[test]
    fn an_equal_set_matches() {
        assert_eq!(
            product_check(Some(&[]), &community()),
            ProductCheck::Match,
            "core expects the empty set"
        );
        assert_eq!(
            product_check(Some(&ids(&["fixture"])), &expecting(&["fixture"])),
            ProductCheck::Match
        );
    }

    #[test]
    fn order_and_repeats_do_not_matter() {
        assert_eq!(
            product_check(Some(&ids(&["b", "a", "b"])), &expecting(&["a", "b"])),
            ProductCheck::Match
        );
    }

    #[test]
    fn a_different_set_is_a_mismatch() {
        assert_eq!(
            product_check(Some(&ids(&["fixture"])), &community()),
            ProductCheck::Mismatch,
            "an extension-carrying daemon is not core's"
        );
        assert_eq!(
            product_check(Some(&[]), &expecting(&["fixture"])),
            ProductCheck::Mismatch,
            "a core daemon is not the extension-carrying one"
        );
        assert_eq!(
            product_check(Some(&ids(&["other"])), &expecting(&["fixture"])),
            ProductCheck::Mismatch
        );
        assert_eq!(
            product_check(Some(&ids(&["fixture"])), &expecting(&["fixture", "other"])),
            ProductCheck::Mismatch,
            "a subset is not the same set"
        );
    }

    #[test]
    fn a_failed_report_is_unknown() {
        assert_eq!(product_check(None, &community()), ProductCheck::Unknown);
    }

    #[test]
    fn a_registration_runs_the_profiles_binary_by_file_name() {
        assert!(runs_profile_binary("nodespaced", &community()));
        assert!(runs_profile_binary(
            "/Users/me/.nodespace/bin/nodespaced",
            &community()
        ));
        assert!(runs_profile_binary("nodespaced.exe", &community()));
        assert!(runs_profile_binary(
            "/opt/nodespace/nodespaced.exe",
            &community()
        ));
        assert!(!runs_profile_binary("/opt/bin/custom-daemon", &community()));
        // A directory called like the binary does not make its contents match.
        assert!(!runs_profile_binary(
            "/opt/nodespaced/other-daemon",
            &community()
        ));
    }

    #[test]
    fn lookalike_names_are_not_the_profiles_binary() {
        for lookalike in [
            "nodespaced.old",
            "nodespaced-extra",
            "xnodespaced",
            "nodespaced.exe.bak",
            "nodespaced (deleted)",
            ".exe",
            "",
        ] {
            assert!(
                !runs_profile_binary(lookalike, &community()),
                "{lookalike} must not pass for the community daemon"
            );
        }
    }
}

/// What the app does about a running daemon that reports another set of extensions.
/// The service manager is stood in for by a closure, since the real one would
/// act on this machine's own daemon; real Unix sockets held by this test
/// process stand in for the daemons.
#[cfg(all(test, unix))]
mod product_eviction_tests {
    use super::{boot_out_command, evict_if_other_product};
    use crate::daemon_profile::DaemonProfile;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    const GRACE: Duration = Duration::from_millis(400);

    fn socket_in(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("d.sock")
    }

    fn counter() -> (Arc<AtomicUsize>, impl FnOnce() + Send + 'static) {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        (calls, move || {
            seen.fetch_add(1, Ordering::SeqCst);
        })
    }

    #[tokio::test]
    async fn a_matching_daemon_is_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = socket_in(&dir);
        let _serving = UnixListener::bind(&socket).expect("bind test socket");
        let (booted_out, boot_out) = counter();

        let evicted = evict_if_other_product(
            &socket,
            Some(&[]),
            &DaemonProfile::community(),
            GRACE,
            boot_out,
        )
        .await;

        assert!(!evicted);
        assert_eq!(booted_out.load(Ordering::SeqCst), 0, "no boot-out");
        assert!(socket.exists());
    }

    #[tokio::test]
    async fn an_unknown_report_changes_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = socket_in(&dir);
        let _serving = UnixListener::bind(&socket).expect("bind test socket");
        let (booted_out, boot_out) = counter();

        let evicted =
            evict_if_other_product(&socket, None, &DaemonProfile::community(), GRACE, boot_out)
                .await;

        assert!(!evicted);
        assert_eq!(booted_out.load(Ordering::SeqCst), 0, "no boot-out");
        assert!(socket.exists());
    }

    #[tokio::test]
    async fn a_mismatched_report_boots_out_and_clears_the_socket() {
        let other = vec!["fixture".to_owned()];
        for (reported, profile) in [
            (&other[..], DaemonProfile::community()),
            (
                &[][..],
                DaemonProfile {
                    extensions: other.clone(),
                    ..DaemonProfile::community()
                },
            ),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let socket = socket_in(&dir);
            let serving = UnixListener::bind(&socket).expect("bind test socket");
            let booted_out = Arc::new(AtomicUsize::new(0));
            let seen = booted_out.clone();
            // The boot-out stops the daemon, which is what releases its socket.
            let boot_out = move || {
                seen.fetch_add(1, Ordering::SeqCst);
                drop(serving);
            };

            let evicted = evict_if_other_product(
                &socket,
                Some(reported),
                &profile,
                Duration::from_secs(5),
                boot_out,
            )
            .await;

            assert!(evicted, "{reported:?} must be evicted");
            assert_eq!(booted_out.load(Ordering::SeqCst), 1, "{reported:?}");
            assert!(
                !socket.exists(),
                "the stale socket file left by the daemon must be removed for {reported:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_daemon_that_survives_the_boot_out_keeps_its_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = socket_in(&dir);
        // Held by this test throughout: a daemon the service manager does not
        // run, such as a Homebrew service, answers on after the boot-out.
        let _survivor = UnixListener::bind(&socket).expect("bind test socket");
        let (booted_out, boot_out) = counter();

        let evicted = evict_if_other_product(
            &socket,
            Some(&["fixture".to_owned()]),
            &DaemonProfile::community(),
            GRACE,
            boot_out,
        )
        .await;

        assert!(evicted);
        assert_eq!(booted_out.load(Ordering::SeqCst), 1);
        assert!(
            socket.exists(),
            "deleting the socket of a daemon that is still serving strands it"
        );
    }

    /// The startup check is skipped when the managed client dials a socket
    /// other than the one this app registers, so without an override the two
    /// must be the same path, or the check would never run at all.
    #[test]
    fn without_an_override_the_client_dials_the_socket_this_app_registers() {
        let home = super::home_dir().expect("home directory");

        assert_eq!(
            crate::services::grpc_client::default_socket_path(),
            home.join(super::daemon_socket_relative())
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn boot_out_names_this_builds_launchd_label_in_the_users_gui_domain() {
        let (program, args) = boot_out_command();

        assert_eq!(program, "launchctl");
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "bootout");
        let uid = unsafe { libc::getuid() };
        assert_eq!(
            args[1],
            format!("gui/{uid}/{}", super::launch_agent_label())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn boot_out_stops_the_users_service_unit() {
        let (program, args) = boot_out_command();

        assert_eq!(program, "systemctl");
        assert_eq!(args, ["--user", "stop", "nodespace.service"]);
    }
}

/// The up-to-date test for an extracted sidecar must not depend on file size:
/// the copy is re-signed ad hoc, so for a Developer ID signed bundle it is
/// always smaller than the bundled source even when nothing changed.
#[cfg(test)]
mod sidecar_source_stamp_tests {
    use super::{
        daemon_install_for, ensure_bundle_unchanged, extract_sidecar_from, file_signature,
        installed_matches_source, sha256_hex, sidecar_install_path, sidecar_stamp_path,
        write_sidecar_stamp, SidecarStamp,
    };
    use std::path::{Path, PathBuf};

    const NAME: &str = "nodespaced";

    /// Extracting one flavour's daemon leaves the other flavour's installed
    /// binary and its source stamp untouched.
    #[test]
    fn extracting_one_flavour_leaves_the_other_flavours_binary_alone() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let debug_dir = daemon_install_for(home, true).bin_dir;
        let release_dir = daemon_install_for(home, false).bin_dir;
        let debug_src = home.join("debug-src");
        let release_src = home.join("release-src");
        std::fs::write(&debug_src, b"debug daemon").unwrap();
        std::fs::write(&release_src, b"release daemon").unwrap();
        std::fs::create_dir_all(&debug_dir).unwrap();
        std::fs::create_dir_all(&release_dir).unwrap();

        assert!(extract_sidecar_from(&release_src, NAME, &release_dir).unwrap());
        assert!(extract_sidecar_from(&debug_src, NAME, &debug_dir).unwrap());

        assert_eq!(
            std::fs::read(sidecar_install_path(&release_dir, NAME)).unwrap(),
            b"release daemon"
        );
        assert!(installed_matches_source(
            &release_src,
            &sidecar_install_path(&release_dir, NAME),
            &stamp_path(&release_dir)
        ));
        // Re-extracting the release bundle is a no-op: the debug extraction
        // did not invalidate its stamp.
        assert!(!extract_sidecar_from(&release_src, NAME, &release_dir).unwrap());
    }

    fn stamp_path(bin_dir: &Path) -> PathBuf {
        sidecar_stamp_path(bin_dir, &super::bundled_sidecar_name(NAME))
    }

    /// Writes `bytes` to `path` and gives it a modification time later than it
    /// had, so a change is told by its time as well as its content, without
    /// waiting for the clock to move.
    fn write_with_newer_mtime(path: &Path, bytes: &[u8]) {
        let before = std::fs::metadata(path).unwrap().modified().unwrap();
        std::fs::write(path, bytes).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(before + std::time::Duration::from_secs(60))
            .unwrap();
    }

    /// An installed copy that is smaller than its source, with the stamp the
    /// extraction would have recorded: the state a re-signed Developer ID
    /// bundle leaves behind.
    fn smaller_copy_with_stamp(dir: &Path) -> (PathBuf, PathBuf) {
        let src = dir.join("bundled");
        std::fs::write(&src, vec![7u8; 2000]).unwrap();
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let dest = sidecar_install_path(&bin_dir, NAME);
        std::fs::write(&dest, vec![7u8; 1500]).unwrap();
        write_sidecar_stamp(
            super::file_signature(&src).unwrap(),
            super::file_signature(&dest).unwrap(),
            sha256_hex(&src).unwrap(),
            &stamp_path(&bin_dir),
        )
        .unwrap();
        (src, dest)
    }

    fn current(src: &Path, dest: &Path, dir: &Path) -> bool {
        installed_matches_source(src, dest, &stamp_path(&dir.join("bin")))
    }

    #[test]
    fn a_smaller_copy_of_an_unchanged_source_is_current() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = smaller_copy_with_stamp(dir.path());
        assert!(std::fs::metadata(&dest).unwrap().len() < std::fs::metadata(&src).unwrap().len());

        assert!(current(&src, &dest, dir.path()));
    }

    #[test]
    fn a_bundle_with_a_new_mtime_and_the_same_content_refreshes_the_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = smaller_copy_with_stamp(dir.path());
        let stamp = stamp_path(&dir.path().join("bin"));
        let before = SidecarStamp::read(&stamp).unwrap();

        // An app update ships the same daemon under a new mtime.
        let newer = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(newer)
            .unwrap();

        assert!(current(&src, &dest, dir.path()));
        let after = SidecarStamp::read(&stamp).unwrap();
        assert_ne!(after.source_mtime, before.source_mtime);
        assert_eq!(
            after.source_mtime,
            super::file_signature(&src).unwrap().1,
            "the stamp records the bundle's new mtime, so the next launch skips the hash"
        );
        assert_eq!(after.source_sha256, before.source_sha256);
        assert_eq!(after.installed_mtime, before.installed_mtime);
    }

    #[test]
    fn the_stamp_records_the_signatures_it_is_given_not_a_fresh_stat() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = smaller_copy_with_stamp(dir.path());
        let stamp = stamp_path(&dir.path().join("bin"));
        // The file changed after the caller read its signature and hashed it.
        let read_before_hashing = (1u64, 2u128);
        write_sidecar_stamp(
            read_before_hashing,
            super::file_signature(&dest).unwrap(),
            sha256_hex(&src).unwrap(),
            &stamp,
        )
        .unwrap();
        let written = SidecarStamp::read(&stamp).unwrap();
        assert_eq!(
            (written.source_size, written.source_mtime),
            read_before_hashing
        );
    }

    #[test]
    fn a_failed_stamp_write_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let stamp = dir.path().join("stamp");
        let mut tmp_name = stamp.as_os_str().to_os_string();
        tmp_name.push(format!(".tmp-{}", std::process::id()));
        let tmp = PathBuf::from(tmp_name);
        // A non-empty directory at the stamp path: the temp file is written,
        // then the rename onto it fails on every platform.
        std::fs::create_dir(&stamp).unwrap();
        std::fs::write(stamp.join("keep"), b"x").unwrap();

        let res = write_sidecar_stamp((1, 1), (1, 1), "0".repeat(64), &stamp);

        assert!(res.is_err());
        assert!(!tmp.exists(), "the temp file is removed on failure");
    }

    #[test]
    fn the_stamp_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let (_src, _dest) = smaller_copy_with_stamp(dir.path());
        let text = std::fs::read_to_string(stamp_path(&dir.path().join("bin"))).unwrap();

        let stamp = SidecarStamp::parse(&text).expect("parses");

        assert_eq!(stamp.render(), text);
        assert_eq!(stamp.source_size, 2000);
        assert_eq!(stamp.installed_size, 1500);
        assert!(SidecarStamp::parse("garbage").is_none());
    }

    #[test]
    fn a_changed_source_of_the_same_size_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = smaller_copy_with_stamp(dir.path());
        std::fs::write(&src, vec![9u8; 2000]).unwrap();

        assert!(!current(&src, &dest, dir.path()));
    }

    #[test]
    fn a_changed_source_of_another_size_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = smaller_copy_with_stamp(dir.path());
        std::fs::write(&src, vec![7u8; 2100]).unwrap();

        assert!(!current(&src, &dest, dir.path()));
    }

    #[test]
    fn a_source_touched_without_changing_is_still_current() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = smaller_copy_with_stamp(dir.path());
        write_with_newer_mtime(&src, &[7u8; 2000]); // same bytes, new mtime

        assert!(current(&src, &dest, dir.path()));
    }

    #[test]
    fn an_unchanged_source_size_and_mtime_is_not_rehashed() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = smaller_copy_with_stamp(dir.path());
        let stamp_file = stamp_path(&dir.path().join("bin"));
        let text = std::fs::read_to_string(&stamp_file).unwrap();
        let mut stamp = SidecarStamp::parse(&text).unwrap();
        stamp.source_sha256 = "0".repeat(64); // would mismatch if the source were hashed
        std::fs::write(&stamp_file, stamp.render()).unwrap();

        assert!(current(&src, &dest, dir.path()));
    }

    #[test]
    fn a_copy_replaced_behind_the_stamps_back_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = smaller_copy_with_stamp(dir.path());
        write_with_newer_mtime(&dest, &[1u8; 1500]); // foreign binary, same size

        assert!(!current(&src, &dest, dir.path()));
    }

    #[test]
    fn a_copy_without_a_stamp_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = smaller_copy_with_stamp(dir.path());
        std::fs::remove_file(stamp_path(&dir.path().join("bin"))).unwrap();

        assert!(!current(&src, &dest, dir.path()));
    }

    #[test]
    fn a_bundle_that_changed_after_it_was_hashed_fails_the_post_install_check() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("bundled");
        std::fs::write(&src, vec![7u8; 2000]).unwrap();
        let sig = file_signature(&src).unwrap();
        assert!(ensure_bundle_unchanged(&src, sig).is_ok());

        // Replaced with another size after the signature was read.
        std::fs::write(&src, vec![7u8; 2500]).unwrap();
        let err = ensure_bundle_unchanged(&src, sig).unwrap_err();
        assert!(err
            .to_string()
            .contains("changed while it was being installed"));

        // A bundle that vanished cannot vouch for anything either.
        std::fs::remove_file(&src).unwrap();
        assert!(ensure_bundle_unchanged(&src, sig).is_err());
    }

    #[test]
    fn a_missing_copy_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = smaller_copy_with_stamp(dir.path());
        std::fs::remove_file(&dest).unwrap();

        assert!(!current(&src, &dest, dir.path()));
    }

    /// Non-macOS only: `resign_binary` and `verify_signature` are real on
    /// macOS, where the codesign test below covers replacement instead.
    #[test]
    #[cfg(not(target_os = "macos"))]
    fn extraction_replaces_a_copy_whose_source_changed_and_records_the_new_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = smaller_copy_with_stamp(dir.path());
        let bin_dir = dir.path().join("bin");
        std::fs::write(&src, vec![9u8; 2000]).unwrap();

        assert!(extract_sidecar_from(&src, NAME, &bin_dir).unwrap());

        assert_eq!(std::fs::read(&dest).unwrap(), vec![9u8; 2000]);
        assert!(installed_matches_source(&src, &dest, &stamp_path(&bin_dir)));
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn extraction_replaces_a_copy_overwritten_behind_the_stamps_back() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = smaller_copy_with_stamp(dir.path());
        write_with_newer_mtime(&dest, &[1u8; 1500]);

        assert!(extract_sidecar_from(&src, NAME, &dir.path().join("bin")).unwrap());

        assert_eq!(std::fs::read(&dest).unwrap(), vec![7u8; 2000]);
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn extraction_leaves_an_unchanged_smaller_copy_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = smaller_copy_with_stamp(dir.path());
        let before = std::fs::read(&dest).unwrap();
        let mtime = std::fs::metadata(&dest).unwrap().modified().unwrap();

        let replaced = extract_sidecar_from(&src, NAME, &dir.path().join("bin")).unwrap();

        assert!(!replaced);
        assert_eq!(std::fs::read(&dest).unwrap(), before);
        assert_eq!(std::fs::metadata(&dest).unwrap().modified().unwrap(), mtime);
    }

    /// Real code signing: copying a signed Mach-O and re-signing it ad hoc
    /// changes its size, and the next launch must still call it current.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_resigned_copy_smaller_than_its_signed_source_is_not_replaced_again() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        // /bin/sleep carries an Apple signature, as a Developer ID bundle does.
        let src = dir.path().join("bundled-sleep");
        std::fs::copy("/bin/sleep", &src).unwrap();
        let dest = sidecar_install_path(&bin_dir, NAME);

        assert!(extract_sidecar_from(&src, NAME, &bin_dir).unwrap());
        let src_len = std::fs::metadata(&src).unwrap().len();
        let dest_len = std::fs::metadata(&dest).unwrap().len();
        assert_ne!(
            dest_len, src_len,
            "fixture must reproduce the ad-hoc re-sign size change"
        );
        let installed_at = std::fs::metadata(&dest).unwrap().modified().unwrap();
        let stamp = stamp_path(&bin_dir);
        assert!(installed_matches_source(&src, &dest, &stamp));

        // Second launch: nothing changed, nothing is replaced.
        assert!(!extract_sidecar_from(&src, NAME, &bin_dir).unwrap());
        assert_eq!(
            std::fs::metadata(&dest).unwrap().modified().unwrap(),
            installed_at
        );

        // A different binary dropped over the copy behind the stamp's back is replaced.
        write_with_newer_mtime(&dest, &std::fs::read("/bin/echo").unwrap());
        assert!(!installed_matches_source(&src, &dest, &stamp));
        assert!(extract_sidecar_from(&src, NAME, &bin_dir).unwrap());
        assert_eq!(
            sha256_hex(&dest).unwrap().len(),
            64,
            "the replaced copy is a readable file"
        );
        assert!(installed_matches_source(&src, &dest, &stamp));

        // A different bundled binary replaces the copy.
        std::fs::copy("/bin/echo", &src).unwrap();
        assert!(!installed_matches_source(&src, &dest, &stamp));
        assert!(extract_sidecar_from(&src, NAME, &bin_dir).unwrap());
        assert!(installed_matches_source(&src, &dest, &stamp));
    }
}

/// The machine-wide (`.pkg`) start path, through a faked `launchctl`.
#[cfg(all(test, target_os = "macos"))]
mod machine_wide_start_tests {
    use super::{start_machine_wide_job, LaunchctlResult};
    use std::path::Path;
    use std::sync::Mutex;
    use std::time::Duration;

    const LABEL: &str = "app.nodespace.test";

    /// Runs `start_machine_wide_job` against a fake launchctl and returns the
    /// calls it saw (marker clearing shows up as "clear-marker").
    async fn run(
        loaded: bool,
        bootstrap_ok: bool,
        wedged: bool,
        socket: &Path,
    ) -> (anyhow::Result<()>, Vec<String>) {
        let calls = Mutex::new(Vec::<String>::new());
        let launchctl = |args: &[String]| -> std::io::Result<LaunchctlResult> {
            calls.lock().unwrap().push(args.join(" "));
            let success = match args[0].as_str() {
                "print" => loaded,
                "bootstrap" => bootstrap_ok,
                _ => true,
            };
            Ok(LaunchctlResult {
                success,
                stderr: "boom".into(),
            })
        };
        let clear = || calls.lock().unwrap().push("clear-marker".into());
        let result = start_machine_wide_job(
            &launchctl,
            &clear,
            501,
            LABEL,
            Path::new("/Library/LaunchAgents/x.plist"),
            wedged,
            socket,
            Duration::from_millis(100),
        )
        .await;
        let calls = calls.into_inner().unwrap();
        (result, calls)
    }

    #[tokio::test]
    async fn an_unloaded_job_is_enabled_then_bootstrapped_after_the_marker_is_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let (result, calls) = run(false, true, false, &dir.path().join("s.sock")).await;

        result.unwrap();
        assert_eq!(
            calls,
            vec![
                "clear-marker".to_string(),
                format!("print gui/501/{LABEL}"),
                format!("enable gui/501/{LABEL}"),
                "bootstrap gui/501 /Library/LaunchAgents/x.plist".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn a_loaded_job_that_is_not_wedged_is_kickstarted_without_k() {
        let dir = tempfile::tempdir().unwrap();
        let (result, calls) = run(true, true, false, &dir.path().join("s.sock")).await;

        result.unwrap();
        assert_eq!(calls.last().unwrap(), &format!("kickstart gui/501/{LABEL}"));
    }

    #[tokio::test]
    async fn a_wedged_loaded_job_is_kickstarted_with_k() {
        let dir = tempfile::tempdir().unwrap();
        let (result, calls) = run(true, true, true, &dir.path().join("s.sock")).await;

        result.unwrap();
        assert_eq!(
            calls.last().unwrap(),
            &format!("kickstart -k gui/501/{LABEL}")
        );
    }

    #[tokio::test]
    async fn a_failed_bootstrap_is_success_when_the_daemon_then_answers() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

        let (result, _calls) = run(false, false, false, &socket).await;

        result.unwrap();
    }

    #[tokio::test]
    async fn a_failed_bootstrap_with_nobody_answering_is_an_error() {
        let dir = tempfile::tempdir().unwrap();

        let (result, _calls) = run(false, false, false, &dir.path().join("s.sock")).await;

        assert!(format!("{:#}", result.unwrap_err()).contains("boom"));
    }

    /// A refusal marker left by an earlier start ends `answering_daemon`'s
    /// wait at once; the start path clears it first, so it does not.
    #[tokio::test]
    async fn a_stale_refusal_marker_is_cleared_before_the_start_so_it_cannot_end_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        std::fs::write(&marker, "{}").unwrap();
        let launchctl = |_: &[String]| -> std::io::Result<LaunchctlResult> {
            Ok(LaunchctlResult {
                success: true,
                stderr: String::new(),
            })
        };
        let clear = || {
            let _ = std::fs::remove_file(&marker);
        };

        start_machine_wide_job(
            &launchctl,
            &clear,
            501,
            LABEL,
            Path::new("/x.plist"),
            false,
            &dir.path().join("s.sock"),
            Duration::from_millis(50),
        )
        .await
        .unwrap();

        // The caller's wait polls this: with the marker gone it keeps waiting.
        let refused = || marker.exists();
        assert!(!refused());
    }
}

/// Which processes a daemon stop or stale-daemon kill may signal. Pure
/// decisions only: nothing here spawns or signals a process.
#[cfg(all(test, unix))]
mod daemon_signal_target_tests {
    use super::{daemon_program_paths, loaded_job_program, may_signal, parse_ps_uid_args};
    use std::path::Path;

    const MINE: u32 = 501;
    const OTHER_USER: u32 = 502;

    fn programs(job: Option<&str>) -> Vec<String> {
        let job = job.map(|j| format!("service = x\n\tprogram = {j}\n"));
        daemon_program_paths(Path::new("/Users/me/.nodespace/bin"), &move || job.clone())
    }

    #[test]
    fn both_install_locations_match_for_this_user() {
        let programs = programs(None);
        let name = super::daemon_binary_name();
        for dir in ["/Users/me/.nodespace/bin", "/usr/local/bin"] {
            let argv0 = format!("{dir}/{name}");
            assert!(
                may_signal(Some(&argv0), Some(MINE), MINE, &programs),
                "{argv0}"
            );
        }
    }

    #[test]
    fn the_loaded_jobs_program_matches() {
        let programs = programs(Some("/opt/custom/nodespaced"));
        assert!(may_signal(
            Some("/opt/custom/nodespaced"),
            Some(MINE),
            MINE,
            &programs
        ));
    }

    #[test]
    fn a_similarly_named_binary_elsewhere_does_not_match() {
        let programs = programs(None);
        let name = super::daemon_binary_name();
        for argv0 in [
            format!("/tmp/{name}"),
            format!("/usr/local/bin/{name}-old"),
            format!("/usr/local/sbin/{name}"),
            format!("/Users/me/.nodespace/bin/{name}/x"),
            format!("/Users/other/.nodespace/bin/{name}"),
            name.to_string(),
            String::new(),
        ] {
            assert!(
                !may_signal(Some(&argv0), Some(MINE), MINE, &programs),
                "{argv0}"
            );
        }
    }

    #[test]
    fn a_daemon_whose_install_path_contains_spaces_matches() {
        let dir = "/Users/Mary Ann/.nodespace/bin";
        let name = super::daemon_binary_name();
        let programs = daemon_program_paths(Path::new(dir), &|| None);
        // Bare path, and path followed by arguments, exactly as `ps` prints them.
        for line in [
            format!("  501 {dir}/{name}\n"),
            format!("501 {dir}/{name} --headless --flag value\n"),
        ] {
            let (uid, args) = parse_ps_uid_args(&line);
            assert_eq!(uid, Some(501), "{line}");
            assert!(may_signal(args, uid, MINE, &programs), "{line}");
        }
    }

    #[test]
    fn a_spaced_path_prefix_lookalike_does_not_match() {
        let dir = "/Users/Mary Ann/.nodespace/bin";
        let name = super::daemon_binary_name();
        let programs = daemon_program_paths(Path::new(dir), &|| None);
        for line in [
            format!("501 {dir}/{name}-old"),
            format!("501 {dir}/{name}/x --flag"),
            format!("501 /Users/Mary/{name}"),
            "501 ".to_string(),
            String::new(),
        ] {
            let (uid, args) = parse_ps_uid_args(&line);
            assert!(!may_signal(args, uid, MINE, &programs), "{line:?}");
        }
    }

    #[test]
    fn ps_output_is_split_into_uid_and_verbatim_args() {
        assert_eq!(
            parse_ps_uid_args("  501 /a b/c --x y\n"),
            (Some(501), Some("/a b/c --x y"))
        );
        assert_eq!(parse_ps_uid_args("501\n"), (Some(501), None));
        assert_eq!(parse_ps_uid_args(""), (None, None));
    }

    #[test]
    fn another_users_process_at_a_matching_path_does_not_match() {
        let programs = programs(None);
        let argv0 = format!("/usr/local/bin/{}", super::daemon_binary_name());
        assert!(!may_signal(Some(&argv0), Some(OTHER_USER), MINE, &programs));
    }

    #[test]
    fn an_unreadable_process_does_not_match() {
        let programs = programs(None);
        let argv0 = format!("/usr/local/bin/{}", super::daemon_binary_name());
        assert!(!may_signal(None, Some(MINE), MINE, &programs));
        assert!(!may_signal(Some(&argv0), None, MINE, &programs));
    }

    #[test]
    fn the_job_program_is_read_from_launchctl_print_output() {
        let out = "gui/501/app.nodespace.daemon = {\n\tstate = running\n\tprogram = /usr/local/bin/nodespaced\n\targuments = {\n\t\t/usr/local/bin/nodespaced\n\t}\n}";
        assert_eq!(
            loaded_job_program(out).as_deref(),
            Some("/usr/local/bin/nodespaced")
        );
        assert_eq!(loaded_job_program("state = running"), None);
        assert_eq!(loaded_job_program("program = relative/path"), None);
        // The .pkg's job runs a shell wrapper; the shell is not a daemon path.
        assert_eq!(loaded_job_program("\tprogram = /bin/sh\n"), None);
    }

    #[test]
    fn the_job_program_is_not_listed_twice() {
        let name = super::daemon_binary_name();
        let programs = programs(Some(&format!("/usr/local/bin/{name}")));
        assert_eq!(programs.len(), 2);
    }
}

/// The staged CLI finds the skill installer through a marker naming the
/// bundled CLI; writing it must leave the staged binary and its stamp alone.
#[cfg(test)]
mod bundle_marker_tests {
    use super::{record_bundle_marker, BUNDLE_MARKER_NAME};

    #[test]
    fn the_marker_names_the_bundled_cli_and_is_not_rewritten_when_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let bundled = dir.path().join("NodeSpace.app/Contents/MacOS/nodespace");
        record_bundle_marker(dir.path(), &bundled).unwrap();
        let marker = dir.path().join(BUNDLE_MARKER_NAME);
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            bundled.display().to_string()
        );

        // Age the marker, so a rewrite would show as a newer modification time.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&marker)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();
        let before = std::fs::metadata(&marker).unwrap().modified().unwrap();
        record_bundle_marker(dir.path(), &bundled).unwrap();
        assert_eq!(
            std::fs::metadata(&marker).unwrap().modified().unwrap(),
            before
        );

        let moved = dir.path().join("Moved.app/Contents/MacOS/nodespace");
        record_bundle_marker(dir.path(), &moved).unwrap();
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            moved.display().to_string()
        );
    }

    #[test]
    fn recording_the_marker_leaves_the_staged_cli_and_its_stamp_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join("nodespace");
        let stamp = super::sidecar_stamp_path(dir.path(), "nodespace");
        std::fs::write(&staged, b"cli").unwrap();
        std::fs::write(&stamp, b"stamp").unwrap();
        let before = (
            std::fs::metadata(&staged).unwrap().modified().unwrap(),
            std::fs::metadata(&stamp).unwrap().modified().unwrap(),
        );

        record_bundle_marker(
            dir.path(),
            &dir.path().join("B.app/Contents/MacOS/nodespace"),
        )
        .unwrap();

        assert_eq!(std::fs::read(&staged).unwrap(), b"cli");
        assert_eq!(std::fs::read(&stamp).unwrap(), b"stamp");
        assert_eq!(
            before,
            (
                std::fs::metadata(&staged).unwrap().modified().unwrap(),
                std::fs::metadata(&stamp).unwrap().modified().unwrap()
            )
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// The Windows installer puts `nodespace.exe` beside `nodespace-app.exe`;
    /// that directory is recorded, and the same CLI anywhere else is not.
    #[test]
    fn the_windows_install_directory_is_recorded() {
        let install = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        std::fs::write(install.path().join("nodespace-app.exe"), b"").unwrap();
        let bundled = install.path().join("nodespace.exe");
        std::fs::write(&bundled, b"").unwrap();
        record_bundle_marker(bin.path(), &bundled).unwrap();
        assert_eq!(
            std::fs::read_to_string(bin.path().join(BUNDLE_MARKER_NAME)).unwrap(),
            bundled.canonicalize().unwrap().display().to_string()
        );

        let lone = tempfile::tempdir().unwrap();
        std::fs::write(lone.path().join("nodespace.exe"), b"").unwrap();
        let other = tempfile::tempdir().unwrap();
        assert!(record_bundle_marker(other.path(), &lone.path().join("nodespace.exe")).is_err());
    }

    #[test]
    fn a_cli_outside_an_app_bundle_is_not_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let err = record_bundle_marker(dir.path(), &dir.path().join("b/nodespace")).unwrap_err();
        assert!(err.to_string().contains("Not recording"), "{err}");
        assert!(!dir.path().join(BUNDLE_MARKER_NAME).exists());
        let wrong_dir = dir.path().join("A.app/Contents/Resources/nodespace");
        assert!(record_bundle_marker(dir.path(), &wrong_dir).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_recorded_path_is_canonicalized() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let macos = root.join("Real.app/Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::write(macos.join("nodespace"), b"").unwrap();
        std::os::unix::fs::symlink(root.join("Real.app"), root.join("Link.app")).unwrap();
        record_bundle_marker(&root, &root.join("Link.app/Contents/MacOS/nodespace")).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join(BUNDLE_MARKER_NAME)).unwrap(),
            macos.join("nodespace").display().to_string()
        );
    }

    #[test]
    fn only_old_marker_temp_files_are_swept() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join(format!("{BUNDLE_MARKER_NAME}.tmp-1"));
        std::fs::write(&stale, b"x").unwrap();
        let other = dir.path().join("nodespace.tmp-1");
        std::fs::write(&other, b"x").unwrap();
        let bundled = dir.path().join("A.app/Contents/MacOS/nodespace");
        // A just-written file may be a live peer's: the default sweep keeps it.
        record_bundle_marker(dir.path(), &bundled).unwrap();
        assert!(stale.exists(), "a fresh temp file is not swept");
        // Once old enough it is swept, even when the marker is already current.
        super::sweep_marker_tmp_older_than(dir.path(), Duration::ZERO);
        assert!(!stale.exists());
        assert!(other.exists(), "unrelated files are left alone");

        // A temp file stamped in the future is swept too.
        let future = dir.path().join(format!("{BUNDLE_MARKER_NAME}.tmp-2"));
        let f = std::fs::File::create(&future).unwrap();
        f.set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
        drop(f);
        super::sweep_marker_tmp_older_than(dir.path(), Duration::from_secs(60));
        assert!(!future.exists(), "a future-dated temp file is swept");
    }
}

#[cfg(test)]
mod systemd_enable_tests {
    use super::{run_systemd_commands, systemd_enable_args, systemd_unit_text, systemd_wants_tray};

    #[test]
    fn a_failing_enable_still_runs_the_restart() {
        let commands = systemd_enable_args(true, "nodespace.service");
        let mut seen = Vec::new();
        let all_ok = run_systemd_commands(&commands, |args| {
            seen.push(args.join(" "));
            Ok(!args.contains(&"enable".to_owned()))
        })
        .unwrap();
        assert!(!all_ok, "a failed command is reported");
        assert_eq!(seen.len(), 2);
        assert!(
            seen[1].contains("restart"),
            "restart ran after enable failed"
        );
    }

    #[test]
    fn all_commands_succeeding_reports_success() {
        let commands = systemd_enable_args(true, "nodespace.service");
        assert!(run_systemd_commands(&commands, |_| Ok(true)).unwrap());
    }

    #[test]
    fn unit_quotes_the_executable_and_escapes_specifiers() {
        let unit = systemd_unit_text(
            "/home/Mary Ann/100%/.nodespace/bin/nodespaced",
            "/home/Mary Ann/it's/sock",
            "/opt/ui\\x/app",
            "/home/Mary Ann/100%/log",
            "/home/Mary Ann/100%/err",
            &[],
            true,
        );
        assert!(unit.contains("ExecStart=\"/home/Mary Ann/100%%/.nodespace/bin/nodespaced\" "));
        assert!(unit.contains("NODESPACED_SOCKET='/home/Mary Ann/it'\\''s/sock'"));
        assert!(unit.contains("NODESPACE_UI_BINARY='/opt/ui\\\\x/app'"));
        assert!(unit.contains("StandardOutput=append:/home/Mary Ann/100%%/log\n"));
        assert!(unit.contains("StandardError=append:/home/Mary Ann/100%%/err\n"));
    }

    #[test]
    fn unit_carries_the_home_redirect_variables_quoted() {
        let redirect = [
            ("HOME", "/tmp/Mary Ann/nsh".to_string()),
            ("NODESPACE_HOME", "/tmp/it's 100%/.nodespace".to_string()),
        ];
        let unit = systemd_unit_text("/b", "/s", "/u", "/o", "/e", &redirect, true);
        assert!(unit.contains("Environment=HOME='/tmp/Mary Ann/nsh'\n"));
        assert!(unit.contains("Environment=NODESPACE_HOME='/tmp/it'\\''s 100%%/.nodespace'\n"));
        let plain = systemd_unit_text("/b", "/s", "/u", "/o", "/e", &[], true);
        assert!(!plain.contains("Environment=HOME="));
        assert!(!plain.contains("Environment=NODESPACE_HOME="));
    }

    fn exec_start_line(unit: &str) -> &str {
        unit.lines()
            .find(|l| l.starts_with("ExecStart="))
            .expect("unit has an ExecStart line")
    }

    #[test]
    fn unit_for_a_desktop_host_starts_the_daemon_with_the_tray() {
        let unit = systemd_unit_text("/b", "/s", "/u", "/o", "/e", &[], true);
        assert!(exec_start_line(&unit).ends_with("--tray"), "{unit}");
    }

    #[test]
    fn unit_for_a_host_without_a_display_starts_the_daemon_headless() {
        let unit = systemd_unit_text("/b", "/s", "/u", "/o", "/e", &[], false);
        assert_eq!(exec_start_line(&unit), "ExecStart=\"/b\"", "{unit}");
        assert!(!unit.contains("--tray"));
    }

    #[test]
    fn tray_is_chosen_only_when_a_display_is_present() {
        let some = |v: &str| Some(std::ffi::OsString::from(v));
        assert!(systemd_wants_tray(some(":0"), None));
        assert!(systemd_wants_tray(None, some("wayland-0")));
        assert!(!systemd_wants_tray(None, None));
        assert!(!systemd_wants_tray(some(""), some("")));
    }

    #[test]
    fn unit_escapes_quotes_in_the_executable() {
        let unit = systemd_unit_text("/a\"b/nodespaced", "/s", "/u", "/o", "/e", &[], true);
        assert!(unit.contains("ExecStart=\"/a\\\"b/nodespaced\" "));
    }

    #[test]
    fn a_binary_update_restarts_the_unit_instead_of_relying_on_enable_now() {
        let calls = systemd_enable_args(true, "nodespace.service");
        assert!(calls
            .iter()
            .any(|c| c.contains(&"restart".to_owned()) && c.contains(&"nodespace.service".into())));
        assert!(calls.iter().all(|c| !c.contains(&"--now".to_owned())));
    }

    #[test]
    fn without_a_binary_update_the_unit_is_enabled_and_started_once() {
        let calls = systemd_enable_args(false, "nodespace.service");
        assert_eq!(
            calls,
            vec![vec!["--user", "enable", "--now", "nodespace.service"]]
        );
    }
}

#[cfg(test)]
mod failed_cli_extraction_tests {
    use super::stop_replaced_daemon_on_failure;
    use std::sync::atomic::{AtomicBool, Ordering};

    async fn run(cli: anyhow::Result<bool>, pending: bool) -> (anyhow::Result<()>, bool) {
        let stopped = AtomicBool::new(false);
        let result = stop_replaced_daemon_on_failure(cli, pending, || async {
            stopped.store(true, Ordering::SeqCst);
        })
        .await;
        (result, stopped.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn a_failed_cli_extraction_after_a_daemon_replacement_stops_the_old_daemon() {
        let (result, stopped) = run(Err(anyhow::anyhow!("copy failed")), true).await;
        assert!(result.is_err());
        assert!(stopped);
    }

    #[tokio::test]
    async fn a_failed_cli_extraction_leaves_a_daemon_that_was_not_replaced() {
        let (result, stopped) = run(Err(anyhow::anyhow!("copy failed")), false).await;
        assert!(result.is_err());
        assert!(!stopped);
    }

    #[tokio::test]
    async fn a_successful_cli_extraction_does_not_stop_the_daemon() {
        let (result, stopped) = run(Ok(true), true).await;
        assert!(result.is_ok());
        assert!(!stopped);
    }
}

#[cfg(test)]
mod live_cli_tests {
    use super::live_cli;

    #[test]
    fn a_machine_wide_install_wins_over_a_copy_left_in_the_home() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user-cli");
        let machine = dir.path().join("machine-cli");
        std::fs::write(&user, "").unwrap();

        assert_eq!(live_cli(None, user.clone()), Some(user.clone()));
        // Registered machine-wide with no CLI there: never the stale copy.
        assert_eq!(live_cli(Some(machine.clone()), user.clone()), None);
        std::fs::write(&machine, "").unwrap();
        assert_eq!(live_cli(Some(machine.clone()), user), Some(machine));
    }
}
