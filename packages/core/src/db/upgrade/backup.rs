//! The backup the upgrade runner takes before it changes a database, and how
//! long backups are kept.
//!
//! Each database has its own folder under the backups folder, named by its
//! file name and a digest of its path, and each backup is a folder in it named
//! by the time, the level it was taken at and the release that took it. The
//! names sort by time. Backups never leave the machine.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, NaiveDateTime, Utc};
use sha2::{Digest, Sha256};

use crate::db::shape_level::Ladder;
use crate::shape_record::identify::{measure, MeasuredShape};

/// The format of the time a backup folder's name starts with, in UTC.
const TIME_FORMAT: &str = "%Y%m%dT%H%M%SZ";

/// How many of a database's backups are always kept, newest first.
pub const KEEP_LATEST: usize = 3;

/// How long a backup is kept at least, in days.
pub const KEEP_DAYS: i64 = 30;

/// The sidecar files SQLite keeps beside a database.
const SIDECARS: [&str; 2] = ["-wal", "-shm"];

/// `path` with `suffix` added to its file name.
pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The size of the database at `db_path` and its sidecar files, in bytes.
pub(crate) fn database_size(db_path: &Path) -> u64 {
    std::iter::once(db_path.to_path_buf())
        .chain(SIDECARS.iter().map(|s| with_suffix(db_path, s)))
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum()
}

/// The free space on the disk that holds `dir`, in bytes: the disk with the
/// longest mount point `dir` is under. `None` when no disk is found.
pub fn free_space(dir: &Path) -> Option<u64> {
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let disks = sysinfo::Disks::new_with_refreshed_list();
    disks
        .list()
        .iter()
        .filter(|d| dir.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .map(|d| d.available_space())
}

/// The folder that holds the backups of the database at `db_path`.
pub(crate) fn folder_of(backups_root: &Path, db_path: &Path) -> PathBuf {
    let absolute = std::path::absolute(db_path).unwrap_or_else(|_| db_path.to_path_buf());
    let digest = Sha256::digest(absolute.as_os_str().as_encoded_bytes());
    let stem = db_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "database".to_string());
    backups_root.join(format!("{stem}-{}", &format!("{digest:x}")[..8]))
}

/// The name of a backup taken `at`, of a database at `level`, by `release`.
pub(crate) fn name_of(at: DateTime<Utc>, level: u32, release: &str) -> String {
    format!("{}-level{level}-{release}", at.format(TIME_FORMAT))
}

/// A folder in `folder` for a backup named `name` that does not exist yet:
/// `name` itself, or `name` with `-2`, `-3` and so on after it. An earlier
/// backup is never written into or replaced.
pub(crate) fn free_dir(folder: &Path, name: &str) -> PathBuf {
    let first = folder.join(name);
    if !first.exists() {
        return first;
    }
    (2..)
        .map(|n| folder.join(format!("{name}-{n}")))
        .find(|p| !p.exists())
        .expect("an unbounded range yields a free name")
}

/// When the backup named `name` was taken; `None` for a name the runner did
/// not give.
fn taken_at(name: &str) -> Option<DateTime<Utc>> {
    let time = name.get(..16)?;
    NaiveDateTime::parse_from_str(time, TIME_FORMAT)
        .ok()
        .map(|t| t.and_utc())
}

/// Copy the database at `db_path`, with its sidecar files, into `backup_dir`,
/// which must not exist yet. The caller has checkpointed the write-ahead log
/// and holds the only connection. Returns the copy of the database file.
pub(crate) fn copy(db_path: &Path, backup_dir: &Path) -> Result<PathBuf> {
    if backup_dir.exists() {
        bail!("{} already exists", backup_dir.display());
    }
    std::fs::create_dir_all(backup_dir)
        .with_context(|| format!("Failed to create {}", backup_dir.display()))?;
    let name = db_path
        .file_name()
        .with_context(|| format!("{} names no file", db_path.display()))?;
    let copy = backup_dir.join(name);
    std::fs::copy(db_path, &copy)
        .with_context(|| format!("Failed to copy {}", db_path.display()))?;
    for sidecar in SIDECARS {
        let from = with_suffix(db_path, sidecar);
        if from.exists() {
            std::fs::copy(&from, with_suffix(&copy, sidecar))
                .with_context(|| format!("Failed to copy {}", from.display()))?;
        }
    }
    Ok(copy)
}

