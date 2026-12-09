//! Regression coverage for the `CloseRequested`-veto shutdown race: Tauri
//! fires `WindowEvent::CloseRequested` the instant the OS asks to close a
//! window — before the frontend's `onCloseRequested` veto (which flushes
//! pending writes first) has had any chance to run. `graceful_shutdown` must
//! never be driven from that event, only from `ExitRequested`/`Exit`, which
//! Tauri can't reach until the window has actually been destroyed. See
//! `handle_run_event`'s doc comment in `lib.rs` for the full reasoning.
//!
//! These use `tauri::test`'s `MockRuntime` (a real Tauri event bus and
//! window lifecycle, no webview/display) rather than plain unit tests,
//! because the bug this covers lived in *which* `RunEvent` variant triggers
//! shutdown — a mapping that only exists inside Tauri's actual window-close
//! machinery. Most of the types involved (`CloseRequestApi`, `ExitRequestApi`)
//! have no public constructor a hand-built `RunEvent` could stand in for
//! (confirmed against the `tauri` 2.11 source), so exercising the real
//! dispatch is the only faithful way to test the routing.

use std::sync::mpsc;
use std::time::Duration;

use tauri::Manager;

use super::{arm_quit_watchdog, graceful_shutdown, handle_run_event, ShutdownToken};

/// Bound on every synchronization wait below. Generous relative to
/// `MockRuntime::run()`'s own 1s idle-poll interval (it sleeps 1s between
/// checking for queued window messages — see the `tauri` source), but still
/// short enough that a real regression fails fast instead of hanging the
/// suite.
const WAIT: Duration = Duration::from_secs(10);

/// `graceful_shutdown` cancels the token on its first call and is a no-op —
/// not a panic, not a double-cancel, not un-cancelling — on every call
/// after. Mirrors `handle_run_event` calling it from both `ExitRequested`
/// and `Exit` for the same exit.
#[test]
fn graceful_shutdown_is_idempotent() {
    let app = tauri::test::mock_app();
    let token = ShutdownToken::new();
    app.manage(token.clone());
    let handle = app.handle().clone();

    assert!(!token.is_cancelled(), "token starts uncancelled");

    graceful_shutdown(&handle);
    assert!(token.is_cancelled(), "first call cancels the token");

    graceful_shutdown(&handle);
    assert!(
        token.is_cancelled(),
        "second call must be a harmless no-op, not a panic"
    );
}

/// `graceful_shutdown` removes the UI pid file setup wrote, at the path held
/// in the app's `UiPidFile` state. The path is a temp file, so the test never
/// reaches the pid file of a NodeSpace app running on the same machine; the
/// other tests here manage no `UiPidFile`, so their shutdowns remove nothing.
#[cfg(unix)]
#[test]
fn graceful_shutdown_removes_the_ui_pid_file_setup_wrote() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("ui-dev.pid");
    std::fs::write(&path, "4242").expect("write the pid file");

    let app = tauri::test::mock_app();
    app.manage(ShutdownToken::new());
    app.manage(crate::daemon_setup::UiPidFile::at(path.clone()));

    graceful_shutdown(app.handle());

    assert!(
        !path.exists(),
        "graceful_shutdown must remove the pid file held in the app's UiPidFile state"
    );
}

