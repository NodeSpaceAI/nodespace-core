//! The install flow of `update_install` against a fake installer, on
//! `tauri::test::MockRuntime`, with the app built through `assemble` as an app
//! crate builds it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
use tauri::{App, Listener};

use super::*;
use crate::extensions::{assemble, AppExtensions, LatestVersionSource, UpdateSource};
use crate::update_check::UpdatePackage;

const PROMPTLY: Duration = Duration::from_secs(5);
const DOWNLOAD_PAGE: &str = "https://example.test/download";

/// How a fake installer's call ends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Succeed,
    Fail,
    Panic,
    /// Stage: wait until cancelled, then return a staged update anyway.
    /// Apply on quit: never return in time.
    Hang,
}

/// An installer that records each call and ends it as told.
#[derive(Clone)]
struct FakeInstaller {
    calls: Arc<Mutex<Vec<String>>>,
    stage: Outcome,
    /// Overrides `stage` for one version.
    stage_for: HashMap<&'static str, Outcome>,
    /// The first stage waits for its cancel, then takes a while to return
    /// its staged update; later stages succeed.
    slow_cancelled_first: bool,
    stages: Arc<std::sync::atomic::AtomicUsize>,
    apply: Outcome,
}

impl FakeInstaller {
    fn new() -> Self {
        Self {
            calls: Arc::default(),
            stage: Outcome::Succeed,
            stage_for: HashMap::new(),
            slow_cancelled_first: false,
            stages: Arc::default(),
            apply: Outcome::Succeed,
        }
    }

    fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn end<T>(outcome: Outcome, value: T, what: &str) -> anyhow::Result<T> {
        match outcome {
            Outcome::Succeed | Outcome::Hang => Ok(value),
            Outcome::Fail => Err(anyhow::anyhow!("{what} failed")),
            Outcome::Panic => panic!("{what} panicked"),
        }
    }
}

#[async_trait::async_trait]
impl UpdateInstaller for FakeInstaller {
    async fn stage(
        &self,
        offer: UpdateOffer,
        progress: ProgressSink,
        cancel: CancellationToken,
    ) -> anyhow::Result<StagedUpdate> {
        self.record(format!(
            "stage {} {} {}",
            offer.version, offer.url, offer.sha256
        ));
        progress.report(5, Some(10));
        let n = self
            .stages
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.slow_cancelled_first && n == 0 {
            cancel.cancelled().await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            self.record(format!("stage cancelled {}", offer.version));
            return Ok(StagedUpdate {
                version: offer.version,
                path: PathBuf::from("/staged"),
            });
        }
        let outcome = self
            .stage_for
            .get(offer.version.as_str())
            .copied()
            .unwrap_or(self.stage);
        if outcome == Outcome::Hang {
            cancel.cancelled().await;
            self.record(format!("stage cancelled {}", offer.version));
        }
        let staged = StagedUpdate {
            version: offer.version,
            path: PathBuf::from("/staged"),
        };
        Self::end(outcome, staged, "stage")
    }

    async fn apply_and_restart(&self, staged: StagedUpdate) -> anyhow::Result<()> {
        self.record(format!("apply_and_restart {}", staged.version));
        Self::end(self.apply, (), "apply")
    }

    fn apply_on_quit(&self, staged: StagedUpdate, reason: QuitReason) -> anyhow::Result<()> {
        self.record(format!("apply_on_quit {} {reason:?}", staged.version));
        if self.apply == Outcome::Hang {
            std::thread::sleep(Duration::from_secs(30));
        }
        Self::end(self.apply, (), "apply")
    }

    fn discard(&self, staged: StagedUpdate) {
        self.record(format!("discard {}", staged.version));
    }
}

fn build(ext: AppExtensions<MockRuntime>) -> App<MockRuntime> {
    let ext = ext.update_source(UpdateSource {
        latest: LatestVersionSource::VersionEndpoint {
            url: "https://example.test/latest",
        },
        download_url: Some(DOWNLOAD_PAGE),
    });
    assemble(mock_builder(), ext)
        .build(mock_context(noop_assets()))
        .expect("the app builds")
}

fn with_installer(installer: &FakeInstaller) -> App<MockRuntime> {
    build(AppExtensions::none().update_installer(installer.clone()))
}

