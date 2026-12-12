//! Launch-time skill installer.
//!
//! Runs the bundled `packages/skill` installer to copy SKILL.md and agent
//! harness plugins into detected agents' directories. Persists completion state to
//! `~/.nodespace/setup.json`, with a digest of the package it installed (see
//! `skill_package_digest`), so a later launch installs nothing while the
//! bundled package is unchanged and installs again once an app upgrade
//! changes it. A removal from Settings is kept across upgrades.
//!
//! # Two ways to run the installer
//!
//! Preferred: the compiled standalone binary (`bun build --compile packages/
//! skill/src/install.ts`, staged as the `nodespace-skill-installer`
//! `externalBin` sidecar — see `resolve_compiled_installer_path`). No
//! external runtime needed at all; a packaged app's end user has no reason
//! to have `bun` or `node` installed, so this is what a real release build
//! actually uses.
//!
//! Fallback: the plain JS build (`dist/install.js`, executed via `bun` or
//! `node` — never `npx`/`npm`, see [`INSTALLER_RUNTIMES`]) when the compiled
//! binary isn't available — a dev/source checkout that hasn't run the
//! compile step, or a platform this hasn't been wired up for yet. See
//! `resolve_installer_path`.
//!
//! Before the compiled binary is invoked, [`resolve_installer`] checks (and
//! self-heals, via [`ensure_installer_executable`]) that it still carries the
//! executable bit a build-time chmod or artifact round-trip could otherwise
//! silently strip — mirroring the runtime self-heal
//! `daemon_setup::extract_sidecar_if_changed` already does for the
//! `nodespaced`/`nodespace` sidecars.
//!
//! Also verifies that the `nodespace` CLI is resolvable on $PATH and emits a
//! warning if not (the skill is useless until the CLI is installed).
//!
//! # Failure surfacing
//!
//! A genuine install failure is logged at `WARN`; subsequent launches with
//! the same still-unresolved failure log at `DEBUG` only (retries keep
//! happening — the environment may since have been fixed, e.g. `bun` got
//! installed — but the log doesn't repeat the warning every launch). A
//! later success clears the persisted failure flag.
//!
//! [`SkillSetupResult::failure_is_new`] tells a caller whether *this*
//! failure is the first one seen (vs. a repeat of an already-known one).
//! Only the fire-and-forget startup call site (`lib.rs`) acts on it — it has
//! no other way to reach the user, so it pushes a one-time `skill:install-failed`
//! event to the frontend when `failure_is_new` is true. The onboarding/manual
//! retry commands (`configure_skill`, `install_skill`) don't need this: their
//! caller is a UI action already awaiting the command's return value, so
//! `error` on the returned `SkillSetupResult` is all they need — emitting the
//! event there too would show the same failure twice (once inline, once as a
//! toast).
//!
//! # Coexistence with the skill-triggered CLI/GUI install path
//!
//! `nodespace-website`'s `install.sh` (the `curl -fsSL https://nodespace.ai/
//! install.sh | sh` one-liner, also invoked non-interactively via `--no-gui`
//! from the skill's own failure-recovery guidance) installs the `nodespace`/
//! `nodespaced` **binaries** — it never touches SKILL.md or an agent's skill
//! directory, so it cannot race or clobber what this module installs.
//! `install.sh` does not write `~/.nodespace/setup.json` either, so a machine
//! that got its CLI via `install.sh` and later launches the GUI for the first
//! time gets one real skill install here. An installer that did install skill
//! files would have to record `skill_installed` and `skill_package_digest`
//! there, or [`install_skill`]'s guard installs the bundled package over it.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use tauri::{AppHandle, Manager};

const SETUP_FILE: &str = ".nodespace/setup.json";

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SetupState {
    pub skill_installed: bool,
    /// Set when the most recent install attempt failed and cleared on
    /// success. Used solely to decide whether a failure is "new" (surface
    /// it) or a repeat of an already-known failure (log quietly, no event).
    /// It can be set alongside `skill_installed`: a failed reinstall keeps
    /// the earlier install on record (see `failed_state`).
    pub skill_install_failed: bool,
    /// Agents the last successful install actually wrote files into. Read
    /// back by [`install_skill`]'s idempotency guard so the answer survives
    /// past the run that produced it -- without this, every later launch
    /// (and the Settings page, which calls the same status command) saw an
    /// empty list once `skill_installed` was already true, with no way to
    /// tell which harnesses actually have the skill without checking the
    /// filesystem by hand.
    pub agents_installed: Vec<String>,
    /// Set when the user removed the skill from Settings and cleared by the
    /// next install. The launch-time install checks it so an explicit
    /// removal is not silently undone by the next app start.
    pub skill_removed_by_user: bool,
    /// `skill_package_digest()` of the package the last successful install
    /// copied. A recorded install counts as current only while the bundled
    /// package still has this digest, so an upgrade that changes the skill
    /// or its plugins reaches an existing install.
    pub skill_package_digest: Option<String>,
}

/// What a non-forced install does with the state on record.
#[derive(Debug, PartialEq)]
enum InstallGuard {
    /// A launch-time install while the user's removal is on record.
    SkipRemoved,
    /// The recorded install came from the package bundled now.
    UpToDate,
    Install,
}

/// Decide a non-forced install from the state on record and the digest of
/// the bundled package. A digest that could not be computed (`None`) keeps a
/// recorded install, so an unreadable package does not reinstall on every
/// launch.
fn install_guard(state: &SetupState, launch: bool, package_digest: Option<&str>) -> InstallGuard {
    if launch && state.suppresses_launch_install() {
        return InstallGuard::SkipRemoved;
    }
    let same_package =
        package_digest.is_none_or(|digest| state.skill_package_digest.as_deref() == Some(digest));
    if state.skill_installed && same_package {
        InstallGuard::UpToDate
    } else {
        InstallGuard::Install
    }
}

/// The package entries the installer copies or runs, relative to the package
/// root: the skill text, its references, the harness plugins and the
/// installer itself.
const SKILL_PACKAGE_ENTRIES: [&str; 4] = ["SKILL.md", "references", "plugins", "dist"];

/// A SHA-256 over every file under [`SKILL_PACKAGE_ENTRIES`] in `package_root`,
/// each hashed with its `/`-separated relative path, in path order. Missing
/// entries other than `SKILL.md` are skipped. A root without `SKILL.md` is
/// not a package and is an error, not the digest of no files, which would
/// match on every version. Two packages with the same files give the same
/// digest on every platform.
fn skill_package_digest(package_root: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};

    if !package_root.join("SKILL.md").is_file() {
        return Err(std::io::Error::new(
            ErrorKind::NotFound,
            format!("{} holds no SKILL.md", package_root.display()),
        ));
    }

    let mut files = Vec::new();
    for entry in SKILL_PACKAGE_ENTRIES {
        collect_package_files(package_root, &package_root.join(entry), &mut files)?;
    }
    files.sort();

    let mut hasher = Sha256::new();
    for (relative, path) in files {
        let contents = std::fs::read(&path)?;
        hasher.update(relative.as_bytes());
        hasher.update([0]);
        hasher.update((contents.len() as u64).to_le_bytes());
        hasher.update(&contents);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Add every file at or under `path` to `files` as (relative path, path).
fn collect_package_files(
    root: &Path,
    path: &Path,
    files: &mut Vec<(String, PathBuf)>,
) -> std::io::Result<()> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            collect_package_files(root, &entry?.path(), files)?;
        }
    } else {
        let relative = path
            .strip_prefix(root)
            .unwrap_or(path)
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        files.push((relative, path.to_path_buf()));
    }
    Ok(())
}

impl SetupState {
    /// State persisted after a successful user-initiated removal.
    fn removed_by_user() -> Self {
        Self {
            skill_removed_by_user: true,
            ..Self::default()
        }
    }

    /// Whether the launch-time install must stay out of the way.
    fn suppresses_launch_install(&self) -> bool {
        self.skill_removed_by_user
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSetupResult {
    pub success: bool,
    /// Agents the skill was installed into (e.g. ["claude-code"]).
    pub agents_installed: Vec<String>,
    /// Agents whose directory was detected but had nothing to install
    /// (an incomplete package), each paired with the installer's own
    /// explanation. Distinct from an agent simply not being present at
    /// all -- that's the normal, unremarkable case for a harness the user
    /// doesn't use and isn't listed here.
    pub agents_skipped: Vec<SkippedAgent>,
    /// true if `nodespace` CLI was found on PATH.
    pub cli_on_path: bool,
    /// Human-readable warning shown in the UI when cli_on_path is false.
    pub cli_warning: Option<String>,
    pub error: Option<String>,
    /// true when `error` is set AND this is the first launch to see this
    /// particular failure (vs. a persisted repeat of an already-known one).
    /// Always false when `success` is true. See module docs.
    pub failure_is_new: bool,
}

/// One entry of [`SkillSetupResult::agents_skipped`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkippedAgent {
    pub agent: String,
    pub reason: String,
}

/// The three-state outcome [`parse_installer_output`] extracts from a
/// finished installer invocation: which agents actually got files, which
/// were detected but had nothing to install, and — implicitly, by omission
/// from both — which weren't present at all (not tracked here; "not
/// present" needs no representation beyond simply not appearing).
///
/// `marked` is named for the ✓ marker itself rather than for any one
/// subcommand's meaning, because every subcommand sharing this parser means
/// something different by that mark: `install` means got files, `status`
/// means has SKILL.md on disk, `detect` means is present at all. Naming it
/// `installed` made two of those three readings a lie at the call site.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct InstallOutcome {
    pub(crate) marked: Vec<String>,
    pub(crate) skipped: Vec<SkippedAgent>,
}

fn setup_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context("Cannot resolve home directory")?;
    Ok(home.join(SETUP_FILE))
}

pub async fn read_setup_state() -> Result<SetupState> {
    read_setup_state_at(&setup_path()?).await
}

async fn read_setup_state_at(path: &Path) -> Result<SetupState> {
    if !path.exists() {
        return Ok(SetupState::default());
    }
    let raw = tokio::fs::read_to_string(path)
        .await
        .context("Failed to read ~/.nodespace/setup.json")?;
    serde_json::from_str(&raw).context("Failed to parse ~/.nodespace/setup.json")
}

/// Record that the user removed the skill, so launch-time installs skip it.
pub async fn record_skill_removed() -> Result<()> {
    record_skill_removed_at(&setup_path()?).await
}

async fn record_skill_removed_at(path: &Path) -> Result<()> {
    write_setup_state_at(path, &SetupState::removed_by_user()).await
}

async fn write_setup_state(state: &SetupState) -> Result<()> {
    write_setup_state_at(&setup_path()?, state).await
}

async fn write_setup_state_at(path: &Path, state: &SetupState) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .context("Failed to create ~/.nodespace dir")?;
    }
    let json = serde_json::to_string_pretty(state).context("Failed to serialize setup state")?;
    tokio::fs::write(path, json)
        .await
        .context("Failed to write ~/.nodespace/setup.json")
}

