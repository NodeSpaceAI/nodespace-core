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

use super::snapshot::{schemas_view, shape_hash, tables_view};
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
}

impl MeasuredShape {
    /// Whether `hash` is this database's shape, either way it is measured.
    pub fn is(&self, hash: &str) -> bool {
        self.hash == hash || self.completed_hash == hash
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
    Ok(MeasuredShape {
        hash: shape_hash(&tables, &schemas_view(&core)),
        completed_hash: shape_hash(&tables, &schemas_view(&completed)),
    })
}

/// The canonical hash of the shape the database behind `store` holds: its
/// tables and its core schemas as stored.
pub async fn hash_of_database(store: &SqliteStore) -> Result<String> {
    let conn = store.read().await?;
    Ok(measure(conn.connection()).await?.hash)
}
