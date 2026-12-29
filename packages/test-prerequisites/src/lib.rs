//! A test that needs a model file or a built artifact fails, with the reason
//! stated, when it is absent.
//!
//! Rust has no runtime "skipped" result: a test that prints a note and returns
//! early is reported as passed, though it ran nothing. Every test that needs a
//! model therefore calls one of the functions here, which panics with a message
//! beginning [`PREFIX`], and is `#[ignore]`d with a reason so that a default
//! run lists it as skipped. The lane that runs the ignored tests
//! (`bun run rust:test:model`) reports a missing model as a failure.
//!
//! The desktop app's seam tests have the same rule in their own support crate
//! (`nodespace_app_test_support::require_model_file`), which this crate cannot
//! be used from without pulling the app in; the message is the same.

use std::fmt::Display;
use std::path::{Path, PathBuf};

/// What every failure message begins with, so a log search finds them all.
pub const PREFIX: &str = "PREREQUISITE MISSING";

/// The path of the model file `filename` under `home`'s `.nodespace/models/`,
/// or a panic that names what is missing and how to provision it.
pub fn require_model_file_under(home: &Path, filename: &str) -> PathBuf {
    let model = home.join(".nodespace").join("models").join(filename);
    assert!(
        model.exists(),
        "{PREFIX}: model file {filename} not found at {} - run \
         `bun run download:models` once to provision it, then re-run this test.",
        model.display()
    );
    model
}

/// [`require_model_file_under`] for the home directory of the user running the
/// test, which is where the product looks for its models.
pub fn require_model_file(filename: &str) -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("{PREFIX}: no home directory is set, so no model can be found"));
    require_model_file_under(&home, filename)
}

/// `path`, or a panic that names the file that was not built and the command
/// that builds it. For a test that runs a file another stage of the gate
/// produces, such as a compiled script.
pub fn require_built_file(path: &Path, how_to_build: &str) -> PathBuf {
    assert!(
        path.exists(),
        "{PREFIX}: {} is not built - {how_to_build}, then re-run this test.",
        path.display()
    );
    path.to_path_buf()
}

/// The value of `result`, or a panic that says `what` was needed and why it
/// was not there. For a model the product itself locates, where the test
/// cannot name the file: the product's own "not found" error is the reason.
pub fn require_ok<T, E: Display>(what: &str, result: Result<T, E>) -> T {
    match result {
        Ok(value) => value,
        Err(reason) => panic!("{PREFIX}: {what} is not available: {reason} - run `bun run download:models` once to provision it, then re-run this test."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    #[should_panic(expected = "PREREQUISITE MISSING: model file absent.gguf not found")]
    fn an_absent_model_file_fails_instead_of_passing() {
        let home = TempDir::new().unwrap();
        require_model_file_under(home.path(), "absent.gguf");
    }

    #[test]
    fn a_present_model_file_is_returned() {
        let home = TempDir::new().unwrap();
        let dir = home.path().join(".nodespace").join("models");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("present.gguf"), b"x").unwrap();
        assert_eq!(
            require_model_file_under(home.path(), "present.gguf"),
            dir.join("present.gguf")
        );
    }

    #[test]
    #[should_panic(
        expected = "PREREQUISITE MISSING: the embedding model is not available: Model not found"
    )]
    fn an_error_from_the_product_is_a_failure_that_carries_its_reason() {
        let result: Result<(), String> = Err("Model not found".to_string());
        require_ok("the embedding model", result);
    }

    #[test]
    #[should_panic(expected = "PREREQUISITE MISSING:")]
    fn an_unbuilt_file_fails_instead_of_passing() {
        let dir = TempDir::new().unwrap();
        require_built_file(&dir.path().join("install.js"), "run `bun run build`");
    }

    #[test]
    fn a_built_file_is_returned() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("install.js");
        fs::write(&file, b"x").unwrap();
        assert_eq!(require_built_file(&file, "unused"), file);
    }

    #[test]
    fn a_found_value_passes_through() {
        let result: Result<u8, String> = Ok(7);
        assert_eq!(require_ok("anything", result), 7);
    }
}