/// Check whether `nodespace --version` resolves on an augmented $PATH.
/// Runs synchronously (spawning up to two subprocesses: `path_helper` on
/// macOS, then `nodespace` itself) — safe to call from a blocking context,
/// not from an async task directly.
///
/// Deliberately does NOT rely on the raw PATH this process inherited. On
/// macOS, an app launched via LaunchServices (Finder/Dock/Spotlight -- how
/// virtually every non-developer user launches it) gets a minimal system
/// PATH that excludes Homebrew (`/opt/homebrew/bin`) and other
/// shell-configured locations, since those are only added by shell startup
/// files a GUI-launched process never sources. Without augmentation, this
/// check reports "not found" even when the CLI is genuinely correctly
/// installed and would resolve fine from a terminal.
#[cfg(not(windows))]
pub fn check_cli_on_path() -> bool {
    crate::daemon_setup::hide_console_window(&mut Command::new("nodespace"))
        .args(["--version"])
        .env("PATH", augmented_cli_path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Whether `nodespace` runs from a newly opened terminal, read from the user
/// and machine `Path` in the registry. Running the CLI cannot tell: Windows
/// finds the copy beside the app's own executable first (see
/// [`crate::windows_path`]).
#[cfg(windows)]
pub fn check_cli_on_path() -> bool {
    crate::windows_path::cli_on_new_terminal_path()
}

/// [`check_cli_on_path`] on the blocking thread pool, for callers on an async
/// task: its subprocess spawns (macOS, Linux) or registry reads (Windows) must
/// not hold a runtime worker thread.
pub async fn check_cli_on_path_async() -> bool {
    run_blocking_bool(check_cli_on_path).await
}

/// Run a blocking probe off the async worker threads; a panicked probe is
/// reported as `false`.
async fn run_blocking_bool(probe: impl FnOnce() -> bool + Send + 'static) -> bool {
    tokio::task::spawn_blocking(probe).await.unwrap_or(false)
}

/// Builds the augmented PATH used by [`check_cli_on_path`]. Mirrors
/// `packages/agent/src/pty/detection.rs`'s `augmented_path()`, which solves
/// the identical problem for AI-agent-CLI detection (`claude`, `codex`,
/// etc.) -- `nodespace-app` has no dependency on `nodespace-agent`, so this
/// is a deliberate mirror rather than a shared function; keep the two in
/// sync if either changes.
fn augmented_cli_path() -> OsString {
    let shell_path = path_helper_output();
    let home = dirs::home_dir();
    let existing = std::env::var_os("PATH").unwrap_or_default();
    build_augmented_path(&existing, home.as_deref(), shell_path.as_deref())
}

/// Pure PATH-building logic, factored out of [`augmented_cli_path`] so it
/// can be unit tested without mutating the real process-wide `PATH` env var
/// (tests run many-per-process; mutating global env state is a known
/// footgun in this codebase).
fn build_augmented_path(
    existing_path: &OsStr,
    home_dir: Option<&Path>,
    shell_path: Option<&OsStr>,
) -> OsString {
    let mut extra: Vec<PathBuf> = Vec::new();

    if let Some(shell_path) = shell_path {
        extra.extend(std::env::split_paths(shell_path));
    }

    if let Some(home) = home_dir {
        extra.push(home.join(".npm-global").join("bin"));
        extra.push(home.join(".local").join("bin"));
        extra.push(home.join(".cargo").join("bin"));
        extra.push(home.join("go").join("bin"));
    }
    extra.push(PathBuf::from("/opt/homebrew/bin"));
    extra.push(PathBuf::from("/usr/local/bin"));

    extra.extend(std::env::split_paths(existing_path));

    std::env::join_paths(extra).unwrap_or_else(|_| existing_path.to_os_string())
}

/// Run `/usr/libexec/path_helper -s` and extract the PATH value from its
/// output. Output looks like: `PATH="/usr/local/bin:/usr/bin:/bin"; export PATH;`
#[cfg(target_os = "macos")]
fn path_helper_output() -> Option<OsString> {
    let output = std::process::Command::new("/usr/libexec/path_helper")
        .arg("-s")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    let path_line = stdout
        .lines()
        .find(|l| l.trim_start().starts_with("PATH="))?;
    let after_prefix = path_line.trim_start().strip_prefix("PATH=\"")?;
    let value = after_prefix
        .strip_suffix("\"; export PATH;")
        .or_else(|| after_prefix.strip_suffix('"'))?;
    Some(OsString::from(value))
}

#[cfg(not(target_os = "macos"))]
fn path_helper_output() -> Option<OsString> {
    None
}

/// Serializes the whole read-state → run-installer → write-state critical
/// section below across all three call sites (startup, the onboarding
/// `configure_skill` command, and the manual-retry `install_skill` command).
/// Without this, two concurrent calls (e.g. a user clicking "Reinstall" in
/// Settings while the startup call is still running) could interleave their
/// reads/writes of `~/.nodespace/setup.json` and silently drop one side's
/// result (a stale `skill_install_failed`/`skill_installed` value).
static INSTALL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Revalidate a persisted `agents_installed` list against the filesystem, by
/// running `install.ts`'s `status` subcommand for exactly those agents and
/// keeping only the ones it reports as still present.
///
/// `agents_installed` is only ever written by a successful install and never
/// otherwise checked on read — so it goes stale the moment a user deletes a
/// harness's skill directory (or the harness itself) by hand outside
/// NodeSpace, and every later read (the Settings page, a re-shown wizard)
/// would otherwise keep claiming e.g. "Installed into: Antigravity CLI" long
/// after that stopped being true.
///
/// Best-effort: on any resolution/execution failure this returns the
/// original list unchanged rather than erroring the caller — a transient
/// installer-resolution problem must not make an otherwise-successful status
/// read fail, and falling back to the last-known list is a strictly better
/// answer than blocking or silently emptying it.
pub async fn revalidate_agents_installed(
    agents_installed: Vec<String>,
    app: &AppHandle,
) -> Vec<String> {
    if agents_installed.is_empty() {
        return agents_installed;
    }
    revalidate_agents_installed_inner(agents_installed, app).await
}

/// Same as [`revalidate_agents_installed`], but also takes [`INSTALL_LOCK`]
/// first. For the standalone status-read call site
/// (`get_skill_setup_status`), which -- unlike [`install_skill`] and
/// [`uninstall_skill`] -- has no reason to already hold the lock itself.
/// Without this, a status read landing concurrently with an in-flight
/// [`uninstall_skill`] (deleting files, then resetting `setup.json`) could
/// observe a transient intermediate filesystem state, e.g. a harness's
/// directory mid-removal.
///
/// [`install_skill`] does NOT call this variant: it already holds
/// `INSTALL_LOCK` for its own critical section before revalidating, and
/// `tokio::sync::Mutex` is not reentrant -- taking the lock again on the same
/// task would deadlock.
pub async fn revalidate_agents_installed_locked(
    agents_installed: Vec<String>,
    app: &AppHandle,
) -> Vec<String> {
    if agents_installed.is_empty() {
        return agents_installed;
    }
    let _guard = INSTALL_LOCK.lock().await;
    revalidate_agents_installed_inner(agents_installed, app).await
}

async fn revalidate_agents_installed_inner(
    agents_installed: Vec<String>,
    app: &AppHandle,
) -> Vec<String> {
    let installer = match resolve_installer(app) {
        Ok(installer) => installer,
        Err(e) => {
            tracing::debug!("Skipping agents_installed revalidation: {e}");
            return agents_installed;
        }
    };

    let result =
        tokio::task::spawn_blocking(move || run_skill_installer_subcommand(&installer, "status"))
            .await;

    match result {
        Ok(Ok(outcome)) => {
            let present: std::collections::HashSet<String> = outcome.marked.into_iter().collect();
            agents_installed
                .into_iter()
                .filter(|agent| present.contains(agent))
                .collect()
        }
        Ok(Err(e)) => {
            tracing::debug!("agents_installed status check failed, keeping last-known list: {e}");
            agents_installed
        }
        Err(join_err) => {
            tracing::debug!("agents_installed status check panicked: {join_err}");
            agents_installed
        }
    }
}

/// Which agents are present on this machine and would be targeted by an
/// install, by delegating to `install.ts`'s own `detect` command — the same
/// `AGENTS`-driven detection `install` itself uses, so the question the
/// onboarding wizard asks ("Add NodeSpace to <these>?") can never name a
/// different set than the install that follows actually touches.
///
/// Distinct from [`revalidate_agents_installed`], which answers where the
/// skill already *is*; this is the pre-install question, and on a first run
/// the two lists are entirely different (everything detected, nothing
/// installed).
///
/// `None` when detection could not run at all (the installer wouldn't
/// resolve, no runtime on `$PATH`, a non-zero exit, a panic) — deliberately
/// distinct from `Some(vec![])`, which means detection ran and genuinely
/// found nothing. Collapsing the two would let a packaged app with no usable
/// runtime silently tell the user they have no coding agents installed, and
/// would silently drop the wizard's skill step with no indication why.
///
/// Logged at `warn!` rather than `debug!` for the same reason: a failure here
/// removes a user-facing step, so it should be visible in a normal log.
pub async fn detect_agents(app: &AppHandle) -> Option<Vec<String>> {
    let installer = match resolve_installer(app) {
        Ok(installer) => installer,
        Err(e) => {
            tracing::warn!("Agent detection unavailable — could not resolve installer: {e}");
            return None;
        }
    };

    let result =
        tokio::task::spawn_blocking(move || run_skill_installer_subcommand(&installer, "detect"))
            .await;

    match result {
        // `detect` marks a present agent with ✓, which the shared parser
        // collects into `marked`.
        Ok(Ok(outcome)) => Some(outcome.marked),
        Ok(Err(e)) => {
            tracing::warn!("Agent detection failed: {e}");
            None
        }
        Err(join_err) => {
            tracing::warn!("Agent detection panicked: {join_err}");
            None
        }
    }
}

/// Remove the NodeSpace skill from every detected harness (not just Claude
/// Code) by delegating to `install.ts`'s own `uninstall` command — the same
/// `AGENTS`-driven logic `install`/`status` already use, so this can never
/// drift out of sync with which harnesses the installer actually supports.
/// Records the removal in `~/.nodespace/setup.json` on success so the next
/// read reflects nothing being installed and launch-time installs skip it
/// until the user installs again.
pub async fn uninstall_skill(app: &AppHandle) -> Result<(), String> {
    let _guard = INSTALL_LOCK.lock().await;

    let installer = resolve_installer(app)?;
    let result = tokio::task::spawn_blocking(move || {
        run_skill_installer_subcommand(&installer, "uninstall")
    })
    .await;

    match result {
        Ok(Ok(_outcome)) => {
            record_skill_removed()
                .await
                .map_err(|e: anyhow::Error| e.to_string())?;
            Ok(())
        }
        Ok(Err(e)) => Err(e),
        Err(join_err) => Err(format!("Uninstaller task panicked: {join_err}")),
    }
}

/// Launch-time install: [`install_skill`] without force, except that it does
/// nothing while the user's removal from Settings is still on record. The
/// check runs while holding the install lock, so a removal that lands
/// between the check and the install cannot be missed.
pub async fn install_skill_on_launch(app: &AppHandle) -> SkillSetupResult {
    install_skill_inner(false, true, app).await
}

/// The result of a launch-time install that was skipped on purpose.
fn launch_install_skipped() -> SkillSetupResult {
    SkillSetupResult {
        success: true,
        agents_installed: vec![],
        agents_skipped: vec![],
        cli_on_path: true,
        cli_warning: None,
        error: None,
        failure_is_new: false,
    }
}

/// The digest of the package `installer` installs from, or `None` when it
/// cannot be read.
async fn installer_package_digest(installer: &Installer) -> Option<String> {
    let Some(root) = installer.package_root() else {
        tracing::debug!("The skill installer has no package directory to digest");
        return None;
    };
    let result = tokio::task::spawn_blocking(move || skill_package_digest(&root)).await;
    match result {
        Ok(Ok(digest)) => Some(digest),
        Ok(Err(e)) => {
            tracing::debug!("Could not digest the skill package: {e}");
            None
        }
        Err(join_err) => {
            tracing::debug!("Skill package digest panicked: {join_err}");
            None
        }
    }
}

/// Run the skill installer. If `force` is false, this is a no-op when
/// `~/.nodespace/setup.json` records an install of the package bundled now.
pub async fn install_skill(force: bool, app: &AppHandle) -> SkillSetupResult {
    install_skill_inner(force, false, app).await
}

async fn install_skill_inner(force: bool, launch: bool, app: &AppHandle) -> SkillSetupResult {
    let _guard = INSTALL_LOCK.lock().await;

    let recorded = match read_setup_state().await {
        Ok(state) => state,
        Err(e) => {
            tracing::warn!("Could not read setup state: {:#}", e);
            SetupState::default()
        }
    };
    let installer = resolve_installer(app);
    let package_digest = match &installer {
        Ok(installer) => installer_package_digest(installer).await,
        Err(_) => None,
    };

    if !force {
        match install_guard(&recorded, launch, package_digest.as_deref()) {
            InstallGuard::SkipRemoved => {
                tracing::debug!("Skill was removed by the user; skipping launch-time install");
                return launch_install_skipped();
            }
            InstallGuard::UpToDate => {
                return installed_result(recorded.agents_installed, app).await;
            }
            InstallGuard::Install if recorded.skill_installed => {
                tracing::info!("Skill package changed; installing it again");
            }
            InstallGuard::Install => {}
        }
    }

    let cli_on_path = check_cli_on_path_async().await;

    let installer = match installer {
        Ok(installer) => installer,
        Err(e) => {
            return finish_failed(&recorded, cli_on_path, e).await;
        }
    };

    // Run the installer in a blocking thread so we don't hold the async
    // runtime during the child process execution.
    let result = tokio::task::spawn_blocking(move || run_skill_installer(&installer)).await;

    match result {
        Err(join_err) => {
            finish_failed(
                &recorded,
                cli_on_path,
                format!("Installer task panicked: {join_err}"),
            )
            .await
        }
        Ok(Err(exec_err)) => finish_failed(&recorded, cli_on_path, exec_err).await,
        Ok(Ok(outcome)) => {
            // Persist which agents actually got files and the package they
            // got, so the next launch's idempotency check and the Settings
            // page see the real list.
            let state = installed_state(outcome.marked.clone(), package_digest);
            if let Err(e) = write_setup_state(&state).await {
                tracing::warn!("Failed to persist setup state: {:#}", e);
            }
            SkillSetupResult {
                success: true,
                agents_installed: outcome.marked,
                agents_skipped: outcome.skipped,
                cli_on_path,
                cli_warning: cli_warning(cli_on_path),
                error: None,
                failure_is_new: false,
            }
        }
    }
}

/// The state recorded after an install of the package with `package_digest`
/// put the skill into `agents_installed`. It clears any earlier failure and
/// removal.
fn installed_state(agents_installed: Vec<String>, package_digest: Option<String>) -> SetupState {
    SetupState {
        skill_installed: true,
        skill_install_failed: false,
        agents_installed,
        skill_removed_by_user: false,
        skill_package_digest: package_digest,
    }
}

/// The state recorded after a failed install, given the state on record
/// before it. A failed install leaves an earlier install's files in place,
/// so that install stays on record without its digest, which makes the next
/// launch try again. The removal flag is cleared: only an explicit install
/// reaches a failure, since the launch install is skipped while a removal is
/// on record.
fn failed_state(previous: &SetupState) -> SetupState {
    SetupState {
        skill_installed: previous.skill_installed,
        skill_install_failed: true,
        agents_installed: if previous.skill_installed {
            previous.agents_installed.clone()
        } else {
            vec![]
        },
        skill_removed_by_user: false,
        skill_package_digest: None,
    }
}

/// The result for an install already on record, with its agent list checked
/// against the filesystem.
async fn installed_result(agents_installed: Vec<String>, app: &AppHandle) -> SkillSetupResult {
    let cli_on_path = check_cli_on_path_async().await;
    let agents_installed = revalidate_agents_installed(agents_installed, app).await;
    SkillSetupResult {
        success: true,
        agents_installed,
        agents_skipped: vec![],
        cli_on_path,
        cli_warning: cli_warning(cli_on_path),
        error: None,
        failure_is_new: false,
    }
}

/// Persist the failed state and produce the result, logging at `WARN` only
/// when this failure is new (see module docs) — `failure_is_new` on the
/// returned result tells the caller whether to also push a one-time
/// frontend event; only the startup call site does.
async fn finish_failed(
    previous: &SetupState,
    cli_on_path: bool,
    error: String,
) -> SkillSetupResult {
    let previously_failed = previous.skill_install_failed;
    if let Err(e) = write_setup_state(&failed_state(previous)).await {
        tracing::warn!("Failed to persist setup state: {:#}", e);
    }

    if previously_failed {
        // Already known — keep retrying quietly, no repeat WARN/event.
        tracing::debug!("Skill install failed again: {}", error);
    } else {
        tracing::warn!("Skill install failed: {}", error);
    }

    SkillSetupResult {
        success: false,
        agents_installed: vec![],
        agents_skipped: vec![],
        cli_on_path,
        cli_warning: cli_warning(cli_on_path),
        error: Some(error),
        failure_is_new: !previously_failed,
    }
}

/// How to invoke the skill installer — resolved once per [`install_skill`]
/// call by [`resolve_installer`], then dispatched on in
/// [`run_skill_installer`].
enum Installer {
    /// The compiled standalone binary (see module docs) — no external
    /// runtime needed. `resource_root` is where SKILL.md/plugins/references
    /// actually live, passed as `--resource-root` (the binary has no
    /// source-relative sibling directory to infer it from the way
    /// `dist/install.js` does).
    Compiled {
        binary: PathBuf,
        resource_root: PathBuf,
    },
    /// The plain JS build, needing `bun` or `node` to execute — see
    /// [`INSTALLER_RUNTIMES`].
    Script { path: PathBuf },
}

impl Installer {
    /// The directory holding the package the installer copies from: the
    /// resource root for the compiled binary, the directory above `dist/`
    /// for the script. `None` for a script path with no such directory.
    fn package_root(&self) -> Option<PathBuf> {
        match self {
            Installer::Compiled { resource_root, .. } => Some(resource_root.clone()),
            Installer::Script { path } => path
                .parent()
                .and_then(Path::parent)
                .filter(|root| !root.as_os_str().is_empty())
                .map(Path::to_path_buf),
        }
    }
}

/// Resolve which [`Installer`] to use: the compiled standalone binary if
/// it's available for this platform/build, the plain JS script otherwise.
fn resolve_installer<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<Installer, String> {
    // A debug build installs from the live source checkout. A compiled
    // installer or skill bundle found beside the executable or under the
    // resources is output of an earlier `build:skill`/`tauri:build` that
    // nothing refreshes during development (`dev:tauri` builds only
    // `dist/install.js`), so selecting it would install stale skill content.
    if cfg!(debug_assertions) {
        if let Some(path) = source_checkout_installer_path() {
            return Ok(Installer::Script { path });
        }
    }
    if let Some((binary, resource_root)) = resolve_compiled_installer_path(app) {
        // Checked (and self-healed) here, right before the compiled binary is
        // actually selected -- not inside `resolve_compiled_installer_path`
        // itself. That function's only job is "is the compiled path even
        // applicable" (binary AND resource root both present); folding a
        // fallible executable-bit check into the middle of it previously
        // meant a binary-present-but-unfixable-permissions build with an
        // ALSO-missing resource root would hard-error here instead of
        // correctly falling through to `Installer::Script` (the same
        // "compiled path isn't usable on this build, try the fallback"
        // outcome a missing resource root alone already produces). Placing
        // the check here, after both pieces are confirmed present, restores
        // that fallback behavior and keeps `resolve_compiled_installer_path`
        // a simple, infallible existence check.
        ensure_installer_executable(&binary)?;
        return Ok(Installer::Compiled {
            binary,
            resource_root,
        });
    }
    resolve_installer_path(app).map(|path| Installer::Script { path })
}

/// Locate the compiled standalone installer binary bundled beside the app's
/// own executable — Tauri's `externalBin` convention, the same mechanism
/// `daemon_setup` already uses for `nodespaced`/`nodespace` (see
/// `daemon_setup::sidecar_path_from_exe`'s doc comment for why sidecars land
/// beside the running executable rather than under a Resources tree) — plus
/// the resource root it needs (`SKILL.md`/`plugins`/`references`, staged the
/// same place `dist/install.js` already was). Returns `None` when either
/// piece is missing, e.g. a platform this hasn't been wired up for yet, or a
/// dev/source checkout that hasn't run the compile step — the caller falls
/// through to [`Installer::Script`] in that case. A purely existence-based
/// check: whether the binary that IS found is actually executable is
/// [`resolve_installer`]'s concern, not this function's (see its call site).
fn resolve_compiled_installer_path<R: tauri::Runtime>(
    app: &AppHandle<R>,
) -> Option<(PathBuf, PathBuf)> {
    use tauri::path::BaseDirectory;

    let exe = std::env::current_exe().ok()?;
    let binary_name = crate::daemon_setup::bundled_sidecar_name("nodespace-skill-installer");
    let binary = crate::daemon_setup::sidecar_path_from_exe(&exe, &binary_name)?;
    if !binary.exists() {
        return None;
    }

    let resource_root = app
        .path()
        .resolve("resources/skill", BaseDirectory::Resource)
        .ok()?;
    if !resource_root.exists() {
        return None;
    }

    Some((binary, resource_root))
}

/// Ensure the bundled `nodespace-skill-installer` sidecar carries the
/// executable bit before [`resolve_installer`] hands it to
/// [`compiled_installer_command`], self-healing a lost `+x` the same way
/// `daemon_setup::extract_sidecar_if_changed` self-heals `nodespaced`/
/// `nodespace` — both guard the identical failure mode (a build-time chmod
/// or artifact round-trip regression stripping the executable bit off a
/// bundled binary), by re-asserting the mode bits at runtime.
///
/// The self-heal itself is simpler than `daemon_setup`'s: this binary is
/// invoked directly from inside the app bundle rather than copied out to
/// `~/.nodespace/bin/` as an independently-registered `launchd`/`systemd`
/// service (see [`resolve_compiled_installer_path`]'s doc comment), so there
/// is no separate installed copy to re-extract from the bundled source, no
/// re-signing step, and no quarantine flag to clear — it never leaves the
/// already-notarized bundle Gatekeeper trusted once, at launch (see
/// `daemon_setup::has_quarantine_attribute`'s doc comment for why that
/// distinction matters for the daemon sidecars). The repair itself is just:
/// `chmod` it in place, via the exact same
/// [`crate::daemon_setup::set_executable`] helper `extract_sidecar_if_changed`
/// itself uses.
///
/// That repair is NOT guaranteed to succeed, and its likeliest failure mode
/// is worth stating plainly: a `.pkg`-installed build's `.app` bundle
/// contents (including this binary) are owned by `root:wheel` --
/// `scripts/build-pkg.sh`'s `pkgbuild` invocation passes no `--ownership`
/// flag, so `pkgbuild`'s documented default (`recommended`) applies, which
/// sets payload files under `/Applications` to root ownership -- while
/// `nodespace-app` itself always runs as the logged-in, non-root user. A
/// non-owning, non-root process cannot `chmod` a file it doesn't own, so on
/// a `.pkg` install this self-heal's `chmod` will itself fail with `EPERM`
/// whenever it's actually needed, and this function correctly falls into its
/// "fail with a clear, actionable error" branch below -- not a bug, and
/// exactly the second acceptable outcome the issue this function implements
/// asked for, alongside self-healing. The REAL fix for a `.pkg` install
/// losing this bit is the two defenses that run with sufficient privilege to
/// actually restore it: `build-pkg.sh`'s own build-time `chmod` on the
/// payload, and `scripts/pkg-resources/postinstall`'s install-time `chmod`
/// (which runs as root). This runtime self-heal's `chmod` actually succeeding
/// is realistically limited to installs where the running process owns the
/// file -- a dev/source checkout, or the Homebrew Cask/`.dmg` distribution
/// channel (`release.yml`'s `sync-homebrew-cask` job depends only on the
/// `.dmg`-producing job, never `build-pkg.sh`/`postinstall`, so files placed
/// there by a user's own drag-to-`/Applications` are user-owned, not root-
/// owned) -- for THAT channel this runtime self-heal is not a 4th redundant
/// layer on top of the `.pkg` channel's three; it's the only one.
///
/// Returns a clear, actionable error when the binary is missing `+x` and
/// that repair itself fails -- e.g. the bundle is on a read-only volume, or
/// (per the above) its files are owned by a different user than the one
/// running the app. This is surfaced to the user as an `install_skill`
/// failure (see module docs on failure surfacing), not silently swallowed
/// the way the previous `.exists()`-only check would have let a
/// non-executable binary reach `compiled_installer_command().output()` and
/// fail with a bare OS "Permission denied" tied to no visible cause.
#[cfg(unix)]
fn ensure_installer_executable(path: &Path) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        format!(
            "Bundled skill installer path is not representable as a C string: {}",
            path.display()
        )
    })?;

    // access(2) with X_OK asks the kernel directly whether THIS process's
    // real uid/gid can execute the file -- covering owner/group/other bits
    // and actual process identity together, unlike checking the raw mode
    // bits (`metadata().permissions().mode() & 0o111 != 0`, an earlier
    // version of this function): that's true the moment ANY category can
    // execute the file, not specifically the category this process falls
    // into. Irrelevant for a dev checkout where the process owns the file,
    // but not for a `.pkg` install, where the app always runs as a non-root
    // user and the bundle's contents are root-owned (see this function's own
    // doc comment) -- there, only the other-execute bit matters, and a mode
    // with just the owner bit set would have passed the old check while
    // still being unexecutable by the real caller.
    //
    // SAFETY: `c_path` is a valid, NUL-terminated C string for the duration
    // of this call (it isn't dropped until this function returns), and
    // `access` only reads through the pointer it's given.
    if unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } == 0 {
        return Ok(());
    }

    // A path that doesn't exist at all is a distinct failure from "exists
    // but isn't executable" -- reusing `access`'s own errno (rather than an
    // extra `std::fs::metadata` stat call, which the mode-bit version of
    // this function used to make) distinguishes them without a second
    // syscall. In practice this function's only real caller
    // (`resolve_installer`) never reaches it for a path that doesn't exist
    // -- it's only called once `resolve_compiled_installer_path` has already
    // confirmed `binary.exists()` -- so this is purely a "fail clearly, not
    // misleadingly" concern for the unit tests exercising this function in
    // isolation, not a path production code can hit.
    let access_err = std::io::Error::last_os_error();
    if access_err.kind() == std::io::ErrorKind::NotFound {
        return Err(format!(
            "Cannot find the bundled skill installer at {}: {access_err}",
            path.display()
        ));
    }

    tracing::warn!(
        "Bundled skill installer at {} is not executable by this process — repairing",
        path.display()
    );
    crate::daemon_setup::set_executable(path).map_err(|e| repair_failed_message(path, &e))
}

