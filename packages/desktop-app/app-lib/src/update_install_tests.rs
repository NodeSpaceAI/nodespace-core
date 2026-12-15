//! The install flow of `update_install` against a fake installer, on
//! `tauri::test::MockRuntime`, with the app built through `assemble` as an app
//! crate builds it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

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
}

/// An installer that records each call and ends it as told.
#[derive(Clone)]
struct FakeInstaller {
    calls: Arc<Mutex<Vec<String>>>,
    stage: Outcome,
    apply: Outcome,
}

impl FakeInstaller {
    fn new() -> Self {
        Self {
            calls: Arc::default(),
            stage: Outcome::Succeed,
            apply: Outcome::Succeed,
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn end<T>(&self, outcome: Outcome, value: T, what: &str) -> anyhow::Result<T> {
        match outcome {
            Outcome::Succeed => Ok(value),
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
    ) -> anyhow::Result<StagedUpdate> {
        self.calls.lock().unwrap().push(format!(
            "stage {} {} {}",
            offer.version, offer.url, offer.sha256
        ));
        progress.report(5, Some(10));
        let staged = StagedUpdate {
            version: offer.version,
            path: PathBuf::from("/staged"),
        };
        self.end(self.stage, staged, "stage")
    }

    async fn apply_and_restart(&self, staged: StagedUpdate) -> anyhow::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("apply_and_restart {}", staged.version));
        self.end(self.apply, (), "apply")
    }

    fn apply_on_quit(&self, staged: StagedUpdate) -> anyhow::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("apply_on_quit {}", staged.version));
        self.end(self.apply, (), "apply")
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

/// Waits until the install leaves `downloading`.
async fn settled(app: &App<MockRuntime>) -> UpdateInstallView {
    tokio::time::timeout(PROMPTLY, async {
        loop {
            let view = install_view(app.handle());
            if view.phase != "downloading" {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("staging finishes")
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

    assert!(start_if_automatic(app.handle(), &update("0.2.0", true)));
    settled(&app).await;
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
        let failed = failed.lock().unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0]["version"], "0.2.0");
        assert_eq!(failed[0]["download_url"], DOWNLOAD_PAGE);
        assert_eq!(failed[0]["message"], message.as_str());

        // A later check does not retry the failed version or hide the failure.
        assert!(start_if_automatic(app.handle(), &update("0.2.0", true)));
        assert_eq!(settled(&app).await.phase, "failed");
        assert_eq!(installer.calls().len(), 1);
    }
}

#[tokio::test]
async fn restart_to_update_applies_the_staged_update_once() {
    let installer = FakeInstaller::new();
    let app = with_installer(&installer);
    assert!(
        apply_update(app.handle()).await.is_err(),
        "nothing staged yet"
    );

    start_if_automatic(app.handle(), &update("0.2.0", true));
    settled(&app).await;
    apply_update(app.handle())
        .await
        .expect("the staged update applies");
    // The quit that follows must not apply it a second time.
    apply_on_quit(app.handle());

    assert_eq!(
        installer.calls()[1..],
        ["apply_and_restart 0.2.0".to_string()]
    );
    assert_eq!(install_view(app.handle()).phase, "applying");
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
        start_if_automatic(app.handle(), &update("0.2.0", true));
        settled(&app).await;

        let error = apply_update(app.handle())
            .await
            .expect_err("the apply fails");

        assert!(error.contains("apply"), "{error}");
        let view = install_view(app.handle());
        assert_eq!(view.phase, "failed");
        assert_eq!(view.download_url.as_deref(), Some(DOWNLOAD_PAGE));
        assert_eq!(failed.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn quitting_with_an_update_ready_applies_it_once() {
    let installer = FakeInstaller::new();
    let app = with_installer(&installer);
    start_if_automatic(app.handle(), &update("0.2.0", true));
    settled(&app).await;

    // Quitting runs this from both `ExitRequested` and `Exit`.
    apply_on_quit(app.handle());
    apply_on_quit(app.handle());

    assert_eq!(installer.calls()[1..], ["apply_on_quit 0.2.0".to_string()]);
}

#[tokio::test]
async fn graceful_shutdown_applies_a_ready_update() {
    use tauri::Manager;

    let installer = FakeInstaller::new();
    let app = with_installer(&installer);
    app.manage(crate::ShutdownToken::new());
    start_if_automatic(app.handle(), &update("0.2.0", true));
    settled(&app).await;

    crate::graceful_shutdown(app.handle());

    assert_eq!(installer.calls()[1..], ["apply_on_quit 0.2.0".to_string()]);
}

#[tokio::test]
async fn quitting_with_automatic_updates_turned_off_applies_nothing() {
    let installer = FakeInstaller::new();
    let app = with_installer(&installer);
    start_if_automatic(app.handle(), &update("0.2.0", true));
    settled(&app).await;
    set_automatic(app.handle(), false);

    apply_on_quit(app.handle());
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
    apply_on_quit(app.handle());
    start_if_automatic(app.handle(), &update("0.2.0", true));
    settled(&app).await;

    apply_on_quit(app.handle());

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
