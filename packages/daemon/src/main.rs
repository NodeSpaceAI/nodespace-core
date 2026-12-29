//! `nodespaced` — background daemon that owns the SQLite database lock and serves
//! NodeSpace operations over gRPC on a Unix Domain Socket.
//!
//! Lifecycle:
//!   1. Initialize tracing.
//!   2. Install signal handlers (fail-fast — a daemon that can't observe
//!      shutdown signals is broken).
//!   3. Open `SqliteStore` (embedded SQLite/libsql) at the configured path.
//!   4. Build `NodeService` from `nodespace-core`.
//!   5. Bring up the system tray on the main thread and spawn the tonic
//!      `NodeService` handler on a worker tokio runtime.
//!   6. Tear down cleanly on `SIGTERM`, `SIGINT`, or "Quit" from the tray.
//!
//! # Trust model (ADR-052)
//!
//! This daemon is single-user-local and has **no in-core authorization layer**
//! — no `user_id`, no actor concept, no per-request ACL. Every request that
//! reaches the gRPC services below is served with the daemon owner's full
//! authority over the entire knowledge graph. That is deliberate, not an
//! omission to be backfilled: for a single-user-local desktop app the **OS
//! socket/pipe permission is the entire authorization boundary**. Whoever can
//! open the socket gets the whole graph.
//!
//! On Unix two layers hold. [`bind_uds_owner_only`] makes the socket `0o600`
//! with no ambient-umask exposure window, and every accepted connection then
//! passes [`nodespace_daemon::peer_auth::owner_only_incoming`]: the peer's user
//! id is read from the kernel (`SO_PEERCRED` / `LOCAL_PEERCRED`) and must equal
//! the daemon's own effective uid, strictly (root is not special-cased), or the
//! connection is closed before it reaches the gRPC layer. A peer whose
//! credentials cannot be read is refused. A process running as the daemon's own
//! user is inside the boundary and is served. On Windows there is no peer
//! check in the daemon: [`create_owner_only_pipe`] creates the Named Pipe with a
//! DACL restricted to the current user's SID (see its doc comment for the exact
//! SDDL and how it was verified on real hardware), and the instance that claims
//! the pipe name uses `first_pipe_instance(true)` so startup fails loudly
//! rather than silently serving on a name another local process squatted. There
//! the owner-only pipe DACL is the whole boundary.

use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use nodespace_agent::local_agent::otlp_tracer;
use nodespace_daemon::tray::layer::TrayMetricsLayer;
use nodespace_daemon::{
    build_base_router, build_shared_services, create_dir_owner_only, incompatible_database,
    install_approval_services, resolve_db_path, shared_model_load_in_flight, tray,
    unrouted_services_if_default_refused, BaseServices, DaemonExtensions, DatabaseManager,
    DatabaseServiceImpl, DatabaseServices, DbManagerLayer, SecretServiceImpl, SharedContext,
};
use nodespace_nlp_engine::EmbeddingService;
use nodespace_proto::socket::TRAY_FLAG;
use tokio::sync::watch;
use tonic::transport::Server;

/// Keep the tray's Databases submenu in step with the registry for the life of
/// the daemon.
///
/// Pushes the current registry once, then again on every registry or open-set
/// change. Without the follow-ups the submenu shows the registry exactly as it
/// was at daemon boot, so a database created, renamed or removed afterwards — or
/// opened by a switch, or closed by the idle reaper — reads wrong until the
/// daemon restarts.
///
/// The snapshot is re-read after each wake rather than carried on the channel,
/// so a burst of changes collapses into a single refresh.
fn spawn_tray_database_sync(controller: tray::TrayController, manager: Arc<DatabaseManager>) {
    tokio::spawn(async move {
        let mut changes = manager.subscribe_changes();
        controller.databases_changed(manager.list().await);
        while changes.changed().await.is_ok() {
            controller.databases_changed(manager.list().await);
        }
    });
}

/// ADR-053: construct the [`DatabaseManager`], register + lazily open the
/// default database, and return the manager together with the default's shared
/// service set. The serve loops clone the per-database impls out of the returned
/// set into [`BaseServices`] and install [`DbManagerLayer`] so requests carrying
/// an `x-ns-database-id` header can reach other registered databases while
/// header-less requests keep hitting the default.
///
/// Opening the default through the manager (rather than building it directly)
/// means the *same* cached service set backs both header-less requests and
/// requests that name the default id explicitly — the file is never opened
/// twice.
///
/// A default the required-extensions guard refuses, because it requires an
/// extension this daemon does not support or because what it requires cannot
/// be read, stays closed, and the returned set is an unrouted one instead
/// (ADR-083 §2): the daemon logs the refusal and keeps serving the other
/// databases, while requests for the default receive the refusal.
///
/// `registry_path` and `marker` are the registry file and the
/// incompatible-database marker; the serve loops pass the standard ones.
async fn open_default_database(
    registry_path: std::path::PathBuf,
    marker: &std::path::Path,
    db_path: &std::path::Path,
    context: SharedContext,
) -> Result<(Arc<DatabaseManager>, Arc<DatabaseServices>)> {
    let manager = Arc::new(DatabaseManager::load(registry_path, context.clone()).await?);
    // Guard against a registry whose default was seeded with a throwaway temp
    // path (e.g. a test/dev run that redirected the database but not the home
    // dir): the OS purges temp dirs, so serving one silently loses user data.
    // Re-points the default to the standard path before we open it.
    manager.repair_doomed_default(db_path).await?;
    let default_id = manager
        .ensure_default_registered("Default".to_string(), db_path.to_path_buf())
        .await?;
    let bundle = match incompatible_database::open_default_or_record_refusal(
        &manager,
        &default_id,
        db_path,
        marker,
    )
    .await
    {
        Ok(bundle) => {
            // Log the path the registry actually resolved the default to — not
            // the boot-time `db_path`, which the registry can and does override.
            if let Some(served) = manager.default_database_path().await {
                tracing::info!(served_db_path = %served.display(), "serving default database");
            }
            bundle
        }
        Err(e) => unrouted_services_if_default_refused(e, &context).await?,
    };
    Ok((manager, bundle))
}

/// The socket this daemon binds.
///
/// `NODESPACED_SOCKET` overrides it, but the fallback must resolve to the same
/// build-flavour-scoped path the desktop app dials — see
/// `nodespace_proto::socket`. A dev daemon that fell back to the release
/// `daemon.sock` would serve an endpoint the dev app never looks at, while
/// that app reports the daemon as not running.
///
/// The fallback sits in the state directory under the shared home rule, so
/// `NODESPACE_HOME` alone moves the socket, and the lock beside it, with the
/// rest of the daemon's state.
#[cfg(unix)]
fn socket_path() -> std::path::PathBuf {
    if let Ok(p) = std::env::var(nodespace_proto::socket::SOCKET_ENV_VAR) {
        return std::path::PathBuf::from(p);
    }
    let state_dir = nodespace_daemon::nodespace_dir().unwrap_or_else(|_| {
        std::path::PathBuf::from("/tmp").join(nodespace_proto::socket::STATE_DIR)
    });
    default_socket_path_for(cfg!(debug_assertions), &state_dir)
}

/// The socket [`socket_path`] falls back to when `NODESPACED_SOCKET` is absent,
/// for an arbitrary build flavour rather than this binary's own, in the state
/// directory `state_dir`.
///
/// Takes the flavour and the directory as parameters because a compiled daemon
/// is only ever one flavour and `cargo test` shares one process environment,
/// so this is the only way an ordinary `#[test]` can check both flavours — which
/// is exactly what the app/daemon agreement test needs — without racing every
/// other test that touches `HOME`, `NODESPACE_HOME` or `NODESPACED_SOCKET`.
#[cfg(unix)]
fn default_socket_path_for(is_debug: bool, state_dir: &std::path::Path) -> std::path::PathBuf {
    state_dir.join(nodespace_proto::socket::daemon_socket_name(is_debug))
}

/// Binds a Unix domain socket so no other local user can ever reach it,
/// without mutating any process-global state (ADR-052 §3: the socket mode is
/// the entire local-authorization boundary for the gRPC surface below).
///
/// `UnixListener::bind` creates the socket file honoring the ambient umask, so
/// a plain `bind`-then-`chmod` leaves it briefly at a wider mode. The tempting
/// fix — narrowing the umask around the bind — is not usable here: `umask(2)`
/// is process-global rather than per-thread, so mutating it silently re-modes
/// every file and directory any *other* thread creates while it is narrowed.
/// This bind happens with a multi-threaded Tokio runtime already live (shared
/// services and their background tasks are built first), and `cargo test`
/// runs every test in one process on a thread pool, so that race is real both
/// in production and, more visibly, in the test binary — a umask-narrowing
/// bind test here previously corrupted directories concurrently created by
/// unrelated tests, failing them with a bogus `Permission denied` on a path
/// they had just created themselves.
///
/// The containing directory carries the guarantee instead: callers restrict it
/// to owner-only before binding (`create_dir_owner_only`), so nobody else can
/// traverse into it and the window between `bind` and `chmod` below is
/// unreachable. Because that precondition is the entire basis of the
/// guarantee, it is enforced here fail-closed rather than assumed.
#[cfg(unix)]
fn bind_uds_owner_only(sock: &std::path::Path) -> Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;

    let dir = sock
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .with_context(|| format!("socket path {} has no directory", sock.display()))?;
    let dir_mode = std::fs::metadata(dir)
        .with_context(|| format!("Failed to stat socket directory: {}", dir.display()))?
        .permissions()
        .mode()
        & 0o777;
    anyhow::ensure!(
        dir_mode & 0o077 == 0,
        "refusing to bind {}: its directory {} is mode {dir_mode:o} — group/other can reach \
         the socket during the window between bind and chmod",
        sock.display(),
        dir.display()
    );

    let listener = tokio::net::UnixListener::bind(sock)
        .with_context(|| format!("Failed to bind Unix socket: {}", sock.display()))?;
    std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("Failed to set socket permissions: {}", sock.display()))?;
    Ok(listener)
}

#[cfg(windows)]
fn pipe_name() -> String {
    if let Ok(p) = std::env::var(nodespace_proto::socket::SOCKET_ENV_VAR) {
        return p;
    }
    nodespace_proto::socket::DAEMON_PIPE_NAME.to_string()
}

/// Owns a self-relative `SECURITY_DESCRIPTOR` allocated by
/// `ConvertStringSecurityDescriptorToSecurityDescriptorW`, plus the
/// `SECURITY_ATTRIBUTES` struct pointing at it. The descriptor is freed
/// (`LocalFree`) on drop, per that function's documented contract; the
/// pointer returned by [`Self::as_mut_ptr`] is only valid while `self` is
/// alive.
#[cfg(windows)]
struct OwnerOnlySecurityAttributes {
    attrs: windows_sys::Win32::Security::SECURITY_ATTRIBUTES,
    security_descriptor: *mut std::ffi::c_void,
}

#[cfg(windows)]
impl OwnerOnlySecurityAttributes {
    fn as_mut_ptr(&mut self) -> *mut std::ffi::c_void {
        &mut self.attrs as *mut windows_sys::Win32::Security::SECURITY_ATTRIBUTES
            as *mut std::ffi::c_void
    }
}

#[cfg(windows)]
impl Drop for OwnerOnlySecurityAttributes {
    fn drop(&mut self) {
        if !self.security_descriptor.is_null() {
            // Safety: `security_descriptor` was allocated by
            // `ConvertStringSecurityDescriptorToSecurityDescriptorW`, which is
            // documented to require freeing via `LocalFree`.
            unsafe {
                windows_sys::Win32::Foundation::LocalFree(
                    self.security_descriptor as windows_sys::Win32::Foundation::HLOCAL,
                );
            }
        }
    }
}

/// Reads a NUL-terminated wide string starting at `ptr`.
///
/// # Safety
/// `ptr` must point at a valid, NUL-terminated UTF-16 string that stays valid
/// for the duration of this call.
#[cfg(windows)]
unsafe fn pwstr_to_string(ptr: *const u16) -> String {
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

/// The current process token's user SID, formatted as an SDDL SID string
/// (`S-1-5-21-...`) for embedding directly into an SDDL security descriptor
/// string.
#[cfg(windows)]
fn current_user_sid_string() -> std::io::Result<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let result = (|| {
            let mut needed: u32 = 0;
            // First call is expected to fail with ERROR_INSUFFICIENT_BUFFER
            // and report the buffer size actually needed in `needed`.
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
            if needed == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut buf: Vec<u8> = vec![0u8; needed as usize];
            if GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr() as *mut std::ffi::c_void,
                needed,
                &mut needed,
            ) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            // Safety: `buf` was just filled by `GetTokenInformation` for
            // `TokenUser`, which documents its output as a `TOKEN_USER`.
            let token_user = &*(buf.as_ptr() as *const TOKEN_USER);

            let mut sid_str_ptr: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(token_user.User.Sid, &mut sid_str_ptr) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let sid_string = pwstr_to_string(sid_str_ptr);
            LocalFree(sid_str_ptr as HLOCAL);
            Ok(sid_string)
        })();
        CloseHandle(token);
        result
    }
}

/// Builds a `SECURITY_ATTRIBUTES`/DACL restricting access to exactly the
/// current user -- the Windows equivalent of the Unix `0o600` guarantee
/// [`bind_uds_owner_only`] provides.
///
/// Built via SDDL rather than hand-rolled ACL/ACE byte buffers:
/// `O:{sid}D:P(A;;GA;;;{sid})` sets the security descriptor's owner to the
/// current user's real SID and grants that same SID -- and only that SID --
/// `GENERIC_ALL` on the pipe; `P` marks the DACL protected so nothing can
/// inherit extra access onto it later. No ACE is present for any other
/// principal, so `Everyone`/`Authenticated Users`/every other local
/// principal is implicitly denied: the same "no ACE, no access" default
/// Windows applies to any securable object.
///
/// Verified on real Windows hardware against a live pipe handle: the
/// security descriptor read back via `GetSecurityInfo` has the current
/// user as owner and exactly one DACL ACE (granting that same user
/// `FILE_ALL_ACCESS` -- the object-type-specific form Windows resolves
/// `GENERIC_ALL` to for a file/pipe object), with no ACE for any other
/// principal.
#[cfg(windows)]
fn owner_only_security_attributes() -> std::io::Result<OwnerOnlySecurityAttributes> {
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

    let sid = current_user_sid_string()?;
    let sddl: Vec<u16> = format!("O:{sid}D:P(A;;GA;;;{sid})\0")
        .encode_utf16()
        .collect();

    let mut security_descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // Safety: `sddl` is a NUL-terminated wide string alive for this call;
    // `security_descriptor` is an out-param this function initializes.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut security_descriptor,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(OwnerOnlySecurityAttributes {
        attrs: SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: security_descriptor,
            bInheritHandle: 0,
        },
        security_descriptor,
    })
}

