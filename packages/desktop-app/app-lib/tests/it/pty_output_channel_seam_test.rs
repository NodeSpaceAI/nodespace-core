//! Tauri-seam integration test for PTY output streaming over `tauri::ipc::Channel`.
//!
//! Drives the real `launch_session`, `stream_output`, and `write_input` Tauri
//! command handlers against a real headless `nodespaced` running a stand-in
//! `claude` script in a real PTY, verifying that:
//! - PTY bytes arrive on the `Channel` as `InvokeResponseBody::Raw` (not JSON
//!   number arrays),
//! - the PTY child sees `TERM=xterm-256color` and `COLORTERM=truecolor`,
//! - the closed sentinel arrives on the same `Channel`, and
//! - no `pty-output-*` or `pty-closed-*` Tauri event is emitted.

use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nodespace_app_lib::commands::agent_session::{
    launch_session, stream_output, write_input, LaunchSessionInput, PtyOutputFrame,
    StreamingTaskRegistry,
};
use nodespace_app_test_support::{SpawnedDaemon, TauriTestApp, DAEMON_CONNECT_TIMEOUT};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{Listener, Manager};
use tokio::sync::Notify;

#[tokio::test]
async fn pty_output_streams_as_raw_bytes_over_channel_with_no_pty_output_events() {
    let account_home = tempfile::tempdir().expect("create isolated account home");
    let bin_dir = account_home.path().join(".local").join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create stand-in bin dir");

    let claude_script = bin_dir.join("claude");
    std::fs::write(
        &claude_script,
        "#!/bin/sh\nread _go\nprintf '\\033[38;2;255;128;0mtruecolor\\033[0m\\nTERM=%s\\nCOLORTERM=%s\\n' \"$TERM\" \"$COLORTERM\"\n",
    )
    .expect("write stand-in claude script");
    std::fs::set_permissions(&claude_script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod +x stand-in claude");

    let daemon = SpawnedDaemon::spawn_in_homes_with_env(
        account_home.path(),
        None,
        &[("PATH", "/usr/bin:/bin")],
        &["TERM", "COLORTERM"],
    );
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    harness.app.manage(StreamingTaskRegistry::default());

    let launched = launch_session(
        harness.client_state(),
        LaunchSessionInput {
            agent_type: "claude-code".to_string(),
            prompt: None,
            cols: 80,
            rows: 24,
            node_id: None,
            project_id: None,
            project_folder: None,
            task_id: None,
        },
    )
    .await
    .expect("launch_session succeeds");

    let emitted_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let output_event_name = format!("pty-output-{}", launched.session_id);
    let closed_event_name = format!("pty-closed-{}", launched.session_id);
    let out_sink = emitted_events.clone();
    let out_name = output_event_name.clone();
    let _output_listener = harness.app.listen_any(output_event_name, move |_| {
        out_sink.lock().unwrap().push(out_name.clone());
    });
    let closed_sink = emitted_events.clone();
    let closed_name = closed_event_name.clone();
    let _closed_listener = harness.app.listen_any(closed_event_name, move |_| {
        closed_sink.lock().unwrap().push(closed_name.clone());
    });

    let raw_bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
    let saw_closed = Arc::new(Mutex::new(false));
    let closed_notify = Arc::new(Notify::new());

    let raw_sink = raw_bytes.clone();
    let closed_flag = saw_closed.clone();
    let notify_sink = closed_notify.clone();
    let channel: Channel<PtyOutputFrame> = Channel::new(move |body| {
        match body {
            InvokeResponseBody::Raw(bytes) => {
                raw_sink.lock().unwrap().extend_from_slice(&bytes);
            }
            InvokeResponseBody::Json(json) => {
                let value: serde_json::Value =
                    serde_json::from_str(&json).expect("valid JSON control frame");
                if value.get("kind").and_then(|v| v.as_str()) == Some("closed") {
                    *closed_flag.lock().unwrap() = true;
                    notify_sink.notify_one();
                }
            }
        }
        Ok(())
    });

    let _stream_id = stream_output(
        harness.client_state(),
        harness.app.state::<StreamingTaskRegistry>(),
        launched.session_id.clone(),
        channel,
    )
    .await
    .expect("stream_output opens");

    write_input(
        harness.client_state(),
        launched.session_id.clone(),
        b"go\n".to_vec(),
    )
    .await
    .expect("write_input succeeds");

    if tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let notified = closed_notify.notified();
            if *saw_closed.lock().unwrap() {
                break;
            }
            notified.await;
        }
    })
    .await
    .is_err()
    {
        let raw = String::from_utf8_lossy(&raw_bytes.lock().unwrap()).into_owned();
        panic!(
            "channel did not receive closed sentinel within 10s; raw={raw:?}; daemon_log={:?}",
            daemon.captured_log()
        );
    }

    let output = String::from_utf8_lossy(&raw_bytes.lock().unwrap()).into_owned();
    assert!(
        output.contains("\x1b[38;2;255;128;0mtruecolor\x1b[0m"),
        "expected raw truecolor ANSI sequence over Channel, got: {output:?}"
    );
    assert!(
        output.contains("TERM=xterm-256color"),
        "expected TERM=xterm-256color in PTY output, got: {output:?}"
    );
    assert!(
        output.contains("COLORTERM=truecolor"),
        "expected COLORTERM=truecolor in PTY output, got: {output:?}"
    );

    let events = emitted_events.lock().unwrap();
    let pty_events: Vec<&String> = events
        .iter()
        .filter(|name| name.starts_with("pty-output-") || name.starts_with("pty-closed-"))
        .collect();
    assert!(
        pty_events.is_empty(),
        "expected no pty-output-* or pty-closed-* Tauri events, saw: {pty_events:?}"
    );
}
