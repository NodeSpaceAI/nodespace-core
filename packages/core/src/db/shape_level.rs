//! A database's shape level: which release shape it holds, as a number an open
//! compares with this build's ([Automatic upgrade of a local database]).
//!
//! The shape record gives each release a level: one more than the release
//! before it when that release shipped a `rebuild` or `migrate` change
//! (`shape_record::change_log::level_of_release`). A database records its
//! level and the shape hash it holds in one row of [`TABLE`], written when
//! this build creates the database. Once core schemas are seeded on open, the
//! stored hash is brought up to the shape the database then holds
//! (`refresh_stored_hash`), since an `additive` or `reconcile` change raises
//! no level.
//!
//! The row is bookkeeping, not part of the shape: the table is not in the
//! schema DDL, the shape check neither expects nor reports it, and the shape
//! hash leaves it out. So a database an earlier build created, which has no
//! such row, keeps the shape and the hash it had, and is placed instead by
//! matching its measured shape hash to the release index
//! (`shape_record::embedded_releases`).
//!
//! An open places the database before it writes anything ([`place`]):
//!
//! - a level above this build's was made by a newer release and is refused,
//!   before its hash is compared: this build cannot know a newer shape;
//! - a measured shape that no release made at the stored level means the
//!   database does not hold the shape it records: it is refused as damaged;
//! - a level below this build's floor is refused, naming the releases that
//!   made a database of that shape;
//! - a level between the floor and this build's waits for the upgrade runner,
//!   and until then is left to the shape check, which refuses it;
//! - a level equal to this build's goes on to the shape check;
//! - a database with no stored level whose hash matches neither this build nor
//!   any release goes to the shape check, and is refused as an unknown shape
//!   when the shape check finds no difference of its own to report.
//!
//! The floor is the lowest level this build can upgrade from. No upgrade step
//! exists yet, so it is this build's own level.
//!
//! [Automatic upgrade of a local database]: nodespace://6e478a5a-8a51-461a-b3f8-6d62a99d1de8

use std::fmt;

use anyhow::{Context, Result};

use crate::shape_record::identify::measure;
use crate::shape_record::{embedded_releases, embedded_shape_hash, embedded_shape_level, Release};

/// The table that holds a database's shape level, in one row.
pub const TABLE: &str = "database_shape";

/// The level and hash this build records in a database it creates, in the one
/// row (`id = 1`) of [`TABLE`].
const CREATE_TABLE_SQL: &str = "CREATE TABLE IF NOT EXISTS database_shape (
    id    INTEGER PRIMARY KEY CHECK (id = 1),
    level INTEGER NOT NULL,
    hash  TEXT    NOT NULL
) STRICT";

/// The shape level of a database, and the shape hash that goes with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapeLevel {
    pub level: u32,
    /// The shape hash the database holds at that level.
    pub hash: String,
    /// Whether the database records the level itself. `false` for a database
    /// an earlier build created, placed by its shape hash.
    pub stored: bool,
}

/// The level this build ships.
pub fn build_level() -> Result<u32> {
    embedded_shape_level().context("The embedded shape snapshot records no shape level")
}

/// The shape hash this build ships.
pub fn build_hash() -> Result<String> {
    embedded_shape_hash().context("The embedded shape snapshot records no shape hash")
}

/// The lowest level this build can upgrade a database from. No upgrade step
/// exists yet, so a build opens only its own level.
pub fn floor_level() -> Result<u32> {
    build_level()
}

/// Why a database is refused for its level, before its shape is compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LevelRefusal {
    /// A newer release made it.
    Newer { level: u32, build: u32 },
    /// It is older than this build can upgrade. `releases` names the releases
    /// that made a database of its shape, oldest first; empty when its shape is
    /// not one the index lists.
    BelowFloor {
        level: u32,
        floor: u32,
        releases: Vec<String>,
    },
    /// It records a level its contents do not hold, or a row that cannot be
    /// read.
    Damaged { level: Option<u32>, detail: String },
    /// It records no level, and its shape hash is neither this build's nor
    /// any release's.
    UnknownShape { hash: String },
}

