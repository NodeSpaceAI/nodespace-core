//! Desktop MCP clients (Claude Desktop): detection, connection and removal.
//!
//! A desktop chat has no shell, so it reaches NodeSpace only through an entry
//! in its client's MCP config that launches `nodespace mcp`. That config
//! belongs to another program, so nothing here writes it unless the user asked:
//! by answering yes to the first-launch question, or from Settings.
//!
//! The skill installer owns the list of clients, their config files and the
//! edit itself (`packages/skill/src/mcp-installer.ts`), the same code `nodespace
//! mcp install` runs. This module runs it and reads what it printed.

use crate::skill_setup::{self, InstallOutcome};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Output;
use tauri::AppHandle;

/// One client as the installer's `mcp-clients` command describes it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopClient {
    /// The installer's id for the client (`claude-desktop`).
    pub client: String,
    /// The name a person knows the client by.
    pub display_name: String,
    /// The file a connect or disconnect changes.
    pub config_path: String,
    /// The client is installed on this machine.
    pub detected: bool,
    /// The config holds NodeSpace's entry.
    pub connected: bool,
    /// The command that entry launches, when it names one.
    pub command: Option<String>,
    /// The entry launches something other than the installed CLI, which a
    /// connect would replace. False when not connected or the CLI is unknown.
    pub foreign_command: bool,
    /// Why the existing config cannot be safely read or changed, if it cannot.
    pub problem: Option<String>,
}

/// Serializes edits of a client's config, so a connect and a disconnect from
/// two windows cannot interleave their read and write of one file.
static EDIT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `nodespace` is the installed CLI an entry is compared with: the binary a
/// connect would write. Without it the installer looks the command up on the
/// PATH.
fn list_args(nodespace: Option<PathBuf>) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["mcp-clients".into()];
    if let Some(path) = nodespace {
        args.push("--nodespace-path".into());
        args.push(path.into_os_string());
    }
    args
}

/// `nodespace` is the binary the client will launch. Without it the installer
/// looks the command up on the PATH.
fn connect_args(client: &str, nodespace: Option<PathBuf>) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["mcp-install".into(), client.into()];
    if let Some(path) = nodespace {
        args.push("--nodespace-path".into());
        args.push(path.into_os_string());
    }
    args
}

fn disconnect_args(client: &str) -> Vec<OsString> {
    vec!["mcp-uninstall".into(), client.into()]
}

