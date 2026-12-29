//! Keeps a sidecar's staging copy from overwriting a fresher build output.
//!
//! An app crate calls [`sync_stale_sidecar`] from its `build.rs` immediately
//! before `tauri_build::build()`. It is a plain library function, so a test can
//! also run the real algorithm against synthetic trees, with no duplicated
//! copy.
//!
//! ## Why this exists
//!
//! `tauri-build`'s own handling of `bundle.externalBin` (`copy_binaries` in
//! `tauri-build-2.6.2/src/lib.rs`) copies each configured sidecar —
//! `<app crate>/binaries/<bin>-<target-triple>` — onto `target/<profile>/<bin>`
//! (the bare cargo build output name, stripped of its triple suffix) every
//! time the app crate's build script runs. That copy is unconditional: it
//! `fs::remove_file`s whatever is already at the destination and overwrites
//! it, with no mtime or freshness check of any kind.
//!
//! Because `target/<profile>/` is the *whole workspace's* shared Cargo
//! output directory, `target/<profile>/<bin>` is also exactly where
//! `cargo build --bin <bin>` puts that binary when an entirely unrelated crate
//! of the workspace builds it (a daemon, say). If the staged sidecar
//! (`binaries/<bin>-<triple>`) is stale — e.g. it was last refreshed by a
//! staging script days ago and never rebuilt since — then simply building the
//! app crate (a plain `cargo build -p <app>`, `cargo test -p <app>`, or
//! anything that reruns its build script) silently clobbers a genuinely fresh
//! `target/<profile>/<bin>` with those old bytes. This is the reverse of the
//! direction developers expect data to flow (stage the sidecar FROM the build
//! output, not the other way around), which is what makes it so confusing to
//! diagnose. A test that checks a binary's freshness can detect the resulting
//! staleness but cannot prevent it, since by the time a test runs the clobber
//! has already happened.
//!
//! [`sync_stale_sidecar`] closes that gap by running immediately before
//! `tauri_build::build()`, inside the same build script invocation: whichever
//! of the two files (`target/<profile>/<bin>` or the staged sidecar) is
//! newer wins and gets copied onto the other. When the just-built workspace
//! binary is newer, the stale sidecar is refreshed from it *before*
//! `tauri-build` gets a chance to copy the old sidecar back — so
//! `tauri-build`'s own unconditional copy becomes a same-bytes no-op instead
//! of a regression. When the sidecar happens to be newer (e.g. a
//! cross-compiled or hand-staged release binary with no corresponding local
//! `target/<profile>/` build), nothing is touched and `tauri-build` proceeds
//! exactly as it always has.

use std::fs;
use std::io;
use std::path::Path;
use std::time::SystemTime;

/// The file's modification time, or `None` if it does not exist.
fn mtime(path: &Path) -> io::Result<Option<SystemTime>> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta.modified()?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Copies `src` onto `dest`, creating `dest`'s parent directory if needed and
/// preserving the executable bit on Unix (`fs::copy` already preserves
/// permissions bit-for-bit on Unix, but this makes the requirement explicit
/// and keeps parity with Windows, which has no executable bit to preserve).
fn copy_preserving_mode(src: &Path, dest: &Path) -> io::Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(src, dest)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(dest)?.permissions();
        perms.set_mode(perms.mode() | 0o111);
        fs::set_permissions(dest, perms)?;
    }
    Ok(())
}

/// Reconciles a freshly cargo-built binary (`target_bin`, e.g.
/// `target/debug/<bin>`) with its Tauri sidecar staging copy
/// (`sidecar_bin`, e.g. `binaries/<bin>-<triple>`) so that
/// whichever of the two is newer is propagated onto the other — never the
/// reverse. Returns `Ok(true)` if `sidecar_bin` was refreshed from
/// `target_bin`, `Ok(false)` if nothing needed to change.
///
/// Deliberately one-directional in what it *writes*: it only ever refreshes
/// the sidecar from the target binary, never the other way around. Refreshing
/// `target_bin` from `sidecar_bin` here would be redundant — `tauri-build`'s
/// own `copy_binaries` step, which runs immediately after this in
/// `build.rs`, already does exactly that unconditionally. Since this
/// function guarantees the sidecar is never older than `target_bin` before
/// that step runs, `tauri-build`'s copy always ends up moving identical
/// bytes when `target_bin` was the newer side, and legitimately refreshes
/// `target_bin` when the sidecar genuinely was the newer side (e.g. a
/// release sidecar staged with no matching local debug build) — both cases
/// behave correctly with a single copy direction owned here.
///
/// A missing `sidecar_bin` is treated the same as an infinitely stale one:
/// if `target_bin` exists, the sidecar is created from it. A missing
/// `target_bin` is a no-op — there is nothing fresher to reconcile from, so
/// `tauri-build` proceeds exactly as it did before this existed (including
/// its existing hard error if the sidecar is *also* missing).
pub fn sync_stale_sidecar(target_bin: &Path, sidecar_bin: &Path) -> io::Result<bool> {
    let Some(target_mtime) = mtime(target_bin)? else {
        return Ok(false);
    };
    let sidecar_is_fresh =
        matches!(mtime(sidecar_bin)?, Some(sidecar_mtime) if sidecar_mtime >= target_mtime);
    if sidecar_is_fresh {
        return Ok(false);
    }

    copy_preserving_mode(target_bin, sidecar_bin)?;

    // Defensive assertion, not a normal-path check: if this ever fires, the
    // copy above silently didn't take (e.g. a filesystem that doesn't
    // preserve mtimes on copy), which would leave tauri-build free to
    // clobber `target_bin` with stale bytes again right after we return —
    // exactly the bug this function exists to prevent. Fail loudly at build
    // time instead of shipping that regression silently.
    let refreshed_mtime = mtime(sidecar_bin)?;
    assert!(
        matches!(refreshed_mtime, Some(m) if m >= target_mtime),
        "sync_stale_sidecar: refreshed {} from {} but it did not become at least as fresh \
         (mtime {:?} vs {:?}) — the copy did not take as expected",
        sidecar_bin.display(),
        target_bin.display(),
        refreshed_mtime,
        Some(target_mtime),
    );

    Ok(true)
}

