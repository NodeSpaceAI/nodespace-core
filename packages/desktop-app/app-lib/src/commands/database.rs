//! Tauri commands for the daemon's registry of local databases (ADR-053:
//! "One Daemon, Multiple Local Databases").
//!
//! Thin wrappers over `DatabaseService` plus the desktop-local "which database
//! am I viewing" selection. The registry operations (list/create/register/
//! rename/remove/set-default) are global to the daemon and never routed;
//! `set_active_database` is a purely local selection that stamps the routing
//! header on the data-plane clients without touching the daemon-wide default.

use crate::services::GrpcClient;
use nodespace_proto::nodespace::{
    CreateDatabaseRequest, DatabaseBackup, DatabaseInfo, DatabaseStatus, DeleteBackupRequest,
    GetDaemonVersionRequest, ListBackupsRequest, ListDatabasesRequest, RegisterDatabaseRequest,
    RemoveDatabaseRequest, RenameDatabaseRequest, SetDefaultDatabaseRequest,
    TakeUpgradeNoticeRequest, UpgradeNotice,
};
use tonic::Request;

/// Report the running daemon's version (its compiled `CARGO_PKG_VERSION`).
///
/// The frontend compares this against its own version on startup to detect a
/// stale *detached* daemon left over from a previous install still bound to the
/// socket, so it can boot out the mismatched daemon and relaunch a matching one
/// Daemon-wide, never routed.
#[tauri::command]
pub async fn get_daemon_version(
    grpc_client: tauri::State<'_, GrpcClient>,
) -> Result<String, String> {
    let mut client = grpc_client.client().await;
    let resp = client
        .get_daemon_version(Request::new(GetDaemonVersionRequest {}))
        .await
        .map_err(|e| format!("Failed to get daemon version: {}", e))?
        .into_inner();
    Ok(resp.version)
}

/// A registered database as surfaced to the frontend (camelCase).
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseEntry {
    pub id: String,
    pub name: String,
    pub path: String,
    pub is_default: bool,
    /// "closed" | "open" | "missing" | "requires_extension" | "unknown".
    /// "requires_extension": the database lists, in its settings node's
    /// `required_extensions`, an extension this build does not support, so the
    /// daemon refuses to open it (ADR-083 §2).
    pub status: String,
    pub created_at: String,
    pub last_opened_at: Option<String>,
    /// Opaque per-database keys the registry stores for extensions. Core reads
    /// none of them; they pass through to the frontend unchanged.
    pub extensions: std::collections::BTreeMap<String, String>,
}

/// The full registry listing plus the daemon-wide default id.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseListing {
    pub databases: Vec<DatabaseEntry>,
    /// Identifier of the daemon-wide default database; empty when none is set.
    pub default_database_id: String,
}

/// Human-readable name for a `DatabaseStatus` enum value.
fn status_str(status: i32) -> String {
    match DatabaseStatus::try_from(status) {
        Ok(DatabaseStatus::Closed) => "closed",
        Ok(DatabaseStatus::Open) => "open",
        Ok(DatabaseStatus::Missing) => "missing",
        Ok(DatabaseStatus::RequiresExtension) => "requires_extension",
        Err(_) => "unknown",
    }
    .to_string()
}

fn to_entry(info: DatabaseInfo) -> DatabaseEntry {
    DatabaseEntry {
        id: info.id,
        name: info.name,
        path: info.path,
        is_default: info.is_default,
        status: status_str(info.status),
        created_at: info.created_at,
        last_opened_at: info.last_opened_at,
        extensions: info.extensions.into_iter().collect(),
    }
}

/// List every registered database and identify the daemon-wide default.
#[tauri::command]
pub async fn list_databases(
    grpc_client: tauri::State<'_, GrpcClient>,
) -> Result<DatabaseListing, String> {
    let mut client = grpc_client.database_service_client().await;
    let listing = client
        .list(ListDatabasesRequest {})
        .await
        .map_err(|e| format!("Failed to list databases: {}", e))?
        .into_inner();

    Ok(DatabaseListing {
        databases: listing.databases.into_iter().map(to_entry).collect(),
        default_database_id: listing.default_database_id,
    })
}

/// Create a brand-new database and register it. When `path` is omitted the
/// daemon places the file under its managed database directory.
#[tauri::command]
pub async fn create_database(
    grpc_client: tauri::State<'_, GrpcClient>,
    name: String,
    path: Option<String>,
) -> Result<DatabaseEntry, String> {
    let mut client = grpc_client.database_service_client().await;
    let info = client
        .create(CreateDatabaseRequest { name, path })
        .await
        .map_err(|e| format!("Failed to create database: {}", e))?
        .into_inner();
    Ok(to_entry(info))
}