fn update(version: &str, package: bool) -> UpdateStatus {
    UpdateStatus {
        current: "0.1.0".to_string(),
        latest: Some(version.to_string()),
        update_available: true,
        download_url: Some(DOWNLOAD_PAGE.to_string()),
        package: package.then(|| UpdatePackage {
            url: format!("https://example.test/{version}.pkg"),
            sha256: "ab12".to_string(),
        }),
    }
}

/// Collects every payload of `event`.
fn record(app: &App<MockRuntime>, event: &str) -> Arc<Mutex<Vec<serde_json::Value>>> {
    let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
    let sink = Arc::clone(&seen);
    app.listen_any(event, move |e| {
        sink.lock()
            .unwrap()
            .push(serde_json::from_str(e.payload()).expect("a JSON payload"));
    });
    seen
}

/// Waits until `check` holds.
async fn until(what: &str, mut check: impl FnMut() -> bool) {
    tokio::time::timeout(PROMPTLY, async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// Waits until the install leaves `downloading`.
async fn settled(app: &App<MockRuntime>) -> UpdateInstallView {
    until("staging to finish", || {
        install_view(app.handle()).phase != "downloading"
    })
    .await;
    install_view(app.handle())
}

/// Stages `version` and waits for it to be ready.
async fn staged(app: &App<MockRuntime>, version: &str) {
    assert!(start_if_automatic(app.handle(), &update(version, true)));
    assert_eq!(settled(app).await.phase, "ready");
}

#[tokio::test]
async fn without_an_installer_nothing_is_staged_and_the_banner_is_offered() {
    let app = build(AppExtensions::none());

    assert!(!start_if_automatic(app.handle(), &update("0.2.0", true)));
    let view = install_view(app.handle());
    assert!(!view.installer_supplied);
    assert!(!view.automatic);
    assert_eq!(view.phase, "idle");
    assert!(apply_update(app.handle()).await.is_err());
}

#[tokio::test]
async fn a_found_update_is_staged_in_the_background_and_then_ready() {
    let installer = FakeInstaller::new();
    let app = with_installer(&installer);
    let progress = record(&app, UPDATE_PROGRESS_EVENT);
    let ready = record(&app, UPDATE_READY_EVENT);

    assert!(start_if_automatic(app.handle(), &update("0.2.0", true)));
    let view = settled(&app).await;

    assert_eq!(view.phase, "ready");
    assert_eq!(view.version.as_deref(), Some("0.2.0"));
    assert_eq!(
        installer.calls(),
        ["stage 0.2.0 https://example.test/0.2.0.pkg ab12"]
    );
    assert_eq!(
        *progress.lock().unwrap(),
        [serde_json::json!({"version": "0.2.0", "downloaded": 5, "total": 10})]
    );
    assert_eq!(
        *ready.lock().unwrap(),
        [serde_json::json!({"version": "0.2.0"})]
    );
}

#[tokio::test]
async fn with_automatic_updates_off_the_installer_is_not_called() {
    let installer = FakeInstaller::new();
    let app = with_installer(&installer);
    set_automatic(app.handle(), false);

    assert!(!start_if_automatic(app.handle(), &update("0.2.0", true)));
    assert!(installer.calls().is_empty());
    let view = install_view(app.handle());
    assert!(view.installer_supplied);
    assert!(!view.automatic);
}

#[tokio::test]
async fn an_update_without_a_package_gets_the_banner() {
    let installer = FakeInstaller::new();
    let app = with_installer(&installer);

    assert!(!start_if_automatic(app.handle(), &update("0.2.0", false)));
    let mut current = update("0.2.0", true);
    current.update_available = false;
    assert!(!start_if_automatic(app.handle(), &current));
    assert!(installer.calls().is_empty());
}

#[tokio::test]
async fn a_second_check_for_the_same_version_stages_nothing_more() {
    let installer = FakeInstaller::new();
    let app = with_installer(&installer);

    staged(&app, "0.2.0").await;
    assert!(start_if_automatic(app.handle(), &update("0.2.0", true)));
    settled(&app).await;

    assert_eq!(installer.calls().len(), 1, "{:?}", installer.calls());
    assert_eq!(install_view(app.handle()).phase, "ready");
}

#[tokio::test]
async fn a_failed_stage_falls_back_to_the_download_link() {
    for outcome in [Outcome::Fail, Outcome::Panic] {
        let installer = FakeInstaller {
            stage: outcome,
            ..FakeInstaller::new()
        };
        let app = with_installer(&installer);
        let failed = record(&app, UPDATE_FAILED_EVENT);

        assert!(start_if_automatic(app.handle(), &update("0.2.0", true)));
        let view = settled(&app).await;

        assert_eq!(view.phase, "failed");
        assert_eq!(view.download_url.as_deref(), Some(DOWNLOAD_PAGE));
        let message = view.message.expect("a failure message");
        assert!(message.contains("stage"), "{message}");
        {
            let failed = failed.lock().unwrap();
            assert_eq!(failed.len(), 1);
            assert_eq!(failed[0]["version"], "0.2.0");
            assert_eq!(failed[0]["download_url"], DOWNLOAD_PAGE);
            assert_eq!(failed[0]["message"], message.as_str());
        }

        // A later check does not retry the failed version or hide the failure.
        assert!(start_if_automatic(app.handle(), &update("0.2.0", true)));
        assert_eq!(settled(&app).await.phase, "failed");
        assert_eq!(installer.calls().len(), 1);
    }
}

#[tokio::test]
async fn turning_automatic_updates_off_cancels_the_download_and_on_starts_it_again() {
    let installer = FakeInstaller {
        stage: Outcome::Hang,
        ..FakeInstaller::new()
    };
    let app = with_installer(&installer);
    let ready = record(&app, UPDATE_READY_EVENT);
    assert!(start_if_automatic(app.handle(), &update("0.2.0", true)));
    until("the stage to start", || !installer.calls().is_empty()).await;

    set_automatic(app.handle(), false);

    until("the stage to see the cancel", || {
        installer
            .calls()
            .contains(&"stage cancelled 0.2.0".to_string())
    })
    .await;
    // What the cancelled stage returned is not kept: it is discarded.
    until("the discard", || {
        installer.calls().contains(&"discard 0.2.0".to_string())
    })
    .await;
    assert_eq!(install_view(app.handle()).phase, "idle");
    assert!(ready.lock().unwrap().is_empty());

    set_automatic(app.handle(), true);
    assert!(start_if_automatic(app.handle(), &update("0.2.0", true)));
    until("the second stage", || {
        installer
            .calls()
            .iter()
            .filter(|c| c.starts_with("stage 0.2.0"))
            .count()
            == 2
    })
    .await;
}

#[tokio::test]
async fn turning_automatic_updates_back_on_waits_for_the_cancelled_stage() {
    let installer = FakeInstaller {
        slow_cancelled_first: true,
        ..FakeInstaller::new()
    };
    let app = with_installer(&installer);
    assert!(start_if_automatic(app.handle(), &update("0.2.0", true)));
    until("the stage to start", || !installer.calls().is_empty()).await;

    // Off and on again before the cancelled stage has returned.
    set_automatic(app.handle(), false);
    set_automatic(app.handle(), true);
    assert!(start_if_automatic(app.handle(), &update("0.2.0", true)));
    assert_eq!(settled(&app).await.phase, "ready");
    apply_update(app.handle())
        .await
        .expect("the staged update applies");
    tokio::time::sleep(Duration::from_millis(100)).await;

    let calls = installer.calls();
    let cancelled = calls
        .iter()
        .position(|c| c == "stage cancelled 0.2.0")
        .expect("the cancelled stage returned");
    let second = calls
        .iter()
        .rposition(|c| c.starts_with("stage 0.2.0"))
        .expect("a second stage ran");
    assert!(
        cancelled < second,
        "one stage at a time: the second starts after the cancelled one returns: {calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("discard")),
        "what the update being applied uses is never discarded: {calls:?}"
    );
}

#[tokio::test]
async fn quitting_cancels_a_download_in_progress() {
    let installer = FakeInstaller {
        stage: Outcome::Hang,
        ..FakeInstaller::new()
    };
    let app = with_installer(&installer);
    assert!(start_if_automatic(app.handle(), &update("0.2.0", true)));
    until("the stage to start", || !installer.calls().is_empty()).await;

    on_quit(app.handle());

    until("the stage to see the cancel", || {
        installer
            .calls()
            .contains(&"stage cancelled 0.2.0".to_string())
    })
    .await;
    assert!(
        !installer.calls().iter().any(|c| c.starts_with("apply")),
        "{:?}",
        installer.calls()
    );
}

#[tokio::test]
async fn a_newer_staged_update_replaces_and_discards_the_older_one() {
    let installer = FakeInstaller::new();
    let app = with_installer(&installer);
    staged(&app, "0.2.0").await;

    staged(&app, "0.3.0").await;

    assert_eq!(install_view(app.handle()).version.as_deref(), Some("0.3.0"));
    assert_eq!(installer.calls()[2..], ["discard 0.2.0".to_string()]);
}

#[tokio::test]
async fn a_newer_update_that_fails_keeps_the_staged_one() {
    let installer = FakeInstaller {
        stage_for: HashMap::from([("0.3.0", Outcome::Fail)]),
        ..FakeInstaller::new()
    };
    let app = with_installer(&installer);
    let failed = record(&app, UPDATE_FAILED_EVENT);
    let ready = record(&app, UPDATE_READY_EVENT);
    staged(&app, "0.2.0").await;

    assert!(start_if_automatic(app.handle(), &update("0.3.0", true)));
    let view = settled(&app).await;

    assert_eq!(view.phase, "ready");
    assert_eq!(view.version.as_deref(), Some("0.2.0"));
    assert!(failed.lock().unwrap().is_empty());
    // The banner hears that 0.2.0 is ready again after 0.3.0's progress.
    assert_eq!(
        ready.lock().unwrap().last(),
        Some(&serde_json::json!({"version": "0.2.0"}))
    );
    assert!(!installer.calls().iter().any(|c| c.starts_with("discard")));
    apply_update(app.handle())
        .await
        .expect("0.2.0 still applies");
}

#[tokio::test]
async fn restart_to_update_applies_the_staged_update_once_and_then_quits() {
    let installer = FakeInstaller::new();
    let app = with_installer(&installer);
    let quits = Arc::new(Mutex::new(0));
    let count = |quits: &Arc<Mutex<i32>>| {
        let quits = Arc::clone(quits);
        move |_: &AppHandle<MockRuntime>| *quits.lock().unwrap() += 1
    };
    assert!(
        apply_update_then_quit(app.handle(), count(&quits))
            .await
            .is_err(),
        "nothing staged yet"
    );
    assert_eq!(
        *quits.lock().unwrap(),
        0,
        "no quit without an applied update"
    );

    staged(&app, "0.2.0").await;
    apply_update_then_quit(app.handle(), count(&quits))
        .await
        .expect("the staged update applies");
    assert_eq!(*quits.lock().unwrap(), 1);
    // The quit that follows must not apply it a second time.
    on_quit(app.handle());

    assert_eq!(
        installer.calls()[1..],
        ["apply_and_restart 0.2.0".to_string()]
    );
    assert_eq!(install_view(app.handle()).phase, "applying");
}

#[test]
fn restart_to_update_quits_through_the_apps_quit_path() {
    let source = include_str!("update_install.rs");
    let start = source
        .find("pub async fn apply_update_command(")
        .expect("apply_update_command is defined");
    let body = &source[start..start + source[start..].find("\n}\n").expect("its body ends")];
    assert!(
        body.contains("apply_update_then_quit(&app, crate::initiate_app_quit)"),
        "Restart to update must quit through initiate_app_quit after the apply: {body}"
    );
}

#[tokio::test]
async fn a_failed_apply_reports_and_keeps_the_app_running() {
    for outcome in [Outcome::Fail, Outcome::Panic] {
        let installer = FakeInstaller {
            apply: outcome,
            ..FakeInstaller::new()
        };
        let app = with_installer(&installer);
        let failed = record(&app, UPDATE_FAILED_EVENT);
        staged(&app, "0.2.0").await;
        let quit = Arc::new(Mutex::new(false));
        let quit_flag = Arc::clone(&quit);

        let error = apply_update_then_quit(app.handle(), move |_| {
            *quit_flag.lock().unwrap() = true;
        })
        .await
        .expect_err("the apply fails");

        assert!(error.contains("apply"), "{error}");
        assert!(!*quit.lock().unwrap(), "the app keeps running");
        let view = install_view(app.handle());
        assert_eq!(view.phase, "failed");
        assert_eq!(view.download_url.as_deref(), Some(DOWNLOAD_PAGE));
        assert_eq!(failed.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn quitting_with_an_update_ready_applies_it_once_for_the_person() {
    let installer = FakeInstaller::new();
    let app = with_installer(&installer);
    staged(&app, "0.2.0").await;

    // Quitting runs this from both `ExitRequested` and `Exit`.
    on_quit(app.handle());
    on_quit(app.handle());

    assert_eq!(
        installer.calls()[1..],
        ["apply_on_quit 0.2.0 Person".to_string()]
    );
}

#[tokio::test]
async fn quitting_tells_the_installer_the_first_reason_noted() {
    let installer = FakeInstaller::new();
    let app = with_installer(&installer);
    staged(&app, "0.2.0").await;

    note_quit_reason(app.handle(), QuitReason::Signal);
    note_quit_reason(app.handle(), QuitReason::System);
    on_quit(app.handle());

    assert_eq!(
        installer.calls()[1..],
        ["apply_on_quit 0.2.0 Signal".to_string()]
    );
}

#[tokio::test]
async fn a_hanging_apply_on_quit_does_not_hold_up_the_exit() {
    let installer = FakeInstaller {
        apply: Outcome::Hang,
        ..FakeInstaller::new()
    };
    let app = with_installer(&installer);
    staged(&app, "0.2.0").await;

    let started = Instant::now();
    on_quit_within(app.handle(), Duration::from_millis(100));

    assert!(
        started.elapsed() < Duration::from_secs(5),
        "on_quit waited {:?}",
        started.elapsed()
    );
    assert_eq!(
        installer.calls()[1..],
        ["apply_on_quit 0.2.0 Person".to_string()]
    );
}

#[tokio::test]
async fn graceful_shutdown_applies_a_ready_update() {
    use tauri::Manager;

    let installer = FakeInstaller::new();
    let app = with_installer(&installer);
    app.manage(crate::ShutdownToken::new());
    staged(&app, "0.2.0").await;

    crate::graceful_shutdown(app.handle());

    assert_eq!(
        installer.calls()[1..],
        ["apply_on_quit 0.2.0 Person".to_string()]
    );
}

#[tokio::test]
async fn quitting_with_automatic_updates_turned_off_applies_nothing() {
    let installer = FakeInstaller::new();
    let app = with_installer(&installer);
    staged(&app, "0.2.0").await;
    set_automatic(app.handle(), false);

    on_quit(app.handle());
    assert!(apply_update(app.handle()).await.is_err());

    assert_eq!(installer.calls().len(), 1, "{:?}", installer.calls());
}

#[tokio::test]
async fn quitting_with_nothing_staged_or_a_failure_applies_nothing() {
    let installer = FakeInstaller {
        stage: Outcome::Fail,
        ..FakeInstaller::new()
    };
    let app = with_installer(&installer);
    on_quit(app.handle());
    assert!(start_if_automatic(app.handle(), &update("0.2.0", true)));
    settled(&app).await;

    on_quit(app.handle());

    assert_eq!(installer.calls().len(), 1, "{:?}", installer.calls());
}

#[test]
fn automatic_updates_are_on_unless_the_saved_preference_turns_them_off() {
    let missing: crate::preferences::AppPreferences = serde_json::from_str("{}").unwrap();
    assert!(missing.updates.automatic);
    let empty: crate::preferences::AppPreferences =
        serde_json::from_str(r#"{"updates":{}}"#).unwrap();
    assert!(empty.updates.automatic);
    let off: crate::preferences::AppPreferences =
        serde_json::from_str(r#"{"updates":{"automatic":false}}"#).unwrap();
    assert!(!off.updates.automatic);
}

/// The quit paths that know their reason note it before they start the quit;
/// they need the real app, so the wiring is checked in the source.
#[test]
fn the_tray_quit_and_macos_terminate_note_their_reasons() {
    let source = include_str!("lib.rs");
    let signal = source
        .find("async fn listen_for_quit_signal")
        .expect("listen_for_quit_signal is defined");
    let body = &source[signal..signal + source[signal..].find("\n}\n").expect("its body ends")];
    let noted = body
        .find("update_install::note_quit_reason(&app_handle, update_install::QuitReason::Signal)")
        .expect("a SIGTERM notes QuitReason::Signal");
    let quit = body
        .find("initiate_app_quit(&app_handle)")
        .expect("a SIGTERM quits");
    assert!(noted < quit, "the reason is noted before the quit starts");

    let ready = source
        .find("tauri::RunEvent::Ready =>")
        .expect("the Ready arm exists");
    let arm = &source[ready..ready + 400];
    assert!(
        arm.contains("update_install::note_quit_reason(&app, update_install::QuitReason::System)"),
        "macOS terminate notes QuitReason::System: {arm}"
    );
}
