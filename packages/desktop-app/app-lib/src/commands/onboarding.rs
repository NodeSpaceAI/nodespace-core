//! Onboarding wizard Tauri commands.
//!
//! Handles first-launch setup: PATH configuration, NodeSpace skill
//! installation and the offer to connect a desktop MCP client. Completion state
//! and the user's answer to that offer are persisted to
//! `~/.nodespace/config.json`.
//! Skill installation state is tracked separately in `~/.nodespace/setup.json`.

use super::nodes::status_message;
#[cfg(not(windows))]
use super::shell_rc::{
    any_rc_file_has_path, configure_path_at, known_rc_files, remove_path_from_file, LoginShell,
};
use crate::atomic_file;
use crate::desktop_client::{self, DesktopClient};
use crate::services::GrpcClient;
use crate::skill_setup::{self, SkillSetupResult};
use nodespace_proto::nodespace::{Empty, NodeData, SetLocalPersonIdentityRequest};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tauri::State;
use tonic::Request;

/// Current onboarding status returned to the frontend on startup.
///
/// Deliberately cheap: a config read, a few rc-file reads and one
/// `nodespace --version` probe. The app shell invokes this on EVERY launch
/// just to read `completed`, so nothing slower belongs here — agent
/// detection, which shells out to the skill installer, is its own command
/// ([`detect_agents`]) that only the callers actually needing it pay for.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OnboardingStatus {
    pub completed: bool,
    pub path_configured: bool,
    pub skill_configured: bool,
    /// `nodespace` resolves on the user's shell PATH, by whatever means
    /// (the Homebrew cask, the installer script, our rc line).
    pub path_already_configured: bool,
    /// A known rc file carries NodeSpace's own PATH line, i.e. there is
    /// something for "Remove from PATH" to remove.
    pub path_export_present: bool,
}

/// Which agents the skill installer would target if run right now, as agent
/// ids (`claude-code`, `codex`, `antigravity`, ...).
///
/// Sourced from the installer's own `AGENTS` config rather than a hardcoded
/// home-directory probe here, so this can never name a different set than the
/// install itself targets.
///
/// Separate from [`OnboardingStatus`] because answering it costs a subprocess
/// (see [`skill_setup::detect_agents`]): the onboarding wizard and the
/// Settings → Integrations panel need it, the app shell's per-launch
/// `completed` check does not, and making that check pay for it put a Node
/// runtime start on the startup critical path.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedAgents {
    pub agents: Vec<String>,
    /// True when detection could not run at all (the installer wouldn't
    /// resolve, no runtime on `$PATH`, a non-zero exit). Distinct from an
    /// empty `agents` list, which means detection ran and genuinely found
    /// nothing — the caller must not present a failure as "you have no
    /// coding agents installed".
    pub detection_failed: bool,
}

/// Shape of `~/.nodespace/config.json` on disk.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct NodespaceConfig {
    #[serde(default)]
    onboarding_completed: bool,
    #[serde(default)]
    integrations: IntegrationsConfig,
    /// Set once the user has explicitly saved or skipped the
    /// identity backfill prompt (the nudge shown to an already-onboarded
    /// install whose seeded local person is still blank), so it surfaces at
    /// most once rather than nagging on every launch. The identity itself
    /// stays editable any time from Settings regardless of this flag.
    #[serde(default)]
    identity_prompt_dismissed: bool,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct IntegrationsConfig {
    path_configured: bool,
    skill_configured: bool,
    /// The user said no to connecting a desktop client, or removed the
    /// connection, so first-launch setup does not ask. Cleared by connecting.
    desktop_client_declined: bool,
}

// ── helpers ──────────────────────────────────────────────────────────────────

const CONFIG_FILE: &str = "config.json";

/// Serializes every read-modify-write of `config.json` (see [`update_config`]).
/// Settings → Integrations gates its PATH and skill actions behind
/// independent loading flags, so two commands updating different fields can
/// genuinely overlap; without this, both read the file before either write
/// lands and the later rename silently drops the earlier field. It also keeps
/// two writers off `atomic_file::write_json`'s shared temp path. This process
/// is the file's only writer, so an in-process lock suffices — the same
/// pattern as `window_state.rs`'s `SAVE_LOCK`.
static CONFIG_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn nodespace_dir() -> Result<PathBuf, String> {
    let home = dirs::home_dir().ok_or("Could not determine home directory")?;
    Ok(home.join(".nodespace"))
}

