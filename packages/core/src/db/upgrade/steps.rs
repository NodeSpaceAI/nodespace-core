//! The upgrade steps: the only code that carries data from an older built-in
//! shape to a newer one. Step N takes a database at level N-1 to level N, and
//! only the upgrade runner ([`super::upgrade_if_needed`]) runs it.
//!
//! A step runs in its own transaction, which the runner commits after writing
//! the new level and hash as its last write. It is safe to run twice: it sets
//! values, inserts what is missing and deletes what is present, and never
//! increments. It moves only the data its change-log entries name, and leaves
//! seeded content a person edited as theirs. The shape-record gate fails when
//! a `migrate` or `rebuild` change above the floor has no step, or a step names
//! no such change ([`crate::shape_record::change_log::step_problems`]). A step
//! at or below the floor is deleted in the release that raises it.
//!
//! The daemon's upgrade tests run every step against each fixture database in
//! `shape-record/fixtures/`, made by running an earlier release
//! (`bun run upgrade:fixtures`), and the gate fails while step N has no
//! fixture of the newest release below level N
//! ([`crate::shape_record::gate::fixture_problems`]).

use anyhow::{Context, Result};
use futures::future::BoxFuture;

use crate::shape_record::change_log::StepRef;

/// What a step returns when it runs: the number of rows it changed, for the
/// daemon log.
pub type StepFuture<'c> = BoxFuture<'c, Result<u64>>;

/// One upgrade step.
#[derive(Clone, Copy)]
pub struct Step {
    /// The level the step takes a database to, from the level below it.
    pub level: u32,
    /// The ids of the change-log entries the step implements.
    pub entries: &'static [&'static str],
    /// Moves the data, on the connection of the step's transaction.
    pub run: for<'c> fn(&'c libsql::Connection) -> StepFuture<'c>,
}

/// The steps this build carries, by level. Empty while the floor is the
/// build's own level.
pub const STEPS: &[Step] = &[Step {
    level: 3,
    entries: &["skill-replaces-within-scope"],
    run: declare_skill_replacement,
}];

/// The relationships level 3 declares on the core `skill` schema. Opening a
/// database creates only the core schemas it lacks and never rewrites the
/// declarations of one it holds, so only this step gives an existing database
/// the declarations a database created at level 3 is seeded with.
const SKILL_REPLACEMENT_DECLARATIONS: [&str; 2] =
    [crate::models::SKILL_REPLACES, crate::models::SKILL_SCOPE];

/// Level 3: declare `replaces` and `scope` on the stored `skill` schema, as
/// seeding declares them on a new database: one relationship row each, from
/// the schema node, with the declaration as its properties. A declaration
/// already there is left as it is. The schema node's version goes up when a
/// declaration is added, as every write of a schema's declarations does.
fn declare_skill_replacement(conn: &libsql::Connection) -> StepFuture<'_> {
    Box::pin(async move {
        let schema_id = crate::models::SKILL_NODE_TYPE;
        let skill = crate::models::core_schemas::get_core_schemas()
            .into_iter()
            .find(|schema| schema.envelope.id == schema_id)
            .context("this build declares no core skill schema")?;
        let now = chrono::Utc::now().to_rfc3339();
        let mut added = 0;
        for name in SKILL_REPLACEMENT_DECLARATIONS {
            let declaration = skill
                .relationships
                .iter()
                .find(|rel| rel.name == name)
                .with_context(|| format!("the core skill schema declares no '{name}'"))?;
            let out_node = crate::db::sqlite_store::declaration_out_node(schema_id, declaration);
            added += conn
                .execute(
                    "INSERT INTO relationship (id, in_node, out_node, relationship_type, \
                     reverse_relationship_type, properties, version, created_at, modified_at) \
                     SELECT ?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7 \
                     WHERE EXISTS (SELECT 1 FROM node WHERE id = ?2) \
                     AND NOT EXISTS (SELECT 1 FROM relationship \
                                     WHERE in_node = ?2 AND relationship_type = ?4)",
                    libsql::params![
                        uuid::Uuid::new_v4().to_string(),
                        schema_id,
                        out_node,
                        declaration.name.clone(),
                        declaration.reverse_name.clone(),
                        serde_json::to_string(declaration)?,
                        now.clone()
                    ],
                )
                .await
                .with_context(|| format!("Failed to declare '{name}' on the skill schema"))?;
        }
        if added > 0 {
            conn.execute(
                "UPDATE node SET version = version + 1, modified_at = ?2 WHERE id = ?1",
                libsql::params![schema_id, now],
            )
            .await
            .context("Failed to record the skill schema's new declarations")?;
        }
        Ok(added)
    })
}

/// The steps as the shape-record gate checks them.
pub fn step_refs(steps: &[Step]) -> Vec<StepRef> {
    steps
        .iter()
        .map(|s| StepRef {
            level: s.level,
            entries: s.entries.iter().map(|e| e.to_string()).collect(),
        })
        .collect()
}
