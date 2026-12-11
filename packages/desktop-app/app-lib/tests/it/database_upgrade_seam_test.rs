//! The upgrade notice and the backups list, through the app's command
//! handlers against a real daemon: the notice the runner leaves beside a
//! database is told once, and the backups of a database are listed in its
//! folder under the daemon's state directory, where the newest is kept and an
//! older one can be deleted. The failure of an upgrade the runner recorded
//! beside a database is read with its report, and a retry clears it.

use nodespace_app_lib::commands::database::{
    delete_database_backup, get_database_upgrade_failure, list_database_backups, list_databases,
    retry_database_upgrade_of, take_upgrade_notice,
};
use nodespace_app_test_support::{SpawnedDaemon, TauriTestApp, DAEMON_CONNECT_TIMEOUT};

#[tokio::test]
async fn the_notice_is_told_once_and_backups_are_listed_and_deleted() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;

    let listing = list_databases(harness.client_state())
        .await
        .expect("list databases");
    let default = listing
        .databases
        .iter()
        .find(|db| db.is_default)
        .expect("a default database");
    let db_path = std::path::PathBuf::from(&default.path);

    // No upgrade ran on this database: nothing to tell, and no backups yet.
    assert_eq!(
        take_upgrade_notice(harness.client_state(), None)
            .await
            .unwrap(),
        None
    );
    let backups = list_database_backups(harness.client_state(), None)
        .await
        .expect("list backups");
    assert!(backups.backups.is_empty());
    assert!(
        !backups.folder.is_empty(),
        "the folder is named even before it holds a backup"
    );

    // The notice the runner writes beside the database after an upgrade.
    let mut notice = db_path.as_os_str().to_owned();
    notice.push(".upgrade-notice.json");
    std::fs::write(
        &notice,
        r#"{"from":2,"to":3,"upgradedAt":"2027-03-01T00:00:00Z","backupPath":"/backups/b"}"#,
    )
    .unwrap();
    let told = take_upgrade_notice(harness.client_state(), Some(default.id.clone()))
        .await
        .unwrap()
        .expect("the notice");
    assert_eq!((told.from_level, told.to_level), (2, 3));
    assert_eq!(told.backup_path, "/backups/b");
    assert_eq!(told.keep_days, 30);
    assert_eq!(
        take_upgrade_notice(harness.client_state(), None)
            .await
            .unwrap(),
        None,
        "told once"
    );

    // Two backups, as the runner names them, in the database's folder.
    let folder = std::path::Path::new(&backups.folder);
    let older = "20270101T000000Z-level2-0.3.18";
    let newest = "20270301T000000Z-level3-0.4.0";
    for name in [older, newest] {
        std::fs::create_dir_all(folder.join(name)).unwrap();
    }
    let listed = list_database_backups(harness.client_state(), None)
        .await
        .unwrap()
        .backups;
    assert_eq!(
        listed
            .iter()
            .map(|b| (b.name.as_str(), b.latest))
            .collect::<Vec<_>>(),
        [(newest, true), (older, false)]
    );

    let refused = delete_database_backup(harness.client_state(), None, newest.to_string())
        .await
        .unwrap_err();
    assert!(refused.contains("kept"), "{refused}");
    delete_database_backup(harness.client_state(), None, older.to_string())
        .await
        .expect("an older backup can be deleted");
    assert!(!folder.join(older).exists());
    assert!(folder.join(newest).exists());

    // The failure record the runner writes beside a database whose upgrade
    // did not finish, read through the database's id, and cleared by a retry.
    assert!(
        get_database_upgrade_failure(harness.client_state(), default.id.clone())
            .await
            .unwrap()
            .is_none()
    );
    let mut failure = db_path.as_os_str().to_owned();
    failure.push(nodespace_types::UPGRADE_FAILURE_SUFFIX);
    std::fs::write(
        &failure,
        r#"{"reason":"stepFailed","fromLevel":2,"toLevel":3,"step":3,"hashBefore":"h","hashTarget":"t","error":"boom","backupPath":"/backups/b","interruptions":0,"failedAt":"2027-03-01T00:00:00Z"}"#,
    )
    .unwrap();
    let found = get_database_upgrade_failure(harness.client_state(), default.id.clone())
        .await
        .unwrap()
        .expect("the failure");
    assert_eq!(found.failure.step, Some(3));
    assert!(found.report.contains("step: 3"), "{}", found.report);
    retry_database_upgrade_of(harness.client_state(), default.id.clone())
        .await
        .unwrap();
    assert!(!std::path::Path::new(&failure).exists());
}