async fn read_config() -> Result<NodespaceConfig, String> {
    read_config_at(&nodespace_dir()?).await
}

async fn read_config_at(dir: &Path) -> Result<NodespaceConfig, String> {
    let raw = match tokio::fs::read_to_string(dir.join(CONFIG_FILE)).await {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(NodespaceConfig::default()),
        Err(e) => return Err(format!("Failed to read config: {e}")),
    };
    serde_json::from_str(&raw).map_err(|e| format!("Failed to parse config: {e}"))
}

/// Apply `mutate` to the persisted config under [`CONFIG_LOCK`] and write the
/// result back atomically (temp file + rename), so neither a concurrent
/// update nor a crash mid-write can lose or corrupt a field. A read or parse
/// failure aborts rather than writing defaults over the real file.
async fn update_config(mutate: impl FnOnce(&mut NodespaceConfig)) -> Result<(), String> {
    update_config_at(&nodespace_dir()?, mutate).await
}

async fn update_config_at(
    dir: &Path,
    mutate: impl FnOnce(&mut NodespaceConfig),
) -> Result<(), String> {
    let _guard = CONFIG_LOCK.lock().await;
    let mut cfg = read_config_at(dir).await.map_err(|e| {
        format!(
            "refusing to update {CONFIG_FILE}: it could not be read ({e}) — \
             writing now would reset every other persisted field"
        )
    })?;
    mutate(&mut cfg);
    atomic_file::write_json(dir, CONFIG_FILE, &cfg).await
}

/// What happened to one rc file.
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PathFileOutcome {
    /// The line was appended to an existing file.
    Written,
    /// The file did not exist and was created with the line.
    Created,
    /// The line was already there; nothing changed.
    Unchanged,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PathFileReport {
    pub path: String,
    pub outcome: PathFileOutcome,
}

/// What [`configure_path`] did, so the wizard can report it instead of
/// claiming success.
#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PathConfigResult {
    /// `nodespace` already resolved on the PATH, so nothing was touched.
    pub already_on_path: bool,
    pub files: Vec<PathFileReport>,
    /// A new PATH reaches new shells only; true when a terminal or agent
    /// session that is already open still cannot find `nodespace`.
    pub restart_required: bool,
}

// ── commands ─────────────────────────────────────────────────────────────────

/// Read persisted onboarding state and detect installed integrations.
///
/// The PATH probe runs the CLI, so the app shell's every-launch call pays for
/// it only while onboarding is still incomplete (the wizard is the one reader
/// of the field then); [`get_integrations_status`] always probes.
#[tauri::command]
pub async fn check_onboarding_status() -> Result<OnboardingStatus, String> {
    onboarding_status(false).await
}

async fn onboarding_status(always_probe_cli: bool) -> Result<OnboardingStatus, String> {
    let cfg = read_config().await?;

    let home = dirs::home_dir().ok_or("Could not determine home directory")?;

    // The real question is whether `nodespace` resolves, not whether a file
    // mentions it: a Homebrew cask links it into place with no rc edit at all.
    let path_already_configured =
        (always_probe_cli || !cfg.onboarding_completed) && cli_resolves_on_path().await;
    let path_export_present = own_path_entry_present(&home).await;

    Ok(OnboardingStatus {
        completed: cfg.onboarding_completed,
        path_configured: cfg.integrations.path_configured,
        skill_configured: cfg.integrations.skill_configured,
        path_already_configured,
        path_export_present,
    })
}

/// Which agents the skill installer would target right now. See
/// [`DetectedAgents`] for why this is separate from
/// [`check_onboarding_status`].
#[tauri::command]
pub async fn detect_agents(app_handle: tauri::AppHandle) -> DetectedAgents {
    match skill_setup::detect_agents(&app_handle).await {
        Some(agents) => DetectedAgents {
            agents,
            detection_failed: false,
        },
        None => DetectedAgents {
            agents: vec![],
            detection_failed: true,
        },
    }
}

