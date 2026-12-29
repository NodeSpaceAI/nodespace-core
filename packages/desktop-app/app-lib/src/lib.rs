// Tauri event channel constants for the agent subsystem (kept in desktop-app
// because they depend on Tauri, which is not a dependency of nodespace-agent).
pub mod agent_events;

// Tauri commands module (public for the app binary and the integration tests)
pub mod commands;

// Local type mirrors for command layer (severs nodespace_core dep from commands/)
pub mod types;

// Application preferences management
pub mod preferences;

// Shared constants
pub mod constants;

// Background services
pub mod services;

// gRPC-backed node event watcher. Inert until activated —
// see watcher.rs module docs for activation gating.
pub mod watcher;

// Which daemon binary and service environment this app installs and starts
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod daemon_profile;

// Daemon lifecycle: launchd (macOS), systemd (Linux), direct spawn (Windows)
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod daemon_setup;

// A database the daemon refused as incompatible: explanation and move-aside
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod incompatible_database;

// Other NodeSpace daemons and service registrations this app cannot replace
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod coexistence;

// The bundled embedding model, copied into the daemon's model directory
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod bundled_model;

// Desktop MCP clients (Claude Desktop)
pub mod desktop_client;

// First-launch skill installer
pub mod skill_setup;

// The user `Path` on Windows, read and written in the registry. Its string
// logic is compiled for tests on every platform.
#[cfg(any(windows, test))]
mod windows_path;

// Routes AppKit's `terminate:` quits (Dock, logout) through the app's own quit path.
#[cfg(target_os = "macos")]
mod terminate_hook;

// App update check (detect newer releases)
pub mod update_check;

// Installing an update with the installer an app crate supplies.
pub mod update_install;

// Shared atomic write-to-temp-then-rename helper for JSON config files.
mod atomic_file;

// Extension points for an app crate built on this library.
pub mod extensions;
use extensions::register_core_plugins;
pub use extensions::{
    assemble, AppExtensions, DaemonProfile, LatestVersionSource, UpdateInstaller, UpdateSource,
};

// Core's window capability, added at startup so every app crate gets it.
pub mod window_capability;

pub mod deep_link;

// Development-only bridge for agents to inspect and drive the running app. It
// executes arbitrary JavaScript in the webview over an unauthenticated local
// socket, so a build that ships must never contain it: the feature is not in
// `default`, no release or bundle script passes it, and the check below turns a
// build without debug assertions (a release profile) into a compile error.
#[cfg(feature = "debug-bridge")]
pub mod webview_bridge;
#[cfg(all(feature = "debug-bridge", not(debug_assertions)))]
compile_error!(
    "the `debug-bridge` feature is for development builds only: it runs arbitrary JavaScript in \
     the webview over an unauthenticated socket, so a build without debug assertions must not \
     enable it"
);

// Window <-> database routing: window label/pin tracking and the
// emit-routing helper that replaces every hardcoded "main" window emit.
pub mod window_routing;

// Per-database window size/position persistence.
pub mod window_state;

// The WebKit data store the windows use, kept apart for a redirected home.
mod webview_store;

/// True when the frontend debug channel is enabled (env `NS_FRONTEND_LOG` set to
/// a file path). The frontend gates its forwarding on this so normal builds pay
/// no IPC cost; diagnostics set the env per window to capture console messages,
/// invoke/network calls, DOM snapshots, and store dumps as structured NDJSON.
#[tauri::command]
fn frontend_log_enabled() -> bool {
    std::env::var_os("NS_FRONTEND_LOG").is_some()
}

/// Append one NDJSON debug-channel line to the file named by `NS_FRONTEND_LOG`.
/// `line` is a pre-serialized JSON object (see `DebugEvent` on the frontend) —
/// this command is a dumb sink with no schema knowledge of its contents.
/// No-op if the env var is unset. Best-effort (diagnostic only) — never fails
/// the caller.
#[tauri::command]
fn frontend_log(line: String) {
    if let Some(path) = std::env::var_os("NS_FRONTEND_LOG") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// The event the startup task emits once the daemon answers a real gRPC round
/// trip, telling the frontend to load what needs the daemon's data plane.
///
/// Emitted at most once per app start, with a `null` payload, after the
/// post-startup reachability check, and only when the socket is reachable and
/// the daemon answered. A reachable socket alone only proves something accepts
/// connections.
///
/// Core-internal: this event is not part of the extension API
/// (ADR-082 §3.5, §8), so core may rename or drop it. Extensions react to the
/// daemon becoming healthy through the host API's `onDaemonReconnect`, which
/// also fires on the first healthy status of the session.
pub(crate) const DATA_PLANE_READY_EVENT: &str = "daemon:data-plane-ready";

/// Report the current daemon health to the frontend.
///
/// Returns "healthy", "starting", "upgrading_database" (starting, and
/// upgrading a database before it serves), "not_running",
/// "incompatible_database" (not running because it refused a database it
/// cannot open or upgrade), or "other_daemon" (another daemon, outside this
/// app's service registration, holds the socket). The frontend uses this to
/// decide which state to show.
#[tauri::command]
async fn check_daemon_status(app: tauri::AppHandle) -> String {
    daemon_status(&app).await
}

/// What [`check_daemon_status`] reports, for the start attempt to report the
/// same once it is over ([`daemon_setup::start_daemon_and_report`]).
pub(crate) async fn daemon_status(app: &tauri::AppHandle) -> String {
    use tauri::Manager;

    match app.try_state::<services::GrpcClient>() {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        Some(client) => {
            crate::coexistence::status_unless_other_daemon(daemon_status_of(
                &client,
                &services::grpc_client::resolve_socket_path(),
            ))
            .await
        }
        _ => daemon_status_body().await,
    }
}

/// The daemon's status for the app's managed `client`, which dials `dialed`,
/// when no other daemon is on record.
///
/// While the client's startup hold is on, no start attempt has found this
/// app's daemon answering, so whatever answers on the socket does not count as
/// healthy:
///
/// - Holding: "starting", or "upgrading_database" while the daemon upgrades a
///   database. The frontend reloads only when the status turns healthy, and
///   probes the channel only while it is healthy, so it neither reloads
///   against an unchecked daemon nor sends a probe into the held channel.
/// - Past its limit: the daemon is reported down, so the banner and its Retry
///   show. Retry runs a new start attempt, which ends the hold if it finds
///   this app's daemon answering.
///
/// Once the hold has ended, the status is what a connect to the socket finds.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(crate) async fn daemon_status_of(
    client: &services::GrpcClient,
    dialed: &std::path::Path,
) -> String {
    use services::StartupHoldState;

    match client.startup_hold() {
        StartupHoldState::Holding if incompatible_database::upgrading().is_some() => {
            incompatible_database::UPGRADING_DATABASE_STATUS.to_string()
        }
        StartupHoldState::Holding => "starting".to_string(),
        StartupHoldState::Overdue => incompatible_database::daemon_down_status().to_string(),
        StartupHoldState::Released => socket_status(dialed).await,
    }
}

/// The body of [`check_daemon_status`] without a managed client, factored out
/// and made `pub` so the readiness integration test in `tests/` — a separate
/// crate — can call the exact same logic the Tauri command invokes, including
/// its `resolve_socket_path()` call. Kept out of the `#[tauri::command]`-
/// annotated function itself: that macro generates hidden crate-scoped
/// items keyed to the function's identifier, and marking the annotated
/// function `pub` collides with them (`E0255`, defined multiple times).
pub async fn daemon_status_body() -> String {
    // Probe the SAME socket the gRPC client dials (honors NODESPACED_SOCKET).
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    let status = crate::coexistence::status_unless_other_daemon(async {
        socket_status(&crate::services::grpc_client::resolve_socket_path()).await
    })
    .await;
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let status = "healthy".to_string();
    status
}

/// "healthy", "starting", or why the daemon is down, from a connect to `socket`.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
async fn socket_status(socket: &std::path::Path) -> String {
    use daemon_setup::{check_daemon_socket, DaemonStatus};

    match check_daemon_socket(socket).await {
        DaemonStatus::Healthy => "healthy".to_string(),
        DaemonStatus::Starting => "starting".to_string(),
        DaemonStatus::NotRunning => crate::incompatible_database::daemon_down_status().to_string(),
    }
}

// The frontend debug channel (`frontend_log` / `frontend_log_enabled`, an NDJSON
// sink named by `NS_FRONTEND_LOG`).
#[cfg(test)]
mod frontend_log_tests {
    use super::{frontend_log, frontend_log_enabled};
    use std::sync::Mutex;

    // `NS_FRONTEND_LOG` is process-global env state; serialize tests that touch
    // it so they don't race each other under parallel test execution.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    // Recover from a poisoned lock instead of propagating the panic: these
    // guarded blocks are pure env-var read/write assertions, so a prior
    // test's panic while holding the lock shouldn't cascade into every
    // subsequent test in this file also failing with a PoisonError.
    fn env_lock_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn test_frontend_log_enabled_false_when_env_unset() {
        let _guard = env_lock_guard();
        std::env::remove_var("NS_FRONTEND_LOG");

        assert!(!frontend_log_enabled());
    }

    #[test]
    fn test_frontend_log_enabled_true_when_env_set() {
        let _guard = env_lock_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("debug.ndjson");
        std::env::set_var("NS_FRONTEND_LOG", &path);

        assert!(frontend_log_enabled());

        std::env::remove_var("NS_FRONTEND_LOG");
    }

