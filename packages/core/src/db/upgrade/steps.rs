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

use anyhow::Result;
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
pub const STEPS: &[Step] = &[];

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
