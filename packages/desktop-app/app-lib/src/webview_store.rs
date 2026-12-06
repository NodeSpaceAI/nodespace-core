//! Which WebKit data store the app's windows keep their storage in.
//!
//! WKWebView keeps `localStorage`, IndexedDB and its caches under the account's
//! `~/Library/WebKit/<app>/` and `~/Library/Caches/<app>/`, found from the
//! account database and not from `HOME`, so neither a scratch `HOME` nor
//! `NODESPACE_HOME` moves them. On the default store, a run with its state
//! redirected by `NODESPACE_HOME` would start with the tabs and the remembered
//! database of the user's own install. A data store identifier gives each
//! redirected home a
//! store of its own (`WKWebsiteDataStore dataStoreForIdentifier:`, macOS 14 and
//! later; other platforms ignore it). The store still lives under the account's
//! `~/Library/WebKit/<app>/`, beside the default one, but shares none of its
//! contents.
//!
//! A run without `NODESPACE_HOME` keeps the default store, so an ordinary
//! install keeps the storage it already has.
//!
//! Tauri drops `data_store_identifier` from a window's config when it builds the
//! window (its conversion from a window config into webview attributes does not
//! copy the field), so the app builds its config windows itself: [`take_windows`]
//! stops Tauri creating them and [`create_windows`] builds them in setup with
//! the identifier from [`store_identifier`] set on the builder.

use std::ffi::OsString;

use tauri::utils::config::WindowConfig;
use uuid::Uuid;

/// The namespace the identifiers are derived in, so the same home always names
/// the same store and no other derivation collides with it.
const STORE_NAMESPACE: Uuid = Uuid::from_u128(0x6f1c_2a5e_8d3b_4c71_9e0a_b4d2_57c8_e913);

/// The windows the config asks Tauri to create at startup, marked in the config
/// as not created so that [`create_windows`] builds them instead. Each keeps its
/// place in the config, so a reader of the config still finds it.
pub fn take_windows(config: &mut tauri::Config) -> Vec<WindowConfig> {
    config
        .app
        .windows
        .iter_mut()
        .filter(|window| window.create)
        .map(|window| {
            let taken = window.clone();
            window.create = false;
            taken
        })
        .collect()
}

/// The data store this process's windows use: one named by its
/// `NODESPACE_HOME`, or `None` for the default store when it is unset.
pub fn store_identifier() -> Option<[u8; 16]> {
    identifier_for(std::env::var_os("NODESPACE_HOME"))
}

/// Builds `windows`, each on the data store `identifier` names, or on the
/// default store when it is `None`.
pub fn create_windows<R: tauri::Runtime, M: tauri::Manager<R>>(
    manager: &M,
    windows: &[WindowConfig],
    identifier: Option<[u8; 16]>,
) -> tauri::Result<()> {
    for window in windows {
        let mut builder = tauri::WebviewWindowBuilder::from_config(manager, window)?;
        if let Some(identifier) = identifier {
            builder = builder.data_store_identifier(identifier);
        }
        builder.build()?;
    }
    Ok(())
}

/// The data store identifier for a `NODESPACE_HOME` value: a name-based UUID of
/// its bytes, or `None` (the default store) when it is unset or empty. An empty
/// value is unset, as it is for every other reader of the variable. The bytes
/// are taken as given, so `/tmp/nsh`, `/tmp/nsh/` and `/private/tmp/nsh` name
/// three different stores.
fn identifier_for(nodespace_home: Option<OsString>) -> Option<[u8; 16]> {
    let home = nodespace_home.filter(|value| !value.is_empty())?;
    Some(*Uuid::new_v5(&STORE_NAMESPACE, home.as_encoded_bytes()).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauri::Manager;

    fn window(label: &str, create: bool) -> WindowConfig {
        WindowConfig {
            label: label.to_string(),
            create,
            ..Default::default()
        }
    }

    #[test]
    fn an_unset_or_empty_home_keeps_the_default_store() {
        assert_eq!(identifier_for(None), None);
        assert_eq!(identifier_for(Some(OsString::new())), None);
    }

    #[test]
    fn a_home_always_names_the_same_store() {
        let home = || Some(OsString::from("/tmp/nsh"));
        assert_eq!(identifier_for(home()), identifier_for(home()));
    }

    #[test]
    fn different_homes_name_different_stores() {
        assert_ne!(
            identifier_for(Some(OsString::from("/tmp/nsh"))),
            identifier_for(Some(OsString::from("/tmp/nsh2")))
        );
    }

    #[test]
    fn taking_the_windows_stops_tauri_creating_them_and_keeps_them_in_the_config() {
        let mut config = tauri::Config::default();
        config.app.windows = vec![window("main", true), window("later", false)];

        let taken = take_windows(&mut config);

        let taken: Vec<_> = taken.iter().map(|w| (w.label.as_str(), w.create)).collect();
        assert_eq!(
            taken,
            [("main", true)],
            "only a window Tauri would create is taken"
        );
        let left: Vec<_> = config
            .app
            .windows
            .iter()
            .map(|w| (w.label.as_str(), w.create))
            .collect();
        assert_eq!(left, [("main", false), ("later", false)]);
    }

    #[test]
    fn the_taken_windows_are_built_on_the_default_store() {
        let app = tauri::test::mock_app();
        create_windows(app.handle(), &[window("main", true)], None).expect("windows are built");

        assert!(app.get_webview_window("main").is_some());
    }

    #[test]
    fn the_taken_windows_are_built_on_a_store_of_their_own() {
        let app = tauri::test::mock_app();
        let identifier = identifier_for(Some(OsString::from("/tmp/nsh")));
        create_windows(app.handle(), &[window("main", true)], identifier)
            .expect("windows are built");

        assert!(app.get_webview_window("main").is_some());
    }
}
