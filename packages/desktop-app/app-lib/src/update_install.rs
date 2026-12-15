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
//!    [`UPDATE_PROGRESS_EVENT`]. The banner stays hidden meanwhile. Turning
//!    automatic updates off, or quitting, cancels the download.
//! 2. **Ready.** Once staged, [`UPDATE_READY_EVENT`] fires and the banner offers
//!    "Restart to update". A newer version found later is staged in its place;
//!    the older one is kept until the newer one is ready, and then discarded
//!    ([`UpdateInstaller::discard`]).
//! 3. **Apply.** The banner flushes pending writes, then runs
//!    [`apply_update_command`], which asks the installer to apply the update and
//!    relaunch ([`UpdateInstaller::apply_and_restart`]) and then quits through
//!    the app's normal quit path. Quitting with an update ready applies it
//!    without a relaunch ([`UpdateInstaller::apply_on_quit`]), after the window
//!    has flushed and closed, telling the installer why the app is quitting
//!    ([`QuitReason`]).
//! 4. **Failure.** A failed stage or apply fires [`UPDATE_FAILED_EVENT`]; the
//!    banner shows the installer's message and the source's download link, and
//!    the app keeps running.
//!
//! Without an installer, with automatic updates off, or for an update whose
//! source named no package, nothing here runs and the banner offers the download
//! link exactly as it does with core alone.

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::FutureExt;
use serde::Serialize;
use tauri::{AppHandle, Manager, Runtime};
use tokio_util::sync::CancellationToken;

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

/// How long the app waits for [`UpdateInstaller::apply_on_quit`] before it
/// exits without it. The call runs on its own thread; past this the app exits
/// and the thread ends with the process.
pub const APPLY_ON_QUIT_TIMEOUT: Duration = Duration::from_secs(5);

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
/// holds it between [`UpdateInstaller::stage`] and the apply or discard call
/// and never reads `path`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedUpdate {
    /// The version staged, shown in "Restart to update".
    pub version: String,
    /// Where the installer keeps what it staged.
    pub path: PathBuf,
}

