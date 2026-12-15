//! Installing an update with the installer an app crate supplies.
//!
//! Core finds updates ([`crate::update_check`]) but installs none itself: an app
//! crate that can install its own releases supplies an [`UpdateInstaller`]
//! through [`AppExtensions::update_installer`](crate::AppExtensions::update_installer).
//! When it does, and automatic updates are on (the person's setting, on unless
//! they turned it off), a found update whose source named a package
//! ([`UpdateStatus::package`]) is handed to the installer:
//!
//! 1. **Stage.** The installer downloads and checks the package in the
//!    background ([`UpdateInstaller::stage`]), reporting progress on
//!    [`UPDATE_PROGRESS_EVENT`]. The banner stays hidden meanwhile.
//! 2. **Ready.** Once staged, [`UPDATE_READY_EVENT`] fires and the banner offers
//!    "Restart to update".
//! 3. **Apply.** Clicking it runs [`apply_update_command`], which asks the
//!    installer to apply the update and relaunch
//!    ([`UpdateInstaller::apply_and_restart`]) and then quits through the app's
//!    normal quit path, so pending writes are flushed first. Quitting with an
//!    update ready applies it without a relaunch ([`UpdateInstaller::apply_on_quit`]).
//! 4. **Failure.** A failed stage or apply fires [`UPDATE_FAILED_EVENT`]; the
//!    banner shows a short message and the source's download link, and the app
//!    keeps running.
//!
//! Without an installer, with automatic updates off, or for an update whose
//! source named no package, nothing here runs and the banner offers the download
//! link exactly as it does with core alone.

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures::FutureExt;
use serde::Serialize;
use tauri::{AppHandle, Manager, Runtime};

use crate::update_check::{update_source_for_app, UpdateStatus};

/// Event emitted while an installer downloads an update. Payload:
/// [`UpdateProgress`].
pub const UPDATE_PROGRESS_EVENT: &str = "update://progress";

/// Event emitted once an update is staged and "Restart to update" can apply it.
/// Payload: [`UpdateReady`].
pub const UPDATE_READY_EVENT: &str = "update://ready";

/// Event emitted when staging or applying an update failed. Payload:
/// [`UpdateFailed`].
pub const UPDATE_FAILED_EVENT: &str = "update://failed";

/// An update handed to an installer: the version found and the package its
/// source named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateOffer {
    /// The version found, as the source wrote it (it may carry a leading `v`).
    pub version: String,
    /// Where to download the package.
    pub url: String,
    /// The SHA-256 the package must match, as the source wrote it (hex).
    pub sha256: String,
}

/// An update an installer has downloaded and checked, ready to apply. Core
/// holds it between [`UpdateInstaller::stage`] and the apply call and never
/// reads `path`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedUpdate {
    /// The version staged, shown in "Restart to update".
    pub version: String,
    /// Where the installer keeps what it staged.
    pub path: PathBuf,
}

/// Where an installer reports how far a download has got. Each report is sent
/// to the frontend as [`UPDATE_PROGRESS_EVENT`]; reporting is optional.
#[derive(Clone)]
pub struct ProgressSink {
    report: Arc<dyn Fn(u64, Option<u64>) + Send + Sync>,
}

impl ProgressSink {
    /// A sink that hands each report to `report`. Core builds the one an
    /// installer receives; this is public so an installer's own tests can
    /// build one.
    pub fn new(report: impl Fn(u64, Option<u64>) + Send + Sync + 'static) -> Self {
        Self {
            report: Arc::new(report),
        }
    }

    /// Reports `downloaded` bytes of `total` (`None` when the size is unknown).
    pub fn report(&self, downloaded: u64, total: Option<u64>) {
        (self.report)(downloaded, total);
    }
}

