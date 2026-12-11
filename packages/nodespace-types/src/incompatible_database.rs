//! The record the daemon leaves behind when it refuses to open its database.
//!
//! Written by `nodespaced` as JSON into the `.nodespace/` state directory under
//! `nodespace_proto::socket::incompatible_database_name`, read by the desktop
//! app to explain why the daemon is not running and to know which file to move
//! aside. Lives here because both sides must agree on its shape and neither
//! depends on the other.

use serde::{Deserialize, Serialize};

/// Why the daemon stopped without opening its database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum IncompatibleDatabaseKind {
    /// The database file's tables do not match this version's schema. Moving
    /// the file aside and starting fresh is the way forward.
    Schema,
    /// The database registry (`databases.toml`) is empty or unparseable.
    /// `database_path` names the registry file; the database files are
    /// untouched and the registry must be restored or deleted by hand.
    Registry,
}

/// The daemon's default database could not be opened by this version of
/// NodeSpace: it was made by a newer or much older release, holds a shape no
/// release made, or could not be upgraded. The detail says which, and what to
/// do; for a shape no release made, the only way forward is to move the file
/// aside and start with a fresh one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct IncompatibleDatabase {
    /// What kind of refusal this is; decides what the user is told and offered.
    pub kind: IncompatibleDatabaseKind,
    /// Absolute path of the file the daemon refused: the database for
    /// [`IncompatibleDatabaseKind::Schema`], the registry for
    /// [`IncompatibleDatabaseKind::Registry`].
    pub database_path: String,
    /// Which tables or core types differ and how, for logs and support. Not
    /// meant to be shown to a user as the headline.
    pub detail: String,
    /// When the daemon refused the database, RFC 3339.
    pub detected_at: String,
    /// When the refusal is an upgrade that did not finish: why, and what the
    /// person can copy to get help. The database is then as it was before the
    /// upgrade, and a retry is the way forward, not moving it aside.
    pub upgrade_failure: Option<UpgradeFailure>,
}

/// The file beside a database, after its path, that the upgrade runner writes
/// before it changes the database and removes when the upgrade is done. While
/// it is there, no process but the runner opens the database.
pub const UPGRADE_IN_PROGRESS_SUFFIX: &str = ".upgrade-in-progress.json";

/// The file beside a database, after its path, where the upgrade runner
/// records an upgrade that did not finish. Its content is an
/// [`UpgradeFailure`]; removing it is the person's request to retry.
pub const UPGRADE_FAILURE_SUFFIX: &str = ".upgrade-failure.json";

/// Why an upgrade of a database did not finish, in plain words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum UpgradeFailureReason {
    /// Too little disk space for the backup: no upgrade was started.
    NotEnoughSpace,
    /// The backup could not be made or verified: no upgrade was started.
    BackupFailed,
    /// An upgrade step failed: the backup was restored.
    StepFailed,
    /// The upgrade stopped before it finished, as when NodeSpace was quit or
    /// the computer turned off: the backup was restored.
    Interrupted,
    /// The backup could not be put back: the database is not opened, and the
    /// backup is kept where the record says.
    RestoreFailed,
}

/// An upgrade of a database that did not finish. Holds levels, shape hashes,
/// the step number and the error text, and no content of the database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct UpgradeFailure {
    pub reason: UpgradeFailureReason,
    /// The shape level the database was at.
    pub from_level: u32,
    /// The shape level the upgrade was taking it to.
    pub to_level: u32,
    /// The step that failed, for [`UpgradeFailureReason::StepFailed`].
    pub step: Option<u32>,
    /// The shape hash the database held before the upgrade.
    pub hash_before: Option<String>,
    /// The shape hash of the level the upgrade was taking it to.
    pub hash_target: String,
    /// What went wrong, as the runner reported it.
    pub error: String,
    /// The verified backup of the database from before the upgrade, when one
    /// was made.
    pub backup_path: Option<String>,
    /// How many runs in a row were interrupted. The runner retries on its own
    /// after the first, and not after the second.
    pub interruptions: u32,
    /// When the upgrade stopped, RFC 3339.
    pub failed_at: String,
}

impl UpgradeFailure {
    /// The report the person can copy to get help: levels, hashes, the step
    /// number and the error text.
    pub fn report(&self) -> String {
        let mut lines = vec![
            format!("NodeSpace database upgrade: {:?}", self.reason),
            format!("levels: {} to {}", self.from_level, self.to_level),
        ];
        if let Some(step) = self.step {
            lines.push(format!("step: {step}"));
        }
        if let Some(hash) = &self.hash_before {
            lines.push(format!("shape before: {hash}"));
        }
        lines.push(format!("shape target: {}", self.hash_target));
        lines.push(format!("interruptions: {}", self.interruptions));
        lines.push(format!("at: {}", self.failed_at));
        lines.push(format!("error: {}", self.error));
        lines.join("\n")
    }
}

/// An upgrade of a database that is running now. The upgrade runner writes it
/// into a file of its own in the `.nodespace/` state directory's folder
/// `nodespace_proto::socket::upgrading_databases_dir_name` when it starts to
/// change a database, and removes it when the upgrade ends, whatever its
/// outcome. Nothing reads the database until then, so the app reads it to
/// say that the database is being upgraded rather than that the daemon is
/// down or the app hangs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct DatabaseUpgrading {
    /// Absolute path of the database being upgraded.
    pub database_path: String,
    /// The shape level the database is at.
    pub from_level: u32,
    /// The shape level the upgrade takes it to.
    pub to_level: u32,
    /// When the upgrade started, RFC 3339.
    pub started_at: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_camel_case_json() {
        let record = IncompatibleDatabase {
            kind: IncompatibleDatabaseKind::Registry,
            database_path: "/home/u/.nodespace/database/nodespace.db".to_string(),
            detail: "relationship: missing reverse_relationship_type".to_string(),
            detected_at: "2026-09-28T10:00:00Z".to_string(),
            upgrade_failure: None,
        };
        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(
            json["databasePath"],
            "/home/u/.nodespace/database/nodespace.db"
        );
        assert_eq!(json["detectedAt"], "2026-09-28T10:00:00Z");
        assert_eq!(json["kind"], "registry");
        let back: IncompatibleDatabase = serde_json::from_value(json).unwrap();
        assert_eq!(back, record);
    }
}