/// Creates one Named Pipe server instance restricted to the current user
/// (ADR-052 -- the Windows equivalent of [`bind_uds_owner_only`]'s `0o600`).
///
/// `first_instance` must be `true` exactly once per pipe name: the call that
/// claims it. `first_pipe_instance(true)` sets `FILE_FLAG_FIRST_PIPE_INSTANCE`,
/// which makes pipe creation fail loudly with `ERROR_ACCESS_DENIED` if any
/// instance of the name already exists -- including one pre-created by a
/// malicious local process squatting the name before this daemon starts
/// (verified on real Windows hardware: pre-creating the name and then
/// retrying with `first_instance: true` fails with exactly that error).
/// Every later instance, created in the accept loop to serve the next client
/// after the current one disconnects, must pass `false`: by then the name is
/// legitimately owned by this daemon, and `FIRST_PIPE_INSTANCE` would
/// spuriously fail against the daemon's own earlier instance rather than an
/// intruder's.
#[cfg(windows)]
fn create_owner_only_pipe(
    name: &str,
    first_instance: bool,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let mut sa = owner_only_security_attributes()?;
    // Safety: `sa.as_mut_ptr()` points at a fully-initialized
    // `SECURITY_ATTRIBUTES` whose `lpSecurityDescriptor` is a valid
    // self-relative security descriptor; `sa` is not dropped (so the
    // descriptor stays valid) until after this call returns -- Windows
    // duplicates the descriptor into the kernel object during the call and
    // does not need it to outlive it.
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first_instance)
            .create_with_security_attributes_raw(name, sa.as_mut_ptr())
    }
}

/// `tao`'s event loop must own the main thread on macOS (NSApplication is
/// main-thread-only). So `main` builds the tokio runtime explicitly, hands
/// it to a worker thread that hosts the gRPC server, and lets `tray::run`
/// take over the main thread.
///
/// Tray mode is opt-in (see [`tray_mode`]): without `--tray` the tray loop is
/// skipped and we fall back to a pure async `main` that exits on signals.
///
/// Live validation found the tray-mode shutdown sequence can intermittently
/// stall indefinitely after GPU/model teardown completes and before this
/// function's own "shutdown complete" log line -- observed durations ranged
/// from ~24s to several minutes, non-deterministic, root cause not fully
/// pinned down (a background task, e.g. from `SharedServices`, not finishing
/// promptly is the leading suspect, but this has not been conclusively
/// isolated). [`SHUTDOWN_WATCHDOG_TIMEOUT`] bounds how long a deliberate quit
/// (tray "Quit", SIGTERM/SIGINT, or the app's own quit path) waits for the
/// ENTIRE post-`tray::run` sequence -- gRPC drain, `shutdown_all()` across
/// every open database, and GPU/model teardown together, not just the
/// specific tail where the hang has been observed so far -- before forcing
/// an exit. Bounding the whole sequence rather than just the suspected tail
/// is deliberate: today `shutdown_all()`/gRPC drain are cheap and fast, but
/// nothing architecturally guarantees that stays true, and a hang anywhere
/// in this path has the identical symptom (Quit does nothing at all,
/// forever), which is worse than a slightly abrupt forced exit. Exits `0`
/// (not an error code) even when forced, since this always fires only after
/// the user (or the OS) already asked to quit -- treating it as a "failure"
/// would make launchd's now-conditional `KeepAlive` (see `write_plist` in
/// `daemon_setup.rs`) restart the daemon right back up, undoing the very
/// quit this exists to guarantee.
const SHUTDOWN_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(15);

fn main() -> Result<()> {
    // Argument handling happens before tracing and the runtime start, so
    // neither `--version` (the Homebrew formula's `test` runs it) nor a flag
    // this daemon does not know ever spins up the full daemon or binds the
    // socket. `args_os` keeps a non-UTF-8 argument on the same
    // reject-with-status-2 path instead of panicking inside `args`.
    let args: Vec<String> = std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if args.iter().any(|a| a == VERSION_FLAG) {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args
        .iter()
        .skip(1)
        .any(|a| HELP_FLAGS.contains(&a.as_str()))
    {
        print!("{}", usage());
        return Ok(());
    }
    if let Some(arg) = first_unrecognized_arg(&args) {
        eprintln!("nodespaced: unrecognized argument '{arg}'\n\n{}", usage());
        std::process::exit(UNRECOGNIZED_ARG_EXIT_CODE);
    }

    tracing_subscriber::fmt()
        .with_ansi(log_uses_ansi(
            std::io::stdout().is_terminal(),
            std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()),
        ))
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    // Take the single-instance lock before anything else touches state the
    // daemons share: the registry and databases, the model, the socket, and
    // the stdout/stderr log that `stdio_log_rotation` rolls below.
    //
    // A restart starts the new daemon while the old one may still be draining,
    // so a daemon that finds the lock held first waits for it (a bounded time).
    // Exiting with status 0 straight away would leave no daemon at all: 0 is a
    // deliberate stop, which a `KeepAlive { SuccessfulExit = false }`
    // registration never restarts.
    //
    // What a daemon does when the wait ends depends on whether the holder
    // serves. If the socket answers, a peer really serves it and this daemon
    // exits 0, leaving that one alone. If nothing answers, the holder is still
    // starting or stuck in a slow drain, so this daemon exits with an error and
    // the service manager tries again after its throttle.
    //
    // No signal handler exists yet, so a stop signal that arrives during the
    // wait ends the process by signal, as it would any process that has not
    // started serving. The lock lives as long as `main` does.
    #[cfg(unix)]
    let _instance_lock = {
        use nodespace_daemon::single_instance::{acquire, Acquire};
        let sock = socket_path();
        match acquire(&sock).context("take the single-instance lock")? {
            Acquire::Held(lock) => lock,
            Acquire::HeldByAnother { holder_pid } => {
                if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
                    tracing::info!(
                        sock = %sock.display(),
                        holder_pid = ?holder_pid,
                        "another nodespaced still holds the lock for this socket after waiting; exiting"
                    );
                    return Ok(());
                }
                let holder =
                    holder_pid.map_or_else(|| "unknown".to_string(), |pid| pid.to_string());
                anyhow::bail!(
                    "the single-instance lock for {} is still held (holder pid {holder}) \
                     after waiting, but nothing answers on the socket; exiting with an error so \
                     the service manager tries again",
                    sock.display()
                );
            }
        }
    };

    // Keep the log behind our own stdout/stderr bounded however we were
    // started — a headless `brew services`/systemd install has no supervisor
    // to rotate it between restarts.
    #[cfg(unix)]
    nodespace_daemon::stdio_log_rotation::spawn();

    // Login links ACP sessions left in their homes when the last daemon
    // stopped, removed once and before any session starts: only here, after
    // the single-instance lock, so no test or other caller of the service
    // assembly touches the homes of a daemon that is running.
    nodespace_daemon::services::acp_sessions::AcpSessions::for_daemon().remove_leftover_logins();

    // Initialise OTLP tracing when NODESPACE_MLFLOW_URL is set (dev only).
    // Keep the provider alive for the duration of main so the background
    // exporter thread is not torn down prematurely.
    let _otlp_provider = otlp_tracer::init_tracer();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")?;

    let tray = effective_tray_mode(tray_mode(&args));
    if !tray {
        let result = incompatible_database::stop_cleanly_on_unusable_registry(
            incompatible_database::stop_cleanly_on_incompatible_database(
                runtime.block_on(async { serve_headless().await }),
            ),
        );
        if let Err(ref e) = result {
            // Log this immediately, loudly, and with the full context chain --
            // don't rely solely on the process's final `Result` print, which
            // only happens once every task on `runtime` (including any
            // detached background work still draining) has finished, and can
            // therefore be surprisingly delayed after the real failure.
            tracing::error!(
                error = format!("{e:#}"),
                "nodespaced (headless) failed to start"
            );
        }
        exit_if_model_load_in_flight(&result);
        return result;
    }

    // The tray's seed closure runs synchronously when `tray::run` is called,
    // launching the gRPC server on the tokio runtime so the daemon is
    // serving as soon as the tray appears. The returned `JoinHandle` flows
    // back out of `tray::run` once the tray loop exits -- either the user
    // picked Quit, or `bridge_grpc_completion_to_tray` told it the gRPC task
    // stopped on its own (a signal drained it, or it failed).
    let runtime_handle = runtime.handle().clone();
    let grpc_handle = tray::run(move |controller| {
        let bridge_controller = controller.clone();
        let task = runtime_handle.spawn(async move { serve_grpc(controller).await });
        runtime_handle.spawn(bridge_grpc_completion_to_tray(task, bridge_controller))
    })?;

    // `tray::run` returned, so the tray loop has exited (Quit, a signal, or
    // a gRPC task failure). Wait for the gRPC server to finish draining
    // before we drop the runtime — otherwise in-flight RPCs would be killed
    // mid-response. Bounded by a watchdog
    // (see SHUTDOWN_WATCHDOG_TIMEOUT's doc comment): if graceful shutdown
    // doesn't finish in time, force-exit rather than let a stuck teardown
    // make Quit hang forever.
    let defused = arm_shutdown_watchdog(SHUTDOWN_WATCHDOG_TIMEOUT, || {
        tracing::error!(
            timeout_secs = SHUTDOWN_WATCHDOG_TIMEOUT.as_secs(),
            "Graceful shutdown did not complete in time -- forcing exit. \
             If you see this, please report it: something in daemon \
             teardown is hanging."
        );
        std::process::exit(0);
    });

    let result = incompatible_database::stop_cleanly_on_unusable_registry(
        incompatible_database::stop_cleanly_on_incompatible_database(
            runtime
                .block_on(grpc_handle)
                .context("gRPC task panicked")
                .and_then(|served| served.context("gRPC server returned an error")),
        ),
    );
    defused.store(true, Ordering::SeqCst);

    if result.is_ok() {
        tracing::info!("nodespaced shutdown complete");
    }
    exit_if_model_load_in_flight(&result);
    result
}

/// Ends the process now, once graceful shutdown has finished, if the shared
/// embedding model is still loading (see [`shared_model_load_in_flight`]).
///
/// Returning from `main` drops the runtime, which joins every in-flight
/// blocking task, so a load still running would hold the process open until
/// it finished. `_exit` rather than `std::process::exit`: `exit` runs atexit
/// hooks and C++ static destructors, which would tear down llama.cpp's Metal
/// device while the loading thread is still using it. The exit status and the
/// `Error: …` line match what returning `result` from `main` would produce.
fn exit_if_model_load_in_flight(result: &Result<()>) {
    if !shared_model_load_in_flight() {
        return;
    }
    tracing::info!("Embedding model still loading at shutdown — exiting without waiting for it");
    let code = match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {e:?}");
            1
        }
    };
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let _ = std::io::Write::flush(&mut std::io::stderr());
    // SAFETY: `_exit` only terminates the process; nothing runs after it.
    unsafe { libc::_exit(code) }
}

/// Awaits `task` -- the gRPC server's own `JoinHandle` -- and tells the tray
/// loop once it resolves, then re-surfaces the exact same outcome so the
/// existing `.context("gRPC task panicked")?.context("gRPC server returned
/// an error")?` handling in `main` downstream of `grpc_handle` is
/// unaffected: a panic inside `task` still resolves *this* handle as a panic
/// too (via `resume_unwind`, not swallowed into a returned `Err`), and a
/// clean or errored return passes through unchanged.
///
/// This is the bridge for two ways the gRPC task can stop that the tray
/// loop previously had no way to learn about at all: an OS signal
/// (SIGTERM/SIGINT) draining it via `combined_shutdown`, or it panicking or
/// returning an error internally. Both used to leave `task` finished with
/// nothing watching it, so the tao loop -- which only reacts to the tray's
/// own "Quit" menu click -- sat forever with a live tray icon fronting a
/// dead gRPC server. A user-initiated Quit still reaches `ControlFlow::Exit`
/// on its own through the menu handler and never depends on this path.
///
/// One asymmetry with the Quit path worth knowing: `task` doesn't resolve
/// until `serve_grpc`'s own post-shutdown drain (`shutdown_all` + shared GPU
/// release) has already finished, so this bridge only fires once that drain
/// is done -- whereas the Quit path reaches `tray::run`'s return, and so
/// arms `main`'s shutdown watchdog, *before* that same drain runs. If that
/// drain is ever the thing hanging, a SIGTERM never reaches this bridge
/// either, and the watchdog never arms to force it through. Fixing that
/// class of hang is a separate, still-open problem (see
/// `SHUTDOWN_WATCHDOG_TIMEOUT`'s doc comment) -- this bridge only fixes the
/// case where the gRPC task actually does finish and nothing was listening.
async fn bridge_grpc_completion_to_tray(
    task: tokio::task::JoinHandle<Result<()>>,
    controller: tray::TrayController,
) -> Result<()> {
    let outcome = task.await;
    controller.grpc_task_finished();
    let result = resurface_grpc_task_outcome(outcome);
    if let Err(ref e) = result {
        // Log this immediately and loudly, with the full context chain: the
        // tray loop's own "gRPC task finished outside of tray Quit" line
        // (logged where `GrpcTaskFinished` is handled) says only THAT the
        // task stopped, never why. Without this, the actual reason (e.g. a
        // failed bind) only surfaces via `main`'s final `Result` print, which
        // waits for `tray::run` to return AND every task on the runtime
        // (including any detached background work still draining) to finish
        // -- easily minutes after the real failure, with nothing in between.
        tracing::error!(error = format!("{e:#}"), "gRPC server task failed");
    }
    result
}

/// Pure mapping from the gRPC task's raw `JoinHandle` outcome back to the
/// `Result<()>` `main`'s existing `.context("gRPC task panicked")?
/// .context("gRPC server returned an error")?` chain expects -- split out of
/// [`bridge_grpc_completion_to_tray`] so this half is unit-testable without a
/// real tao event loop, which `TrayController` needs a live `EventLoopProxy`
/// (and therefore an actual platform event loop) to construct.
fn resurface_grpc_task_outcome(outcome: Result<Result<()>, tokio::task::JoinError>) -> Result<()> {
    match outcome {
        Ok(result) => result,
        Err(join_err) if join_err.is_panic() => std::panic::resume_unwind(join_err.into_panic()),
        Err(join_err) => Err(join_err).context("gRPC task did not complete"),
    }
}