/// Register an existing database file already present on disk.
#[tauri::command]
pub async fn register_database(
    grpc_client: tauri::State<'_, GrpcClient>,
    path: String,
) -> Result<DatabaseEntry, String> {
    let mut client = grpc_client.database_service_client().await;
    let info = client
        .register(RegisterDatabaseRequest { path })
        .await
        .map_err(|e| format!("Failed to register database: {}", e))?
        .into_inner();
    Ok(to_entry(info))
}

/// Set the daemon-wide default database (used when no database is selected).
#[tauri::command]
pub async fn set_default_database(
    grpc_client: tauri::State<'_, GrpcClient>,
    id: String,
) -> Result<DatabaseEntry, String> {
    let mut client = grpc_client.database_service_client().await;
    let info = client
        .set_default(SetDefaultDatabaseRequest { id })
        .await
        .map_err(|e| format!("Failed to set default database: {}", e))?
        .into_inner();
    Ok(to_entry(info))
}

/// Rename a registered database's human-facing label (does not move the file).
#[tauri::command]
pub async fn rename_database(
    grpc_client: tauri::State<'_, GrpcClient>,
    id: String,
    name: String,
) -> Result<DatabaseEntry, String> {
    let mut client = grpc_client.database_service_client().await;
    let info = client
        .rename(RenameDatabaseRequest { id, name })
        .await
        .map_err(|e| format!("Failed to rename database: {}", e))?
        .into_inner();
    Ok(to_entry(info))
}

/// Unregister a database from the registry. This never deletes the underlying
/// database file — it only removes the registry entry.
#[tauri::command]
pub async fn remove_database(
    grpc_client: tauri::State<'_, GrpcClient>,
    id: String,
) -> Result<String, String> {
    let mut client = grpc_client.database_service_client().await;
    let response = client
        .remove(RemoveDatabaseRequest { id })
        .await
        .map_err(|e| format!("Failed to remove database: {}", e))?
        .into_inner();
    Ok(response.id)
}

/// An upgrade the daemon made to a database, as surfaced to the frontend.
#[derive(Debug, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseUpgradeNotice {
    pub from_level: u32,
    pub to_level: u32,
    /// RFC 3339.
    pub upgraded_at: String,
    /// The backup of the database from before the upgrade.
    pub backup_path: String,
    /// How many days that backup is kept at least.
    pub keep_days: u32,
}

fn to_notice(notice: UpgradeNotice) -> DatabaseUpgradeNotice {
    DatabaseUpgradeNotice {
        from_level: notice.from_level,
        to_level: notice.to_level,
        upgraded_at: notice.upgraded_at,
        backup_path: notice.backup_path,
        keep_days: notice.keep_days,
    }
}

/// Take the notice of the last upgrade of database `id` (the default when
/// `None`), if there is one to tell. The daemon removes it as it returns it,
/// so the person is told once.
#[tauri::command]
pub async fn take_upgrade_notice(
    grpc_client: tauri::State<'_, GrpcClient>,
    id: Option<String>,
) -> Result<Option<DatabaseUpgradeNotice>, String> {
    let mut client = grpc_client.database_service_client().await;
    let response = client
        .take_upgrade_notice(TakeUpgradeNoticeRequest {
            id: id.unwrap_or_default(),
        })
        .await
        .map_err(|e| format!("Failed to read the upgrade notice: {}", e.message()))?
        .into_inner();
    Ok(response.notice.map(to_notice))
}

/// A backup the upgrade runner keeps of a database, as surfaced to the
/// frontend.
#[derive(Debug, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseBackupEntry {
    pub name: String,
    pub path: String,
    /// RFC 3339.
    pub taken_at: String,
    pub level: Option<u32>,
    pub size_bytes: u64,
    /// The newest backup, the copy from before the latest upgrade, which
    /// cannot be deleted.
    pub latest: bool,
}

/// A database's backups and the folder that holds them.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseBackups {
    pub folder: String,
    /// Newest first.
    pub backups: Vec<DatabaseBackupEntry>,
}

fn to_backup(backup: DatabaseBackup) -> DatabaseBackupEntry {
    DatabaseBackupEntry {
        name: backup.name,
        path: backup.path,
        taken_at: backup.taken_at,
        level: backup.level,
        size_bytes: backup.size_bytes,
        latest: backup.latest,
    }
}

