//! Application preferences management
//!
//! Handles loading/saving user preferences for the Tauri app.
//! Preferences are stored in platform-specific config directory.

use std::path::PathBuf;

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

/// Load preferences from config file
///
/// # Arguments
/// * `app` - Tauri application handle
///
/// # Returns
/// * `Ok(AppPreferences)` - Loaded preferences or defaults if file doesn't exist
/// * `Err(String)` - Error if config directory cannot be determined or file parsing fails
pub async fn load_preferences(app: &AppHandle) -> Result<AppPreferences, String> {
    let config_dir = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("Failed to get config directory: {}", e))?;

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
/// which cannot await. A missing or unreadable preferences file means the
/// default, on.
pub fn automatic_updates_enabled(app: &AppHandle) -> bool {
    app.path()
        .app_config_dir()
        .ok()
        .and_then(|dir| std::fs::read_to_string(dir.join(PREF_FILE)).ok())
        .and_then(|contents| serde_json::from_str::<AppPreferences>(&contents).ok())
        .is_none_or(|prefs| prefs.updates.automatic)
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
    let config_dir = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("Failed to get config directory: {}", e))?;

    crate::atomic_file::write_json(&config_dir, PREF_FILE, prefs).await
}