#[cfg(test)]
mod grpc_completion_bridge_tests {
    use super::resurface_grpc_task_outcome;

    /// The signal-drained/clean-shutdown case (Gap 1): `serve_grpc` returning
    /// `Ok(())` after a SIGTERM must still surface as `Ok(())` here, so
    /// `main` proceeds to a clean, zero-code exit rather than treating a
    /// normal shutdown as a failure.
    #[tokio::test]
    async fn a_successful_task_result_passes_through_unchanged() {
        let handle = tokio::spawn(async { Ok(()) });
        let outcome = handle.await;

        assert!(resurface_grpc_task_outcome(outcome).is_ok());
    }

    /// An internal error returned by `serve_grpc` (Gap 2, non-panic case)
    /// must still surface as `Err` here, so `main`'s `?` propagates it and
    /// the process exits nonzero -- which is what makes launchd's
    /// conditional `KeepAlive` restart the daemon.
    #[tokio::test]
    async fn an_errored_task_result_passes_through_as_an_error() {
        let handle = tokio::spawn(async { Err::<(), _>(anyhow::anyhow!("boom")) });
        let outcome = handle.await;

        let err = resurface_grpc_task_outcome(outcome).expect_err("must stay an error");
        assert!(
            err.to_string().contains("boom"),
            "the original error's message must survive, got: {err}"
        );
    }

    /// The other half of Gap 2: a genuine panic inside the gRPC task must
    /// still resolve *this* function's own caller as a panic (via
    /// `resume_unwind`), not be silently downgraded to a returned `Err`.
    /// `main`'s two-step `.context("gRPC task panicked")?` specifically
    /// depends on that distinction to report the right failure mode.
    #[tokio::test]
    #[should_panic(expected = "boom")]
    async fn a_panicking_task_repanics_here_instead_of_becoming_an_error() {
        let handle = tokio::spawn(async { panic!("boom") });
        let outcome = handle.await;

        let _ = resurface_grpc_task_outcome(outcome);
    }
}

/// Spawns a background thread that runs `on_timeout` once, after `timeout`,
/// unless the returned flag is set to `true` first (by the caller, once the
/// thing being bounded actually finishes). The watchdog thread only reads
/// the flag and calls `on_timeout` — it needs no cooperation from whatever
/// might be stuck, which is the whole point: it still fires even if the
/// bounded work is wedged on a synchronous call that can't be cancelled.
///
/// Split out from `main`'s tray-mode shutdown path so the arm/defuse timing
/// logic itself is unit-testable without needing to trigger a real process
/// exit — production passes `std::process::exit`, tests pass something
/// observable instead.
fn arm_shutdown_watchdog(
    timeout: Duration,
    on_timeout: impl FnOnce() + Send + 'static,
) -> Arc<AtomicBool> {
    let defused = Arc::new(AtomicBool::new(false));
    let watcher = defused.clone();
    std::thread::spawn(move || {
        std::thread::sleep(timeout);
        if !watcher.load(Ordering::SeqCst) {
            on_timeout();
        }
    });
    defused
}

#[cfg(test)]
mod shutdown_watchdog_tests {
    use super::arm_shutdown_watchdog;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::time::Duration;

    /// The bug this exists to prevent: if graceful shutdown never
    /// completes, `on_timeout` must still fire so the process doesn't hang
    /// forever.
    ///
    /// Uses a channel rather than a fixed sleep-then-check margin: this test
    /// waits exactly as long as it takes for `on_timeout` to actually fire
    /// (fast in practice), bounded by a generous 2s `recv_timeout` so a
    /// loaded CI runner delaying the watchdog thread's own scheduling can't
    /// produce a false failure the way a fixed short sleep could.
    #[test]
    fn fires_on_timeout_when_never_defused() {
        let (tx, rx) = mpsc::channel();
        let _defused = arm_shutdown_watchdog(Duration::from_millis(20), move || {
            let _ = tx.send(());
        });

        rx.recv_timeout(Duration::from_secs(2))
            .expect("on_timeout must fire once the timeout elapses with no defuse");
    }

    /// The normal, fast-shutdown path: `on_timeout` must NOT fire once the
    /// caller marks the watched work as actually finished. Proving a
    /// negative still requires waiting out the deadline (a channel alone
    /// can't shortcut that), but the wait here is bounded to the timeout
    /// plus a fixed, generous margin rather than a wholly separate guessed
    /// sleep duration.
    #[test]
    fn does_not_fire_once_defused_before_timeout() {
        let (tx, rx) = mpsc::channel();
        let defused = arm_shutdown_watchdog(Duration::from_millis(50), move || {
            let _ = tx.send(());
        });

        defused.store(true, Ordering::SeqCst);

        match rx.recv_timeout(Duration::from_millis(300)) {
            // Timeout: on_timeout was never called at all, so `tx` is still
            // parked inside it, unsent. Disconnected: on_timeout's closure
            // (and the `tx` it owns) was dropped without sending, once the
            // watchdog thread found `defused` set and skipped calling it.
            // Both correctly mean "never fired" -- only Ok(()) means it did.
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {}
            Ok(()) => {
                panic!("on_timeout must not fire once the caller defused it before the deadline")
            }
        }
    }
}

/// Wraps a shutdown-trigger future (e.g. `combined_shutdown`) so that the
/// instant it resolves, a watchdog is armed for whatever tonic does next --
/// its own connection/stream draining inside `serve_with_incoming_shutdown`.
///
/// Live investigation localized the actual hang to exactly this
/// window: `shutdown_all`/`release_shared_gpu` (bounded by
/// [`drain_and_release_gpu`]'s own watchdog) are always fast, microseconds
/// to milliseconds, even during a stalled run -- the delay sits entirely
/// between the shutdown signal firing and `serve_with_incoming_shutdown`'s
/// future resolving. A client with an in-flight streaming RPC open at the
/// moment of shutdown (the `WatchNodes` live-update subscription is the
/// leading suspect) can make tonic's graceful drain wait; killing the GUI
/// client before signaling the daemon made the stall disappear entirely
/// across repeated trials, while leaving it connected reproduced it
/// intermittently. Neither existing watchdog covers this: `main`'s outer
/// one never arms at all on the signal path (see
/// [`bridge_grpc_completion_to_tray`]'s doc comment), and
/// `drain_and_release_gpu`'s only starts once its own timer is taken, which
/// is *after* this gap.
///
/// Returns a slot the caller must pass to
/// [`defuse_serve_drain_watchdog`] once `serve_with_incoming_shutdown`
/// itself has returned. Tonic hands nothing back through the shutdown
/// future's own output (it stays `()`), so this side channel is how the
/// armed watchdog's handle escapes the future's scope and reaches the code
/// after the `.await`.
///
/// `timeout`/`on_timeout` are taken as parameters rather than hardcoded --
/// same reason [`arm_shutdown_watchdog`] does -- so the arm-only-after-
/// resolution timing is unit-testable with a short timeout and an
/// observable side effect instead of a real 15-second wait and a real
/// process exit. Production passes [`SHUTDOWN_WATCHDOG_TIMEOUT`] and
/// `std::process::exit`.
fn watch_for_shutdown_signal(
    shutdown_future: impl std::future::Future<Output = ()> + Send + 'static,
    serving_ended: tokio_util::sync::CancellationToken,
    timeout: Duration,
    on_timeout: impl FnOnce() + Send + 'static,
) -> (
    impl std::future::Future<Output = ()>,
    Arc<std::sync::Mutex<Option<Arc<AtomicBool>>>>,
) {
    let slot: Arc<std::sync::Mutex<Option<Arc<AtomicBool>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let slot_for_future = slot.clone();
    let wrapped = async move {
        shutdown_future.await;
        // End every open stream before tonic starts draining: the drain
        // waits for open streams, and a subscriber that stays connected (a
        // window, a command waiting on a change) would hold it until the
        // watchdog below forces the exit and skips the cleanup after it.
        serving_ended.cancel();
        let defused = arm_shutdown_watchdog(timeout, on_timeout);
        *slot_for_future.lock().unwrap() = Some(defused);
    };
    (wrapped, slot)
}

/// Defuses the watchdog [`watch_for_shutdown_signal`] armed, once
/// `serve_with_incoming_shutdown` has actually returned. A no-op if the
/// shutdown future never got the chance to arm one -- shouldn't happen in
/// practice, since `serve_with_incoming_shutdown` cannot return before its
/// own shutdown future resolves, but a missing watchdog is a strictly safer
/// failure mode here than panicking on it.
fn defuse_serve_drain_watchdog(slot: &std::sync::Mutex<Option<Arc<AtomicBool>>>) {
    if let Some(defused) = slot.lock().unwrap().take() {
        defused.store(true, Ordering::SeqCst);
    }
}

/// Shared `on_timeout` for every [`watch_for_shutdown_signal`] call site
/// (both `serve_grpc` implementations and both `serve_headless`
/// implementations) -- forces exit if tonic's own connection/stream drain
/// hasn't finished within [`SHUTDOWN_WATCHDOG_TIMEOUT`] of shutdown being
/// signaled. Factored out so the four call sites can't drift out of sync on
/// the message or the exit behavior.
///
/// This is a real, accepted tradeoff, not just a safety net: `serve_with_
/// incoming_shutdown`'s drain genuinely waits for every in-flight
/// connection/stream to finish on its own (confirmed against tonic's
/// source) rather than cutting it short, so a legitimately slow request
/// still in flight at signal time -- a large import stream, a client slow
/// to notice a cancelled subscription -- can now hit this timeout and force
/// an exit *before* [`drain_and_release_gpu`]'s own database/GPU cleanup
/// runs, where an unbounded wait previously would have let it finish
/// cleanly. That is deliberately preferred over the alternative this
/// replaces: an unbounded hang is worse for every real caller (a process
/// supervisor's own much less graceful `SIGKILL` after its own timeout, or
/// -- pre-fix -- no timeout at all) than a bounded, self-directed exit that
/// skips the last bit of cleanup. Matches the tradeoff `main`'s tray-mode
/// path already made for this exact watchdog before headless mode had any
/// bound here at all.
fn force_exit_on_serve_drain_timeout() {
    tracing::error!(
        timeout_secs = SHUTDOWN_WATCHDOG_TIMEOUT.as_secs(),
        "serve_with_incoming_shutdown did not finish draining connections/streams in time -- \
         forcing exit. If you see this, please report it: either a client connection is stalling \
         tonic's own graceful shutdown (open WatchNodes streams are ended when shutdown is \
         signaled, so it is something else), or a legitimately long-running request was still \
         in flight when shutdown was signaled."
    );
    std::process::exit(0);
}

/// Drain every open database's compute, then release the shared GPU context
/// once. Common to both platforms' tray-mode `serve_grpc`.
///
/// Bounded by its own watchdog for the same reason
/// [`watch_for_shutdown_signal`] bounds tonic's connection drain: `main`'s
/// outer watchdog only arms once `tray::run()` has returned, which on a
/// signal-triggered shutdown doesn't happen until `serve_grpc`'s whole body
/// -- this drain included -- has already resolved (see
/// [`bridge_grpc_completion_to_tray`]'s doc comment). Live investigation
/// found this specific drain is not actually where the hang lives (see
/// `watch_for_shutdown_signal`'s doc comment for where it is),
/// but the watchdog stays here regardless as real, correct protection for
/// this segment too -- both are true simultaneously: this drain has always
/// measured fast, and an unprotected window here would still be a bug
/// waiting to happen the day that stops being true.
async fn drain_and_release_gpu(
    shutdown_manager: Arc<DatabaseManager>,
    shared_model: watch::Receiver<Option<Arc<EmbeddingService>>>,
) {
    let defused = arm_shutdown_watchdog(SHUTDOWN_WATCHDOG_TIMEOUT, || {
        tracing::error!(
            timeout_secs = SHUTDOWN_WATCHDOG_TIMEOUT.as_secs(),
            "shutdown_all/release_shared_gpu did not complete in time -- forcing exit. If you \
             see this, please report it: something in daemon teardown is hanging."
        );
        std::process::exit(0);
    });

    let shutdown_started = std::time::Instant::now();
    shutdown_manager.shutdown_all().await;
    tracing::info!(elapsed = ?shutdown_started.elapsed(), "shutdown_all finished");
    let gpu_release_started = std::time::Instant::now();
    release_shared_gpu(&shared_model).await;
    tracing::info!(elapsed = ?gpu_release_started.elapsed(), "release_shared_gpu finished");

    defused.store(true, Ordering::SeqCst);
}

#[cfg(test)]
mod drain_and_release_gpu_tests {
    /// Balanced-brace extraction of the source text starting at `decl_start`
    /// (the byte offset of a `fn`/fn-attribute line), from its own opening
    /// `{` through the matching closing `}`. Boundary-agnostic to whatever
    /// text follows in the file -- a name-based end marker (e.g. `.find("fn
    /// next_thing")`) silently grows to include anything inserted between
    /// the target and that marker, which is exactly what made a similar test
    /// elsewhere in this codebase tautological before it was fixed the same
    /// way this one is written.
    fn braced_body(source: &str, decl_start: usize) -> &str {
        let body_start = source[decl_start..]
            .find('{')
            .map(|i| decl_start + i)
            .expect("no opening brace found after decl_start");
        let mut depth = 0i32;
        let mut end = body_start;
        for (i, ch) in source[body_start..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = body_start + i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        &source[decl_start..end]
    }

    fn function_source(name: &str) -> &'static str {
        let source = include_str!("main.rs");
        let sig = format!("fn {name}(");
        let start = source
            .find(&sig)
            .unwrap_or_else(|| panic!("{name} not found in main.rs"));
        braced_body(source, start)
    }