fn parse_clients(output: Output) -> Result<Vec<DesktopClient>, String> {
    if !output.status.success() {
        return Err(format!(
            "Could not check desktop clients: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Could not read the desktop client list: {e}"))
}

/// The installer's reason for leaving `client`'s config unchanged, if it did.
fn refusal(outcome: &InstallOutcome, client: &str) -> Option<String> {
    outcome
        .skipped
        .iter()
        .find(|skipped| skipped.agent == client)
        .map(|skipped| skipped.reason.clone())
}

fn check_connected(output: Output, client: &str) -> Result<(), String> {
    let outcome = skill_setup::parse_installer_output(output)?;
    if let Some(reason) = refusal(&outcome, client) {
        return Err(reason);
    }
    if !outcome.marked.iter().any(|marked| marked == client) {
        return Err(format!("{client} was not configured"));
    }
    Ok(())
}

fn check_disconnected(output: Output, client: &str) -> Result<(), String> {
    let outcome = skill_setup::parse_installer_output(output)?;
    match refusal(&outcome, client) {
        Some(reason) => Err(reason),
        None => Ok(()),
    }
}

/// Every desktop client NodeSpace can configure, with its current state. Reads
/// only.
pub async fn list<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<Vec<DesktopClient>, String> {
    let args = list_args(crate::daemon_setup::installed_cli_path());
    parse_clients(skill_setup::run_installer(app, args).await?)
}

/// Write NodeSpace's entry into `client`'s config. Call only on the user's yes.
pub async fn connect<R: tauri::Runtime>(app: &AppHandle<R>, client: &str) -> Result<(), String> {
    let _guard = EDIT_LOCK.lock().await;
    let args = connect_args(client, crate::daemon_setup::installed_cli_path());
    check_connected(skill_setup::run_installer(app, args).await?, client)
}

/// Remove NodeSpace's entry from `client`'s config, leaving the rest of it.
pub async fn disconnect<R: tauri::Runtime>(app: &AppHandle<R>, client: &str) -> Result<(), String> {
    let _guard = EDIT_LOCK.lock().await;
    let output = skill_setup::run_installer(app, disconnect_args(client)).await?;
    check_disconnected(output, client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    fn installer() -> PathBuf {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skill/dist/install.js");
        assert!(
            path.exists(),
            "dist/install.js must exist: run `bun run build:skill` first"
        );
        path
    }

    /// Runs the real installer against a throwaway home, never the real one.
    fn run(home: &Path, args: Vec<OsString>) -> Output {
        Command::new("bun")
            .arg(installer())
            .args(args)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .output()
            .expect("bun runs the installer")
    }

    fn claude_dir(home: &Path) -> PathBuf {
        if cfg!(target_os = "macos") {
            home.join("Library/Application Support/Claude")
        } else {
            home.join(".config/Claude")
        }
    }

    fn only_client(home: &Path) -> DesktopClient {
        only_client_against(home, None)
    }

    fn only_client_against(home: &Path, nodespace: Option<PathBuf>) -> DesktopClient {
        let mut clients = parse_clients(run(home, list_args(nodespace))).expect("a client list");
        assert_eq!(clients.len(), 1);
        clients.remove(0)
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "needs bun and a built packages/skill/dist/install.js, neither on the Windows test machine"
    )]
    fn the_real_installer_detects_connects_and_disconnects() {
        let home = tempfile::tempdir().expect("tempdir");
        let home = home.path();
        let config = claude_dir(home).join("claude_desktop_config.json");

        let absent = only_client(home);
        assert!(!absent.detected && !absent.connected);

        std::fs::create_dir_all(claude_dir(home)).expect("mkdir");
        let detected = only_client(home);
        assert!(detected.detected && !detected.connected);
        assert_eq!(detected.display_name, "Claude Desktop");
        assert_eq!(detected.config_path, config.display().to_string());
        assert!(!config.exists(), "looking must write nothing");

        let nodespace = home.join("a bin/nodespace");
        check_connected(
            run(
                home,
                connect_args("claude-desktop", Some(nodespace.clone())),
            ),
            "claude-desktop",
        )
        .expect("connect");
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config).expect("config")).expect("json");
        assert_eq!(
            written["mcpServers"]["nodespace"],
            serde_json::json!({ "command": nodespace, "args": ["mcp"] })
        );
        let connected = only_client_against(home, Some(nodespace.clone()));
        assert!(connected.connected && !connected.foreign_command);
        assert_eq!(connected.command, Some(nodespace.display().to_string()));
        let elsewhere = only_client_against(home, Some(home.join("elsewhere/nodespace")));
        assert!(elsewhere.connected && elsewhere.foreign_command);

        check_disconnected(
            run(home, disconnect_args("claude-desktop")),
            "claude-desktop",
        )
        .expect("disconnect");
        assert!(!only_client(home).connected);
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "needs bun and a built packages/skill/dist/install.js, neither on the Windows test machine"
    )]
    fn a_config_that_cannot_be_read_is_reported_and_left_alone() {
        let home = tempfile::tempdir().expect("tempdir");
        let home = home.path();
        std::fs::create_dir_all(claude_dir(home)).expect("mkdir");
        let config = claude_dir(home).join("claude_desktop_config.json");
        std::fs::write(&config, "{ not json").expect("seed");

        assert!(only_client(home).problem.is_some());
        let connect = check_connected(
            run(home, connect_args("claude-desktop", Some("/bin/ns".into()))),
            "claude-desktop",
        );
        assert!(connect.unwrap_err().contains("could not parse"));
        let disconnect = check_disconnected(
            run(home, disconnect_args("claude-desktop")),
            "claude-desktop",
        );
        assert!(disconnect.unwrap_err().contains("could not parse"));
        assert_eq!(
            std::fs::read_to_string(&config).expect("read"),
            "{ not json"
        );
    }
}