/// Why the app is quitting, as [`UpdateInstaller::apply_on_quit`] is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum QuitReason {
    /// The person closed the app: its window, Cmd-Q or the app menu's Quit.
    /// The daemon stays running.
    Person,
    /// macOS asked the app to quit: the Dock's Quit, Quit from the app
    /// switcher or AppleScript, logging out, restarting or shutting down. The
    /// daemon may be about to stop too. A Dock Quit counts as `System`, so it
    /// does not by itself mean the person is logging out.
    System,
    /// The process received SIGTERM. The daemon's tray Quit sends it when it
    /// stops the daemon, so the person may have stopped the daemon on purpose.
    Signal,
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
/// whose source named a package. The message of every error from `stage` and
/// `apply_and_restart` is shown to the person beside the download link, cut to
/// a short length, so word it for them in one plain sentence; the app keeps
/// running after any error. A panic in any method is caught and treated as an
/// error.
///
/// # The daemon stays up while this process runs
///
/// No method may stop or restart the daemon. The app still writes through it
/// after `apply_and_restart` returns (its window flushes pending writes as it
/// closes), and quitting the app leaves the daemon running. Stopping the daemon
/// for the swap, and starting it again, is done by whatever the installer
/// starts to outlive this process, once this process has exited.
#[async_trait::async_trait]
pub trait UpdateInstaller: Send + Sync + 'static {
    /// Downloads `offer`'s package, checks it, and prepares it to be applied.
    ///
    /// Runs in the background, one at a time, at most once per version while
    /// the app runs, and must not change the installed app: the person may keep
    /// working for hours, or turn automatic updates off, before anything is
    /// applied.
    ///
    /// `cancel` is cancelled when the person turns automatic updates off and
    /// when the app quits; stop soon after, returning anything (core ignores
    /// the result). A stage may also be abandoned at any point because the
    /// process exits, so keep its files resumable: a later `stage` of the same
    /// version picks them up.
    async fn stage(
        &self,
        offer: UpdateOffer,
        progress: ProgressSink,
        cancel: CancellationToken,
    ) -> anyhow::Result<StagedUpdate>;

    /// Applies `staged` and arranges for the new version to start.
    ///
    /// Called when the person clicks "Restart to update", after the window has
    /// flushed its pending writes. When it returns `Ok`, core quits the app
    /// through its normal quit path, so the swap and the relaunch are the
    /// installer's to arrange from something that waits for this process to
    /// exit. It must not stop the daemon (see the trait's docs). On `Err`
    /// nothing quits.
    async fn apply_and_restart(&self, staged: StagedUpdate) -> anyhow::Result<()>;

    /// Applies `staged` as the app quits, with no relaunch of the app.
    ///
    /// Called once, during exit, after the window has flushed its pending
    /// writes and closed. Start whatever outlives the process and return: the
    /// app waits at most [`APPLY_ON_QUIT_TIMEOUT`] and then exits anyway. It
    /// must not stop the daemon itself (see the trait's docs). `reason` says
    /// why the app is quitting; after [`QuitReason::Signal`] the person may
    /// have stopped the daemon on purpose, so leave it stopped if it is.
    fn apply_on_quit(&self, staged: StagedUpdate, reason: QuitReason) -> anyhow::Result<()>;

    /// Removes what `stage` left for `staged`, which will not be applied: a
    /// newer version was staged in its place. Best effort; return quickly.
    fn discard(&self, staged: StagedUpdate);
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
#[derive(Clone, Debug)]
enum Phase {
    Idle,
    Downloading {
        version: String,
        cancel: CancellationToken,
        /// The update staged before this download started, kept until this one
        /// is ready.
        previous: Option<StagedUpdate>,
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

/// The installer, the automatic-updates setting, the install's phase and why
/// the app is quitting, in managed state. [`assemble`](crate::assemble) manages
/// it, with no installer when the app crate supplies none.
pub(crate) struct UpdateInstallState {
    installer: Option<Arc<dyn UpdateInstaller>>,
    automatic: AtomicBool,
    phase: Mutex<Phase>,
    quit_reason: Mutex<Option<QuitReason>>,
    /// Held by a stage from before it starts until its result is recorded, so
    /// stages run one at a time: a stage started after a cancel waits for the
    /// cancelled one to return.
    stage_turn: Arc<tokio::sync::Mutex<()>>,
}

impl UpdateInstallState {
    pub(crate) fn new(installer: Option<Arc<dyn UpdateInstaller>>) -> Self {
        Self {
            installer,
            automatic: AtomicBool::new(true),
            phase: Mutex::new(Phase::Idle),
            quit_reason: Mutex::new(None),
            stage_turn: Arc::default(),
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
/// Turning them off cancels a download in progress.
pub(crate) fn set_automatic<R: Runtime>(app: &AppHandle<R>, on: bool) {
    if let Some(state) = app.try_state::<UpdateInstallState>() {
        state.automatic.store(on, Ordering::SeqCst);
        if !on {
            cancel_download(&state);
        }
    }
}

/// Cancels a download in progress. The phase goes back to the update staged
/// before it, or to idle, so a later check starts the download again.
fn cancel_download(state: &UpdateInstallState) {
    let mut phase = state.phase();
    if let Phase::Downloading {
        cancel, previous, ..
    } = &*phase
    {
        cancel.cancel();
        *phase = previous.clone().map_or(Phase::Idle, Phase::Ready);
    }
}

/// Records why the app is quitting, for [`UpdateInstaller::apply_on_quit`].
/// The first reason recorded wins; with none, the reason is
/// [`QuitReason::Person`].
pub(crate) fn note_quit_reason<R: Runtime>(app: &AppHandle<R>, reason: QuitReason) {
    if let Some(state) = app.try_state::<UpdateInstallState>() {
        state
            .quit_reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(reason);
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

    let cancel = CancellationToken::new();
    {
        let mut phase = state.phase();
        let previous = match &*phase {
            Phase::Idle => None,
            Phase::Failed { version: v, .. } if v == version => return true,
            Phase::Failed { .. } => None,
            Phase::Ready(staged) if staged.version == *version => return true,
            Phase::Ready(staged) => Some(staged.clone()),
            // One download at a time, and nothing more once an update is
            // being applied; another version waits for a later check.
            Phase::Downloading { .. } | Phase::Applying { .. } => return true,
        };
        *phase = Phase::Downloading {
            version: version.clone(),
            cancel: cancel.clone(),
            previous,
        };
    }

    let offer = UpdateOffer {
        version: version.clone(),
        url: package.url.clone(),
        sha256: package.sha256.clone(),
    };
    let app = app.clone();
    let turn = Arc::clone(&state.stage_turn);
    tauri::async_runtime::spawn(async move {
        // Waits for a stage still returning from a cancel.
        let _turn = turn.lock().await;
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
        let outcome = if cancel.is_cancelled() {
            Err(anyhow::anyhow!("cancelled before it started"))
        } else {
            AssertUnwindSafe(installer.stage(offer, progress, cancel.clone()))
                .catch_unwind()
                .await
                .unwrap_or_else(|panic| Err(anyhow::anyhow!(panic_message(&panic))))
        };
        finish_stage(&app, &installer, &version, &cancel, outcome);
    });
    true
}

/// Records how staging `version` ended and tells the frontend.
///
/// A cancelled download changes nothing more (the cancel already set the
/// phase), and anything it staged anyway is discarded, unless its version is
/// the one now downloading, ready or being applied: a stage of the same version
/// started after the cancel uses the same files. A newly staged update
/// replaces the one staged before it, which is discarded; a failed one falls
/// back to that earlier update when there is one, and is reported otherwise.
fn finish_stage<R: Runtime>(
    app: &AppHandle<R>,
    installer: &Arc<dyn UpdateInstaller>,
    version: &str,
    cancel: &CancellationToken,
    outcome: anyhow::Result<StagedUpdate>,
) {
    let Some(state) = app.try_state::<UpdateInstallState>() else {
        return;
    };
    let mut phase = state.phase();
    let current = match &*phase {
        Phase::Downloading {
            version: v,
            cancel: current,
            previous,
        } if v == version && !cancel.is_cancelled() && !current.is_cancelled() => {
            Some(previous.clone())
        }
        _ => None,
    };
    let Some(previous) = current else {
        let in_use = match &*phase {
            Phase::Downloading { version, .. } | Phase::Applying { version } => {
                Some(version.clone())
            }
            Phase::Ready(staged) => Some(staged.version.clone()),
            Phase::Idle | Phase::Failed { .. } => None,
        };
        drop(phase);
        if let Ok(staged) = outcome {
            if in_use.as_deref() != Some(staged.version.as_str()) {
                installer.discard(staged);
            }
        }
        return;
    };
    match outcome {
        Ok(staged) => {
            let ready = UpdateReady {
                version: staged.version.clone(),
            };
            *phase = Phase::Ready(staged);
            drop(phase);
            if let Some(previous) = previous {
                installer.discard(previous);
            }
            crate::window_routing::emit_routed(app, UPDATE_READY_EVENT, ready, None);
        }
        Err(error) => match previous {
            Some(previous) => {
                tracing::warn!(
                    version,
                    error = %format!("{error:#}"),
                    kept = previous.version,
                    "staging a newer update failed; the update staged before it is kept"
                );
                let ready = UpdateReady {
                    version: previous.version.clone(),
                };
                *phase = Phase::Ready(previous);
                drop(phase);
                crate::window_routing::emit_routed(app, UPDATE_READY_EVENT, ready, None);
            }
            None => {
                drop(phase);
                fail(app, &state, version, &error);
            }
        },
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

/// [`apply_update`], then `quit` when it succeeded. "Restart to update" passes
/// the app's normal quit path.
pub(crate) async fn apply_update_then_quit<R: Runtime>(
    app: &AppHandle<R>,
    quit: impl FnOnce(&AppHandle<R>),
) -> Result<(), String> {
    apply_update(app).await?;
    quit(app);
    Ok(())
}

/// What the app does about updates as it quits: cancel a download in progress,
/// then apply a staged update when automatic updates are on, bounded by
/// [`APPLY_ON_QUIT_TIMEOUT`]. Runs once: the update is then marked as being
/// applied, so a second exit event, or an exit after "Restart to update",
/// applies nothing more.
pub(crate) fn on_quit<R: Runtime>(app: &AppHandle<R>) {
    on_quit_within(app, APPLY_ON_QUIT_TIMEOUT);
}

fn on_quit_within<R: Runtime>(app: &AppHandle<R>, timeout: Duration) {
    let Some(state) = app.try_state::<UpdateInstallState>() else {
        return;
    };
    cancel_download(&state);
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
    let reason = state
        .quit_reason
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .unwrap_or(QuitReason::Person);
    let version = staged.version.clone();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let outcome =
            std::panic::catch_unwind(AssertUnwindSafe(|| installer.apply_on_quit(staged, reason)))
                .unwrap_or_else(|panic| Err(anyhow::anyhow!(panic_message(&panic))));
        let _ = sender.send(outcome);
    });
    match receiver.recv_timeout(timeout) {
        Ok(Ok(())) => tracing::info!(version, ?reason, "update handed to the installer on quit"),
        Ok(Err(error)) => {
            tracing::error!(version, error = %format!("{error:#}"), "update on quit failed")
        }
        Err(_) => tracing::error!(
            version,
            ?timeout,
            "the installer did not return in time on quit; exiting without waiting"
        ),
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
        Phase::Downloading { version, .. } => ("downloading", Some(version), None),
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
/// The frontend flushes pending writes before it calls this. On success the
/// app quits through its normal quit path; on failure it returns the message
/// and the app keeps running.
#[tauri::command]
pub async fn apply_update_command(app: AppHandle) -> Result<(), String> {
    apply_update_then_quit(&app, crate::initiate_app_quit).await
}

/// Tauri command: turn automatic updates on or off, saved in the app's
/// preferences. Turning them off cancels a download in progress, leaves a
/// staged update unapplied and brings back the download banner; turning them on
/// again offers it once more.
#[tauri::command]
pub async fn set_automatic_updates_command(app: AppHandle, enabled: bool) -> Result<(), String> {
    let dir = crate::preferences::config_dir(&app)?;
    crate::preferences::save_automatic_updates_in(&dir, enabled).await?;
    set_automatic(&app, enabled);
    Ok(())
}

#[cfg(test)]
#[path = "update_install_tests.rs"]
mod tests;
