//! The shared helper behind the real-model seam tests reports a missing model
//! as a failure, never a pass. Rust has no runtime "skipped" result, so a
//! helper that returned early would let the test pass without ever running its
//! assertions. None of these tests loads or needs a model.

use nodespace_app_test_support::{require_model_file, SpawnedDaemon};

const FILENAME: &str = "absent-test-model.gguf";

#[test]
#[should_panic(expected = "PREREQUISITE MISSING")]
fn a_missing_model_file_fails_instead_of_returning() {
    let empty_home = tempfile::tempdir().expect("temp home");
    require_model_file(empty_home.path(), FILENAME);
}

#[test]
#[should_panic(expected = "PREREQUISITE MISSING")]
fn spawning_with_a_missing_model_fails_before_any_daemon_starts() {
    let empty_home = tempfile::tempdir().expect("temp home");
    let _daemon = SpawnedDaemon::spawn_with_model_from(empty_home.path(), FILENAME);
}

#[test]
fn a_present_model_file_is_returned_by_path() {
    let home = tempfile::tempdir().expect("temp home");
    let models = home.path().join(".nodespace").join("models");
    std::fs::create_dir_all(&models).expect("create models dir");
    std::fs::write(models.join(FILENAME), b"").expect("write placeholder file");

    assert_eq!(
        require_model_file(home.path(), FILENAME),
        models.join(FILENAME)
    );
}
