//! Reusable fixtures for ADR-048 Tauri-seam integration tests: a real,
//! headless `nodespaced` with a controlled lifecycle (spawn now, bind the
//! socket whenever the caller lets it), plus a `GrpcClient` connected to it
//! so tests can call the actual `#[tauri::command]` handler functions
//! directly — no webview.
//!
//! `tauri::State<'_, T>` has no public constructor outside Tauri's own IPC
//! machinery (its inner field is private, and there is no `From<&T>` impl —
//! confirmed against the `tauri` 2.11 source). The sanctioned way to get one
//! is `Manager::state::<T>()` after `Manager::manage(state)`, both of which
//! `tauri::test::mock_app()`'s `App<MockRuntime>` implements — and neither
//! needs a `WebviewWindow`. So every test uses `mock_app()` + `.manage(client)`
//! + `.state()` to obtain a real `State<GrpcClient>`, never a hand-built one.
//!
//! This also means the same `app` doubles as the real event bus the
//! optimistic-echo-race test needs (`Emitter`/`Listener`), so there is only
//! one fixture shape, not two.
//!
//! This is its own crate (rather than a `mod support;` duplicated into each
//! `tests/*.rs` integration test binary) so clippy's dead-code lint sees one
//! compilation of these helpers used across every test file, instead of
//! flagging whichever subset any single test binary doesn't happen to call
//! as unused — `-D warnings` in `rust:lint` would otherwise hard-fail on
//! that per-binary view.
//!
//! Running this crate's tests directly with a bare `cargo test -p
//! nodespace-app-lib` uses cargo's default per-binary test concurrency, NOT the
//! `--test-threads=1` the merge gate (`scripts/test-gate.ts`) applies —
//! see that file's comment for why serializing matters here. Prefer `cargo
//! test -p nodespace-app-lib -- --test-threads=1` when iterating locally on more
//! than one test in the same file to avoid the same daemon-spawn contention
//! the gate serializes away.

/// Builds the desktop app's `CreateNodeInput`, the argument of the
/// `create_node` command: a root node appended among its siblings, with empty
/// properties, no collection and no skill comparison, until a setter says
/// otherwise. Every seam test builds its input here, so a new field on the
/// command's input is added in one place.
///
/// (The core operation's `CreateNodeInput` has its own builder, in
/// `nodespace_core::ops::node_ops`; the types share a name and nothing else.)
#[derive(Debug)]
pub struct CreateNodeInputBuilder {
    id: String,
    node_type: String,
    content: String,
    parent_id: Option<String>,
    insert_position: Option<nodespace_app_lib::commands::nodes::InsertPositionInput>,
    properties: serde_json::Value,
    collection_id: Option<String>,
    compare_skills: bool,
}

impl CreateNodeInputBuilder {
    pub fn new(id: impl Into<String>, node_type: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            node_type: node_type.into(),
            content: String::new(),
            parent_id: None,
            insert_position: None,
            properties: serde_json::json!({}),
            collection_id: None,
            compare_skills: false,
        }
    }

    /// A `text` node with content.
    pub fn text(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::new(id, "text").content(content)
    }

    pub fn content(mut self, content: impl Into<String>) -> Self {
        self.content = content.into();
        self
    }

    pub fn parent_id(mut self, parent_id: impl Into<String>) -> Self {
        self.parent_id = Some(parent_id.into());
        self
    }

    /// The parent, set from a value that may be absent.
    pub fn parent_id_opt(mut self, parent_id: Option<String>) -> Self {
        self.parent_id = parent_id;
        self
    }

    pub fn insert_position(
        mut self,
        position: nodespace_app_lib::commands::nodes::InsertPositionInput,
    ) -> Self {
        self.insert_position = Some(position);
        self
    }

    /// The insert position, set from a value that may be absent.
    pub fn insert_position_opt(
        mut self,
        position: Option<nodespace_app_lib::commands::nodes::InsertPositionInput>,
    ) -> Self {
        self.insert_position = position;
        self
    }

    pub fn properties(mut self, properties: serde_json::Value) -> Self {
        self.properties = properties;
        self
    }

    pub fn collection_id(mut self, collection_id: impl Into<String>) -> Self {
        self.collection_id = Some(collection_id.into());
        self
    }

    /// The collection, set from a value that may be absent.
    pub fn collection_id_opt(mut self, collection_id: Option<String>) -> Self {
        self.collection_id = collection_id;
        self
    }

    pub fn compare_skills(mut self, compare: bool) -> Self {
        self.compare_skills = compare;
        self
    }

    pub fn build(self) -> nodespace_app_lib::commands::nodes::CreateNodeInput {
        nodespace_app_lib::commands::nodes::CreateNodeInput {
            id: self.id,
            node_type: self.node_type,
            content: self.content,
            parent_id: self.parent_id,
            insert_position: self.insert_position,
            properties: self.properties,
            collection_id: self.collection_id,
            compare_skills: self.compare_skills,
        }
    }
}

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use nodespace_app_lib::services::GrpcClient;
use nodespace_app_lib::{assemble, AppExtensions};
use tauri::test::MockRuntime;
use tauri::Manager;