#[cfg(test)]
mod tests {
    //! These drive the real [`sync_stale_sidecar`] against synthetic trees, not
    //! the real workspace: the real answer depends on whichever binaries exist
    //! on the machine running the test.

    use super::sync_stale_sidecar;
    use std::fs;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    fn write_at(path: &Path, mtime: SystemTime, contents: &[u8]) {
        fs::create_dir_all(path.parent().expect("path must have a parent"))
            .expect("create parent dirs");
        fs::write(path, contents).expect("write file");
        let file = fs::File::open(path).expect("reopen for mtime stamp");
        file.set_modified(mtime).expect("set modification time");
    }

    #[test]
    fn a_stale_staged_sidecar_is_refreshed_from_the_fresher_build_output_before_tauri_build_runs() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let now = SystemTime::now();
        let target_bin = tmp.path().join("target/debug/nodespaced");
        let sidecar_bin = tmp.path().join("binaries/nodespaced-aarch64-apple-darwin");

        // Reproduces the exact failure mode: a sidecar staged days ago, and a
        // `cargo build --bin nodespaced` that just produced a genuinely fresh
        // binary in the shared target/ directory.
        write_at(
            &sidecar_bin,
            now - Duration::from_secs(60 * 60 * 24 * 30),
            b"stale sidecar from weeks ago",
        );
        write_at(&target_bin, now, b"the daemon this checkout just built");

        let refreshed = sync_stale_sidecar(&target_bin, &sidecar_bin).expect("sync succeeds");

        assert!(
            refreshed,
            "a sidecar staged before the fresh build output must be refreshed from it, or \
             tauri-build's own copy_binaries would clobber target/debug/nodespaced right back to \
             these stale bytes"
        );
        assert_eq!(
            fs::read(&sidecar_bin).expect("read sidecar"),
            b"the daemon this checkout just built",
            "tauri-build copies FROM this file INTO target/debug/nodespaced next — it must now \
             carry the fresh build's bytes, not the stale ones"
        );
    }

    #[test]
    fn a_sidecar_at_least_as_fresh_as_the_build_output_is_left_alone() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let now = SystemTime::now();
        let target_bin = tmp.path().join("target/debug/nodespaced");
        let sidecar_bin = tmp.path().join("binaries/nodespaced-aarch64-apple-darwin");

        // The normal case after `bun run build:sidecars`: both files come from
        // the same build, sidecar staged last.
        write_at(
            &target_bin,
            now - Duration::from_secs(1),
            b"just-built daemon",
        );
        write_at(&sidecar_bin, now, b"freshly staged sidecar");

        let refreshed = sync_stale_sidecar(&target_bin, &sidecar_bin).expect("sync succeeds");

        assert!(
            !refreshed,
            "an already-fresh sidecar must not be touched — tauri-build's own copy handles this \
             case correctly on its own"
        );
        assert_eq!(
            fs::read(&sidecar_bin).expect("read sidecar"),
            b"freshly staged sidecar"
        );
    }

    #[test]
    fn a_first_ever_build_with_no_staged_sidecar_yet_gets_one_created() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let target_bin = tmp.path().join("target/debug/nodespaced");
        let sidecar_bin = tmp.path().join("binaries/nodespaced-aarch64-apple-darwin");

        // A fresh worktree: `binaries/` is entirely .gitignore'd, so before the
        // first `bun run build:sidecars` it doesn't exist at all — only a bare
        // `cargo build --bin nodespaced` has run.
        write_at(
            &target_bin,
            SystemTime::now(),
            b"first build in a fresh worktree",
        );
        assert!(!sidecar_bin.exists());

        let refreshed = sync_stale_sidecar(&target_bin, &sidecar_bin).expect("sync succeeds");

        assert!(
            refreshed,
            "a missing sidecar is infinitely stale — treat it the same as an old one so \
             tauri-build's copy_binaries doesn't hard-fail with \"does not exist\""
        );
        assert_eq!(
            fs::read(&sidecar_bin).expect("read sidecar"),
            b"first build in a fresh worktree"
        );
    }

    #[test]
    fn no_local_build_output_yet_leaves_the_sidecar_untouched() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let target_bin = tmp.path().join("target/debug/nodespaced");
        let sidecar_bin = tmp.path().join("binaries/nodespaced-aarch64-apple-darwin");
        write_at(
            &sidecar_bin,
            SystemTime::now(),
            b"a hand-staged or cross-compiled sidecar",
        );

        let refreshed = sync_stale_sidecar(&target_bin, &sidecar_bin).expect("sync succeeds");

        assert!(
            !refreshed,
            "with nothing fresher built locally, tauri-build's own copy_binaries proceeds exactly \
             as it did before this guard existed"
        );
        assert_eq!(
            fs::read(&sidecar_bin).expect("read sidecar"),
            b"a hand-staged or cross-compiled sidecar"
        );
    }
}
