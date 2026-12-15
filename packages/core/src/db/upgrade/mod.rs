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
//! as it was. A step that fails is rolled back, and the backup is put back over
//! the database, so the steps before it are undone too. When the runner finds
//! the marker, because the process was killed or the disk filled, it puts the
//! verified backup back, checks the shape hash from before, and removes the
//! marker; with no verified backup the database was never changed. A process
//! other than the runner that finds the marker does not open the database.
//!
//! Each failure is recorded beside the database ([`failure_path`], an
//! `UpgradeFailure` with the reason, levels, hashes, step and error, and no
//! content) and returned as a refusal, which a daemon records for the app and
//! stops on cleanly. The runner tries again on its own once, after the first
//! interrupted run only; any other failure waits until the person asks for a
//! retry ([`request_retry`]), which removes the record. The daemon log records levels, step numbers,
//! durations, row counts, the backup path, the outcome and the error text, and
//! no content, titles or identifiers.
//!
//! [Automatic upgrade of a local database]: nodespace://6e478a5a-8a51-461a-b3f8-6d62a99d1de8

pub(crate) mod backup;
pub mod rehearsal;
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
use nodespace_types::{
    DatabaseUpgrading, UpgradeFailure, UpgradeFailureReason, UPGRADE_FAILURE_SUFFIX,
    UPGRADE_IN_PROGRESS_SUFFIX,
};

pub use backup::{free_space, Backup, KEEP_DAYS};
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
    /// The folder where the runner records each upgrade while it runs, a
    /// [`DatabaseUpgrading`] in a file of its own per database
    /// ([`progress_record_path`]), so the app can say that one is running;
    /// `None` records nothing.
    pub progress_dir: Option<PathBuf>,
}

impl UpgradeSettings {
    pub fn new(backups_dir: PathBuf, release: impl Into<String>) -> Self {
        UpgradeSettings {
            backups_dir,
            release: release.into(),
            free_space: rehearsal::free_space(free_space),
            progress_dir: None,
        }
    }

    /// These settings, recording each running upgrade in the folder `dir`.
    pub fn recording_progress_in(mut self, dir: PathBuf) -> Self {
        self.progress_dir = Some(dir);
        self
    }
}

/// The file in the folder `progress_dir` where the runner records a running
/// upgrade of the database at `db_path`: one per database, named like its
/// backups folder, so upgrades of two databases never share one.
pub fn progress_record_path(progress_dir: &Path, db_path: &Path) -> PathBuf {
    backup::with_suffix(&backup::folder_of(progress_dir, db_path), ".json")
}

/// The record of a running upgrade, removed when the upgrade ends, whatever
/// its outcome.
struct ProgressRecord(PathBuf);

impl ProgressRecord {
    fn write(path: &Path, upgrading: &DatabaseUpgrading) -> Option<Self> {
        let written = serde_json::to_string_pretty(upgrading)
            .map_err(anyhow::Error::from)
            .and_then(|text| {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)
                        .with_context(|| format!("Failed to create {}", dir.display()))?;
                }
                write_whole(path, &text)
            });
        match written {
            Ok(()) => Some(ProgressRecord(path.to_path_buf())),
            Err(e) => {
                // Only the app's progress line is lost.
                tracing::warn!(
                    error = format!("{e:#}"),
                    "could not record the running upgrade"
                );
                None
            }
        }
    }
}

impl Drop for ProgressRecord {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Remove a record of a running upgrade of the database at `db_path` that a
/// killed process left behind. Opens of one database are serialized, so no
/// other run is recording it now.
fn clear_stale_progress(progress_dir: &Path, db_path: &Path) {
    let _ = std::fs::remove_file(progress_record_path(progress_dir, db_path));
}

/// The marker the runner writes beside a database before it changes it, and
/// removes when the upgrade is done.
pub fn marker_path(db_path: &Path) -> PathBuf {
    backup::with_suffix(db_path, UPGRADE_IN_PROGRESS_SUFFIX)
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
    /// The shape hash the database held before the upgrade, which a restored
    /// database must hold again.
    hash_before: String,
    /// Whether the backup was made and verified. Until it is, the database
    /// has not been changed, so there is nothing to restore.
    backup_verified: bool,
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

/// The upgrade notice beside the database at `db_path`, removed as it is read,
/// so the person is told once.
pub fn take_notice(db_path: &Path) -> Result<Option<LastUpgrade>> {
    let notice = read_notice(db_path)?;
    if notice.is_some() {
        let path = notice_path(db_path);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("Failed to remove {}", path.display()))
            }
        }
    }
    Ok(notice)
}

/// The folder that holds the backups of the database at `db_path`, under the
/// backups folder `backups_dir`.
pub fn backups_folder(backups_dir: &Path, db_path: &Path) -> PathBuf {
    backup::folder_of(backups_dir, db_path)
}

/// The backups of the database at `db_path`, newest first.
pub fn list_backups(backups_dir: &Path, db_path: &Path) -> Result<Vec<Backup>> {
    backup::list(&backup::folder_of(backups_dir, db_path))
}

/// Delete the backup named `name` of the database at `db_path`. The newest
/// backup, the copy from before the latest upgrade, is never deleted, and no
/// backup is while an upgrade of the database is running or did not finish.
/// Returns the folder deleted.
pub fn delete_backup(backups_dir: &Path, db_path: &Path, name: &str) -> Result<PathBuf> {
    if upgrade_in_progress(db_path) {
        anyhow::bail!("an upgrade of the database is running or did not finish");
    }
    backup::delete(&backup::folder_of(backups_dir, db_path), name)
}

/// The record beside a database of an upgrade that did not finish.
pub fn failure_path(db_path: &Path) -> PathBuf {
    backup::with_suffix(db_path, UPGRADE_FAILURE_SUFFIX)
}

/// The record of an upgrade of the database at `db_path` that did not finish,
/// if there is one.
pub fn read_failure(db_path: &Path) -> Result<Option<UpgradeFailure>> {
    let path = failure_path(db_path);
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

/// The person's request to try an upgrade that did not finish again: removes
/// its record, so the next open runs the upgrade.
pub fn request_retry(db_path: &Path) -> Result<()> {
    let path = failure_path(db_path);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("Failed to remove {}", path.display())),
    }
}

/// Write `content` to `path` whole or not at all: to a file beside it, then
/// renamed into place.
fn write_whole(path: &Path, content: &str) -> Result<()> {
    let partial = backup::with_suffix(path, ".partial");
    std::fs::write(&partial, content)
        .with_context(|| format!("Failed to write {}", partial.display()))?;
    std::fs::rename(&partial, path).with_context(|| format!("Failed to write {}", path.display()))
}