    #[test]
    fn test_frontend_log_noop_when_env_unset() {
        let _guard = env_lock_guard();
        std::env::remove_var("NS_FRONTEND_LOG");

        // Best-effort no-op: must not panic even though nothing is written.
        frontend_log(r#"{"kind":"console","message":"hi"}"#.to_string());
    }

    #[test]
    fn test_frontend_log_appends_ndjson_lines() {
        let _guard = env_lock_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("debug.ndjson");
        std::env::set_var("NS_FRONTEND_LOG", &path);

        frontend_log(r#"{"kind":"console","message":"first"}"#.to_string());
        frontend_log(r#"{"kind":"console","message":"second"}"#.to_string());

        std::env::remove_var("NS_FRONTEND_LOG");

        let contents = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], r#"{"kind":"console","message":"first"}"#);
        assert_eq!(lines[1], r#"{"kind":"console","message":"second"}"#);

        // Every line must be valid, independently parseable JSON (NDJSON).
        for line in &lines {
            let parsed: serde_json::Value = serde_json::from_str(line).unwrap();
            assert!(parsed.get("kind").is_some());
        }
    }
}

#[cfg(test)]
mod cfg_alias_tests {
    /// `run()` guards the single-instance plugin with `#[cfg(desktop)]`. Only
    /// this crate's `build.rs` defines that alias, and code behind an unset
    /// alias compiles out silently, so nothing else would notice it going.
    #[test]
    fn desktop_cfg_alias_is_set() {
        // Bound to a local so the assertion reads as a runtime check rather
        // than a constant one (`clippy::assertions_on_constants`).
        let desktop_alias_set = cfg!(desktop);
        assert!(
            desktop_alias_set,
            "the `desktop` cfg alias is not set: app-lib/build.rs must define it, or \
             `#[cfg(desktop)]` code (the single-instance guard) is compiled out"
        );
    }
}

// Regression coverage for the CloseRequested-veto shutdown race — its own
// module (rather than folded into the frontend log tests) since it needs `tauri::test`'s
// MockRuntime to drive real RunEvent delivery, not just plain unit tests.
#[cfg(test)]
mod shutdown_tests;

// The startup ordering around the product check, against stand-in daemons on
// a Unix socket.
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod startup_ordering_tests;

/// Shared shutdown token for graceful background task termination.
///
/// Managed as Tauri state so it can be accessed from both the setup phase
/// (where background tasks are spawned) and the run event handler (where
/// shutdown is triggered). When cancelled, all background tasks exit their
/// loops before the Tokio runtime drops.
#[derive(Clone)]
pub struct ShutdownToken {
    cancellation: tokio_util::sync::CancellationToken,
    /// Guards the one-shot shutdown sequence in [`graceful_shutdown`]. Lives
    /// on the token itself rather than a function-local `static`: a `static`
    /// is process-global, so it would (a) leak across every test in this
    /// binary instead of resetting per `ShutdownToken` instance, and (b) — for
    /// the window-per-database work — trip on the first window's close and
    /// silently no-op every other window's teardown. One token per app today
    /// still means one guard per app; this just puts it in a place that
    /// scales to one-per-window later without another rewrite.
    shutdown_started: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ShutdownToken {
    fn new() -> Self {
        Self {
            cancellation: tokio_util::sync::CancellationToken::new(),
            shutdown_started: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Create a child token for a background task.
    /// Cancelling the parent automatically cancels all children.
    pub fn child_token(&self) -> tokio_util::sync::CancellationToken {
        self.cancellation.child_token()
    }

    /// Signal all background tasks to shut down.
    /// Idempotent - safe to call multiple times.
    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    /// True once [`Self::cancel`] has run.
    #[cfg(test)]
    fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    /// True once [`graceful_shutdown`] has run at least once — i.e. the app
    /// actually reached `ExitRequested`/`Exit`, by any path. [`arm_quit_watchdog`]
    /// reads this to tell "the normal close path got the app into its real
    /// shutdown sequence" apart from "nothing has happened yet", so it only
    /// forces an exit in the latter case.
    fn is_shutdown_started(&self) -> bool {
        self.shutdown_started
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Marks the one-shot shutdown sequence as started. Returns `true` the
    /// first time it's called on this token, `false` on every later call —
    /// [`graceful_shutdown`] uses this to run its teardown exactly once even
    /// though both `ExitRequested` and `Exit` drive it.
    fn begin_shutdown_once(&self) -> bool {
        !self
            .shutdown_started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
    }
}

/// A database id from a relaunch that arrived before the frontend had
/// registered its `tray:select-database` listener.
///
/// Tauri does not buffer or replay an event emitted while it has zero current
/// listeners (confirmed against the `tauri` event-emission source — it looks
/// up registered handlers for the event name at the instant `emit` runs and
/// nothing more), and the listener only exists once `app-shell.svelte` has
/// mounted and its `listen()` IPC round-trip has resolved — a relaunch in that
/// narrow window (webview still booting) would otherwise focus the window but
/// silently drop the switch. `handle_relaunch` stashes here in addition to
/// emitting; the frontend pulls it once via
/// [`take_pending_tray_database_selection`] right after registering the
/// listener, so the switch lands either way `switchTo` is idempotent against a
/// value the live event also happened to deliver.
///
/// A plain module-level `Mutex` rather than Tauri-managed state: the
/// single-instance plugin's relaunch callback can fire before this app's own
/// `app.manage(..)` calls inside `.setup()` have run (both start during
/// `Builder::run`, and the plugin is deliberately registered first), so
/// managed state would need its own readiness check; a `static` has none.
static PENDING_TRAY_DATABASE_SELECTION: std::sync::Mutex<Option<String>> =
    std::sync::Mutex::new(None);

/// One-shot read of a database id [`handle_relaunch`] stashed before the
/// frontend's `tray:select-database` listener existed to receive the live
/// event. Consumes the value so a later, unrelated call never re-applies a
/// stale selection.
#[tauri::command]
fn take_pending_tray_database_selection() -> Option<String> {
    PENDING_TRAY_DATABASE_SELECTION.lock().unwrap().take()
}

/// Unminimize, show and focus the window an outside request (a relaunch, an
/// opened link) is for, and return it. `None` when no window exists right now,
/// for example every window was closed while the app kept running in the tray.
pub(crate) fn raise_window<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Option<tauri::WebviewWindow<R>> {
    let window = window_routing::resolve_focus_window(app)?;
    if let Err(e) = window.unminimize() {
        tracing::warn!(error = %e, "failed to unminimize the main window");
    }
    if let Err(e) = window.show() {
        tracing::warn!(error = %e, "failed to show the main window");
    }
    if let Err(e) = window.set_focus() {
        tracing::warn!(error = %e, "failed to focus the main window");
    }
    Some(window)
}

/// Handle a relaunch forwarded by `tauri-plugin-single-instance`: the daemon's
/// tray always spawns a fresh UI process (it cannot reliably tell whether one
/// is already alive), so every click after the first arrives here instead of
/// as a second window.
///
/// Always focuses the running window — cross-process activation
/// (`NSRunningApplication::activate` on macOS, the equivalent on Windows/Linux)
/// is exactly what `WebviewWindow::set_focus` does under the hood, so a plain
/// "Open NodeSpace" click while the app is already running now does something:
/// it raises the window instead of silently no-op'ing. If the relaunch also
/// named a specific database (`--database <id>`, set by the tray only when the
/// user picked one from the submenu), forward it to the frontend — both as a
/// live event and stashed for the pull-based fallback above — so it can
/// switch in place via `databaseStore.switchTo` — the same path an in-app
/// switcher click already uses.
fn handle_relaunch<R: tauri::Runtime>(app: &tauri::AppHandle<R>, argv: &[String]) {
    // A `nodespace://` link opened while the app runs is handed over as the
    // new process's argument; it is validated before anything reads it.
    if let Some(link) = deep_link::find_link_in_argv(argv) {
        deep_link::deliver(app, link);
    }

    use tauri::Emitter;

    // Stash the requested database *before* resolving a window to focus —
    // deliberately ahead of (and independent from) the early-return below.
    // `resolve_focus_window` returning `None` means there is no window to
    // raise right now (e.g. every window was closed while the app kept
    // running in the tray), not that the pick should be discarded: a window
    // created later still needs to pull this via
    // `take_pending_tray_database_selection` once it registers its listener.
    // Stashing only after the early return would silently drop exactly the
    // case the pull-based fallback exists to catch.
    let pending_id = parse_relaunch_database_arg(argv);
    if let Some(id) = &pending_id {
        *PENDING_TRAY_DATABASE_SELECTION.lock().unwrap() = Some(id.clone());
    }

    let Some(window) = raise_window(app) else {
        tracing::warn!("single-instance relaunch: no window to focus");
        return;
    };

    if let Some(id) = pending_id {
        // Scoped to exactly the window just focused above via `emit_to`, NOT
        // a bare `window.emit(...)` — `Emitter::emit` is never scoped to the
        // object it's called on (confirmed against the `tauri` 2.11 source;
        // see `window_routing::resolve_target_labels`'s doc comment), so with
        // more than one window open a bare `.emit()` here would broadcast the
        // switch to every window instead of just the one being raised.
        if let Err(e) = window.emit_to(window.label(), "tray:select-database", id) {
            tracing::warn!(error = %e, "failed to emit tray:select-database");
        }
    }
}

/// Extract the database id from a relaunch's argv, as passed by the daemon's
/// tray via `--database <id>` (the CLI counterpart of
/// `nodespace_daemon::tray::INITIAL_DATABASE_ENV`, forwarded here because the
/// environment of the just-exited relaunch process is not visible to the
/// already-running instance) when the user picks a specific database while
/// the app is already running. `None` when the relaunch carried no database
/// request (a plain "Open NodeSpace") or the flag's value is missing or blank.
fn parse_relaunch_database_arg(argv: &[String]) -> Option<String> {
    let value = argv
        .iter()
        .position(|a| a == "--database")
        .and_then(|i| argv.get(i + 1))?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Builds the desktop app around `extensions` and runs it until it exits.
///
/// `run` is the whole of an app's startup. In order, it redirects stdio to log
/// files in a Windows release build, installs the daemon profile (the one
/// `extensions` names, or the build's default), builds the tokio runtime and
/// hands it to Tauri, registers core's own plugins, applies `extensions` with
/// [`assemble`], then adds core's setup, menu handler and commands, builds the
/// app with `context` and runs the event loop. Core's setup adds core's window
/// capability before anything else, then builds the windows `context`'s config
/// lists, so a window such as `main` exists only from that point of core's
/// setup on, and not in a plugin's setup. All of that after the runtime is set
/// happens inside the runtime, so the main thread stays inside it while the
/// event loop runs. An app with no extension passes [`AppExtensions::none`] and
/// behaves exactly as core alone does.
///
/// # Calling it
///
/// Call `run` from a plain `fn main`, never from inside a tokio runtime: it
/// builds a runtime of its own and blocks on it, which panics when one is
/// already running. Nothing that spawns a task or touches Tauri's async runtime
/// may run before it, evaluating its arguments included, because Tauri panics
/// when `run` sets its runtime after one has already been initialised.
///
/// # What an app crate must do
///
/// The app crate is the binary crate that owns `tauri.conf.json`. It must:
///
/// * call `tauri_build::build()` in `build.rs` and pass
///   `tauri::generate_context!()` to `run` from `main`. The macro reads
///   `tauri.conf.json`, so it must expand in the crate that owns it, which is
///   why `run` takes the context instead of creating it;
/// * keep the `windows_subsystem` attribute in `main.rs`. It only works in the
///   binary crate, so it cannot move into this library;
/// * call `nodespace_app_build::drop_unstaged_bundle_entries()` in `build.rs`
///   before `tauri_build::build()`, so debug builds and tests work without
///   staged sidecars;
/// * depend directly on every Tauri plugin crate that core's window capability
///   names ([`window_capability::plugin_crates`]). `run` adds that capability
///   at startup, and Tauri resolves it against the ACL `tauri_build` builds from
///   the permission files of the app crate's direct dependencies only, so a
///   missing one panics at startup;
/// * leave `build.removeUnusedCommands` off in `tauri.conf.json`: it strips
///   every plugin command no capability file grants, and core's window
///   capability is added at runtime, not from a file;
/// * resolve the same Tauri and tonic versions as core's lockfile, so the app is
///   never built on a release of either that core has not run.
pub fn run(mut extensions: AppExtensions, context: tauri::Context<tauri::Wry>) {
    // A release build has no console at all (see the `windows_subsystem`
    // attribute on the app crate's `main.rs`), so `eprintln!` anywhere in this
    // process would otherwise be silently discarded. Redirect this process's
    // own stdio to log files before the runtime and the app are built, so none
    // of their diagnostics has already been lost. `stdout` is not dependable
    // after a Start-menu launch, which is why `run_app` hands `tracing` the
    // file directly instead; see `daemon_setup::redirect_gui_stdio_to_log_files`.
    // Debug builds keep their attached console (no `windows_subsystem =
    // "windows"` there), so this is gated to release-on-Windows only to avoid
    // silently moving a developer's live terminal output into a log file during
    // `tauri dev`.
    #[cfg(all(windows, not(debug_assertions)))]
    daemon_setup::redirect_gui_stdio_to_log_files();

    // Fix which daemon this process installs and starts before anything reads
    // it. Its first reader is core's setup, which kills a stale daemon by binary
    // name, and installing here, before the app is built, comes before every
    // read. After the stdio redirect, so a Windows release build logs the panic
    // of an install that came too late.
    daemon_profile::install(extensions.take_daemon_profile());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to build tokio runtime");

    // Set this runtime as Tauri's async runtime before the app is built, so
    // nothing Tauri starts uses a runtime of its own.
    tauri::async_runtime::set(runtime.handle().clone());

    // Run the app within our custom runtime
    runtime.block_on(async move { run_app(extensions, context) })
}

/// Builds the app and runs its event loop. `run` calls it inside the runtime it
/// built and set as Tauri's async runtime.
fn run_app(extensions: AppExtensions, mut context: tauri::Context<tauri::Wry>) {
    use tauri::{menu::*, Manager};

    // Tauri would build the config's windows without their data store, so the
    // app builds them itself in setup (see `webview_store`).
    let config_windows = webview_store::take_windows(context.config_mut());

    // Initialize tracing — respects RUST_LOG env var, defaults to info for nodespace_app
    let tracing_builder = tracing_subscriber::fmt().with_env_filter(
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("nodespace_app=info")),
    );
    // A Windows release build writes to its log file directly. The `stdout` slot
    // `run` redirected is unreadable after a Start-menu launch (see
    // `daemon_setup::redirect_gui_stdio_to_log_files`), which silently dropped
    // every line. The file is plain text, so no ANSI colour codes either.
    #[cfg(all(windows, not(debug_assertions)))]
    let tracing_builder = tracing_builder
        .with_writer(daemon_setup::gui_log_writer())
        .with_ansi(false);
    tracing_builder.try_init().ok();

    // Create shutdown token for coordinating graceful background task
    // termination. `app.run`'s event handler (`handle_run_event`) no longer
    // needs its own clone — it looks the token up via managed state instead,
    // the same way `graceful_shutdown` always has.
    let shutdown_token_for_setup = ShutdownToken::new();

    // Core's plugins go on first, through the one list that also names what an
    // extension plugin may not reuse (see `extensions::core_plugins`), and the
    // extension's plugins after them.
    let builder = register_core_plugins(tauri::Builder::default());
    let builder = assemble(builder, extensions);

    let app = builder
        .setup(move |app| {
            // Tauri refuses every IPC call no capability grants, so the
            // capabilities go in before the windows they grant exist.
            window_capability::add(app)?;
            #[cfg(feature = "debug-bridge")]
            webview_bridge::grant(app)?;

            // The config's windows, built here on their data store.
            webview_store::create_windows(app, &config_windows, webview_store::store_identifier())?;

            // Opened `nodespace://` links, once the windows exist to show them.
            #[cfg(desktop)]
            deep_link::install(app);

            // Create menu items
            let toggle_sidebar = MenuItemBuilder::new("Toggle Sidebar")
                .id("toggle_sidebar")
                .accelerator("CmdOrCtrl+B")
                .build(app)?;

            let toggle_status_bar = MenuItemBuilder::new("Toggle Status Bar")
                .id("toggle_status_bar")
                .build(app)?;

            let quit = MenuItemBuilder::new("Quit")
                .id("quit")
                .accelerator("CmdOrCtrl+Q")
                .build(app)?;

            let import_folder = MenuItemBuilder::new("Import Folder...")
                .id("import_folder")
                .accelerator("CmdOrCtrl+Shift+I")
                .build(app)?;

            let open_settings = MenuItemBuilder::new("Settings...")
                .id("open_settings")
                .accelerator("CmdOrCtrl+,")
                .build(app)?;

            let open_integrations = MenuItemBuilder::new("Integrations...")
                .id("open_integrations")
                .build(app)?;

            let settings_separator = PredefinedMenuItem::separator(app)?;
            let integrations_separator = PredefinedMenuItem::separator(app)?;

            let import_submenu = SubmenuBuilder::new(app, "Import")
                .items(&[&import_folder])
                .build()?;

            // Standard Edit menu items for clipboard operations
            // These are required on macOS for Cmd+C/V/X to work in WebView
            let cut = PredefinedMenuItem::cut(app, Some("Cut"))?;
            let copy = PredefinedMenuItem::copy(app, Some("Copy"))?;
            let paste = PredefinedMenuItem::paste(app, Some("Paste"))?;
            let select_all = PredefinedMenuItem::select_all(app, Some("Select All"))?;
            let undo = PredefinedMenuItem::undo(app, Some("Undo"))?;
            let redo = PredefinedMenuItem::redo(app, Some("Redo"))?;

            // Create submenus
            // macOS app menu (first menu is always the app name on macOS)
            let app_menu = SubmenuBuilder::new(app, "NodeSpace")
                .items(&[&quit])
                .build()?;

            let file_menu = SubmenuBuilder::new(app, "File")
                .items(&[
                    &import_submenu,
                    &settings_separator,
                    &open_settings,
                    &integrations_separator,
                    &open_integrations,
                ])
                .build()?;

            // Edit menu with standard shortcuts (required for macOS WebView clipboard)
            let edit_menu = SubmenuBuilder::new(app, "Edit")
                .items(&[&undo, &redo, &cut, &copy, &paste, &select_all])
                .build()?;

            let view_menu = SubmenuBuilder::new(app, "View")
                .items(&[&toggle_sidebar, &toggle_status_bar])
                .build()?;

            // Create main menu
            let menu = MenuBuilder::new(app)
                .items(&[&app_menu, &file_menu, &edit_menu, &view_menu])
                .build()?;

            // Set the menu
            app.set_menu(menu)?;

            // Register shutdown token as managed state for background task coordination.
            app.manage(shutdown_token_for_setup.clone());

            // Record this process's own pid so the daemon's tray "Quit" can
            // find and close this window (see `daemon_setup::
            // write_own_ui_pid_file`'s doc comment), and listen for the
            // SIGTERM it sends there -- the daemon-to-app half of fully
            // quitting NodeSpace from a single action, either direction.
            // The file's path is managed so `graceful_shutdown` removes the
            // file this process wrote and no other.
            #[cfg(unix)]
            {
                if let Some(pid_file) = daemon_setup::write_own_ui_pid_file() {
                    app.manage(pid_file);
                }
                tauri::async_runtime::spawn(listen_for_quit_signal(app.handle().clone()));
            }

            // Window <-> database pin registry — every emit-routing decision
            // in `window_routing::emit_routed` reads this.
            app.manage(window_routing::WindowDatabaseRegistry::default());

            // Kill the running daemon if its binary is stale (size mismatch vs bundled
            // sidecar). Must run before connect_lazy so the frontend never connects to
            // an outdated daemon. ensure_daemon_running (spawned below) then extracts
            // the fresh binary and restarts via launchd/systemd.
            #[cfg(unix)]
            crate::daemon_setup::kill_stale_daemon_sync();

            // Manage the gRPC client EAGERLY via a lazy channel (connects on first
            // RPC). Previously `manage(GrpcClient)` ran only after the async connect
            // below, so a frontend command issued at startup (e.g. the date page's
            // `get_children_tree`) raced it and got a fatal "state not managed for
            // field `client`", closing the view. With the client
            // managed up front, an early call instead yields a retryable transport
            // error until the daemon is reachable.
            //
            // The channel is held: it does not dial the socket until the start
            // attempt below has found this app's own daemon answering on it,
            // so an early call waits rather than reaching another product's
            // daemon (ADR-084 §4.3). Only the targets that run that start
            // attempt hold it; nothing would end the hold anywhere else.
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            app.manage(crate::services::GrpcClient::connect_lazy_held());
            #[cfg(all(
                any(unix, windows),
                not(any(target_os = "macos", target_os = "linux", target_os = "windows"))
            ))]
            app.manage(crate::services::GrpcClient::connect_lazy());

            // Best-effort update check against the app's update source: on a
            // background task so it never delays startup, and it only emits when a
            // strictly-newer release exists — no event on "up to date" or any
            // failure, so the frontend banner appears solely on a real update.
            // Independent of the daemon path below.
            //
            // When the app crate supplies an installer and automatic updates are
            // on, an update with a package is handed to it instead, and the
            // banner hears from it once the update is staged (`update_install`).
            update_install::set_automatic(
                app.handle(),
                preferences::automatic_updates_enabled(app.handle()),
            );
            {
                let update_app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let status = update_check::check_for_update_for_app(&update_app_handle).await;
                    if status.update_available
                        && !update_install::start_if_automatic(&update_app_handle, &status)
                    {
                        window_routing::emit_routed(
                            &update_app_handle,
                            update_check::UPDATE_AVAILABLE_EVENT,
                            &status,
                            None,
                        );
                    }
                });
            }

            // Spawn async task to start the daemon (if needed) and wire up the
            // watcher and token stream on the (already-managed) client.
            // setup() is synchronous so we can't block_on here — spawn a task instead.
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            {
                use tauri::Emitter;

                let app_handle = app.handle().clone();
                let session_token = shutdown_token_for_setup.child_token();
                // The parent of every daemon-ready task's own shutdown token.
                let extension_shutdown = shutdown_token_for_setup.child_token();
                #[cfg(windows)]
                let log_rotation_token = shutdown_token_for_setup.child_token();

                tauri::async_runtime::spawn(async move {
                    // Ensure nodespaced service is installed and running (launchd on macOS,
                    // systemd on Linux). Signal the frontend to hold off on gRPC calls
                    // until the daemon is ready, then report how the start went.
                    window_routing::emit_routed(&app_handle, "daemon-status", "starting", None);

                    // The daemon looks for its embedding model only when it
                    // starts, so the bundled copy goes in place first.
                    bundled_model::provision_bundled_model(&app_handle).await;

                    // The start attempt also ends the hold on the managed
                    // client's channel, once it knows which daemon answers.
                    daemon_setup::start_daemon_and_report(&app_handle).await;

                    // Windows only: periodically re-check the live daemon log files for
                    // the rest of this app session and restart nodespaced to rotate them
                    // once they cross the size threshold — `ensure_daemon_running` above
                    // only checks once, at this (re)spawn. On macOS/Linux the daemon
                    // rotates its own stdio log. Independent of daemon-startup success
                    // above: even a daemon that isn't healthy yet may become so later,
                    // and the watcher's own health check gates whether it ever acts.
                    #[cfg(windows)]
                    daemon_setup::spawn_log_rotation_watcher(
                        app_handle.clone(),
                        log_rotation_token,
                    );

                    // Install the NodeSpace skill into detected agents. A no-op while
                    // ~/.nodespace/setup.json records an install of the bundled package,
                    // so it runs again when an upgrade changes the package, and skipped
                    // while it records that the user removed the skill.
                    {
                        use crate::skill_setup;
                        // WARN logging (once per new failure, DEBUG on repeats) happens
                        // inside install_skill itself — see its module docs. Emitting to
                        // the frontend only happens here: this is the one fire-and-forget
                        // call site with no other way to reach the user (the onboarding/
                        // manual-retry commands already return their result synchronously
                        // to an awaiting caller, so emitting there too would show the same
                        // failure twice).
                        let result = skill_setup::install_skill_on_launch(&app_handle).await;
                        if result.success {
                            if !result.agents_installed.is_empty() {
                                tracing::info!(
                                    "NodeSpace skill installed into: {:?}",
                                    result.agents_installed
                                );
                            }
                            if let Some(warning) = result.cli_warning {
                                tracing::warn!("{}", warning);
                                window_routing::emit_routed(
                                    &app_handle,
                                    "skill:cli-missing",
                                    serde_json::json!({ "warning": warning }),
                                    None,
                                );
                            }
                        } else if result.failure_is_new {
                            if let Some(error) = result.error {
                                window_routing::emit_routed(
                                    &app_handle,
                                    "skill:install-failed",
                                    serde_json::json!({ "error": error }),
                                    None,
                                );
                            }
                        }
                    }

                    // The gRPC client is already managed (lazy) above. Fetch it and
                    // wire the watcher and token stream; the underlying channel
                    // connects on first use.
                    use tauri::Manager;
                    let grpc_client = (*app_handle.state::<crate::services::GrpcClient>()).clone();
                    // Cloned here because the token stream subscription below takes
                    // `grpc_client` by value.
                    let grpc_for_extensions = grpc_client.clone();
                    let data_plane_client = grpc_client.clone();
                    // The watcher rides the shared client so its WatchNodes stream
                    // targets the active database and re-subscribes on switch (ADR-053).
                    watcher::spawn(app_handle.clone(), grpc_client.clone(), session_token);
                    // Subscribe to token stream for ai-chat node inference events.
                    commands::local_agent::start_token_stream_subscription(
                        app_handle.clone(),
                        grpc_client,
                    );

                    // The daemon start attempt is over and the watcher and token
                    // stream are wired, so extensions' daemon-ready tasks can start.
                    // They are spawned, never awaited: nothing below waits on them.
                    extensions::spawn_daemon_ready_tasks(
                        &app_handle,
                        grpc_for_extensions,
                        &extension_shutdown,
                    );

                    // Re-establish the "daemon unreachable" signal lost when the
                    // eager lazy client replaced the connect()-or-emit path. The lazy
                    // channel never fails at startup, so a genuinely-down daemon would
                    // otherwise leave the UI silently empty. Once the startup work
                    // above is done, check the daemon socket the same way
                    // `check_daemon_status` does and emit `not_running` so app-shell
                    // shows its error banner + retry. `Starting` is transient — only
                    // `NotRunning` trips the banner. A socket another daemon holds
                    // counts as unreachable without a probe: the startup already
                    // reported it, and the frontend is not told to load from that
                    // daemon.
                    let socket_reachable = crate::coexistence::other_daemon().is_none() && {
                        use daemon_setup::{check_daemon_socket, DaemonStatus};
                        // Probe the SAME socket the gRPC client dials (honors
                        // NODESPACED_SOCKET), not the hardcoded default — else a
                        // socket override falsely reports the daemon down.
                        let socket_path = crate::services::grpc_client::resolve_socket_path();
                        if matches!(
                            check_daemon_socket(socket_path.as_path()).await,
                            DaemonStatus::NotRunning
                        ) {
                            tracing::error!("nodespaced unreachable after startup");
                            window_routing::emit_routed(
                                &app_handle,
                                "daemon-status",
                                incompatible_database::daemon_down_status(),
                                None,
                            );
                            false
                        } else {
                            true
                        }
                    };

                    // A reachable socket only proves something accepts connections.
                    // Tell the frontend once the daemon answers a real gRPC round
                    // trip, so it reloads whatever it could not load before then.
                    {
                        use crate::services::{DataPlaneRoundTrip, DATA_PLANE_PROBE_TIMEOUT};
                        let outcome = if socket_reachable {
                            Some(
                                data_plane_client
                                    .data_plane_round_trip(DATA_PLANE_PROBE_TIMEOUT)
                                    .await,
                            )
                        } else {
                            None
                        };
                        if outcome == Some(DataPlaneRoundTrip::Answered) {
                            match app_handle.emit(DATA_PLANE_READY_EVENT, ()) {
                                Ok(()) => tracing::info!(
                                    event = DATA_PLANE_READY_EVENT,
                                    "daemon data plane answered after startup"
                                ),
                                Err(e) => tracing::warn!(
                                    error = %e,
                                    event = DATA_PLANE_READY_EVENT,
                                    "failed to emit the data-plane-ready event"
                                ),
                            }
                        } else {
                            tracing::warn!(
                                ?outcome,
                                event = DATA_PLANE_READY_EVENT,
                                "daemon data plane not answering after startup; not emitting"
                            );
                        }
                    }
                });
            }

            // Streaming task registry for PTY session cancellation
            app.manage(commands::agent_session::StreamingTaskRegistry::default());

            Ok(())
        })
        .on_menu_event(|app, event| {
            let toggle_sidebar_id = MenuId::new("toggle_sidebar");
            let toggle_status_bar_id = MenuId::new("toggle_status_bar");
            let quit_id = MenuId::new("quit");
            let import_folder_id = MenuId::new("import_folder");
            let open_settings_id = MenuId::new("open_settings");
            let open_integrations_id = MenuId::new("open_integrations");

            if *event.id() == toggle_sidebar_id {
                // Route to the focused window (none of these menu events are
                // database-scoped — see `window_routing`).
                window_routing::emit_routed(app, "menu-toggle-sidebar", (), None);
                tracing::info!("Sidebar toggle requested from menu");
            } else if *event.id() == toggle_status_bar_id {
                window_routing::emit_routed(app, "menu-toggle-status-bar", (), None);
                tracing::info!("Status bar toggle requested from menu");
            } else if *event.id() == import_folder_id {
                window_routing::emit_routed(app, "menu-import-folder", (), None);
                tracing::info!("Import folder requested from menu");
            } else if *event.id() == open_settings_id {
                window_routing::emit_routed(app, "menu-open-settings", (), None);
            } else if *event.id() == open_integrations_id {
                window_routing::emit_routed(app, "menu-open-integrations", (), None);
            } else if *event.id() == quit_id {
                initiate_app_quit(app);
            }
        })
        .invoke_handler(tauri::generate_handler![
            frontend_log_enabled,
            frontend_log,
            check_daemon_status,
            incompatible_database::get_incompatible_database,
            incompatible_database::reset_incompatible_database,
            incompatible_database::retry_database_upgrade,
            incompatible_database::get_database_upgrade,
            incompatible_database::get_upgrade_failure_report,
            coexistence::get_other_daemon,
            coexistence::retry_daemon_start,
            coexistence::foreign_machine_wide_registration,
            take_pending_tray_database_selection,
            deep_link::take_pending_deep_link,
            window_routing::pin_window_database,
            update_check::check_for_update_command,
            update_install::update_install_state_command,
            update_install::apply_update_command,
            update_install::set_automatic_updates_command,
            commands::remote_image::fetch_remote_image,
            commands::conflicts::list_conflicts,
            commands::conflicts::conflicts_for_node,
            commands::conflicts::resolve_conflict,
            commands::conflicts::merge_nodes,
            commands::conflicts::preview_merge,
            commands::seed_updates::list_pending_seed_updates,
            commands::seed_updates::get_pending_seed_update,
            commands::seed_updates::resolve_pending_seed_update,
            commands::embeddings::generate_root_embedding,
            commands::embeddings::search_roots,
            commands::embeddings::update_root_embedding,
            commands::embeddings::batch_generate_embeddings,
            commands::embeddings::on_root_closed,
            commands::embeddings::on_root_idle,
            commands::embeddings::sync_embeddings,
            commands::embeddings::get_stale_root_count,
            commands::nodes::create_node,
            commands::nodes::create_node_mention,
            commands::nodes::get_node,
            commands::nodes::find_duplicate,
            commands::nodes::probe_and_recover_channel,
            commands::nodes::update_node,
            commands::nodes::move_node,
            commands::nodes::move_children_to_parent,
            commands::nodes::reorder_node,
            commands::nodes::delete_node,
            commands::nodes::get_children,
            commands::nodes::get_children_tree,
            commands::nodes::query_nodes_simple,
            commands::nodes::execute_query,
            commands::nodes::count_query,
            commands::nodes::mention_autocomplete,
            commands::nodes::get_outgoing_mentions,
            commands::nodes::get_incoming_mentions,
            commands::nodes::get_mentioning_roots,
            commands::comments::get_root_comments,
            commands::comments::create_comment,
            commands::comments::get_highlights,
            commands::comments::reply_to_comment,
            commands::comments::edit_comment,
            commands::comments::delete_comment,
            commands::comments::delete_merged_node,
            commands::comments::get_comment_target,
            commands::nodes::get_parent,
            commands::nodes::get_node_relationships,
            commands::nodes::create_relationship,
            commands::nodes::delete_relationship,
            commands::nodes::update_relationship_properties,
            commands::nodes::delete_node_mention,
            commands::nodes::update_task_node,
            commands::nodes::update_issue_node,
            commands::nodes::update_person_node,
            commands::nodes::update_project_node,
            commands::nodes::update_software_project_node,
            commands::nodes::update_spec_node,
            commands::nodes::update_decision_node,
            commands::nodes::update_query_node,
            commands::nodes::update_play_node,
            commands::nodes::update_collection_node,
            commands::nodes::update_skill_node,
            commands::nodes::update_database_settings_node,
            // Collection commands (browsing and management UI)
            commands::collections::get_all_collections,
            commands::collections::get_collection_members,
            commands::collections::get_collection_members_recursive,
            commands::collections::get_node_collections,
            commands::collections::add_node_to_collection,
            commands::collections::add_node_to_collection_path,
            commands::collections::remove_node_from_collection,
            commands::collections::find_collection_by_path,
            commands::collections::get_collection_by_name,
            commands::collections::create_collection,
            commands::collections::rename_collection,
            commands::collections::delete_collection,
            // Schema read commands (mutation commands removed, not used by UI)
            commands::schemas::get_all_schemas,
            commands::schemas::get_schema_definition,
            // File import commands for bulk markdown import
            commands::import::import_markdown_file,
            commands::import::import_markdown_files,
            commands::import::import_markdown_directory,
            // Settings commands
            commands::settings::get_settings,
            commands::settings::update_display_settings,
            commands::settings::windows_autorun_present,
            commands::settings::remove_windows_autorun,
            // Local database registry commands (ADR-053)
            commands::database::get_daemon_version,
            commands::database::list_databases,
            commands::database::create_database,
            commands::database::register_database,
            commands::database::set_default_database,
            commands::database::rename_database,
            commands::database::remove_database,
            commands::database::set_active_database,
            commands::database::initial_database_id,
            commands::database::take_upgrade_notice,
            commands::database::list_database_backups,
            commands::database::delete_database_backup,
            commands::database::get_database_upgrade_failure,
            commands::database::retry_database_upgrade_of,
            // Local agent commands
            commands::local_agent::local_agent_status,
            commands::local_agent::local_agent_cancel_turn,
            commands::local_agent::local_agent_answer_confirmation,
            commands::local_agent::local_agent_open_bound_chat,
            commands::local_agent::ensure_model_ready,
            commands::local_agent::list_local_models,
            // Chat model management commands
            commands::chat_models::chat_model_list,
            commands::chat_models::chat_model_recommended,
            commands::chat_models::chat_model_download,
            commands::chat_models::chat_model_cancel_download,
            commands::chat_models::chat_model_delete,
            commands::chat_models::chat_model_load,
            commands::chat_models::chat_model_unload,
            commands::chat_models::get_system_ram_gb,
            // PTY agent session commands
            commands::agent_session::launch_session,
            commands::agent_session::stream_output,
            commands::agent_session::stop_stream_output,
            commands::agent_session::write_input,
            commands::agent_session::resize_terminal,
            commands::agent_session::terminate_session,
            commands::agent_session::list_sessions,
            commands::agent_session::check_agent_availability,
            commands::agent_session::start_acp_session,
            commands::agent_session::send_acp_prompt,
            commands::agent_session::cancel_acp_turn,
            commands::agent_session::answer_acp_permission,
            commands::agent_session::end_acp_session,
            commands::agent_session::stream_acp_session,
            commands::agent_session::stop_acp_state_stream,
            commands::agent_session::check_acp_agents,
            // First-launch onboarding wizard + Settings integrations panel
            commands::onboarding::check_onboarding_status,
            commands::onboarding::detect_agents,
            commands::onboarding::configure_path,
            commands::onboarding::remove_from_path,
            commands::onboarding::configure_skill,
            commands::onboarding::complete_onboarding,
            commands::onboarding::install_skill,
            commands::onboarding::remove_skill,
            commands::onboarding::get_skill_setup_status,
            commands::onboarding::get_integrations_status,
            // Local identity (ADR-037)
            commands::onboarding::get_local_identity,
            commands::onboarding::set_local_identity,
            commands::onboarding::get_identity_prefill,
            commands::onboarding::should_prompt_identity_backfill,
            commands::onboarding::dismiss_identity_backfill_prompt,
            // Desktop MCP clients (Claude Desktop)
            commands::onboarding::get_desktop_clients,
            commands::onboarding::connect_desktop_client,
            commands::onboarding::disconnect_desktop_client,
            commands::onboarding::decline_desktop_clients,
        ])
        .build(context)
        .expect("error while building tauri application");

    // Run with event handler for graceful shutdown. Routing lives in
    // `handle_run_event` (module-level, not inlined here) so it can be
    // exercised directly against `tauri::test`'s MockRuntime without a real
    // window — see `shutdown_tests`.
    app.run(move |app_handle, event| handle_run_event(app_handle, &event));
}

/// Route one `RunEvent` to the right shutdown action.
///
/// `WindowEvent::CloseRequested` deliberately does NOT call
/// [`graceful_shutdown`]. Tauri fires it the instant the OS asks to close a
/// window — before the frontend (`app-initialization.ts`'s
/// `onCloseRequested`) has had any chance to decide whether to veto it and
/// flush pending writes first. Whenever a frontend listener is registered
/// for that event, which ours always is, Tauri's own manager holds the
/// window open pending that decision regardless of what the listener
/// ultimately does (confirmed against the `tauri` 2.11 source —
/// `manager/window.rs`'s `on_window_event` calls `api.prevent_close()`
/// unconditionally whenever `has_js_listener` is true, before the frontend
/// callback has even run). The window only actually closes once the
/// frontend explicitly calls `currentWindow.destroy()` — immediately when
/// there's nothing to flush, or after `flushAllPending()` resolves (that
/// call self-bounds to 5s, so this never waits unboundedly). `destroy()`
/// bypasses `CloseRequested` entirely and is what drives `ExitRequested`
/// then `Exit`, so gating `graceful_shutdown` on those two instead means it
/// can only run once the flush has already finished or hit its own timeout —
/// never mid-flush, and never before a vetoed close's later retry.
///
/// A single-window assumption is baked into this today (one `ShutdownToken`
/// per app). Window-per-database work will need a per-window token instead —
/// not built here, see `ShutdownToken::shutdown_started`'s doc comment for
/// why the one-shot guard already lives somewhere that scales to that.
fn handle_run_event<R: tauri::Runtime>(app_handle: &tauri::AppHandle<R>, event: &tauri::RunEvent) {
    use tauri::Manager;

    match event {
        tauri::RunEvent::WindowEvent {
            label,
            event: tauri::WindowEvent::CloseRequested { .. },
            ..
        } => {
            tracing::debug!(
                "Window '{}' close requested — deferring shutdown to ExitRequested/Exit so a \
                 frontend flush-before-close veto isn't cut short",
                label
            );
        }
        tauri::RunEvent::WindowEvent {
            label,
            event: tauri::WindowEvent::Destroyed,
            ..
        } => {
            // Drop the window's pin so a later event never routes to a label
            // nothing is listening on, or to a different, newer window that
            // happens to reuse the same label (see `WindowDatabaseRegistry::unpin`).
            if let Some(registry) = app_handle.try_state::<window_routing::WindowDatabaseRegistry>()
            {
                registry.unpin(label);
            }
        }
        tauri::RunEvent::WindowEvent {
            label,
            event: tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_),
            ..
        } => {
            persist_window_geometry(app_handle, label);
        }
        #[cfg(target_os = "macos")]
        tauri::RunEvent::Ready => {
            let app = app_handle.clone();
            terminate_hook::install(std::sync::Arc::new(move || {
                update_install::note_quit_reason(&app, update_install::QuitReason::System);
                quit_if_window_open(&app)
            }));
        }
        tauri::RunEvent::ExitRequested { code, .. } => {
            tracing::info!(
                "App exit requested (code: {:?}), performing graceful shutdown...",
                code
            );
            graceful_shutdown(app_handle);
        }
        tauri::RunEvent::Exit => {
            // Safety net in case ExitRequested was ever skipped — cancel()
            // and graceful_shutdown's guard are both idempotent, so this is
            // a no-op on the (expected) common path where ExitRequested
            // already ran it.
            tracing::info!("App exiting, ensuring shutdown signal sent...");
            graceful_shutdown(app_handle);
        }
        _ => {}
    }
}

/// Best-effort persist `label`'s current content size + frame position,
/// keyed by the database it is pinned to. Re-queries the window live rather
/// than threading the `Resized`/`Moved` event's own payload through, since
/// either event alone only carries half the geometry (size XOR position) —
/// querying both fresh avoids reasoning about stitching a partial update
/// onto stale state. No-ops (nothing to key the save by) for a window that
/// hasn't pinned a database yet — the bootstrap window, in the brief window
/// between being shown and the frontend's first `pin_window_database` call.
///
/// Captures `inner_size()`, NOT `outer_size()` — [`window_routing::
/// pin_window_database`]'s restore path applies the saved width/height via
/// `WebviewWindow::set_size`, which `tauri-runtime-wry` dispatches as
/// `WindowMessage::SetSize` -> `Window::set_inner_size` (confirmed against
/// the vendored source). Saving the outer (decoration-inclusive) size here
/// while the restore path applies it as an inner size would inflate the
/// window by the decoration height on every restore, and the `Resized`
/// event that restore itself triggers would persist the inflated value,
/// compounding the error on every subsequent boot/switch. Position has no
/// such mismatch — `set_position` dispatches to `Window::set_outer_position`
/// — so `outer_position()` is captured and restored unchanged.
fn persist_window_geometry<R: tauri::Runtime>(app_handle: &tauri::AppHandle<R>, label: &str) {
    use tauri::Manager;

    let Some(registry) = app_handle.try_state::<window_routing::WindowDatabaseRegistry>() else {
        return;
    };
    let Some(database_id) = registry.database_for_window(label) else {
        return;
    };
    let Some(window) = app_handle.get_webview_window(label) else {
        return;
    };
    // A minimized window reports a degenerate client area and an off-screen
    // position (Windows: 0x0 at -32000,-32000); saving that would overwrite
    // the last good geometry.
    let minimized = window.is_minimized().unwrap_or(false);
    let (Ok(size), Ok(position)) = (window.inner_size(), window.outer_position()) else {
        return;
    };

    let geometry = window_state::WindowGeometry {
        width: size.width,
        height: size.height,
        x: position.x,
        y: position.y,
    };
    if !window_state::should_persist_geometry(minimized, &geometry) {
        return;
    }
    let app_handle = app_handle.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = window_state::save_geometry(&app_handle, &database_id, geometry).await {
            tracing::warn!(error = %e, "failed to persist window geometry");
        }
    });
}