    /// The exact gap this function exists to close: a stall in
    /// `shutdown_all`/`release_shared_gpu` must be bounded regardless of
    /// which path triggered shutdown -- not just the tray-Quit path that
    /// `main`'s own outer watchdog happens to cover for unrelated reasons
    /// (see this function's own doc comment).
    #[test]
    fn arms_a_watchdog_before_the_drain_and_defuses_it_after() {
        let src = function_source("drain_and_release_gpu");
        let arm_pos = src
            .find("arm_shutdown_watchdog")
            .expect("must arm a watchdog");
        let shutdown_all_pos = src
            .find("shutdown_manager.shutdown_all()")
            .expect("must call shutdown_all");
        let release_pos = src
            .find("release_shared_gpu(")
            .expect("must call release_shared_gpu");
        let defuse_pos = src
            .find("defused.store(true")
            .expect("must defuse the watchdog once the drain finishes");

        assert!(
            arm_pos < shutdown_all_pos,
            "the watchdog must be armed BEFORE shutdown_all runs, not after -- arming it after \
             would leave a stall inside shutdown_all itself unprotected"
        );
        assert!(
            shutdown_all_pos < release_pos,
            "shutdown_all must run before release_shared_gpu (draining database compute before \
             releasing the GPU context it may still be using)"
        );
        assert!(
            release_pos < defuse_pos,
            "the watchdog must be defused only AFTER both steps finish -- defusing earlier would \
             leave a genuine stall in release_shared_gpu unprotected"
        );
    }

    /// Both tray-mode `serve_grpc` implementations AND both headless
    /// `serve_headless` implementations (Unix and Windows, four functions
    /// total) must route their post-serve drain through
    /// `drain_and_release_gpu`, not call `shutdown_all`/`release_shared_gpu`
    /// directly -- a function that regresses back to the old inline pattern
    /// silently loses watchdog coverage for exactly the segment already
    /// confirmed to hang.
    ///
    /// `serve_headless` used to be exactly that regression, permanently: it
    /// never routed through either helper at all, in either implementation
    /// -- unlike tray mode, headless shutdown had no timeout anywhere in its
    /// path. A hang there had no forced exit to fall back on, which is
    /// exactly the shape a real, live-reproduced hang took: a `nodespaced`
    /// with no client ever attached that never returned after
    /// `SIGTERM`/`SIGINT` and had to be `SIGKILL`ed.
    #[test]
    fn every_serve_loop_uses_the_shared_watchdog_helpers() {
        let source = include_str!("main.rs");
        for (label, marker) in [
            ("unix serve_grpc", "#[cfg(unix)]\nasync fn serve_grpc"),
            ("windows serve_grpc", "#[cfg(windows)]\nasync fn serve_grpc"),
            (
                "unix serve_headless",
                "#[cfg(unix)]\nasync fn serve_headless",
            ),
            (
                "windows serve_headless",
                "#[cfg(windows)]\nasync fn serve_headless",
            ),
        ] {
            let start = source
                .find(marker)
                .unwrap_or_else(|| panic!("{label} not found"));
            let body = braced_body(source, start);
            assert!(
                body.contains("drain_and_release_gpu("),
                "{label} must route its post-serve drain through drain_and_release_gpu, \
                 not call shutdown_all/release_shared_gpu inline"
            );
            assert!(
                body.contains("watch_for_shutdown_signal(")
                    && body.contains("defuse_serve_drain_watchdog("),
                "{label} must wrap its shutdown-trigger future with watch_for_shutdown_signal \
                 and defuse it with defuse_serve_drain_watchdog after \
                 serve_with_incoming_shutdown returns -- a function missing either call silently \
                 loses watchdog coverage for tonic's own connection/stream drain"
            );
            assert!(
                body.contains("let presence = install_approval_services(&shared);")
                    && body.contains("SecretServiceImpl::keychain_with_presence(presence)"),
                "{label} must install the dialog check and the approval key \
                 (install_approval_services) and build the credential service with that check; \
                 a loop that skips either approves nothing, or asks nobody before a credential \
                 change"
            );
            let installed = body.find("install_approval_services(").unwrap();
            let opened = body.find("open_default_database(").unwrap_or(usize::MAX);
            assert!(
                installed < opened,
                "{label} must install them before it opens a database"
            );
            assert!(
                body.contains("force_exit_on_serve_drain_timeout"),
                "{label} must pass force_exit_on_serve_drain_timeout as watch_for_shutdown_signal's \
                 on_timeout callback -- a function that reverts to its own inline closure here can \
                 still pass the two checks above while silently drifting from the other three \
                 sites' timeout message and exit behavior"
            );
            // The watchdog is armed the instant shutdown is signaled, independent of
            // whether `serve_with_incoming_shutdown` itself later resolves `Ok` or `Err` --
            // so `defuse_serve_drain_watchdog` must run before the `?` that can
            // propagate an `Err`, not after it. A `?` reached first would skip the
            // defuse on that path, leaving the watchdog armed to force-exit later (e.g.
            // during runtime teardown) and silently turn a real failure into a
            // reported success.
            // Searches for the literal `.context("gRPC server terminated with error")?`
            // expression (not a bare `?`) so this can't be tripped up by an
            // unrelated `?` character inside a doc comment elsewhere in the body.
            let defuse_pos = body
                .find("defuse_serve_drain_watchdog(")
                .expect("checked above");
            let propagate_pos = body.find(".context(\"gRPC server terminated with error\")?");
            if let Some(propagate_pos) = propagate_pos {
                assert!(
                    defuse_pos < propagate_pos,
                    "{label} must call defuse_serve_drain_watchdog BEFORE propagating a \
                     possible Err with `?` from serve_with_incoming_shutdown's result -- \
                     defusing after the `?` skips it entirely on the error path"
                );
            }
        }
    }
}

#[cfg(test)]
mod watch_for_shutdown_signal_tests {
    use super::{defuse_serve_drain_watchdog, watch_for_shutdown_signal};
    use std::sync::mpsc;
    use std::time::Duration;

    /// The watchdog must not fire while the shutdown-trigger future hasn't
    /// resolved yet -- it has to arm only once shutdown is actually
    /// signaled, not for the server's whole normal-operation lifetime
    /// (which would fire on every healthy run, not just a stalled
    /// shutdown). `std::future::pending` never resolves, so if
    /// `on_timeout` ever fires here, arming happened before resolution.
    /// Multi-threaded runtime: the test thread blocks on the synchronous
    /// `recv_timeout` below, so the spawned task needs a real worker thread
    /// of its own to be polled at all -- on the default single-threaded
    /// runtime it would never run, making this pass vacuously regardless
    /// of whether the code under test is correct.
    #[tokio::test(flavor = "multi_thread")]
    async fn does_not_arm_before_the_shutdown_future_resolves() {
        let (tx, rx) = mpsc::channel();
        let (wrapped, _slot) = watch_for_shutdown_signal(
            std::future::pending::<()>(),
            tokio_util::sync::CancellationToken::new(),
            Duration::from_millis(30),
            move || {
                let _ = tx.send(());
            },
        );
        tokio::spawn(wrapped);

        match rx.recv_timeout(Duration::from_millis(200)) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            other => panic!(
                "the watchdog must not fire before the shutdown future resolves (it never does \
                 here), got {other:?}"
            ),
        }
    }

    /// Once the shutdown-trigger future resolves, the watchdog is armed for
    /// real and fires on schedule if nothing defuses it -- this is what
    /// bounds a stall inside `serve_with_incoming_shutdown` itself.
    /// Multi-threaded runtime -- same reason as the test above: the spawned
    /// task needs a real worker thread to be polled while the test thread
    /// blocks on `recv_timeout`.
    #[tokio::test(flavor = "multi_thread")]
    async fn arms_and_fires_once_the_shutdown_future_resolves_if_never_defused() {
        let (tx, rx) = mpsc::channel();
        let serving_ended = tokio_util::sync::CancellationToken::new();
        let (wrapped, _slot) = watch_for_shutdown_signal(
            async {},
            serving_ended.clone(),
            Duration::from_millis(30),
            move || {
                let _ = tx.send(());
            },
        );
        tokio::spawn(wrapped);

        match rx.recv_timeout(Duration::from_millis(300)) {
            Ok(()) => {}
            other => panic!("the watchdog must fire once armed and never defused, got {other:?}"),
        }
    }

    /// `defuse_serve_drain_watchdog`, called once `serve_with_incoming_shutdown`
    /// has actually returned, must prevent the watchdog from firing --
    /// otherwise a perfectly healthy drain would still force-exit the
    /// process every time.
    #[tokio::test]
    async fn defusing_after_resolution_prevents_the_watchdog_from_firing() {
        let (tx, rx) = mpsc::channel();
        let serving_ended = tokio_util::sync::CancellationToken::new();
        let (wrapped, slot) = watch_for_shutdown_signal(
            async {},
            serving_ended.clone(),
            Duration::from_millis(30),
            move || {
                let _ = tx.send(());
            },
        );
        wrapped.await; // resolves immediately, arming the watchdog
        assert!(
            serving_ended.is_cancelled(),
            "open streams must be ended as soon as shutdown is signalled"
        );
        defuse_serve_drain_watchdog(&slot);

        match rx.recv_timeout(Duration::from_millis(200)) {
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {}
            Ok(()) => panic!("defuse_serve_drain_watchdog must prevent the watchdog from firing"),
        }
    }
}

/// Command-line flag that prints the package version and exits. `main`
/// answers it before [`first_unrecognized_arg`] runs, so it is not part of
/// [`ACCEPTED_ARGS`].
const VERSION_FLAG: &str = "--version";

/// Command-line flags that print [`usage`] and exit. Like [`VERSION_FLAG`],
/// `main` answers them before [`first_unrecognized_arg`] runs.
const HELP_FLAGS: &[&str] = &["--help", "-h"];

/// Whether log lines carry ANSI colour codes. Only a terminal gets them: under
/// a service manager the output is a file, and escape sequences there make the log
/// unreadable to a person sending it in. `NO_COLOR` turns them off everywhere.
fn log_uses_ansi(stdout_is_terminal: bool, no_color: bool) -> bool {
    stdout_is_terminal && !no_color
}

/// What `nodespaced` accepts, printed for a help flag and after the complaint
/// about an argument it does not recognise.
fn usage() -> String {
    format!(
        "Usage: nodespaced [{TRAY_FLAG}]\n\
         \n\
         The NodeSpace daemon. Runs headless until it is stopped by a signal.\n\
         \n\
         Options:\n\
         \x20 {TRAY_FLAG:<13}Show the tray icon and run its event loop on the main thread\n\
         \x20 {VERSION_FLAG:<13}Print the version and exit\n\
         \x20 {:<13}Print this help and exit\n",
        HELP_FLAGS.join(", ")
    )
}

/// Every argument the daemon acts on once [`VERSION_FLAG`] has been handled.
const ACCEPTED_ARGS: &[&str] = &[TRAY_FLAG];

/// Exit status for an argument the daemon does not recognise. Matches the
/// usage-error status the standard command-line tools use.
const UNRECOGNIZED_ARG_EXIT_CODE: i32 = 2;

/// The first argument after argv[0] that is not in [`ACCEPTED_ARGS`].
///
/// Anything unknown is refused rather than ignored, because the fallback for
/// an unknown argument would be to start a full daemon. A caller that runs
/// `nodespaced <some-flag>` inside a `$(...)`, expecting a one-line answer,
/// would then hang on a server that never exits.
fn first_unrecognized_arg(args: &[String]) -> Option<&str> {
    args.iter()
        .skip(1)
        .map(String::as_str)
        .find(|arg| !ACCEPTED_ARGS.contains(arg))
}

/// Whether `main` should hand the main thread to `tray::run`'s
/// `tao`/`NSApplication` event loop instead of taking the plain async
/// [`serve_headless`] path.
///
/// Headless is the default; tray mode is an explicit opt-in via [`TRAY_FLAG`],
/// passed only by the desktop app's own daemon launchers (`daemon_setup.rs`)
/// and the .pkg installer's LaunchAgent plist. It is a flag rather than
/// an environment variable because the Windows HKCU autorun entry is a bare
/// command line with no way to carry environment.
///
/// The default is the safe direction because tray mode's SIGTERM/SIGINT
/// handling is unreliable when nothing else drives its run loop: live thread
/// samples of hung, zero-client instances show every tokio worker parked
/// while the main thread sits forever in `-[NSApplication run]`, and the
/// daemon needs `SIGKILL`. The identical binary on the headless path exits in
/// well under a second. With a tray-by-default, every headless launcher (a
/// Homebrew service, a systemd unit, a Docker entrypoint, a bare
/// `nodespaced &`) had to remember to opt out or reproduce that hang; with
/// headless-by-default, forgetting the flag only costs the desktop app its
/// tray icon.
fn tray_mode(args: &[String]) -> bool {
    args.iter().any(|a| a == TRAY_FLAG)
}

/// Whether the tray runs, given whether it was requested and the display
/// variables of this process. The tray needs GTK, which panics without a
/// display, so a requested tray falls back to headless when neither value is
/// set and non-empty.
#[cfg(any(target_os = "linux", test))]
fn tray_or_headless(
    requested: bool,
    display: Option<&std::ffi::OsStr>,
    wayland_display: Option<&std::ffi::OsStr>,
) -> bool {
    let set = |v: Option<&std::ffi::OsStr>| v.is_some_and(|v| !v.is_empty());
    requested && (set(display) || set(wayland_display))
}

/// Linux: a `--tray` launch without a display in the daemon's own environment
/// (the user manager's environment can lack the app's `DISPLAY`) runs headless
/// instead of crash-looping on the GTK panic. Other platforms are unchanged.
#[cfg(target_os = "linux")]
fn effective_tray_mode(requested: bool) -> bool {
    let tray = tray_or_headless(
        requested,
        std::env::var_os("DISPLAY").as_deref(),
        std::env::var_os("WAYLAND_DISPLAY").as_deref(),
    );
    if requested && !tray {
        tracing::warn!(
            "{TRAY_FLAG} requested but neither DISPLAY nor WAYLAND_DISPLAY is set; \
             running headless without the tray"
        );
    }
    tray
}

#[cfg(not(target_os = "linux"))]
fn effective_tray_mode(requested: bool) -> bool {
    requested
}

#[cfg(test)]
mod tray_fallback_tests {
    use super::tray_or_headless;
    use std::ffi::OsStr;

    fn v(s: &str) -> Option<&OsStr> {
        Some(OsStr::new(s))
    }

    #[test]
    fn requested_tray_with_a_display_runs_the_tray() {
        assert!(tray_or_headless(true, v(":0"), None));
        assert!(tray_or_headless(true, None, v("wayland-0")));
    }

    #[test]
    fn requested_tray_without_a_display_runs_headless() {
        assert!(!tray_or_headless(true, None, None));
        assert!(!tray_or_headless(true, v(""), v("")));
    }

    #[test]
    fn an_unrequested_tray_stays_headless_even_with_a_display() {
        assert!(!tray_or_headless(false, v(":0"), v("wayland-0")));
    }
}

#[cfg(test)]
mod open_default_database_tests {
    use super::*;
    use nodespace_core::{NodeService, NodeUpdate, SqliteStore};

