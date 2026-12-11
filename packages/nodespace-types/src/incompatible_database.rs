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