/// Pins the fix for the outer-vs-inner size mismatch at the call
/// site itself, since it cannot be exercised behaviorally: `tauri::test::
/// MockRuntime` — the only window-backed test double available in this
/// workspace (no real display in CI/this environment) — stubs both
/// `inner_size()` and `outer_size()` to the identical `PhysicalSize { 0, 0
/// }`, so a black-box unit test through `persist_window_geometry` cannot
/// distinguish which accessor actually ran; a real OS window is the only
/// thing that would report them differently. Saving `outer_size()` (the
/// original bug) while the restore path in `window_routing::
/// pin_window_database` applies the saved width/height via `set_size` —
/// which dispatches to `Window::set_inner_size`, confirmed against the
/// vendored `tauri-runtime-wry` source — inflates the window by the
/// decoration height on every restore, compounding on every subsequent
/// boot/switch since the restore's own `Resized` event re-persists the
/// inflated value.
#[cfg(test)]
mod window_geometry_capture_tests {
    #[test]
    fn persist_window_geometry_captures_inner_size_not_outer_size_for_width_and_height() {
        let source = include_str!("lib.rs");
        let start = source
            .find("fn persist_window_geometry")
            .expect("persist_window_geometry not found in lib.rs");
        let end = source[start..]
            .find("fn graceful_shutdown")
            .map(|offset| start + offset)
            .expect("graceful_shutdown not found after persist_window_geometry in lib.rs");
        let function_source = &source[start..end];

        assert!(
            function_source.contains("window.inner_size()"),
            "persist_window_geometry must capture width/height via window.inner_size() — \
             the restore path (set_size) applies the saved value as an inner size"
        );
        assert!(
            !function_source.contains("window.outer_size()"),
            "persist_window_geometry must NOT capture width/height via window.outer_size() — \
             saving the outer (decoration-inclusive) size while the restore path applies it as \
             an inner size inflates the window by the decoration height on every restore"
        );
        // Position is the other half of the round trip and must stay outer on
        // both sides (set_position -> Window::set_outer_position) — pinned here
        // too so a well-intentioned future "fix" doesn't flip position to inner
        // by the same mistaken symmetry reasoning that caused the width/height bug above.
        assert!(
            function_source.contains("window.outer_position()"),
            "persist_window_geometry must capture x/y via window.outer_position() — the \
             restore path (set_position) applies the saved value as an outer position"
        );
    }
}