    /// A default database that requires an extension this daemon does not
    /// support does not fail startup: the daemon gets an unrouted service set
    /// and keeps serving, while the default stays closed (ADR-083 §2).
    #[tokio::test]
    async fn a_default_requiring_an_unsupported_extension_does_not_stop_startup() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("default.sqlite");
        {
            let mut store = Arc::new(SqliteStore::new(db_path.clone()).await.unwrap());
            let node_service = NodeService::new(&mut store).await.unwrap();
            let settings = node_service
                .get_node("database-settings-singleton")
                .await
                .unwrap()
                .unwrap();
            node_service
                .update_node(
                    &settings.id,
                    settings.version,
                    NodeUpdate::new()
                        .with_properties(serde_json::json!({ "required_extensions": ["sync"] })),
                )
                .await
                .unwrap();
        }
        let marker = dir.path().join("incompatible-database.json");

        let (manager, _bundle) = open_default_database(
            dir.path().join("databases.toml"),
            &marker,
            &db_path,
            test_context(),
        )
        .await
        .expect("startup continues");

        let snapshot = manager.list().await;
        assert_eq!(
            snapshot.databases[0].status,
            nodespace_daemon::services::DatabaseStatus::RequiresExtension
        );
        assert!(!marker.exists());
    }

    fn test_context() -> SharedContext {
        let (_tx, model) = watch::channel::<Option<Arc<EmbeddingService>>>(None);
        SharedContext {
            pty_manager: Arc::new(nodespace_agent::pty::PtySessionManager::new()),
            acp_sessions: Arc::new(
                nodespace_daemon::services::acp_sessions::AcpSessions::for_daemon(),
            ),
            model,
            has_model: false,
            scheduler: Arc::new(nodespace_core::services::EmbeddingScheduler::new()),
            serving_ended: tokio_util::sync::CancellationToken::new(),
            subtree_gate_factory: Arc::new(std::sync::OnceLock::new()),
            local_agent: nodespace_daemon::SharedLocalAgent::new(),
            extensions: DaemonExtensions::none(),
        }
    }

    /// A closed database at `path` with the tables a v0.3.3 daemon created
    /// and one node in it, in WAL mode as that daemon left it.
    async fn v0_3_3_database(path: &std::path::Path) {
        nodespace_core::db::ensure_sqlite_vec_registered().await;
        {
            let db = libsql::Builder::new_local(path).build().await.unwrap();
            let conn = db.connect().unwrap();
            conn.query("PRAGMA journal_mode = WAL", ()).await.unwrap();
            conn.execute_batch(include_str!("../tests/fixtures/v0_3_3_schema.sql"))
                .await
                .unwrap();
        }
        assert!(
            !std::path::PathBuf::from(format!("{}-wal", path.display())).exists(),
            "the fixture closed cleanly"
        );
    }

    fn sha256(path: &std::path::Path) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(std::fs::read(path).unwrap()))
    }

    /// A default database a v0.3.3 daemon created has today's columns in every
    /// table it holds, but lacks the tables added since. It is refused before
    /// any DDL or seeding: the marker names the missing tables, the file is
    /// byte-identical, and the startup error is the one `main` turns into exit
    /// status 0, so the service manager does not restart the daemon into it.
    #[tokio::test]
    async fn a_v0_3_3_default_is_refused_with_a_marker_and_left_unchanged() {
        use nodespace_core::db::schema::SchemaMismatch;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("default.sqlite");
        v0_3_3_database(&db_path).await;
        let before = sha256(&db_path);
        let marker = dir.path().join("incompatible-database.json");

        let err = match open_default_database(
            dir.path().join("databases.toml"),
            &marker,
            &db_path,
            test_context(),
        )
        .await
        {
            Ok(_) => panic!("a v0.3.3 default must stop startup"),
            Err(e) => e,
        };

        // Named rather than listed: every table added after v0.3.3 is missing,
        // and the list grows with each one.
        let mismatch = SchemaMismatch::find_in(&err)
            .unwrap_or_else(|| panic!("expected a SchemaMismatch, got: {err:#}"));
        for table in ["structural_rule", "type_ancestry"] {
            assert!(
                mismatch.missing_tables.iter().any(|t| t == table),
                "{table} must be reported missing: {mismatch:?}"
            );
        }
        assert!(mismatch.unexpected_tables.is_empty(), "{mismatch:?}");
        let recorded: nodespace_types::IncompatibleDatabase =
            serde_json::from_slice(&std::fs::read(&marker).expect("the marker is written"))
                .unwrap();
        assert_eq!(
            std::fs::canonicalize(&recorded.database_path).unwrap(),
            std::fs::canonicalize(&db_path).unwrap()
        );
        assert_eq!(recorded.detail, mismatch.to_string());
        assert_eq!(
            sha256(&db_path),
            before,
            "the refused default is byte-identical"
        );
        assert!(
            incompatible_database::stop_cleanly_on_incompatible_database(Err(err)).is_ok(),
            "the refusal ends the daemon with exit status 0"
        );
    }

    /// A closed database at `path` that this build created, with `changes`
    /// then applied to it by hand: today's tables, holding what an earlier
    /// build left in them. `changes` run first, then `rows` are inserted.
    async fn database_changed_by_hand(
        path: &std::path::Path,
        changes: &[&str],
        rows: &[nodespace_test_builders::RawNodeInsert],
    ) {
        {
            let mut store = Arc::new(SqliteStore::new(path.to_path_buf()).await.unwrap());
            NodeService::new(&mut store).await.unwrap();
        }
        {
            let db = libsql::Builder::new_local(path).build().await.unwrap();
            let conn = db.connect().unwrap();
            for change in changes {
                conn.execute(change, ()).await.unwrap();
            }
            for row in rows {
                row.execute(&conn).await;
            }
        }
        assert!(
            !std::path::PathBuf::from(format!("{}-wal", path.display())).exists(),
            "the fixture closed cleanly"
        );
    }

    /// A default database an earlier build created can have today's tables
    /// and still not be today's database: its core types are the ones that
    /// build seeded. Two shapes of that, each refused like a table mismatch:
    /// before any DDL, seeding or write, with the marker written, the file
    /// byte-identical and the startup error the one that ends the daemon with
    /// exit status 0.
    ///
    /// - A schema a user or an installer created under an id that is now a
    ///   core type's (`spec`).
    /// - A core schema as the earlier build seeded it: `task` whose `status`
    ///   has no `in_review` value.
    #[tokio::test]
    async fn a_default_holding_an_earlier_builds_core_types_is_refused_and_left_unchanged() {
        use nodespace_core::db::core_type_shape::CoreTypeDifference;
        use nodespace_core::db::schema::SchemaMismatch;

        // `task` as an earlier build seeded it: `status` without the
        // `in_review` value. SQLite's JSON functions, so the fixture is one
        // statement.
        const EARLIER_TASK: &str = "UPDATE node SET properties = json_set(properties, '$.fields', (
                SELECT json_group_array(json(
                    CASE WHEN json_extract(field.value, '$.name') = 'status'
                    THEN json_set(field.value, '$.coreValues', (
                        SELECT json_group_array(json(core.value))
                        FROM json_each(field.value, '$.coreValues') AS core
                        WHERE json_extract(core.value, '$.value') != 'in_review'))
                    ELSE field.value END))
                FROM json_each(node.properties, '$.fields') AS field))
            WHERE id = 'task'";
        // Whether a schema is core is fixed when it is created, so the
        // installer's `spec` replaces the core one rather than editing it.
        const DROP_CORE_SPEC: &str = "DELETE FROM node WHERE id = 'spec'";
        let spec_from_an_installer = nodespace_test_builders::RawNodeInsert::new("spec", "schema")
            .content("Spec")
            .title("Spec")
            .properties(serde_json::json!({
                "isCore": false,
                "schemaVersion": 1,
                "fields": [{
                    "name": "success_criteria",
                    "friendlyName": "Success criteria",
                    "type": "text",
                    "protection": "user",
                    "indexed": false
                }]
            }));

        // An earlier build recorded no shape level, so the database is placed
        // by its shape and compared core type by core type.
        const NO_STORED_LEVEL: &str = "DROP TABLE database_shape";

        let fixtures: [(&[&str], Vec<nodespace_test_builders::RawNodeInsert>, &str); 2] = [
            (
                &[NO_STORED_LEVEL, DROP_CORE_SPEC],
                vec![spec_from_an_installer],
                "spec",
            ),
            (&[NO_STORED_LEVEL, EARLIER_TASK], Vec::new(), "task"),
        ];
        for (changes, rows, type_id) in fixtures {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("default.sqlite");
            database_changed_by_hand(&db_path, changes, &rows).await;
            let before = sha256(&db_path);
            let marker = dir.path().join("incompatible-database.json");

            let err = match open_default_database(
                dir.path().join("databases.toml"),
                &marker,
                &db_path,
                test_context(),
            )
            .await
            {
                Ok(_) => panic!("an earlier build's `{type_id}` must stop startup"),
                Err(e) => e,
            };

            let mismatch = SchemaMismatch::find_in(&err)
                .unwrap_or_else(|| panic!("expected a SchemaMismatch, got: {err:#}"));
            assert!(mismatch.missing_tables.is_empty(), "{mismatch:?}");
            assert!(mismatch.unexpected_tables.is_empty(), "{mismatch:?}");
            assert!(mismatch.tables.is_empty(), "{mismatch:?}");
            assert_eq!(mismatch.core_types.len(), 1, "{mismatch:?}");
            assert_eq!(mismatch.core_types[0].type_id, type_id);
            match (&mismatch.core_types[0].difference, type_id) {
                (CoreTypeDifference::NotCore, "spec") => {}
                (
                    CoreTypeDifference::Fields {
                        missing,
                        unexpected,
                        changed,
                    },
                    "task",
                ) => {
                    assert!(missing.is_empty(), "{missing:?}");
                    assert!(unexpected.is_empty(), "{unexpected:?}");
                    assert_eq!(changed, &["status"]);
                }
                other => panic!("unexpected difference for `{type_id}`: {other:?}"),
            }

            let recorded: nodespace_types::IncompatibleDatabase =
                serde_json::from_slice(&std::fs::read(&marker).expect("the marker is written"))
                    .unwrap();
            assert_eq!(
                std::fs::canonicalize(&recorded.database_path).unwrap(),
                std::fs::canonicalize(&db_path).unwrap()
            );
            assert_eq!(recorded.detail, mismatch.to_string());
            assert!(recorded.detail.contains(type_id), "{}", recorded.detail);
            assert_eq!(
                sha256(&db_path),
                before,
                "the refused default is byte-identical"
            );
            assert!(
                incompatible_database::stop_cleanly_on_incompatible_database(Err(err)).is_ok(),
                "the refusal ends the daemon with exit status 0"
            );
        }
    }

    /// The same database, untouched, opens: the check refuses an earlier
    /// build's core types, not this build's own.
    #[tokio::test]
    async fn a_default_this_build_created_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("default.sqlite");
        database_changed_by_hand(&db_path, &[], &[]).await;
        let marker = dir.path().join("incompatible-database.json");

        open_default_database(
            dir.path().join("databases.toml"),
            &marker,
            &db_path,
            test_context(),
        )
        .await
        .expect("this build's own database opens");
        assert!(!marker.exists());
    }

    /// A default whose upgrade did not finish, and waits for the person to
    /// retry it, is not opened at startup: the refusal is recorded for the app
    /// with the failure, so it can offer the retry and the report, and the
    /// daemon stops with exit status 0 rather than restarting into it.
    #[tokio::test]
    async fn a_default_whose_upgrade_failed_is_refused_and_left_unchanged() {
        use nodespace_core::db::schema::SchemaMismatch;
        use nodespace_core::db::shape_level::LevelRefusal;
        use nodespace_types::{UpgradeFailure, UpgradeFailureReason};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("default.sqlite");
        database_changed_by_hand(&db_path, &[], &[]).await;
        let failure = UpgradeFailure {
            reason: UpgradeFailureReason::StepFailed,
            from_level: 2,
            to_level: 3,
            step: Some(3),
            hash_before: Some("before".to_string()),
            hash_target: "target".to_string(),
            error: "a step failed".to_string(),
            backup_path: Some("/backups/b".to_string()),
            interruptions: 0,
            failed_at: "2027-01-01T00:00:00Z".to_string(),
        };
        std::fs::write(
            nodespace_core::db::upgrade::failure_path(&db_path),
            serde_json::to_string(&failure).unwrap(),
        )
        .unwrap();
        let before = sha256(&db_path);
        let marker = dir.path().join("incompatible-database.json");

        let err = match open_default_database(
            dir.path().join("databases.toml"),
            &marker,
            &db_path,
            test_context(),
        )
        .await
        {
            Ok(_) => panic!("a default whose upgrade failed must stop startup"),
            Err(e) => e,
        };

        let mismatch = SchemaMismatch::find_in(&err)
            .unwrap_or_else(|| panic!("expected a SchemaMismatch, got: {err:#}"));
        assert_eq!(
            mismatch.level,
            Some(LevelRefusal::UpgradeFailed(failure.clone()))
        );
        let recorded: nodespace_types::IncompatibleDatabase =
            serde_json::from_slice(&std::fs::read(&marker).expect("the marker is written"))
                .unwrap();
        assert_eq!(recorded.upgrade_failure, Some(failure));
        assert!(
            recorded.detail.contains("/backups/b"),
            "{}",
            recorded.detail
        );
        assert_eq!(
            sha256(&db_path),
            before,
            "the refused default is byte-identical"
        );
        assert!(
            incompatible_database::stop_cleanly_on_incompatible_database(Err(err)).is_ok(),
            "the refusal ends the daemon with exit status 0"
        );
    }
}

#[cfg(test)]
mod tray_mode_tests {
    use super::*;

    pub(super) fn argv(extra: &[&str]) -> Vec<String> {
        std::iter::once("nodespaced")
            .chain(extra.iter().copied())
            .map(String::from)
            .collect()
    }

    #[test]
    fn bare_launch_is_headless() {
        assert!(!tray_mode(&argv(&[])));
    }

    #[test]
    fn tray_flag_opts_into_tray_mode() {
        assert!(tray_mode(&argv(&[TRAY_FLAG])));
    }
}

#[cfg(test)]
mod unrecognized_arg_tests {
    use super::tray_mode_tests::argv;
    use super::*;

    /// A flag an earlier release answered and this one refuses. Built from
    /// fragments so this file's own text does not contain it: the boundary
    /// ratchet counts occurrences of the literal, and a test that guards
    /// against the flag must not add one.
    const RETIRED_EDITION_FLAG: &str = concat!("--", "edition");