/// The shape of the database file at `path`, read through a read-only open.
pub(crate) async fn measure_file(path: &Path) -> Result<MeasuredShape> {
    let has_wal = with_suffix(path, "-wal").exists();
    let uri = crate::db::required_extensions::read_only_uri(
        path,
        if has_wal { "mode=ro" } else { "immutable=1" },
    )?;
    let flags = libsql::OpenFlags::from_bits_retain(
        libsql::ffi::SQLITE_OPEN_READONLY | libsql::ffi::SQLITE_OPEN_URI,
    );
    let database = libsql::Builder::new_local(&uri)
        .flags(flags)
        .build()
        .await
        .with_context(|| format!("Failed to open {} read-only", path.display()))?;
    let conn = database
        .connect()
        .with_context(|| format!("Failed to open {} read-only", path.display()))?;
    measure(&conn)
        .await
        .with_context(|| format!("Failed to read the shape of {}", path.display()))
}

/// Check that the copy at `copy` opens read-only and holds a shape `ladder`
/// knows at `level`.
pub(crate) async fn verify(copy: &Path, level: u32, ladder: &Ladder<'_>) -> Result<()> {
    let measured = measure_file(copy).await?;
    if !ladder.knows_measured(level, &measured) {
        bail!(
            "the backup holds shape {}, which is not a shape of level {level}",
            measured.hash
        );
    }
    Ok(())
}

/// Put the backup in `backup_dir` back over the database at `db_path`, which
/// no connection holds open. The database's own sidecar files go first, since
/// they belong to the file being replaced; the backup's copy is then renamed
/// into place, so the database file is always one or the other whole, and
/// the backup's sidecar files follow it. The backup is left as it was.
pub(crate) fn restore(backup_dir: &Path, db_path: &Path) -> Result<()> {
    let name = db_path
        .file_name()
        .with_context(|| format!("{} names no file", db_path.display()))?;
    let copy = backup_dir.join(name);
    if !copy.exists() {
        bail!("the backup {} is missing", copy.display());
    }
    let incoming = with_suffix(db_path, ".restoring");
    std::fs::copy(&copy, &incoming)
        .with_context(|| format!("Failed to copy {}", copy.display()))?;
    for sidecar in SIDECARS {
        let own = with_suffix(db_path, sidecar);
        match std::fs::remove_file(&own) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("Failed to remove {}", own.display())),
        }
    }
    std::fs::rename(&incoming, db_path)
        .with_context(|| format!("Failed to put the backup back at {}", db_path.display()))?;
    for sidecar in SIDECARS {
        let from = with_suffix(&copy, sidecar);
        if from.exists() {
            std::fs::copy(&from, with_suffix(db_path, sidecar))
                .with_context(|| format!("Failed to copy {}", from.display()))?;
        }
    }
    Ok(())
}

/// Delete the backups in `folder` that are past keeping at `now`: those that
/// are not among the [`KEEP_LATEST`] newest and are more than [`KEEP_DAYS`]
/// old. The newest backup, the one from before the latest upgrade, and the
/// only backup of a database are therefore never deleted, and a folder whose
/// name the runner did not give is left alone. Returns the folders deleted.
pub(crate) fn prune(folder: &Path, now: DateTime<Utc>) -> Result<Vec<PathBuf>> {
    let mut backups: Vec<(DateTime<Utc>, PathBuf)> = std::fs::read_dir(folder)
        .with_context(|| format!("Failed to list {}", folder.display()))?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .filter_map(|e| Some((taken_at(&e.file_name().to_string_lossy())?, e.path())))
        .collect();
    backups.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    let mut deleted = Vec::new();
    for (at, path) in backups.into_iter().skip(KEEP_LATEST) {
        if now.signed_duration_since(at).num_days() > KEEP_DAYS {
            std::fs::remove_dir_all(&path)
                .with_context(|| format!("Failed to delete {}", path.display()))?;
            deleted.push(path);
        }
    }
    Ok(deleted)
}