impl fmt::Display for LevelRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LevelRefusal::Newer { level, build } => write!(
                f,
                "this database was made by a newer version of NodeSpace (shape level {level}; \
                 this version is at shape level {build}). It has not been changed: install a \
                 newer release of NodeSpace to open it"
            ),
            LevelRefusal::BelowFloor {
                level,
                floor,
                releases,
            } => {
                write!(
                    f,
                    "this database is at shape level {level}, and this version of NodeSpace \
                     opens databases from shape level {floor} only. It has not been changed: "
                )?;
                match releases.last() {
                    Some(latest) => write!(
                        f,
                        "open it with NodeSpace {latest}, or move it aside and start with a \
                         fresh one"
                    ),
                    None => write!(
                        f,
                        "open it with the release that made it, or move it aside and start \
                         with a fresh one"
                    ),
                }
            }
            LevelRefusal::Damaged { level, detail } => {
                match level {
                    Some(level) => write!(
                        f,
                        "this database records shape level {level}, but its contents do not \
                         have that shape ({detail})"
                    )?,
                    None => write!(f, "this database's shape level cannot be read ({detail})")?,
                }
                write!(
                    f,
                    ". It may be damaged, and it has not been changed: restore it from a \
                     backup, or move it aside and start with a fresh one"
                )
            }
            LevelRefusal::UnknownShape { hash } => write!(
                f,
                "this database holds a shape no release of NodeSpace made (shape {hash}). It \
                 has not been changed: move it aside and start with a fresh one"
            ),
        }
    }
}

/// Where an open places a database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Placement {
    /// It is at this build's level: compare its shape and open it.
    Build(ShapeLevel),
    /// Refused for its level.
    Refused(LevelRefusal),
    /// It records no level and its shape matches no release: the shape check
    /// reports how it differs, and when it finds nothing, it is refused as
    /// [`LevelRefusal::UnknownShape`].
    Unknown(String),
    /// Its shape cannot be read, or it waits for an upgrade this build cannot
    /// run yet: the shape check decides, as for any other shape.
    Undecided,
}

/// Whether `conn`'s database has the [`TABLE`] table.
async fn has_table(conn: &libsql::Connection) -> Result<bool> {
    let mut rows = conn
        .query(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            libsql::params![TABLE],
        )
        .await
        .context("Failed to look for the shape level table")?;
    Ok(rows
        .next()
        .await
        .context("Failed to look for the shape level table")?
        .is_some())
}

/// The level and hash the database on `conn` records: `None` when it records
/// none. Reads only.
pub(crate) async fn stored(conn: &libsql::Connection) -> Result<Option<(u32, String)>> {
    if !has_table(conn).await? {
        return Ok(None);
    }
    let mut rows = conn
        .query("SELECT level, hash FROM database_shape WHERE id = 1", ())
        .await
        .context("Failed to read the stored shape level")?;
    let Some(row) = rows
        .next()
        .await
        .context("Failed to read the stored shape level")?
    else {
        return Ok(None);
    };
    let level: i64 = row
        .get(0)
        .context("Failed to read the stored shape level")?;
    let hash: String = row.get(1).context("Failed to read the stored shape hash")?;
    let level = u32::try_from(level)
        .with_context(|| format!("The stored shape level {level} is not a level"))?;
    Ok(Some((level, hash)))
}

/// Record this build's level and hash in the database on `conn`, which this
/// build has just created. Runs inside the caller's transaction.
pub(crate) async fn record_build_level(conn: &libsql::Connection) -> Result<()> {
    conn.execute(CREATE_TABLE_SQL, ())
        .await
        .context("Failed to create the shape level table")?;
    conn.execute(
        "INSERT INTO database_shape (id, level, hash) VALUES (1, ?1, ?2) \
         ON CONFLICT (id) DO UPDATE SET level = excluded.level, hash = excluded.hash",
        libsql::params![i64::from(build_level()?), build_hash()?],
    )
    .await
    .context("Failed to record the shape level")?;
    Ok(())
}