/// Default timeout for `TauriTestApp::connect`'s daemon-health wait, shared
/// by every `tests/*.rs` call site instead of each hardcoding its own
/// duplicate literal.
///
/// 60s, not the 30s this used to be: spawning a whole OS process (daemon
/// binary load + socket bind) is CPU-bound work, and within a single
/// `tests/*.rs` binary `#[tokio::test]`s run concurrently by default, so
/// several real daemon spawns can contend for the same cores at once —
/// worse on a machine that also has an unrelated `cargo test` running
/// elsewhere. 30s was tuned for an unloaded machine and had no
/// headroom for that; 60s gives slack without materially raising the
/// wall-clock cost of a clean, unloaded run, since `wait_for_daemon` returns
/// as soon as the socket is healthy rather than sleeping out the full
/// duration. This is a ceiling on the failure case, not an added cost on
/// the success path — a healthy daemon returns in well under a second, so
/// raising this value does not add 60s to every test's typical run time,
/// only to how long a genuinely stuck run takes to fail.
pub const DAEMON_CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// A running headless `nodespaced` pointed at a temp-dir socket and database.
/// Killed on drop so a panicking test never leaks the process.
pub struct SpawnedDaemon {
    child: Child,
    pub socket_path: PathBuf,
    _tmp_dir: tempfile::TempDir,
    captured_log: Arc<std::sync::Mutex<Vec<String>>>,
}

impl SpawnedDaemon {
    /// Spawn a real headless `nodespaced` with its socket at a fresh temp path.
    /// Does NOT wait for the socket to be bound — the daemon binds it only
    /// after finishing startup (embedding model load included), so the
    /// window between spawn and bind is exactly the "not ready" state
    /// readiness checks need to observe.
    pub fn spawn() -> Self {
        let tmp_dir = tempfile::tempdir().expect("create temp dir for daemon fixture");
        let socket_path = tmp_dir.path().join("daemon.sock");
        Self::spawn_with_socket(tmp_dir, socket_path)
    }

    /// Spawn a real headless `nodespaced` with no socket or database override,
    /// so it resolves every path itself the way a launched install does:
    /// `HOME` is `account_home`, and `NODESPACE_HOME` is `redirect` when given
    /// and unset otherwise.
    ///
    /// `socket_path` is where that daemon binds, derived from the state
    /// directory it should resolve (`redirect`, else `account_home`). The model
    /// path is a FIFO nobody writes to, so the daemon reaches "serving" without
    /// loading any model. Does NOT wait for the socket.
    #[cfg(unix)]
    pub fn spawn_in_homes(account_home: &Path, redirect: Option<&Path>) -> Self {
        Self::spawn_in_homes_with_env(account_home, redirect, &[], &[])
    }

