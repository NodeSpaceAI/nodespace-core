//! A database's shape level through the real open path: what a new database
//! records, how one an earlier build created is placed, and that a database
//! refused for its level is left as it was ([Automatic upgrade of a local
//! database](nodespace://6e478a5a-8a51-461a-b3f8-6d62a99d1de8)).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use nodespace_core::db::schema::SchemaMismatch;
use nodespace_core::db::shape_level::{
    build_hash, build_level, LastUpgrade, LevelRefusal, ShapeLevel,
};
use nodespace_core::db::upgrade::{upgrade_if_needed, UpgradeSettings};
use nodespace_core::db::SqliteStore;
use nodespace_core::services::NodeService;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// A database this build created and seeded, and closed again.
async fn created_database() -> Result<(TempDir, PathBuf)> {
    let dir = TempDir::new()?;
    let path = dir.path().join("test.db");
    let mut store = Arc::new(SqliteStore::new(path.clone()).await?);
    drop(NodeService::new(&mut store).await?);
    drop(store);
    Ok((dir, path))
}

/// The database the newest release made that stored no level, copied into a
/// new folder: the newest fixture of level 2 in `shape-record/fixtures/`
/// (`bun run upgrade:fixtures`). A release from level 3 on records its level.
fn newest_fixture() -> Result<(TempDir, PathBuf)> {
    use std::io::Read;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("shape-record/fixtures");
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixtures.join("manifest.json"))?)?;
    let file = manifest["fixtures"]
        .as_array()
        .and_then(|f| f.iter().rev().find(|x| x["level"] == 2))
        .and_then(|f| f["file"].as_str())
        .expect("a fixture")
        .to_string();
    let mut bytes = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(fixtures.join(file))?)
        .read_to_end(&mut bytes)?;
    let dir = TempDir::new()?;
    let path = dir.path().join("test.db");
    std::fs::write(&path, bytes)?;
    Ok((dir, path))
}

/// Run `sql` on the database at `path` outside the store, as another build or
/// a damaged file would leave it.
async fn alter(path: &Path, sql: &str) -> Result<()> {
    nodespace_core::db::ensure_sqlite_vec_registered().await;
    let db = libsql::Builder::new_local(path).build().await?;
    let conn = db.connect()?;
    conn.execute_batch(sql).await?;
    Ok(())
}

/// The database file and its write-ahead log, as one digest.
fn digest(path: &Path) -> String {
    let mut hasher = Sha256::new();
    for file in [path.to_path_buf(), path.with_extension("db-wal")] {
        if let Ok(bytes) = std::fs::read(&file) {
            hasher.update(bytes);
        }
    }
    format!("{:x}", hasher.finalize())
}

/// Open the database at `path` and expect it refused for its level, with the
/// file left as it was.
async fn refused_for_level(path: &Path) -> Result<LevelRefusal> {
    let before = digest(path);
    let err = match SqliteStore::new(path.to_path_buf()).await {
        Ok(_) => anyhow::bail!("the database opened"),
        Err(err) => err,
    };
    assert_eq!(digest(path), before, "a refused database is not written to");
    let mismatch = SchemaMismatch::find_in(&err)
        .unwrap_or_else(|| panic!("expected a SchemaMismatch, got {err:#}"));
    Ok(mismatch
        .level
        .clone()
        .unwrap_or_else(|| panic!("expected a refusal for the level, got {mismatch}")))
}

/// A database this build creates records this build's level, and the store
/// reports it to an embedding daemon.
#[tokio::test]
async fn a_new_database_records_the_build_level() -> Result<()> {
    let (_dir, path) = created_database().await?;
    let store = SqliteStore::new(path).await?;
    assert_eq!(
        store.shape_level().await?,
        ShapeLevel {
            level: build_level()?,
            hash: build_hash()?,
            stored: true,
            last_upgrade: None,
        }
    );
    Ok(())
}

/// The extension point that reports the shape level also reports the last
/// upgrade the runner recorded in the database.
#[tokio::test]
async fn the_shape_level_reports_the_last_upgrade() -> Result<()> {
    let (_dir, path) = created_database().await?;
    let to = build_level()?;
    alter(
        &path,
        &format!(
            "UPDATE database_shape SET upgraded_from = {}, \
             upgraded_at = '2027-01-02T03:04:05+00:00', backup_path = '/backups/b';",
            to.saturating_sub(1)
        ),
    )
    .await?;
    let store = SqliteStore::new(path).await?;
    assert_eq!(
        store.shape_level().await?.last_upgrade,
        Some(LastUpgrade {
            from: to.saturating_sub(1),
            to,
            upgraded_at: "2027-01-02T03:04:05+00:00".to_string(),
            backup_path: "/backups/b".to_string(),
        })
    );
    Ok(())
}