/// Perform graceful shutdown of the UI: cancel background tasks and remove
/// the UI pid file that setup wrote, at the path held in its
/// [`daemon_setup::UiPidFile`] state (an app with no such state removes
/// nothing). The daemon is deliberately left running: the window is a
/// client of the service, not its owner, so a window close (Cmd+Q, the red
/// traffic-light button, or any other path that reaches this point) must not
/// take the CLI and agent skills away. The tray's "Quit" is the one way to
/// stop the daemon (it also asks this process to close, see
/// [`listen_for_quit_signal`]).
///
/// Guarded by [`ShutdownToken::begin_shutdown_once`] so the sequence runs
/// exactly once per token even though `ExitRequested` and `Exit` can both
/// drive it for the same exit (see `handle_run_event`).
///
/// Only ever reached once a close has actually gone through -- never from a
/// vetoed `CloseRequested` (`handle_run_event` deliberately does not call
/// this from that event) -- so a frontend veto to flush unsaved writes never
/// also takes the daemon down out from under it.
///
/// No blocking sleep here: the previous 200ms `std::thread::sleep` ran on
/// the Tauri event-loop thread — the same thread that services the webview —
/// which stalls the UI at exactly the moment a flush needs to make progress.
/// It also couldn't have helped the background tasks it was meant to give
/// time to: they run on the async runtime's own worker threads and react to
/// `cancel()` independently of how long this thread blocks afterward.
pub(crate) fn graceful_shutdown<R: tauri::Runtime>(app_handle: &tauri::AppHandle<R>) {
    use tauri::Manager;

    let Some(shutdown_token) = app_handle.try_state::<ShutdownToken>() else {
        return;
    };

    if !shutdown_token.begin_shutdown_once() {
        tracing::debug!("Graceful shutdown already in progress, skipping duplicate call");
        return;
    }

    shutdown_token.cancel();

    // Cancel an update download, and apply a staged update (`update_install`).
    // The window has flushed and closed by now; the installer starts what
    // outlives this process and returns, within a bound.
    update_install::on_quit(app_handle);

    #[cfg(unix)]
    if let Some(pid_file) = app_handle.try_state::<daemon_setup::UiPidFile>() {
        pid_file.remove();
    }

    tracing::info!("Shutdown: complete");
}