/// Record `failure` beside the database, log it and return it as a refusal.
fn failed(db_path: &Path, failure: UpgradeFailure) -> anyhow::Error {
    tracing::error!(
        from = failure.from_level,
        to = failure.to_level,
        step = failure.step,
        reason = ?failure.reason,
        error = %failure.error,
        backup = failure.backup_path.as_deref().unwrap_or(""),
        interruptions = failure.interruptions,
        outcome = "failed",
        "the database upgrade did not finish"
    );
    record_failure(db_path, &failure);
    refused(LevelRefusal::UpgradeFailed(failure))
}

/// Write `failure` beside the database, whole.
fn record_failure(db_path: &Path, failure: &UpgradeFailure) {
    let written = serde_json::to_string_pretty(failure)
        .map_err(anyhow::Error::from)
        .and_then(|text| write_whole(&failure_path(db_path), &text));
    if let Err(e) = written {
        tracing::error!(
            error = format!("{e:#}"),
            "could not record the failed upgrade"
        );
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

/// What a failure starts from: the levels, the hash before and the run's
/// interruptions so far.
struct Attempt<'a> {
    from: u32,
    to: u32,
    hash_before: Option<String>,
    hash_target: &'a str,
    interruptions: u32,
}

impl Attempt<'_> {
    fn failure(
        &self,
        reason: UpgradeFailureReason,
        step: Option<u32>,
        error: String,
        backup_path: Option<String>,
    ) -> UpgradeFailure {
        UpgradeFailure {
            reason,
            from_level: self.from,
            to_level: self.to,
            step,
            hash_before: self.hash_before.clone(),
            hash_target: self.hash_target.to_string(),
            error,
            backup_path,
            interruptions: self.interruptions,
            failed_at: Utc::now().to_rfc3339(),
        }
    }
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
    if let Some(progress_dir) = &settings.progress_dir {
        clear_stale_progress(progress_dir, db_path);
    }
    let previous = read_failure(db_path)?;
    let marker = marker_path(db_path);
    let interruptions = if marker.exists() {
        // The run that wrote the marker did not finish: put the database back
        // as it was before it, then decide whether to try once more.
        let Some(found) = std::fs::read_to_string(&marker)
            .ok()
            .and_then(|t| serde_json::from_str::<Marker>(&t).ok())
        else {
            return Err(refused(LevelRefusal::UpgradeRunning));
        };
        let attempt = Attempt {
            from: found.from,
            to: found.to,
            hash_before: Some(found.hash_before.clone()),
            hash_target: &ladder.build_hash,
            interruptions: previous
                .as_ref()
                .filter(|f| f.reason == UpgradeFailureReason::Interrupted)
                .map_or(0, |f| f.interruptions)
                + 1,
        };
        let backup = found.backup_verified.then(|| found.backup_path.clone());
        // What the database waits on once it is restored, decided and recorded
        // before it is touched, so a kill during the restore keeps it. A
        // failure recorded earlier stays that failure: one whose restore
        // failed goes back to the step that failed, or the interruption.
        let (resolved, retry) = match previous {
            Some(f) if f.reason != UpgradeFailureReason::Interrupted => {
                let reason = match f.reason {
                    UpgradeFailureReason::RestoreFailed if f.step.is_some() => {
                        UpgradeFailureReason::StepFailed
                    }
                    UpgradeFailureReason::RestoreFailed => UpgradeFailureReason::Interrupted,
                    other => other,
                };
                let carried = UpgradeFailure {
                    reason,
                    backup_path: backup.clone().or(f.backup_path.clone()),
                    ..f
                };
                // A first interruption whose restore failed still has its one
                // retry, taken now that the backup is back.
                let retry =
                    reason == UpgradeFailureReason::Interrupted && carried.interruptions == 1;
                (carried, retry)
            }
            _ => (
                attempt.failure(
                    UpgradeFailureReason::Interrupted,
                    None,
                    "the upgrade stopped before it finished".to_string(),
                    backup,
                ),
                attempt.interruptions == 1,
            ),
        };
        record_failure(db_path, &resolved);
        if let Err(e) = recover(db_path, &found).await {
            // The marker stays: the database is not to be opened until the
            // backup is back.
            return Err(failed(
                db_path,
                UpgradeFailure {
                    reason: UpgradeFailureReason::RestoreFailed,
                    error: format!(
                        "{}; then the backup could not be put back: {e:#}",
                        resolved.error
                    ),
                    backup_path: Some(found.backup_path),
                    failed_at: Utc::now().to_rfc3339(),
                    ..resolved
                },
            ));
        }
        if !retry {
            return Err(failed(db_path, resolved));
        }
        tracing::info!("retrying the interrupted upgrade once");
        resolved.interruptions
    } else {
        match &previous {
            // A retry after one interruption is still the runner's own.
            Some(f) if f.reason == UpgradeFailureReason::Interrupted && f.interruptions == 1 => 1,
            // Any other failure waits for the person to ask for a retry.
            Some(f) => return Err(refused(LevelRefusal::UpgradeFailed(f.clone()))),
            None => 0,
        }
    };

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
        _ => {
            // Nothing to upgrade: a record of an earlier attempt no longer
            // applies.
            request_retry(db_path)?;
            return Ok(None);
        }
    };
    let to = ladder.build;
    let hash_before = measure(&conn)
        .await
        .context("Failed to read the database's shape")?
        .hash;
    let attempt = Attempt {
        from,
        to,
        hash_before: Some(hash_before.clone()),
        hash_target: &ladder.build_hash,
        interruptions,
    };
    let started = Instant::now();
    tracing::info!(from, to, "upgrading the database");

    let folder = backup::folder_of(&settings.backups_dir, db_path);
    std::fs::create_dir_all(&folder)
        .with_context(|| format!("Failed to create {}", folder.display()))?;
    let needed = backup::database_size(db_path).saturating_mul(2);
    if let Some(available) = (settings.free_space)(&folder) {
        if available < needed {
            return Err(failed(
                db_path,
                attempt.failure(
                    UpgradeFailureReason::NotEnoughSpace,
                    None,
                    format!("{needed} bytes needed, {available} available"),
                    None,
                ),
            ));
        }
    }

    let started_at = Utc::now();
    let backup_dir = backup::free_dir(
        &folder,
        &backup::name_of(started_at, from, &settings.release),
    );
    let backup_display = backup_dir.display().to_string();
    let mut marker_content = Marker {
        from,
        to,
        started_at: started_at.to_rfc3339(),
        backup_path: backup_display.clone(),
        hash_before,
        backup_verified: false,
    };
    let _progress = settings.progress_dir.as_deref().and_then(|dir| {
        ProgressRecord::write(
            &progress_record_path(dir, db_path),
            &DatabaseUpgrading {
                database_path: db_path.display().to_string(),
                from_level: from,
                to_level: to,
                started_at: started_at.to_rfc3339(),
            },
        )
    });
    write_marker(&marker, &marker_content)?;

    if let Err(e) = take_backup(&conn, db_path, &backup_dir, from, ladder).await {
        // Nothing was changed: the backup this run made is incomplete, so it
        // goes, and so does the marker. The folder was free when the run chose
        // it, so anything in it is this run's.
        let _ = std::fs::remove_dir_all(&backup_dir);
        std::fs::remove_file(&marker)
            .with_context(|| format!("Failed to remove {}", marker.display()))?;
        return Err(failed(
            db_path,
            attempt.failure(
                UpgradeFailureReason::BackupFailed,
                None,
                format!("{e:#}"),
                None,
            ),
        ));
    }
    marker_content.backup_verified = true;
    write_marker(&marker, &marker_content)?;
    tracing::info!(backup = %backup_display, "backed the database up");

    for level in from + 1..=to {
        if let Err(e) = run_step(&conn, level, ladder).await {
            // The step's own transaction is rolled back; the steps before it
            // are undone by putting the backup back.
            drop(conn);
            drop(database);
            let step_failed = attempt.failure(
                UpgradeFailureReason::StepFailed,
                Some(level),
                format!("{e:#}"),
                Some(backup_display.clone()),
            );
            // Recorded before the restore removes the marker, so a kill in
            // between leaves the record and the step is not run again.
            record_failure(db_path, &step_failed);
            let failure = match recover(db_path, &marker_content).await {
                Ok(()) => step_failed,
                Err(restore) => attempt.failure(
                    UpgradeFailureReason::RestoreFailed,
                    Some(level),
                    format!("{e:#}; then the backup could not be put back: {restore:#}"),
                    Some(backup_display),
                ),
            };
            return Err(failed(db_path, failure));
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
    request_retry(db_path)?;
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

/// Put the database at `db_path` back as it was before the run `marker`
/// describes, then remove the marker. When the backup was verified, the
/// database is replaced by it and must hold the hash from before; when it was
/// not, the database was never changed, and only the incomplete backup goes.
async fn recover(db_path: &Path, marker: &Marker) -> Result<()> {
    let backup_dir = Path::new(&marker.backup_path);
    if marker.backup_verified {
        backup::restore(backup_dir, db_path)?;
        let restored = backup::measure_file(db_path).await?;
        if restored.hash != marker.hash_before {
            anyhow::bail!(
                "the restored database holds shape {}, not {} as before the upgrade",
                restored.hash,
                marker.hash_before
            );
        }
        tracing::info!(backup = %marker.backup_path, "restored the database from its backup");
    } else {
        let _ = std::fs::remove_dir_all(backup_dir);
    }
    let path = marker_path(db_path);
    std::fs::remove_file(&path).with_context(|| format!("Failed to remove {}", path.display()))
}

/// Write the marker whole or not at all: to a file beside it, then renamed
/// into place, so a crash mid-write never leaves a marker that cannot be read.
fn write_marker(path: &Path, marker: &Marker) -> Result<()> {
    write_whole(path, &serde_json::to_string_pretty(marker)?)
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

    /// A database this build created and seeded, closed again, recorded at
    /// level 2 with the shape it holds: the floor of the test ladders, whose
    /// shapes at every level are that one hash.
    async fn seeded_database(dir: &tempfile::TempDir) -> PathBuf {
        let path = dir.path().join("default.sqlite");
        let mut store = Arc::new(SqliteStore::new(path.clone()).await.unwrap());
        drop(NodeService::new(&mut store).await.unwrap());
        drop(store);
        let hash = hash_of(&path).await;
        crate::db::shape_level::record_level(&connect(&path).await, 2, &hash)
            .await
            .unwrap();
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

    /// Where [`progress_watching_step`] looks for the record of a running
    /// upgrade, and what it found there.
    static PROGRESS_WATCH: std::sync::Mutex<(Option<PathBuf>, Option<DatabaseUpgrading>)> =
        std::sync::Mutex::new((None, None));

    /// A step to level 4 that reads the record of the running upgrade while
    /// it runs, and changes nothing.
    fn progress_watching_step(_conn: &libsql::Connection) -> StepFuture<'_> {
        Box::pin(async move {
            let mut watch = PROGRESS_WATCH.lock().unwrap();
            watch.1 = watch
                .0
                .as_ref()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .and_then(|text| serde_json::from_str(&text).ok());
            Ok(0)
        })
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

    fn failure_of(e: &anyhow::Error) -> UpgradeFailure {
        match refusal_of(e) {
            LevelRefusal::UpgradeFailed(failure) => failure,
            other => panic!("not an upgrade failure: {other:?}"),
        }
    }

    /// Too little disk space for the backup starts no upgrade: the database
    /// is unchanged, there is no marker and no backup, and the failure is
    /// recorded. The next open does not try again on its own; once the person
    /// asks for a retry, it does.
    #[tokio::test]
    async fn too_little_disk_space_starts_no_upgrade_until_a_retry() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let hash = hash_of(&db).await;
        let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
        let ladder = ladder_to_four(&hash, &releases, STEPS_TO_FOUR);
        let before = digest(&db);
        let cramped = UpgradeSettings {
            free_space: |_| Some(1024),
            ..settings(&dir)
        };

        let e = upgrade_with(&db, &cramped, &ladder).await.unwrap_err();

        let failure = failure_of(&e);
        assert_eq!(failure.reason, UpgradeFailureReason::NotEnoughSpace);
        assert!(
            failure.error.ends_with("1024 available"),
            "{}",
            failure.error
        );
        assert_eq!((failure.from_level, failure.to_level), (2, 4));
        assert!(refusal_of(&e).to_string().contains("free some space"));
        assert_eq!(read_failure(&db).unwrap(), Some(failure.clone()));
        assert_eq!(digest(&db), before);
        assert!(!upgrade_in_progress(&db));
        assert!(backups_in(&cramped, &db).is_empty());
        assert_eq!(read_notice(&db).unwrap(), None);

        let roomy = settings(&dir);
        let e = upgrade_with(&db, &roomy, &ladder).await.unwrap_err();
        assert_eq!(failure_of(&e), failure, "not retried on its own");
        assert_eq!(digest(&db), before);

        request_retry(&db).unwrap();
        assert!(upgrade_with(&db, &roomy, &ladder).await.unwrap().is_some());
        assert_eq!(read_failure(&db).unwrap(), None);
    }

    /// A step that fails, or leaves a shape no release made at its level,
    /// puts the database back as it was before the upgrade: the steps before
    /// it are undone too. The failure names the step and the backup, the
    /// marker is gone, and the next open does not run the step again.
    #[tokio::test]
    async fn a_failed_step_restores_the_backup_and_is_not_retried() {
        for (run, expected) in [
            (
                failing_step as for<'c> fn(&'c libsql::Connection) -> StepFuture<'c>,
                "fails on purpose",
            ),
            (shape_breaking_step, "which is not a shape of level 4"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = seeded_database(&dir).await;
            let hash = hash_of(&db).await;
            let titles = query_titles(&db).await;
            let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
            let steps = [
                STEPS_TO_FOUR[0],
                Step {
                    level: 4,
                    entries: &["test-four"],
                    run,
                },
            ];
            let ladder = ladder_to_four(&hash, &releases, &steps);

            let e = upgrade_with(&db, &settings(&dir), &ladder)
                .await
                .unwrap_err();

            let failure = failure_of(&e);
            assert_eq!(failure.reason, UpgradeFailureReason::StepFailed);
            assert_eq!(failure.step, Some(4));
            assert!(failure.error.contains(expected), "{}", failure.error);
            assert_eq!(failure.hash_before.as_deref(), Some(hash.as_str()));
            let backup = failure.backup_path.clone().expect("the backup");
            assert!(refusal_of(&e).to_string().contains(&backup));
            assert_eq!(read_failure(&db).unwrap(), Some(failure.clone()));
            assert!(!upgrade_in_progress(&db));
            let conn = connect(&db).await;
            assert_eq!(stored(&conn).await.unwrap(), Some((2, hash.clone())));
            assert_eq!(measure(&conn).await.unwrap().hash, hash);
            drop(conn);
            assert_eq!(query_titles(&db).await, titles, "step 3 is undone");

            let e = upgrade_with(&db, &settings(&dir), &ladder)
                .await
                .unwrap_err();
            assert_eq!(failure_of(&e), failure, "not retried on its own");
            assert_eq!(query_titles(&db).await, titles);
        }
    }

    /// A step that stops the run as a killed daemon would: after step 3 has
    /// committed and before step 4 finishes.
    fn killed_step(_conn: &libsql::Connection) -> StepFuture<'_> {
        Box::pin(async move { panic!("the daemon was killed") })
    }

    /// Run the upgrade to level 4 in a task whose step 4 is killed, as a
    /// daemon killed mid-upgrade would leave it.
    async fn run_killed(db: &Path, settings: &UpgradeSettings, hash: &str) {
        let (db, settings, hash) = (db.to_path_buf(), settings.clone(), hash.to_string());
        let result = tokio::spawn(async move {
            let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
            let steps = [
                STEPS_TO_FOUR[0],
                Step {
                    level: 4,
                    entries: &["test-four"],
                    run: killed_step,
                },
            ];
            let _ = upgrade_with(&db, &settings, &ladder_to_four(&hash, &releases, &steps)).await;
        })
        .await;
        assert!(result.is_err(), "the run was killed");
    }

    /// A daemon killed mid-upgrade leaves the marker; the next open puts the
    /// backup back, with the shape from before, and tries once more.
    #[tokio::test]
    async fn an_interrupted_upgrade_is_restored_and_retried_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let hash = hash_of(&db).await;
        let settings = settings(&dir);
        run_killed(&db, &settings, &hash).await;
        assert!(upgrade_in_progress(&db));
        assert!(query_titles(&db)
            .await
            .iter()
            .all(|(content, _)| content == "step three"));

        let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
        let upgrade = upgrade_with(
            &db,
            &settings,
            &ladder_to_four(&hash, &releases, STEPS_TO_FOUR),
        )
        .await
        .unwrap()
        .expect("the retry upgrades it");

        assert_eq!(
            (upgrade.from, upgrade.to),
            (2, 4),
            "from the restored level"
        );
        assert!(!upgrade_in_progress(&db));
        assert_eq!(read_failure(&db).unwrap(), None);
        assert_eq!(stored(&connect(&db).await).await.unwrap(), Some((4, hash)));
        for (_, title) in query_titles(&db).await {
            assert_eq!(title, "step three then four");
        }
    }

    /// A second interruption in a row is not retried: the database is put
    /// back as it was, the failure is recorded, and every open refuses it
    /// until the person asks for a retry.
    #[tokio::test]
    async fn a_second_interruption_waits_for_the_person() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let hash = hash_of(&db).await;
        let titles = query_titles(&db).await;
        let settings = settings(&dir);
        run_killed(&db, &settings, &hash).await;
        // The automatic retry is killed too.
        run_killed(&db, &settings, &hash).await;
        assert!(upgrade_in_progress(&db));

        let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
        let ladder = ladder_to_four(&hash, &releases, STEPS_TO_FOUR);
        let e = upgrade_with(&db, &settings, &ladder).await.unwrap_err();

        let failure = failure_of(&e);
        assert_eq!(failure.reason, UpgradeFailureReason::Interrupted);
        assert_eq!(failure.interruptions, 2);
        assert_eq!(failure.hash_before.as_deref(), Some(hash.as_str()));
        assert!(failure.backup_path.is_some());
        assert!(!upgrade_in_progress(&db));
        let conn = connect(&db).await;
        assert_eq!(stored(&conn).await.unwrap(), Some((2, hash.clone())));
        assert_eq!(measure(&conn).await.unwrap().hash, hash);
        drop(conn);
        assert_eq!(query_titles(&db).await, titles);
        let before = digest(&db);

        let e = upgrade_with(&db, &settings, &ladder).await.unwrap_err();
        assert_eq!(failure_of(&e), failure);
        assert_eq!(digest(&db), before);

        request_retry(&db).unwrap();
        assert!(upgrade_with(&db, &settings, &ladder)
            .await
            .unwrap()
            .is_some());
    }

    /// After a restore that failed, the next open puts the backup back and
    /// stops there: the failure that led to the restore still waits for the
    /// person, as a failed step, and is not retried on its own.
    #[tokio::test]
    async fn a_failure_whose_restore_failed_is_not_retried_once_restored() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let hash = hash_of(&db).await;
        let titles = query_titles(&db).await;
        let settings = settings(&dir);
        run_killed(&db, &settings, &hash).await;
        write_whole(
            &failure_path(&db),
            &serde_json::to_string(&UpgradeFailure {
                reason: UpgradeFailureReason::RestoreFailed,
                from_level: 2,
                to_level: 4,
                step: Some(4),
                hash_before: Some(hash.clone()),
                hash_target: hash.clone(),
                error: "step 4 failed; then the backup could not be put back".to_string(),
                backup_path: None,
                interruptions: 0,
                failed_at: Utc::now().to_rfc3339(),
            })
            .unwrap(),
        )
        .unwrap();

        let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
        let ladder = ladder_to_four(&hash, &releases, STEPS_TO_FOUR);
        let e = upgrade_with(&db, &settings, &ladder).await.unwrap_err();

        let failure = failure_of(&e);
        assert_eq!(failure.reason, UpgradeFailureReason::StepFailed);
        assert_eq!(failure.step, Some(4));
        assert!(
            failure.backup_path.is_some(),
            "the backup it was restored from"
        );
        assert!(!upgrade_in_progress(&db));
        assert_eq!(stored(&connect(&db).await).await.unwrap(), Some((2, hash)));
        assert_eq!(
            query_titles(&db).await,
            titles,
            "restored, and not upgraded"
        );
        assert_eq!(read_failure(&db).unwrap(), Some(failure));
    }

    /// A first interruption whose restore failed is retried on its own once
    /// the backup is back, in the same open, rather than refused and then
    /// retried by the start after it. A second interruption waits.
    #[tokio::test]
    async fn a_first_interruption_whose_restore_failed_is_retried_once_restored() {
        for (interruptions, retried) in [(1, true), (2, false)] {
            let dir = tempfile::tempdir().unwrap();
            let db = seeded_database(&dir).await;
            let hash = hash_of(&db).await;
            let settings = settings(&dir);
            run_killed(&db, &settings, &hash).await;
            write_whole(
                &failure_path(&db),
                &serde_json::to_string(&UpgradeFailure {
                    reason: UpgradeFailureReason::RestoreFailed,
                    from_level: 2,
                    to_level: 4,
                    step: None,
                    hash_before: Some(hash.clone()),
                    hash_target: hash.clone(),
                    error: "the upgrade stopped; then the backup could not be put back".to_string(),
                    backup_path: None,
                    interruptions,
                    failed_at: Utc::now().to_rfc3339(),
                })
                .unwrap(),
            )
            .unwrap();

            let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
            let ladder = ladder_to_four(&hash, &releases, STEPS_TO_FOUR);
            let result = upgrade_with(&db, &settings, &ladder).await;

            assert!(!upgrade_in_progress(&db));
            if retried {
                assert!(result.unwrap().is_some(), "retried in the same open");
                assert_eq!(read_failure(&db).unwrap(), None);
            } else {
                let failure = failure_of(&result.unwrap_err());
                assert_eq!(failure.reason, UpgradeFailureReason::Interrupted);
                assert_eq!(failure.interruptions, 2);
            }
        }
    }

    /// The failure report holds the levels, the hashes, the step and the
    /// error, and nothing the database holds.
    #[tokio::test]
    async fn the_failure_report_holds_no_content() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let hash = hash_of(&db).await;
        let titles = query_titles(&db).await;
        let releases = [release("0.3.17", 2, &hash)];
        let steps = [Step {
            level: 3,
            entries: &["test-three"],
            run: failing_step,
        }];
        let ladder = Ladder {
            build: 3,
            floor: 2,
            build_hash: "the-target".to_string(),
            releases: &releases,
            steps: &steps,
        };
        let failure = failure_of(
            &upgrade_with(&db, &settings(&dir), &ladder)
                .await
                .unwrap_err(),
        );

        let report = failure.report();
        for expected in [
            "StepFailed",
            "levels: 2 to 3",
            "step: 3",
            hash.as_str(),
            "the-target",
            "fails on purpose",
        ] {
            assert!(report.contains(expected), "{expected} in {report}");
        }
        for (content, title) in titles {
            for text in [content, title] {
                assert!(
                    text.is_empty() || !report.contains(&text),
                    "{text} in {report}"
                );
            }
        }
    }

    /// While the marker is beside a database, any open but the runner's
    /// refuses it as being upgraded, and does not write to it.
    #[tokio::test]
    async fn a_database_with_the_marker_beside_it_is_not_opened() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        write_marker(
            &marker_path(&db),
            &Marker {
                from: 2,
                to: 3,
                started_at: Utc::now().to_rfc3339(),
                backup_path: "/backups/x".to_string(),
                hash_before: "h".to_string(),
                backup_verified: false,
            },
        )
        .unwrap();
        let before = digest(&db);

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

    /// While an upgrade runs, the record of it names the database and its
    /// levels; when it ends, whether it worked or failed, the record is gone.
    #[tokio::test]
    async fn a_running_upgrade_is_recorded_until_it_ends() {
        for (run, works) in [
            (
                progress_watching_step as for<'c> fn(&'c libsql::Connection) -> StepFuture<'c>,
                true,
            ),
            (failing_step, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = seeded_database(&dir).await;
            let hash = hash_of(&db).await;
            let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
            let steps = [
                STEPS_TO_FOUR[0],
                Step {
                    level: 4,
                    entries: &["test-four"],
                    run,
                },
            ];
            let progress_dir = dir.path().join("upgrading-databases");
            let progress = progress_record_path(&progress_dir, &db);
            *PROGRESS_WATCH.lock().unwrap() = (Some(progress.clone()), None);
            let settings = settings(&dir).recording_progress_in(progress_dir);

            let result =
                upgrade_with(&db, &settings, &ladder_to_four(&hash, &releases, &steps)).await;

            assert_eq!(result.is_ok(), works);
            assert!(!progress.exists(), "the record goes when the upgrade ends");
            if works {
                let seen = PROGRESS_WATCH
                    .lock()
                    .unwrap()
                    .1
                    .clone()
                    .expect("recorded while running");
                assert_eq!(seen.database_path, db.display().to_string());
                assert_eq!((seen.from_level, seen.to_level), (2, 4));
            }
        }
    }

    /// A record of a running upgrade of this database that a killed process
    /// left is removed at the next open; one naming another database stays.
    #[tokio::test]
    async fn a_stale_record_of_a_running_upgrade_is_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let hash = hash_of(&db).await;
        let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
        let progress_dir = dir.path().join("upgrading-databases");
        let progress = progress_record_path(&progress_dir, &db);
        let other = progress_record_path(&progress_dir, Path::new("/elsewhere/default.sqlite"));
        assert_ne!(progress, other, "each database has its own record");
        let settings = settings(&dir).recording_progress_in(progress_dir);
        // Upgraded first, so the opens below have no upgrade to make.
        upgrade_with(
            &db,
            &settings,
            &ladder_to_four(&hash, &releases, STEPS_TO_FOUR),
        )
        .await
        .unwrap()
        .expect("an upgrade");
        let record = |path: &str| {
            serde_json::to_string(&DatabaseUpgrading {
                database_path: path.to_string(),
                from_level: 2,
                to_level: 4,
                started_at: "2027-01-01T00:00:00Z".to_string(),
            })
            .unwrap()
        };

        std::fs::write(&other, record("/elsewhere/default.sqlite")).unwrap();
        assert_eq!(
            upgrade_with(
                &db,
                &settings,
                &ladder_to_four(&hash, &releases, STEPS_TO_FOUR)
            )
            .await
            .unwrap(),
            None
        );
        assert!(other.exists(), "another database's upgrade is left alone");

        std::fs::write(&progress, record(&db.display().to_string())).unwrap();
        upgrade_with(
            &db,
            &settings,
            &ladder_to_four(&hash, &releases, STEPS_TO_FOUR),
        )
        .await
        .unwrap();
        assert!(!progress.exists());
    }

    /// The notice of an upgrade is read once: taking it removes it.
    #[tokio::test]
    async fn the_upgrade_notice_is_taken_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let hash = hash_of(&db).await;
        let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
        let upgrade = upgrade_with(
            &db,
            &settings(&dir),
            &ladder_to_four(&hash, &releases, STEPS_TO_FOUR),
        )
        .await
        .unwrap()
        .expect("an upgrade");

        assert_eq!(take_notice(&db).unwrap(), Some(upgrade));
        assert_eq!(take_notice(&db).unwrap(), None);
        assert!(!notice_path(&db).exists());
    }

    /// The backups of a database are listed through its path, the newest
    /// cannot be deleted, and none can while an upgrade of it is unfinished.
    #[tokio::test]
    async fn backups_are_listed_and_deleted_by_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_database(&dir).await;
        let hash = hash_of(&db).await;
        let releases = [release("0.3.17", 2, &hash), release("0.3.18", 3, &hash)];
        let settings = settings(&dir);
        let upgrade = upgrade_with(
            &db,
            &settings,
            &ladder_to_four(&hash, &releases, STEPS_TO_FOUR),
        )
        .await
        .unwrap()
        .expect("an upgrade");

        let listed = list_backups(&settings.backups_dir, &db).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path.display().to_string(), upgrade.backup_path);
        assert_eq!(listed[0].level, Some(2));
        assert!(listed[0].latest);
        assert!(delete_backup(&settings.backups_dir, &db, &listed[0].name).is_err());

        let older =
            backups_folder(&settings.backups_dir, &db).join("20200101T000000Z-level1-0.3.0");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::write(marker_path(&db), "{}").unwrap();
        assert!(
            delete_backup(&settings.backups_dir, &db, "20200101T000000Z-level1-0.3.0").is_err()
        );
        std::fs::remove_file(marker_path(&db)).unwrap();
        delete_backup(&settings.backups_dir, &db, "20200101T000000Z-level1-0.3.0").unwrap();
        assert!(!older.exists());
        assert!(Path::new(&upgrade.backup_path).exists());
    }

    /// The newest fixture database below `level`, made by the newest earlier
    /// release at a lower level (`bun run upgrade:fixtures`), copied to
    /// `dir`, with the manifest entry that describes it.
    fn fixture_below(dir: &tempfile::TempDir, level: u64) -> (PathBuf, serde_json::Value) {
        use std::io::Read;
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("shape-record/fixtures");
        let manifest: serde_json::Value = serde_json::from_slice(
            &std::fs::read(fixtures.join("manifest.json")).expect("the fixture manifest"),
        )
        .unwrap();
        let fixture = manifest["fixtures"]
            .as_array()
            .and_then(|f| f.iter().rev().find(|x| x["level"].as_u64() < Some(level)))
            .expect("a fixture")
            .clone();
        let gz = std::fs::File::open(fixtures.join(fixture["file"].as_str().unwrap())).unwrap();
        let mut bytes = Vec::new();
        flate2::read::GzDecoder::new(gz)
            .read_to_end(&mut bytes)
            .expect("a gzipped fixture");
        let path = dir.path().join("default.sqlite");
        std::fs::write(&path, bytes).unwrap();
        (path, fixture)
    }

    /// This build's step to level 3 on the database the newest level 2
    /// release made: the skill schema gains its `replaces` and `scope`
    /// declarations, and each reply becomes a comment replying to its
    /// comment. The runner brings it to the shape a database this build
    /// creates holds, and the step run again changes nothing.
    #[tokio::test]
    async fn step_three_upgrades_the_database_a_level_two_release_made() {
        let dir = tempfile::tempdir().unwrap();
        let (path, fixture) = fixture_below(&dir, 3);
        assert_eq!(fixture["level"], 2);
        assert_eq!(hash_of(&path).await, fixture["hash"].as_str().unwrap());
        let skill_before = schema_version(&path, "skill").await;
        let comment_before = schema_version(&path, "comment").await;

        let settings = UpgradeSettings::new(dir.path().join("backups"), "test");
        let upgrade = upgrade_if_needed(&path, &settings)
            .await
            .unwrap()
            .expect("the database is upgraded");
        assert_eq!((upgrade.from, upgrade.to), (2, 4));
        assert_eq!(
            hash_of(&path).await,
            crate::db::shape_level::build_hash().unwrap()
        );
        assert_eq!(schema_version(&path, "skill").await, skill_before + 1);
        assert_eq!(schema_version(&path, "comment").await, comment_before + 1);

        let conn = connect(&path).await;
        let reply_type: i64 = conn
            .query(
                "SELECT COUNT(*) FROM node WHERE node_type = 'comment-reply' OR id = 'comment-reply'",
                (),
            )
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(reply_type, 0, "no reply and no reply schema is left");
        for comment in fixture["comments"].as_array().unwrap() {
            for reply in comment["replies"].as_array().unwrap() {
                let mut rows = conn
                    .query(
                        "SELECT n.node_type, \
                         (SELECT out_node FROM relationship WHERE in_node = n.id \
                            AND relationship_type = 'reply_to'), \
                         (SELECT COUNT(*) FROM relationship WHERE out_node = n.id \
                            AND relationship_type = 'has_child') \
                         FROM node n WHERE n.id = ?1",
                        libsql::params![reply["id"].as_str().unwrap()],
                    )
                    .await
                    .unwrap();
                let row = rows.next().await.unwrap().expect("the reply");
                assert_eq!(row.get::<String>(0).unwrap(), "comment");
                assert_eq!(
                    title_of(&conn, reply["id"].as_str().unwrap()).await,
                    Some(reply["content"].as_str().unwrap().to_string()),
                    "a root is titled by its text, as a reply this build writes is"
                );
                assert_eq!(
                    row.get::<String>(1).unwrap(),
                    comment["id"].as_str().unwrap()
                );
                assert_eq!(row.get::<i64>(2).unwrap(), 0, "no parent");
            }
        }

        let tx = conn.transaction().await.unwrap();
        assert_eq!((STEPS[0].run)(&tx).await.unwrap(), 0);
    }

    /// Release 0.3.17 let a comment hold any child but another comment. A
    /// node under a comment that is not a reply, with what is under it, is
    /// moved to the root by step 3, since a comment now takes no children:
    /// it keeps its subtree, and the step goes on.
    #[tokio::test]
    async fn step_three_moves_a_comments_other_children_to_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let (path, fixture) = fixture_below(&dir, 3);
        let comment = fixture["comments"][0]["id"].as_str().unwrap().to_string();
        let nodes = fixture["nodes"].as_array().unwrap();
        let (first, second) = (
            nodes[1]["id"].as_str().unwrap().to_string(),
            nodes[2]["id"].as_str().unwrap().to_string(),
        );
        {
            // The second child goes under the comment, and the first under
            // it, as 0.3.17's `node move` would leave them.
            let conn = connect(&path).await;
            for (child, parent) in [(&second, &comment), (&first, &second)] {
                let moved = conn
                    .execute(
                        "UPDATE relationship SET in_node = ?2 \
                         WHERE out_node = ?1 AND relationship_type = 'has_child'",
                        libsql::params![child.clone(), parent.clone()],
                    )
                    .await
                    .unwrap();
                assert_eq!(moved, 1);
            }
        }

        let settings = UpgradeSettings::new(dir.path().join("backups"), "test");
        let upgrade = upgrade_if_needed(&path, &settings)
            .await
            .unwrap()
            .expect("the database is upgraded");
        assert_eq!((upgrade.from, upgrade.to), (2, 4));

        let conn = connect(&path).await;
        let parent_of = |id: String| {
            let conn = conn.clone();
            async move {
                conn.query(
                    "SELECT in_node FROM relationship \
                     WHERE out_node = ?1 AND relationship_type = 'has_child'",
                    libsql::params![id],
                )
                .await
                .unwrap()
                .next()
                .await
                .unwrap()
                .map(|row| row.get::<String>(0).unwrap())
            }
        };
        assert_eq!(parent_of(second.clone()).await, None, "at the root");
        assert_eq!(
            title_of(&conn, &second).await.as_deref(),
            Some("A second child, with a link"),
            "a root is titled by its text, without markdown"
        );
        assert_eq!(title_of(&conn, &first).await, None, "still a child");
        assert_eq!(parent_of(first).await, Some(second), "its subtree kept");
        let under_comment: i64 = conn
            .query(
                "SELECT COUNT(*) FROM relationship WHERE in_node = ?1 \
                 AND relationship_type = 'has_child'",
                libsql::params![comment],
            )
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(under_comment, 0);
    }

    /// Upgrade step 3 adds `needs_input` to the stored `task` schema's
    /// `status.coreValues`, declares `waiting_on`, updates `issue.status`'s
    /// description, preserves existing `userValues` (such as `backlog`),
    /// deduplicates `needs_input` if a user had already added it, and is
    /// idempotent on a second run.
    #[tokio::test]
    async fn step_three_adds_needs_input_preserving_user_values_and_deduplicating() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _fixture) = fixture_below(&dir, 3);
        {
            let conn = connect(&path).await;
            let raw: String = conn
                .query("SELECT properties FROM node WHERE id = 'task'", ())
                .await
                .unwrap()
                .next()
                .await
                .unwrap()
                .expect("task schema")
                .get(0)
                .unwrap();
            let mut props: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let status = props["fields"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|f| f["name"] == "status")
                .unwrap()
                .as_object_mut()
                .unwrap();
            status.insert(
                "userValues".to_string(),
                serde_json::json!([
                    { "value": "backlog", "label": "Backlog" },
                    { "value": "needs_input", "label": "Waiting" }
                ]),
            );
            conn.execute(
                "UPDATE node SET properties = ?1 WHERE id = 'task'",
                libsql::params![serde_json::to_string(&props).unwrap()],
            )
            .await
            .unwrap();
        }

        let settings = UpgradeSettings::new(dir.path().join("backups"), "test");
        let upgrade = upgrade_if_needed(&path, &settings)
            .await
            .unwrap()
            .expect("the database is upgraded");
        assert_eq!((upgrade.from, upgrade.to), (2, 4));

        let conn = connect(&path).await;
        let task_raw: String = conn
            .query("SELECT properties FROM node WHERE id = 'task'", ())
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .expect("task schema")
            .get(0)
            .unwrap();
        let task_props: serde_json::Value = serde_json::from_str(&task_raw).unwrap();
        let status = task_props["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "status")
            .unwrap();
        let core_values: Vec<&str> = status["coreValues"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["value"].as_str())
            .collect();
        assert_eq!(
            core_values,
            [
                "open",
                "in_progress",
                "needs_input",
                "in_review",
                "done",
                "cancelled"
            ]
        );
        let user_values: Vec<&str> = status["userValues"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["value"].as_str())
            .collect();
        assert_eq!(
            user_values,
            ["backlog"],
            "backlog must be preserved while duplicate needs_input is removed"
        );

        let waiting_on_row = conn
            .query(
                "SELECT out_node, reverse_relationship_type FROM relationship \
                 WHERE in_node = 'task' AND relationship_type = 'waiting_on'",
                (),
            )
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .expect("waiting_on declaration on task");
        assert_eq!(waiting_on_row.get::<String>(0).unwrap(), "person");
        assert_eq!(waiting_on_row.get::<String>(1).unwrap(), "awaited_by");

        let issue_raw: String = conn
            .query("SELECT properties FROM node WHERE id = 'issue'", ())
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .expect("issue schema")
            .get(0)
            .unwrap();
        let issue_props: serde_json::Value = serde_json::from_str(&issue_raw).unwrap();
        let issue_status = issue_props["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "status")
            .unwrap();
        assert!(
            issue_status["description"]
                .as_str()
                .unwrap()
                .contains("needs_input"),
            "issue status description must be updated"
        );

        let tx = conn.transaction().await.unwrap();
        assert_eq!(
            (STEPS[0].run)(&tx).await.unwrap(),
            0,
            "step 3 must be idempotent"
        );
    }

    /// Upgrade step 3 declares the `project` and `task` relationships on the
    /// stored `ai-chat-acp` schema and raises that schema node's version; a
    /// second run changes nothing, adds no duplicate declarations, and leaves
    /// the version unchanged.
    #[tokio::test]
    async fn step_three_declares_acp_chat_project_and_task_links() {
        use crate::models::schema::{
            RelationshipCardinality, RelationshipDirection, SchemaRelationship,
        };

        let dir = tempfile::tempdir().unwrap();
        let (path, _fixture) = fixture_below(&dir, 3);
        let version_before = schema_version(&path, "ai-chat-acp").await;

        {
            let conn = connect(&path).await;
            let existing: i64 = conn
                .query(
                    "SELECT COUNT(*) FROM relationship \
                     WHERE in_node = 'ai-chat-acp' AND relationship_type IN ('project', 'task')",
                    (),
                )
                .await
                .unwrap()
                .next()
                .await
                .unwrap()
                .unwrap()
                .get(0)
                .unwrap();
            assert_eq!(
                existing, 0,
                "fixture ai-chat-acp schema must lack project and task declarations before step 3"
            );
        }

        let settings = UpgradeSettings::new(dir.path().join("backups"), "test");
        let upgrade = upgrade_if_needed(&path, &settings)
            .await
            .unwrap()
            .expect("the database is upgraded");
        assert_eq!((upgrade.from, upgrade.to), (2, 4));

        let version_after = schema_version(&path, "ai-chat-acp").await;
        assert!(
            version_after > version_before,
            "ai-chat-acp schema version must rise when declarations are added"
        );

        let conn = connect(&path).await;
        async fn read_acp_declarations(
            conn: &libsql::Connection,
        ) -> Vec<(String, String, String, String)> {
            let mut rows = conn
                .query(
                    "SELECT relationship_type, out_node, reverse_relationship_type, properties \
                     FROM relationship \
                     WHERE in_node = 'ai-chat-acp' AND relationship_type IN ('project', 'task') \
                     ORDER BY relationship_type",
                    (),
                )
                .await
                .unwrap();
            let mut declarations = Vec::new();
            while let Some(row) = rows.next().await.unwrap() {
                declarations.push((
                    row.get::<String>(0).unwrap(),
                    row.get::<String>(1).unwrap(),
                    row.get::<String>(2).unwrap(),
                    row.get::<String>(3).unwrap(),
                ));
            }
            declarations
        }

        let declarations = read_acp_declarations(&conn).await;
        assert_eq!(declarations.len(), 2);

        let (name, out_node, reverse, props_raw) = &declarations[0];
        assert_eq!(name, "project");
        assert_eq!(out_node, "software-project");
        assert_eq!(reverse, "acp_chats");
        let project_rel: SchemaRelationship = serde_json::from_str(props_raw).unwrap();
        assert_eq!(project_rel.name, "project");
        assert_eq!(project_rel.target_type.as_deref(), Some("software-project"));
        assert_eq!(project_rel.direction, RelationshipDirection::Out);
        assert_eq!(project_rel.cardinality, RelationshipCardinality::One);
        assert_eq!(project_rel.reverse_name, "acp_chats");
        assert_eq!(
            project_rel.reverse_cardinality,
            RelationshipCardinality::Many
        );

        let (name, out_node, reverse, props_raw) = &declarations[1];
        assert_eq!(name, "task");
        assert_eq!(out_node, "task");
        assert_eq!(reverse, "acp_chats");
        let task_rel: SchemaRelationship = serde_json::from_str(props_raw).unwrap();
        assert_eq!(task_rel.name, "task");
        assert_eq!(task_rel.target_type.as_deref(), Some("task"));
        assert_eq!(task_rel.direction, RelationshipDirection::Out);
        assert_eq!(task_rel.cardinality, RelationshipCardinality::One);
        assert_eq!(task_rel.reverse_name, "acp_chats");
        assert_eq!(task_rel.reverse_cardinality, RelationshipCardinality::Many);

        let tx = conn.transaction().await.unwrap();
        assert_eq!(
            (STEPS[0].run)(&tx).await.unwrap(),
            0,
            "running step 3 a second time must change no rows"
        );
        tx.commit().await.unwrap();

        let declarations_after_rerun = read_acp_declarations(&conn).await;
        assert_eq!(
            declarations_after_rerun.len(),
            2,
            "running step 3 a second time must add no duplicate declarations"
        );
        assert_eq!(
            schema_version(&path, "ai-chat-acp").await,
            version_after,
            "running step 3 a second time must not raise ai-chat-acp version again"
        );
    }

    /// Upgrade step 4 declares `shapes` on the stored `decision` schema, from
    /// a database the level 3 release made, and raises that schema node's
    /// version; a second run adds nothing.
    #[tokio::test]
    async fn step_four_declares_decision_shapes() {
        use crate::models::schema::{
            RelationshipCardinality, RelationshipDirection, SchemaRelationship,
        };

        let dir = tempfile::tempdir().unwrap();
        let (path, fixture) = fixture_below(&dir, 4);
        assert_eq!(fixture["level"], 3);
        let version_before = schema_version(&path, "decision").await;
        assert_eq!(shapes_declarations(&connect(&path).await).await.len(), 0);

        let settings = UpgradeSettings::new(dir.path().join("backups"), "test");
        let upgrade = upgrade_if_needed(&path, &settings)
            .await
            .unwrap()
            .expect("the database is upgraded");
        assert_eq!((upgrade.from, upgrade.to), (3, 4));

        let version_after = schema_version(&path, "decision").await;
        assert!(version_after > version_before);
        let conn = connect(&path).await;
        let declarations = shapes_declarations(&conn).await;
        assert_eq!(declarations.len(), 1);
        let (out_node, reverse, props_raw) = &declarations[0];
        assert_eq!(out_node, "text");
        assert_eq!(reverse, "shaped_by");
        let rel: SchemaRelationship = serde_json::from_str(props_raw).unwrap();
        assert_eq!(rel.target_type.as_deref(), Some("text"));
        assert_eq!(rel.direction, RelationshipDirection::Out);
        assert_eq!(rel.cardinality, RelationshipCardinality::Many);
        assert_eq!(rel.reverse_cardinality, RelationshipCardinality::Many);

        let step = STEPS.iter().find(|s| s.level == 4).unwrap();
        let tx = conn.transaction().await.unwrap();
        assert_eq!(
            (step.run)(&tx).await.unwrap(),
            0,
            "step 4 is safe to run twice"
        );
        tx.commit().await.unwrap();
        assert_eq!(shapes_declarations(&conn).await.len(), 1);
        assert_eq!(schema_version(&path, "decision").await, version_after);
    }

    async fn shapes_declarations(conn: &libsql::Connection) -> Vec<(String, String, String)> {
        let mut rows = conn
            .query(
                "SELECT out_node, reverse_relationship_type, properties FROM relationship \
                 WHERE in_node = 'decision' AND relationship_type = 'shapes'",
                (),
            )
            .await
            .unwrap();
        let mut found = Vec::new();
        while let Some(row) = rows.next().await.unwrap() {
            found.push((
                row.get(0).unwrap(),
                row.get(1).unwrap(),
                row.get(2).unwrap(),
            ));
        }
        found
    }

    async fn title_of(conn: &libsql::Connection, id: &str) -> Option<String> {
        conn.query("SELECT title FROM node WHERE id = ?1", libsql::params![id])
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .expect("the node")
            .get::<Option<String>>(0)
            .unwrap()
    }

    async fn schema_version(path: &Path, schema_id: &str) -> i64 {
        connect(path)
            .await
            .query(
                "SELECT version FROM node WHERE id = ?1",
                libsql::params![schema_id],
            )
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .unwrap()
            .get(0)
            .unwrap()
    }
}