/// Add the NodeSpace PATH export to the rc file of the user's login shell
/// (`SHELL`), creating it when missing, and report which file changed.
/// Does nothing when `nodespace` already resolves, and never adds a second
/// export when any known rc file already has one. On Windows it appends the
/// CLI directory to the user `Path` in the registry instead. Updates the
/// `path_configured` flag in config.json only when the PATH is in place.
#[tauri::command]
pub async fn configure_path() -> Result<PathConfigResult, String> {
    let home = dirs::home_dir().ok_or("Could not determine home directory")?;
    let cli_on_path = cli_resolves_on_path().await;

    #[cfg(windows)]
    let result = configure_user_path_windows(home, cli_on_path).await?;
    #[cfg(not(windows))]
    let result = {
        let shell = LoginShell::from_env(std::env::var("SHELL").ok().as_deref());
        configure_path_at(&home, shell, cli_on_path).await?
    };

    // Recorded only when NodeSpace's own line is in place; a CLI that already
    // resolves by other means (the cask) left nothing of ours configured.
    if !result.already_on_path {
        update_config(|cfg| cfg.integrations.path_configured = true).await?;
    }
    Ok(result)
}

/// The Windows counterpart of [`configure_path_at`]: append the CLI directory
/// to the user `Path` in the registry, which every terminal opened afterwards
/// reads. The report names the registry value instead of an rc file.
#[cfg(windows)]
async fn configure_user_path_windows(
    home: PathBuf,
    cli_on_path: bool,
) -> Result<PathConfigResult, String> {
    if cli_on_path {
        return Ok(PathConfigResult {
            already_on_path: true,
            files: Vec::new(),
            restart_required: false,
        });
    }
    let written = tokio::task::spawn_blocking(move || crate::windows_path::add_cli_dir(&home))
        .await
        .map_err(|e| format!("Adding to your user Path failed: {e}"))??;
    Ok(PathConfigResult {
        already_on_path: false,
        files: vec![PathFileReport {
            path: WINDOWS_USER_PATH.to_string(),
            outcome: if written {
                PathFileOutcome::Written
            } else {
                PathFileOutcome::Unchanged
            },
        }],
        restart_required: true,
    })
}

/// Where [`configure_user_path_windows`] writes, as the user sees it named.
#[cfg(windows)]
const WINDOWS_USER_PATH: &str = r"your user Path (HKEY_CURRENT_USER\Environment)";

/// Whether NodeSpace's own PATH entry is in place: a block in a known rc
/// file, or on Windows the CLI directory in the user `Path`.
async fn own_path_entry_present(home: &Path) -> bool {
    #[cfg(windows)]
    {
        let home = home.to_path_buf();
        tokio::task::spawn_blocking(move || crate::windows_path::cli_dir_on_user_path(&home))
            .await
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        any_rc_file_has_path(home).await
    }
}

/// Whether `nodespace` resolves where [`skill_setup::check_cli_on_path`]
/// looks: on macOS and Linux the system PATH plus the usual per-user bin
/// directories (not the user's own rc files), on Windows the machine and user
/// `Path` in the registry. The probe blocks, so it is kept off the async
/// worker threads.
async fn cli_resolves_on_path() -> bool {
    skill_setup::check_cli_on_path_async().await
}

/// Install the NodeSpace skill into detected agents (delegates to skill_setup).
/// Idempotent when called via the onboarding wizard. It does not write
/// skill_configured: finishing the wizard does ([`complete_onboarding`]).
///
/// Returns the full result (not just success/failure) so the wizard can name
/// which agents actually got the skill, and which were detected but had
/// nothing to install -- a bare `Ok(())` gave the caller no way to report
/// that, which is what made a correct multi-agent install read as silence.
#[tauri::command]
pub async fn configure_skill(app_handle: tauri::AppHandle) -> Result<SkillSetupResult, String> {
    let result = skill_setup::install_skill(false, &app_handle).await;
    if result.success {
        Ok(result)
    } else {
        Err(result
            .error
            .unwrap_or_else(|| "Skill installation failed".to_string()))
    }
}