    #[test]
    fn bare_launch_has_nothing_unrecognized() {
        assert_eq!(first_unrecognized_arg(&argv(&[])), None);
    }

    #[test]
    fn tray_flag_is_recognized() {
        assert_eq!(first_unrecognized_arg(&argv(&[TRAY_FLAG])), None);
    }

    /// The launchers register the daemon with `LAUNCHER_ARGS`, so a list this
    /// daemon rejects would leave every registered daemon exiting with status 2.
    /// A daemon built elsewhere on core's crates parses the same list in its
    /// own tests.
    #[test]
    fn every_launcher_argument_is_recognized() {
        let argv = argv(&nodespace_daemon::LAUNCHER_ARGS);
        assert_eq!(first_unrecognized_arg(&argv), None);
    }

    #[test]
    fn the_launcher_arguments_put_the_daemon_in_tray_mode() {
        assert!(tray_mode(&argv(&nodespace_daemon::LAUNCHER_ARGS)));
    }

    #[test]
    fn argv0_is_never_judged() {
        let only_program_name = vec!["--not-an-argument".to_string()];
        assert_eq!(first_unrecognized_arg(&only_program_name), None);
    }

    #[test]
    fn unknown_flags_are_reported() {
        for flag in ["--help", "--no-such-flag", "-h", "stray-positional"] {
            assert_eq!(first_unrecognized_arg(&argv(&[flag])), Some(flag));
        }
    }

    #[test]
    fn the_retired_flag_is_reported_alone_and_beside_a_valid_one() {
        assert_eq!(
            first_unrecognized_arg(&argv(&[RETIRED_EDITION_FLAG])),
            Some(RETIRED_EDITION_FLAG)
        );
        assert_eq!(
            first_unrecognized_arg(&argv(&[TRAY_FLAG, RETIRED_EDITION_FLAG])),
            Some(RETIRED_EDITION_FLAG)
        );
    }

    #[test]
    fn the_first_of_several_unknown_arguments_is_reported() {
        assert_eq!(
            first_unrecognized_arg(&argv(&[TRAY_FLAG, "--first", "--second"])),
            Some("--first")
        );
    }
}

/// Headless server loop. Used by Linux CI and any environment without a
/// display server. Shutdown is signal-driven (SIGTERM / SIGINT), there is
/// no tray.
///
/// Wrapped by the same two watchdogs [`serve_grpc`] uses (see
/// [`watch_for_shutdown_signal`] and [`drain_and_release_gpu`]) — this path
/// used to call `serve_with_incoming_shutdown`/`shutdown_all`/
/// `release_shared_gpu` directly, with no timeout anywhere, so a stall
/// anywhere in shutdown had no bound at all and no forced exit to fall back
/// on. That gap was real, not theoretical: it is exactly how a `nodespaced`
/// with no client ever attached turned out to require `SIGKILL` after
/// `SIGTERM`/`SIGINT` — see [`tray_mode`]'s own doc comment for how that hang
/// was actually root-caused (a *different* bug, in `main`'s tray-mode
/// default, not in the drain logic here). This wiring stays regardless,
/// as real protection for this path against a future stall in either
/// segment, matching [`drain_and_release_gpu`]'s own reasoning for keeping
/// its watchdog even once its originally-suspected segment was cleared.
#[cfg(unix)]
async fn serve_headless() -> Result<()> {
    use nodespace_daemon::peer_auth::owner_only_incoming;

    let sock = socket_path();
    let db_path = resolve_db_path()?;

    tracing::info!(requested_db_path = %db_path.display(), sock = %sock.display(), "Starting nodespaced (headless)");

    let shutdown = install_shutdown_handler().context("Failed to install signal handlers")?;
    // _model_task: dropping a JoinHandle does not cancel the task in tokio — it detaches.
    let (shared, _model_task) =
        build_shared_services(DaemonExtensions::none().binary_version(env!("CARGO_PKG_VERSION")))
            .await?;
    // The dialog check and the approval key, before any database is opened.
    let presence = install_approval_services(&shared);
    // A launched agent session is told where this daemon serves, so the
    // `nodespace` commands run inside it reach this daemon.
    shared.context.pty_manager.set_daemon_socket(sock.clone());
    let (manager, bundle) = open_default_database(
        DatabaseManager::default_registry_path()?,
        &incompatible_database::marker_path()?,
        &db_path,
        shared.context.clone(),
    )
    .await?;
    // Reap idle non-default databases so a switched-away database stops consuming
    // compute (ADR-053: per-database compute scoping).
    manager.spawn_idle_reaper();
    let shared_model = shared.context.model.clone();
    let shutdown_manager = manager.clone();

    if let Some(parent) = sock.parent() {
        // Owner-only from birth (and re-restricted if it already existed at a
        // wider mode) — this directory is what `bind_uds_owner_only` checks
        // fail-closed before binding, and what closes the bind-to-chmod window
        // on the socket itself (ADR-052).
        create_dir_owner_only(parent)
            .await
            .with_context(|| format!("Failed to create socket directory: {}", parent.display()))?;
    }
    let _ = tokio::fs::remove_file(&sock).await;
    let listener = bind_uds_owner_only(&sock)?;

    let (wrapped_shutdown, serve_drain_watchdog) = watch_for_shutdown_signal(
        shutdown,
        shared.context.serving_ended.clone(),
        SHUTDOWN_WATCHDOG_TIMEOUT,
        force_exit_on_serve_drain_timeout,
    );

    tracing::info!(sock = %sock.display(), "gRPC server listening");

    let sock_cleanup = sock.clone();
    let base_services = BaseServices {
        node_service: bundle.node_service_grpc.clone(),
        agent_session: bundle.agent_session.clone(),
        import: bundle.import.clone(),
        local_agent: bundle.local_agent.clone(),
        embeddings: bundle.embeddings_service_grpc.clone(),
        database: DatabaseServiceImpl::new(manager.clone()),
        secrets: SecretServiceImpl::keychain_with_presence(presence),
    };
    let serve_result = build_base_router(
        Server::builder().layer(DbManagerLayer::new(manager)),
        base_services,
    )
    .serve_with_incoming_shutdown(owner_only_incoming(listener), wrapped_shutdown)
    .await;
    // Defuse before propagating a possible `Err` below: the watchdog is armed
    // the instant shutdown is signaled, independent of how
    // `serve_with_incoming_shutdown` itself resolves, so an early `?` on the
    // error path must not skip defusing it -- an orphaned armed watchdog
    // would otherwise force `std::process::exit(0)` later (e.g. during
    // runtime teardown), silently turning a real failure into a reported
    // success.
    defuse_serve_drain_watchdog(&serve_drain_watchdog);
    serve_result.context("gRPC server terminated with error")?;
    let _ = tokio::fs::remove_file(&sock_cleanup).await;
    // Drain every open database's compute, then release the shared GPU once.
    drain_and_release_gpu(shutdown_manager, shared_model).await;
    Ok(())
}

/// Tray-driven server loop. Shutdown is owned by [`tray::TrayController`];
/// signal handlers still apply so packaged installs can `kill -TERM` the
/// daemon without going through the menu.
#[cfg(unix)]
async fn serve_grpc(controller: tray::TrayController) -> Result<()> {
    use nodespace_daemon::peer_auth::owner_only_incoming;

    let sock = socket_path();
    let db_path = resolve_db_path()?;

    tracing::info!(requested_db_path = %db_path.display(), sock = %sock.display(), "Starting nodespaced (tray)");

    let signal_shutdown =
        install_shutdown_handler().context("Failed to install signal handlers")?;
    // _model_task: dropping a JoinHandle does not cancel the task in tokio — it detaches.
    let (shared, _model_task) =
        build_shared_services(DaemonExtensions::none().binary_version(env!("CARGO_PKG_VERSION")))
            .await?;
    // The dialog check and the approval key, before any database is opened.
    let presence = install_approval_services(&shared);
    // A launched agent session is told where this daemon serves, so the
    // `nodespace` commands run inside it reach this daemon.
    shared.context.pty_manager.set_daemon_socket(sock.clone());
    let (manager, bundle) = open_default_database(
        DatabaseManager::default_registry_path()?,
        &incompatible_database::marker_path()?,
        &db_path,
        shared.context.clone(),
    )
    .await?;
    // Reap idle non-default databases so a switched-away database stops consuming
    // compute (ADR-053: per-database compute scoping).
    manager.spawn_idle_reaper();
    // Fill the tray's Databases submenu and keep it in step. The registry is built
    // here, after the tray loop is already running, so the tray cannot be handed it
    // at startup — it is told instead. Safe if the tray hasn't finished
    // initializing: the snapshot is held and applied when it does.
    spawn_tray_database_sync(controller.clone(), manager.clone());
    let shared_model = shared.context.model.clone();
    let shutdown_manager = manager.clone();

    if let Some(parent) = sock.parent() {
        // Owner-only from birth (and re-restricted if it already existed at a
        // wider mode) — this directory is what `bind_uds_owner_only` checks
        // fail-closed before binding, and what closes the bind-to-chmod window
        // on the socket itself (ADR-052).
        create_dir_owner_only(parent)
            .await
            .with_context(|| format!("Failed to create socket directory: {}", parent.display()))?;
    }
    let _ = tokio::fs::remove_file(&sock).await;
    let listener = bind_uds_owner_only(&sock)?;

    let shutdown_controller = controller.clone();
    let (combined_shutdown, serve_drain_watchdog) = watch_for_shutdown_signal(
        async move {
            tokio::select! {
                _ = signal_shutdown => tracing::info!("OS signal triggered shutdown"),
                _ = shutdown_controller.shutdown() => tracing::info!("Tray Quit triggered shutdown"),
            }
        },
        shared.context.serving_ended.clone(),
        SHUTDOWN_WATCHDOG_TIMEOUT,
        force_exit_on_serve_drain_timeout,
    );

    tracing::info!(sock = %sock.display(), "gRPC server listening");

    let sock_cleanup = sock.clone();
    let base_services = BaseServices {
        node_service: bundle.node_service_grpc.clone(),
        agent_session: bundle.agent_session.clone(),
        import: bundle.import.clone(),
        local_agent: bundle.local_agent.clone(),
        embeddings: bundle.embeddings_service_grpc.clone(),
        database: DatabaseServiceImpl::new(manager.clone()),
        secrets: SecretServiceImpl::keychain_with_presence(presence),
    };
    let serve_result = build_base_router(
        Server::builder()
            .layer(TrayMetricsLayer::new(controller))
            .layer(DbManagerLayer::new(manager)),
        base_services,
    )
    .serve_with_incoming_shutdown(owner_only_incoming(listener), combined_shutdown)
    .await;
    // See the Unix `serve_headless` comment on the equivalent line: defuse
    // before propagating, so an `Err` here can't leave the watchdog armed.
    defuse_serve_drain_watchdog(&serve_drain_watchdog);
    serve_result.context("gRPC server terminated with error")?;
    let _ = tokio::fs::remove_file(&sock_cleanup).await;
    drain_and_release_gpu(shutdown_manager, shared_model).await;
    Ok(())
}

/// Newtype so we can implement tonic's `Connected` for `NamedPipeServer`.
/// `NamedPipeServer` is a transport; tonic's blanket bound requires `Connected`
/// on stream items so it can extract peer metadata for request extensions.
#[cfg(windows)]
struct NamedPipeConn(tokio::net::windows::named_pipe::NamedPipeServer);

#[cfg(windows)]
impl tonic::transport::server::Connected for NamedPipeConn {
    type ConnectInfo = ();
    fn connect_info(&self) -> Self::ConnectInfo {}
}

#[cfg(windows)]
impl tokio::io::AsyncRead for NamedPipeConn {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

#[cfg(windows)]
impl tokio::io::AsyncWrite for NamedPipeConn {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// Headless server loop for Windows — uses a Named Pipe instead of UDS.
///
/// Wrapped by the same two watchdogs [`serve_grpc`] uses (see
/// [`watch_for_shutdown_signal`] and [`drain_and_release_gpu`]) rather than
/// calling the drain steps directly, for the same reason the Unix headless
/// loop is: see [`tray_mode`]'s own doc comment for the root cause this
/// closes off. (Not a cross-reference to the Unix `serve_headless` --
/// `#[cfg(unix)]` items like it don't exist in a Windows build, so an
/// intra-doc link to one here would silently resolve to nothing useful.)
#[cfg(windows)]
async fn serve_headless() -> Result<()> {
    use tokio_util::sync::CancellationToken;

    let name = pipe_name();
    let db_path = resolve_db_path()?;

    tracing::info!(requested_db_path = %db_path.display(), pipe = %name, "Starting nodespaced (headless, Windows)");

    let shutdown = install_shutdown_handler().context("Failed to install signal handlers")?;
    // _model_task: dropping a JoinHandle does not cancel the task in tokio — it detaches.
    let (shared, _model_task) =
        build_shared_services(DaemonExtensions::none().binary_version(env!("CARGO_PKG_VERSION")))
            .await?;
    // The dialog check and the approval key, before any database is opened.
    let presence = install_approval_services(&shared);
    // A launched agent session is told where this daemon serves, so the
    // `nodespace` commands run inside it reach this daemon.
    shared
        .context
        .pty_manager
        .set_daemon_socket(std::path::PathBuf::from(&name));
    let (manager, bundle) = open_default_database(
        DatabaseManager::default_registry_path()?,
        &incompatible_database::marker_path()?,
        &db_path,
        shared.context.clone(),
    )
    .await?;
    // Reap idle non-default databases so a switched-away database stops consuming
    // compute (ADR-053: per-database compute scoping).
    manager.spawn_idle_reaper();
    let shared_model = shared.context.model.clone();
    let shutdown_manager = manager.clone();

    // Claim the pipe name exclusively, with an owner-only DACL, before doing
    // anything else gRPC-related (ADR-052): fails loudly right here, at
    // startup, if another local process already owns or squatted this name,
    // instead of silently serving on a pipe reachable by every local
    // principal.
    let first_instance = create_owner_only_pipe(&name, true).with_context(|| {
        format!(
            "Failed to claim Named Pipe {name} (already in use, or squatted by another process?)"
        )
    })?;

    // CancellationToken is cloned into the acceptor stream so that
    // `server.connect().await` races against shutdown rather than blocking
    // indefinitely after tonic stops polling the stream.
    let cancel = CancellationToken::new();
    let cancel_stream = cancel.clone();
    let (wrapped_shutdown, serve_drain_watchdog) = watch_for_shutdown_signal(
        async move {
            shutdown.await;
            cancel.cancel();
        },
        shared.context.serving_ended.clone(),
        SHUTDOWN_WATCHDOG_TIMEOUT,
        force_exit_on_serve_drain_timeout,
    );

    tracing::info!(pipe = %name, "gRPC server listening (Named Pipe, owner-only DACL)");

    let incoming = {
        let name = name.clone();
        async_stream::stream! {
            // The first instance was already claimed above (with
            // `first_pipe_instance(true)`, so pipe-squatting fails loudly at
            // startup rather than here). Every later instance -- serving the
            // next client after the current one disconnects -- reuses the
            // name this daemon already owns, so it must pass `false`:
            // `first_pipe_instance(true)` only ever succeeds for the very
            // first instance of a name.
            let mut next = Some(first_instance);
            loop {
                let server = match next.take() {
                    Some(server) => server,
                    None => match create_owner_only_pipe(&name, false) {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::error!(error = %e, "Failed to create Named Pipe server instance");
                            yield Err(e);
                            return;
                        }
                    },
                };
                tokio::select! {
                    res = server.connect() => {
                        if let Err(e) = res { yield Err(e); return; }
                        yield Ok::<_, std::io::Error>(NamedPipeConn(server));
                    }
                    _ = cancel_stream.cancelled() => return,
                }
            }
        }
    };

