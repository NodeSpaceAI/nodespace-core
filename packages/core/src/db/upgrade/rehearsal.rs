//! An upgrade rehearsal, for the tests that upgrade a fixture database through
//! a running daemon: a development build run with [`VARIABLE`] set acts as a
//! build two shape levels above its own, with the same shape, and carries two
//! rehearsal steps to those levels. A release build has no rehearsal: the
//! variable is read only when `debug_assertions` are on.
//!
//! The first rehearsal step appends [`MARK`] to the content of every text node,
//! so an upgrade is seen in the data, and its undoing after a restore too. The
//! second does what the variable names:
//!
//! - `upgrade`: nothing, and the upgrade completes;
//! - `fail-step`: fails, as a step that fails on purpose;
//! - `wait-in-step`: logs [`WAITING`] and waits forever, for the test to kill
//!   the daemon in the middle of the step;
//! - `no-space`: nothing, and the runner finds 1024 bytes free, too little for
//!   the backup.
//!
//! The fixtures and their tests are described in `scripts/upgrade-fixtures.ts`.

use std::path::Path;
use std::sync::OnceLock;

use anyhow::Result;

use super::steps::{Step, StepFuture};
use crate::models::CoreNodeType;
use crate::shape_record::Release;

/// The variable that starts a rehearsal in a development build.
pub const VARIABLE: &str = "NODESPACE_DEV_UPGRADE_REHEARSAL";

/// What the first rehearsal step appends to the content of each text node.
pub const MARK: &str = " (rehearsed)";

/// The daemon log line the second step writes before it waits to be killed.
pub const WAITING: &str = "the rehearsal step waits to be killed";

/// How many levels a rehearsal adds above the build's own.
pub const LEVELS: u32 = 2;

/// What the second rehearsal step does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rehearsal {
    Upgrade,
    FailStep,
    WaitInStep,
    NoSpace,
}

impl Rehearsal {
    #[cfg(debug_assertions)]
    fn parse(value: &str) -> Option<Self> {
        match value {
            "upgrade" => Some(Rehearsal::Upgrade),
            "fail-step" => Some(Rehearsal::FailStep),
            "wait-in-step" => Some(Rehearsal::WaitInStep),
            "no-space" => Some(Rehearsal::NoSpace),
            _ => None,
        }
    }
}

/// The rehearsal this process runs, if any: always `None` in a release build.
pub fn active() -> Option<Rehearsal> {
    #[cfg(debug_assertions)]
    {
        static ACTIVE: OnceLock<Option<Rehearsal>> = OnceLock::new();
        *ACTIVE.get_or_init(|| {
            let rehearsal = std::env::var(VARIABLE)
                .ok()
                .and_then(|v| Rehearsal::parse(&v));
            if let Some(rehearsal) = rehearsal {
                tracing::warn!(
                    ?rehearsal,
                    "{VARIABLE} is set: this development build rehearses an upgrade two levels \
                     above its own"
                );
            }
            rehearsal
        })
    }
    #[cfg(not(debug_assertions))]
    {
        None
    }
}

/// The levels the rehearsal adds to the build's: [`LEVELS`] while one runs.
pub(crate) fn extra_levels() -> u32 {
    if active().is_some() {
        LEVELS
    } else {
        0
    }
}

/// The releases of the build, and, while a rehearsal runs, one at the build's
/// own level and one at the level between it and the rehearsal's, both with
/// the build's shape: the shapes the build's last real step and the first
/// rehearsal step leave.
pub(crate) fn releases(
    embedded: &'static [Release],
    level: u32,
    floor: u32,
    hash: &str,
) -> &'static [Release] {
    if active().is_none() {
        return embedded;
    }
    static RELEASES: OnceLock<Vec<Release>> = OnceLock::new();
    RELEASES.get_or_init(|| {
        let mut releases = embedded.to_vec();
        releases.extend([level, level + 1].map(|level| Release {
            name: "rehearsal".to_string(),
            level,
            floor,
            hash: hash.to_string(),
        }));
        releases
    })
}

/// The steps of the build, and, while a rehearsal runs, the two rehearsal
/// steps above `level`, the build's own.
pub(crate) fn steps(real: &'static [Step], level: u32) -> &'static [Step] {
    let Some(rehearsal) = active() else {
        return real;
    };
    static STEPS: OnceLock<Vec<Step>> = OnceLock::new();
    STEPS.get_or_init(|| {
        let mut steps = real.to_vec();
        steps.push(Step {
            level: level + 1,
            entries: &["rehearsal"],
            run: mark_text,
        });
        steps.push(Step {
            level: level + 2,
            entries: &["rehearsal"],
            run: match rehearsal {
                Rehearsal::Upgrade | Rehearsal::NoSpace => nothing,
                Rehearsal::FailStep => fail,
                Rehearsal::WaitInStep => wait_to_be_killed,
            },
        });
        steps
    })
}

/// The free space the runner finds: 1024 bytes in a `no-space` rehearsal.
pub(crate) fn free_space(real: fn(&Path) -> Option<u64>) -> fn(&Path) -> Option<u64> {
    if active() == Some(Rehearsal::NoSpace) {
        |_| Some(1024)
    } else {
        real
    }
}

fn mark_text(conn: &libsql::Connection) -> StepFuture<'_> {
    Box::pin(async move {
        // Exactly text: the tests read back the nodes a release wrote as text.
        let text = crate::db::schema::is_exactly_sql("node_type", CoreNodeType::Text);
        let rows = conn
            .execute(
                &format!(
                    "UPDATE node SET content = content || ?1 \
                     WHERE {text} AND substr(content, -length(?1)) <> ?1"
                ),
                libsql::params![MARK],
            )
            .await?;
        Ok(rows)
    })
}

fn nothing(_conn: &libsql::Connection) -> StepFuture<'_> {
    Box::pin(async move { Ok(0) })
}

fn fail(_conn: &libsql::Connection) -> StepFuture<'_> {
    Box::pin(
        async move { Result::<u64>::Err(anyhow::anyhow!("the rehearsal step fails on purpose")) },
    )
}

fn wait_to_be_killed(_conn: &libsql::Connection) -> StepFuture<'_> {
    Box::pin(async move {
        tracing::info!("{WAITING}");
        std::future::pending::<Result<u64>>().await
    })
}