/// Installs the app's own updates. An app crate supplies one through
/// [`AppExtensions::update_installer`](crate::AppExtensions::update_installer).
///
/// Core calls it only while automatic updates are on, and only for an update
/// whose source named a package. Every error is shown to the person as a short
/// message beside the download link, so word it for them; the app keeps running
/// after any error. A panic in any method is caught and treated as an error.
#[async_trait::async_trait]
pub trait UpdateInstaller: Send + Sync + 'static {
    /// Downloads `offer`'s package, checks it, and prepares it to be applied.
    ///
    /// Runs in the background, at most once at a time, and at most once per
    /// version while the app runs. It must not change the installed app: the
    /// person may keep working for hours, or turn automatic updates off, before
    /// anything is applied.
    async fn stage(
        &self,
        offer: UpdateOffer,
        progress: ProgressSink,
    ) -> anyhow::Result<StagedUpdate>;

    /// Applies `staged` and arranges for the new version to start.
    ///
    /// Called when the person clicks "Restart to update". When it returns `Ok`,
    /// core quits the app through its normal quit path, so the relaunch is the
    /// installer's to arrange (for example a helper it started that waits for
    /// this process to exit). On `Err` nothing quits.
    async fn apply_and_restart(&self, staged: StagedUpdate) -> anyhow::Result<()>;

    /// Applies `staged` as the app quits, with no relaunch.
    ///
    /// Called on the app's event-loop thread during exit, so it must return
    /// quickly: start whatever outlives the process and return.
    fn apply_on_quit(&self, staged: StagedUpdate) -> anyhow::Result<()>;
}

/// Payload of [`UPDATE_PROGRESS_EVENT`].
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct UpdateProgress {
    pub version: String,
    pub downloaded: u64,
    pub total: Option<u64>,
}

/// Payload of [`UPDATE_READY_EVENT`].
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct UpdateReady {
    pub version: String,
}

/// Payload of [`UPDATE_FAILED_EVENT`]. `download_url` is the update source's
/// download page, `None` when it names none.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct UpdateFailed {
    pub version: String,
    pub message: String,
    pub download_url: Option<String>,
}

/// Where an install stands.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Downloading {
        version: String,
    },
    Ready(StagedUpdate),
    /// Handed to the installer to apply; nothing more happens in this process.
    Applying {
        version: String,
    },
    Failed {
        version: String,
        message: String,
    },
}

/// The installer, the automatic-updates setting and the install's phase, in
/// managed state. [`assemble`](crate::assemble) manages it, with no installer
/// when the app crate supplies none.
pub(crate) struct UpdateInstallState {
    installer: Option<Arc<dyn UpdateInstaller>>,
    automatic: AtomicBool,
    phase: Mutex<Phase>,
}

impl UpdateInstallState {
    pub(crate) fn new(installer: Option<Arc<dyn UpdateInstaller>>) -> Self {
        Self {
            installer,
            automatic: AtomicBool::new(true),
            phase: Mutex::new(Phase::Idle),
        }
    }

    fn phase(&self) -> std::sync::MutexGuard<'_, Phase> {
        self.phase.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The installer, when one is supplied and automatic updates are on.
    fn active_installer(&self) -> Option<Arc<dyn UpdateInstaller>> {
        if self.automatic.load(Ordering::SeqCst) {
            self.installer.clone()
        } else {
            None
        }
    }
}

/// Sets whether automatic updates are on for this process. `run` sets it from
/// the saved preference at startup, and the Settings toggle changes it.
pub(crate) fn set_automatic<R: Runtime>(app: &AppHandle<R>, on: bool) {
    if let Some(state) = app.try_state::<UpdateInstallState>() {
        state.automatic.store(on, Ordering::SeqCst);
    }
}