/// Bring the stored hash of the database on `conn` up to the shape it holds,
/// once seeding has run. An `additive` or `reconcile` change raises no level,
/// and seeding takes it up on open, so the shape a database holds can move on
/// from the one it recorded; an older build of the same level knows only the
/// shapes it shipped, and would otherwise find a shape it never recorded.
/// Writes only to a database that records a level, at this build's level, and
/// only when the hash differs. Returns whether it wrote.
pub(crate) async fn refresh_stored_hash(conn: &libsql::Connection) -> Result<bool> {
    let Some((level, stored_hash)) = stored(conn).await? else {
        return Ok(false);
    };
    if level != build_level()? {
        return Ok(false);
    }
    let Placement::Build(ShapeLevel { hash, .. }) = place(conn).await? else {
        return Ok(false);
    };
    if hash == stored_hash {
        return Ok(false);
    }
    conn.execute(
        "UPDATE database_shape SET hash = ?1 WHERE id = 1",
        libsql::params![hash],
    )
    .await
    .context("Failed to record the shape hash")?;
    Ok(true)
}

/// What an open places a database against: this build's level, floor and
/// hash, and the releases a database without a stored level can match.
#[derive(Debug, Clone)]
pub(crate) struct Ladder<'a> {
    pub build: u32,
    pub floor: u32,
    pub build_hash: String,
    pub releases: &'a [Release],
}

impl Ladder<'static> {
    /// This build's ladder, from the embedded shape record.
    pub(crate) fn of_this_build() -> Result<Self> {
        Ok(Ladder {
            build: build_level()?,
            floor: floor_level()?,
            build_hash: build_hash()?,
            releases: embedded_releases(),
        })
    }
}

/// Place the database on `conn`, which holds at least one schema object, by
/// its level. Reads only.
pub(crate) async fn place(conn: &libsql::Connection) -> Result<Placement> {
    place_with(conn, &Ladder::of_this_build()?).await
}