/// The actual regression. Drives a real (mocked) window through the exact
/// sequence the frontend produces when it vetoes a close to flush pending
/// writes — `CloseRequested` observed and prevented, then later an explicit
/// `destroy()` once the flush is done — through `handle_run_event`, the
/// same function `run()` wires into `app.run` in production.
///
/// Asserts the shutdown token is still live at the moment `CloseRequested`
/// is observed (the bug: the old code cancelled it right there, before the
/// frontend had decided anything) and only goes down once the window is
/// actually destroyed and the app exits. Reverting `handle_run_event`'s
/// `CloseRequested` arm to call `graceful_shutdown` (the pre-fix behavior)
/// makes this fail at the first assertion in [`drive_vetoed_close`].
///
/// MockRuntime has no real webview, so there's no JS `onCloseRequested`
/// listener for Tauri's own manager to detect — the mechanism that makes
/// Tauri hold every close open pending the frontend's decision in the real
/// app. This test stands in for that by calling `api.prevent_close()`
/// itself upon observing the event, which is the same signal Tauri's
/// manager would have sent on the listener's behalf.
///
/// `app.run()` returns only once the window is destroyed, so a stall anywhere
/// in the sequence blocks the thread running it for good. The sequence runs
/// on a thread of its own and this test waits for it for a bounded time: a
/// stall fails this test by name, reporting the last step the sequence
/// reached, and the rest of the suite goes on. Ending the process instead
/// would take every test still running in the binary down with it and leave
/// the run with no result line.
#[test]
fn close_requested_does_not_cancel_token_until_window_is_destroyed() {
    let (step_tx, step_rx) = mpsc::channel::<&'static str>();
    let (done_tx, done_rx) = mpsc::channel::<()>();

    let driver = std::thread::spawn(move || {
        drive_vetoed_close(&step_tx);
        let _ = done_tx.send(());
    });

    // A panic in the driver drops `done_tx` unsent, which ends the wait as
    // `Disconnected`; joining then raises that panic as this test's own.
    match done_rx.recv_timeout(WAIT * 3) {
        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            if let Err(panic) = driver.join() {
                std::panic::resume_unwind(panic);
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let last_step = step_rx.try_iter().last().unwrap_or("none");
            panic!(
                "the vetoed close did not finish within {:?}; the last step reached: {last_step}",
                WAIT * 3
            );
        }
    }
}

/// The sequence [`close_requested_does_not_cancel_token_until_window_is_destroyed`]
/// checks, from building the app to `app.run()` returning. It sends each step
/// it reaches on `step_tx`, so a stall reports where it stopped. The app is
/// built and run on the calling thread, because `MockRuntime`'s context may
/// only be used from one thread.
fn drive_vetoed_close(step_tx: &mpsc::Sender<&'static str>) {
    let app = tauri::test::mock_app();
    let token = ShutdownToken::new();
    app.manage(token.clone());

    let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .expect("failed to build mock window");
    let _ = step_tx.send("the app and its window were built");

    // Synchronizes the background "frontend" thread with the app's event
    // loop: it must not call close()/destroy() before the loop is actually
    // running (a message sent before `run()` starts is handled synchronously
    // and bypasses RunEvent delivery entirely — see `RuntimeContext::
    // send_message` in the `tauri` source), and it must not call destroy()
    // until this test has observed and recorded the CloseRequested state.
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let (close_observed_tx, close_observed_rx) = mpsc::channel::<()>();

    let bg_window = window.clone();
    let frontend_steps = step_tx.clone();
    let simulated_frontend = std::thread::spawn(move || {
        ready_rx
            .recv_timeout(WAIT)
            .expect("app never signalled RunEvent::Ready");
        bg_window.close().expect("close() failed");
        let _ = frontend_steps.send("the frontend asked to close the window");

        close_observed_rx
            .recv_timeout(WAIT)
            .expect("CloseRequested was never observed");
        // Mirrors the frontend calling `currentWindow.destroy()` once its
        // flush resolves (or hits its own timeout) — the only thing that can
        // actually close a window once a close-requested listener has
        // vetoed it.
        bg_window.destroy().expect("destroy() failed");
        let _ = frontend_steps.send("the frontend destroyed the window");
    });

    // Carries the token's cancelled-state observed *inside* the run-loop
    // callback back out to this test. A plain `let mut` captured by the
    // `move` closure below would NOT do this: `bool`/`Option<bool>` are
    // `Copy`, so the closure would silently mutate its own copy and this
    // outer scope would only ever see the initial value — a channel (or an
    // `Arc<Mutex<_>>`) is required to actually observe closure-internal state
    // from outside it.
    let (state_tx, state_rx) = mpsc::channel::<bool>();
    let token_for_run = token.clone();
    let run_steps = step_tx.clone();

    app.run(move |app_handle, event| {
        let is_ready = matches!(event, tauri::RunEvent::Ready);
        if is_ready {
            let _ = run_steps.send("the event loop delivered Ready");
            let _ = ready_tx.send(());
        }

        // The exact function `run()` wires into `app.run` in production.
        handle_run_event(app_handle, &event);
        if is_ready {
            let _ = run_steps.send("handle_run_event returned from Ready");
        }

        if let tauri::RunEvent::WindowEvent {
            event: tauri::WindowEvent::CloseRequested { api, .. },
            ..
        } = &event
        {
            let _ = state_tx.send(token_for_run.is_cancelled());
            api.prevent_close();
            let _ = run_steps.send("the event loop delivered CloseRequested and vetoed it");
            let _ = close_observed_tx.send(());
        }
    });
    let _ = step_tx.send("app.run() returned");

    simulated_frontend
        .join()
        .expect("simulated-frontend thread panicked");

    let token_cancelled_at_close_requested = state_rx
        .recv_timeout(WAIT)
        .expect("test never observed CloseRequested");
    assert!(
        !token_cancelled_at_close_requested,
        "shutdown token must not be cancelled while the close is still vetoed"
    );
    assert!(
        token.is_cancelled(),
        "shutdown token must be cancelled once the window is actually \
         destroyed and the app exits"
    );
}

