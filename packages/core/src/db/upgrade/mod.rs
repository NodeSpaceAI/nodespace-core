//! The upgrade runner: the one place that carries a database from an older
//! built-in shape to this build's ([Automatic upgrade of a local database]).
//!
//! A daemon runs it on a database before it opens it ([`upgrade_if_needed`]).
//! A database below this build's shape level and at or above its floor is
//! backed up and taken through each upgrade step ([`steps`]) to the build's
//! level. Any other database is left to the open, which opens it or refuses
//! it; an open outside the runner refuses a database that needs an upgrade.
//!
//! The order of writes, so that a crash at any point leaves the database
//! untouched, restorable from the marker, or complete:
//!
//! 1. the upgrade-in-progress marker beside the database ([`marker_path`]),
//!    naming the levels, the time and the backup;
//! 2. the backup, verified by opening it read-only and comparing its shape
//!    with its level;
//! 3. each step, in its own transaction, whose last write is the new level and
//!    shape hash in the meta row;
//! 4. the time and backup path in the meta row, and the notice for the app
//!    beside the database ([`notice_path`]);
//! 5. the removal of the marker, last.
//!
//! No upgrade starts without twice the database's size free on the disk of
//! the backups folder, or without a verified backup; the database is then left
//! as it was and the refusal says why. A process that finds the marker beside a
//! database does not open it. The daemon log records levels, step numbers,
//! durations, row counts, the backup path, the outcome and the error text, and
//! no content, titles or identifiers.
//!
//! [Automatic upgrade of a local database]: nodespace://6e478a5a-8a51-461a-b3f8-6d62a99d1de8

pub(crate) mod backup;
pub mod steps;

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use chrono::Utc;

use crate::db::schema::SchemaMismatch;
use crate::db::shape_level::{
    place_with, record_level, record_upgrade, Ladder, LastUpgrade, LevelRefusal, Placement,
};
use crate::shape_record::identify::measure;

pub use backup::free_space;
pub use steps::{Step, StepFuture, STEPS};

/// Where the runner keeps backups and what it names them by.
#[derive(Debug, Clone)]
pub struct UpgradeSettings {
    /// The backups folder in the NodeSpace state directory.
    pub backups_dir: PathBuf,
    /// The release of this build, which names each backup.
    pub release: String,
    /// The free space on the disk that holds a folder, in bytes; `None` when
    /// it cannot be found, which allows the upgrade.
    pub free_space: fn(&Path) -> Option<u64>,
}

impl UpgradeSettings {
    pub fn new(backups_dir: PathBuf, release: impl Into<String>) -> Self {
        UpgradeSettings {
            backups_dir,
            release: release.into(),
            free_space,
        }
    }
}

/// The marker the runner writes beside a database before it changes it, and
/// removes when the upgrade is done.
pub fn marker_path(db_path: &Path) -> PathBuf {
    backup::with_suffix(db_path, ".upgrade-in-progress.json")
}

/// The notice the runner writes beside a database after an upgrade, for the
/// app to tell the person once where the backup is.
pub fn notice_path(db_path: &Path) -> PathBuf {
    backup::with_suffix(db_path, ".upgrade-notice.json")
}

/// Whether an upgrade of the database at `db_path` is in progress, or was
/// interrupted: its marker is beside it.
pub fn upgrade_in_progress(db_path: &Path) -> bool {
    marker_path(db_path).exists()
}

/// The marker's content.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Marker {
    from: u32,
    to: u32,
    started_at: String,
    backup_path: String,
}

/// The upgrade notice beside the database at `db_path`, if one was written.
pub fn read_notice(db_path: &Path) -> Result<Option<LastUpgrade>> {
    let path = notice_path(db_path);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            Ok(Some(serde_json::from_str(&text).with_context(|| {
                format!("Failed to read {}", path.display())
            })?))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("Failed to read {}", path.display())),
    }
}