/// Run the skill installer (for manual re-trigger from Settings → Integrations).
/// `force = true` bypasses the idempotency guard in setup.json.
#[tauri::command]
pub async fn install_skill(
    force: bool,
    app_handle: tauri::AppHandle,
) -> Result<SkillSetupResult, String> {
    Ok(skill_setup::install_skill(force, &app_handle).await)
}

/// Return the current skill setup status without re-running the installer.
///
/// `agents_installed` is revalidated against the filesystem (via the
/// installer's `status` subcommand) before being returned -- the persisted
/// list is only ever written by a successful install and otherwise never
/// checked, so it would otherwise keep claiming a harness has the skill long
/// after a user deleted that harness's skill directory by hand.
#[tauri::command]
pub async fn get_skill_setup_status(
    app_handle: tauri::AppHandle,
) -> Result<SkillSetupResult, String> {
    let state = skill_setup::read_setup_state()
        .await
        .map_err(|e| e.to_string())?;
    let cli_on_path = skill_setup::check_cli_on_path_async().await;
    let agents_installed =
        skill_setup::revalidate_agents_installed_locked(state.agents_installed, &app_handle).await;
    Ok(SkillSetupResult {
        success: state.skill_installed,
        agents_installed,
        agents_skipped: vec![],
        cli_on_path,
        cli_warning: skill_setup::cli_warning(cli_on_path),
        error: None,
        failure_is_new: false,
    })
}

/// Remove the NodeSpace PATH export from every rc file it may have been
/// written to, or on Windows the CLI directory from the user `Path`. Updates
/// the `path_configured` flag in config.json.
#[tauri::command]
pub async fn remove_from_path() -> Result<(), String> {
    let home = dirs::home_dir().ok_or("Could not determine home directory")?;
    #[cfg(windows)]
    tokio::task::spawn_blocking(move || crate::windows_path::remove_cli_dir(&home))
        .await
        .map_err(|e| format!("Removing from your user Path failed: {e}"))??;
    #[cfg(not(windows))]
    for file in known_rc_files(&home) {
        remove_path_from_file(&file).await?;
    }

    update_config(|cfg| cfg.integrations.path_configured = false).await
}

/// Return live integration status (path + skill) without running any installer.
#[tauri::command]
pub async fn get_integrations_status() -> Result<OnboardingStatus, String> {
    onboarding_status(true).await
}

/// Remove the NodeSpace skill files from every installed-into agent's skill
/// directory (Claude Code, Codex, Antigravity CLI, OpenCode -- whichever the
/// installer's `AGENTS` config currently lists), by delegating to
/// `install.ts`'s own `uninstall` command. Records the removal in setup.json
/// (so launch-time installs skip it; authoritative for get_skill_setup_status)
/// and clears skill_configured in config.json.
#[tauri::command]
pub async fn remove_skill(app_handle: tauri::AppHandle) -> Result<(), String> {
    skill_setup::uninstall_skill(&app_handle).await?;

    update_config(|cfg| cfg.integrations.skill_configured = false).await
}

/// Persist the onboarding completion state to `~/.nodespace/config.json`.
/// `identity_skipped` is true when the main wizard's identity step was shown
/// and the user explicitly skipped it (never asked, or saved, both leave it
/// false). Setting `identity_prompt_dismissed` here mirrors
/// `dismiss_identity_backfill_prompt`: a user who just said no to the exact
/// same prompt during first-run setup should not be hit with the standalone
/// backfill nudge on their very next launch.
///
/// `path_configured` and `skill_configured` say what this run of the wizard
/// set up. They only set a flag: a step skipped because it was already set up
/// leaves its flag as it was. Removing the PATH entry or the skill clears it.
#[tauri::command]
pub async fn complete_onboarding(
    path_configured: bool,
    skill_configured: bool,
    identity_skipped: bool,
) -> Result<(), String> {
    record_onboarding_completed(
        &nodespace_dir()?,
        path_configured,
        skill_configured,
        identity_skipped,
    )
    .await
}