/// [`place`] against `ladder`.
pub(crate) async fn place_with(
    conn: &libsql::Connection,
    ladder: &Ladder<'_>,
) -> Result<Placement> {
    let Ladder {
        build,
        floor,
        ref build_hash,
        releases,
    } = *ladder;
    let measured = measure(conn).await;
    let stored = match stored(conn).await {
        Ok(stored) => stored,
        Err(e) => {
            return Ok(Placement::Refused(LevelRefusal::Damaged {
                level: None,
                detail: format!("{e:#}"),
            }))
        }
    };
    let (level, hash, is_stored) = match stored {
        Some((level, hash)) => {
            // A newer release's shapes are unknown here, and its contents may
            // not even be readable by this build: its level alone decides.
            if level > build {
                return Ok(Placement::Refused(LevelRefusal::Newer { level, build }));
            }
            let m = match &measured {
                Ok(m) => m,
                Err(e) => {
                    return Ok(Placement::Refused(LevelRefusal::Damaged {
                        level: Some(level),
                        detail: format!("its shape cannot be read: {e:#}"),
                    }))
                }
            };
            // The shapes a database at `level` may hold: the one it was brought
            // to, and any other the shape record knows at that level. An
            // `additive` or `reconcile` change raises no level, and seeding
            // takes it up on open, so the stored hash can be an earlier shape
            // of the same level than the one the database now holds.
            let known_at_level = |h: &str| {
                h == hash
                    || (level == build && h == *build_hash)
                    || releases.iter().any(|r| r.level == level && r.hash == h)
            };
            if !(known_at_level(&m.hash) || known_at_level(&m.completed_hash)) {
                return Ok(Placement::Refused(LevelRefusal::Damaged {
                    level: Some(level),
                    detail: format!(
                        "it holds shape {}, which no release made at that level",
                        m.hash
                    ),
                }));
            }
            let held = if m.is(&hash) { hash } else { m.hash.clone() };
            (level, held, true)
        }
        None => {
            let Ok(measured) = measured else {
                return Ok(Placement::Undecided);
            };
            if measured.is(build_hash) {
                (build, build_hash.clone(), false)
            } else {
                match releases.iter().find(|r| r.hash == measured.hash) {
                    Some(release) => (release.level, measured.hash, false),
                    None => return Ok(Placement::Unknown(measured.hash)),
                }
            }
        }
    };
    Ok(if level > build {
        Placement::Refused(LevelRefusal::Newer { level, build })
    } else if level < floor {
        Placement::Refused(LevelRefusal::BelowFloor {
            level,
            floor,
            releases: releases
                .iter()
                .filter(|r| r.hash == hash)
                .map(|r| r.name.clone())
                .collect(),
        })
    } else if level < build {
        Placement::Undecided
    } else {
        Placement::Build(ShapeLevel {
            level,
            hash,
            stored: is_stored,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn created_database(dir: &tempfile::TempDir) -> libsql::Connection {
        crate::db::ensure_sqlite_vec_registered().await;
        let db = libsql::Builder::new_local(dir.path().join("t.db"))
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        crate::db::schema::create_schema(&conn).await.unwrap();
        conn
    }

    /// A database as an earlier build created it: this build's tables, and no
    /// stored level.
    async fn database_without_a_level(dir: &tempfile::TempDir) -> libsql::Connection {
        let conn = created_database(dir).await;
        conn.execute("DROP TABLE database_shape", ()).await.unwrap();
        conn
    }

    fn release(name: &str, level: u32, hash: &str) -> Release {
        Release {
            name: name.to_string(),
            level,
            hash: hash.to_string(),
        }
    }

    fn ladder<'a>(build: u32, build_hash: &str, releases: &'a [Release]) -> Ladder<'a> {
        Ladder {
            build,
            floor: build,
            build_hash: build_hash.to_string(),
            releases,
        }
    }

    /// A database this build creates records this build's level and hash, and
    /// is placed at it from the stored row.
    #[tokio::test]
    async fn a_created_database_records_the_build_level() {
        let dir = tempfile::tempdir().unwrap();
        let conn = created_database(&dir).await;
        let (build, hash) = (build_level().unwrap(), build_hash().unwrap());
        assert_eq!(stored(&conn).await.unwrap(), Some((build, hash.clone())));
        assert_eq!(
            place(&conn).await.unwrap(),
            Placement::Build(ShapeLevel {
                level: build,
                hash,
                stored: true
            })
        );
    }

    /// A database with no stored level is placed at the level of the release
    /// whose snapshot its shape hash matches: below the floor it is refused,
    /// naming that release, and at the build level it is placed there.
    #[tokio::test]
    async fn a_database_without_a_level_is_placed_by_its_hash() {
        let dir = tempfile::tempdir().unwrap();
        let conn = database_without_a_level(&dir).await;
        let measured = measure(&conn).await.unwrap();

        let older = [release("0.0.1", 1, &measured.hash)];
        assert_eq!(
            place_with(&conn, &ladder(3, "another", &older))
                .await
                .unwrap(),
            Placement::Refused(LevelRefusal::BelowFloor {
                level: 1,
                floor: 3,
                releases: vec!["0.0.1".to_string()],
            })
        );

        let same = [release("0.0.3", 3, &measured.hash)];
        assert_eq!(
            place_with(&conn, &ladder(3, "another", &same))
                .await
                .unwrap(),
            Placement::Build(ShapeLevel {
                level: 3,
                hash: measured.hash.clone(),
                stored: false,
            })
        );

        assert_eq!(
            place_with(&conn, &ladder(3, &measured.completed_hash, &[]))
                .await
                .unwrap(),
            Placement::Build(ShapeLevel {
                level: 3,
                hash: measured.completed_hash.clone(),
                stored: false,
            }),
            "a core type not seeded yet is not a difference"
        );
        assert_eq!(stored(&conn).await.unwrap(), None, "placing writes nothing");
    }

    /// A database whose shape hash matches no release and not this build is
    /// placed as an unknown shape, for the shape check to report or refuse.
    #[tokio::test]
    async fn a_database_of_an_unknown_shape_is_left_to_the_shape_check() {
        let dir = tempfile::tempdir().unwrap();
        let conn = database_without_a_level(&dir).await;
        let other = [release("0.0.1", 1, "not-this-shape")];
        let measured = measure(&conn).await.unwrap();
        assert_eq!(
            place_with(&conn, &ladder(3, "another", &other))
                .await
                .unwrap(),
            Placement::Unknown(measured.hash)
        );
    }

    /// A stored level its contents do not hold is refused as damaged.
    #[tokio::test]
    async fn a_stored_hash_its_contents_do_not_hold_is_damaged() {
        let dir = tempfile::tempdir().unwrap();
        let conn = created_database(&dir).await;
        let build = build_level().unwrap();
        conn.execute("UPDATE database_shape SET hash = 'not-this-shape'", ())
            .await
            .unwrap();
        let placement = place_with(&conn, &ladder(build, "another", &[]))
            .await
            .unwrap();
        assert!(
            matches!(
                &placement,
                Placement::Refused(LevelRefusal::Damaged { level: Some(level), .. })
                    if *level == build
            ),
            "{placement:?}"
        );
    }

    /// A database a newer release made is refused as made by a newer
    /// release, whatever its stored hash: this build cannot know the shapes of
    /// levels above its own, so the hash is not compared.
    #[tokio::test]
    async fn a_newer_level_is_refused_as_newer_before_its_hash_is_compared() {
        let dir = tempfile::tempdir().unwrap();
        let conn = created_database(&dir).await;
        conn.execute(
            "UPDATE database_shape SET level = 4, hash = 'a-newer-shape'",
            (),
        )
        .await
        .unwrap();
        assert_eq!(
            place_with(&conn, &ladder(3, "another", &[])).await.unwrap(),
            Placement::Refused(LevelRefusal::Newer { level: 4, build: 3 })
        );
    }

    /// A database whose stored hash is an earlier shape of its level, as after
    /// an `additive` change that seeding took up, holds a shape known at that
    /// level and is not damaged: this build's own, or a release's.
    #[tokio::test]
    async fn another_shape_known_at_the_stored_level_is_not_damage() {
        let dir = tempfile::tempdir().unwrap();
        let conn = created_database(&dir).await;
        let build = build_level().unwrap();
        let measured = measure(&conn).await.unwrap();
        conn.execute("UPDATE database_shape SET hash = 'an-earlier-shape'", ())
            .await
            .unwrap();
        assert_eq!(
            place_with(&conn, &ladder(build, &measured.completed_hash, &[]))
                .await
                .unwrap(),
            Placement::Build(ShapeLevel {
                level: build,
                hash: measured.hash.clone(),
                stored: true,
            })
        );
        let release_at_level = [release("0.0.9", build, &measured.hash)];
        assert!(matches!(
            place_with(&conn, &ladder(build, "another", &release_at_level))
                .await
                .unwrap(),
            Placement::Build(_)
        ));
        let release_below = [release("0.0.9", build.saturating_sub(1), &measured.hash)];
        assert!(matches!(
            place_with(&conn, &ladder(build, "another", &release_below))
                .await
                .unwrap(),
            Placement::Refused(LevelRefusal::Damaged { .. })
        ));
    }

    /// A stored level above this build's is refused as made by a newer
    /// release, and one below its floor as too old, naming the releases of
    /// that shape.
    #[tokio::test]
    async fn a_stored_level_above_or_below_the_build_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let conn = created_database(&dir).await;
        let hash = build_hash().unwrap();
        let releases = [release("0.0.1", 1, &hash), release("0.0.2", 1, &hash)];

        conn.execute("UPDATE database_shape SET level = 4", ())
            .await
            .unwrap();
        assert_eq!(
            place_with(&conn, &ladder(3, &hash, &releases))
                .await
                .unwrap(),
            Placement::Refused(LevelRefusal::Newer { level: 4, build: 3 })
        );

        conn.execute("UPDATE database_shape SET level = 1", ())
            .await
            .unwrap();
        assert_eq!(
            place_with(&conn, &ladder(3, &hash, &releases))
                .await
                .unwrap(),
            Placement::Refused(LevelRefusal::BelowFloor {
                level: 1,
                floor: 3,
                releases: vec!["0.0.1".to_string(), "0.0.2".to_string()],
            })
        );
    }

    /// Each refusal says what happened and what to do next, and names the
    /// latest release that made a database of that shape.
    #[test]
    fn each_refusal_says_what_to_do() {
        let below = LevelRefusal::BelowFloor {
            level: 1,
            floor: 3,
            releases: vec!["0.0.1".to_string(), "0.0.2".to_string()],
        }
        .to_string();
        assert!(below.contains("open it with NodeSpace 0.0.2"), "{below}");
        let newer = LevelRefusal::Newer { level: 4, build: 3 }.to_string();
        assert!(newer.contains("install a newer release"), "{newer}");
        let damaged = LevelRefusal::Damaged {
            level: Some(3),
            detail: "x".to_string(),
        }
        .to_string();
        assert!(damaged.contains("restore it from a backup"), "{damaged}");
        for message in [below, newer, damaged] {
            assert!(message.contains("has not been changed"), "{message}");
        }
    }
}