/// The actionable error text for a self-heal that couldn't repair the
/// executable bit — split out from [`ensure_installer_executable`] so the
/// message itself is testable without needing to force a real OS-level
/// permission failure (chmod-ing a file you own generally succeeds
/// regardless of directory permissions, so a real filesystem fixture can't
/// reliably exercise this branch without root).
#[cfg(unix)]
fn repair_failed_message(path: &Path, cause: &anyhow::Error) -> String {
    format!(
        "The bundled skill installer at {} is not executable and could not be repaired \
         ({cause:#}). Try reinstalling NodeSpace.",
        path.display()
    )
}

#[cfg(not(unix))]
fn ensure_installer_executable(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// The source checkout's built installer script, `packages/skill/dist/install.js`
/// (produced by the skill package's `tsc` build), whether or not it exists.
fn source_checkout_installer_candidate() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("skill")
        .join("dist")
        .join("install.js")
}

/// [`source_checkout_installer_candidate`], when it has been built.
fn source_checkout_installer_path() -> Option<PathBuf> {
    let path = source_checkout_installer_candidate();
    path.exists().then_some(path)
}

/// Resolve the path to the built skill installer (`dist/install.js`) — the
/// [`Installer::Script`] fallback.
///
/// The installer ships bundled inside the app (declared as a Tauri
/// `resources` entry — see `tauri.conf.json` and `scripts/build-skill.ts`)
/// rather than being published to npm and resolved at runtime via `npx`:
/// this is a local-first desktop app and startup should not depend on
/// registry availability. Falls back to the source-checkout path when
/// running outside the Tauri resource pipeline (e.g. `cargo test`/`cargo run`
/// against a monorepo checkout where `build:skill` has been run directly).
fn resolve_installer_path<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<PathBuf, String> {
    use tauri::path::BaseDirectory;

    if let Ok(path) = app
        .path()
        .resolve("resources/skill/dist/install.js", BaseDirectory::Resource)
    {
        if path.exists() {
            return Ok(path);
        }
    }

    if let Some(fallback) = source_checkout_installer_path() {
        return Ok(fallback);
    }

    // Keep the build-machine path out of the string that ends up in the UI
    // (SkillSetupResult.error / the skill:install-failed toast) — it's only
    // useful for whoever built the package, not whoever is running it.
    tracing::debug!(
        "Skill installer not found — checked bundled resource and {}",
        source_checkout_installer_candidate().display()
    );
    Err("Skill installer is missing from this build (packaging issue).".to_string())
}