async fn record_onboarding_completed(
    dir: &Path,
    path_configured: bool,
    skill_configured: bool,
    identity_skipped: bool,
) -> Result<(), String> {
    update_config_at(dir, |cfg| {
        cfg.onboarding_completed = true;
        if path_configured {
            cfg.integrations.path_configured = true;
        }
        if skill_configured {
            cfg.integrations.skill_configured = true;
        }
        if identity_skipped {
            cfg.identity_prompt_dismissed = true;
        }
    })
    .await
}

// ── desktop MCP clients ──────────────────────────────────────────────────────

/// A desktop client and whether first-launch setup should ask about it.
#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DesktopClientStatus {
    #[serde(flatten)]
    pub client: DesktopClient,
    /// Installed, not connected, and the user has not already said no.
    pub offer: bool,
}

fn desktop_client_statuses(
    clients: Vec<DesktopClient>,
    declined: bool,
) -> Vec<DesktopClientStatus> {
    clients
        .into_iter()
        .map(|client| DesktopClientStatus {
            offer: client.detected && !client.connected && !declined,
            client,
        })
        .collect()
}

async fn record_desktop_answer(dir: &Path, declined: bool) -> Result<(), String> {
    update_config_at(dir, |cfg| {
        cfg.integrations.desktop_client_declined = declined
    })
    .await
}

/// Remember the answer behind an edit that has already been made. A failure is
/// only logged: reporting it as the command's would say the client's config was
/// not changed when it was.
async fn remember_after_edit(declined: bool) {
    let recorded = match nodespace_dir() {
        Ok(dir) => record_desktop_answer(&dir, declined).await,
        Err(e) => Err(e),
    };
    if let Err(e) = recorded {
        tracing::warn!("Could not remember the desktop client answer: {e}");
    }
}

/// The desktop clients on this machine and their connection to NodeSpace.
/// Writes nothing.
#[tauri::command]
pub async fn get_desktop_clients(
    app_handle: tauri::AppHandle,
) -> Result<Vec<DesktopClientStatus>, String> {
    let clients = desktop_client::list(&app_handle).await?;
    let declined = read_config().await?.integrations.desktop_client_declined;
    Ok(desktop_client_statuses(clients, declined))
}

/// Write NodeSpace's entry into `client`'s config. The frontend calls this only
/// from a control that names the file and that the user pressed.
#[tauri::command]
pub async fn connect_desktop_client(
    client: String,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    desktop_client::connect(&app_handle, &client).await?;
    remember_after_edit(false).await;
    Ok(())
}

/// Remove NodeSpace's entry from `client`'s config.
#[tauri::command]
pub async fn disconnect_desktop_client(
    client: String,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    desktop_client::disconnect(&app_handle, &client).await?;
    remember_after_edit(true).await;
    Ok(())
}

/// Remember a no to the first-launch question. Touches no client's config.
#[tauri::command]
pub async fn decline_desktop_clients() -> Result<(), String> {
    record_desktop_answer(&nodespace_dir()?, true).await
}

// ── local identity (ADR-037) ─────────────────────────────────────────────────

/// The seeded local-user PersonNode's identity, as shown to the frontend.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LocalIdentity {
    pub node_id: String,
    pub first_name: String,
    pub last_name: String,
    pub email: String,
    /// True when neither name field nor email has ever been filled in —
    /// drives both the onboarding wizard's identity step (shown only when
    /// blank) and the backfill nudge for already-onboarded installs.
    pub is_blank: bool,
}

