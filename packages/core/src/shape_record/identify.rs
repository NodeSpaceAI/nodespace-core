//! Which snapshot's shape does a database hold, read from the database's
//! contents alone (ADR-104).
//!
//! The hash is the one a snapshot records ([`super::snapshot`]): the tables and
//! the core schemas, with what a user may change taken out, so it identifies a
//! shape, not a release. An open reads it to place a database that stores no
//! shape level, and to cross-check one that does (`db::shape_level`). Nothing
//! here writes to a database.

use std::collections::BTreeSet;

use anyhow::Result;

use super::snapshot::{schemas_view, shape_hash, tables_view, without_unshipped_declarations};
use crate::db::SqliteStore;
use crate::models::core_schemas::get_core_schemas;

/// The shape hash of a database, two ways.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeasuredShape {
    /// The hash of the tables and core schemas the database holds.
    pub hash: String,
    /// The same, with each core type the database does not hold yet taken
    /// from this build. A core type a database lacks is not a difference in
    /// shape: seeding creates it on open. So a database this build created,
    /// read before seeding has run, has this build's hash here and not in
    /// [`Self::hash`].
    pub completed_hash: String,
    /// [`Self::hash`] with the relationship declarations a core type holds
    /// that this build's core schemas do not taken out: a workspace may add
    /// one, and it is not a difference in shape. A release whose core types
    /// held a declaration this build no longer ships is matched by
    /// [`Self::hash`], which leaves every declaration in.
    pub shipped_hash: String,
    /// [`Self::completed_hash`] with the same taken out.
    pub shipped_completed_hash: String,
}

impl MeasuredShape {
    /// Every form of this database's shape hash.
    pub fn forms(&self) -> [&str; 4] {
        [
            &self.hash,
            &self.completed_hash,
            &self.shipped_hash,
            &self.shipped_completed_hash,
        ]
    }

    /// Whether `hash` is this database's shape, in any form it is measured.
    pub fn is(&self, hash: &str) -> bool {
        self.forms().contains(&hash)
    }
}

/// The shape hash of the database on `conn`. Reads only.
pub async fn measure(conn: &libsql::Connection) -> Result<MeasuredShape> {
    let tables = tables_view(&crate::db::schema::tables_of(conn).await?);
    let core: Vec<_> = SqliteStore::schemas_on(conn)
        .await?
        .into_iter()
        .filter(|s| s.is_core)
        .collect();
    let held: BTreeSet<String> = core.iter().map(|s| s.envelope.id.clone()).collect();
    let mut completed = core.clone();
    completed.extend(
        get_core_schemas()
            .into_iter()
            .filter(|s| !held.contains(&s.envelope.id)),
    );
    let shipped = schemas_view(&get_core_schemas());
    let held = schemas_view(&core);
    let completed = schemas_view(&completed);
    Ok(MeasuredShape {
        hash: shape_hash(&tables, &held),
        completed_hash: shape_hash(&tables, &completed),
        shipped_hash: shape_hash(&tables, &without_unshipped_declarations(&held, &shipped)),
        shipped_completed_hash: shape_hash(
            &tables,
            &without_unshipped_declarations(&completed, &shipped),
        ),
    })
}

/// The canonical hash of the shape the database behind `store` holds: its
/// tables and its core schemas as stored.
pub async fn hash_of_database(store: &SqliteStore) -> Result<String> {
    let conn = store.read().await?;
    Ok(measure(conn.connection()).await?.hash)
}