/// The crashed/hung-webview case this watchdog exists to guard against: if
/// the normal close path never reaches `ExitRequested`/`Exit` at all, the
/// watchdog's `on_timeout` must still fire so tray "Quit" doesn't hang
/// forever.
///
/// Uses a channel rather than a fixed sleep-then-check margin: this test
/// waits exactly as long as it takes for `on_timeout` to actually fire (fast
/// in practice), bounded by a generous `recv_timeout` so a loaded CI runner
/// delaying the watchdog thread's own scheduling can't produce a false
/// failure the way a fixed short sleep could.
#[test]
fn arm_quit_watchdog_forces_exit_when_shutdown_never_starts() {
    let token = ShutdownToken::new();
    let (tx, rx) = mpsc::channel::<()>();

    arm_quit_watchdog(token, Duration::from_millis(20), move || {
        let _ = tx.send(());
    });

    rx.recv_timeout(WAIT)
        .expect("on_timeout must fire once the timeout elapses with the token never started");
}

/// The healthy-webview case: once the normal close path has already driven
/// `graceful_shutdown` -- i.e. `ExitRequested`/`Exit` genuinely fired --
/// forcing another exit would be redundant, so the watchdog must find that
/// and skip calling `on_timeout`.
#[test]
fn arm_quit_watchdog_is_a_no_op_once_shutdown_already_started() {
    let app = tauri::test::mock_app();
    let token = ShutdownToken::new();
    app.manage(token.clone());
    let handle = app.handle().clone();

    // Simulates ExitRequested/Exit having already fired via the normal path
    // before the watchdog gets a chance to check.
    graceful_shutdown(&handle);

    let (tx, rx) = mpsc::channel::<()>();
    arm_quit_watchdog(token, Duration::from_millis(20), move || {
        let _ = tx.send(());
    });

    // Proving a negative still requires waiting out the deadline (a channel
    // alone can't shortcut that), but the wait here is bounded to the
    // timeout plus a fixed, generous margin rather than a wholly separate
    // guessed sleep duration.
    match rx.recv_timeout(Duration::from_millis(300)) {
        // Timeout: on_timeout was never called at all, so `tx` is still
        // parked inside it, unsent. Disconnected: on_timeout's closure (and
        // the `tx` it owns) was dropped without sending, once the watchdog
        // thread found shutdown already started and skipped calling it.
        // Both correctly mean "never fired" -- only Ok(()) means it did.
        Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {}
        Ok(()) => {
            panic!("on_timeout must not fire once shutdown has already started before the deadline")
        }
    }
}