fn local_identity_from_node_data(data: NodeData) -> LocalIdentity {
    let props: serde_json::Value = serde_json::from_str(&data.properties).unwrap_or_default();
    let first_name = props
        .get("person")
        .and_then(|p| p.get("first_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let last_name = props
        .get("person")
        .and_then(|p| p.get("last_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let email = props
        .get("person")
        .and_then(|p| p.get("email"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let is_blank = first_name.is_empty() && last_name.is_empty() && email.is_empty();
    LocalIdentity {
        node_id: data.id,
        first_name,
        last_name,
        email,
        is_blank,
    }
}

/// Read the seeded local-user PersonNode's current identity. `None` only
/// when the database has no person node at all (should not happen post-seed).
#[tauri::command]
pub async fn get_local_identity(
    client: State<'_, GrpcClient>,
) -> Result<Option<LocalIdentity>, String> {
    let mut c = client.client().await;
    let resp = c
        .get_local_person(Request::new(Empty {}))
        .await
        .map_err(status_message)?
        .into_inner();
    Ok(resp
        .node
        .and_then(|n| n.node_data)
        .map(local_identity_from_node_data))
}

/// Write first_name/last_name/email into the seeded local-user PersonNode
/// (never a newly created one — see
/// `NodeService::set_local_person_identity`). All fields are written
/// together; an empty value clears that field.
#[tauri::command]
pub async fn set_local_identity(
    client: State<'_, GrpcClient>,
    first_name: String,
    last_name: String,
    email: String,
) -> Result<LocalIdentity, String> {
    let mut c = client.client().await;
    let resp = c
        .set_local_person_identity(Request::new(SetLocalPersonIdentityRequest {
            first_name,
            last_name,
            email,
        }))
        .await
        .map_err(status_message)?
        .into_inner();
    let data = resp
        .node_data
        .ok_or_else(|| "gRPC response missing node_data".to_string())?;
    Ok(local_identity_from_node_data(data))
}

/// Best-effort suggestion for the identity prompt, sourced from `git config`
/// (both fields), falling back to the OS account's full name for `name`
/// alone. Never written anywhere on its own — the caller shows this for
/// confirmation only ("prefill, do not auto-commit").
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct IdentityPrefill {
    pub name: Option<String>,
    pub email: Option<String>,
}

#[tauri::command]
pub async fn get_identity_prefill() -> IdentityPrefill {
    let git_name = run_git_config("user.name").await;
    let git_email = run_git_config("user.email").await;
    let name = match git_name {
        Some(n) => Some(n),
        None => os_full_name().await,
    };
    IdentityPrefill {
        name,
        email: git_email,
    }
}

async fn run_git_config(key: &str) -> Option<String> {
    let mut command = tokio::process::Command::new("git");
    // A GUI process has no console, so Windows would flash one for `git`.
    #[cfg(windows)]
    command.creation_flags(crate::daemon_setup::CREATE_NO_WINDOW);
    let output = command.args(["config", "--get", key]).output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

/// Best-effort, macOS/Linux-oriented (the only currently-shipped desktop
/// platforms): the account's Real Name via `id -F`, distinct from the short
/// login name `whoami`/`$USER` would return. Absent on Windows — the command
/// simply fails to spawn there, which resolves to `None` like any other miss.
async fn os_full_name() -> Option<String> {
    let output = tokio::process::Command::new("id")
        .arg("-F")
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

/// Whether the backfill nudge should fire for an already-onboarded install:
/// true only when the seeded local person is still blank AND the user has
/// not already dismissed the nudge once (see `dismiss_identity_backfill_prompt`).
#[tauri::command]
pub async fn should_prompt_identity_backfill(
    client: State<'_, GrpcClient>,
) -> Result<bool, String> {
    let cfg = read_config().await?;
    if cfg.identity_prompt_dismissed {
        return Ok(false);
    }
    let mut c = client.client().await;
    let resp = c
        .get_local_person(Request::new(Empty {}))
        .await
        .map_err(status_message)?
        .into_inner();
    Ok(resp
        .node
        .and_then(|n| n.node_data)
        .map(|data| local_identity_from_node_data(data).is_blank)
        .unwrap_or(false))
}

/// Persist that the backfill nudge has been shown and resolved (saved or
/// skipped) once, so it does not reappear on every subsequent launch. The
/// identity itself stays editable any time from Settings regardless.
#[tauri::command]
pub async fn dismiss_identity_backfill_prompt() -> Result<(), String> {
    update_config(|cfg| cfg.identity_prompt_dismissed = true).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Proves `CONFIG_LOCK` prevents the lost-update race: concurrent updates
    /// to DIFFERENT fields, all racing the same read-modify-write cycle.
    /// Without the lock a later rename can overwrite a file read before an
    /// earlier update landed, dropping that update's field.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_updates_to_different_fields_all_survive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dir_path = dir.path().to_path_buf();

        let mut tasks = Vec::new();
        for i in 0..20u32 {
            let dir_path = dir_path.clone();
            tasks.push(tokio::spawn(async move {
                update_config_at(&dir_path, |cfg| match i % 4 {
                    0 => cfg.onboarding_completed = true,
                    1 => cfg.integrations.path_configured = true,
                    2 => cfg.integrations.skill_configured = true,
                    _ => cfg.identity_prompt_dismissed = true,
                })
                .await
            }));
        }
        for t in tasks {
            t.await.expect("task panicked").expect("update failed");
        }

        let cfg = read_config_at(&dir_path).await.expect("read failed");
        assert!(cfg.onboarding_completed);
        assert!(cfg.integrations.path_configured);
        assert!(cfg.integrations.skill_configured);
        assert!(cfg.identity_prompt_dismissed);
        assert!(!dir_path.join("config.json.tmp").exists());
    }

    fn claude_desktop(detected: bool, connected: bool) -> DesktopClient {
        DesktopClient {
            client: "claude-desktop".into(),
            display_name: "Claude Desktop".into(),
            config_path: "/home/u/claude_desktop_config.json".into(),
            detected,
            connected,
            command: None,
            foreign_command: false,
            problem: None,
        }
    }

    #[test]
    fn a_desktop_client_is_offered_only_when_present_unconnected_and_not_declined() {
        for (detected, connected, declined, offer) in [
            (true, false, false, true),
            (false, false, false, false),
            (true, true, false, false),
            (true, false, true, false),
        ] {
            let statuses =
                desktop_client_statuses(vec![claude_desktop(detected, connected)], declined);
            assert_eq!(
                statuses[0].offer, offer,
                "detected={detected} connected={connected} declined={declined}"
            );
        }
    }

    /// A no outlives the launch that gave it, and setup completing afterwards
    /// does not forget it.
    #[tokio::test]
    async fn a_declined_desktop_client_stays_declined() {
        let dir = tempfile::tempdir().expect("tempdir");
        record_desktop_answer(dir.path(), true)
            .await
            .expect("record");
        update_config_at(dir.path(), |cfg| cfg.onboarding_completed = true)
            .await
            .expect("complete");

        let cfg = read_config_at(dir.path()).await.expect("read");
        assert!(cfg.integrations.desktop_client_declined);

        record_desktop_answer(dir.path(), false)
            .await
            .expect("connect");
        let cfg = read_config_at(dir.path()).await.expect("read");
        assert!(!cfg.integrations.desktop_client_declined);
        assert!(cfg.onboarding_completed);
    }

    /// Finishing setup again past steps that were already set up keeps their
    /// flags, and records setup as completed.
    #[tokio::test]
    async fn completing_setup_keeps_the_flags_already_saved() {
        let dir = tempfile::tempdir().expect("tempdir");
        update_config_at(dir.path(), |cfg| {
            cfg.integrations.path_configured = true;
            cfg.integrations.skill_configured = true;
        })
        .await
        .expect("seed");

        record_onboarding_completed(dir.path(), false, false, false)
            .await
            .expect("complete");

        let cfg = read_config_at(dir.path()).await.expect("read");
        assert!(cfg.onboarding_completed);
        assert!(cfg.integrations.path_configured);
        assert!(cfg.integrations.skill_configured);
        assert!(!cfg.identity_prompt_dismissed);

        record_onboarding_completed(dir.path(), true, true, true)
            .await
            .expect("complete again");
        let cfg = read_config_at(dir.path()).await.expect("read");
        assert!(cfg.integrations.path_configured);
        assert!(cfg.integrations.skill_configured);
        assert!(cfg.identity_prompt_dismissed);
    }

    /// An unparseable config must abort the update rather than write defaults
    /// over it, which would silently reset every other persisted field.
    #[tokio::test]
    async fn unparseable_config_is_not_overwritten() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(CONFIG_FILE);
        tokio::fs::write(&path, "{ not json").await.expect("seed");

        let result = update_config_at(dir.path(), |cfg| cfg.onboarding_completed = true).await;

        assert!(result.is_err());
        let raw = tokio::fs::read_to_string(&path).await.expect("read");
        assert_eq!(raw, "{ not json");
    }
}