/// A database an earlier build created stores no level, and holds the shape of
/// the last release that recorded none: level 2, here the database the newest
/// level 2 release made. It is placed at that level by its shape hash. An open outside the upgrade runner refuses it as needing an
/// upgrade and writes no level into it; the runner upgrades it to this build's
/// level and hash.
#[tokio::test]
async fn a_database_without_a_level_is_placed_by_its_hash_and_upgraded() -> Result<()> {
    let (dir, path) = newest_fixture()?;

    let refusal = refused_for_level(&path).await?;
    assert_eq!(
        refusal,
        LevelRefusal::NeedsUpgrade {
            level: 2,
            build: build_level()?,
        }
    );
    let has_level_table = || async {
        let db = libsql::Builder::new_local(&path).build().await?;
        let mut rows = db
            .connect()?
            .query(
                "SELECT count(*) FROM sqlite_master WHERE name = 'database_shape'",
                (),
            )
            .await?;
        let count: i64 = rows.next().await?.expect("a count").get(0)?;
        anyhow::Ok(count > 0)
    };
    assert!(
        !has_level_table().await?,
        "opening writes no level into an existing database"
    );

    let settings = UpgradeSettings::new(dir.path().join("backups"), "test");
    let upgrade = upgrade_if_needed(&path, &settings)
        .await?
        .expect("the database is upgraded");
    assert_eq!((upgrade.from, upgrade.to), (2, build_level()?));
    let store = SqliteStore::new(path.clone()).await?;
    let level = store.shape_level().await?;
    assert_eq!(
        (level.level, level.hash, level.stored),
        (build_level()?, build_hash()?, true)
    );
    Ok(())
}

/// A database at a higher level than this build was made by a newer release:
/// it is refused, and not written to.
#[tokio::test]
async fn a_database_at_a_higher_level_is_refused_and_not_written_to() -> Result<()> {
    let (_dir, path) = created_database().await?;
    let higher = build_level()? + 1;
    alter(
        &path,
        &format!("UPDATE database_shape SET level = {higher};"),
    )
    .await?;
    let refusal = refused_for_level(&path).await?;
    assert_eq!(
        refusal,
        LevelRefusal::Newer {
            level: higher,
            build: build_level()?,
        }
    );
    assert!(refusal.to_string().contains("newer"), "{refusal}");
    Ok(())
}

/// A database below this build's floor is refused, with a message naming a
/// release whose floor reaches its level, one that can upgrade it.
#[tokio::test]
async fn a_database_below_the_floor_is_refused_naming_a_release() -> Result<()> {
    let floor = nodespace_core::shape_record::change_log::floor_of_level(build_level()?);
    if floor == 0 {
        return Ok(());
    }
    let (_dir, path) = created_database().await?;
    let lower = floor - 1;
    alter(
        &path,
        &format!("UPDATE database_shape SET level = {lower};"),
    )
    .await?;
    let refusal = refused_for_level(&path).await?;
    let LevelRefusal::BelowFloor { level, .. } = &refusal else {
        panic!("expected a refusal below the floor, got {refusal:?}");
    };
    assert_eq!(*level, lower);
    let LevelRefusal::BelowFloor { releases, .. } = &refusal else {
        unreachable!()
    };
    let latest = releases
        .last()
        .expect("a release whose floor reaches the level");
    assert!(
        refusal.to_string().contains(&format!(
            "open it first with NodeSpace {latest}, which can upgrade it"
        )),
        "{refusal}"
    );
    Ok(())
}

/// A database whose contents hold no shape known at its stored level is
/// refused as damaged, and not written to.
#[tokio::test]
async fn a_database_whose_level_disagrees_with_its_shape_is_refused_as_damaged() -> Result<()> {
    let (_dir, path) = created_database().await?;
    alter(
        &path,
        "UPDATE database_shape SET hash = 'not-this-shape';
         DELETE FROM relationship WHERE in_node = 'task' AND relationship_type NOT IN
             ('has_child', 'member_of', 'mentions', 'has_role', 'created_by', 'modified_by');",
    )
    .await?;
    let refusal = refused_for_level(&path).await?;
    assert!(
        matches!(refusal, LevelRefusal::Damaged { level: Some(l), .. } if l == build_level()?),
        "{refusal:?}"
    );
    Ok(())
}

/// A database with no stored level whose shape is no release's is refused,
/// even when the table and core-field comparison finds no difference: here a
/// core type's declared relationships, which that comparison does not read.
#[tokio::test]
async fn a_database_of_a_shape_no_release_made_is_refused() -> Result<()> {
    let (_dir, path) = created_database().await?;
    alter(
        &path,
        "DROP TABLE database_shape;
         DELETE FROM relationship WHERE in_node = 'task' AND relationship_type NOT IN
             ('has_child', 'member_of', 'mentions', 'has_role', 'created_by', 'modified_by');",
    )
    .await?;
    let refusal = refused_for_level(&path).await?;
    assert!(
        matches!(refusal, LevelRefusal::UnknownShape { .. }),
        "{refusal:?}"
    );
    assert!(refusal.to_string().contains("no release"), "{refusal}");
    Ok(())
}

/// After seeding has run, the stored hash is the shape the database holds,
/// so an older build at the same level, which knows only the shapes it
/// shipped, still finds the database at a shape it recorded and not damaged.
#[tokio::test]
async fn the_stored_hash_follows_what_seeding_took_up() -> Result<()> {
    let (_dir, path) = created_database().await?;
    alter(
        &path,
        "UPDATE database_shape SET hash = 'an-earlier-shape-of-this-level';",
    )
    .await?;
    let mut store = Arc::new(SqliteStore::new(path.clone()).await?);
    drop(NodeService::new(&mut store).await?);
    assert_eq!(
        store.shape_level().await?,
        ShapeLevel {
            level: build_level()?,
            hash: build_hash()?,
            stored: true,
            last_upgrade: None,
        }
    );
    drop(store);
    let db = libsql::Builder::new_local(&path).build().await?;
    let mut rows = db
        .connect()?
        .query("SELECT hash FROM database_shape WHERE id = 1", ())
        .await?;
    let stored: String = rows.next().await?.expect("the row").get(0)?;
    assert_eq!(stored, build_hash()?);
    Ok(())
}