/// A backup in a database's backups folder, as the person sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backup {
    /// The backup's folder name, which names it.
    pub name: String,
    /// The backup's folder.
    pub path: PathBuf,
    /// When it was taken, RFC 3339 in UTC.
    pub taken_at: String,
    /// The shape level the database was at when it was taken.
    pub level: Option<u32>,
    /// The size of the copy, in bytes.
    pub size_bytes: u64,
    /// Whether it is the newest backup, the copy of the database from before
    /// its latest upgrade, which may be the only one. It cannot be deleted.
    pub latest: bool,
}

/// The level a backup named `name` was taken at, from its `-level<N>-` part.
fn level_of(name: &str) -> Option<u32> {
    let rest = name.get(16..)?.strip_prefix("-level")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// The size of the files in `dir`, in bytes.
fn size_of_dir(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter_map(|e| e.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0)
}

/// The backups in `folder`, newest first, the newest marked as such. Folders
/// whose name the runner did not give are not backups and are left out. A
/// folder that does not exist holds none.
pub(crate) fn list(folder: &Path) -> Result<Vec<Backup>> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("Failed to list {}", folder.display())),
    };
    let mut backups: Vec<(DateTime<Utc>, Backup)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let at = taken_at(&name)?;
            let path = e.path();
            Some((
                at,
                Backup {
                    level: level_of(&name),
                    size_bytes: size_of_dir(&path),
                    taken_at: at.to_rfc3339(),
                    name,
                    path,
                    latest: false,
                },
            ))
        })
        .collect();
    // Same-second backups sort by name, so `-2` is newer than its first.
    backups.sort_by(|(a_at, a), (b_at, b)| b_at.cmp(a_at).then_with(|| b.name.cmp(&a.name)));
    let mut backups: Vec<Backup> = backups.into_iter().map(|(_, b)| b).collect();
    if let Some(newest) = backups.first_mut() {
        newest.latest = true;
    }
    Ok(backups)
}

