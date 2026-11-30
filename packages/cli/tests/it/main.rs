//! The crate's integration tests, as one test binary.
//!
//! Every `tests/*.rs` file used to be its own binary, each linking the whole
//! dependency graph: ~100 links per gate run, and nextest starting each one to
//! list its tests. One binary per crate links once. nextest still runs every
//! test in its own process, so isolation between tests is unchanged. Add a
//! test file here as a module; run one file's tests with
//! `.tools/bin/cargo-nextest nextest run -p nodespace-cli --test it <module>::`.
//! Prefer nextest over a plain `cargo test` for anything but a single test:
//! `cargo test` runs the whole binary's tests as threads of one process.

mod broken_pipe;
mod cli_integration;
mod cli_reference_examples;
mod home_isolation;
mod import_dir_multi;
mod launched_session;
mod mcp_integration;
mod requires_extension;
mod secret_cli;
mod skill_md_generation;
mod tool_cli;
mod wait;

/// Points this test process's `NODESPACE_HOME` at an empty temporary directory
/// (once), so an in-process dial of a missing daemon cannot find a refusal
/// marker in the developer's own state directory and change its message.
pub fn isolate_state_dir() {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::tempdir().expect("tempdir");
        std::env::set_var("NODESPACE_HOME", dir.path());
        dir
    });
}
