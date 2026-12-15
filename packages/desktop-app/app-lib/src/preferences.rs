//! Application preferences management
//!
//! Handles loading/saving user preferences for the Tauri app.
//! Preferences are stored in platform-specific config directory.

use std::path::{Path, PathBuf};

use tauri::{AppHandle, Manager};
use tokio::fs;

const PREF_FILE: &str = "preferences.json";

/// App-wide preferences structure
/// All fields use #[serde(default)] so existing preferences.json files
/// without the new fields will deserialize without error.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct AppPreferences {
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database_path: Option<PathBuf>,

    #[serde(default)]
    pub display: DisplayPreferences,

    #[serde(default)]
    pub import_sources: ImportSourcePreferences,

    #[serde(default)]
    pub updates: UpdatePreferences,
}

/// How the app installs its updates.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UpdatePreferences {
    /// Whether an update the app can install itself is downloaded in the
    /// background and installed on restart or quit (default: on). It matters
    /// only when the app crate supplies an installer (`update_install`); off,
    /// the banner offers the download link instead.
    #[serde(default = "default_true")]
    pub automatic: bool,
}

impl Default for UpdatePreferences {
    fn default() -> Self {
        Self { automatic: true }
    }
}

fn default_true() -> bool {
    true
}

/// Display-related user preferences
/// Changes take effect immediately (no restart required)
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DisplayPreferences {
    /// Whether to render markdown in node content (default: false = raw text)
    #[serde(default)]
    pub render_markdown: bool,

    /// Color theme: "system", "light", or "dark" (default: "system")
    #[serde(default = "default_theme")]
    pub theme: String,
}

impl Default for DisplayPreferences {
    fn default() -> Self {
        Self {
            render_markdown: false,
            theme: default_theme(),
        }
    }
}

fn default_theme() -> String {
    "system".to_string()
}

/// Import source configuration (future: Notion, Confluence, etc.)
/// Currently empty — serde default ensures zero-breakage deserialization
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ImportSourcePreferences {}

/// The directory `preferences.json` lives in.
pub fn config_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_config_dir()
        .map_err(|e| format!("Failed to get config directory: {}", e))
}

/// Load preferences from config file
///
/// # Arguments
/// * `app` - Tauri application handle
///
/// # Returns
/// * `Ok(AppPreferences)` - Loaded preferences or defaults if file doesn't exist
/// * `Err(String)` - Error if config directory cannot be determined or file parsing fails
pub async fn load_preferences(app: &AppHandle) -> Result<AppPreferences, String> {
    load_preferences_from(&config_dir(app)?).await
}

/// Load preferences from `preferences.json` in `config_dir`, or the defaults
/// when there is none.
pub async fn load_preferences_from(config_dir: &Path) -> Result<AppPreferences, String> {
    let pref_file = config_dir.join(PREF_FILE);

    if !pref_file.exists() {
        return Ok(AppPreferences::default());
    }

    let contents = fs::read_to_string(&pref_file)
        .await
        .map_err(|e| format!("Failed to read preferences: {}", e))?;

    serde_json::from_str(&contents).map_err(|e| format!("Failed to parse preferences: {}", e))
}

/// Whether automatic updates are on, read synchronously for the app's setup,
/// which cannot await. Without a config directory they are on, the default.
pub fn automatic_updates_enabled(app: &AppHandle) -> bool {
    match config_dir(app) {
        Ok(dir) => automatic_updates_enabled_in(&dir),
        Err(_) => true,
    }
}

/// Whether the `preferences.json` in `config_dir` leaves automatic updates on.
/// A missing or unreadable file means the default, on.
pub fn automatic_updates_enabled_in(config_dir: &Path) -> bool {
    std::fs::read_to_string(config_dir.join(PREF_FILE))
        .ok()
        .and_then(|contents| serde_json::from_str::<AppPreferences>(&contents).ok())
        .is_none_or(|prefs| prefs.updates.automatic)
}

/// Saves whether automatic updates are on in the `preferences.json` in
/// `config_dir`, keeping its other preferences.
pub async fn save_automatic_updates_in(config_dir: &Path, enabled: bool) -> Result<(), String> {
    let mut prefs = load_preferences_from(config_dir).await?;
    prefs.updates.automatic = enabled;
    crate::atomic_file::write_json(config_dir, PREF_FILE, &prefs).await
}

/// Save preferences to config file
///
/// Uses atomic write pattern (write-to-temp, then rename) to prevent
/// corruption on crash or power loss.
///
/// # Arguments
/// * `app` - Tauri application handle
/// * `prefs` - Preferences to save
///
/// # Returns
/// * `Ok(())` on success
/// * `Err(String)` on failure
pub async fn save_preferences(app: &AppHandle, prefs: &AppPreferences) -> Result<(), String> {
    crate::atomic_file::write_json(&config_dir(app)?, PREF_FILE, prefs).await
}

#[cfg(test)]
mod automatic_updates_tests {
    use super::*;

    #[test]
    fn automatic_updates_are_on_without_a_preferences_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(automatic_updates_enabled_in(dir.path()));
    }

    #[test]
    fn a_saved_off_reads_as_off_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(PREF_FILE),
            r#"{"updates":{"automatic":false}}"#,
        )
        .unwrap();
        assert!(!automatic_updates_enabled_in(dir.path()));
    }

    #[test]
    fn a_preferences_file_without_the_setting_or_unreadable_reads_as_on() {
        let dir = tempfile::tempdir().unwrap();
        for contents in [
            r#"{"display":{"theme":"dark"}}"#,
            r#"{"updates":{}}"#,
            "not json",
        ] {
            std::fs::write(dir.path().join(PREF_FILE), contents).unwrap();
            assert!(automatic_updates_enabled_in(dir.path()), "{contents}");
        }
    }

    /// `automatic_updates_enabled` needs the real app's handle, so its one
    /// line of wiring is checked in the source: it reads the app's config
    /// directory through the function the tests above exercise.
    #[test]
    fn startup_reads_the_saved_setting_from_the_config_directory() {
        let source = include_str!("preferences.rs");
        let start = source
            .find("pub fn automatic_updates_enabled(app: &AppHandle)")
            .expect("automatic_updates_enabled is defined");
        let body = &source[start..start + source[start..].find("\n}\n").expect("its body ends")];
        assert!(
            body.contains("match config_dir(app)")
                && body.contains("Ok(dir) => automatic_updates_enabled_in(&dir)"),
            "startup must read the saved setting: {body}"
        );
    }

    #[tokio::test]
    async fn the_toggle_saves_off_and_on_and_keeps_other_preferences() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(PREF_FILE),
            r#"{"display":{"theme":"dark"}}"#,
        )
        .unwrap();

        save_automatic_updates_in(dir.path(), false).await.unwrap();
        assert!(!automatic_updates_enabled_in(dir.path()));
        let kept = load_preferences_from(dir.path()).await.unwrap();
        assert_eq!(kept.display.theme, "dark");

        save_automatic_updates_in(dir.path(), true).await.unwrap();
        assert!(automatic_updates_enabled_in(dir.path()));
    }
}