    /// Like [`Self::spawn_in_homes`], with extra env overrides (`set_env`) and
    /// removals (`remove_env`) applied to the spawned `nodespaced` child (e.g.
    /// isolating `PATH` and clearing `TERM`/`COLORTERM` to match a launchd
    /// daemon).
    #[cfg(unix)]
    pub fn spawn_in_homes_with_env(
        account_home: &Path,
        redirect: Option<&Path>,
        set_env: &[(&str, &str)],
        remove_env: &[&str],
    ) -> Self {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let tmp_dir = tempfile::tempdir().expect("create temp dir for daemon fixture");
        let fifo = tmp_dir.path().join("model.gguf");
        let c_path = CString::new(fifo.as_os_str().as_bytes()).expect("path has no NUL");
        // SAFETY: `c_path` is a valid NUL-terminated path for the call's duration.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo: {}", std::io::Error::last_os_error());

        let socket_path =
            redirect
                .unwrap_or(account_home)
                .join(nodespace_proto::socket::daemon_socket_relative(cfg!(
                    debug_assertions
                )));

        let binary = resolve_daemon_binary();
        let mut command = Command::new(&binary);
        command
            .env("HOME", account_home)
            .env_remove("NODESPACE_HOME")
            .env_remove("NODESPACED_SOCKET")
            .env_remove("NODESPACED_DB_PATH")
            .env("NODESPACED_MODEL_PATH", &fifo)
            .env(
                "RUST_LOG",
                std::env::var("RUST_LOG").unwrap_or_else(|_| "warn".to_string()),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(redirect) = redirect {
            command.env("NODESPACE_HOME", redirect);
        }
        for key in remove_env {
            command.env_remove(key);
        }
        for (key, value) in set_env {
            command.env(key, value);
        }
        let mut child = command
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {}: {e}", binary.display()));

        end_child_with_parent(&child);

        let captured_log = Arc::new(std::sync::Mutex::new(Vec::new()));
        if let Some(stdout) = child.stdout.take() {
            spawn_drain_thread(stdout, "stdout", false, captured_log.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_drain_thread(stderr, "stderr", false, captured_log.clone());
        }
        Self {
            child,
            socket_path,
            _tmp_dir: tmp_dir,
            captured_log,
        }
    }

    /// Like [`Self::spawn`], with the model file `filename` from the user's
    /// own `~/.nodespace/models/` made available to the daemon. A missing
    /// model FAILS the test with the reason (see [`require_model_file`]); it
    /// never returns early, because a test that returns early is reported as
    /// passed.
    ///
    /// Tests that need a REAL loaded model (ai-chat send, model-download
    /// terminal state) are `#[ignore]`d with a reason, so a default run lists
    /// them as skipped, and a run that selects them on a machine without the
    /// model fails instead of silently kicking off a live multi-gigabyte fetch
    /// from HuggingFace. There is no provisioning step in
    /// `bun install`/`test-gate.ts` for this file.
    ///
    /// The daemon's models directory sits under its isolated `NODESPACE_HOME`,
    /// so the user's model is invisible to it unless linked in. The check and
    /// the link are one operation so they cannot disagree about where the
    /// model is. Only that one file is linked, never the directory: the
    /// embedding model beside it must stay invisible, or every isolated
    /// daemon would load it and start GPU work nobody asked for.
    pub fn spawn_with_user_model(filename: &str) -> Self {
        let home = std::env::home_dir()
            .unwrap_or_else(|| panic!("PREREQUISITE MISSING: no home directory for {filename}"));
        Self::spawn_with_model_from(&home, filename)
    }

    /// [`Self::spawn_with_user_model`] with the home directory named by the
    /// caller, so the missing-model failure can be exercised without touching
    /// the real home.
    pub fn spawn_with_model_from(home: &Path, filename: &str) -> Self {
        let user_model = require_model_file(home, filename);

        let tmp_dir = tempfile::tempdir().expect("create temp dir for daemon fixture");
        let models_dir = tmp_dir.path().join(".nodespace").join("models");
        std::fs::create_dir_all(&models_dir).expect("create the daemon's models directory");
        symlink_file(&user_model, &models_dir.join(filename))
            .expect("link the user's model into the daemon's models directory");

        let socket_path = tmp_dir.path().join("daemon.sock");
        Self::spawn_with_socket(tmp_dir, socket_path)
    }

    /// Like [`Self::spawn`], but with the socket at a caller-chosen path
    /// instead of the standard `<tmp_dir>/daemon.sock` — for tests that need
    /// to control exactly what `NODESPACED_SOCKET` resolves to and where its
    /// directory does or doesn't already exist (e.g. a path the daemon must
    /// create a new owner-only directory for, or one that lands directly in
    /// an already-existing, non-owned directory such as the system temp root).
    /// `NODESPACE_HOME`/the database path are still isolated under `tmp_dir`
    /// regardless of where `socket_path` itself points.
    pub fn spawn_with_socket(tmp_dir: tempfile::TempDir, socket_path: PathBuf) -> Self {
        let db_path = tmp_dir.path().join("db");

        let binary = resolve_daemon_binary();
        tracing::info!(binary = %binary.display(), socket = %socket_path.display(), "spawning nodespaced for readiness test");

        let mut child = Command::new(&binary)
            .env("NODESPACED_SOCKET", &socket_path)
            .env("NODESPACED_DB_PATH", &db_path)
            // Isolate the whole `.nodespace` home under the temp dir so the
            // real user's database registry is never touched by a spawned
            // daemon (ADR-053): without this, the daemon inherits the real HOME
            // and seeds `~/.nodespace/databases.toml` with this temp db path.
            .env("NODESPACE_HOME", tmp_dir.path())
            // Default to `warn`, but let the caller raise it: diagnosing a
            // daemon-side stall from the test side is impossible when the
            // daemon's own `info!` breadcrumbs are filtered out before they
            // reach the drain threads below. Pair with `E2E_VERBOSE=1`, which
            // is what actually echoes the drained lines.
            .env(
                "RUST_LOG",
                std::env::var("RUST_LOG").unwrap_or_else(|_| "warn".to_string()),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {}: {e}", binary.display()));

        end_child_with_parent(&child);

        // MUST drain both pipes continuously: `Stdio::piped()` gives each a
        // small OS pipe buffer (~64KB), and llama.cpp's own stderr logging
        // (Metal kernel compilation alone is dozens of lines per model load,
        // outside the `tracing`/`RUST_LOG` filter entirely) fills that buffer
        // during any test that loads a real model. Once full, the daemon
        // blocks on its next write() call and the whole test hangs forever —
        // this is not hypothetical, it reproduced directly while writing the
        // ai-chat integration test. E2E_VERBOSE prints instead of discarding,
        // matching the TypeScript harness's same-named escape hatch.
        let verbose = std::env::var_os("E2E_VERBOSE").is_some();
        let captured_log = Arc::new(std::sync::Mutex::new(Vec::new()));
        if let Some(stdout) = child.stdout.take() {
            spawn_drain_thread(stdout, "stdout", verbose, captured_log.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_drain_thread(stderr, "stderr", verbose, captured_log.clone());
        }

        Self {
            child,
            socket_path,
            _tmp_dir: tmp_dir,
            captured_log,
        }
    }

    /// The daemon's process id, for tests that check whether it is still running.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Poll the child process's exit status for up to `timeout`, returning
    /// as soon as it has exited rather than sleeping out the whole timeout.
    /// For tests asserting a daemon fails fast on a bad startup config,
    /// instead of hanging or being silently killed once the test's own
    /// timeout elsewhere trips.
    pub fn wait_for_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Some(status);
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Every stdout/stderr line the daemon has printed so far, in the order
    /// each pipe delivered it (stdout/stderr interleaving is not preserved
    /// across the two independent drain threads, but every line from either
    /// stream is included). Lets a test assert on the daemon's own log output
    /// — e.g. that a startup failure named a specific, actionable reason —
    /// without needing `E2E_VERBOSE` to merely echo it.
    pub fn captured_log(&self) -> Vec<String> {
        self.captured_log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Continuously read `pipe` to EOF on a background thread: always appends
/// each line to the shared `captured` buffer (so a test can assert on it
/// afterward), and additionally echoes it to this process's own stderr under
/// `E2E_VERBOSE`. Must run for the daemon's entire lifetime — dropping the
/// thread (not reading to EOF) reintroduces the exact deadlock this exists
/// to prevent (see the comment at the call site).
fn spawn_drain_thread(
    pipe: impl Read + Send + 'static,
    label: &'static str,
    verbose: bool,
    captured: Arc<std::sync::Mutex<Vec<String>>>,
) {
    std::thread::spawn(move || {
        let reader = BufReader::new(pipe);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if verbose {
                eprintln!("[nodespaced {label}] {line}");
            }
            captured
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(line);
        }
    });
}

/// Makes `child` end when this process ends, however it ends. `Drop` covers a
/// normal end and a panic, but a killed test run (a hung run that is stopped)
/// runs no destructors and would leave the daemon running under launchd.
///
/// A small watcher process, which outlives this one, waits for this process
/// and then kills the child. It stops by itself once the child is gone, so a
/// run that finishes normally leaves no watcher behind.
#[cfg(unix)]
fn end_child_with_parent(child: &Child) {
    end_pid_with_pid(std::process::id(), child.id());
}

#[cfg(not(unix))]
fn end_child_with_parent(_child: &Child) {}

/// Kills process `child` once process `parent` is gone, and stops watching when
/// `child` is gone first.
#[cfg(unix)]
fn end_pid_with_pid(parent: u32, child: u32) {
    const WATCHER: &str = r#"while kill -0 "$1" 2>/dev/null; do kill -0 "$2" 2>/dev/null || exit 0; sleep 0.5; done; kill -9 "$2" 2>/dev/null; exit 0"#;
    Command::new("sh")
        .args(["-c", WATCHER, "watcher"])
        .arg(parent.to_string())
        .arg(child.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
        .expect("start the watcher that ends the daemon with its test process");
}

impl Drop for SpawnedDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The ONE process-wide lock for every test in this crate's consumers that
/// mutates the process-global `NODESPACED_SOCKET` env var — whether via
/// `GrpcClient::connect()` (which resolves it internally; there is no
/// per-call socket argument), `GrpcClient::connect_lazy()`, or a raw
/// `EnvGuard::set` for a Tauri command that reads it directly (e.g.
/// `check_daemon_status`). Without this mutex, two
/// `#[tokio::test]`s running concurrently — the default — can interleave
/// their env mutations, so one test's client ends up dialing whichever
/// socket happened to be live at the moment its call actually resolved the
/// env var, not the daemon its own test spawned. Held across `.await`
/// points, so this must be a `tokio::sync::Mutex`, not `std::sync::Mutex`.
///
/// `watcher::run` no longer resolves `NODESPACED_SOCKET` itself — it rides the
/// shared `GrpcClient` channel, which is built from the env var once at
/// `GrpcClient::connect()` time. Tests that spawn the watcher must therefore
/// hold a guard from `hold_connect_mutex_and_socket_env` across the
/// `GrpcClient` connection (and, conservatively, for the watcher's lifetime)
/// so the shared channel dials the daemon the test spawned — see
/// `optimistic_echo_race_test.rs`.
///
/// `pub` so every `tests/*.rs` file that mutates `NODESPACED_SOCKET` shares
/// this ONE lock rather than each defining its own same-purpose mutex under
/// a different name (`daemon_readiness_test.rs` used to define its own
/// `ENV_MUTEX` before this was made shared — harmless in practice, since
/// each `tests/*.rs` file compiles to its own process and the env var is
/// process-local, but a duplicated concept under two names invites a third
/// file inventing a fourth).
pub static CONNECT_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Wait until the daemon's socket is reachable, then connect a real
/// `GrpcClient` to it — the same client type `#[tauri::command]` handlers
/// take as `State<'_, GrpcClient>`. Each call builds an independent
/// `GrpcClient` with its own stable `x-ns-client-id` (ADR-026 C5 extension) —
/// calling `TauriTestApp::connect` twice against the same daemon therefore
/// produces two clients the daemon treats as genuinely different writers, the
/// same as two real desktop windows. See `optimistic_echo_race_test.rs`.
async fn connected_client(daemon: &SpawnedDaemon, timeout: Duration) -> GrpcClient {
    use nodespace_app_lib::daemon_setup::{wait_for_daemon, DaemonStatus};

    let _mutex_guard = CONNECT_MUTEX.lock().await;
    let _env_guard = EnvGuard::set("NODESPACED_SOCKET", &daemon.socket_path);

    let status = wait_for_daemon(&daemon.socket_path, timeout).await;
    assert_eq!(
        status,
        DaemonStatus::Healthy,
        "daemon never became healthy at {}",
        daemon.socket_path.display()
    );

    GrpcClient::connect()
        .await
        .unwrap_or_else(|e| panic!("failed to connect GrpcClient to spawned daemon: {e}"))
}

/// Holds `CONNECT_MUTEX` AND keeps `NODESPACED_SOCKET` set to `daemon`'s
/// socket for as long as the returned guard lives — for tests that spawn
/// `watcher::run`. The watcher rides the shared `GrpcClient` channel (built
/// from the env var at `connect()` time), so keeping the socket env stable
/// across the connection guarantees the channel dials the daemon the test
/// spawned. Drop the returned guard only after the watcher task has been
/// cancelled and joined.
pub async fn hold_connect_mutex_and_socket_env(
    daemon: &SpawnedDaemon,
) -> (tokio::sync::MutexGuard<'static, ()>, EnvGuard) {
    let mutex_guard = CONNECT_MUTEX.lock().await;
    let env_guard = EnvGuard::set("NODESPACED_SOCKET", &daemon.socket_path);
    (mutex_guard, env_guard)
}

/// A `tauri::test::mock_app()` (`MockRuntime`, no webview, no display) with a
/// real `GrpcClient` connected to `daemon` registered as managed state, so
/// tests can obtain `tauri::State<GrpcClient>` the sanctioned way —
/// `Manager::state()` — and call `#[tauri::command]` handler functions
/// directly. Also usable as the real Tauri event bus (`app.emit`/`app.listen`)
/// for tests that need to observe the watcher's forwarded events.
pub struct TauriTestApp {
    pub app: tauri::App<tauri::test::MockRuntime>,
}

impl TauriTestApp {
    /// Build a mock app and connect+manage a `GrpcClient` against `daemon`.
    pub async fn connect(daemon: &SpawnedDaemon, timeout: Duration) -> Self {
        let client = connected_client(daemon, timeout).await;
        let app = tauri::test::mock_app();
        app.manage(client);
        Self { app }
    }

    /// Like [`Self::connect`], but the app is built through [`assemble`] from
    /// `extensions`, the way `run` builds the real one, so the plugins, the
    /// daemon-ready tasks and the channel-rebuilt hooks of `extensions` are in
    /// effect. The mock builder has no core setup, so nothing starts the
    /// daemon-ready tasks: a test calls `spawn_daemon_ready_tasks` itself.
    ///
    /// Takes [`CONNECT_MUTEX`] for the connection, so it must not be called
    /// while the caller holds that mutex.
    pub async fn connect_assembled(
        daemon: &SpawnedDaemon,
        timeout: Duration,
        extensions: AppExtensions<MockRuntime>,
    ) -> Self {
        let client = connected_client(daemon, timeout).await;
        let app = assemble(tauri::test::mock_builder(), extensions)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("the assembled app builds");
        app.manage(client);
        Self { app }
    }

    /// The managed `GrpcClient` as the `State<'_, GrpcClient>` a
    /// `#[tauri::command]` handler expects as its first argument.
    pub fn client_state(&self) -> tauri::State<'_, GrpcClient> {
        self.app.state::<GrpcClient>()
    }

    /// The real `AppHandle` — for commands (e.g. `chat_model_download`,
    /// `local_agent`'s streaming subscriptions) that take `app: AppHandle`
    /// to `emit` progress events, and for tests that `listen` on it.
    pub fn handle(&self) -> tauri::AppHandle<tauri::test::MockRuntime> {
        self.app.handle().clone()
    }
}

/// A mock app that dispatches commands the way the webview does: a command
/// name and a JSON arguments object go through Tauri's own IPC, so Tauri
/// matches the argument names to the handler's parameters and deserializes
/// each one. Use it to send a handler the exact JSON the frontend sends.
///
/// `invoke` blocks the calling thread while the handler runs on Tauri's async
/// runtime, so a test that uses it must run on a multi-thread runtime
/// (`#[tokio::test(flavor = "multi_thread")]`).
pub struct IpcTestApp {
    _app: tauri::App<tauri::test::MockRuntime>,
    webview: tauri::WebviewWindow<tauri::test::MockRuntime>,
}

impl IpcTestApp {
    /// Build a mock app with `handler` (a `tauri::generate_handler!` list) as
    /// its command handler and a `GrpcClient` connected to `daemon` as state.
    pub async fn connect<F>(daemon: &SpawnedDaemon, timeout: Duration, handler: F) -> Self
    where
        F: Fn(tauri::ipc::Invoke<tauri::test::MockRuntime>) -> bool + Send + Sync + 'static,
    {
        let client = connected_client(daemon, timeout).await;
        let app = tauri::test::mock_builder()
            .invoke_handler(handler)
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("the mock app builds");
        app.manage(client);
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("the main window builds");
        Self { _app: app, webview }
    }

    /// Invoke `command` with `args` as the webview's `invoke(command, args)`
    /// does. `Ok` is the command's JSON reply, `Err` its JSON error.
    pub fn invoke(
        &self,
        command: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, serde_json::Value> {
        let url = if cfg!(any(windows, target_os = "android")) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        };
        let request = tauri::webview::InvokeRequest {
            cmd: command.into(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            url: url.parse().expect("a valid URL"),
            body: tauri::ipc::InvokeBody::Json(args),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.to_string(),
        };
        tokio::task::block_in_place(|| tauri::test::get_ipc_response(&self.webview, request)).map(
            |body| {
                body.deserialize::<serde_json::Value>()
                    .expect("a JSON reply")
            },
        )
    }
}

/// Sets an env var and restores its prior value on drop — including on a
/// panicking test, where plain "restore at the end of the function" code
/// never runs. Tests that mutate a process-global env var (like
/// `NODESPACED_SOCKET`) under a shared mutex should hold one of these for
/// the duration, so a failed assertion can't leak the mutated value to
/// whichever test acquires the mutex next.
pub struct EnvGuard {
    key: &'static str,
    prev: Option<std::ffi::OsString>,
}

impl EnvGuard {
    pub fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let prev = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match self.prev.take() {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

/// Links `original` at `link`, a symbolic link to a single file.
fn symlink_file(original: &std::path::Path, link: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(original, link)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(original, link)
    }
}

/// The workspace root, derived from this crate's manifest directory
/// (`packages/desktop-app/app-lib/test-support`). Canonicalised so paths
/// quoted in failure messages read as real locations rather than a chain of
/// `..` segments.
fn workspace_root() -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("..");
    std::fs::canonicalize(&root).unwrap_or(root)
}

/// Crate sources compiled into `nodespaced`. A daemon binary older than the
/// newest file here is not the daemon this checkout describes, so these tests
/// would be asserting on some other build's behaviour.
const DAEMON_SOURCE_DIRS: [&str; 5] = [
    "packages/daemon/src",
    "packages/agent/src",
    "packages/core/src",
    "packages/nlp-engine/src",
    "packages/nodespace-types/src",
];

/// Newest modification time among the `.rs` files under [`DAEMON_SOURCE_DIRS`],
/// with the file that carries it. `None` when none of the directories exist (a
/// partial checkout), which disables the staleness check rather than failing on
/// it.
fn newest_source_mtime(root: &Path) -> Option<(std::time::SystemTime, PathBuf)> {
    fn walk(dir: &Path, newest: &mut Option<(std::time::SystemTime, PathBuf)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                walk(&path, newest);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
                    continue;
                };
                if newest.as_ref().is_none_or(|(t, _)| modified > *t) {
                    *newest = Some((modified, path));
                }
            }
        }
    }

    let mut newest = None;
    for dir in DAEMON_SOURCE_DIRS {
        walk(&root.join(dir), &mut newest);
    }
    newest
}

/// `Err(explanation)` when `binary` is older than the daemon sources under
/// `root` — i.e. it is not a build of this checkout.
///
/// Every binary [`resolve_daemon_binary`] can pick is a git-ignored artifact
/// that nothing in the repo keeps in sync with the checkout: the sidecar under
/// `src-tauri/binaries/` is staged by hand and can be arbitrarily old, and
/// build outputs get copied between checkouts routinely (a fresh worktree has
/// no Rust build cache, so copying them in is the standard shortcut). Cargo's
/// own freshness check is mtime-based, so copied-in artifacts can date *newer*
/// than the sources they supposedly came from and register as up to date — a
/// preceding `cargo build --bin nodespaced` is therefore not on its own a
/// guarantee that the binary matches the checkout.
///
/// Left unchecked, the resulting failure is silent and deeply misleading: an old
/// daemon still speaks the current gRPC surface, so every RPC succeeds and only
/// its *behaviour* is wrong. It surfaces as an inference turn that never
/// produces a reply — a several-minute timeout in a test that then reads as a
/// regression in whatever change is being pushed, rather than as the wrong
/// binary being under test.
///
/// Unknowable inputs (missing binary, no daemon sources at `root`) return `Ok`:
/// this check exists to catch a specific, silent mismatch, not to add a second
/// way for the fixture to refuse to start.
///
/// Unit-tested below against synthetic trees.
pub fn daemon_binary_freshness(binary: &Path, root: &Path) -> Result<(), String> {
    let Ok(binary_mtime) = std::fs::metadata(binary).and_then(|m| m.modified()) else {
        return Ok(());
    };
    let Some((source_mtime, source_path)) = newest_source_mtime(root) else {
        return Ok(());
    };
    if binary_mtime >= source_mtime {
        return Ok(());
    }
    Err(format!(
        "nodespaced at {} is OLDER than {} — it is not a build of this checkout, so these \
         tests would assert on a different daemon's behaviour. Rebuild it with \
         `cargo build --bin nodespaced` — and if this checkout's build artifacts were \
         copied in from elsewhere, delete the stale binary first, since cargo's \
         mtime-based freshness check treats a newly copied artifact as up to date. \
         Or point NODESPACED_TEST_BIN at a current build.",
        binary.display(),
        source_path.display(),
    ))
}

/// The path of the model file `filename` under `home`'s `.nodespace/models/`,
/// or a panic that names what is missing and how to provision it.
///
/// Rust has no runtime "skipped" result: a test that returns early is reported
/// as passed. A missing prerequisite therefore fails the test, with a message
/// beginning `PREREQUISITE MISSING`, and the tests that need it are `#[ignore]`d
/// with a reason so a default run lists them as skipped.
pub fn require_model_file(home: &Path, filename: &str) -> PathBuf {
    let model = home.join(".nodespace").join("models").join(filename);
    assert!(
        model.exists(),
        "PREREQUISITE MISSING: model file {filename} not found at {} - run \
         `target/debug/nodespace model load <model id>` once to provision it, \
         then re-run this test.",
        model.display()
    );
    model
}

/// Resolve the `nodespaced` binary to spawn.
///
/// Checked in order:
///   1. `NODESPACED_TEST_BIN` env override — what `scripts/test-gate.ts` sets
///      to the daemon it builds immediately beforehand.
///   2. `target/debug/nodespaced`, this workspace's own `cargo build --bin
///      nodespaced` output. Preferred over the sidecar because it is the one
///      artifact a developer's own build actually refreshes.
///   3. The triple-suffixed sidecar under `src-tauri/binaries/`, the same
///      path (and naming convention) the TypeScript `DaemonTestHarness`
///      resolves — keeping one binary-provisioning story across both
///      harnesses rather than inventing a second convention.
///
/// None is built automatically; this intentionally mirrors the existing
/// e2e harness rather than adding `nodespace-daemon` as a dev-dependency of
/// this crate; the daemon crate pulls in `nodespace-nlp-engine` (llama.cpp
/// bindgen), which would tax every `cargo test` of this crate to save an
/// occasional manual build step. Whichever is resolved is checked against the
/// daemon's own sources — see [`daemon_binary_freshness`].
fn resolve_daemon_binary() -> PathBuf {
    let root = workspace_root();
    let binary_name = if cfg!(windows) {
        "nodespaced.exe"
    } else {
        "nodespaced"
    };

    let (binary, chosen_via) =
        if let Ok(p) = std::env::var("NODESPACED_TEST_BIN") {
            (PathBuf::from(p), "NODESPACED_TEST_BIN")
        } else {
            let built = root.join("target").join("debug").join(binary_name);
            if built.exists() {
                (built, "target/debug")
            } else {
                let triple = tauri::utils::platform::target_triple()
                    .expect("could not determine host target triple");
                let sidecar = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("..")
                    .join("..")
                    .join("src-tauri")
                    .join("binaries")
                    .join(format!("nodespaced-{triple}"));

                assert!(
                sidecar.exists(),
                "no nodespaced binary found: neither {} nor the sidecar at {} exists. Build one \
                 with `cargo build --bin nodespaced`, or set NODESPACED_TEST_BIN to an existing \
                 binary.",
                root.join("target").join("debug").join(binary_name).display(),
                sidecar.display()
            );

                (sidecar, "src-tauri/binaries sidecar")
            }
        };

    if let Err(explanation) = daemon_binary_freshness(&binary, &root) {
        panic!("{explanation} (resolved via {chosen_via})");
    }
    binary
}

#[cfg(test)]
mod builder_tests {
    use super::CreateNodeInputBuilder;
    use nodespace_app_lib::commands::nodes::{CreateNodeInput, InsertPositionInput};
    use serde_json::json;

    /// The command's input as the frontend sends it, field by field.
    fn from_frontend(value: serde_json::Value) -> CreateNodeInput {
        serde_json::from_value(value).expect("the frontend's JSON is a CreateNodeInput")
    }

    #[test]
    fn a_default_built_input_equals_the_minimal_frontend_message() {
        let built = CreateNodeInputBuilder::text("n1", "hi").build();
        let sent = from_frontend(json!({
            "id": "n1", "nodeType": "text", "content": "hi", "properties": {}
        }));
        assert_eq!(built.id, sent.id);
        assert_eq!(built.node_type, sent.node_type);
        assert_eq!(built.content, sent.content);
        assert_eq!(built.parent_id, sent.parent_id);
        assert!(built.insert_position.is_none() && sent.insert_position.is_none());
        assert_eq!(built.properties, sent.properties);
        assert_eq!(built.collection_id, sent.collection_id);
        assert_eq!(built.compare_skills, sent.compare_skills);
    }

    #[test]
    fn every_setter_reaches_its_field() {
        let built = CreateNodeInputBuilder::new("n2", "task")
            .content("c")
            .parent_id("p")
            .insert_position(InsertPositionInput::Beginning)
            .properties(json!({"a": 1}))
            .collection_id("col")
            .compare_skills(true)
            .build();
        assert_eq!(
            (
                built.id.as_str(),
                built.node_type.as_str(),
                built.content.as_str()
            ),
            ("n2", "task", "c")
        );
        assert_eq!(built.parent_id.as_deref(), Some("p"));
        assert!(matches!(
            built.insert_position,
            Some(InsertPositionInput::Beginning)
        ));
        assert_eq!(built.properties, json!({"a": 1}));
        assert_eq!(built.collection_id.as_deref(), Some("col"));
        assert!(built.compare_skills);
        let absent = CreateNodeInputBuilder::new("n3", "text")
            .parent_id_opt(None)
            .collection_id_opt(None)
            .build();
        assert!(absent.parent_id.is_none() && absent.collection_id.is_none());
    }
}

/// The ADR-048 suite refuses to run against a daemon binary older than this
/// checkout's daemon sources. These cases drive [`daemon_binary_freshness`]
/// against synthetic trees rather than the real workspace: the real answer
/// depends on when the machine last built, which is the thing under test.
#[cfg(test)]
mod freshness_tests {
    use super::daemon_binary_freshness;
    use std::path::Path;
    use std::time::{Duration, SystemTime};


    /// Write `path` (creating parents) and stamp its modification time.
    fn write_at(path: &Path, mtime: SystemTime) {
        std::fs::create_dir_all(path.parent().expect("path must have a parent"))
            .expect("create parent dirs");
        let file = std::fs::File::create(path).expect("create file");
        file.set_modified(mtime).expect("set modification time");
    }

    /// A workspace root with one daemon source file stamped at `source_mtime`.
    fn workspace_with_daemon_source(root: &Path, source_mtime: SystemTime) {
        write_at(&root.join("packages/daemon/src/main.rs"), source_mtime);
    }

    #[test]
    fn a_binary_older_than_the_daemon_sources_is_rejected() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let root = tmp.path();
        let now = SystemTime::now();

        workspace_with_daemon_source(root, now);
        let binary = root.join("target/debug/nodespaced");
        write_at(&binary, now - Duration::from_secs(60 * 60 * 24 * 30));

        let err = daemon_binary_freshness(&binary, root)
            .expect_err("a month-old binary against just-written sources must be refused");
        assert!(
            err.contains("is OLDER than"),
            "the message must say which way the mismatch runs, got: {err}"
        );
        assert!(
            err.contains("main.rs"),
            "the message must name the source file that outdates the binary, got: {err}"
        );
        assert!(
            err.contains("cargo build --bin nodespaced"),
            "the message must say how to fix it, got: {err}"
        );
    }

    #[test]
    fn a_binary_newer_than_the_daemon_sources_is_accepted() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let root = tmp.path();
        let now = SystemTime::now();

        workspace_with_daemon_source(root, now - Duration::from_secs(60));
        let binary = root.join("target/debug/nodespaced");
        write_at(&binary, now);

        assert!(
            daemon_binary_freshness(&binary, root).is_ok(),
            "a binary built after the last source edit is the normal, passing case"
        );
    }

    /// The newest source file decides, not the first one found: a daemon rebuilt
    /// after a `packages/daemon` edit is still stale if `packages/agent` (which is
    /// compiled into it) changed afterwards. `packages/agent`'s turn-completion
    /// code is precisely where this suite's ai-chat behaviour comes from.
    #[test]
    fn staleness_is_judged_against_every_crate_compiled_into_the_daemon() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let root = tmp.path();
        let now = SystemTime::now();

        write_at(
            &root.join("packages/daemon/src/main.rs"),
            now - Duration::from_secs(600),
        );
        let binary = root.join("target/debug/nodespaced");
        write_at(&binary, now - Duration::from_secs(300));
        assert!(
            daemon_binary_freshness(&binary, root).is_ok(),
            "binary postdates the only source so far"
        );

        write_at(
            &root.join("packages/agent/src/local_agent/agent_loop.rs"),
            now,
        );
        let err = daemon_binary_freshness(&binary, root)
            .expect_err("an agent-crate edit after the build must invalidate the binary");
        assert!(
            err.contains("agent_loop.rs"),
            "the message must name the crate that moved on, got: {err}"
        );
    }

    /// Unknowable inputs stay silent. This check exists to catch one specific
    /// mismatch, not to become a second way for the fixture to refuse to start —
    /// a tree with no daemon sources to compare against, or a binary path that
    /// cannot be stat'd, is not evidence of staleness.
    #[test]
    fn an_unanswerable_comparison_is_not_treated_as_stale() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let root = tmp.path();
        let now = SystemTime::now();

        let binary = root.join("target/debug/nodespaced");
        write_at(&binary, now - Duration::from_secs(60 * 60 * 24 * 365));
        assert!(
            daemon_binary_freshness(&binary, root).is_ok(),
            "no daemon sources under root — nothing to compare against"
        );

        workspace_with_daemon_source(root, now);
        assert!(
            daemon_binary_freshness(&root.join("target/debug/does-not-exist"), root).is_ok(),
            "a binary that cannot be stat'd is reported by the caller that tries to spawn it"
        );
    }
}