/// Hands `status`'s update to the installer to stage, when automatic updates
/// apply to it, and says whether they do.
///
/// They apply when an installer is supplied, automatic updates are on, and
/// `status` is an update whose source named a package. The caller shows the
/// download banner only when this returns `false`. For a version already
/// downloading, staged, being applied or failed, it starts nothing and returns
/// `true`, so a second check neither downloads it again nor brings back the
/// plain banner over a failure.
pub(crate) fn start_if_automatic<R: Runtime>(app: &AppHandle<R>, status: &UpdateStatus) -> bool {
    let Some(state) = app.try_state::<UpdateInstallState>() else {
        return false;
    };
    let Some(installer) = state.active_installer() else {
        return false;
    };
    let (true, Some(version), Some(package)) = (
        status.update_available,
        status.latest.as_ref(),
        status.package.as_ref(),
    ) else {
        return false;
    };

    {
        let mut phase = state.phase();
        let already = match &*phase {
            Phase::Idle => false,
            Phase::Downloading { version: v }
            | Phase::Applying { version: v }
            | Phase::Failed { version: v, .. } => v == version,
            Phase::Ready(staged) => staged.version == *version,
        };
        if already {
            return true;
        }
        if matches!(*phase, Phase::Downloading { .. } | Phase::Applying { .. }) {
            // Another version is in flight; this one waits for a later check.
            return true;
        }
        *phase = Phase::Downloading {
            version: version.clone(),
        };
    }

    let offer = UpdateOffer {
        version: version.clone(),
        url: package.url.clone(),
        sha256: package.sha256.clone(),
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let progress = {
            let app = app.clone();
            let version = offer.version.clone();
            ProgressSink::new(move |downloaded, total| {
                crate::window_routing::emit_routed(
                    &app,
                    UPDATE_PROGRESS_EVENT,
                    UpdateProgress {
                        version: version.clone(),
                        downloaded,
                        total,
                    },
                    None,
                );
            })
        };
        let version = offer.version.clone();
        let outcome = AssertUnwindSafe(installer.stage(offer, progress))
            .catch_unwind()
            .await
            .unwrap_or_else(|panic| Err(anyhow::anyhow!(panic_message(&panic))));
        finish_stage(&app, &version, outcome);
    });
    true
}

/// Records how staging `version` ended and tells the frontend.
fn finish_stage<R: Runtime>(
    app: &AppHandle<R>,
    version: &str,
    outcome: anyhow::Result<StagedUpdate>,
) {
    let Some(state) = app.try_state::<UpdateInstallState>() else {
        return;
    };
    match outcome {
        Ok(staged) => {
            let ready = UpdateReady {
                version: staged.version.clone(),
            };
            *state.phase() = Phase::Ready(staged);
            crate::window_routing::emit_routed(app, UPDATE_READY_EVENT, ready, None);
        }
        Err(error) => fail(app, &state, version, &error),
    }
}

/// Records a failure for `version` and tells the frontend, with the source's
/// download link to fall back on.
fn fail<R: Runtime>(
    app: &AppHandle<R>,
    state: &UpdateInstallState,
    version: &str,
    error: &anyhow::Error,
) {
    let message = format!("{error:#}");
    tracing::warn!(version, %message, "update install failed; the download link stays offered");
    *state.phase() = Phase::Failed {
        version: version.to_string(),
        message: message.clone(),
    };
    crate::window_routing::emit_routed(
        app,
        UPDATE_FAILED_EVENT,
        UpdateFailed {
            version: version.to_string(),
            message,
            download_url: update_source_for_app(app).download_url.map(str::to_string),
        },
        None,
    );
}

/// Asks the installer to apply the staged update and relaunch. `Ok` means the
/// caller should quit the app now; on `Err` the failure has been recorded and
/// sent to the frontend, and the app keeps running.
pub(crate) async fn apply_update<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let Some(state) = app.try_state::<UpdateInstallState>() else {
        return Err("No update is ready to install.".to_string());
    };
    let Some(installer) = state.active_installer() else {
        return Err("Automatic updates are off.".to_string());
    };
    let staged = {
        let mut phase = state.phase();
        let Phase::Ready(staged) = &*phase else {
            return Err("No update is ready to install.".to_string());
        };
        let staged = staged.clone();
        *phase = Phase::Applying {
            version: staged.version.clone(),
        };
        staged
    };
    let version = staged.version.clone();
    let outcome = AssertUnwindSafe(installer.apply_and_restart(staged))
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| Err(anyhow::anyhow!(panic_message(&panic))));
    outcome.map_err(|error| {
        fail(app, &state, &version, &error);
        format!("{error:#}")
    })
}