/// Pins the "window close leaves the daemon running" contract at the call
/// site itself: stopping a daemon is a real, irreversible action against
/// whatever process holds the socket on the machine `cargo test` runs on, so
/// the suite can't observe it behaviorally. This asserts the *wiring*
/// instead: that `graceful_shutdown`'s body never reaches for a
/// daemon-stopping call, matching
/// `window_geometry_capture_tests`' precedent of a source-text assertion for
/// an effect that can't be exercised directly. Its removal of the UI pid file
/// is exercised for real in `shutdown_tests`.
#[cfg(test)]
mod graceful_shutdown_leaves_daemon_tests {
    #[test]
    fn graceful_shutdown_leaves_the_daemon_running() {
        let source = include_str!("lib.rs");
        let start = source
            .find("pub(crate) fn graceful_shutdown")
            .expect("graceful_shutdown not found in lib.rs");
        // Ends at graceful_shutdown's own closing log line rather than
        // searching for the next function's name -- the latter would also
        // match that same string where it appears inside *this* test
        // module's own source (the `.find(...)` call and assertion message
        // below), silently widening the slice to include this test's own
        // panic message text and making the assertion pass even if the real
        // call in `graceful_shutdown`'s body were deleted.
        let end = source[start..]
            .find("tracing::info!(\"Shutdown: complete\");")
            .map(|offset| start + offset)
            .expect("graceful_shutdown's closing log line not found in lib.rs");
        let function_source = &source[start..end];

        assert!(
            !function_source.contains("libc::kill")
                && !function_source.contains("taskkill")
                && !function_source.contains("stop_daemon"),
            "graceful_shutdown must not stop the daemon: a window close ends the UI only, \
             and the tray's Quit is the one way to stop the service"
        );
    }
}