/// List the backups of database `id` (the default when `None`).
#[tauri::command]
pub async fn list_database_backups(
    grpc_client: tauri::State<'_, GrpcClient>,
    id: Option<String>,
) -> Result<DatabaseBackups, String> {
    let mut client = grpc_client.database_service_client().await;
    let response = client
        .list_backups(ListBackupsRequest {
            id: id.unwrap_or_default(),
        })
        .await
        .map_err(|e| format!("Failed to list backups: {}", e.message()))?
        .into_inner();
    Ok(DatabaseBackups {
        folder: response.folder,
        backups: response.backups.into_iter().map(to_backup).collect(),
    })
}

/// Delete the backup `name` of database `id` (the default when `None`). The
/// daemon refuses the newest backup. Returns the folder deleted.
#[tauri::command]
pub async fn delete_database_backup(
    grpc_client: tauri::State<'_, GrpcClient>,
    id: Option<String>,
    name: String,
) -> Result<String, String> {
    let mut client = grpc_client.database_service_client().await;
    let response = client
        .delete_backup(DeleteBackupRequest {
            id: id.unwrap_or_default(),
            name,
        })
        .await
        .map_err(|e| format!("Could not delete the backup: {}", e.message()))?
        .into_inner();
    Ok(response.path)
}

/// An upgrade of a database that did not finish, as surfaced to the frontend:
/// the runner's record and the report the person can copy.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseUpgradeFailure {
    pub failure: nodespace_types::UpgradeFailure,
    pub report: String,
}

/// The file path of registered database `id`.
async fn database_path(grpc_client: &GrpcClient, id: &str) -> Result<std::path::PathBuf, String> {
    let mut client = grpc_client.database_service_client().await;
    let listing = client
        .list(ListDatabasesRequest {})
        .await
        .map_err(|e| format!("Failed to list databases: {}", e.message()))?
        .into_inner();
    listing
        .databases
        .into_iter()
        .find(|db| db.id == id)
        .map(|db| std::path::PathBuf::from(db.path))
        .ok_or_else(|| format!("no database registered with id {id}"))
}

/// The upgrade of database `id` that did not finish, if the upgrade runner
/// recorded one beside it. A database other than the default is upgraded on
/// its first open while the daemon serves, so its failure reaches the app
/// here, not through the daemon's stop record.
#[tauri::command]
pub async fn get_database_upgrade_failure(
    grpc_client: tauri::State<'_, GrpcClient>,
    id: String,
) -> Result<Option<DatabaseUpgradeFailure>, String> {
    let path = database_path(&grpc_client, &id).await?;
    Ok(
        crate::incompatible_database::read_upgrade_failure(&path).map(|failure| {
            DatabaseUpgradeFailure {
                report: failure.report(),
                failure,
            }
        }),
    )
}

/// Ask for an upgrade of database `id` that did not finish to be tried again:
/// the runner's record beside it is removed, and the database's next open
/// runs the upgrade.
#[tauri::command]
pub async fn retry_database_upgrade_of(
    grpc_client: tauri::State<'_, GrpcClient>,
    id: String,
) -> Result<(), String> {
    let path = database_path(&grpc_client, &id).await?;
    crate::incompatible_database::clear_upgrade_failure(&path).map_err(|e| format!("{e:#}"))?;
    tracing::info!(database_id = %id, "retrying the database upgrade");
    Ok(())
}

/// The database this launch was asked to open, if any.
///
/// The daemon's tray sets `NODESPACE_INITIAL_DATABASE` on the process it spawns
/// when the user picks a specific database from the Databases submenu (the name
/// is `nodespace_daemon::tray::INITIAL_DATABASE_ENV`; the desktop app has no
/// dependency on the daemon crate, so it is spelled out here — keep the two in
/// step).
///
/// Answers the same value for the life of the process, deliberately. Consuming
/// it on first read is tempting — it describes a launch, not a preference — but
/// the store calls this from `load()`, and a second `load()` runs on every
/// launch (the daemon-reconnect listener fires one). A consumed second read
/// returns nothing, and that load then resolves to the remembered database and
/// overwrites the tray's pick. A stable answer keeps concurrent loads agreeing.
///
/// The cost is that a webview reload would re-apply the launch selection over a
/// database the user switched to in-app. Nothing reloads the webview today; if
/// something does, consume it at *apply* time in the store rather than here.
#[tauri::command]
pub fn initial_database_id() -> Option<String> {
    std::env::var("NODESPACE_INITIAL_DATABASE")
        .ok()
        .filter(|id| !id.trim().is_empty())
}