/// Applies a staged update as the app quits, when automatic updates are on.
/// Runs once: the update is then marked as being applied, so a second exit
/// event, or an exit after "Restart to update", applies nothing more.
pub(crate) fn apply_on_quit<R: Runtime>(app: &AppHandle<R>) {
    let Some(state) = app.try_state::<UpdateInstallState>() else {
        return;
    };
    let Some(installer) = state.active_installer() else {
        return;
    };
    let staged = {
        let mut phase = state.phase();
        let Phase::Ready(staged) = &*phase else {
            return;
        };
        let staged = staged.clone();
        *phase = Phase::Applying {
            version: staged.version.clone(),
        };
        staged
    };
    let version = staged.version.clone();
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| installer.apply_on_quit(staged)))
        .unwrap_or_else(|panic| Err(anyhow::anyhow!(panic_message(&panic))));
    match outcome {
        Ok(()) => tracing::info!(version, "update handed to the installer on quit"),
        Err(error) => {
            tracing::error!(version, error = %format!("{error:#}"), "update on quit failed")
        }
    }
}

fn panic_message(panic: &Box<dyn std::any::Any + Send>) -> String {
    let detail = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message");
    format!("The updater stopped unexpectedly ({detail}).")
}

/// What the frontend reads of the install, after a reload or on mount: whether
/// an installer is supplied (the Settings toggle shows only then), whether
/// automatic updates are on, and the install's phase.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct UpdateInstallView {
    pub installer_supplied: bool,
    pub automatic: bool,
    /// `idle`, `downloading`, `ready`, `applying` or `failed`.
    pub phase: &'static str,
    /// The version the phase is about; `None` when idle.
    pub version: Option<String>,
    /// The failure's message; set only when failed.
    pub message: Option<String>,
    /// The source's download page; set only when failed.
    pub download_url: Option<String>,
}

pub(crate) fn install_view<R: Runtime>(app: &AppHandle<R>) -> UpdateInstallView {
    let Some(state) = app.try_state::<UpdateInstallState>() else {
        return UpdateInstallView {
            installer_supplied: false,
            automatic: false,
            phase: "idle",
            version: None,
            message: None,
            download_url: None,
        };
    };
    let phase = state.phase().clone();
    let (name, version, message) = match phase {
        Phase::Idle => ("idle", None, None),
        Phase::Downloading { version } => ("downloading", Some(version), None),
        Phase::Ready(staged) => ("ready", Some(staged.version), None),
        Phase::Applying { version } => ("applying", Some(version), None),
        Phase::Failed { version, message } => ("failed", Some(version), Some(message)),
    };
    let download_url = message
        .as_ref()
        .and_then(|_| update_source_for_app(app).download_url.map(str::to_string));
    UpdateInstallView {
        installer_supplied: state.installer.is_some(),
        automatic: state.installer.is_some() && state.automatic.load(Ordering::SeqCst),
        phase: name,
        version,
        message,
        download_url,
    }
}

/// Tauri command: where the install stands ([`UpdateInstallView`]).
#[tauri::command]
pub fn update_install_state_command(app: AppHandle) -> UpdateInstallView {
    install_view(&app)
}

/// Tauri command: apply the staged update and relaunch ("Restart to update").
/// On success the app quits through its normal quit path, which flushes pending
/// writes; on failure it returns the message and the app keeps running.
#[tauri::command]
pub async fn apply_update_command(app: AppHandle) -> Result<(), String> {
    apply_update(&app).await?;
    crate::initiate_app_quit(&app);
    Ok(())
}

/// Tauri command: turn automatic updates on or off, saved in the app's
/// preferences. Turning them off leaves a staged update unapplied and brings
/// back the download banner; turning them on again offers it once more.
#[tauri::command]
pub async fn set_automatic_updates_command(app: AppHandle, enabled: bool) -> Result<(), String> {
    let mut prefs = crate::preferences::load_preferences(&app).await?;
    prefs.updates.automatic = enabled;
    crate::preferences::save_preferences(&app, &prefs).await?;
    set_automatic(&app, enabled);
    Ok(())
}

#[cfg(test)]
#[path = "update_install_tests.rs"]
mod tests;