    let base_services = BaseServices {
        node_service: bundle.node_service_grpc.clone(),
        agent_session: bundle.agent_session.clone(),
        import: bundle.import.clone(),
        local_agent: bundle.local_agent.clone(),
        embeddings: bundle.embeddings_service_grpc.clone(),
        database: DatabaseServiceImpl::new(manager.clone()),
        secrets: SecretServiceImpl::keychain_with_presence(presence),
    };
    let serve_result = build_base_router(
        Server::builder().layer(DbManagerLayer::new(manager)),
        base_services,
    )
    .serve_with_incoming_shutdown(incoming, wrapped_shutdown)
    .await;
    // See the Unix `serve_headless` comment on the equivalent line: defuse
    // before propagating, so an `Err` here can't leave the watchdog armed.
    defuse_serve_drain_watchdog(&serve_drain_watchdog);
    serve_result.context("gRPC server terminated with error")?;
    // Drain every open database's compute, then release the shared GPU once.
    drain_and_release_gpu(shutdown_manager, shared_model).await;
    Ok(())
}

/// Tray-driven server loop for Windows — uses a Named Pipe instead of UDS.
#[cfg(windows)]
async fn serve_grpc(controller: tray::TrayController) -> Result<()> {
    use tokio_util::sync::CancellationToken;

    let name = pipe_name();
    let db_path = resolve_db_path()?;

    tracing::info!(requested_db_path = %db_path.display(), pipe = %name, "Starting nodespaced (tray, Windows)");

    let signal_shutdown =
        install_shutdown_handler().context("Failed to install signal handlers")?;
    // _model_task: dropping a JoinHandle does not cancel the task in tokio — it detaches.
    let (shared, _model_task) =
        build_shared_services(DaemonExtensions::none().binary_version(env!("CARGO_PKG_VERSION")))
            .await?;
    // The dialog check and the approval key, before any database is opened.
    let presence = install_approval_services(&shared);
    // A launched agent session is told where this daemon serves, so the
    // `nodespace` commands run inside it reach this daemon.
    shared
        .context
        .pty_manager
        .set_daemon_socket(std::path::PathBuf::from(&name));
    let (manager, bundle) = open_default_database(
        DatabaseManager::default_registry_path()?,
        &incompatible_database::marker_path()?,
        &db_path,
        shared.context.clone(),
    )
    .await?;
    // Reap idle non-default databases so a switched-away database stops consuming
    // compute (ADR-053: per-database compute scoping).
    manager.spawn_idle_reaper();
    // Fill the tray's Databases submenu and keep it in step. The registry is built
    // here, after the tray loop is already running, so the tray cannot be handed it
    // at startup — it is told instead. Safe if the tray hasn't finished
    // initializing: the snapshot is held and applied when it does.
    spawn_tray_database_sync(controller.clone(), manager.clone());
    let shared_model = shared.context.model.clone();
    let shutdown_manager = manager.clone();

    let shutdown_controller = controller.clone();
    let (combined_shutdown, serve_drain_watchdog) = watch_for_shutdown_signal(
        async move {
            tokio::select! {
                _ = signal_shutdown => tracing::info!("OS signal triggered shutdown"),
                _ = shutdown_controller.shutdown() => tracing::info!("Tray Quit triggered shutdown"),
            }
        },
        shared.context.serving_ended.clone(),
        SHUTDOWN_WATCHDOG_TIMEOUT,
        force_exit_on_serve_drain_timeout,
    );

    // Claim the pipe name exclusively, with an owner-only DACL, before doing
    // anything else gRPC-related (ADR-052): fails loudly right here, at
    // startup, if another local process already owns or squatted this name.
    // See the doc comment on `create_owner_only_pipe` for the full guarantee
    // and how it was verified.
    let first_instance = create_owner_only_pipe(&name, true).with_context(|| {
        format!(
            "Failed to claim Named Pipe {name} (already in use, or squatted by another process?)"
        )
    })?;

    tracing::info!(pipe = %name, "gRPC server listening (Named Pipe, owner-only DACL)");

    let cancel = CancellationToken::new();
    let cancel_stream = cancel.clone();
    let incoming = {
        let name = name.clone();
        async_stream::stream! {
            // See the equivalent comment in `serve_headless`: the first
            // instance is already claimed above; every later instance in
            // this loop must pass `false`.
            let mut next = Some(first_instance);
            loop {
                let server = match next.take() {
                    Some(server) => server,
                    None => match create_owner_only_pipe(&name, false) {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::error!(error = %e, "Failed to create Named Pipe server instance");
                            yield Err(e);
                            return;
                        }
                    },
                };
                tokio::select! {
                    res = server.connect() => {
                        if let Err(e) = res { yield Err(e); return; }
                        yield Ok::<_, std::io::Error>(NamedPipeConn(server));
                    }
                    _ = cancel_stream.cancelled() => return,
                }
            }
        }
    };

    let base_services = BaseServices {
        node_service: bundle.node_service_grpc.clone(),
        agent_session: bundle.agent_session.clone(),
        import: bundle.import.clone(),
        local_agent: bundle.local_agent.clone(),
        embeddings: bundle.embeddings_service_grpc.clone(),
        database: DatabaseServiceImpl::new(manager.clone()),
        secrets: SecretServiceImpl::keychain_with_presence(presence),
    };
    let serve_result = build_base_router(
        Server::builder()
            .layer(TrayMetricsLayer::new(controller))
            .layer(DbManagerLayer::new(manager)),
        base_services,
    )
    .serve_with_incoming_shutdown(incoming, async move {
        combined_shutdown.await;
        cancel.cancel();
    })
    .await;
    // See the Unix `serve_headless` comment on the equivalent line: defuse
    // before propagating, so an `Err` here can't leave the watchdog armed.
    defuse_serve_drain_watchdog(&serve_drain_watchdog);
    serve_result.context("gRPC server terminated with error")?;
    drain_and_release_gpu(shutdown_manager, shared_model).await;
    Ok(())
}

/// Release the process-global GPU context after every database has been drained
/// (ADR-053: per-database compute scoping).
///
/// `DatabaseManager::shutdown_all` has already dropped each database's embedding
/// processor, so this releases the single shared NLP engine's GPU context
/// exactly once. `release_gpu_context` is one-way and global — it must never run
/// on a per-database close, only here on daemon shutdown. A short settle lets any
/// in-flight batch unwind before the model is torn down.
async fn release_shared_gpu(model: &watch::Receiver<Option<Arc<EmbeddingService>>>) {
    let Some(nlp) = model.borrow().clone() else {
        return; // no model was ever loaded
    };
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    tracing::info!("Releasing GPU context...");
    nlp.release_gpu_context();
    tracing::info!("GPU context released");
}

/// Install the shutdown signal future at boot time so a failure to register
/// the handlers becomes a startup error rather than a silent runtime fault.
///
/// On Unix we listen for SIGTERM and SIGINT. On other platforms we fall back
/// to `tokio::signal::ctrl_c`, which fails synchronously here only if the
/// platform doesn't support it.
#[cfg(unix)]
fn install_shutdown_handler() -> Result<impl std::future::Future<Output = ()>> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut sigterm = signal(SignalKind::terminate()).context("install SIGTERM handler")?;
    let mut sigint = signal(SignalKind::interrupt()).context("install SIGINT handler")?;

    Ok(async move {
        tokio::select! {
            _ = sigterm.recv() => tracing::info!("SIGTERM received — initiating graceful shutdown"),
            _ = sigint.recv()  => tracing::info!("SIGINT received — initiating graceful shutdown"),
        }
    })
}

#[cfg(not(unix))]
fn install_shutdown_handler() -> Result<impl std::future::Future<Output = ()>> {
    Ok(async {
        match tokio::signal::ctrl_c().await {
            Ok(()) => tracing::info!("Ctrl-C received — initiating graceful shutdown"),
            Err(e) => tracing::error!(error = %e, "ctrl_c handler failed; shutting down"),
        }
    })
}

#[cfg(all(test, unix))]
mod uds_permission_tests {
    use super::bind_uds_owner_only;
    use std::os::unix::fs::PermissionsExt;

    fn mode_of(path: &std::path::Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    // The UDS is the local authorization boundary (ADR-052): after bind it
    // must be 0o600 regardless of what the directory's own owner-only mode
    // would otherwise have let the ambient umask produce. Deliberately does
    // NOT touch the process umask — see the note on
    // `binding_the_socket_does_not_corrupt_a_concurrently_created_directory`
    // below for why.
    #[tokio::test]
    async fn bind_uds_owner_only_is_0o600() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let sock = dir.path().join("test.sock");

        let listener = bind_uds_owner_only(&sock).expect("bind should succeed");

        assert_eq!(
            mode_of(&sock),
            0o600,
            "socket must be owner-only once bound"
        );
        drop(listener);
    }

    // The owner-only socket directory is what makes the window between `bind`
    // and the chmod harmless, so a directory anyone else can traverse must
    // fail closed rather than bind and hope (ADR-052).
    #[tokio::test]
    async fn bind_uds_owner_only_refuses_a_group_or_other_reachable_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let sock = dir.path().join("test.sock");

        let err = bind_uds_owner_only(&sock).unwrap_err().to_string();

        assert!(
            err.contains("group/other can reach"),
            "a traversable socket directory must be refused, got: {err}"
        );
        assert!(!sock.exists(), "nothing may be bound when the check fails");
    }

    /// Regression test for a flakiness class where binding the daemon's UDS
    /// must never perturb ambient-umask-governed directory creation happening
    /// concurrently elsewhere in the process. `cargo test` runs the whole
    /// suite on one process's thread pool, so the old implementation — which
    /// narrowed the process-global umask to `0o177` around `bind()` — could
    /// strip the execute bit off a directory *any other test* created via
    /// `DirBuilder`/`tempfile::tempdir()` (both default to `0o777` shaped only
    /// by the ambient umask) at that instant, leaving it unusable:
    /// `Permission denied (os error 13)` on a path the victim test had just
    /// created itself.
    ///
    /// This test does not mutate the process umask itself — doing so here
    /// would reintroduce exactly that hazard against every other test running
    /// concurrently in this binary. Instead it drives a real bind concurrently
    /// (barrier-synced, on a second OS thread) with a directory creation under
    /// whatever ambient umask this test process already has, and asserts the
    /// concurrently-created directory ends up bit-for-bit identical to one
    /// created with no bind in flight at all — i.e. the bind has zero
    /// observable effect on it. If `bind_uds_owner_only` ever narrows the
    /// process umask again, this has a real (timing-dependent, like the
    /// original bug) chance of catching it; it can never itself corrupt a
    /// sibling test's directory, unlike the mutation it guards against.
    #[tokio::test]
    async fn binding_the_socket_does_not_corrupt_a_concurrently_created_directory() {
        use std::sync::{Arc, Barrier};

        // Baseline: what a solo directory creation looks like under today's
        // ambient umask, no bind happening at all.
        let baseline_parent = tempfile::tempdir().expect("baseline tempdir");
        let baseline_dir = baseline_parent.path().join("baseline");
        std::fs::DirBuilder::new()
            .create(&baseline_dir)
            .expect("baseline mkdir");
        let expected_mode = mode_of(&baseline_dir);
        assert_eq!(
            expected_mode & 0o100,
            0o100,
            "precondition: the ambient test-runner umask must not already strip \
             the owner-execute bit, or this test can't tell corruption from baseline"
        );

        let bind_dir = tempfile::tempdir().expect("bind tempdir");
        std::fs::set_permissions(bind_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let sock = bind_dir.path().join("concurrent.sock");

        let victim_parent = tempfile::tempdir().expect("victim tempdir");
        let victim_dir = victim_parent.path().join("victim");

        let barrier = Arc::new(Barrier::new(2));
        let victim_barrier = barrier.clone();
        let victim_dir_thread = victim_dir.clone();
        let victim_handle = std::thread::spawn(move || {
            victim_barrier.wait();
            // Mirrors tempfile::tempdir(): DirBuilder at the OS default 0o777,
            // shaped only by the ambient umask — exactly what a concurrently
            // running unrelated test creates.
            std::fs::DirBuilder::new()
                .create(&victim_dir_thread)
                .expect("victim mkdir")
        });

        barrier.wait();
        let listener = bind_uds_owner_only(&sock);
        victim_handle.join().expect("victim thread panicked");
        let listener = listener.expect("bind should succeed");

        assert_eq!(
            mode_of(&victim_dir),
            expected_mode,
            "a directory created concurrently with the UDS bind must come out \
             identical to one created with no bind in flight — a mismatch means \
             bind_uds_owner_only is once again perturbing the process-global umask"
        );

        // The literal symptom from the linked issues: prove the directory is
        // actually usable, not merely correctly-moded.
        std::fs::write(victim_dir.join("f"), b"ok")
            .expect("victim dir must remain traversable/writable after a concurrent bind");

        drop(listener);
    }
}

#[cfg(all(test, windows))]
mod pipe_permission_tests {
    use super::{create_owner_only_pipe, current_user_sid_string, owner_only_security_attributes};