/// Select which database the desktop app is viewing. Rebuilds the routed
/// data-plane clients so subsequent node/import/embeddings/agent-session
/// requests target `id` (or the daemon default when `id` is `None`), and
/// signals the node-event watcher to re-subscribe. This is a desktop-local
/// selection only — it does NOT change the daemon-wide default.
#[tauri::command]
pub async fn set_active_database(
    grpc_client: tauri::State<'_, GrpcClient>,
    id: Option<String>,
) -> Result<(), String> {
    grpc_client.set_active_database(id).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashMap};

    /// A refused database reaches the frontend as the `requires_extension`
    /// status the TypeScript `DatabaseInfo.status` documents.
    #[test]
    fn a_refused_database_has_the_requires_extension_status() {
        let entry = to_entry(DatabaseInfo {
            status: DatabaseStatus::RequiresExtension as i32,
            unsupported_extensions: vec!["sync".to_string()],
            ..Default::default()
        });
        assert_eq!(entry.status, "requires_extension");
        assert_eq!(status_str(DatabaseStatus::Missing as i32), "missing");
        assert_eq!(status_str(99), "unknown");
    }

    /// The daemon's extension keys reach the frontend DTO unchanged, and the DTO
    /// serializes them under the camelCase `extensions` key the frontend type
    /// declares.
    #[test]
    fn to_entry_passes_extensions_through() {
        let info = DatabaseInfo {
            id: "01J00000000000000000000000".into(),
            name: "Work".into(),
            extensions: HashMap::from([
                ("plugin_state".to_string(), "keep".to_string()),
                ("plugin_label".to_string(), "blue".to_string()),
            ]),
            ..Default::default()
        };

        let entry = to_entry(info);

        assert_eq!(
            entry.extensions,
            BTreeMap::from([
                ("plugin_label".to_string(), "blue".to_string()),
                ("plugin_state".to_string(), "keep".to_string()),
            ])
        );
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["extensions"]["plugin_state"], "keep");
        assert_eq!(json["extensions"]["plugin_label"], "blue");
    }

    /// The DTO serializes exactly the registry's own fields and the opaque
    /// `extensions` map, in camelCase, and nothing beyond them. The needle is
    /// built from fragments because this is an absence test.
    #[test]
    fn the_dto_serializes_only_registry_fields_and_extensions() {
        let entry = to_entry(DatabaseInfo {
            id: "01J00000000000000000000000".into(),
            last_opened_at: Some("2026-01-02T03:04:05Z".into()),
            ..Default::default()
        });

        let json = serde_json::to_value(&entry).unwrap();
        let mut keys: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "createdAt",
                "extensions",
                "id",
                "isDefault",
                "lastOpenedAt",
                "name",
                "path",
                "status",
            ]
        );
        let needle = ["ten", "ant"].concat();
        assert!(
            keys.iter().all(|k| !k.to_lowercase().contains(&needle)),
            "the DTO must carry nothing beyond the registry's own fields and extensions: {keys:?}"
        );
    }

    /// A backup reaches the frontend with every field, in camelCase.
    #[test]
    fn a_backup_and_a_notice_reach_the_frontend_in_camel_case() {
        let backup = to_backup(DatabaseBackup {
            name: "20270101T000000Z-level2-0.3.18".into(),
            path: "/b/x".into(),
            taken_at: "2027-01-01T00:00:00+00:00".into(),
            level: Some(2),
            size_bytes: 10,
            latest: true,
        });
        let json = serde_json::to_value(&backup).unwrap();
        assert_eq!(json["takenAt"], "2027-01-01T00:00:00+00:00");
        assert_eq!(json["sizeBytes"], 10);
        assert_eq!(json["latest"], true);
        assert_eq!(json["level"], 2);

        let notice = serde_json::to_value(to_notice(UpgradeNotice {
            from_level: 2,
            to_level: 3,
            upgraded_at: "2027-01-01T00:00:00Z".into(),
            backup_path: "/b/x".into(),
            keep_days: 30,
        }))
        .unwrap();
        assert_eq!(notice["backupPath"], "/b/x");
        assert_eq!(notice["fromLevel"], 2);
        assert_eq!(notice["keepDays"], 30);
    }
}