/// Runtimes capable of executing the installer's output, tried in this
/// order. `packages/skill`'s installer (`src/install.ts` and everything it
/// imports) has zero Bun-specific API usage — it's plain `node:fs`/`node:path`
/// TypeScript compiled to a standard ESM module via `tsc` — so it runs
/// identically under either. `bun` is tried first (this repo's own dev-time
/// convention, always present in CI/dev environments), `node` second: `bun`
/// is a requirement for *building* NodeSpace, never for *running* the shipped
/// app, so a packaged app's end user has no reason to have it — `node` is far
/// more likely to already be on the machine of someone who'd actually use
/// these AI-agent integrations (Claude Code, Codex, Antigravity CLI, OpenCode are
/// themselves typically Node-ecosystem-adjacent). Only when neither is found
/// does the failure surface to the user.
const INSTALLER_RUNTIMES: [&str; 2] = ["bun", "node"];

/// Build the `<runtime> <installer_path> <subcommand>` invocation — the
/// single place that decides how the installer is launched, so both
/// production and tests exercise the exact same command construction. Never
/// `npx`/`npm` — this repo is Bun-only, and `@nodespaceai/skill` isn't
/// published anyway. `subcommand` is one of `install.ts`'s `install`,
/// `uninstall`, or `status`.
fn installer_command(installer_path: &Path, runtime: &str, subcommand: &str) -> Command {
    let mut cmd = Command::new(runtime);
    crate::daemon_setup::hide_console_window(&mut cmd);
    cmd.arg(installer_path).arg(subcommand);
    cmd
}

/// Build the `<binary> <subcommand> --resource-root <resource_root>`
/// invocation for the compiled standalone installer — the zero-runtime path.
/// Mirrors `installer_command`'s separation of command construction from
/// execution so both are independently testable.
fn compiled_installer_command(binary: &Path, resource_root: &Path, subcommand: &str) -> Command {
    let mut cmd = Command::new(binary);
    crate::daemon_setup::hide_console_window(&mut cmd);
    cmd.arg(subcommand)
        .arg("--resource-root")
        .arg(resource_root);
    cmd
}

/// Run the installer's `install` subcommand and collect installed agent
/// names from stdout. Returns an error string on non-zero exit. Dispatches
/// on [`Installer`]: the compiled binary needs no runtime fallthrough at
/// all, the script needs [`spawn_with_runtimes`]'s `bun`-then-`node`
/// logic.
fn run_skill_installer(installer: &Installer) -> Result<InstallOutcome, String> {
    run_skill_installer_subcommand(installer, "install")
}

/// Same as [`run_skill_installer`] but for an arbitrary `install.ts`
/// subcommand (`install`, `uninstall`, or `status`) — all three share the
/// exact same "✓ agent: ..." / plain-line stdout shape
/// [`parse_installer_output`] already parses, so one dispatch function
/// covers all three call sites ([`uninstall_skill`],
/// [`revalidate_agents_installed`], and this module's own `install_skill`).
fn run_skill_installer_subcommand(
    installer: &Installer,
    subcommand: &str,
) -> Result<InstallOutcome, String> {
    parse_installer_output(installer_output(installer, &[OsStr::new(subcommand)])?)
}

/// Run the installer with `args` (the subcommand first) and hand back the
/// finished process, whatever its exit status.
fn installer_output(
    installer: &Installer,
    args: &[&OsStr],
) -> Result<std::process::Output, String> {
    match installer {
        Installer::Compiled {
            binary,
            resource_root,
        } => {
            let (subcommand, rest) = split_subcommand(args)?;
            compiled_installer_command(binary, resource_root, subcommand)
                .args(rest)
                .env("PATH", augmented_cli_path())
                .output()
                .map_err(|e| format!("Failed to launch the compiled skill installer: {e}"))
        }
        Installer::Script { path } => spawn_with_runtimes(path, args, &INSTALLER_RUNTIMES),
    }
}

fn split_subcommand<'a>(args: &'a [&'a OsStr]) -> Result<(&'a str, &'a [&'a OsStr]), String> {
    args.split_first()
        .and_then(|(first, rest)| Some((first.to_str()?, rest)))
        .ok_or_else(|| "The installer needs a subcommand".to_string())
}

/// Resolve the installer and run it with `args` on the blocking thread pool,
/// for the modules that read its output themselves.
pub(crate) async fn run_installer<R: tauri::Runtime>(
    app: &AppHandle<R>,
    args: Vec<OsString>,
) -> Result<std::process::Output, String> {
    let installer = resolve_installer(app)?;
    tokio::task::spawn_blocking(move || {
        let args: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
        installer_output(&installer, &args)
    })
    .await
    .map_err(|e| format!("Installer task panicked: {e}"))?
}

/// The runtime-fallthrough logic, parameterized over the runtime list so
/// tests can exercise it with fake, explicit-path "runtimes" instead of the
/// real `bun`/`node` resolved via the process's actual `$PATH`. Falls
/// through to the next runtime only on `NotFound` (a runtime that exists but
/// fails to spawn for some other reason is a real error, not a cue to try
/// the next one).
///
/// Deliberately does NOT test this via a mutated process-global `$PATH`:
/// `cargo test` runs the whole suite in one process, so a test that changes a
/// process-global setting (`$PATH`, `umask`), even if restored afterward, can
/// race any other test in the process that reads it concurrently. Passing
/// absolute paths as the "runtime" strings sidesteps `$PATH` resolution
/// entirely, so the test stays deterministic under parallel execution.
fn spawn_with_runtimes(
    installer_path: &Path,
    args: &[&OsStr],
    runtimes: &[&str],
) -> Result<std::process::Output, String> {
    let (subcommand, rest) = split_subcommand(args)?;
    let mut output = None;
    for runtime in runtimes {
        // The installer detects an agent by its command on `PATH` as well as
        // by its folder, and an app launched from the dock has a minimal one.
        match installer_command(installer_path, runtime, subcommand)
            .args(rest)
            .env("PATH", augmented_cli_path())
            .output()
        {
            Ok(out) => {
                output = Some(out);
                break;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("Failed to launch {runtime}: {e}")),
        }
    }

    output.ok_or_else(|| {
        "Neither `bun` nor `node` was found on $PATH. One of them is required to install \
             NodeSpace's AI-agent integrations (Claude Code, Codex, Antigravity CLI, OpenCode). \
             Install Node from https://nodejs.org (or Bun from https://bun.sh) and relaunch \
             NodeSpace — or ignore this if you don't use one of those agents."
            .to_string()
    })
}

/// Parse a finished installer invocation's exit status and stdout into
/// installed-agent names, or an error string. Shared by both
/// [`Installer::Compiled`] and [`Installer::Script`] — the underlying
/// `packages/skill` `install()` call and its console output are identical
/// either way, only how the process got launched differs.
pub(crate) fn parse_installer_output(
    output: std::process::Output,
) -> Result<InstallOutcome, String> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    tracing::debug!("skill installer stdout: {}", stdout);
    if !stderr.is_empty() {
        tracing::debug!("skill installer stderr: {}", stderr);
    }

    if !output.status.success() {
        let detail = if stderr.is_empty() {
            stdout.to_string()
        } else {
            stderr.to_string()
        };
        return Err(format!(
            "Skill installer exited with status {}: {}",
            output.status,
            detail.trim()
        ));
    }

    // A "marker: agent[: rest]" line, split on the first `:` after the
    // marker -- shared by both the ✓ (installed) and ⚠ (skipped) cases
    // below, which differ only in which marker and whether there's a
    // reason after the agent name.
    fn agent_after_marker(line: &str, marker: char) -> Option<&str> {
        let rest = line.trim_start();
        let rest = rest.strip_prefix(marker)?.trim_start();
        let agent = rest.split(':').next()?.trim();
        if agent.is_empty() {
            None
        } else {
            Some(agent)
        }
    }

    // "✓ claude-code: installed 2 file(s)" -- filtered on the original line
    // first so file-path sub-lines ("  → /path/...") don't also match. What
    // the ✓ asserts depends on the subcommand that ran; see `InstallOutcome`.
    let marked = stdout
        .lines()
        .filter_map(|line| agent_after_marker(line, '✓'))
        .map(str::to_string)
        .collect();

    // "⚠ claude-code: detected but no files to install (package may be incomplete)"
    let skipped = stdout
        .lines()
        .filter_map(|line| {
            let agent = agent_after_marker(line, '⚠')?;
            let reason = line
                .trim_start()
                .strip_prefix('⚠')?
                .trim_start()
                .split_once(':')?
                .1
                .trim();
            Some(SkippedAgent {
                agent: agent.to_string(),
                reason: reason.to_string(),
            })
        })
        .collect();

    Ok(InstallOutcome { marked, skipped })
}

pub(crate) fn cli_warning(cli_on_path: bool) -> Option<String> {
    cli_warning_for(cli_on_path, cfg!(windows))
}