/// Bounds how long the tray "Quit" item waits for the normal window-close
/// path (`WindowEvent::CloseRequested` -> frontend flush -> `destroy()` ->
/// `ExitRequested` -> `Exit`) before [`arm_quit_watchdog`] forces an
/// unconditional exit instead. The frontend's own flush self-bounds to 5s
/// (`shared-node-store.svelte.ts`'s `flushAllPending`), so this adds a few
/// seconds of margin for the IPC round trip and event propagation on top of
/// that -- generous enough not to cut off a real flush, but still bounded so
/// "Quit" can never hang forever: not for a healthy webview whose close
/// handler never runs, not for a crashed/hung one, and not for a window-less
/// app (every window already closed).
const QUIT_WATCHDOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Spawn a thread that runs `on_timeout` once, after `timeout`, unless
/// `shutdown_token.is_shutdown_started()` is already true by then -- i.e.
/// the normal close path already got the app into its real shutdown
/// sequence (`ExitRequested`/`Exit` fired by any means), making a forced
/// exit redundant. A plain OS thread, not a tokio task, so it still fires
/// even if the webview or the async runtime is the thing that's wedged.
///
/// Mirrors `nodespace-daemon`'s `arm_shutdown_watchdog`; split out with an
/// injectable `on_timeout` for the same reason that one is -- unit-testable
/// without triggering a real process exit.
fn arm_quit_watchdog(
    shutdown_token: ShutdownToken,
    timeout: std::time::Duration,
    on_timeout: impl FnOnce() + Send + 'static,
) {
    std::thread::spawn(move || {
        std::thread::sleep(timeout);
        if !shutdown_token.is_shutdown_started() {
            on_timeout();
        }
    });
}

/// Starts the quit path when there is a window to close and flush, and says
/// whether it did. With no window open there is nothing to flush and the quit
/// path could only wait out its watchdog, so the caller lets the platform exit
/// normally instead.
#[cfg(target_os = "macos")]
fn quit_if_window_open<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> bool {
    if window_routing::resolve_focus_window(app).is_none() {
        return false;
    }
    initiate_app_quit(app);
    true
}

/// Shared body for every path that should fully quit this app through the
/// normal window-close pipeline: the app's own "Quit" menu item / Cmd+Q, and
/// a SIGTERM from the daemon's tray "Quit" (see [`listen_for_quit_signal`]).
///
/// Still starts the normal window-close path when a window exists -- it's
/// what carries the pending-write flush (see `app-initialization.ts`'s
/// `registerTauriCloseHandler`) -- but that path depends on a window
/// existing at all and on its webview being alive enough to run the flush
/// and call `destroy()`. Neither holds if every window is already closed or
/// the webview has crashed/hung, so a bare `window.close()` would otherwise
/// silently do nothing. [`arm_quit_watchdog`] bounds how long this waits
/// before forcing an unconditional exit.
fn initiate_app_quit<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    use tauri::Manager;

    if let Some(window) = window_routing::resolve_focus_window(app) {
        let _ = window.close();
    }
    if let Some(shutdown_token) = app.try_state::<ShutdownToken>() {
        arm_quit_watchdog(
            shutdown_token.inner().clone(),
            QUIT_WATCHDOG_TIMEOUT,
            || {
                tracing::error!(
                    timeout_secs = QUIT_WATCHDOG_TIMEOUT.as_secs(),
                    "Quit did not reach ExitRequested via the normal close path in time -- \
                     forcing exit."
                );
                // `AppHandle::exit` only posts a message onto the native
                // event loop's proxy (confirmed against the vendored
                // `tauri-runtime-wry` source) -- it needs that loop to still
                // be pumping, which is exactly what's in question if the
                // normal path never got here. `std::process::exit` is
                // unconditional regardless of what any thread, including the
                // main one, is doing -- matching `nodespace-daemon`'s
                // `arm_shutdown_watchdog`, which this mirrors.
                std::process::exit(0);
            },
        );
    }
}