/// Delete the backup named `name` in `folder`. Refuses a name that is not one
/// of the folder's backups, and the newest backup, the copy from before the
/// latest upgrade, so the only copy of a database from before an upgrade is
/// never deleted.
pub(crate) fn delete(folder: &Path, name: &str) -> Result<PathBuf> {
    let backups = list(folder)?;
    let backup = backups
        .iter()
        .find(|b| b.name == name)
        .with_context(|| format!("there is no backup named {name}"))?;
    if backup.latest {
        bail!("{name} is the copy of the database from before its latest upgrade, which is kept");
    }
    std::fs::remove_dir_all(&backup.path)
        .with_context(|| format!("Failed to delete {}", backup.path.display()))?;
    Ok(backup.path.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};

    fn backup_at(folder: &Path, at: DateTime<Utc>) -> PathBuf {
        let dir = folder.join(name_of(at, 2, "0.3.18"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("default.sqlite"), b"x").unwrap();
        dir
    }

    fn remaining(folder: &Path) -> usize {
        std::fs::read_dir(folder).unwrap().count()
    }

    /// The three newest backups are kept whatever their age, an older one is
    /// kept until it is more than 30 days old, and a folder the runner did not
    /// name is never touched.
    #[test]
    fn backups_are_kept_three_deep_and_thirty_days() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let now = Utc.with_ymd_and_hms(2027, 6, 1, 12, 0, 0).unwrap();
        let ages = [400, 300, 200, 100, 31, 29];
        let made: Vec<PathBuf> = ages
            .iter()
            .map(|days| backup_at(folder, now - Duration::days(*days)))
            .collect();
        std::fs::create_dir_all(folder.join("kept by hand")).unwrap();

        let deleted = prune(folder, now).unwrap();
        // Newest three: 29, 31 and 100 days old. Of the rest, 200, 300 and 400
        // days old are past 30 days.
        assert_eq!(deleted.len(), 3, "{deleted:?}");
        for old in &made[..3] {
            assert!(!old.exists(), "{} was kept", old.display());
        }
        for kept in &made[3..] {
            assert!(kept.exists(), "{} was deleted", kept.display());
        }
        assert!(folder.join("kept by hand").exists());

        // Every remaining backup is among the three newest: nothing more goes.
        assert!(prune(folder, now + Duration::days(365)).unwrap().is_empty());
        assert_eq!(remaining(folder), 4);
    }

    /// A backup beyond the newest three that is not yet 30 days old is kept,
    /// and the only backup of a database is kept however old it is.
    #[test]
    fn a_recent_or_only_backup_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc.with_ymd_and_hms(2027, 6, 1, 12, 0, 0).unwrap();
        for days in [1, 2, 3, 20] {
            backup_at(dir.path(), now - Duration::days(days));
        }
        assert!(prune(dir.path(), now).unwrap().is_empty());
        assert_eq!(remaining(dir.path()), 4);

        let only = tempfile::tempdir().unwrap();
        let backup = backup_at(only.path(), now - Duration::days(3650));
        assert!(prune(only.path(), now).unwrap().is_empty());
        assert!(backup.exists());
    }

    /// Two databases with the same file name in different folders get their
    /// own backup folders.
    #[test]
    fn each_database_has_its_own_folder() {
        let root = Path::new("/backups");
        let a = folder_of(root, Path::new("/one/default.sqlite"));
        let b = folder_of(root, Path::new("/two/default.sqlite"));
        assert_ne!(a, b);
        assert!(a
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("default.sqlite-"));
        assert_eq!(
            taken_at(&name_of(
                Utc.with_ymd_and_hms(2027, 1, 2, 3, 4, 5).unwrap(),
                2,
                "0.3.18"
            )),
            Some(Utc.with_ymd_and_hms(2027, 1, 2, 3, 4, 5).unwrap())
        );
    }

    /// The backups are listed newest first with their level, the newest is
    /// marked, and a folder the runner did not name is left out.
    #[test]
    fn backups_are_listed_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc.with_ymd_and_hms(2027, 6, 1, 12, 0, 0).unwrap();
        let older = backup_at(dir.path(), now - Duration::days(40));
        let newer = backup_at(dir.path(), now - Duration::days(1));
        std::fs::create_dir_all(dir.path().join("kept by hand")).unwrap();

        let listed = list(dir.path()).unwrap();
        assert_eq!(
            listed.iter().map(|b| b.path.clone()).collect::<Vec<_>>(),
            [newer, older]
        );
        assert!(listed[0].latest);
        assert!(!listed[1].latest);
        assert_eq!(listed[1].level, Some(2));
        assert_eq!(listed[1].size_bytes, 1);
        assert!(list(&dir.path().join("none")).unwrap().is_empty());
    }

    /// Any backup but the newest can be deleted; the newest, which may be the
    /// only copy from before an upgrade, and a name that is no backup cannot.
    #[test]
    fn the_newest_backup_cannot_be_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc.with_ymd_and_hms(2027, 6, 1, 12, 0, 0).unwrap();
        let only = backup_at(dir.path(), now - Duration::days(2));
        let only_name = only.file_name().unwrap().to_string_lossy().into_owned();
        assert!(delete(dir.path(), &only_name).is_err());
        assert!(only.exists(), "the only backup is kept");

        let newest = backup_at(dir.path(), now - Duration::days(1));
        assert_eq!(delete(dir.path(), &only_name).unwrap(), only);
        assert!(!only.exists());
        assert!(newest.exists());

        std::fs::create_dir_all(dir.path().join("kept by hand")).unwrap();
        assert!(delete(dir.path(), "kept by hand").is_err());
        assert!(delete(dir.path(), "../elsewhere").is_err());
        assert!(dir.path().join("kept by hand").exists());
    }
}