    /// A pipe name unique to this test run, so concurrently running tests in
    /// this same `cargo test` process (the default) never collide on a name.
    fn unique_pipe_name(tag: &str) -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!(
            r"\\.\pipe\nodespace-daemon-test-{tag}-{}-{n}",
            std::process::id()
        )
    }

    #[test]
    fn current_user_sid_string_returns_a_real_sid() {
        let sid = current_user_sid_string().expect("must be able to read the current user's SID");
        assert!(
            sid.starts_with("S-1-"),
            "expected an SDDL SID string (S-1-...), got: {sid}"
        );
    }

    #[test]
    fn owner_only_security_attributes_builds_a_non_null_descriptor() {
        let mut sa = owner_only_security_attributes().expect("must build owner-only attrs");
        assert!(
            !sa.as_mut_ptr().is_null(),
            "SECURITY_ATTRIBUTES pointer must be non-null"
        );
    }

    // The instance that claims a pipe name must succeed with
    // `first_pipe_instance(true)` -- this is the "no squatter got here first"
    // happy path (ADR-052).
    #[tokio::test]
    async fn create_owner_only_pipe_claims_an_unused_name() {
        let name = unique_pipe_name("claim");
        let server = create_owner_only_pipe(&name, true);
        assert!(
            server.is_ok(),
            "claiming a never-before-used pipe name must succeed: {:?}",
            server.err()
        );
    }

    // The squatting scenario from the issue: something already owns the pipe
    // name (a malicious process, or -- as tested here -- this daemon's own
    // earlier instance) when a `first_pipe_instance(true)` claim is
    // attempted. That claim must fail loudly rather than silently succeed as
    // a second instance (ADR-052).
    #[tokio::test]
    async fn create_owner_only_pipe_first_instance_true_fails_against_an_already_owned_name() {
        let name = unique_pipe_name("squat");
        let _first = create_owner_only_pipe(&name, true).expect("first claim must succeed");

        let second_claim = create_owner_only_pipe(&name, true);
        assert!(
            second_claim.is_err(),
            "a second first_pipe_instance(true) claim against an already-owned \
             name must fail, not silently succeed"
        );
    }

    // Once this daemon has legitimately claimed the name, serving the next
    // client (the normal serial-reconnect flow) must keep working with
    // `first_pipe_instance(false)`.
    #[tokio::test]
    async fn create_owner_only_pipe_first_instance_false_succeeds_after_the_name_is_claimed() {
        let name = unique_pipe_name("reconnect");
        let _first = create_owner_only_pipe(&name, true).expect("first claim must succeed");

        let second_instance = create_owner_only_pipe(&name, false);
        assert!(
            second_instance.is_ok(),
            "a subsequent instance for the next client must succeed once the \
             name is legitimately owned: {:?}",
            second_instance.err()
        );
    }

    // Not just "it compiled and didn't error" -- read the security descriptor
    // actually attached to a live pipe handle back via the same Win32 API
    // `icacls`/`Get-Acl` are built on, and confirm it matches the intended
    // owner-only DACL: the current user as owner, and exactly one DACL ACE
    // (granting that same user access), with no ACE for `Everyone`,
    // `Authenticated Users`, or any other principal.
    #[tokio::test]
    async fn owner_only_dacl_is_actually_attached_to_the_live_pipe_handle() {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{LocalFree, HANDLE, HLOCAL};
        use windows_sys::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_KERNEL_OBJECT,
        };
        use windows_sys::Win32::Security::{
            DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        };

        let sid = current_user_sid_string().expect("must read current user SID");
        let name = unique_pipe_name("readback");
        let server = create_owner_only_pipe(&name, true).expect("claim must succeed");

        let sddl = unsafe {
            let handle = server.as_raw_handle() as HANDLE;
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            let status = GetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            );
            assert_eq!(status, 0, "GetSecurityInfo must succeed on the live handle");

            let mut sddl_ptr: *mut u16 = std::ptr::null_mut();
            let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut sddl_ptr,
                std::ptr::null_mut(),
            );
            assert_ne!(ok, 0, "converting the live descriptor to SDDL must succeed");
            let rendered = super::pwstr_to_string(sddl_ptr);
            if !sddl_ptr.is_null() {
                LocalFree(sddl_ptr as HLOCAL);
            }
            LocalFree(sd as HLOCAL);
            rendered
        };

        assert!(
            sddl.starts_with(&format!("O:{sid}")),
            "owner must be the current user, got: {sddl}"
        );
        // Windows resolves the GENERIC_ALL we asked for into the pipe (file)
        // object type's specific equivalent, FILE_ALL_ACCESS, when it
        // constructs the descriptor -- accept either spelling.
        assert!(
            sddl.contains(&format!("(A;;GA;;;{sid})"))
                || sddl.contains(&format!("(A;;FA;;;{sid})")),
            "DACL must grant the current user's SID access, got: {sddl}"
        );
        assert_eq!(
            sddl.matches("(A;").count(),
            1,
            "DACL must contain exactly one ACE (ours), got: {sddl}"
        );
        assert!(
            !sddl.contains(";;;WD)") && !sddl.contains(";;;AU)") && !sddl.contains(";;;BU)"),
            "DACL must not grant Everyone/Authenticated Users/Builtin Users \
             access, got: {sddl}"
        );
    }
}

/// The daemon must derive the same socket the desktop app dials *without*
/// `NODESPACED_SOCKET` in its environment.
///
/// The plist sets that variable, but `launchctl kickstart -k` restarts the job
/// definition launchd already has loaded rather than re-reading the plist, so a
/// daemon can outlive the variable that told it which socket to bind. When the
/// daemon's fallback was the unscoped `daemon.sock`, a dev daemon that lost the
/// variable bound a socket its own app never dialed: a healthy daemon serving
/// nobody, and an app reporting "daemon not running". Only the release build
/// was unaffected, because that is the flavour where the scoped and unscoped
/// names coincide — which is precisely why a test that checks a single flavour
/// would not have caught it.
#[cfg(all(test, unix))]
mod socket_fallback_flavour_tests {
    use super::default_socket_path_for;

    /// Both flavours, spelled out literally rather than re-derived from
    /// `nodespace_proto::socket`. The app side pins the identical two strings
    /// against its own resolver, so the two agree on values a change to the
    /// shared table cannot quietly move in lockstep.
    const EXPECTED: [(bool, &str); 2] = [
        (false, ".nodespace/daemon.sock"),
        (true, ".nodespace/daemon-dev.sock"),
    ];

    /// The fallback reads no environment, so this runs it against a home of
    /// its own and asserts the whole path.
    #[test]
    fn every_flavour_falls_back_to_its_own_scoped_socket() {
        let home = std::path::Path::new("/Users/someone");
        let state_dir = home.join(".nodespace");
        for (is_debug, expected) in EXPECTED {
            let resolved = default_socket_path_for(is_debug, &state_dir);
            assert_eq!(
                resolved,
                home.join(expected),
                "flavour (debug={is_debug}) fell back to {} — \
                 expected {expected} under the home. A daemon that binds a socket \
                 its own app does not dial is unreachable.",
                resolved.display()
            );
        }
    }

    /// The regression itself: before the fix, both flavours resolved to the
    /// release `daemon.sock`. Distinctness is what makes the fallback correct.
    #[test]
    fn flavours_do_not_collapse_onto_one_socket() {
        let state_dir = std::path::Path::new("/home/.nodespace");
        assert_ne!(
            default_socket_path_for(false, state_dir),
            default_socket_path_for(true, state_dir),
            "each build flavour must fall back to a distinct socket"
        );
    }

    /// `NODESPACED_SOCKET` stays an override, not a suggestion — the plist sets
    /// it, and the two-window dev setup depends on it winning over the default.
    /// Making the fallback flavour-scoped must not have demoted it.
    ///
    /// This is the one test in the binary that mutates `NODESPACED_SOCKET`, so
    /// it owns that variable outright: everything else here reads only `HOME`.
    #[test]
    fn the_env_override_still_wins_over_the_scoped_default() {
        let prev = std::env::var_os("NODESPACED_SOCKET");

        std::env::set_var("NODESPACED_SOCKET", "/tmp/ns-override.sock");
        assert_eq!(
            super::socket_path(),
            std::path::PathBuf::from("/tmp/ns-override.sock"),
            "NODESPACED_SOCKET must still override the scoped default"
        );

        std::env::remove_var("NODESPACED_SOCKET");
        let state_dir = nodespace_daemon::nodespace_dir().expect("a home");
        assert_eq!(
            super::socket_path(),
            super::default_socket_path_for(cfg!(debug_assertions), &state_dir),
            "with no override, socket_path must be exactly this build's scoped default"
        );

        match prev {
            Some(v) => std::env::set_var("NODESPACED_SOCKET", v),
            None => std::env::remove_var("NODESPACED_SOCKET"),
        }
    }
}

#[cfg(test)]
mod log_ansi_tests {
    use super::log_uses_ansi;

    #[test]
    fn colour_only_on_a_terminal_without_no_color() {
        assert!(log_uses_ansi(true, false));
        assert!(
            !log_uses_ansi(false, false),
            "a log file must be plain text"
        );
        assert!(!log_uses_ansi(true, true), "NO_COLOR wins");
    }
}

#[cfg(all(test, unix))]
mod same_user_peer_tests {
    use super::bind_uds_owner_only;
    use hyper_util::rt::TokioIo;
    use nodespace_daemon::peer_auth::owner_only_incoming;
    use nodespace_proto::nodespace::database_service_server::DatabaseService;
    use nodespace_proto::nodespace::{
        CreateDatabaseRequest, DatabaseInfo, ListDatabasesRequest, ListDatabasesResponse,
        RegisterDatabaseRequest, RemoveDatabaseRequest, RemoveDatabaseResponse,
        RenameDatabaseRequest, SetDefaultDatabaseRequest,
    };
    use nodespace_proto::{DatabaseServiceClient, DatabaseServiceServer};
    use tonic::transport::{Endpoint, Server, Uri};
    use tonic::{Request, Response, Status};
    use tower::service_fn;

    struct ListOnly;

    #[tonic::async_trait]
    impl DatabaseService for ListOnly {
        async fn list(
            &self,
            _: Request<ListDatabasesRequest>,
        ) -> Result<Response<ListDatabasesResponse>, Status> {
            Ok(Response::new(ListDatabasesResponse::default()))
        }
        async fn create(
            &self,
            _: Request<CreateDatabaseRequest>,
        ) -> Result<Response<DatabaseInfo>, Status> {
            Err(Status::unimplemented("test stub"))
        }
        async fn register(
            &self,
            _: Request<RegisterDatabaseRequest>,
        ) -> Result<Response<DatabaseInfo>, Status> {
            Err(Status::unimplemented("test stub"))
        }
        async fn remove(
            &self,
            _: Request<RemoveDatabaseRequest>,
        ) -> Result<Response<RemoveDatabaseResponse>, Status> {
            Err(Status::unimplemented("test stub"))
        }
        async fn set_default(
            &self,
            _: Request<SetDefaultDatabaseRequest>,
        ) -> Result<Response<DatabaseInfo>, Status> {
            Err(Status::unimplemented("test stub"))
        }
        async fn rename(
            &self,
            _: Request<RenameDatabaseRequest>,
        ) -> Result<Response<DatabaseInfo>, Status> {
            Err(Status::unimplemented("test stub"))
        }
        async fn take_upgrade_notice(
            &self,
            _: Request<nodespace_proto::nodespace::TakeUpgradeNoticeRequest>,
        ) -> Result<Response<nodespace_proto::nodespace::TakeUpgradeNoticeResponse>, Status>
        {
            Err(Status::unimplemented("test stub"))
        }
        async fn list_backups(
            &self,
            _: Request<nodespace_proto::nodespace::ListBackupsRequest>,
        ) -> Result<Response<nodespace_proto::nodespace::ListBackupsResponse>, Status> {
            Err(Status::unimplemented("test stub"))
        }
        async fn delete_backup(
            &self,
            _: Request<nodespace_proto::nodespace::DeleteBackupRequest>,
        ) -> Result<Response<nodespace_proto::nodespace::DeleteBackupResponse>, Status> {
            Err(Status::unimplemented("test stub"))
        }
    }

    // The production path: the socket bound by `bind_uds_owner_only`, served
    // through the real peer check. A same-user client is inside the boundary
    // and must be served.
    #[tokio::test]
    async fn same_user_client_is_served_through_the_production_peer_check() {
        let base = std::path::Path::new("/private/tmp");
        let base = if base.is_dir() {
            base
        } else {
            std::path::Path::new("/tmp")
        };
        let dir = tempfile::Builder::new()
            .prefix("ns-su-")
            .tempdir_in(base)
            .expect("tempdir");
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let sock = dir.path().join("s.sock");
        let listener = bind_uds_owner_only(&sock).expect("bind");
        let server = tokio::spawn(async move {
            Server::builder()
                .add_service(DatabaseServiceServer::new(ListOnly))
                .serve_with_incoming(owner_only_incoming(listener))
                .await
        });

        let path = sock.clone();
        let channel = Endpoint::from_static("http://localhost")
            .connect_with_connector(service_fn(move |_: Uri| {
                let path = path.clone();
                async move {
                    tokio::net::UnixStream::connect(&path)
                        .await
                        .map(TokioIo::new)
                }
            }))
            .await
            .expect("same-user client connects");
        DatabaseServiceClient::new(channel)
            .list(ListDatabasesRequest {})
            .await
            .expect("same-user RPC succeeds");
        server.abort();
    }

    // Both Unix serving paths must hand tonic the peer-checked stream. They
    // build routers with different layers, so no single helper can serve both;
    // this pins the source instead: no raw listener stream anywhere in the
    // daemon, and exactly two serving call sites, each through the check.
    // Needles are built from fragments so this test does not match itself.
    #[test]
    fn both_unix_serving_paths_use_the_peer_checked_stream() {
        let raw = ["Unix", "ListenerStream"].concat();
        let site = [
            ".serve_with_incoming_shutdown(",
            "owner_only_incoming(listener)",
        ]
        .concat();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![dir.clone()];
        let mut seen = 0;
        while let Some(d) = files.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let path = e.unwrap().path();
                if path.is_dir() {
                    files.push(path);
                } else if path.extension().is_some_and(|x| x == "rs") {
                    let src = std::fs::read_to_string(&path).unwrap();
                    assert!(
                        !src.contains(&raw),
                        "{} serves a raw listener stream",
                        path.display()
                    );
                    if path.file_name().unwrap() == "main.rs" {
                        seen = src.matches(&site).count();
                    }
                }
            }
        }
        assert_eq!(
            seen, 2,
            "serve_headless and serve_grpc must each serve through the peer check"
        );
    }
}
