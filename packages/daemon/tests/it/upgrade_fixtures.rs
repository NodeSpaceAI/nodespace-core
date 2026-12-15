//! Upgrading a database made by an earlier release, through a running daemon.
//!
//! Each fixture in `packages/core/shape-record/fixtures/` was made by running
//! a supported earlier release (`bun run upgrade:fixtures`). A test copies one
//! into a scratch home, starts this build's `nodespaced` on it, reads the
//! content back through this build's `nodespace` command line, stops the
//! daemon, and checks the file: its shape level and hash, the backup and the
//! effect of a second open.
//!
//! This build has no upgrade step above a fixture's level until a release
//! changes the shape, so each fixture is opened twice over: once as this build
//! ships, and once in an upgrade rehearsal, where the development build acts as
//! one two levels above its own and runs two rehearsal steps
//! (`nodespace_core::db::upgrade::rehearsal`). The rehearsal's second step
//! passes, fails on purpose, waits to be killed, or finds too little disk
//! space, which drives the failure tests.
//!
//! `nodespace` is found beside `nodespaced` in the same target folder, which a
//! workspace test run builds.

#![cfg(unix)]

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use nodespace_core::db::upgrade::rehearsal::{self, LEVELS, MARK, WAITING};
use nodespace_core::db::upgrade::{failure_path, marker_path, notice_path};
use nodespace_core::shape_record::identify::measure;
use nodespace_types::{UpgradeFailure, UpgradeFailureReason};
use serde::Deserialize;
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FixtureNode {
    id: String,
    node_type: String,
    content: String,
    /// The node it was created under, when it was.
    parent: Option<String>,
    /// The status it was set to, when it was.
    status: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FixtureReply {
    id: String,
    content: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FixtureComment {
    id: String,
    /// The node the comment is on.
    on: String,
    content: String,
    /// The replies to it, in the order they were written.
    replies: Vec<FixtureReply>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    release: String,
    level: u32,
    hash: String,
    file: String,
    nodes: Vec<FixtureNode>,
    edited_seed: FixtureNode,
    comments: Vec<FixtureComment>,
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/shape-record/fixtures")
}

fn fixtures() -> Vec<Fixture> {
    #[derive(Deserialize)]
    struct Manifest {
        fixtures: Vec<Fixture>,
    }
    let text = std::fs::read_to_string(fixtures_dir().join("manifest.json"))
        .expect("shape-record/fixtures/manifest.json");
    let manifest: Manifest = serde_json::from_str(&text).expect("a readable manifest");
    assert!(!manifest.fixtures.is_empty(), "no fixture databases");
    manifest.fixtures
}

/// The fixture of the newest release, for the failure tests.
fn newest() -> Fixture {
    fixtures().pop().expect("a fixture")
}

fn fixture_bytes(fixture: &Fixture) -> Vec<u8> {
    let gz = std::fs::File::open(fixtures_dir().join(&fixture.file)).expect("the fixture file");
    let mut bytes = Vec::new();
    flate2::read::GzDecoder::new(gz)
        .read_to_end(&mut bytes)
        .expect("a gzipped fixture");
    bytes
}

fn cli() -> PathBuf {
    let cli = Path::new(env!("CARGO_BIN_EXE_nodespaced")).with_file_name("nodespace");
    assert!(
        cli.exists(),
        "{} is missing: build it with `cargo build -p nodespace-cli` (a workspace test run does)",
        cli.display()
    );
    cli
}

/// A scratch home with a copy of a fixture as its database.
struct Home {
    dir: TempDir,
}

impl Home {
    fn with(fixture: &Fixture) -> Home {
        let dir = tempfile::tempdir().expect("a scratch home");
        let home = Home { dir };
        std::fs::create_dir_all(home.db().parent().unwrap()).unwrap();
        std::fs::create_dir_all(home.state()).unwrap();
        std::fs::write(home.db(), fixture_bytes(fixture)).unwrap();
        let fifo = std::ffi::CString::new(home.model().to_str().unwrap()).unwrap();
        // SAFETY: `fifo` is a valid NUL-terminated path for the call's duration.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        home
    }

    fn db(&self) -> PathBuf {
        self.dir.path().join("database").join("nodespace.db")
    }

    /// The redirected home, `NODESPACE_HOME`.
    fn state(&self) -> PathBuf {
        self.dir.path().join("nodespace")
    }

    /// The state folder the daemon keeps under the redirected home.
    fn nodespace_dir(&self) -> PathBuf {
        self.state().join(".nodespace")
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("daemon.sock")
    }

    fn model(&self) -> PathBuf {
        self.dir.path().join("model.gguf")
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("daemon.log")
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(self.log()).unwrap_or_default()
    }

    fn env(&self, command: &mut Command) {
        command
            .env("HOME", self.dir.path())
            .env("NODESPACE_HOME", self.state())
            .env("NODESPACED_SOCKET", self.socket())
            .env("NODESPACED_DB_PATH", self.db())
            .env("NODESPACED_MODEL_PATH", self.model())
            // The command line of a test build is not signed.
            .env("NODESPACE_DEV_ALLOW_UNSIGNED_PEER", "1")
            .env("RUST_LOG", "info");
    }

    /// Start this build's daemon on the database, in `rehearsal` when given.
    fn start(&self, rehearsal: Option<&str>) -> Daemon {
        let _ = std::fs::remove_file(self.socket());
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log())
            .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_nodespaced"));
        self.env(&mut command);
        command
            .env_remove(rehearsal::VARIABLE)
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        if let Some(rehearsal) = rehearsal {
            command.env(rehearsal::VARIABLE, rehearsal);
        }
        Daemon(Some(command.spawn().expect("spawn nodespaced")))
    }

    /// Start the daemon and wait until it serves.
    fn serve(&self, rehearsal: Option<&str>) -> Daemon {
        let mut daemon = self.start(rehearsal);
        let deadline = Instant::now() + TIMEOUT;
        while UnixStream::connect(self.socket()).is_err() {
            if let Some(status) = daemon.child().try_wait().unwrap() {
                panic!(
                    "the daemon exited ({status}) before serving: {}",
                    self.log_text()
                );
            }
            assert!(
                Instant::now() < deadline,
                "the daemon never served: {}",
                self.log_text()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        daemon
    }

    /// Start the daemon on a database it refuses, and return how it exited.
    fn refused(&self, rehearsal: Option<&str>) -> ExitStatus {
        let mut daemon = self.start(rehearsal);
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = daemon.child().try_wait().unwrap() {
                daemon.0 = None;
                return status;
            }
            assert!(
                UnixStream::connect(self.socket()).is_err(),
                "the daemon served a database it should refuse: {}",
                self.log_text()
            );
            assert!(
                Instant::now() < deadline,
                "the daemon never exited: {}",
                self.log_text()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait until the daemon log, which every start appends to, holds `line`
    /// `times` times.
    fn wait_for_log(&self, daemon: &mut Daemon, line: &str, times: usize) {
        let deadline = Instant::now() + TIMEOUT;
        while self.log_text().matches(line).count() < times {
            if let Some(status) = daemon.child().try_wait().unwrap() {
                panic!(
                    "the daemon exited ({status}) before '{line}': {}",
                    self.log_text()
                );
            }
            assert!(
                Instant::now() < deadline,
                "no '{line}' in: {}",
                self.log_text()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A node with its children and comments, read through this build's
    /// command line.
    fn node(&self, id: &str) -> serde_json::Value {
        let mut command = Command::new(cli());
        self.env(&mut command);
        let out = command
            .args(["--json", "node", "get", id, "--comments"])
            .output()
            .expect("run nodespace");
        assert!(
            out.status.success(),
            "nodespace node get {id}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("JSON")
    }

    /// Check through the command line that everything the fixture's release
    /// wrote is there: each node with `content(node)` as its content, its
    /// status and its place under its parent, each comment, and the person's
    /// edit of a built-in skill.
    fn assert_survived(&self, fixture: &Fixture, content: impl Fn(&FixtureNode) -> String) {
        let release = &fixture.release;
        for node in &fixture.nodes {
            let got = self.node(&node.id);
            assert_eq!(got["node"]["content"], content(node), "{release}: {node:?}");
            if let Some(status) = &node.status {
                assert_eq!(
                    got["node"]["properties"]["status"], *status,
                    "{release}: the status of {node:?}"
                );
            }
            if let Some(parent) = &node.parent {
                let children = self.node(parent)["node"]["children"].clone();
                assert!(
                    children
                        .as_array()
                        .is_some_and(|c| c.iter().any(|child| child["id"] == node.id)),
                    "{release}: {node:?} is still under its parent: {children}"
                );
            }
        }
        for comment in &fixture.comments {
            let comments = self.node(&comment.on)["comments"].clone();
            let thread = comments
                .as_array()
                .and_then(|c| c.iter().find(|c| c["id"] == comment.id))
                .unwrap_or_else(|| panic!("{release}: {comment:?} survived: {comments}"));
            assert_eq!(thread["content"], comment.content, "{release}");
            // Each reply is read under its comment, in the order written.
            let replies: Vec<(String, String)> = thread["replies"]
                .as_array()
                .expect("the replies")
                .iter()
                .map(|r| {
                    (
                        r["id"].as_str().unwrap().to_string(),
                        r["content"].as_str().unwrap().to_string(),
                    )
                })
                .collect();
            let written: Vec<(String, String)> = comment
                .replies
                .iter()
                .map(|r| (r.id.clone(), r.content.clone()))
                .collect();
            assert_eq!(replies, written, "{release}: the replies under {comment:?}");
        }
        assert_eq!(
            self.node(&fixture.edited_seed.id)["node"]["content"],
            fixture.edited_seed.content,
            "{release}: the person's edit of a seed stays theirs"
        );
    }

    /// The backups the runner took, each a folder holding the database.
    fn backups(&self) -> Vec<PathBuf> {
        let root = self.nodespace_dir().join("backups");
        let mut found = Vec::new();
        for folder in std::fs::read_dir(&root).into_iter().flatten() {
            for backup in std::fs::read_dir(folder.unwrap().path())
                .into_iter()
                .flatten()
            {
                found.push(backup.unwrap().path());
            }
        }
        found.sort();
        found
    }

    fn failure(&self) -> Option<UpgradeFailure> {
        let text = std::fs::read_to_string(failure_path(&self.db())).ok()?;
        Some(serde_json::from_str(&text).expect("a readable failure record"))
    }

    fn incompatible_marker(&self) -> Option<nodespace_types::IncompatibleDatabase> {
        let name = nodespace_proto::socket::incompatible_database_name(true);
        let text = std::fs::read_to_string(self.nodespace_dir().join(name)).ok()?;
        Some(serde_json::from_str(&text).expect("a readable marker"))
    }
}

/// A running `nodespaced`, killed if a test ends without stopping it.
struct Daemon(Option<Child>);

impl Daemon {
    fn child(&mut self) -> &mut Child {
        self.0.as_mut().expect("a running daemon")
    }

    /// Stop the daemon as the service manager does, and wait for it.
    fn stop(mut self) {
        let mut child = self.0.take().expect("a running daemon");
        // SAFETY: the pid is that of the child this test started and has not reaped.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + TIMEOUT;
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the daemon did not stop");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Kill the daemon as a crash would, with no chance to clean up.
    fn kill(mut self) {
        let mut child = self.0.take().expect("a running daemon");
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// What a database file holds, read with the daemon stopped: its stored level
/// and hash, its measured shape hash, and every node's id, content and version.
#[derive(Debug, PartialEq)]
struct State {
    stored: Option<(u32, String)>,
    hash: String,
    nodes: Vec<(String, String, i64)>,
}

async fn state_of(db: &Path) -> State {
    let database = libsql::Builder::new_local(db).build().await.unwrap();
    let conn = database.connect().unwrap();
    let hash = measure(&conn).await.expect("a measurable shape").hash;
    let stored = match conn
        .query("SELECT level, hash FROM database_shape WHERE id = 1", ())
        .await
    {
        Ok(mut rows) => rows.next().await.unwrap().map(|row| {
            (
                row.get::<i64>(0).unwrap() as u32,
                row.get::<String>(1).unwrap(),
            )
        }),
        Err(_) => None,
    };
    let mut rows = conn
        .query("SELECT id, content, version FROM node ORDER BY id", ())
        .await
        .unwrap();
    let mut nodes = Vec::new();
    while let Some(row) = rows.next().await.unwrap() {
        nodes.push((
            row.get::<String>(0).unwrap(),
            row.get::<String>(1).unwrap(),
            row.get::<i64>(2).unwrap(),
        ));
    }
    State {
        stored,
        hash,
        nodes,
    }
}

/// A reply as stored: its type, content, times, version, author links, the
/// comment it replies to and the node it is under.
#[derive(Debug, PartialEq)]
struct StoredReply {
    node_type: String,
    content: String,
    created_at: String,
    modified_at: String,
    version: i64,
    created_by: Option<String>,
    modified_by: Option<String>,
    reply_to: Option<String>,
    parent: Option<String>,
}

async fn stored_reply(db: &Path, id: &str) -> StoredReply {
    let database = libsql::Builder::new_local(db).build().await.unwrap();
    let conn = database.connect().unwrap();
    let mut rows = conn
        .query(
            "SELECT n.node_type, n.content, n.created_at, n.modified_at, n.version, \
                    (SELECT out_node FROM relationship WHERE in_node = n.id \
                       AND relationship_type = 'created_by'), \
                    (SELECT out_node FROM relationship WHERE in_node = n.id \
                       AND relationship_type = 'modified_by'), \
                    (SELECT out_node FROM relationship WHERE in_node = n.id \
                       AND relationship_type = 'reply_to'), \
                    (SELECT in_node FROM relationship WHERE out_node = n.id \
                       AND relationship_type = 'has_child') \
             FROM node n WHERE n.id = ?1",
            libsql::params![id],
        )
        .await
        .unwrap();
    let row = rows.next().await.unwrap().expect("the reply");
    StoredReply {
        node_type: row.get(0).unwrap(),
        content: row.get(1).unwrap(),
        created_at: row.get(2).unwrap(),
        modified_at: row.get(3).unwrap(),
        version: row.get(4).unwrap(),
        created_by: row.get(5).unwrap(),
        modified_by: row.get(6).unwrap(),
        reply_to: row.get(7).unwrap(),
        parent: row.get(8).unwrap(),
    }
}

/// Link each of `replies` `created_by` and `modified_by` the database's one
/// person, as a build that records authors would have.
async fn author_replies(db: &Path, replies: &[(&FixtureComment, &FixtureReply)]) {
    let database = libsql::Builder::new_local(db).build().await.unwrap();
    let conn = database.connect().unwrap();
    for (_, reply) in replies {
        for (name, reverse) in [("created_by", "created"), ("modified_by", "modified")] {
            let added = conn
                .execute(
                    "INSERT INTO relationship (id, in_node, out_node, relationship_type, \
                     reverse_relationship_type, properties, version, created_at, modified_at) \
                     SELECT ?1, ?2, p.id, ?3, ?4, '{}', 1, n.created_at, n.created_at \
                     FROM node p, node n WHERE p.node_type = 'person' AND n.id = ?2",
                    libsql::params![
                        uuid::Uuid::new_v4().to_string(),
                        reply.id.clone(),
                        name,
                        reverse
                    ],
                )
                .await
                .unwrap();
            assert_eq!(added, 1, "the fixture holds one person");
        }
    }
}

/// Each reply its release wrote as a `comment-reply` child of its comment is,
/// after the upgrade, a comment with a `reply_to` link to that comment and no
/// parent, keeping its content, times, version and authors.
#[tokio::test]
async fn each_reply_becomes_a_comment_replying_to_its_comment() {
    // A release from level 3 on already writes replies as comments.
    for fixture in fixtures().into_iter().filter(|f| f.level < 3) {
        let release = &fixture.release;
        let home = Home::with(&fixture);
        let replies: Vec<(&FixtureComment, &FixtureReply)> = fixture
            .comments
            .iter()
            .flat_map(|c| c.replies.iter().map(move |r| (c, r)))
            .collect();
        assert!(!replies.is_empty(), "{release}: the fixture holds replies");
        // The releases that made the fixtures write no author links; a
        // database whose replies have them keeps them.
        author_replies(&home.db(), &replies).await;
        let mut before = Vec::new();
        for (comment, reply) in &replies {
            let made = stored_reply(&home.db(), &reply.id).await;
            assert_eq!(made.node_type, "comment-reply", "{release}");
            assert_eq!(
                made.parent.as_deref(),
                Some(comment.id.as_str()),
                "{release}"
            );
            assert!(made.created_by.is_some(), "{release}: {made:?}");
            assert_eq!(made.created_by, made.modified_by, "{release}");
            before.push(made);
        }

        home.serve(None).stop();

        for ((comment, reply), made) in replies.iter().zip(before) {
            let after = stored_reply(&home.db(), &reply.id).await;
            assert_eq!(
                after,
                StoredReply {
                    node_type: "comment".to_string(),
                    reply_to: Some(comment.id.clone()),
                    parent: None,
                    ..made
                },
                "{release}: {reply:?}"
            );
        }
        let daemon = home.serve(None);
        home.assert_survived(&fixture, |node| node.content.clone());
        daemon.stop();
    }
}

fn build_level() -> u32 {
    nodespace_core::db::shape_level::build_level().unwrap()
}

fn build_hash() -> String {
    nodespace_core::db::shape_level::build_hash().unwrap()
}

/// The content of a node after an upgrade that ran the rehearsal steps.
fn rehearsed(content: &str) -> String {
    format!("{content}{MARK}")
}

/// A fixture opens in this build as it ships: the content, the edited seed and
/// the shape survive, a backup is taken when there was a level to climb, and a
/// second open changes nothing.
#[tokio::test]
async fn each_fixture_opens_in_this_build() {
    for fixture in fixtures() {
        let home = Home::with(&fixture);
        let before = state_of(&home.db()).await;
        assert_eq!(
            before.hash, fixture.hash,
            "{}: made by its release",
            fixture.release
        );

        let daemon = home.serve(None);
        home.assert_survived(&fixture, |node| node.content.clone());
        daemon.stop();

        let after = state_of(&home.db()).await;
        assert_eq!(after.hash, build_hash(), "{}", fixture.release);
        assert_eq!(
            home.backups().len(),
            usize::from(fixture.level < build_level()),
            "{}: a backup only for an upgrade",
            fixture.release
        );
        assert!(!marker_path(&home.db()).exists());

        home.serve(None).stop();
        assert_eq!(
            state_of(&home.db()).await,
            after,
            "{}: a second open",
            fixture.release
        );
    }
}

/// A fixture upgrades through the running daemon: the steps move the data
/// they name and nothing else, the shape hash is the build's, the backup is
/// the file its release made, and a second open changes nothing.
#[tokio::test]
async fn each_fixture_upgrades_through_the_daemon() {
    for fixture in fixtures() {
        let home = Home::with(&fixture);
        let original = fixture_bytes(&fixture);
        let to = build_level() + LEVELS;

        let daemon = home.serve(Some("upgrade"));
        // The first rehearsal step marks text nodes and leaves the rest.
        home.assert_survived(&fixture, |node| {
            if node.node_type == "text" {
                rehearsed(&node.content)
            } else {
                node.content.clone()
            }
        });
        daemon.stop();

        let after = state_of(&home.db()).await;
        assert_eq!(
            after.stored,
            Some((to, build_hash())),
            "{}",
            fixture.release
        );
        assert_eq!(after.hash, build_hash(), "{}", fixture.release);
        let backups = home.backups();
        assert_eq!(backups.len(), 1, "{}: {backups:?}", fixture.release);
        assert_eq!(
            std::fs::read(backups[0].join("nodespace.db")).unwrap(),
            original,
            "{}: the backup is the file its release made, which that release opens",
            fixture.release
        );
        assert!(
            notice_path(&home.db()).exists(),
            "{}: the notice",
            fixture.release
        );
        assert!(!marker_path(&home.db()).exists());
        assert!(home.failure().is_none());

        home.serve(Some("upgrade")).stop();
        assert_eq!(
            state_of(&home.db()).await,
            after,
            "{}: a second open",
            fixture.release
        );
        assert_eq!(
            home.backups().len(),
            1,
            "{}: no second backup",
            fixture.release
        );
    }
}

/// Check, with the daemon stopped, that each node holds the content its
/// release wrote: a restore undid every step.
async fn assert_content_as_made(home: &Home, fixture: &Fixture) -> State {
    let state = state_of(&home.db()).await;
    for node in &fixture.nodes {
        let (_, content, _) = state
            .nodes
            .iter()
            .find(|(id, _, _)| *id == node.id)
            .expect("the node");
        assert_eq!(*content, node.content, "the steps are undone");
    }
    state
}

/// The database is the fixture again, as a failed upgrade's restore leaves it:
/// its release's shape, no level row, and the content as made.
async fn assert_as_made(home: &Home, fixture: &Fixture) {
    let state = assert_content_as_made(home, fixture).await;
    assert_eq!(state.hash, fixture.hash);
    // A release before level 3 stored no level; a later one stored its own.
    let stored = (fixture.level >= 3).then(|| (fixture.level, fixture.hash.clone()));
    assert_eq!(
        state.stored, stored,
        "the level row of the upgrade went with it"
    );
}

/// A daemon killed in the middle of a step leaves the marker; the next start
/// restores the backup, undoing the step before it, and does not restart in a
/// loop: it opens the database.
#[tokio::test]
async fn a_daemon_killed_mid_step_is_restored_on_the_next_start() {
    let fixture = newest();
    let home = Home::with(&fixture);

    let mut daemon = home.start(Some("wait-in-step"));
    home.wait_for_log(&mut daemon, WAITING, 1);
    daemon.kill();
    assert!(marker_path(&home.db()).exists(), "killed mid-upgrade");
    let killed = state_of(&home.db()).await;
    assert_eq!(killed.stored.map(|(l, _)| l), Some(build_level() + 1));

    // This build as it ships: the backup goes back, undoing the steps before
    // the one killed, and the database opens and is upgraded by the real ones.
    home.serve(None).stop();
    assert!(!marker_path(&home.db()).exists());
    let state = assert_content_as_made(&home, &fixture).await;
    assert_eq!(state.hash, build_hash());
}

/// An interrupted upgrade is retried once on its own; a second interruption
/// waits for the person, and the daemon exits cleanly rather than looping.
#[tokio::test]
async fn an_interruption_is_retried_once_and_a_second_waits() {
    let fixture = newest();
    let home = Home::with(&fixture);

    let mut daemon = home.start(Some("wait-in-step"));
    home.wait_for_log(&mut daemon, WAITING, 1);
    daemon.kill();

    // The one retry, also killed in the step.
    let mut daemon = home.start(Some("wait-in-step"));
    home.wait_for_log(&mut daemon, "retrying the interrupted upgrade once", 1);
    home.wait_for_log(&mut daemon, WAITING, 2);
    daemon.kill();

    let status = home.refused(Some("upgrade"));
    assert!(status.success(), "a refusal is a clean exit: {status}");
    let failure = home.failure().expect("the failure is recorded");
    assert_eq!(failure.reason, UpgradeFailureReason::Interrupted);
    assert_eq!(failure.interruptions, 2);
    assert_eq!(
        home.incompatible_marker().and_then(|m| m.upgrade_failure),
        Some(failure.clone()),
        "recorded for the app"
    );
    assert!(!marker_path(&home.db()).exists());
    assert_as_made(&home, &fixture).await;

    // Not retried until the person asks; then it upgrades.
    assert!(home.refused(Some("upgrade")).success());
    std::fs::remove_file(failure_path(&home.db())).unwrap();
    home.serve(Some("upgrade")).stop();
    assert_eq!(
        state_of(&home.db()).await.stored,
        Some((build_level() + LEVELS, build_hash()))
    );
}

/// A step that fails leaves the database as it was before the upgrade, is
/// recorded with the backup, and is not retried on its own.
#[tokio::test]
async fn a_failed_step_is_restored_and_not_retried() {
    let fixture = newest();
    let home = Home::with(&fixture);

    let status = home.refused(Some("fail-step"));
    assert!(status.success(), "a refusal is a clean exit: {status}");
    let failure = home.failure().expect("the failure is recorded");
    assert_eq!(failure.reason, UpgradeFailureReason::StepFailed);
    assert_eq!(failure.step, Some(build_level() + LEVELS));
    assert!(
        failure.error.contains("fails on purpose"),
        "{}",
        failure.error
    );
    assert!(failure.backup_path.is_some());
    assert!(!marker_path(&home.db()).exists());
    assert_as_made(&home, &fixture).await;

    // The next start, even one whose step would pass, waits for the person.
    assert!(home.refused(Some("upgrade")).success());
    assert_eq!(home.failure(), Some(failure));
    assert_as_made(&home, &fixture).await;
}

/// Too little disk space starts no upgrade: the file is as its release made
/// it, there is no backup, and the next open waits for the person.
#[tokio::test]
async fn too_little_disk_space_leaves_the_database_untouched() {
    let fixture = newest();
    let home = Home::with(&fixture);
    let original = fixture_bytes(&fixture);

    let status = home.refused(Some("no-space"));
    assert!(status.success(), "a refusal is a clean exit: {status}");
    let failure = home.failure().expect("the failure is recorded");
    assert_eq!(failure.reason, UpgradeFailureReason::NotEnoughSpace);
    assert_eq!(std::fs::read(home.db()).unwrap(), original);
    assert!(home.backups().is_empty());
    assert!(!marker_path(&home.db()).exists());

    assert!(home.refused(Some("upgrade")).success());
    assert_eq!(std::fs::read(home.db()).unwrap(), original);
    std::fs::remove_file(failure_path(&home.db())).unwrap();
    home.serve(Some("upgrade")).stop();
    assert_eq!(home.backups().len(), 1);
}