/// [`cli_warning`] for a given platform. Windows has no install script or
/// cask: the CLI is already in `~/.nodespace/bin` and only needs to be on the
/// user `Path`, which Settings can add.
fn cli_warning_for(cli_on_path: bool, windows: bool) -> Option<String> {
    if cli_on_path {
        return None;
    }
    let warning = if windows {
        "The `nodespace` CLI is not on your Path. \
         Add it in Settings > Integrations (CLI PATH), \
         or add %USERPROFILE%\\.nodespace\\bin to your user Path, \
         then open a new terminal."
    } else {
        "The `nodespace` CLI was not found on $PATH. \
         Install it with `curl -fsSL https://nodespace.ai/install.sh | sh`, \
         via the NodeSpace DMG, or `brew install --cask nodespaceai/nodespace/nodespace`, \
         then restart your terminal."
    };
    Some(warning.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`spawn_with_runtimes`] for one subcommand, its output parsed.
    fn run_installer_with_runtimes(
        installer_path: &Path,
        subcommand: &str,
        runtimes: &[&str],
    ) -> Result<InstallOutcome, String> {
        parse_installer_output(spawn_with_runtimes(
            installer_path,
            &[OsStr::new(subcommand)],
            runtimes,
        )?)
    }

    /// A `PATH` for a test that runs the real installer in an isolated home:
    /// one folder holding `bun` and nothing else, so the machine's own
    /// agents (found on `PATH` by their command) are not the test's.
    fn path_with_only_bun(root: &Path) -> std::ffi::OsString {
        let folder = root.join("only-bun");
        std::fs::create_dir_all(&folder).expect("create the command folder");

        let found = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join("bun"))
            .find(|candidate| candidate.is_file());

        #[cfg(unix)]
        {
            if let Some(bun) = found {
                let _ = std::os::unix::fs::symlink(bun, folder.join("bun"));
            }
        }
        #[cfg(not(unix))]
        {
            let _ = found;
        }

        folder.into_os_string()
    }

    #[test]
    fn removal_state_suppresses_launch_install() {
        assert!(SetupState::removed_by_user().suppresses_launch_install());
        assert!(!SetupState::default().suppresses_launch_install());
    }

    /// A package root holding the entries the installer copies, plus a
    /// directory outside them.
    fn fixture_package() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("plugins/claude-code/hooks")).unwrap();
        std::fs::create_dir_all(root.join("references")).unwrap();
        std::fs::create_dir_all(root.join("dist")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/dep")).unwrap();
        std::fs::write(root.join("SKILL.md"), "# NodeSpace").unwrap();
        std::fs::write(root.join("references/cli.md"), "reference").unwrap();
        std::fs::write(root.join("plugins/claude-code/hooks/hooks.json"), "{}").unwrap();
        std::fs::write(root.join("dist/install.js"), "install();").unwrap();
        std::fs::write(root.join("node_modules/dep/index.js"), "dep").unwrap();
        dir
    }

    /// Record a successful install of `digest` at `path` and read it back,
    /// the way the next launch sees it.
    async fn record_install(path: &Path, digest: Option<String>) -> SetupState {
        write_setup_state_at(
            path,
            &SetupState {
                skill_installed: true,
                agents_installed: vec!["claude-code".to_string()],
                skill_package_digest: digest,
                ..SetupState::default()
            },
        )
        .await
        .unwrap();
        read_setup_state_at(path).await.unwrap()
    }

    #[tokio::test]
    async fn an_upgrade_that_changes_the_package_installs_it_again() {
        let package = fixture_package();
        let setup = tempfile::tempdir().unwrap();
        let path = setup.path().join(".nodespace/setup.json");
        let installed = skill_package_digest(package.path()).unwrap();
        let state = record_install(&path, Some(installed.clone())).await;

        std::fs::write(
            package.path().join("plugins/claude-code/hooks/hooks.json"),
            r#"{"hooks":{}}"#,
        )
        .unwrap();
        let upgraded = skill_package_digest(package.path()).unwrap();
        assert_ne!(
            upgraded, installed,
            "a changed plugin must change the digest"
        );
        assert_eq!(
            install_guard(&state, true, Some(&upgraded)),
            InstallGuard::Install
        );

        // So does a changed installer, and an install recorded with no digest.
        std::fs::write(package.path().join("dist/install.js"), "install(2);").unwrap();
        assert_ne!(skill_package_digest(package.path()).unwrap(), upgraded);
        let undigested = record_install(&path, None).await;
        assert_eq!(
            install_guard(&undigested, true, Some(&upgraded)),
            InstallGuard::Install
        );
    }

    #[tokio::test]
    async fn a_launch_of_the_same_package_installs_nothing() {
        let package = fixture_package();
        let setup = tempfile::tempdir().unwrap();
        let path = setup.path().join(".nodespace/setup.json");
        let state =
            record_install(&path, Some(skill_package_digest(package.path()).unwrap())).await;

        // A file the installer does not copy leaves the package the same.
        std::fs::write(package.path().join("node_modules/dep/index.js"), "dep 2").unwrap();
        let relaunch = skill_package_digest(package.path()).unwrap();
        assert_eq!(
            state.skill_package_digest.as_deref(),
            Some(relaunch.as_str())
        );
        assert_eq!(
            install_guard(&state, true, Some(&relaunch)),
            InstallGuard::UpToDate
        );
        // An unreadable package keeps the recorded install.
        assert_eq!(install_guard(&state, true, None), InstallGuard::UpToDate);
    }

    #[tokio::test]
    async fn a_removal_from_settings_survives_an_upgrade() {
        let package = fixture_package();
        let setup = tempfile::tempdir().unwrap();
        let path = setup.path().join(".nodespace/setup.json");
        record_install(&path, Some(skill_package_digest(package.path()).unwrap())).await;

        record_skill_removed_at(&path).await.unwrap();
        let state = read_setup_state_at(&path).await.unwrap();
        std::fs::write(package.path().join("SKILL.md"), "# NodeSpace 2").unwrap();
        let upgraded = skill_package_digest(package.path()).unwrap();

        assert_eq!(
            install_guard(&state, true, Some(&upgraded)),
            InstallGuard::SkipRemoved
        );
        // Installing again from Settings still works.
        assert_eq!(
            install_guard(&state, false, Some(&upgraded)),
            InstallGuard::Install
        );
    }

    #[tokio::test]
    async fn the_state_an_install_records_is_current_for_the_same_package() {
        let package = fixture_package();
        let setup = tempfile::tempdir().unwrap();
        let path = setup.path().join(".nodespace/setup.json");
        let digest = skill_package_digest(package.path()).unwrap();

        write_setup_state_at(
            &path,
            &installed_state(vec!["claude-code".to_string()], Some(digest)),
        )
        .await
        .unwrap();
        let state = read_setup_state_at(&path).await.unwrap();

        let relaunch = skill_package_digest(package.path()).unwrap();
        assert_eq!(
            install_guard(&state, true, Some(&relaunch)),
            InstallGuard::UpToDate
        );
    }

    #[test]
    fn a_failed_reinstall_keeps_the_earlier_install_and_retries() {
        let earlier = installed_state(vec!["claude-code".to_string()], Some("old".to_string()));
        let failed = failed_state(&earlier);
        assert!(failed.skill_installed && failed.skill_install_failed);
        assert_eq!(failed.agents_installed, vec!["claude-code".to_string()]);
        assert_eq!(failed.skill_package_digest, None);
        assert_eq!(
            install_guard(&failed, true, Some("new")),
            InstallGuard::Install
        );

        let first = failed_state(&SetupState::default());
        assert!(!first.skill_installed && first.agents_installed.is_empty());
    }

    #[test]
    fn package_root_is_the_directory_holding_the_package() {
        let root = PathBuf::from("/bundle/resources/skill");
        let script = Installer::Script {
            path: root.join("dist").join("install.js"),
        };
        assert_eq!(script.package_root(), Some(root.clone()));

        let compiled = Installer::Compiled {
            binary: PathBuf::from("/bundle/MacOS/nodespace-skill-installer"),
            resource_root: root.clone(),
        };
        assert_eq!(compiled.package_root(), Some(root));

        let bare = Installer::Script {
            path: PathBuf::from("install.js"),
        };
        assert_eq!(bare.package_root(), None);
    }

    #[test]
    fn a_directory_without_skill_md_has_no_digest() {
        let package = fixture_package();
        std::fs::remove_file(package.path().join("SKILL.md")).unwrap();
        assert!(skill_package_digest(package.path()).is_err());
        assert!(skill_package_digest(&package.path().join("dist")).is_err());
    }

    #[test]
    fn a_first_launch_installs() {
        assert_eq!(
            install_guard(&SetupState::default(), true, None),
            InstallGuard::Install
        );
    }

    #[test]
    fn removal_flag_survives_a_serde_round_trip_and_defaults_off() {
        let json = serde_json::to_string(&SetupState::removed_by_user()).unwrap();
        let back: SetupState = serde_json::from_str(&json).unwrap();
        assert!(back.suppresses_launch_install());
        assert!(!back.skill_installed);

        let legacy: SetupState = serde_json::from_str(r#"{"skill_installed":true}"#).unwrap();
        assert!(!legacy.suppresses_launch_install());
    }

    /// The CLI-missing warning must point at the actual current install
    /// path (`install.sh`), not just the stale `cargo install`/DMG-only
    /// guidance — this is the message a user sees in the GUI when the CLI
    /// isn't on $PATH, and it must not drift from what `SKILL.md`'s
    /// failure-recovery table and `packages/skill`'s installer warning tell
    /// an agent to do for the exact same underlying problem.
    #[test]
    fn cli_warning_mentions_install_script() {
        let warning = cli_warning_for(false, false).expect("cli_warning(false) must return Some");
        assert!(
            warning.contains("nodespace.ai/install.sh"),
            "expected the install.sh one-liner in the warning, got: {warning}"
        );
    }

    /// A slow probe must leave the runtime free: on a single-threaded runtime
    /// a concurrent ticker keeps running while the probe blocks its own thread.
    #[tokio::test(flavor = "current_thread")]
    async fn blocking_probe_does_not_stall_the_runtime() {
        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let t = ticks.clone();
        let ticker = tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                t.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let ok = run_blocking_bool(|| {
            std::thread::sleep(std::time::Duration::from_millis(300));
            true
        })
        .await;
        ticker.abort();
        assert!(ok);
        assert!(ticks.load(std::sync::atomic::Ordering::SeqCst) >= 5);
        assert!(!run_blocking_bool(|| panic!("probe panicked")).await);
    }

    #[test]
    fn cli_warning_on_windows_names_the_path_entry_not_unix_installers() {
        let warning = cli_warning_for(false, true).expect("a warning when the CLI is missing");
        assert!(
            warning.contains(r"%USERPROFILE%\.nodespace\bin"),
            "{warning}"
        );
        assert!(
            !warning.contains("install.sh") && !warning.contains("brew"),
            "{warning}"
        );
        assert!(cli_warning_for(true, true).is_none());
    }

    #[test]
    fn cli_warning_is_none_when_cli_on_path() {
        assert!(cli_warning(true).is_none());
    }

    /// `check_cli_on_path()` must search Homebrew's bin dirs and
    /// common per-user install dirs, not just whatever bare PATH the app
    /// process happened to inherit -- a LaunchServices-launched app never
    /// gets those from shell startup files. Uses injected fake values, not
    /// real env mutation, per this codebase's no-global-env-mutation-in-tests
    /// rule (cargo test runs many tests in one process).
    #[test]
    fn build_augmented_path_includes_homebrew_and_home_dirs() {
        let existing = OsStr::new("/usr/bin:/bin");
        let home = PathBuf::from("/Users/testuser");
        let result = build_augmented_path(existing, Some(&home), None);
        let paths: Vec<PathBuf> = std::env::split_paths(&result).collect();

        assert!(paths.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(paths.contains(&PathBuf::from("/usr/local/bin")));
        assert!(paths.contains(&home.join(".cargo").join("bin")));
        assert!(paths.contains(&home.join(".local").join("bin")));
        assert!(paths.contains(&home.join(".npm-global").join("bin")));
        assert!(paths.contains(&home.join("go").join("bin")));
    }

    #[test]
    fn build_augmented_path_preserves_existing_path_entries() {
        // Joined with the platform separator: a literal `:` list is one entry on Windows.
        let existing =
            std::env::join_paths(["/custom/bin", "/another/bin"]).expect("joinable entries");
        let result = build_augmented_path(&existing, None, None);
        let paths: Vec<PathBuf> = std::env::split_paths(&result).collect();

        assert!(paths.contains(&PathBuf::from("/custom/bin")));
        assert!(paths.contains(&PathBuf::from("/another/bin")));
    }

    #[test]
    fn build_augmented_path_works_with_no_home_dir_or_shell_path() {
        // Must not panic even when dirs::home_dir() or path_helper both
        // return None (e.g. a sandboxed or unusual environment).
        let existing = OsStr::new("/usr/bin");
        let result = build_augmented_path(existing, None, None);
        let paths: Vec<PathBuf> = std::env::split_paths(&result).collect();

        assert!(paths.contains(&PathBuf::from("/usr/bin")));
        assert!(paths.contains(&PathBuf::from("/opt/homebrew/bin")));
    }

    /// Shell-configured entries (from `path_helper` on macOS) must come
    /// before the raw inherited PATH's entries, so a Homebrew-installed
    /// `nodespace` is found ahead of any same-named binary already resolvable
    /// on the minimal inherited PATH.
    #[test]
    fn build_augmented_path_orders_shell_path_before_existing_path() {
        let existing = OsStr::new("/usr/bin");
        let shell_path = OsStr::new("/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin");
        let result = build_augmented_path(existing, None, Some(shell_path));
        let paths: Vec<PathBuf> = std::env::split_paths(&result).collect();

        let homebrew_idx = paths
            .iter()
            .position(|p| p == &PathBuf::from("/opt/homebrew/bin"))
            .expect("/opt/homebrew/bin must be present");
        let existing_usr_bin_idx = paths
            .iter()
            .rposition(|p| p == &PathBuf::from("/usr/bin"))
            .expect("/usr/bin must be present");
        assert!(
            homebrew_idx < existing_usr_bin_idx,
            "shell-configured entries must be searched before the raw inherited PATH"
        );
    }

    /// Closes the gap between `build_augmented_path` (well-tested, pure) and
    /// the real wiring in `check_cli_on_path` -- a regression that deletes
    /// the `.env("PATH", augmented_cli_path())` call from `check_cli_on_path`
    /// while leaving `build_augmented_path` untouched would otherwise pass
    /// every other test in this module. Only reads `PATH`/`HOME` (never
    /// mutates them), so this is safe alongside the parallel test run.
    #[test]
    fn augmented_cli_path_includes_homebrew_bin() {
        let result = augmented_cli_path();
        let paths: Vec<PathBuf> = std::env::split_paths(&result).collect();
        assert!(
            paths.contains(&PathBuf::from("/opt/homebrew/bin")),
            "augmented_cli_path() must include /opt/homebrew/bin, got: {result:?}"
        );
        assert!(
            paths.contains(&PathBuf::from("/usr/local/bin")),
            "augmented_cli_path() must include /usr/local/bin, got: {result:?}"
        );
    }

    /// `resolve_installer_path` must never fall through to `npx`/`npm` (the
    /// bug this issue fixes) — it either finds the bundled Tauri resource or
    /// the source-checkout fallback. `mock_app()` has no bundled resources
    /// registered, so this exercises the fallback branch and asserts it
    /// lands on the real `packages/skill/dist/install.js` built by
    /// `bun run build:skill` (staged before this test runs — see
    /// scripts/gate-stage.ts and CLAUDE.md's Rust test instructions).
    #[test]
    #[cfg_attr(
        windows,
        ignore = "needs bun and a built packages/skill/dist/install.js, neither on the Windows test machine; the unix fake-shell shim also cannot run there"
    )]
    fn resolve_installer_path_falls_back_to_source_checkout_dist() {
        let app = tauri::test::mock_app();
        let handle = app.handle().clone();

        let resolved = resolve_installer_path(&handle)
            .expect("dist/install.js must exist — run `bun run --cwd packages/skill build` first");

        assert!(
            resolved.ends_with("skill/dist/install.js"),
            "expected the source-checkout dist/install.js, got {}",
            resolved.display()
        );
        assert!(resolved.exists());
    }

    /// `mock_app()` (used throughout this test module) has no bundled
    /// `externalBin` sidecar or `resources` tree, and the test binary's own
    /// `current_exe()` has no `nodespace-skill-installer` sitting beside it
    /// — so `resolve_compiled_installer_path` must return `None` and
    /// `resolve_installer` must fall through to `Installer::Script`, never
    /// silently produce a `Compiled` variant pointing at a binary that
    /// doesn't exist.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "needs bun and a built packages/skill/dist/install.js, neither on the Windows test machine; the unix fake-shell shim also cannot run there"
    )]
    fn resolve_installer_falls_back_to_script_when_no_compiled_binary_is_bundled() {
        let app = tauri::test::mock_app();
        let handle = app.handle().clone();

        assert!(
            resolve_compiled_installer_path(&handle).is_none(),
            "mock_app() has no bundled compiled installer sidecar"
        );

        let installer =
            resolve_installer(&handle).expect("falls back to the script path successfully");
        assert!(
            matches!(installer, Installer::Script { .. }),
            "expected Installer::Script when no compiled binary is available"
        );
    }

    /// The self-heal itself: a bundled binary that exists but lost its `+x`
    /// bit (exactly the scenario a build-time chmod or artifact round-trip
    /// regression would produce — see `ensure_installer_executable`'s doc
    /// comment) must be repaired in place, not silently left broken for
    /// `compiled_installer_command` to fail on later with an opaque OS
    /// "Permission denied".
    #[cfg(unix)]
    #[test]
    fn ensure_installer_executable_repairs_a_binary_missing_its_executable_bit() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = tempfile::tempdir().expect("create scratch dir");
        let binary = scratch.path().join("nodespace-skill-installer");
        std::fs::write(&binary, b"#!/bin/sh\necho hi\n").expect("write fake binary");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o644))
            .expect("start with the executable bit missing");

        ensure_installer_executable(&binary).expect("repairs the missing executable bit");

        let mode = std::fs::metadata(&binary)
            .expect("stat repaired binary")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o111,
            0o111,
            "expected all three executable bits set after repair, got mode {mode:o}"
        );
    }

    /// An already-executable binary must be left alone (and reported healthy)
    /// — this is the common, unbroken case on every normal launch, and must
    /// stay cheap/no-op rather than unconditionally re-chmod-ing on every
    /// single skill-install invocation.
    #[cfg(unix)]
    #[test]
    fn ensure_installer_executable_is_a_noop_when_already_executable() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = tempfile::tempdir().expect("create scratch dir");
        let binary = scratch.path().join("nodespace-skill-installer");
        std::fs::write(&binary, b"#!/bin/sh\necho hi\n").expect("write fake binary");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
            .expect("start already executable");

        ensure_installer_executable(&binary).expect("already-executable binary passes");
    }

    /// A binary that genuinely doesn't exist at the given path must produce a
    /// clear, actionable error naming the path — not a panic, and not a
    /// generic OS error with no NodeSpace-specific context.
    #[cfg(unix)]
    #[test]
    fn ensure_installer_executable_errors_clearly_when_the_path_does_not_exist() {
        let scratch = tempfile::tempdir().expect("create scratch dir");
        let missing = scratch.path().join("does-not-exist");

        let err = ensure_installer_executable(&missing)
            .expect_err("a missing file must be a clear error, not a panic");
        assert!(
            err.contains("Cannot find") && err.contains("does-not-exist"),
            "expected a clear not-found message naming the path, got: {err}"
        );
        assert!(
            !err.contains("repaired") && !err.contains("reinstalling"),
            "a missing path is a distinct failure from a broken-but-present binary and \
             must not be phrased as a failed repair, got: {err}"
        );
    }

    /// `resolve_installer`'s `Err` branch (see its call to
    /// `ensure_installer_executable`) depends entirely on this message being
    /// actionable — asserted directly on the pure formatter rather than by
    /// forcing a real OS-level chmod failure: chmod-ing a file you own
    /// generally succeeds regardless of the containing directory's
    /// permissions (no root needed), so there's no reliable, portable way to
    /// make `set_executable` itself fail without a real permission boundary
    /// (a different file owner, or an actually read-only filesystem) that a
    /// unit-test fixture can't set up on a normal CI runner.
    #[cfg(unix)]
    #[test]
    fn repair_failed_message_is_actionable_and_names_the_path_and_cause() {
        let path = Path::new("/opt/nodespace/nodespace-skill-installer");
        let cause = anyhow::anyhow!("Permission denied (os error 13)");

        let msg = repair_failed_message(path, &cause);

        assert!(
            msg.contains("/opt/nodespace/nodespace-skill-installer"),
            "expected the binary path in the message, got: {msg}"
        );
        assert!(
            msg.contains("could not be repaired"),
            "expected the repair-failed framing, got: {msg}"
        );
        assert!(
            msg.contains("reinstalling NodeSpace"),
            "expected actionable guidance, got: {msg}"
        );
        assert!(
            msg.contains("Permission denied"),
            "expected the underlying cause preserved in the message, got: {msg}"
        );
    }

    /// Same shape as `installer_command_invokes_bun_directly_not_npx_or_npm`
    /// but for the compiled-binary path: asserts the constructed `Command`
    /// invokes the binary directly (not through a shell) with `install
    /// --resource-root <path>`, via the `Command`'s `Debug` representation
    /// so a non-literal construction can't hide from this check either.
    #[test]
    fn compiled_installer_command_invokes_the_binary_directly_with_resource_root() {
        let cmd = compiled_installer_command(
            Path::new("/opt/nodespace/nodespace-skill-installer"),
            Path::new("/opt/nodespace/resources/skill"),
            "install",
        );
        let debug_repr = format!("{cmd:?}");

        assert!(
            debug_repr.starts_with("\"/opt/nodespace/nodespace-skill-installer\""),
            "expected the compiled binary as the program, got: {debug_repr}"
        );
        assert!(
            debug_repr.contains("\"install\""),
            "expected the install subcommand, got: {debug_repr}"
        );
        assert!(
            debug_repr.contains("\"--resource-root\"")
                && debug_repr.contains("\"/opt/nodespace/resources/skill\""),
            "expected --resource-root and its value, got: {debug_repr}"
        );
    }

    /// End-to-end proof that the whole compiled-binary path actually works,
    /// not just that the pieces type-check: compiles a REAL standalone
    /// binary from the real `packages/skill/src/install.ts` (via `bun build
    /// --compile`, the exact command the real build pipeline runs), then runs
    /// it through the same `compiled_installer_command` + `parse_installer_output`
    /// pair `run_skill_installer`'s `Installer::Compiled` branch uses,
    /// against an isolated fake `$HOME` — asserting SKILL.md and the
    /// claude-code plugin land where `packages/skill`'s agent config says they
    /// should, with ZERO bun/node on the child's `$PATH` (only the compiled
    /// binary itself, which needs no external runtime by construction).
    /// Requires `bun` on $PATH to run the compile step (this repo is
    /// Bun-only, so the test/pre-push environment always has it).
    #[test]
    #[cfg_attr(
        windows,
        ignore = "needs bun and a built packages/skill/dist/install.js, neither on the Windows test machine; the unix fake-shell shim also cannot run there"
    )]
    fn run_skill_installer_compiled_variant_actually_installs_with_zero_runtime_on_path() {
        let skill_src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("skill")
            .join("src")
            .join("install.ts");
        assert!(
            skill_src.exists(),
            "packages/skill/src/install.ts must exist at {}",
            skill_src.display()
        );
        let resource_root = skill_src
            .parent()
            .and_then(Path::parent)
            .expect("install.ts is two levels under packages/skill")
            .to_path_buf();

        let scratch = tempfile::tempdir().expect("create scratch dir for the compiled binary");
        let binary_path = scratch.path().join("nodespace-skill-installer-test");

        let compile = Command::new("bun")
            .args(["build", "--compile"])
            .arg(&skill_src)
            .arg("--outfile")
            .arg(&binary_path)
            .output()
            .expect("bun must be on $PATH to compile the test binary");
        assert!(
            compile.status.success(),
            "bun build --compile failed — stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&compile.stdout),
            String::from_utf8_lossy(&compile.stderr)
        );
        assert!(binary_path.exists(), "compiled binary was not produced");

        let fake_home = tempfile::tempdir().expect("create isolated fake $HOME");
        std::fs::create_dir_all(fake_home.path().join(".claude"))
            .expect("create fake .claude dir so the installer detects claude-code");

        // Same construction the production Installer::Compiled branch of
        // run_skill_installer uses (compiled_installer_command +
        // parse_installer_output), with HOME/PATH overridden on the CHILD
        // process only via Command::env (matching the existing
        // run_skill_installer_actually_installs_into_an_isolated_home test's
        // pattern for the script variant) — never the parent test process's
        // own environment, so this stays safe under parallel test execution.
        // PATH is scrubbed to bare OS binaries to prove zero runtime
        // dependency, not just that it happens to work with bun on PATH.
        let output = compiled_installer_command(&binary_path, &resource_root, "install")
            .env("HOME", fake_home.path())
            .env("PATH", "/usr/bin:/bin")
            .output()
            .expect("compiled binary must run standalone");
        let outcome = parse_installer_output(output).expect("install succeeds with zero runtime");

        assert_eq!(outcome.marked, vec!["claude-code".to_string()]);
        assert!(outcome.skipped.is_empty());
        let installed_skill = fake_home.path().join(".claude/skills/nodespace/SKILL.md");
        assert!(
            installed_skill.exists(),
            "SKILL.md was not installed into the fake $HOME at {}",
            installed_skill.display()
        );
        let installed_plugin = fake_home
            .path()
            .join(".claude/skills/nodespace/.claude-plugin/plugin.json");
        assert!(
            installed_plugin.exists(),
            "the claude-code plugin was not installed"
        );
    }

    /// Inspects the actual constructed `Command`'s program (via its `Debug`
    /// impl, which prints the literal program string Rust will `exec`) —
    /// not the source text — so this can't be defeated by a non-literal
    /// construction (`Command::new(&format!("np{}", "x"))` would still show
    /// up here, unlike a source-text grep). Guards against a future edit
    /// re-introducing `npx`/`npm` — the exact invocation this issue fixes
    /// (exit 127, "command not found", because `@nodespaceai/skill` isn't
    /// published).
    #[test]
    fn installer_command_invokes_bun_directly_not_npx_or_npm() {
        let cmd = installer_command(Path::new("/tmp/fake/install.js"), "bun", "install");
        let debug_repr = format!("{cmd:?}");

        assert!(
            debug_repr.starts_with("\"bun\""),
            "expected bun as the program, got: {debug_repr}"
        );
        assert!(
            !debug_repr.contains("npx") && !debug_repr.contains("npm"),
            "found npx/npm in the constructed command: {debug_repr}"
        );
    }

    /// `run_installer_with_runtimes` falls through from the first runtime to
    /// the second on `NotFound` rather than surfacing the failure
    /// immediately — the actual bug this issue fixes (a packaged app's end
    /// user has no reason to have `bun`, but is far more likely to have
    /// `node`). Uses absolute paths as the "runtimes" — a nonexistent one
    /// first, a real executable fake shim second — so this proves the
    /// fallback actually ran (not just that the function returns success for
    /// some other reason), without touching the process's real `$PATH` (see
    /// the mutation-safety note on `run_installer_with_runtimes`).
    #[test]
    #[cfg_attr(
        windows,
        ignore = "needs bun and a built packages/skill/dist/install.js, neither on the Windows test machine; the unix fake-shell shim also cannot run there"
    )]
    fn run_installer_with_runtimes_falls_back_past_a_missing_first_runtime() {
        let fake_dir = tempfile::tempdir().expect("create scratch dir");
        let missing_runtime = fake_dir.path().join("definitely-does-not-exist-xyz");
        let working_runtime = fake_dir.path().join("fake-node-shim");
        std::fs::write(
            &working_runtime,
            "#!/bin/sh\necho '✓ claude-code: installed 1 file(s)'\nexit 0\n",
        )
        .expect("write fake node shim");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&working_runtime, std::fs::Permissions::from_mode(0o755))
                .expect("make fake node shim executable");
        }

        let result = run_installer_with_runtimes(
            Path::new("/tmp/fake/install.js"),
            "install",
            &[
                missing_runtime.to_str().unwrap(),
                working_runtime.to_str().unwrap(),
            ],
        );

        assert_eq!(
            result,
            Ok(InstallOutcome {
                marked: vec!["claude-code".to_string()],
                skipped: vec![],
            }),
            "expected the fallback runtime to run and report success"
        );
    }

    /// Runs a throwaway shell script (the only way to get a real
    /// `std::process::Output` — `ExitStatus` has no public success
    /// constructor) that prints exactly the mixed stdout a real installer
    /// invocation can produce, to exercise `parse_installer_output`'s
    /// three-way split without needing a real installer run.
    fn fake_output(stdout_script: &str) -> std::process::Output {
        Command::new("sh")
            .arg("-c")
            .arg(format!("printf '%s\\n' {}", stdout_script))
            .output()
            .expect("sh must be available to run this test's fixture script")
    }

    /// The bug this exists to prevent: a harness that was correctly
    /// detected and installed into read as a failure because nothing
    /// surfaced which agents actually got the skill. Confirms both
    /// installed agents are captured, in the order they appeared.
    #[test]
    fn parse_installer_output_captures_every_installed_agent() {
        let output = fake_output(
            "'✓ claude-code: installed 3 file(s)' '  → /fake/SKILL.md' '✓ antigravity: installed 4 file(s)'",
        );
        let outcome = parse_installer_output(output).expect("both agents installed cleanly");

        assert_eq!(
            outcome.marked,
            vec!["claude-code".to_string(), "antigravity".to_string()]
        );
        assert!(outcome.skipped.is_empty());
    }

    /// The detected-but-skipped state must carry the installer's own
    /// reason text, and must NOT be confused with an installed agent just
    /// because both lines mention an agent name.
    #[test]
    fn parse_installer_output_captures_a_skipped_agent_with_its_reason() {
        let output = fake_output(
            "'✓ claude-code: installed 2 file(s)' '⚠ codex: detected but no files to install (package may be incomplete)'",
        );
        let outcome = parse_installer_output(output).expect("a skip is not a failure");

        assert_eq!(outcome.marked, vec!["claude-code".to_string()]);
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(outcome.skipped[0].agent, "codex");
        assert_eq!(
            outcome.skipped[0].reason,
            "detected but no files to install (package may be incomplete)"
        );
    }

    /// A "not detected" line (install.ts's report for a configured agent
    /// that simply isn't present) must not be picked up by either the ✓ or
    /// ⚠ parser — it carries neither marker, by design, since "not present"
    /// needs no representation beyond not appearing in either list at all.
    #[test]
    fn parse_installer_output_ignores_a_not_detected_line() {
        let output = fake_output("'✓ claude-code: installed 1 file(s)' '  opencode: not detected'");
        let outcome = parse_installer_output(output).expect("one real agent installed");

        assert_eq!(outcome.marked, vec!["claude-code".to_string()]);
        assert!(outcome.skipped.is_empty());
    }

    /// When no runtime in the list resolves, the error names both `bun` and
    /// `node` (the real, hardcoded message — not the fake paths passed in
    /// for the fallthrough mechanics) — so the message stays accurate for
    /// the (more common, for a packaged app's end user) case where `node`
    /// was the one actually tried and missing.
    #[test]
    fn run_installer_with_runtimes_error_names_both_real_runtimes_when_none_resolve() {
        let fake_dir = tempfile::tempdir().expect("create scratch dir");
        let missing_a = fake_dir.path().join("does-not-exist-a");
        let missing_b = fake_dir.path().join("does-not-exist-b");

        let result = run_installer_with_runtimes(
            Path::new("/tmp/fake/install.js"),
            "install",
            &[missing_a.to_str().unwrap(), missing_b.to_str().unwrap()],
        );

        let err = result.expect_err("neither fake runtime resolves");
        assert!(err.contains("bun"), "error should mention bun: {err}");
        assert!(err.contains("node"), "error should mention node: {err}");
    }

    /// End-to-end: actually runs the real built installer (via the same
    /// `installer_command` production code uses) against an isolated,
    /// throwaway `$HOME` — never the real one — and asserts SKILL.md and
    /// the claude-code plugin land where `packages/skill`'s agent config says
    /// they should. Requires `bun` on $PATH (this repo is Bun-only, so the
    /// test/pre-push environment always has it — see CLAUDE.md) and
    /// `packages/skill` already built (`bun run build:skill`, staged by
    /// scripts/gate-stage.ts's skill-installer tier before this runs).
    #[test]
    #[cfg_attr(
        windows,
        ignore = "needs bun and a built packages/skill/dist/install.js, neither on the Windows test machine; the unix fake-shell shim also cannot run there"
    )]
    fn run_skill_installer_actually_installs_into_an_isolated_home() {
        let app = tauri::test::mock_app();
        let installer_path = resolve_installer_path(&app.handle().clone())
            .expect("dist/install.js must exist — run `bun run --cwd packages/skill build` first");

        let fake_home = tempfile::tempdir().expect("create isolated fake $HOME");
        std::fs::create_dir_all(fake_home.path().join(".claude"))
            .expect("create fake .claude dir so the installer detects claude-code");

        // .env() only affects this child process, not the test binary's own
        // environment — safe under parallel test execution (no risk to any
        // other test that resolves the real $HOME).
        let output = installer_command(&installer_path, "bun", "install")
            .env("HOME", fake_home.path())
            .env("PATH", path_with_only_bun(fake_home.path()))
            .output()
            .expect("bun must be on $PATH to run this test");

        assert!(
            output.status.success(),
            "installer failed — stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let installed_skill = fake_home.path().join(".claude/skills/nodespace/SKILL.md");
        assert!(
            installed_skill.exists(),
            "SKILL.md was not installed into the fake $HOME at {}",
            installed_skill.display()
        );
        let installed_plugin = fake_home
            .path()
            .join(".claude/skills/nodespace/.claude-plugin/plugin.json");
        assert!(
            installed_plugin.exists(),
            "the claude-code plugin was not installed"
        );
    }

    /// End-to-end proof of the detected-but-skipped path, using a genuinely
    /// incomplete package rather than synthetic stdout: copies the real
    /// `packages/skill` resource root into a scratch dir, then deletes every
    /// source file (`SKILL.md`, `references/`, `plugins/`) from it before
    /// running the real installer binary against it -- so the agent's
    /// detection dir genuinely exists AND the package genuinely has nothing
    /// to install for it, the same way a truncated/corrupted app bundle
    /// would. Asserts the resulting outcome (the same `Vec<SkippedAgent>`
    /// shape that flows unchanged into `SkillSetupResult.agents_skipped` at
    /// this module's `install_skill`, via `parse_installer_output` exactly as
    /// `skill_setup.rs` parses a real subprocess run) carries claude-code
    /// with the expected reason -- closing the gap where only
    /// `fake_output`'s synthetic stdout and a hand-trace covered this exact
    /// line format.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "needs bun and a built packages/skill/dist/install.js, neither on the Windows test machine; the unix fake-shell shim also cannot run there"
    )]
    fn run_skill_installer_reports_agents_skipped_for_a_genuinely_incomplete_package() {
        let app = tauri::test::mock_app();
        let real_resource_root = resolve_installer_path(&app.handle().clone())
            .expect("dist/install.js must exist — run `bun run --cwd packages/skill build` first")
            .parent()
            .and_then(Path::parent)
            .expect("dist/install.js is two levels under the skill package root")
            .to_path_buf();

        let scratch = tempfile::tempdir().expect("create scratch dir for the incomplete package");
        let incomplete_root = scratch.path().join("incomplete-pkg");
        copy_dir_recursive(&real_resource_root, &incomplete_root)
            .expect("copy the real skill package root into scratch");

        // Removing every source file (SKILL.md, references/, plugins/) is
        // what genuinely makes claude-code have zero files to
        // install, reproducing a truncated/corrupted package rather than
        // asserting against a fixture built to already agree with the parser.
        std::fs::remove_file(incomplete_root.join("SKILL.md"))
            .expect("remove SKILL.md to construct a genuinely incomplete package");
        std::fs::remove_dir_all(incomplete_root.join("references"))
            .expect("remove references/ to construct a genuinely incomplete package");
        std::fs::remove_dir_all(incomplete_root.join("plugins"))
            .expect("remove plugins/ to construct a genuinely incomplete package");

        let installer_path = incomplete_root.join("dist").join("install.js");
        assert!(
            installer_path.exists(),
            "dist/install.js must survive the copy at {}",
            installer_path.display()
        );

        let fake_home = tempfile::tempdir().expect("create isolated fake $HOME");
        std::fs::create_dir_all(fake_home.path().join(".claude"))
            .expect("create fake .claude dir so the installer detects claude-code");

        let output = installer_command(&installer_path, "bun", "install")
            .env("HOME", fake_home.path())
            .env("PATH", path_with_only_bun(fake_home.path()))
            .output()
            .expect("bun must be on $PATH to run this test");
        let outcome = parse_installer_output(output)
            .expect("a skipped agent is not a failure -- the installer still exits 0");

        assert!(
            outcome.marked.is_empty(),
            "nothing should have been installed from a package with no SKILL.md"
        );
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(outcome.skipped[0].agent, "claude-code");
        assert_eq!(
            outcome.skipped[0].reason,
            "detected but no files to install (package may be incomplete)"
        );
        assert!(
            !fake_home
                .path()
                .join(".claude/skills/nodespace/SKILL.md")
                .exists(),
            "no SKILL.md should exist anywhere -- there was none to install"
        );
    }

    /// Recursive directory copy for
    /// `run_skill_installer_reports_agents_skipped_for_a_genuinely_incomplete_package`
    /// -- `std::fs` has no built-in recursive copy, and this needs the whole
    /// real skill package root (SKILL.md, plugins/, references/, dist/)
    /// duplicated into scratch so a file can be deleted from the copy
    /// without touching the checked-in package.
    fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let dest_path = dst.join(entry.file_name());
            // `entry.file_type()` reports a symlink as a symlink, never
            // following it -- so a symlink to a directory (bun's own
            // hoisted-package convention under node_modules) fails the
            // `is_dir()` check below and falls into `fs::copy`, which only
            // accepts a symlink to a *regular file* and errors on one that
            // resolves to a directory. `entry.path().is_dir()` follows the
            // link, so a symlinked directory recurses (dereferenced) same as
            // a real one; a symlink to a regular file still takes the
            // `fs::copy` branch, unaffected.
            if entry.path().is_dir() {
                copy_dir_recursive(&entry.path(), &dest_path)?;
            } else {
                std::fs::copy(entry.path(), &dest_path)?;
            }
        }
        Ok(())
    }

    /// Regression test: bun's node_modules layout hoists shared/workspace
    /// packages as symlinks to *directories*, not to regular files --
    /// `fs::copy` alone only accepts a symlink to a regular file, so a naive
    /// `file_type().is_dir()` check (which reports a symlink as a symlink,
    /// never following it) sends a symlinked directory into `fs::copy` and
    /// it errors "neither a regular file nor a symlink to a regular file".
    /// Unix-only: this is bun's own symlink convention on macOS/Linux --
    /// Windows hoisting uses junctions, a different mechanism this test
    /// doesn't need to cover.
    #[cfg(unix)]
    #[test]
    fn copy_dir_recursive_dereferences_a_symlinked_subdirectory() {
        let scratch = tempfile::tempdir().expect("create scratch dir");
        let src = scratch.path().join("src");
        let real_target = scratch.path().join("real-target");
        std::fs::create_dir_all(&real_target).expect("create the symlink's real target");
        std::fs::write(real_target.join("file.txt"), "hoisted package contents")
            .expect("write into the symlink's real target");
        std::fs::create_dir_all(&src).expect("create src root");
        std::os::unix::fs::symlink(&real_target, src.join("linked-dep"))
            .expect("create a symlink-to-directory, as bun's hoisted node_modules does");

        let dst = scratch.path().join("dst");
        copy_dir_recursive(&src, &dst).expect("copy a tree containing a symlinked directory");

        assert_eq!(
            std::fs::read_to_string(dst.join("linked-dep").join("file.txt"))
                .expect("the symlinked directory's contents must be copied, not skipped"),
            "hoisted package contents"
        );
    }

    /// End-to-end proof of the staleness fix: installs for real into an
    /// isolated `$HOME` (so `agents_installed` genuinely reflects an
    /// on-disk install, not a hand-built fixture), then deletes the
    /// harness's skill directory by hand -- exactly what a user does when
    /// they `rm -rf ~/.gemini/antigravity-cli` outside NodeSpace entirely -- and asserts the
    /// real `status` subcommand, run the same way `revalidate_agents_installed`
    /// runs it, no longer reports that agent as present. This is the genuine
    /// "persisted list says installed, filesystem says otherwise" scenario;
    /// closes the gap where only synthetic fixtures exercised this shape.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "needs bun and a built packages/skill/dist/install.js, neither on the Windows test machine; the unix fake-shell shim also cannot run there"
    )]
    fn status_subcommand_stops_reporting_an_agent_whose_skill_dir_was_deleted_by_hand() {
        let app = tauri::test::mock_app();
        let installer_path = resolve_installer_path(&app.handle().clone())
            .expect("dist/install.js must exist — run `bun run --cwd packages/skill build` first");

        let fake_home = tempfile::tempdir().expect("create isolated fake $HOME");
        std::fs::create_dir_all(fake_home.path().join(".claude"))
            .expect("create fake .claude dir so the installer detects claude-code");
        std::fs::create_dir_all(fake_home.path().join(".gemini/antigravity-cli"))
            .expect("create fake .gemini/antigravity-cli dir so the installer detects antigravity");

        let install_output = installer_command(&installer_path, "bun", "install")
            .env("HOME", fake_home.path())
            .env("PATH", path_with_only_bun(fake_home.path()))
            .output()
            .expect("bun must be on $PATH to run this test");
        let install_outcome =
            parse_installer_output(install_output).expect("install succeeds for both agents");
        assert_eq!(
            install_outcome.marked,
            vec!["claude-code".to_string(), "antigravity".to_string()],
            "both agents must actually be installed before this test deletes one by hand"
        );

        // The user (or some other tool) deletes ONLY the antigravity skill
        // directory -- claude-code's install must be unaffected.
        std::fs::remove_dir_all(fake_home.path().join(".gemini/config/skills/nodespace"))
            .expect("delete antigravity's skill directory to simulate manual removal");

        let status_output = installer_command(&installer_path, "bun", "status")
            .env("HOME", fake_home.path())
            .env("PATH", path_with_only_bun(fake_home.path()))
            .output()
            .expect("bun must be on $PATH to run this test");
        let status_outcome = parse_installer_output(status_output).expect("status succeeds");

        assert_eq!(
            status_outcome.marked,
            vec!["claude-code".to_string()],
            "antigravity was deleted by hand and must no longer be reported as installed"
        );
    }

    /// End-to-end proof that the `detect` subcommand answers the
    /// *pre-install* question `detect_agents` asks on the wizard's behalf:
    /// which agents are present, with nothing installed yet. This is exactly
    /// where `status` gives the wrong answer (it reports an empty list until
    /// something has been installed), which is why the wizard could not have
    /// been fixed by reusing `status`.
    ///
    /// Runs the real installer against an isolated `$HOME`, via the same
    /// `installer_command` + `parse_installer_output` path production uses.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "needs bun and a built packages/skill/dist/install.js, neither on the Windows test machine; the unix fake-shell shim also cannot run there"
    )]
    fn detect_subcommand_reports_present_agents_before_anything_is_installed() {
        let app = tauri::test::mock_app();
        let installer_path = resolve_installer_path(&app.handle().clone())
            .expect("dist/install.js must exist — run `bun run --cwd packages/skill build` first");

        let fake_home = tempfile::tempdir().expect("create isolated fake $HOME");
        std::fs::create_dir_all(fake_home.path().join(".claude"))
            .expect("create fake .claude dir so the installer detects claude-code");
        std::fs::create_dir_all(fake_home.path().join(".gemini/antigravity-cli"))
            .expect("create fake .gemini/antigravity-cli dir so the installer detects antigravity");

        let detect_output = installer_command(&installer_path, "bun", "detect")
            .env("HOME", fake_home.path())
            .env("PATH", path_with_only_bun(fake_home.path()))
            // claude-code detection honors $CLAUDE_CONFIG_DIR, so an inherited
            // value would point at a real directory outside the fake $HOME.
            .env("CLAUDE_CONFIG_DIR", fake_home.path().join(".claude"))
            .output()
            .expect("bun must be on $PATH to run this test");
        let detect_outcome = parse_installer_output(detect_output).expect("detect succeeds");

        assert_eq!(
            detect_outcome.marked,
            vec!["claude-code".to_string(), "antigravity".to_string()],
            "both present agents must be detected with nothing yet installed"
        );

        // The contrast that makes `detect` necessary: at this same moment,
        // `status` reports nothing at all.
        let status_output = installer_command(&installer_path, "bun", "status")
            .env("HOME", fake_home.path())
            .env("PATH", path_with_only_bun(fake_home.path()))
            .env("CLAUDE_CONFIG_DIR", fake_home.path().join(".claude"))
            .output()
            .expect("bun must be on $PATH to run this test");
        let status_outcome = parse_installer_output(status_output).expect("status succeeds");

        assert!(
            status_outcome.marked.is_empty(),
            "nothing is installed yet, so status must report an empty list: {:?}",
            status_outcome.marked
        );

        // An explicit agent argument narrows the report, the same way
        // `status`'s does -- rather than being accepted by the shared
        // validation and then silently ignored.
        let scoped_output = installer_command(&installer_path, "bun", "detect")
            .arg("antigravity")
            .env("HOME", fake_home.path())
            .env("PATH", path_with_only_bun(fake_home.path()))
            .env("CLAUDE_CONFIG_DIR", fake_home.path().join(".claude"))
            .output()
            .expect("bun must be on $PATH to run this test");
        let scoped_outcome = parse_installer_output(scoped_output).expect("scoped detect succeeds");

        assert_eq!(
            scoped_outcome.marked,
            vec!["antigravity".to_string()],
            "an explicit agent argument must scope the report to just that agent"
        );
    }

    /// End-to-end proof that `remove_skill`'s fix actually removes the skill
    /// from every harness it was installed into, not just Claude Code:
    /// installs for real into an isolated `$HOME` for two agents, then runs
    /// the real `uninstall` subcommand the same way `uninstall_skill` runs
    /// it, and asserts BOTH agents' skill directories are gone -- the exact
    /// gap `remove_skill`'s old hand-rolled `~/.claude/skills/nodespace`-only
    /// deletion left behind for every non-Claude-Code harness.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "needs bun and a built packages/skill/dist/install.js, neither on the Windows test machine; the unix fake-shell shim also cannot run there"
    )]
    fn uninstall_subcommand_removes_the_skill_from_every_installed_agent() {
        let app = tauri::test::mock_app();
        let installer_path = resolve_installer_path(&app.handle().clone())
            .expect("dist/install.js must exist — run `bun run --cwd packages/skill build` first");

        let fake_home = tempfile::tempdir().expect("create isolated fake $HOME");
        std::fs::create_dir_all(fake_home.path().join(".claude"))
            .expect("create fake .claude dir so the installer detects claude-code");
        std::fs::create_dir_all(fake_home.path().join(".gemini/antigravity-cli"))
            .expect("create fake .gemini/antigravity-cli dir so the installer detects antigravity");

        let install_output = installer_command(&installer_path, "bun", "install")
            .env("HOME", fake_home.path())
            .env("PATH", path_with_only_bun(fake_home.path()))
            .output()
            .expect("bun must be on $PATH to run this test");
        parse_installer_output(install_output).expect("install succeeds for both agents");

        let claude_skill = fake_home.path().join(".claude/skills/nodespace/SKILL.md");
        let antigravity_skill = fake_home
            .path()
            .join(".gemini/config/skills/nodespace/SKILL.md");
        assert!(claude_skill.exists(), "precondition: claude-code installed");
        assert!(
            antigravity_skill.exists(),
            "precondition: antigravity installed"
        );

        let uninstall_output = installer_command(&installer_path, "bun", "uninstall")
            .env("HOME", fake_home.path())
            .env("PATH", path_with_only_bun(fake_home.path()))
            .output()
            .expect("bun must be on $PATH to run this test");
        assert!(
            uninstall_output.status.success(),
            "uninstall failed — stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&uninstall_output.stdout),
            String::from_utf8_lossy(&uninstall_output.stderr)
        );

        assert!(
            !claude_skill.exists(),
            "claude-code's skill must be removed by a full uninstall"
        );
        assert!(
            !antigravity_skill.exists(),
            "antigravity's skill must be removed too -- not just claude-code"
        );
    }
}