/// Listens for SIGTERM -- the signal the daemon's tray "Quit" sends to this
/// process once it verifies this process's pid against the UI binary path
/// (see `daemon_setup::write_own_ui_pid_file` and `nodespace-daemon`'s
/// `tray::signal_ui_to_quit`) -- and, on receipt, routes it through
/// [`initiate_app_quit`]: the exact same window-close path the app's own
/// Quit menu item and Cmd+Q already use, so a pending unsaved-work flush
/// veto (see `handle_run_event`'s doc comment) is still respected instead of
/// the window being torn down out from under it.
///
/// Runs for the life of the app; exits on its own once the process does.
#[cfg(unix)]
async fn listen_for_quit_signal<R: tauri::Runtime>(app_handle: tauri::AppHandle<R>) {
    use tokio::signal::unix::{signal, SignalKind};

    let mut sigterm = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "failed to install SIGTERM handler; Tray Quit will not be able to close this window"
            );
            return;
        }
    };
    // One-shot: once a SIGTERM is handled the app is already on its way out
    // via `initiate_app_quit`, so there is nothing meaningful left to listen
    // for afterward.
    sigterm.recv().await;
    tracing::info!("SIGTERM received (Tray Quit) — closing window");
    update_install::note_quit_reason(&app_handle, update_install::QuitReason::Signal);
    initiate_app_quit(&app_handle);
}

#[cfg(all(test, target_os = "macos"))]
mod quit_without_window_tests {
    use super::quit_if_window_open;

    #[test]
    fn no_quit_is_started_when_no_window_is_open() {
        let app = tauri::test::mock_app();
        assert!(!quit_if_window_open(app.handle()));
    }
}

#[cfg(test)]
mod relaunch_tests {
    use super::parse_relaunch_database_arg;

    #[test]
    fn parses_database_id_from_argv() {
        let argv = vec![
            "/path/to/nodespace-app".to_string(),
            "--database".to_string(),
            "db-123".to_string(),
        ];
        assert_eq!(
            parse_relaunch_database_arg(&argv),
            Some("db-123".to_string())
        );
    }

    #[test]
    fn returns_none_without_the_flag() {
        let argv = vec!["/path/to/nodespace-app".to_string()];
        assert_eq!(parse_relaunch_database_arg(&argv), None);
    }

    #[test]
    fn returns_none_when_the_flag_has_no_value() {
        let argv = vec![
            "/path/to/nodespace-app".to_string(),
            "--database".to_string(),
        ];
        assert_eq!(parse_relaunch_database_arg(&argv), None);
    }

    #[test]
    fn returns_none_for_a_blank_value() {
        let argv = vec![
            "/path/to/nodespace-app".to_string(),
            "--database".to_string(),
            "   ".to_string(),
        ];
        assert_eq!(parse_relaunch_database_arg(&argv), None);
    }

    /// A flag value that happens to look like another flag is still just a
    /// value — parsing is positional (whatever follows `--database`), not a
    /// search for the next `--`-prefixed token.
    #[test]
    fn takes_the_very_next_token_even_if_flag_shaped() {
        let argv = vec![
            "/path/to/nodespace-app".to_string(),
            "--database".to_string(),
            "--not-actually-a-flag".to_string(),
        ];
        assert_eq!(
            parse_relaunch_database_arg(&argv),
            Some("--not-actually-a-flag".to_string())
        );
    }

    /// Both halves of the pull-based-fallback contract live in ONE test:
    /// `PENDING_TRAY_DATABASE_SELECTION` is a process-wide `static`, so
    /// separate tests touching it would race under the default parallel
    /// test runner and flake (mirrors `resolve_ui_binary_honors_env_var` in
    /// the daemon crate's tray tests, which does the same for its own
    /// process-wide env var). Covers: a relaunch with no window to focus at
    /// all (every window closed while the app kept running in the tray)
    /// must not panic, AND must still stash the requested database — the
    /// early return must not skip stashing, since a window created later
    /// still needs to pull it; a plain relaunch (no `--database` — the
    /// "Open NodeSpace" case) stashes nothing, so an unrelated later pull
    /// never sees a stale "open nothing in particular" mistaken for a real
    /// request; a relaunch naming a database (with a window to focus)
    /// stashes it (in addition to emitting the live event, not exercised
    /// here — that needs a real listener); a first pull observes it; a
    /// second pull observes nothing (consumed, not re-delivered).
    #[test]
    fn handle_relaunch_pull_based_fallback_stash_and_consume_cycle() {
        // No window exists yet — the early-return branch must still stash
        // before bailing out, not lose the pick.
        let windowless_app = tauri::test::mock_app();
        super::handle_relaunch(
            &windowless_app.handle().clone(),
            &[
                "/path/to/nodespace-app".to_string(),
                "--database".to_string(),
                "x".to_string(),
            ],
        );
        assert_eq!(
            super::take_pending_tray_database_selection(),
            Some("x".to_string()),
            "a relaunch with no window to focus must still stash the requested database"
        );

        let app = tauri::test::mock_app();
        tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("failed to build mock window");
        let handle = app.handle().clone();

        super::handle_relaunch(&handle, &["/path/to/nodespace-app".to_string()]);
        assert_eq!(
            super::take_pending_tray_database_selection(),
            None,
            "a plain relaunch (no --database) must not stash anything"
        );

        super::handle_relaunch(
            &handle,
            &[
                "/path/to/nodespace-app".to_string(),
                "--database".to_string(),
                "db-456".to_string(),
            ],
        );
        assert_eq!(
            super::take_pending_tray_database_selection(),
            Some("db-456".to_string())
        );
        assert_eq!(
            super::take_pending_tray_database_selection(),
            None,
            "a second pull must not re-deliver an already-consumed selection"
        );
    }
}

/// Structural coverage for the pieces inside `run()` (a real Tauri app
/// builder, not exercisable against `tauri::test::MockRuntime`) that can't be
/// driven behaviorally: does the app's own Quit menu item / Cmd+Q route
/// through `initiate_app_quit`, and does app setup actually register the pid
/// file + SIGTERM listener that make the tray's Quit possible. Same source-text-assertion approach as
/// `graceful_shutdown_leaves_daemon_tests` and the pre-existing
/// `window_geometry_capture_tests` above.
#[cfg(test)]
mod quit_wiring_tests {
    #[test]
    fn menu_quit_routes_through_initiate_app_quit() {
        let source = include_str!("lib.rs");
        let marker = source
            .find("== quit_id {")
            .expect("quit_id menu branch not found in lib.rs");
        let window = &source[marker..(marker + 150).min(source.len())];

        assert!(
            window.contains("initiate_app_quit(app)"),
            "the app's own \"Quit\" menu item (and Cmd+Q, which shares its accelerator) must \
             call initiate_app_quit, not duplicate its own window-close logic: {window}"
        );
    }

    #[test]
    fn terminate_requests_from_appkit_route_through_initiate_app_quit() {
        let source = include_str!("lib.rs");
        let start = source
            .find("tauri::RunEvent::Ready =>")
            .expect("Ready arm not found in lib.rs");
        let window = &source[start..(start + 300).min(source.len())];

        assert!(
            window.contains("terminate_hook::install(")
                && window.contains("quit_if_window_open(&app)"),
            "a quit AppKit delivers as terminate: (Dock, logout) must reach the frontend flush \
             through initiate_app_quit: {window}"
        );
    }

    #[test]
    fn setup_writes_the_ui_pid_file_and_listens_for_quit_signal() {
        let source = include_str!("lib.rs");
        let start = source
            .find("app.manage(shutdown_token_for_setup.clone());")
            .expect("shutdown token registration not found in lib.rs");
        let end = source[start..]
            .find("Window <-> database pin registry")
            .map(|offset| start + offset)
            .expect("window_routing registry setup not found after shutdown token registration");
        let setup_slice = &source[start..end];

        assert!(
            setup_slice.contains("daemon_setup::write_own_ui_pid_file()"),
            "app setup must record this process's own pid so the daemon's tray Quit can find \
             and close this window: {setup_slice}"
        );
        assert!(
            setup_slice.contains("app.manage(pid_file)"),
            "app setup must manage the UiPidFile it wrote, or graceful_shutdown finds no \
             pid file to remove: {setup_slice}"
        );
        assert!(
            setup_slice.contains("listen_for_quit_signal(app.handle().clone())"),
            "app setup must start listening for the SIGTERM the daemon's tray Quit sends: \
             {setup_slice}"
        );
    }
}

