//! The record of each release's built-in shape, and the classification of
//! every change between releases by what it would require of an existing
//! database (ADR-104).
//!
//! The record describes and classifies, and moves no data. It also gives each
//! release its shape level, which a database records and an open compares
//! with this build's (`db::shape_level`).
//!
//! - [`snapshot`]: the shape snapshot, generated from the table DDL, the
//!   seeded core schemas and the shipped seeds, with a canonical hash.
//! - [`change_log`]: the hand-classified change log, its format, and the
//!   difference between two snapshots.
//! - [`gate`]: the check that keeps the log complete.
//! - [`identify`]: the shape hash of a database, read from its contents.
//!
//! The files live in `packages/core/shape-record/`: `current.json` is the
//! generated snapshot of this build (embedded below), `snapshots/` holds the
//! snapshot each release shipped, `releases.json` is the index of each
//! release's level and hash (embedded below), and `change-log.json` is the
//! log.

pub mod change_log;
pub mod gate;
pub mod identify;
pub mod snapshot;

/// The snapshot of this build's shape, as committed and embedded in the
/// binary.
pub const EMBEDDED_SNAPSHOT: &str = include_str!("../../shape-record/current.json");

/// The change log, as committed and embedded in the binary.
pub const EMBEDDED_CHANGE_LOG: &str = include_str!("../../shape-record/change-log.json");

/// The release index, as committed and embedded in the binary: each release's
/// name, shape level and shape hash, oldest first ([`gate::release_index`]).
pub const EMBEDDED_RELEASES: &str = include_str!("../../shape-record/releases.json");

/// One release in the index.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct Release {
    pub name: String,
    pub level: u32,
    /// The lowest level the release upgrades a database from.
    pub floor: u32,
    pub hash: String,
}

/// The releases in the embedded index, oldest first.
pub fn embedded_releases() -> &'static [Release] {
    #[derive(serde::Deserialize)]
    struct Index {
        releases: Vec<Release>,
    }
    static RELEASES: std::sync::OnceLock<Vec<Release>> = std::sync::OnceLock::new();
    RELEASES.get_or_init(|| {
        serde_json::from_str::<Index>(EMBEDDED_RELEASES)
            .map(|index| index.releases)
            .unwrap_or_default()
    })
}

/// The shape level this build ships, as the embedded snapshot records it.
pub fn embedded_shape_level() -> Option<u32> {
    let snapshot: serde_json::Value = serde_json::from_str(EMBEDDED_SNAPSHOT).ok()?;
    snapshot.get("level")?.as_u64()?.try_into().ok()
}

/// The canonical hash recorded in the embedded snapshot: the shape this build
/// ships, as [`identify::hash_of_database`] computes it from a database.
pub fn embedded_shape_hash() -> Option<String> {
    let snapshot: serde_json::Value = serde_json::from_str(EMBEDDED_SNAPSHOT).ok()?;
    snapshot.get("hash")?.as_str().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The snapshot embedded in the binary is the one this build generates,
    /// and the embedded log is a valid log.
    #[tokio::test]
    async fn the_embedded_snapshot_is_what_the_build_generates() {
        assert_eq!(EMBEDDED_SNAPSHOT, snapshot::generate().await.unwrap());
        assert!(embedded_shape_hash().is_some_and(|h| h.len() == 64));
        let log = change_log::ChangeLog::parse(EMBEDDED_CHANGE_LOG).unwrap();
        assert_eq!(change_log::validate(&log), Vec::<String>::new());
        assert_eq!(embedded_shape_level(), Some(change_log::build_level(&log)));
        assert!(
            !embedded_releases().is_empty(),
            "the embedded release index parses and lists the releases"
        );
    }
}