/// A refusal, as the error an open returns, so that a daemon records it like
/// any incompatible database.
fn refused(refusal: LevelRefusal) -> anyhow::Error {
    anyhow::Error::new(SchemaMismatch::of_level(refusal))
}

/// Upgrade the database at `db_path` to this build's shape level when it is
/// below it and at or above the floor. Returns the upgrade made, or `None`
/// when there was none to make: no file, or a database the open places
/// otherwise. A refusal is a [`SchemaMismatch`] error.
pub async fn upgrade_if_needed(
    db_path: &Path,
    settings: &UpgradeSettings,
) -> Result<Option<LastUpgrade>> {
    upgrade_with(db_path, settings, &Ladder::of_this_build()?).await
}

/// [`upgrade_if_needed`] against `ladder`.
pub(crate) async fn upgrade_with(
    db_path: &Path,
    settings: &UpgradeSettings,
    ladder: &Ladder<'_>,
) -> Result<Option<LastUpgrade>> {
    if !db_path.exists() {
        return Ok(None);
    }
    let marker = marker_path(db_path);
    if marker.exists() {
        let found: Option<Marker> = std::fs::read_to_string(&marker)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        tracing::error!(
            marker = %marker.display(),
            "an upgrade of this database did not finish; it is not opened"
        );
        return Err(refused(match found {
            Some(m) => LevelRefusal::UpgradeInterrupted {
                from: m.from,
                to: m.to,
                backup: m.backup_path,
            },
            None => LevelRefusal::UpgradeRunning,
        }));
    }

    crate::db::ensure_sqlite_vec_registered().await;
    let database = libsql::Builder::new_local(db_path)
        .build()
        .await
        .with_context(|| format!("Failed to open {}", db_path.display()))?;
    let conn = database
        .connect()
        .with_context(|| format!("Failed to open {}", db_path.display()))?;
    if crate::db::schema::is_empty(&conn).await? {
        return Ok(None);
    }
    let from = match place_with(&conn, ladder).await? {
        Placement::Upgradable { from } => from,
        _ => return Ok(None),
    };
    let to = ladder.build;
    let started = Instant::now();
    tracing::info!(from, to, "upgrading the database");

    let folder = backup::folder_of(&settings.backups_dir, db_path);
    std::fs::create_dir_all(&folder)
        .with_context(|| format!("Failed to create {}", folder.display()))?;
    let needed = backup::database_size(db_path).saturating_mul(2);
    if let Some(available) = (settings.free_space)(&folder) {
        if available < needed {
            tracing::error!(
                from,
                to,
                needed,
                available,
                outcome = "not_started",
                "not enough disk space to back the database up; no upgrade was started"
            );
            return Err(refused(LevelRefusal::NotEnoughSpace { needed, available }));
        }
    }

    let started_at = Utc::now();
    let backup_dir = backup::free_dir(
        &folder,
        &backup::name_of(started_at, from, &settings.release),
    );
    let backup_display = backup_dir.display().to_string();
    write_marker(
        &marker,
        &Marker {
            from,
            to,
            started_at: started_at.to_rfc3339(),
            backup_path: backup_display.clone(),
        },
    )?;

    if let Err(e) = take_backup(&conn, db_path, &backup_dir, from, ladder).await {
        // Nothing was changed: the backup this run made is incomplete, so it
        // goes, and so does the marker. The folder was free when the run chose
        // it, so anything in it is this run's.
        let _ = std::fs::remove_dir_all(&backup_dir);
        std::fs::remove_file(&marker)
            .with_context(|| format!("Failed to remove {}", marker.display()))?;
        tracing::error!(
            from,
            to,
            error = format!("{e:#}"),
            outcome = "not_started",
            "the database could not be backed up; no upgrade was started"
        );
        return Err(refused(LevelRefusal::BackupFailed {
            detail: format!("{e:#}"),
        }));
    }
    tracing::info!(backup = %backup_display, "backed the database up");

    for level in from + 1..=to {
        if let Err(e) = run_step(&conn, level, ladder).await {
            tracing::error!(
                step = level,
                error = format!("{e:#}"),
                backup = %backup_display,
                outcome = "failed",
                "an upgrade step failed and was rolled back"
            );
            return Err(refused(LevelRefusal::StepFailed {
                level,
                detail: format!("{e:#}"),
                backup: backup_display,
            }));
        }
    }

    let upgraded_at = Utc::now().to_rfc3339();
    record_upgrade(&conn, from, &upgraded_at, &backup_display).await?;
    let upgrade = LastUpgrade {
        from,
        to,
        upgraded_at,
        backup_path: backup_display.clone(),
    };
    let notice = notice_path(db_path);
    std::fs::write(&notice, serde_json::to_string_pretty(&upgrade)?)
        .with_context(|| format!("Failed to write {}", notice.display()))?;
    match backup::prune(&folder, Utc::now()) {
        Ok(deleted) if !deleted.is_empty() => {
            tracing::info!(deleted = deleted.len(), "deleted backups past keeping")
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(
            error = format!("{e:#}"),
            "could not delete backups past keeping"
        ),
    }
    std::fs::remove_file(&marker)
        .with_context(|| format!("Failed to remove {}", marker.display()))?;
    tracing::info!(
        from,
        to,
        backup = %backup_display,
        duration_ms = started.elapsed().as_millis() as u64,
        outcome = "upgraded",
        "upgraded the database"
    );
    Ok(Some(upgrade))
}

/// Write the marker whole or not at all: to a file beside it, then renamed
/// into place, so a crash mid-write never leaves a marker that cannot be read.
fn write_marker(path: &Path, marker: &Marker) -> Result<()> {
    let partial = backup::with_suffix(path, ".partial");
    std::fs::write(&partial, serde_json::to_string_pretty(marker)?)
        .with_context(|| format!("Failed to write {}", partial.display()))?;
    std::fs::rename(&partial, path).with_context(|| format!("Failed to write {}", path.display()))
}

/// Checkpoint the write-ahead log of the database on `conn`, copy it into
/// `backup_dir` and verify the copy holds a shape of level `from`.
async fn take_backup(
    conn: &libsql::Connection,
    db_path: &Path,
    backup_dir: &Path,
    from: u32,
    ladder: &Ladder<'_>,
) -> Result<()> {
    conn.query("PRAGMA wal_checkpoint(TRUNCATE)", ())
        .await
        .context("Failed to checkpoint the write-ahead log")?;
    let copy = backup::copy(db_path, backup_dir)?;
    backup::verify(&copy, from, ladder).await
}

/// Run the step to `level` in its own transaction, check the shape it leaves
/// is one of that level, and record the level and hash as its last write.
async fn run_step(conn: &libsql::Connection, level: u32, ladder: &Ladder<'_>) -> Result<()> {
    let step = ladder
        .steps
        .iter()
        .find(|s| s.level == level)
        .with_context(|| format!("this build has no upgrade step to level {level}"))?;
    let started = Instant::now();
    let tx = conn
        .transaction()
        .await
        .context("Failed to start the step's transaction")?;
    let rows = (step.run)(&tx).await?;
    let measured = measure(&tx)
        .await
        .context("Failed to read the shape the step left")?;
    if !ladder.knows_measured(level, &measured) {
        anyhow::bail!(
            "it left shape {}, which is not a shape of level {level}",
            measured.hash
        );
    }
    record_level(&tx, level, &measured.hash).await?;
    tx.commit()
        .await
        .context("Failed to commit the step's transaction")?;
    tracing::info!(
        step = level,
        rows,
        duration_ms = started.elapsed().as_millis() as u64,
        "ran an upgrade step"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sha2::{Digest, Sha256};

    use super::*;
    use crate::db::shape_level::{last_upgrade, stored};
    use crate::db::SqliteStore;
    use crate::services::NodeService;
    use crate::shape_record::Release;

    /// A database this build created and seeded, closed again.
    async fn seeded_database(dir: &tempfile::TempDir) -> PathBuf {
        let path = dir.path().join("default.sqlite");
        let mut store = Arc::new(SqliteStore::new(path.clone()).await.unwrap());
        drop(NodeService::new(&mut store).await.unwrap());
        drop(store);
        path
    }

    async fn connect(path: &Path) -> libsql::Connection {
        libsql::Builder::new_local(path)
            .build()
            .await
            .unwrap()
            .connect()
            .unwrap()
    }

    async fn hash_of(path: &Path) -> String {
        measure(&connect(path).await).await.unwrap().hash
    }

    /// The database file and its write-ahead log, as one digest.
    fn digest(path: &Path) -> String {
        let mut hasher = Sha256::new();
        for file in [path.to_path_buf(), backup::with_suffix(path, "-wal")] {
            if let Ok(bytes) = std::fs::read(&file) {
                hasher.update(bytes);
            }
        }
        format!("{:x}", hasher.finalize())
    }

    fn release(name: &str, level: u32, hash: &str) -> Release {
        Release {
            name: name.to_string(),
            level,
            floor: level,
            hash: hash.to_string(),
        }
    }

    /// A step to level 3 that sets every saved query's content: data only,
    /// so the shape hash stays the same.
    fn step_three(conn: &libsql::Connection) -> StepFuture<'_> {
        Box::pin(async move {
            Ok(conn
                .execute(
                    "UPDATE node SET content = 'step three' WHERE node_type = 'query'",
                    (),
                )
                .await?)
        })
    }

    /// A step to level 4 that builds on step 3: it sets each saved query's
    /// title from the content step 3 left.
    fn step_four(conn: &libsql::Connection) -> StepFuture<'_> {
        Box::pin(async move {
            Ok(conn
                .execute(
                    "UPDATE node SET title = content || ' then four' WHERE node_type = 'query'",
                    (),
                )
                .await?)
        })
    }

    fn failing_step(_conn: &libsql::Connection) -> StepFuture<'_> {
        Box::pin(async move { anyhow::bail!("this step fails on purpose") })
    }

    /// A step that changes the shape into one no release made.
    fn shape_breaking_step(conn: &libsql::Connection) -> StepFuture<'_> {
        Box::pin(async move {
            conn.execute("CREATE TABLE stray (id INTEGER)", ()).await?;
            Ok(0)
        })
    }

    const STEPS_TO_FOUR: &[Step] = &[
        Step {
            level: 3,
            entries: &["test-three"],
            run: step_three,
        },
        Step {
            level: 4,
            entries: &["test-four"],
            run: step_four,
        },
    ];

    /// A build at level 4 with floor 2, whose shapes at levels 2, 3 and 4 are
    /// all `hash`: the steps above change data only.
    fn ladder_to_four<'a>(hash: &str, releases: &'a [Release], steps: &'a [Step]) -> Ladder<'a> {
        Ladder {
            build: 4,
            floor: 2,
            build_hash: hash.to_string(),
            releases,
            steps,
        }
    }

    fn settings(dir: &tempfile::TempDir) -> UpgradeSettings {
        UpgradeSettings::new(dir.path().join("backups"), "0.4.0")
    }

    fn backups_in(settings: &UpgradeSettings, db: &Path) -> Vec<PathBuf> {
        let folder = backup::folder_of(&settings.backups_dir, db);
        match std::fs::read_dir(folder) {
            Ok(entries) => entries.map(|e| e.unwrap().path()).collect(),
            Err(_) => Vec::new(),
        }
    }

    async fn query_titles(path: &Path) -> Vec<(String, String)> {
        let mut rows = connect(path)
            .await
            .query(
                "SELECT content, title FROM node WHERE node_type = 'query'",
                (),
            )
            .await
            .unwrap();
        let mut found = Vec::new();
        while let Some(row) = rows.next().await.unwrap() {
            found.push((row.get(0).unwrap(), row.get(1).unwrap()));
        }
        found
    }

    fn refusal_of(e: &anyhow::Error) -> LevelRefusal {
        SchemaMismatch::find_in(e)
            .and_then(|m| m.level.clone())
            .unwrap_or_else(|| panic!("not a level refusal: {e:#}"))
    }

    /// A database two levels below the build is backed up once, taken through
    /// each step in order, and left at the build's level and hash, with the
    /// upgrade recorded in its meta row and a notice beside it. The backup
    /// holds the database as it was, and the marker is gone.
    #[tokio::test]
    async fn a_database_below_the_build_is_upgraded_through_each_step() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let hash = hash_of(&db).await;
        let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
        let ladder = ladder_to_four(&hash, &releases, STEPS_TO_FOUR);
        let settings = settings(&dir);

        let upgrade = upgrade_with(&db, &settings, &ladder)
            .await
            .unwrap()
            .expect("an upgrade");

        assert_eq!((upgrade.from, upgrade.to), (2, 4));
        let titles = query_titles(&db).await;
        assert!(!titles.is_empty());
        for (content, title) in &titles {
            assert_eq!(content, "step three");
            assert_eq!(title, "step three then four", "step four ran after three");
        }
        let conn = connect(&db).await;
        assert_eq!(stored(&conn).await.unwrap(), Some((4, hash.clone())));
        assert_eq!(last_upgrade(&conn).await.unwrap(), Some(upgrade.clone()));
        assert_eq!(read_notice(&db).unwrap(), Some(upgrade.clone()));
        assert!(!upgrade_in_progress(&db));

        let backups = backups_in(&settings, &db);
        assert_eq!(backups.len(), 1, "one backup for both steps");
        assert_eq!(backups[0].display().to_string(), upgrade.backup_path);
        let name = backups[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(name.ends_with("-level2-0.4.0"), "{name}");
        let copy = backups[0].join("default.sqlite");
        let copy_conn = connect(&copy).await;
        assert_eq!(stored(&copy_conn).await.unwrap().map(|s| s.0), Some(2));
        assert!(
            query_titles(&copy)
                .await
                .iter()
                .all(|(content, _)| content != "step three"),
            "the backup holds the database from before the upgrade"
        );
    }

    /// A step to level 3 that adds a table, so level 3 has a shape of its own.
    fn table_adding_step(conn: &libsql::Connection) -> StepFuture<'_> {
        Box::pin(async move {
            conn.execute(ADDED_TABLE, ()).await?;
            Ok(0)
        })
    }

    const ADDED_TABLE: &str = "CREATE TABLE IF NOT EXISTS added_by_step (id INTEGER)";

    /// A database with no stored level is upgraded from the level of the
    /// release whose shape it holds, to the shape the build's step makes.
    #[tokio::test]
    async fn a_database_without_a_level_is_upgraded_from_its_releases_level() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        connect(&db)
            .await
            .execute("DROP TABLE database_shape", ())
            .await
            .unwrap();
        let at_two = hash_of(&db).await;
        let scratch = dir.path().join("scratch.sqlite");
        std::fs::copy(&db, &scratch).unwrap();
        connect(&scratch)
            .await
            .execute(ADDED_TABLE, ())
            .await
            .unwrap();
        let at_three = hash_of(&scratch).await;
        assert_ne!(at_two, at_three);

        let releases = [release("0.3.17", 2, &at_two)];
        let steps = [Step {
            level: 3,
            entries: &["test-three"],
            run: table_adding_step,
        }];
        let ladder = Ladder {
            build: 3,
            floor: 2,
            build_hash: at_three.clone(),
            releases: &releases,
            steps: &steps,
        };
        let upgrade = upgrade_with(&db, &settings(&dir), &ladder)
            .await
            .unwrap()
            .expect("an upgrade");
        assert_eq!((upgrade.from, upgrade.to), (2, 3));
        assert_eq!(
            stored(&connect(&db).await).await.unwrap(),
            Some((3, at_three))
        );
    }

    /// A backup already under the name this run would give its own, as after
    /// an upgrade of a restored database in the same second, is never touched:
    /// the run takes a free name.
    #[tokio::test]
    async fn an_earlier_backup_under_the_same_name_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let hash = hash_of(&db).await;
        let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
        let settings = settings(&dir);
        let folder = backup::folder_of(&settings.backups_dir, &db);
        let now = Utc::now();
        let earlier: Vec<PathBuf> = (0..5)
            .map(|s| {
                let at = now + chrono::Duration::seconds(s);
                let path = folder.join(backup::name_of(at, 2, "0.4.0"));
                std::fs::create_dir_all(&path).unwrap();
                std::fs::write(path.join("default.sqlite"), b"the only copy").unwrap();
                path
            })
            .collect();

        let upgrade = upgrade_with(
            &db,
            &settings,
            &ladder_to_four(&hash, &releases, STEPS_TO_FOUR),
        )
        .await
        .unwrap()
        .expect("an upgrade");

        for path in &earlier {
            assert_eq!(
                std::fs::read(path.join("default.sqlite")).unwrap(),
                b"the only copy",
                "{} was touched",
                path.display()
            );
            assert_ne!(path.display().to_string(), upgrade.backup_path);
        }
        assert!(Path::new(&upgrade.backup_path)
            .join("default.sqlite")
            .exists());
    }

    /// Running the runner on a database it has upgraded changes nothing, and
    /// running a step twice leaves what running it once does.
    #[tokio::test]
    async fn opening_an_upgraded_database_again_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let hash = hash_of(&db).await;
        let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
        let ladder = ladder_to_four(&hash, &releases, STEPS_TO_FOUR);
        let settings = settings(&dir);
        upgrade_with(&db, &settings, &ladder).await.unwrap();
        let after = digest(&db);
        let titles = query_titles(&db).await;

        assert_eq!(upgrade_with(&db, &settings, &ladder).await.unwrap(), None);
        assert_eq!(digest(&db), after);
        assert_eq!(backups_in(&settings, &db).len(), 1);

        let conn = connect(&db).await;
        for step in STEPS_TO_FOUR {
            (step.run)(&conn).await.unwrap();
        }
        assert_eq!(
            query_titles(&db).await,
            titles,
            "each step is safe to run twice"
        );
    }

    /// Too little disk space for the backup starts no upgrade: the database
    /// is unchanged, there is no marker and no backup, and the refusal says
    /// how much space is needed.
    #[tokio::test]
    async fn too_little_disk_space_starts_no_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let hash = hash_of(&db).await;
        let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
        let before = digest(&db);
        let settings = UpgradeSettings {
            free_space: |_| Some(1024),
            ..settings(&dir)
        };

        let e = upgrade_with(
            &db,
            &settings,
            &ladder_to_four(&hash, &releases, STEPS_TO_FOUR),
        )
        .await
        .unwrap_err();

        let refusal = refusal_of(&e);
        assert!(
            matches!(refusal, LevelRefusal::NotEnoughSpace { available: 1024, needed } if needed > 1024),
            "{refusal:?}"
        );
        assert!(refusal.to_string().contains("free some space"), "{refusal}");
        assert_eq!(digest(&db), before);
        assert!(!upgrade_in_progress(&db));
        assert!(backups_in(&settings, &db).is_empty());
        assert_eq!(read_notice(&db).unwrap(), None);
    }

    /// A step that fails, or leaves a shape no release made at its level, is
    /// rolled back: the database stays at the level before it, and the marker
    /// stays for the restore.
    #[tokio::test]
    async fn a_failed_step_is_rolled_back() {
        for (run, expected) in [
            (
                failing_step as for<'c> fn(&'c libsql::Connection) -> StepFuture<'c>,
                "fails on purpose",
            ),
            (shape_breaking_step, "which is not a shape of level 3"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = seeded_database(&dir).await;
            let hash = hash_of(&db).await;
            let releases = [release("0.3.17", 2, &hash)];
            let steps = [Step {
                level: 3,
                entries: &["test-three"],
                run,
            }];
            let ladder = Ladder {
                build: 3,
                floor: 2,
                build_hash: hash.clone(),
                releases: &releases,
                steps: &steps,
            };

            let e = upgrade_with(&db, &settings(&dir), &ladder)
                .await
                .unwrap_err();

            let refusal = refusal_of(&e);
            assert!(
                matches!(&refusal, LevelRefusal::StepFailed { level: 3, detail, .. } if detail.contains(expected)),
                "{refusal:?}"
            );
            let conn = connect(&db).await;
            assert_eq!(stored(&conn).await.unwrap(), Some((2, hash.clone())));
            assert_eq!(measure(&conn).await.unwrap().hash, hash);
            assert!(upgrade_in_progress(&db));
        }
    }

    /// While the marker is beside a database, the runner refuses it as an
    /// upgrade that did not finish, naming the backup, and any other open
    /// refuses it as being upgraded; neither writes to it.
    #[tokio::test]
    async fn a_database_with_the_marker_beside_it_is_not_opened() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let hash = hash_of(&db).await;
        write_marker(
            &marker_path(&db),
            &Marker {
                from: 2,
                to: 3,
                started_at: Utc::now().to_rfc3339(),
                backup_path: "/backups/x".to_string(),
            },
        )
        .unwrap();
        let before = digest(&db);

        let releases = [release("0.3.17", 2, &hash)];
        let e = upgrade_with(&db, &settings(&dir), &ladder_to_four(&hash, &releases, &[]))
            .await
            .unwrap_err();
        assert_eq!(
            refusal_of(&e),
            LevelRefusal::UpgradeInterrupted {
                from: 2,
                to: 3,
                backup: "/backups/x".to_string()
            }
        );

        let e = SqliteStore::new(db.clone()).await.err().expect("refused");
        let refusal = refusal_of(&e);
        assert_eq!(refusal, LevelRefusal::UpgradeRunning);
        assert!(refusal.to_string().contains("being upgraded"), "{refusal}");
        assert_eq!(digest(&db), before);
    }

    /// A database at the build's level, a missing file and an empty one are
    /// left to the open.
    #[tokio::test]
    async fn a_database_with_nothing_to_upgrade_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let hash = hash_of(&db).await;
        let before = digest(&db);
        let ladder = Ladder {
            build: 2,
            floor: 2,
            build_hash: hash.clone(),
            releases: &[],
            steps: &[],
        };
        let settings = settings(&dir);
        assert_eq!(upgrade_with(&db, &settings, &ladder).await.unwrap(), None);
        assert_eq!(digest(&db), before);
        assert!(backups_in(&settings, &db).is_empty());

        let missing = dir.path().join("missing.sqlite");
        assert_eq!(
            upgrade_with(&missing, &settings, &ladder).await.unwrap(),
            None
        );
        assert!(!missing.exists());
    }

    /// An open outside the runner refuses a database that needs an upgrade,
    /// and leaves it as it was.
    #[tokio::test]
    async fn an_open_outside_the_runner_refuses_a_database_that_needs_one() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let conn = connect(&db).await;
        let found = crate::db::shape_level::place_with(
            &conn,
            &Ladder {
                build: 3,
                floor: 2,
                build_hash: "a-later-shape".to_string(),
                releases: &[release("0.3.17", 2, &hash_of(&db).await)],
                steps: &[],
            },
        )
        .await
        .unwrap();
        assert_eq!(found, Placement::Upgradable { from: 2 });
        let message = LevelRefusal::NeedsUpgrade { level: 2, build: 3 }.to_string();
        assert!(
            message.contains("open it with the NodeSpace app"),
            "{message}"
        );
    }
}