/// Source-text pins on the order `run` starts the app in. Each one reads `run`
/// and the app build it drives: the text from `pub fn run(` up to the run-event
/// handler. This module sits after that handler, so its own literals are never
/// in range.
#[cfg(test)]
mod run_wiring_tests {
    fn run_source() -> &'static str {
        let source = include_str!("lib.rs");
        let start = source.find("pub fn run(").expect("run not found in lib.rs");
        let end = source[start..]
            .find("fn handle_run_event")
            .map(|offset| start + offset)
            .expect("handle_run_event not found after run in lib.rs");
        &source[start..end]
    }

    fn position(source: &str, needle: &str) -> usize {
        source
            .find(needle)
            .unwrap_or_else(|| panic!("`{needle}` not found in run"))
    }

    #[test]
    fn run_assembles_extensions_after_core_plugins_and_before_setup() {
        let run = run_source();
        let core_plugins = position(run, "register_core_plugins(");
        let assembled = position(run, "let builder = assemble(builder, extensions);");
        let setup = position(run, ".setup(");

        assert!(
            core_plugins < assembled,
            "extension plugins must be registered after every core plugin"
        );
        assert!(
            assembled < setup,
            "extension plugins must be registered before core's setup, so a plugin's own \
             setup runs first and its state exists when core's setup runs"
        );
    }

    #[test]
    fn run_registers_core_plugins_only_through_the_shared_list() {
        let run = run_source();

        assert!(
            !run.contains(".plugin"),
            "run must not register a plugin itself: a plugin added there would be missing \
             from the list that `assemble` protects from extension plugins of the same name. \
             Add it to `extensions::core_plugins` instead"
        );
    }

    #[test]
    fn run_builds_the_config_windows_itself_after_their_capabilities() {
        let run = run_source();
        let taken = position(run, "webview_store::take_windows(context.config_mut());");
        let builder_created = position(run, "tauri::Builder::default()");
        let capability = position(run, "window_capability::add(app)?;");
        let created = position(run, "webview_store::create_windows(");

        assert!(
            taken < builder_created,
            "Tauri creates the config's windows when the app is built, so they must be \
             taken from the config before then"
        );
        assert!(
            capability < created,
            "the windows are built after the capability that grants their IPC calls"
        );
    }

    #[test]
    fn run_sets_the_async_runtime_before_building_the_app() {
        let run = run_source();
        let runtime_built = position(run, "tokio::runtime::Builder::new_multi_thread()");
        let runtime_set = position(run, "tauri::async_runtime::set(");
        let block_on = position(run, "runtime.block_on(");
        let builder_created = position(run, "tauri::Builder::default()");

        assert!(
            runtime_built < runtime_set,
            "the runtime is built before it is set"
        );
        assert!(
            runtime_set < builder_created,
            "Tauri must see the custom runtime before the builder is created"
        );
        assert!(
            runtime_set < block_on,
            "the runtime is set before anything runs inside it"
        );
        assert!(
            run.contains("runtime.block_on(async move { run_app(extensions, context) })"),
            "the app is built and run inside the runtime, so the main thread stays in it"
        );
    }

    #[test]
    fn run_redirects_stdio_before_the_runtime_starts() {
        let run = run_source();
        // The gate is part of the needle: only a Windows release build compiles
        // this call, and dropping `not(debug_assertions)` would move a
        // developer's terminal output into a log file during `tauri dev`.
        let redirect = position(
            run,
            "#[cfg(all(windows, not(debug_assertions)))]\n    \
             daemon_setup::redirect_gui_stdio_to_log_files();",
        );
        let runtime_built = position(run, "tokio::runtime::Builder::new_multi_thread()");

        assert!(
            redirect < runtime_built,
            "stdio is redirected before anything else runs, so no diagnostic is lost"
        );
    }

    #[test]
    fn run_writes_the_windows_release_log_to_the_file_not_the_stdout_slot() {
        let run = run_source();
        // A Start-menu launch leaves the redirected stdout slot unreadable, so
        // the subscriber must own the file; the gate keeps `tauri dev` on its
        // terminal.
        let writer = position(run, ".with_writer(daemon_setup::gui_log_writer())");
        let init = position(run, "tracing_builder.try_init()");
        let gate = run[..writer]
            .rfind("#[cfg(all(windows, not(debug_assertions)))]")
            .expect("the file writer is gated to a Windows release build");

        assert!(
            run[gate..writer].matches("#[cfg(").count() == 1,
            "the writer sits directly under its gate"
        );
        assert!(
            writer < init,
            "the writer is chosen before the subscriber is installed"
        );
        assert!(
            !run.contains(concat!("print", "ln!(")),
            "output through the stdout slot is lost after a Start-menu launch; use tracing"
        );
    }

    #[test]
    fn windows_helper_processes_open_no_console_window() {
        let daemon_setup = include_str!("daemon_setup.rs");
        let skill_setup = include_str!("skill_setup.rs");

        for helper in ["reg", "taskkill"] {
            let spawn = format!("Command::new(\"{helper}\")");
            let hidden =
                format!("hide_console_window(&mut std::process::Command::new(\"{helper}\"))");
            let spawns = daemon_setup.matches(&spawn).count();
            assert!(
                spawns > 0,
                "{helper} is no longer spawned; drop it from this list"
            );
            assert_eq!(
                spawns,
                daemon_setup.matches(&hidden).count(),
                "every {helper} spawn must hide its console window: a GUI process has no \
                 console, so Windows opens (and flashes) one per child"
            );
        }
        // Every command the skill setup builds outside its tests must be
        // followed by the shared helper, within a couple of lines.
        let production = skill_setup
            .split("#[cfg(test)]")
            .next()
            .expect("skill_setup has a non-test part");
        let spawns: Vec<usize> = production
            .match_indices("Command::new(")
            .map(|(at, _)| at)
            .filter(|&at| {
                let line_start = production[..at].rfind('\n').map_or(0, |n| n + 1);
                let commented = production[line_start..at].trim_start().starts_with("//");
                // An absolute Unix path (`/usr/libexec/...`) cannot run on Windows.
                let unix_only = production[at..].starts_with("Command::new(\"/");
                !commented && !unix_only
            })
            .collect();
        assert!(!spawns.is_empty(), "skill_setup no longer spawns anything");
        for at in spawns {
            // Bytes, not a `str` slice: the cut can land inside a multi-byte
            // character of a nearby comment.
            let bytes = production.as_bytes();
            let nearby =
                String::from_utf8_lossy(&bytes[at.saturating_sub(60)..(at + 160).min(bytes.len())]);
            assert!(
                nearby.contains("hide_console_window("),
                "a skill_setup command must hide its console window: {nearby}"
            );
        }
    }

    #[test]
    fn run_installs_the_extension_daemon_profile_before_building_the_app() {
        let run = run_source();
        let installed = position(
            run,
            "daemon_profile::install(extensions.take_daemon_profile());",
        );
        let runtime_built = position(run, "tokio::runtime::Builder::new_multi_thread()");
        let builder_created = position(run, "tauri::Builder::default()");
        let setup = position(run, ".setup(");

        assert!(
            installed < runtime_built,
            "the profile is installed before the runtime exists, so no task can read it first"
        );
        assert!(
            installed < builder_created && installed < setup,
            "the profile is installed before the builder exists: plugin setup and core's \
             setup, whose stale-daemon kill is the first reader, both run after it"
        );
        assert_eq!(
            run.matches("daemon_profile::install(").count(),
            1,
            "run installs the profile exactly once; a second install panics"
        );
    }

    /// The capability is the first thing core's setup does: the frontend's
    /// first IPC call can come as soon as setup returns, and nothing in setup
    /// should run, or fail, before it is in place.
    #[test]
    fn setup_adds_the_window_capability_before_anything_else() {
        let run = run_source();
        let setup_opens = "\n        .setup(move |app| {\n";
        let setup = &run[position(run, setup_opens) + setup_opens.len()..];
        let first_statement = setup
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with("//"))
            .expect("setup has a body");

        assert_eq!(first_statement, "window_capability::add(app)?;");
        assert_eq!(
            run.matches("window_capability::add(").count(),
            1,
            "run adds the window capability exactly once"
        );
    }

    #[test]
    fn run_spawns_daemon_ready_tasks_once_the_watcher_and_token_stream_are_wired() {
        let run = run_source();
        let token_stream = position(run, "start_token_stream_subscription(");
        let spawned = position(run, "spawn_daemon_ready_tasks(");
        let reachability = position(run, "nodespaced unreachable after startup");

        assert!(
            token_stream < spawned,
            "daemon-ready tasks start after the watcher and token stream are wired"
        );
        assert!(
            spawned < reachability,
            "daemon-ready tasks start before the reachability check, which comes after the \
             startup work that can take seconds"
        );

        let call = &run[spawned..];
        let statement = &call[..call.find(';').expect("the call ends in a semicolon")];
        assert!(
            !statement.contains(".await"),
            "daemon-ready tasks are spawned, never awaited: {statement}"
        );
    }

    #[test]
    fn run_emits_data_plane_ready_after_the_reachability_check_once_the_daemon_answers() {
        let run = run_source();
        let reachability = position(run, "nodespaced unreachable after startup");
        let after = &run[reachability..];
        let task_end = after
            .find("StreamingTaskRegistry::default()")
            .expect("the streaming task registry is managed after the startup task");
        let tail = &after[..task_end];

        let round_trip = tail
            .find("data_plane_round_trip(")
            .expect("the daemon is asked for a data-plane round trip after the reachability check");
        let answered_gate = tail
            .find("if outcome == Some(DataPlaneRoundTrip::Answered)")
            .expect("the emit is gated on the round trip being answered, not on any completion");
        let emit = tail
            .find("emit(DATA_PLANE_READY_EVENT")
            .expect("the data-plane-ready event is emitted after the reachability check");

        assert!(
            round_trip < answered_gate && answered_gate < emit,
            "the event is emitted only after the daemon answers the round trip"
        );
        assert_eq!(
            run.matches("emit(DATA_PLANE_READY_EVENT").count(),
            1,
            "each app start emits the data-plane-ready event at most once"
        );
    }

    #[test]
    fn run_derives_the_daemon_ready_shutdown_from_the_shutdown_token() {
        let run = run_source();

        assert!(
            run.contains("let extension_shutdown = shutdown_token_for_setup.child_token();"),
            "the token daemon-ready tasks derive theirs from must be a child of the shutdown \
             token, so quitting cancels them"
        );
        assert!(
            run.contains("&extension_shutdown,"),
            "daemon-ready tasks must be handed that child token"
        );
    }

    #[test]
    fn both_update_checks_read_the_app_update_source() {
        let run = run_source();
        assert!(
            run.contains("update_check::check_for_update_for_app(&update_app_handle)"),
            "the startup update check must read the app's managed update source"
        );

        let update_check = include_str!("update_check.rs");
        let start = update_check
            .find("pub async fn check_for_update_command(")
            .expect("check_for_update_command not found in update_check.rs");
        let command = &update_check[start..];
        let body = &command[..command
            .find("\n}\n")
            .expect("check_for_update_command's body ends")];
        assert!(
            body.contains("check_for_update_for_app(&app)"),
            "the on-demand update check must read the same update source as the startup \
             check: {body}"
        );
    }

    #[test]
    fn both_update_checks_hand_an_update_to_the_installer_before_the_banner() {
        let run = run_source();
        assert!(
            run.contains("update_install::set_automatic(")
                && run.contains("preferences::automatic_updates_enabled(app.handle())"),
            "startup must apply the saved automatic-updates setting before its check"
        );
        assert!(
            run.contains("&& !update_install::start_if_automatic(&update_app_handle, &status)"),
            "the startup check must offer the download banner only when the installer \
             does not take the update"
        );

        let update_check = include_str!("update_check.rs");
        let start = update_check
            .find("pub async fn check_for_update_command(")
            .expect("check_for_update_command not found in update_check.rs");
        let command = &update_check[start..];
        let body = &command[..command
            .find("\n}\n")
            .expect("check_for_update_command's body ends")];
        assert!(
            body.contains("crate::update_install::start_if_automatic(&app, &status)"),
            "the on-demand check must hand a found update to the installer too: {body}"
        );
    }

    #[test]
    fn run_builds_with_the_callers_context() {
        let run = run_source();
        // Built from pieces so this test's own text is not what it finds.
        let macro_name = concat!("generate_", "context!");

        assert!(
            run.contains(".build(context)"),
            "run must build the app with the context its caller passes in"
        );
        assert!(
            !run.contains(macro_name),
            "the macro must expand in the app crate that owns the app's configuration, not in run"
        );
    }
}
