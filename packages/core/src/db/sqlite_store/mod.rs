use crate::db::events::WriteContext;
use crate::db::fractional_ordering::FractionalOrderCalculator;
use crate::models::{DeleteResult, Node, NodeQuery, NodeUpdate, OrderBy};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use connections::{Connections, ReadConn, WriteGuard};
use serde_json::Value;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use tx::Tx;

/// KNN over-fetch factor: vec0 returns top-k *chunks*, but search results are grouped
/// by node and many chunks map to one node, so we fetch `limit * this` to cover enough
/// distinct nodes.
const EMBEDDING_KNN_OVERFETCH: i64 = 10;
/// The largest `k` a sqlite-vec KNN query accepts (its `SQLITE_VEC_VEC0_K_MAX`).
/// A larger one fails the whole query ("k value in knn query too large"), and
/// `limit * EMBEDDING_KNN_OVERFETCH` passes it from a limit of 410, which search
/// callers reach once they over-fetch for their own filters.
const VEC0_K_MAX: i64 = 4096;
const BM25_MAX_TOKENS: usize = 4;
const BM25_STOP_WORDS: &[&str] = &[
    "a", "an", "the", "is", "are", "was", "were", "be", "been", "being", "have", "has", "had",
    "do", "does", "did", "will", "would", "could", "should", "may", "might", "shall", "can",
    "need", "dare", "ought", "i", "me", "my", "we", "our", "you", "your", "he", "she", "it",
    "they", "them", "their", "what", "which", "who", "whom", "this", "that", "these", "those",
    "to", "of", "in", "on", "at", "by", "for", "with", "about", "as", "how", "when", "where",
    "why",
];

/// Row cap on the candidate scan in `query_nodes_title_stem_fallback` (see
/// that function's doc comment for the full rationale). Without a cap the
/// scan is O(all titled nodes); this bounds it to a fixed cost regardless of
/// table size, at the price of ranking only among the CAP most-recently
/// modified titled nodes rather than every one of them. 500 is chosen to
/// comfortably cover a single user's realistic titled-node count (this
/// fallback only ever sees node types that carry a title, not the whole
/// table) while still capping the now-per-keystroke desktop-search path at a
/// fixed, small hydration cost rather than letting it grow with the
/// database.
const TITLE_STEM_FALLBACK_CANDIDATE_CAP: i64 = 500;

/// Minimum trimmed length of a `title_contains` query for
/// `query_nodes_title_stem_fallback` to run at all. Below this, the caller
/// skips the fallback outright rather than bounding-and-running it.
///
/// The stem comparison is an exact match against a whole stemmed title word,
/// not a prefix match, so a 1-2 character query token is rarely meaningful
/// signal — it only matches a title word whose ENTIRE stem is that same 1-2
/// characters. Merged desktop search fires `query_nodes` on a ~300ms
/// debounce per keystroke, so the very first keystrokes of a search ("d",
/// "dr") would otherwise each pay for a capped-but-nonzero scan+rank pass
/// for essentially no benefit.
const TITLE_STEM_FALLBACK_MIN_QUERY_LEN: usize = 3;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RelationshipRecord {
    pub id: String,
    #[serde(rename = "in")]
    pub in_node: String,
    pub out_node: String,
    pub relationship_type: String,
    #[serde(default)]
    pub properties: Value,
}

impl RelationshipRecord {
    pub fn order(&self) -> f64 {
        self.properties
            .get("order")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
    }
}

/// An optimistic-concurrency mismatch observed by a store write: `node_id`
/// was expected at `expected` but is persisted at `actual`.
///
/// Store methods return it as `Ok(Err(VersionConflict))` rather than as an
/// `anyhow` error (ADR-069 §2a: a version mismatch is an expected outcome, not
/// a transaction failure), so the service maps it to
/// `NodeServiceError::VersionConflict` by type — never by parsing message
/// text — and carries the real versions through to the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionConflict {
    pub node_id: String,
    pub expected: i64,
    pub actual: i64,
}

/// What [`SqliteStore::delete_leaf_atomic`] did.
///
/// A version mismatch is not an outcome here: it is the separate
/// `Ok(Err(VersionConflict))` every OCC store write returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeafDeleteOutcome {
    /// The node had no `has_child` children and was deleted (with its own edges).
    Deleted,
    /// The node was already gone; nothing was written (idempotent).
    NotFound,
    /// The node has `child_count` children as of the write; nothing was deleted.
    /// The caller can re-collect the subtree and retry.
    HasChildren { child_count: u64 },
}

/// What [`SqliteStore::delete_subtree_atomic`] did.
///
/// A version mismatch is not an outcome here: it is the separate
/// `Ok(Err(VersionConflict))` every OCC store write returns.
#[derive(Debug, Clone)]
pub enum SubtreeDeleteOutcome {
    /// The target and every descendant were deleted; these are the nodes
    /// removed, as read under the write guard.
    Deleted(Vec<Node>),
    /// The target was already gone; nothing was written (idempotent).
    NotFound,
    /// The target's subtree as of the write is not the set the caller passed:
    /// a node moved out of it or into it after the caller collected it.
    /// Nothing was deleted. The caller re-collects the subtree, repeats any
    /// check it made against it, and retries.
    SubtreeChanged,
    /// A merge's comments cannot move to the node that remains: it takes no
    /// comments. Nothing was written. Carries the reason.
    CommentsCannotMove(String),
}

impl std::fmt::Display for VersionConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "version conflict on node '{}': expected {}, actual {}",
            self.node_id, self.expected, self.actual
        )
    }
}

impl std::error::Error for VersionConflict {}

/// Which tree invariant a refused write would have broken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeInvariantRule {
    /// A node holding `member_of` would sit below a `has_child` parent — only
    /// root nodes may hold collection membership (ADR-059 §2).
    MemberOfNotRoot,
    /// A node whose type is always a root would gain a `has_child` parent
    /// (ADR-089, `must_be_root`).
    MustBeRoot,
    /// A node whose type takes no children would gain one (ADR-089,
    /// `children: none`).
    ChildrenNone,
    /// A node would gain a child of a type its own type refuses (ADR-089,
    /// `any_except`).
    ChildNotAllowed,
    /// A node whose type needs a parent of a named type would have another
    /// parent, or none (ADR-089, `must_have_parent_of`).
    ParentRequired,
    /// The write would make a node its own `has_child` ancestor.
    Cycle,
}

impl TreeInvariantRule {
    /// The rule's stable wire name, carried to clients as structured data.
    /// It also prefixes the refusal's message, matching the structural
    /// triggers' `RAISE` text so every path that refuses a rule reads the same.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MemberOfNotRoot => "member_of_not_root",
            Self::MustBeRoot => "must_be_root",
            Self::ChildrenNone => "children_none",
            Self::ChildNotAllowed => "child_not_allowed",
            Self::ParentRequired => "parent_required",
            Self::Cycle => "cycle",
        }
    }
}

/// A write refused because it would break a tree invariant.
///
/// Store guards return it inside their `anyhow::Error`; the service recovers
/// it by type (`NodeServiceError::from_store`) — never by parsing message
/// text — so a client learns which rule fired and which nodes were involved,
/// and can tell the refusal apart from a database failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeInvariantViolation {
    pub rule: TreeInvariantRule,
    /// The node the write would have left in violation. `None` for a node
    /// refused on create: it was never written, so it has no id to look up.
    pub node_id: Option<String>,
    /// The other nodes involved: for `MemberOfNotRoot` on a reparent or merge,
    /// the collections the node belongs to (empty when the refused write is
    /// the membership itself); for `Cycle`, the node on the other end of the
    /// edge that would have closed the cycle.
    pub related_ids: Vec<String>,
    /// Human-readable explanation, including what the caller can do about it.
    pub detail: String,
}

impl TreeInvariantViolation {
    /// Giving a parent to a node whose type is always a root. `declared_by`
    /// is the type that declares the rule: the node's own, or one it extends.
    /// `node_id` is `None` only for a node refused before it was given an id.
    pub fn must_be_root(declared_by: &str, node_id: Option<&str>) -> Self {
        let subject = match node_id {
            Some(id) => format!("{} '{}'", declared_by, id),
            None => format!("a new {}", declared_by),
        };
        let reason = if crate::models::CoreNodeType::Collection.is_exactly(declared_by) {
            "collections nest through member_of, not has_child (ADR-059 §2)".to_string()
        } else {
            format!(
                "{} is always a root",
                crate::utils::with_indefinite_article(declared_by)
            )
        };
        Self {
            rule: TreeInvariantRule::MustBeRoot,
            node_id: node_id.map(str::to_string),
            related_ids: Vec::new(),
            detail: format!("{} cannot have a parent; {}", subject, reason),
        }
    }

    /// Giving a child to `parent`, whose type takes none. `declared_by` is
    /// the type that declares the rule.
    pub(crate) fn children_none(
        declared_by: &str,
        parent: structure::Placed<'_>,
        child: structure::Placed<'_>,
    ) -> Self {
        Self {
            rule: TreeInvariantRule::ChildrenNone,
            node_id: parent.id.map(str::to_string),
            related_ids: child.id.map(str::to_string).into_iter().collect(),
            detail: format!(
                "{} cannot have children; {} is a leaf",
                parent.describe(),
                crate::utils::with_indefinite_article(declared_by)
            ),
        }
    }

    /// Giving `parent` a child of a type its own type refuses.
    pub(crate) fn child_not_allowed(
        declared_by: &str,
        parent: structure::Placed<'_>,
        child: structure::Placed<'_>,
    ) -> Self {
        Self {
            rule: TreeInvariantRule::ChildNotAllowed,
            node_id: child.id.map(str::to_string),
            related_ids: parent.id.map(str::to_string).into_iter().collect(),
            detail: format!(
                "{} cannot be a child of {}; {} does not take {} as a child",
                child.describe(),
                parent.describe(),
                crate::utils::with_indefinite_article(declared_by),
                crate::utils::with_indefinite_article(child.node_type)
            ),
        }
    }

    /// Placing `child` under a parent its type does not allow, or under
    /// none. `allowed` is the types its rule names.
    pub(crate) fn parent_required(
        declared_by: &str,
        allowed: &[String],
        parent: Option<structure::Placed<'_>>,
        child: structure::Placed<'_>,
    ) -> Self {
        let placement = match parent {
            Some(parent) => format!("cannot sit under {}", parent.describe()),
            None => "cannot be a root".to_string(),
        };
        Self {
            rule: TreeInvariantRule::ParentRequired,
            node_id: child.id.map(str::to_string),
            related_ids: parent
                .and_then(|p| p.id)
                .map(str::to_string)
                .into_iter()
                .collect(),
            detail: format!(
                "{} {}; {} must have a parent of type: {}",
                child.describe(),
                placement,
                crate::utils::with_indefinite_article(declared_by),
                allowed.join(", ")
            ),
        }
    }

    /// A member of `collection_ids` that has, or would gain, a parent.
    pub fn member_of_not_root(
        node_id: impl Into<String>,
        collection_ids: Vec<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            rule: TreeInvariantRule::MemberOfNotRoot,
            node_id: Some(node_id.into()),
            related_ids: collection_ids,
            detail: detail.into(),
        }
    }

    /// The write would make `node_id` its own ancestor through `other_id`.
    pub fn cycle(
        node_id: impl Into<String>,
        other_id: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            rule: TreeInvariantRule::Cycle,
            node_id: Some(node_id.into()),
            related_ids: vec![other_id.into()],
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for TreeInvariantViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.rule.as_str(), self.detail)
    }
}

impl std::error::Error for TreeInvariantViolation {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreOperation {
    Created,
    Updated,
    Deleted,
}

#[derive(Debug, Clone)]
pub struct StoreChange {
    pub operation: StoreOperation,
    pub node: Node,
    pub source: Option<String>,
    pub previous_node: Option<Node>,
    pub playbook_context: Option<crate::db::events::PlaybookExecutionContext>,
    /// The write context of the writer that made the change, carried onto
    /// the event the notifier builds from it.
    pub write_context: WriteContext,
}

pub type StoreNotifier = Arc<dyn Fn(StoreChange) + Send + Sync>;

/// Register the statically-linked `sqlite-vec` extension as a SQLite auto-extension so
/// every connection opened afterwards has the `vec0` virtual-table module available.
/// Runs exactly once per process and must complete before any real store connection is
/// opened — `SqliteStore::new` awaits it first. `pub` so tests/tooling that open a raw
/// libsql connection (bypassing `SqliteStore::new`) to create the schema directly can
/// register `vec0` too, since `create_schema` creates a vec0 table.
///
/// Ordering is critical: libsql lazily calls `sqlite3_config(SQLITE_CONFIG_SERIALIZED)`
/// on its first `connect()` (via a process-global `Once`), and `sqlite3_config` fails
/// once SQLite has been initialized. Registering an auto-extension auto-initializes
/// SQLite, so we open (and drop) a throwaway in-memory libsql connection FIRST to run
/// libsql's config, THEN register. Doing this in a single async `OnceCell` keeps the two
/// steps atomic so concurrent `new()` calls can't interleave the warm-up and the
/// registration.
pub async fn ensure_sqlite_vec_registered() {
    /// The libsql FFI signature for a SQLite extension entry point.
    type EntryPoint = unsafe extern "C" fn(
        *mut libsql::ffi::sqlite3,
        *mut *const std::os::raw::c_char,
        *const libsql::ffi::sqlite3_api_routines,
    ) -> std::os::raw::c_int;

    static VEC_INIT: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    VEC_INIT
        .get_or_init(|| async {
            // Warm up libsql so its one-time sqlite3_config(SERIALIZED) runs before we
            // auto-initialize SQLite via sqlite3_auto_extension.
            if let Ok(db) = libsql::Builder::new_local(":memory:").build().await {
                let _ = db.connect();
            }
            // SAFETY: the `sqlite-vec` crate declares `sqlite3_vec_init` as a zero-arg
            // `extern "C"` fn, but its real C entry point has the 3-arg SQLite signature
            // `EntryPoint`. We transmute via `*const ()` to that true signature — the same
            // pattern the crate's own rusqlite example uses — and hand it to
            // `sqlite3_auto_extension`, which expects exactly that type.
            unsafe {
                let entry: EntryPoint =
                    std::mem::transmute(sqlite_vec::sqlite3_vec_init as *const ());
                libsql::ffi::sqlite3_auto_extension(Some(entry));
            }
        })
        .await;
}

/// **Why the workspace's tests run under nextest, one process per test**
/// (`rust:test` in `package.json`): the bundled SQLite
/// fork this crate links (`libsql-ffi`'s vendored `SQLite3MultipleCiphers`
/// amalgamation) has a real, unsynchronized data race in its WAL-manager
/// singleton, verified by reading the vendored C source directly:
///
/// ```c
/// RefCountedWalManager *make_sqlite3_wal_manager_rc() {
///     static int initialized = 0;
///     static RefCountedWalManager manager = { 0 };
///     if (!initialized) { manager.is_static = 1; manager.ref = ...; manager.n = 1; initialized = 1; }
///     return &manager;
/// }
/// ```
///
/// `make_sqlite3_wal_manager_rc` is called from `sqlite3_open_v2` (via
/// `openDatabase`) on every connection open, and `clone_wal_manager`'s
/// refcount bump (`p->n += 1`, also unguarded) fires on every pager attach —
/// open time, and again on any later WAL-mode switch. None of this is
/// covered by SQLite's own `SQLITE_CONFIG_SERIALIZED` mutexes: it runs
/// before `sqlite3_open_v2` reaches SQLite's internal locking at all. Two
/// connections opening at genuinely the same instant on separate OS threads
/// can race that check-then-act, or torn-write the shared refcount,
/// corrupting a struct every connection in the process then shares —
/// including connections that opened cleanly and never personally raced
/// anything. The corrupted state is a process-global struct that ordinary
/// SQLite operations (not just opens) read, which matches every symptom
/// observed: `SQLITE_MISUSE` ("bad parameter or other API misuse") on a
/// `PRAGMA`, a query, or a transaction rollback, at `SqliteStore::new()`/
/// `create_test_service()` setup time and against already-established
/// connections mid-test, with no code change between a failing and passing
/// run of the identical test. No crash was ever captured under a debugger,
/// so this is the strongest available explanation given the vendored source
/// and the observed failure shapes, not a confirmed-by-backtrace mechanism.
///
/// This is vendored C we cannot patch. This crate is the only workspace
/// member with a DIRECT `libsql`/`libsql-ffi` dependency, but `libsql-ffi`
/// is also linked TRANSITIVELY into `nodespace-agent`, `nodespace-daemon`,
/// and `nodespace-cli` (`cargo tree -i libsql-ffi`): each has its own
/// non-`#[ignore]`d tests that call `SqliteStore::new()` directly, both in
/// `tests/*.rs` integration targets and, more heavily, in `#[cfg(test)]`
/// unit tests inside `nodespace-agent`'s and `nodespace-daemon`'s own
/// `--lib` targets — `nodespace-agent`'s lib alone runs 621 tests in one
/// binary, not the "tens of tests" a prior version of this comment assumed
/// made the race negligible there.
///
/// That reachability is no longer theoretical: reproduced directly, once
/// in 100 `--test-threads=16` runs of `nodespace-agent`'s lib suite (a
/// setup-time `NodeService::new()` panic — `QueryFailed("Failed to query
/// nodes")` — with no code change between that run and every surrounding
/// passing run of the identical test; the exact failure shape this crate's
/// own root-caused issue described). `nodespace-daemon`'s lib and every
/// integration target named in that investigation stayed clean across
/// ~190 further runs at the same thread count, but per the "no guarded
/// region narrower than the whole process" reasoning two paragraphs below
/// (established from this crate's own prior narrow-fix failure), a clean
/// run elsewhere is the low-probability-but-nonzero outcome the vendored
/// bug predicts at these suites' smaller sizes, not evidence those targets
/// are unexposed. All three crates therefore get the same treatment as this
/// one.
///
/// In production there is exactly one `SqliteStore` per daemon lifetime, so
/// the race needs genuine test-suite concurrency (many independent stores
/// opening across real OS threads) to trigger — confirmed empirically:
/// `--test-threads=1` was 100% clean across 50+ consecutive runs, while
/// `--test-threads=16` reproduced the failure in roughly 5-15% of runs. A
/// prior attempt at a narrower fix (a mutex around just the connection-open
/// call, in `connections.rs`) did not hold up: one clean 40-run verification
/// still failed twice, including once on an ordinary query against an
/// already-open connection nowhere near an open call — evidence the
/// corruption isn't bounded to the instant of opening, so there is no
/// principled guarded region narrower than "every operation on every
/// connection, for the life of the process".
///
/// That is exactly the boundary a process draws. The race is between threads
/// sharing one copy of the vendored globals; cargo-nextest runs every test in
/// its own process, so no two stores ever share them — the same shape as
/// production, one store per process — while the suite still runs at full
/// parallelism. Before nextest, these crates ran at `--test-threads=1`,
/// which was clean but serialized several thousand tests. Under nextest the
/// workspace suite ran clean across repeated full-parallelism runs (see
/// ADR-047's 2026-09-26 amendment). A plain `cargo test` of these crates at
/// more than one thread reintroduces the race; use `bun run rust:test`.
/// Outcome of the `node_title_fts` staleness check, so that "a healthy index
/// was left alone" is observable to a test. See
/// [`SqliteStore::backfill_title_fts_if_stale`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TitleFtsRepair {
    /// The index already matched `node`; nothing was written.
    AlreadyHealthy,
    /// The index disagreed with `node` and was cleared and refilled.
    Refilled,
}

pub struct SqliteStore {
    /// The store's SQLite connections. Reachable only through
    /// [`SqliteStore::write`] / [`SqliteStore::read`] — the raw handles live in
    /// the `connections` submodule precisely so that the sibling modules of
    /// this one cannot reach around them. See that module's doc comment.
    conns: Connections,
    notifier: Option<StoreNotifier>,
    /// The database file this store opened.
    path: PathBuf,
}

impl SqliteStore {
    pub async fn new(db_path: PathBuf) -> Result<Self> {
        // Register sqlite-vec (once per process) BEFORE opening any connection,
        // so every connection — the writer here and every reader minted later —
        // picks up the `vec0` module. See `ensure_sqlite_vec_registered`.
        ensure_sqlite_vec_registered().await;

        // A database the upgrade runner is changing, or left mid-upgrade, is
        // not opened: only the runner may touch it until its marker is gone.
        if crate::db::upgrade::upgrade_in_progress(&db_path) {
            return Err(crate::db::schema::SchemaMismatch::of_level(
                crate::db::shape_level::LevelRefusal::UpgradeRunning,
            )
            .into());
        }

        let conns = Connections::open(&db_path).await?;

        // Bootstrap runs through the writer guard like any other write. The
        // read pool is still empty at this point and only fills on first use,
        // so no reader connection can exist before the schema is created.
        Self::initialize_schema(&*conns.write().await).await?;

        Ok(Self {
            conns,
            notifier: None,
            path: db_path,
        })
    }

    /// The database file this store opened.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// This database's name in the remote-tool approval records
    /// (`crate::tool_approvals`): its file's path.
    pub fn approval_scope(&self) -> String {
        self.path.display().to_string()
    }

    /// Ends the remote-tool approval a write of `id` can change, as the write
    /// is made: before the read-back whose notification reports it, which can
    /// fail, find the node gone or be cancelled after the write has landed.
    /// The write is of type `written_type` as written; `previous_type` is what
    /// the node was before it, when it had one (a write that retypes a schema
    /// away ends every record of the database, as one that retypes a node into
    /// a schema does).
    pub(crate) fn end_tool_approval(
        &self,
        id: &str,
        previous_type: Option<&str>,
        written_type: &str,
    ) {
        Self::end_tool_approval_in(&self.approval_scope(), id, previous_type, written_type);
    }

    /// [`Self::end_tool_approval`] for the database named `scope`, for a
    /// caller that cannot borrow the store.
    pub(crate) fn end_tool_approval_in(
        scope: &str,
        id: &str,
        previous_type: Option<&str>,
        written_type: &str,
    ) {
        if let Some(previous) = previous_type.filter(|p| *p != written_type) {
            crate::tool_approvals::written(scope, id, previous);
        }
        crate::tool_approvals::written(scope, id, written_type);
    }

    /// The type stored for `id`, read on the connection that holds the write
    /// guard (so no other write lands between this read and the one it
    /// precedes); `None` when there is no such node.
    pub(crate) async fn stored_node_type(
        conn: &libsql::Connection,
        id: &str,
    ) -> Result<Option<String>> {
        let mut rows = conn
            .query(
                "SELECT node_type FROM node WHERE id = ?1",
                libsql::params![id.to_string()],
            )
            .await
            .context("Failed to read the stored node type")?;
        Ok(match rows.next().await? {
            Some(row) => Some(row.get::<String>(0)?),
            None => None,
        })
    }

    /// Acquire exclusive use of the writer connection. See
    /// [`Connections::write`] — in particular, the guard is NOT re-entrant.
    pub(crate) async fn write(&self) -> WriteGuard<'_> {
        self.conns.write().await
    }

    /// Check out a reader connection. See [`Connections::read`].
    ///
    /// A cursor derived from this checkout owns the connection until it drops,
    /// so a store method must not call another store method while one is still
    /// live — that pins two connections where one would do. Drain the cursor
    /// into an owned value and let it drop first. See [`ReadRows`].
    pub(crate) async fn read(&self) -> Result<ReadConn> {
        self.conns.read().await
    }

    /// The reader-checkout high-water mark, for tests that assert a call path
    /// holds no more connections than it needs. See [`ReaderGauge`].
    #[cfg(test)]
    pub(crate) fn readers_in_flight(&self) -> &connections::ReaderGauge {
        self.conns.readers_in_flight()
    }

    /// Record the shape this database holds as its stored shape hash, once
    /// seeding has run ([`crate::db::shape_level`]). A database that records no
    /// level is left as it is.
    pub async fn refresh_stored_shape_hash(&self) -> Result<bool> {
        let db = self.write().await;
        crate::db::shape_level::refresh_stored_hash(&db).await
    }

    /// The shape level of this database, for a daemon that embeds core: the
    /// level it records, or for a database an earlier build created, the level
    /// its shape hash places it at, with the last upgrade the runner made to
    /// it. An open database is always at this build's level, since an open
    /// refuses any other.
    pub async fn shape_level(&self) -> Result<crate::db::shape_level::ShapeLevel> {
        let conn = self.read().await?;
        match crate::db::shape_level::place(conn.connection()).await? {
            crate::db::shape_level::Placement::Build(level) => {
                Ok(crate::db::shape_level::ShapeLevel {
                    last_upgrade: crate::db::shape_level::last_upgrade(conn.connection()).await?,
                    ..level
                })
            }
            crate::db::shape_level::Placement::Refused(refusal) => {
                Err(anyhow::anyhow!("{refusal}"))
            }
            crate::db::shape_level::Placement::Unknown(_)
            | crate::db::shape_level::Placement::Upgradable { .. }
            | crate::db::shape_level::Placement::Undecided => Err(anyhow::anyhow!(
                "this database's shape level could not be found"
            )),
        }
    }

    async fn initialize_schema(conn: &libsql::Connection) -> Result<()> {
        crate::db::schema::create_schema(conn)
            .await
            .context("Failed to create database schema")?;

        Self::backfill_title_fts_if_stale(conn).await?;

        Ok(())
    }

    /// FTS5 index-integrity repair for `node_title_fts`. The triggers index
    /// writes as they happen, so a healthy database stays in sync on its own —
    /// but the index and `node` can still diverge if a write is interrupted, or
    /// if rows reach `node` by a path the triggers did not see (a bulk restore,
    /// or a `VACUUM` that renumbers rowids). A desynced index silently omits
    /// those rows from title search forever, so refill from `node` when the two
    /// disagree — but ONLY then, so a healthy DB does not re-index on every
    /// startup.
    ///
    /// The index is PARTIAL: only titled rows are indexed, so the healthy count
    /// is `count(*) FROM node WHERE nullif(title, '') IS NOT NULL`, not
    /// `count(*) FROM node`. Comparing against the plain node count would call a
    /// correct index stale on every startup of any database holding a single
    /// child node.
    ///
    /// This compares CARDINALITY, so an index holding the right number of wrong
    /// rows reads as healthy: it catches truncation and partial writes, not
    /// substitution.
    ///
    /// The index is STANDALONE rather than external-content, so `'rebuild'` is
    /// not available (it re-derives rows from a content table this index does not
    /// have) — and would be wrong anyway, since it cannot express the NULL-title
    /// skip. Repair is therefore an explicit delete-and-refill from `node`.
    ///
    /// `count(*) FROM node_title_fts` is a real row count, since the table
    /// owns its rows.
    ///
    /// Returns whether it repaired. A needless repair still produces a correct
    /// index, so inspecting the resulting rows cannot distinguish "was already
    /// healthy" from "was rebuilt under a write lock, as it will be on every
    /// future open". Convergence is exactly that distinction, so it has to be
    /// reported to be testable.
    async fn backfill_title_fts_if_stale(conn: &libsql::Connection) -> Result<TitleFtsRepair> {
        let count = |sql: &'static str| async move {
            let mut r = conn.query(sql, ()).await?;
            let n: i64 = r
                .next()
                .await?
                .map(|row| row.get(0))
                .transpose()?
                .unwrap_or(0);
            Ok::<i64, anyhow::Error>(n)
        };
        let indexed = count("SELECT count(*) FROM node_title_fts")
            .await
            .context("Failed to count indexed title FTS docs")?;
        // MUST match the triggers' guard in `schema.rs` exactly. If this
        // predicate is narrower or wider than theirs, a correctly-maintained
        // index reports stale on every open and refills itself forever.
        let titled_count = count("SELECT count(*) FROM node WHERE nullif(title, '') IS NOT NULL")
            .await
            .context("Failed to count titled node rows")?;
        if indexed != titled_count {
            Self::refill_title_fts(conn).await?;
            return Ok(TitleFtsRepair::Refilled);
        }
        Ok(TitleFtsRepair::AlreadyHealthy)
    }

    /// Clear and refill `node_title_fts` from `node`, as ONE transaction.
    ///
    /// The atomicity is the point. Repair is two statements — a DELETE and a
    /// refill — and `backfill_title_fts_if_stale` runs after `create_schema` has
    /// committed, so without an explicit transaction these execute in
    /// autocommit. A crash between them would leave the index EMPTY: not the
    /// stale state the repair was called to fix, but a strictly worse one,
    /// where every entity lookup silently returns nothing. (It would
    /// self-correct on the next open, since an empty index fails the count
    /// check too — but only after however long that takes.)
    ///
    /// `BEGIN IMMEDIATE` and the unconditional rollback-on-failure follow
    /// `create_schema`'s reasoning: take the write lock up front rather than
    /// lazily, and never leave an open transaction on the store's one
    /// long-lived writer connection, which would fail every later write on it
    /// for the life of the process.
    async fn refill_title_fts(conn: &libsql::Connection) -> Result<()> {
        conn.execute("BEGIN IMMEDIATE", ())
            .await
            .context("Failed to begin title FTS5 refill transaction")?;

        let body = async {
            conn.execute("DELETE FROM node_title_fts", ())
                .await
                .context("Failed to clear title FTS5 index")?;
            conn.execute(
                // Same `nullif` predicate as the triggers and the staleness
                // count. All three must agree: if the refill indexes rows the
                // count does not expect, the repair never converges and every
                // open rebuilds the whole index under a write lock.
                "INSERT INTO node_title_fts(rowid, id, title) \
                 SELECT rowid, id, title FROM node WHERE nullif(title, '') IS NOT NULL",
                (),
            )
            .await
            .context("Failed to backfill title FTS5 index")?;
            Ok::<(), anyhow::Error>(())
        };

        if let Err(e) = body.await {
            let _ = conn.execute("ROLLBACK", ()).await;
            return Err(e);
        }

        if let Err(e) = conn
            .execute("COMMIT", ())
            .await
            .context("Failed to commit title FTS5 refill transaction")
        {
            let _ = conn.execute("ROLLBACK", ()).await;
            return Err(e);
        }
        Ok(())
    }

    pub fn set_notifier(&mut self, notifier: StoreNotifier) {
        self.notifier = Some(notifier);
    }

    fn notify(&self, change: StoreChange) {
        if let Some(notifier) = &self.notifier {
            notifier(change);
        }
    }

    /// Reject a `node_type` that no schema node declares.
    ///
    /// Reads the schema row live on `conn` — the connection (or transaction)
    /// the caller is about to write through — rather than a snapshot taken
    /// when the store was opened. A type registered by `create_schema` at any
    /// point in the store's lifetime is therefore accepted, a deleted one is
    /// rejected, and a schema created earlier in the same transaction is seen.
    async fn validate_node_type(conn: &libsql::Connection, node_type: &str) -> Result<()> {
        if node_type.is_empty() {
            return Err(anyhow::anyhow!("Node type cannot be empty"));
        }
        // `schema` is the type of the schema nodes themselves.
        if crate::models::CoreNodeType::Schema.is_exactly(node_type) {
            return Ok(());
        }
        let mut rows = conn
            .query(
                &format!(
                    "SELECT 1 FROM node WHERE id = ?1 AND {}",
                    crate::db::schema::is_exactly_sql(
                        "node_type",
                        crate::models::CoreNodeType::Schema
                    )
                ),
                libsql::params![node_type],
            )
            .await
            .context("Failed to look up the schema for a node type")?;
        if rows.next().await?.is_some() {
            return Ok(());
        }
        Err(anyhow::anyhow!(
            "Invalid node type '{}': no schema declares it",
            node_type
        ))
    }

    /// [`Self::validate_node_type`] for every distinct type in a batch, so a
    /// bulk insert pays one lookup per type rather than one per row. Types are
    /// checked in first-seen order, so a batch with several unknown types
    /// always reports the same one.
    async fn validate_node_types<'a>(
        conn: &libsql::Connection,
        node_types: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let mut seen = HashSet::new();
        let distinct: Vec<&str> = node_types
            .into_iter()
            .filter(|node_type| seen.insert(*node_type))
            .collect();
        for node_type in distinct {
            Self::validate_node_type(conn, node_type).await?;
        }
        Ok(())
    }

    /// Reject any `lifecycle_status` outside the supported allow-list before it
    /// reaches a SQL write. The only supported values are `"active"` and
    /// `"archived"` (local deletion is a hard delete, so there is no `"deleted"`
    /// state). Guarding here — the single point every INSERT/UPDATE of the column
    /// flows through — structurally prevents an unsupported value (e.g. from a
    /// play action or API caller) from letting hidden nodes resurface in
    /// full-text and semantic search.
    fn validate_lifecycle_status(status: &str) -> Result<()> {
        if crate::models::is_valid_lifecycle_status(status) {
            return Ok(());
        }
        Err(anyhow::anyhow!(
            "Invalid lifecycle_status '{}'. Valid values: {:?}",
            status,
            crate::models::LIFECYCLE_STATUSES
        ))
    }

    pub fn close(&self) -> Result<()> {
        Ok(())
    }

    fn row_to_node(row: &libsql::Row) -> Result<Node> {
        let id: String = row.get(0)?;
        let node_type: String = row.get(1)?;
        let content: String = row.get(2)?;
        let properties_str: String = row.get(3)?;
        let title: Option<String> = row.get(4)?;
        let lifecycle_status: String = row.get(5)?;
        let version: i64 = row.get(6)?;
        let created_at_str: String = row.get(7)?;
        let modified_at_str: String = row.get(8)?;

        let properties: Value = serde_json::from_str(&properties_str)
            .with_context(|| format!("Invalid properties JSON on node {id}"))?;
        let created_at = DateTime::parse_from_rfc3339(&created_at_str)
            .with_context(|| format!("Invalid created_at timestamp: {}", created_at_str))?
            .with_timezone(&Utc);
        let modified_at = DateTime::parse_from_rfc3339(&modified_at_str)
            .with_context(|| format!("Invalid modified_at timestamp: {}", modified_at_str))?
            .with_timezone(&Utc);

        Ok(Node {
            id,
            node_type,
            content,
            version,
            created_at,
            modified_at,
            properties,
            mentions: Vec::new(),
            mentioned_in: Vec::new(),
            title,
            lifecycle_status,
        })
    }

    fn row_to_relationship(row: &libsql::Row) -> Result<RelationshipRecord> {
        let id: String = row.get(0)?;
        let in_node: String = row.get(1)?;
        let out_node: String = row.get(2)?;
        let relationship_type: String = row.get(3)?;
        let props_str: String = row.get(4)?;
        let properties: Value = serde_json::from_str(&props_str)
            .with_context(|| format!("Invalid properties JSON on relationship {id}"))?;
        Ok(RelationshipRecord {
            id,
            in_node,
            out_node,
            relationship_type,
            properties,
        })
    }

    async fn query_nodes_from_sql(
        &self,
        sql: &str,
        params: impl libsql::params::IntoParams,
    ) -> Result<Vec<Node>> {
        let mut rows = self
            .read()
            .await?
            .query(sql, params)
            .await
            .context("Failed to query nodes")?;
        let mut nodes = Vec::new();
        while let Some(row) = rows.next().await? {
            nodes.push(Self::row_to_node(&row)?);
        }
        Ok(nodes)
    }

    /// Run a scalar `SELECT COUNT(*) ...` and return the single result column.
    /// The counting counterpart to `query_nodes_from_sql`: used wherever a
    /// caller needs a total without materializing (or transferring) full
    /// `Node` rows.
    async fn count_from_sql(
        &self,
        sql: &str,
        params: impl libsql::params::IntoParams,
    ) -> Result<i64> {
        let mut rows = self
            .read()
            .await?
            .query(sql, params)
            .await
            .context("Failed to count nodes")?;
        let row = rows
            .next()
            .await?
            .ok_or_else(|| anyhow::anyhow!("No result for count"))?;
        Ok(row.get::<i64>(0).unwrap_or(0))
    }
}

/// An edge's `$.order`, read from column `idx` of `row`: `None` for an edge
/// with no order.
///
/// `json_extract` returns a JSON number written without a fraction or
/// exponent (`{"order": 5}`) as an INTEGER and any other (`5.0`) as a REAL,
/// and the driver's `f64` conversion panics on anything but a REAL, so read
/// the raw value and take either kind.
fn edge_order(row: &libsql::Row, idx: i32) -> Result<Option<f64>> {
    match row.get_value(idx)? {
        libsql::Value::Null => Ok(None),
        libsql::Value::Real(order) => Ok(Some(order)),
        libsql::Value::Integer(order) => Ok(Some(order as f64)),
        other => Err(anyhow::anyhow!("edge order is not a number: {other:?}")),
    }
}

// The remaining `impl SqliteStore` methods are split by concern into these
// child modules; each is an additional `impl SqliteStore` block over the same
// struct. See ADR-053 groundwork (node CRUD / relationships / embeddings / search).
mod authors;
pub(crate) use authors::refuse_author_link;
pub use authors::{AuthorLinkRefused, FilledAuthors, NotAPerson};
mod conflicts;
pub(crate) use conflicts::MergeWrite;
mod connections;
mod embedding_roots;
mod embeddings;
pub(crate) use embeddings::{composite_similarity_score, cosine_similarity};
mod nodes;
pub(crate) use nodes::{comment_move_refusal, CreateTimes, NodeMove};
pub use nodes::{BulkNodeRow, ChildPlacement, KnowledgeListing, ResolvedEntity};
mod relationship_paths;
pub(crate) use relationship_paths::path_reaches_condition;
pub use relationship_paths::PathReach;
mod relationships;
pub(crate) use relationships::declaration_out_node;
pub use relationships::BulkHasChildOutcome;
mod search;
mod seed_updates;
mod structure;
pub(crate) use structure::Placed;
pub(crate) mod tx;
mod type_ancestry;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    /// The typed tree-invariant refusal inside a store error.
    fn tree_violation(err: &anyhow::Error) -> &TreeInvariantViolation {
        err.chain()
            .find_map(|e| e.downcast_ref::<TreeInvariantViolation>())
            .unwrap_or_else(|| panic!("expected a TreeInvariantViolation, got: {err:#}"))
    }

    async fn create_test_store() -> Result<(Arc<SqliteStore>, TempDir)> {
        use crate::services::NodeService;

        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("test.db");
        let mut store_arc = Arc::new(SqliteStore::new(db_path).await?);

        let _ = NodeService::new(&mut store_arc)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to initialize NodeService: {}", e))?;

        Ok((store_arc, temp_dir))
    }

    /// Run [`SqliteStore::move_children_to_parent_in_tx`] as its own
    /// transaction, the way the store-level tests below exercise it.
    async fn move_children_to_parent(
        store: &SqliteStore,
        new_parent_id: &str,
        children: &[(&str, i64)],
    ) -> Result<Vec<f64>> {
        let new_parent_id = new_parent_id.to_string();
        let children: Vec<(String, i64)> = children
            .iter()
            .map(|(id, ver)| (id.to_string(), *ver))
            .collect();
        store
            .with_transaction(move |tx| {
                Box::pin(async move {
                    let refs: Vec<(&str, i64)> = children
                        .iter()
                        .map(|(id, ver)| (id.as_str(), *ver))
                        .collect();
                    // A conflict must fail the closure, not return `Ok`, or
                    // `with_transaction` would commit the edges already swapped.
                    SqliteStore::move_children_to_parent_in_tx(tx, &new_parent_id, &refs)
                        .await?
                        .map_err(anyhow::Error::new)
                })
            })
            .await
    }

    /// Reopening a database this build created must be a no-op that preserves
    /// its data: `create_schema` is all-`IF NOT EXISTS`, so the second open
    /// adds nothing and drops nothing.
    #[tokio::test]
    async fn reopening_an_existing_db_preserves_its_data() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("existing.db");

        {
            let store = SqliteStore::new(db_path.clone()).await?;
            store
                .write()
                .await
                .execute(
                    "INSERT INTO node (id, node_type, content, created_at, modified_at) \
                     VALUES ('m', 'text', 'keep', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    (),
                )
                .await?;
        }

        let store = SqliteStore::new(db_path).await?;
        let mut rows = store
            .read()
            .await?
            .query("SELECT content FROM node WHERE id = 'm'", ())
            .await?;
        let content: String = rows
            .next()
            .await?
            .expect("the row written before reopening must still be there")
            .get(0)?;
        assert_eq!(content, "keep");
        Ok(())
    }

    /// Ids matching `title` in the title FTS index, for the title-index tests
    /// below. Queries the index directly rather than through a search API,
    /// because what is under test is the index's contents, not a ranking.
    async fn title_fts_ids(store: &Arc<SqliteStore>, term: &str) -> Result<Vec<String>> {
        let mut rows = store
            .read()
            .await?
            .query(
                "SELECT id FROM node_title_fts WHERE node_title_fts MATCH ?1",
                libsql::params![term],
            )
            .await?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next().await? {
            ids.push(row.get::<String>(0)?);
        }
        Ok(ids)
    }

    async fn title_fts_row_count(store: &Arc<SqliteStore>) -> Result<i64> {
        let mut rows = store
            .read()
            .await?
            .query("SELECT count(*) FROM node_title_fts", ())
            .await?;
        Ok(rows
            .next()
            .await?
            .expect("count(*) always returns a row")
            .get(0)?)
    }

    /// Index rows for one node id. Scoped per-node because `create_test_store`
    /// seeds core schema nodes, which carry titles and so legitimately occupy
    /// the index — an absolute row count would assert on that seed rather than
    /// on the node under test.
    /// How many rows the title index SHOULD hold, computed from `node`.
    ///
    /// Deliberately spells the predicate out a third time rather than reusing
    /// the production query: a test that asks the code under test what the
    /// right answer is cannot detect the code changing its mind. This pins the
    /// intended shape — every titled row, where "titled" excludes both NULL and
    /// '' — so a production predicate drifting in EITHER direction shows up as
    /// a mismatch.
    async fn expected_title_fts_rows(store: &Arc<SqliteStore>) -> Result<i64> {
        let mut rows = store
            .read()
            .await?
            .query(
                "SELECT count(*) FROM node WHERE title IS NOT NULL AND title != ''",
                (),
            )
            .await?;
        Ok(rows
            .next()
            .await?
            .expect("count(*) always returns a row")
            .get(0)?)
    }

    async fn title_fts_rows_for(store: &Arc<SqliteStore>, id: &str) -> Result<i64> {
        let mut rows = store
            .read()
            .await?
            .query(
                "SELECT count(*) FROM node_title_fts WHERE id = ?1",
                libsql::params![id],
            )
            .await?;
        Ok(rows
            .next()
            .await?
            .expect("count(*) always returns a row")
            .get(0)?)
    }

    /// The index is PARTIAL: a node whose `title` is NULL must never appear in
    /// it. FTS5 has no partial-index syntax, so this is trigger logic, and
    /// getting it wrong silently fills the entity index with body nodes —
    /// exactly the noise a title index exists to avoid.
    #[tokio::test]
    async fn title_fts_skips_null_titles() -> Result<()> {
        let (store, _t) = create_test_store().await?;

        store
            .write()
            .await
            .execute(
                "INSERT INTO node (id, node_type, content, title, created_at, modified_at) \
                 VALUES ('titled', 'text', 'body', 'Northwind Trading', \
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                (),
            )
            .await?;
        // Same term in `content`, but NULL title: this is the row that must not
        // be indexed. It is what separates "which node IS Northwind" from
        // "which nodes mention Northwind".
        store
            .write()
            .await
            .execute(
                "INSERT INTO node (id, node_type, content, title, created_at, modified_at) \
                 VALUES ('untitled', 'text', 'northwind trading mentioned here', NULL, \
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                (),
            )
            .await?;

        assert_eq!(
            title_fts_ids(&store, "northwind").await?,
            vec!["titled".to_string()],
            "only the titled node belongs in the title index; the NULL-title node \
             matches the same term in its content and must still be absent"
        );
        // Membership, not just matchability. FTS5 indexes a NULL title as a row
        // with no terms, which no MATCH can return — so the assertion above
        // still passes if the NULL guard is dropped and the row is indexed
        // empty. Only a row count catches that, and an unindexed NULL title is
        // what keeps this index one-row-per-entity.
        assert_eq!(
            title_fts_rows_for(&store, "untitled").await?,
            0,
            "a NULL-title node must not occupy a row in the title index at all, \
             even an empty one that matches no term"
        );
        assert_eq!(title_fts_rows_for(&store, "titled").await?, 1);
        Ok(())
    }

    /// The transition that a conditional delete would get wrong: a node whose
    /// title is cleared must LEAVE the index, not keep a stale name. The update
    /// trigger deletes unconditionally and only then re-inserts under the
    /// NULL guard, so clearing a title removes the row.
    #[tokio::test]
    async fn title_fts_removes_a_node_whose_title_becomes_null() -> Result<()> {
        let (store, _t) = create_test_store().await?;

        store
            .write()
            .await
            .execute(
                "INSERT INTO node (id, node_type, content, title, created_at, modified_at) \
                 VALUES ('n', 'text', 'body', 'Contoso Ltd', \
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                (),
            )
            .await?;
        assert_eq!(
            title_fts_ids(&store, "contoso").await?,
            vec!["n".to_string()],
            "fixture must be indexed first, or the clearing below proves nothing"
        );

        store
            .write()
            .await
            .execute("UPDATE node SET title = NULL WHERE id = 'n'", ())
            .await?;

        assert!(
            title_fts_ids(&store, "contoso").await?.is_empty(),
            "a node whose title became NULL must be removed from the title index, \
             not left behind under its old name"
        );
        assert_eq!(
            title_fts_rows_for(&store, "n").await?,
            0,
            "the row must be gone from the index, not merely unmatched by this term"
        );
        Ok(())
    }

    /// The opposite transition, which a delete-only trigger would get wrong:
    /// a node that GAINS a title must enter the index. `compute_title()` fills
    /// `title` in after the insert for title-templated types, so an entity's
    /// first appearance in this index is routinely an UPDATE, not an INSERT.
    #[tokio::test]
    async fn title_fts_indexes_a_node_that_gains_a_title() -> Result<()> {
        let (store, _t) = create_test_store().await?;

        store
            .write()
            .await
            .execute(
                "INSERT INTO node (id, node_type, content, title, created_at, modified_at) \
                 VALUES ('n', 'text', 'body', NULL, \
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                (),
            )
            .await?;
        assert_eq!(title_fts_rows_for(&store, "n").await?, 0);

        store
            .write()
            .await
            .execute("UPDATE node SET title = 'Fabrikam Inc' WHERE id = 'n'", ())
            .await?;

        assert_eq!(
            title_fts_ids(&store, "fabrikam").await?,
            vec!["n".to_string()],
            "a node that gained a title must become findable by it"
        );
        Ok(())
    }

    /// The commonest real transition: a titled node is renamed. This is what a
    /// title-templated instance does whenever a property feeding its template
    /// changes, so it happens far more often than gaining or losing a title.
    /// The old name must stop matching, the new one must start, and the node
    /// must still occupy exactly one row — a re-insert without the preceding
    /// delete would leave it matchable under both names at once.
    #[tokio::test]
    async fn title_fts_reindexes_a_renamed_node() -> Result<()> {
        let (store, _t) = create_test_store().await?;

        store
            .write()
            .await
            .execute(
                "INSERT INTO node (id, node_type, content, title, created_at, modified_at) \
                 VALUES ('n', 'text', 'body', 'Northwind Trading', \
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                (),
            )
            .await?;

        store
            .write()
            .await
            .execute("UPDATE node SET title = 'Contoso Ltd' WHERE id = 'n'", ())
            .await?;

        assert!(
            title_fts_ids(&store, "northwind").await?.is_empty(),
            "the old name must stop matching after a rename"
        );
        assert_eq!(
            title_fts_ids(&store, "contoso").await?,
            vec!["n".to_string()],
            "the new name must match after a rename"
        );
        assert_eq!(
            title_fts_rows_for(&store, "n").await?,
            1,
            "a renamed node must hold exactly one index row, not one per name it has had"
        );
        Ok(())
    }

    /// An empty-string title is "no title", not a title that happens to be
    /// blank. `compute_title()` reaches `Some("")` by two routes — a
    /// `titleTemplate` whose fields are all absent, and `strip_markdown("")` on
    /// an empty task — and `'' IS NOT NULL`, so only the `nullif` in the
    /// triggers keeps those rows out. Without it they are indexed as term-less
    /// rows: matched by nothing, but occupying the index and breaking the
    /// one-row-per-entity invariant the design rests on.
    #[tokio::test]
    async fn title_fts_skips_empty_string_titles() -> Result<()> {
        let (store, _t) = create_test_store().await?;

        store
            .write()
            .await
            .execute(
                "INSERT INTO node (id, node_type, content, title, created_at, modified_at) \
                 VALUES ('blank', 'text', 'body', '', \
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                (),
            )
            .await?;
        assert_eq!(
            title_fts_rows_for(&store, "blank").await?,
            0,
            "an empty-string title must not occupy a row, exactly as a NULL one does not"
        );

        // And the same transition the NULL case pins: a real title emptied out
        // must leave the index rather than linger under its old name.
        store
            .write()
            .await
            .execute(
                "INSERT INTO node (id, node_type, content, title, created_at, modified_at) \
                 VALUES ('emptied', 'text', 'body', 'Fabrikam Inc', \
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                (),
            )
            .await?;
        assert_eq!(title_fts_rows_for(&store, "emptied").await?, 1);

        store
            .write()
            .await
            .execute("UPDATE node SET title = '' WHERE id = 'emptied'", ())
            .await?;

        assert!(
            title_fts_ids(&store, "fabrikam").await?.is_empty(),
            "a title emptied to '' must stop matching its old name"
        );
        assert_eq!(
            title_fts_rows_for(&store, "emptied").await?,
            0,
            "a title emptied to '' must leave the index entirely"
        );
        Ok(())
    }

    /// Deleting a node must take its title row with it, or the index hands back
    /// ids that no longer resolve.
    #[tokio::test]
    async fn title_fts_drops_a_deleted_node() -> Result<()> {
        let (store, _t) = create_test_store().await?;

        store
            .write()
            .await
            .execute(
                "INSERT INTO node (id, node_type, content, title, created_at, modified_at) \
                 VALUES ('n', 'text', 'body', 'Tailspin Toys', \
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                (),
            )
            .await?;
        assert_eq!(title_fts_rows_for(&store, "n").await?, 1);

        store
            .write()
            .await
            .execute("DELETE FROM node WHERE id = 'n'", ())
            .await?;

        assert_eq!(
            title_fts_rows_for(&store, "n").await?,
            0,
            "a deleted node must not leave its title behind in the index"
        );
        Ok(())
    }

    /// The staleness repair must not fire on a healthy database that merely
    /// holds NULL-title rows. The index is partial, so the correct comparison
    /// is against `count(*) WHERE title IS NOT NULL`; comparing against the
    /// plain node count would call this database stale and refill it on every
    /// single open.
    #[tokio::test]
    async fn title_fts_backfill_treats_null_titles_as_healthy() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("partial.db");

        {
            let store = SqliteStore::new(db_path.clone()).await?;
            store
                .write()
                .await
                .execute(
                    "INSERT INTO node (id, node_type, content, title, created_at, modified_at) \
                     VALUES ('a', 'text', 'body', 'Northwind Trading', \
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    (),
                )
                .await?;
            store
                .write()
                .await
                .execute(
                    "INSERT INTO node (id, node_type, content, title, created_at, modified_at) \
                     VALUES ('b', 'text', 'child body', NULL, \
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    (),
                )
                .await?;
            // An empty-string title counts as untitled on BOTH sides of the
            // staleness comparison. If the trigger guard and the count
            // predicate ever disagree about '', this row makes a healthy
            // database refill itself on every single open.
            store
                .write()
                .await
                .execute(
                    "INSERT INTO node (id, node_type, content, title, created_at, modified_at) \
                     VALUES ('c', 'text', 'blank title', '', \
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    (),
                )
                .await?;
        }

        // Reopening runs the staleness check. One titled node, two not.
        let store = Arc::new(SqliteStore::new(db_path).await?);
        assert_eq!(
            title_fts_row_count(&store).await?,
            1,
            "the NULL-title and empty-title rows must stay out of the index across a reopen"
        );
        assert_eq!(
            title_fts_ids(&store, "northwind").await?,
            vec!["a".to_string()]
        );
        // The row count above cannot tell "left alone" from "refilled with the
        // same row"; the repair verdict can.
        assert_eq!(
            SqliteStore::backfill_title_fts_if_stale(&*store.write().await).await?,
            TitleFtsRepair::AlreadyHealthy,
            "a database with NULL and empty titles is healthy and must not be refilled"
        );
        Ok(())
    }

    /// The repair path itself: an index desynced from `node` (a bulk restore,
    /// an interrupted write, a VACUUM that renumbered rowids) must be refilled
    /// on open — and refilled to the PARTIAL shape, not to every node.
    #[tokio::test]
    async fn title_fts_backfill_repairs_a_desynced_index() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("desynced.db");

        {
            let store = SqliteStore::new(db_path.clone()).await?;
            store
                .write()
                .await
                .execute(
                    "INSERT INTO node (id, node_type, content, title, created_at, modified_at) \
                     VALUES ('a', 'text', 'body', 'Northwind Trading', \
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    (),
                )
                .await?;
            store
                .write()
                .await
                .execute(
                    "INSERT INTO node (id, node_type, content, title, created_at, modified_at) \
                     VALUES ('b', 'text', 'child body', NULL, \
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    (),
                )
                .await?;
            // An empty-title row, present while the index is REPAIRED rather
            // than only while it is maintained by triggers. This is what makes
            // the refill's predicate observable: the healthy-path test seeds
            // '' but never desyncs, and the desync test used to seed only a
            // real title and NULL, so a refill that indexed '' rows satisfied
            // both while still disagreeing with the staleness count forever.
            store
                .write()
                .await
                .execute(
                    "INSERT INTO node (id, node_type, content, title, created_at, modified_at) \
                     VALUES ('c', 'text', 'blank title', '', \
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    (),
                )
                .await?;
            // Desync the index behind the triggers' back, standing in for a
            // restore or interrupted write.
            store
                .write()
                .await
                .execute("DELETE FROM node_title_fts", ())
                .await?;
        }

        let store = Arc::new(SqliteStore::new(db_path.clone()).await?);
        assert_eq!(
            title_fts_ids(&store, "northwind").await?,
            vec!["a".to_string()],
            "a desynced title index must be refilled on open"
        );
        assert_eq!(
            title_fts_row_count(&store).await?,
            1,
            "the refill must reinstate only titled rows — not every node, and not \
             the empty-title one either"
        );

        // Convergence: after a repair, the index must satisfy the very check
        // that triggered it, so the next open does nothing.
        //
        // Asserting the row count is NOT enough, in either direction. A repair
        // that runs needlessly still leaves a correct index behind, so the rows
        // look identical whether the database was healthy or was just rebuilt
        // under a write lock — as it would be on every open, forever. Only the
        // repair's own verdict distinguishes them.
        drop(store);
        let reopened = Arc::new(SqliteStore::new(db_path).await?);
        assert_eq!(
            title_fts_row_count(&reopened).await?,
            expected_title_fts_rows(&reopened).await?,
            "the repaired index must hold exactly the titled rows"
        );
        assert_eq!(
            SqliteStore::backfill_title_fts_if_stale(&*reopened.write().await).await?,
            TitleFtsRepair::AlreadyHealthy,
            "a just-repaired index must satisfy the staleness check it was \
             repaired for; anything else means the refill and the count use \
             different predicates and every open rebuilds the whole index"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_collection_members_recursive_includes_subcollection_members() -> Result<()> {
        // members of a SUB-collection must be returned for the parent.
        // member_of stores in_node = member/child, out_node = collection/parent;
        // add_to_collection(member, collection) creates that edge.
        let (store, _t) = create_test_store().await?;

        let parent = Node::new("collection".to_string(), "Parent".to_string(), json!({}));
        let parent_id = parent.id.clone();
        store.create_node(parent, None, None).await?;

        let sub = Node::new("collection".to_string(), "Sub".to_string(), json!({}));
        let sub_id = sub.id.clone();
        store.create_node(sub, None, None).await?;
        store
            .add_to_collection(&sub_id, &parent_id, &json!({}))
            .await?; // Sub member_of Parent

        let direct = Node::new("text".to_string(), "direct member".to_string(), json!({}));
        let direct_id = direct.id.clone();
        store.create_node(direct, None, None).await?;
        store
            .add_to_collection(&direct_id, &parent_id, &json!({}))
            .await?;

        let nested = Node::new("text".to_string(), "nested member".to_string(), json!({}));
        let nested_id = nested.id.clone();
        store.create_node(nested, None, None).await?;
        store
            .add_to_collection(&nested_id, &sub_id, &json!({}))
            .await?; // member of the SUB only

        let members = store
            .get_collection_members_recursive(&parent_id, false)
            .await?;
        assert!(
            members.contains(&nested_id),
            "a member of a sub-collection must be returned for the parent (was silently dropped); got {members:?}"
        );
        assert!(members.contains(&direct_id), "direct member missing");
        assert!(
            members.contains(&sub_id),
            "sub-collection itself is a member of the parent"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_bulk_create_mentions_skips_dangling_links() -> Result<()> {
        // a `[[link]]` to a node that wasn't imported (or a typo) is an FK
        // violation (relationship.out_node REFERENCES node(id), foreign_keys ON).
        // The whole-batch transaction used to roll back on the first dangling link
        // — losing EVERY mention. Now dangling pairs are skipped and the valid ones
        // still land.
        let (store, _t) = create_test_store().await?;

        let a = Node::new("text".to_string(), "doc A".to_string(), json!({}));
        let a_id = a.id.clone();
        store.create_node(a, None, None).await?;

        let b = Node::new("text".to_string(), "doc B".to_string(), json!({}));
        let b_id = b.id.clone();
        store.create_node(b, None, None).await?;

        // One valid mention (A→B) interleaved with two dangling ones (targets that
        // don't exist). Pre-fix the whole batch failed; now only the valid lands.
        let created = store
            .bulk_create_mentions(&[
                (a_id.clone(), "ghost-1".to_string()),
                (a_id.clone(), b_id.clone()),
                (a_id.clone(), "ghost-2".to_string()),
            ])
            .await?;
        assert_eq!(
            created, 1,
            "the valid mention must be created despite the dangling ones"
        );

        let out = store.get_outgoing_mentions(&a_id).await?;
        assert!(out.contains(&b_id), "A→B mention must exist; got {out:?}");
        assert!(
            !out.iter().any(|t| t.starts_with("ghost-")),
            "dangling mentions must NOT have been created; got {out:?}"
        );

        // A batch that is ENTIRELY dangling is a no-op (0 created), not an error.
        let none = store
            .bulk_create_mentions(&[(a_id.clone(), "ghost-3".to_string())])
            .await?;
        assert_eq!(
            none, 0,
            "an all-dangling batch creates nothing and does not error"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_member_of_cycle_is_rejected() -> Result<()> {
        // collection hierarchy is a DAG. With `B member_of A`, adding
        // `A member_of B` would close a cycle and must be rejected.
        let (store, _t) = create_test_store().await?;

        let a = Node::new("collection".to_string(), "A".to_string(), json!({}));
        let a_id = a.id.clone();
        store.create_node(a, None, None).await?;
        let b = Node::new("collection".to_string(), "B".to_string(), json!({}));
        let b_id = b.id.clone();
        store.create_node(b, None, None).await?;

        store.add_to_collection(&b_id, &a_id, &json!({})).await?; // B member_of A

        // Adding A member_of B closes the cycle → error.
        let err = store
            .validate_no_member_of_cycle(&a_id, &b_id)
            .await
            .expect_err("A member_of B must be rejected as a cycle");
        assert!(err.to_string().contains("collection_cycle"));

        // A self-edge is a cycle.
        assert!(store
            .validate_no_member_of_cycle(&a_id, &a_id)
            .await
            .is_err());

        // A non-cyclic hierarchy edge is allowed (B member_of A already holds; a
        // fresh unrelated parent is fine).
        let c = Node::new("collection".to_string(), "C".to_string(), json!({}));
        let c_id = c.id.clone();
        store.create_node(c, None, None).await?;
        assert!(store
            .validate_no_member_of_cycle(&a_id, &c_id)
            .await
            .is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn test_add_to_collection_rejects_hierarchy_cycle() -> Result<()> {
        // The raw store path is reached directly (e.g. by markdown import), so it
        // must reject a collection-membership edge that closes a hierarchy cycle on
        // its own, not only via the service path.
        let (store, _t) = create_test_store().await?;

        let a = Node::new("collection".to_string(), "A".to_string(), json!({}));
        let a_id = a.id.clone();
        store.create_node(a, None, None).await?;
        let b = Node::new("collection".to_string(), "B".to_string(), json!({}));
        let b_id = b.id.clone();
        store.create_node(b, None, None).await?;

        store.add_to_collection(&a_id, &b_id, &json!({})).await?; // A member_of B (valid)

        // B member_of A would close the cycle → rejected at the store chokepoint.
        let err = store
            .add_to_collection(&b_id, &a_id, &json!({}))
            .await
            .expect_err("a cyclic collection membership must be rejected by add_to_collection");
        assert!(err.to_string().contains("collection_cycle"), "got: {err}");

        // A content member (no member_of descendants) is unaffected by the guard.
        let root = Node::new("text".to_string(), "root".to_string(), json!({}));
        let root_id = root.id.clone();
        store.create_node(root, None, None).await?;
        assert!(store
            .add_to_collection(&root_id, &a_id, &json!({}))
            .await?
            .is_some());
        Ok(())
    }

    #[tokio::test]
    async fn test_root_only_content_membership_is_enforced() -> Result<()> {
        // ADR-059 §2: a content node may be `member_of` a collection only when it
        // is a root node (no `has_child` parent). Enforced in `add_to_collection`,
        // so every single-add path is gated — including the CLI (which routes
        // through `ops::collection_ops` → `add_to_collection`).
        let (store, _t) = create_test_store().await?;

        let coll = Node::new("collection".to_string(), "Coll".to_string(), json!({}));
        let coll_id = coll.id.clone();
        store.create_node(coll, None, None).await?;

        // A ROOT content node can be filed. (criterion: root content succeeds)
        let root_text = Node::new("text".to_string(), "root doc".to_string(), json!({}));
        let root_id = root_text.id.clone();
        store.create_node(root_text, None, None).await?;
        assert!(
            store
                .add_to_collection(&root_id, &coll_id, &json!({}))
                .await?
                .is_some(),
            "a root content node must be fileable into a collection"
        );

        // An INTERIOR content node (has a `has_child` parent) is REJECTED. This is
        // the CLI-path regression: filing an interior node into any collection is
        // refused with an actionable, node-naming error.
        let interior = store
            .create_child_node_atomic(&root_id, "text", "an interior child", json!({}), None)
            .await?;
        let err = store
            .add_to_collection(&interior.id, &coll_id, &json!({}))
            .await
            .expect_err("an interior content node must not be fileable into a collection");
        let violation = tree_violation(&err);
        assert_eq!(violation.rule, TreeInvariantRule::MemberOfNotRoot);
        assert_eq!(violation.node_id.as_deref(), Some(interior.id.as_str()));

        // The GENERIC relationship path is gated too. A `member_of` edge created
        // with an explicit `order` — the CLI `relationship create --edge-data`,
        // the play `add_relationship` action, and
        // `NodeService::create_relationship`'s non-auto-order fork — routes through
        // `create_generic_relationship`, which must reject an interior node just as
        // `add_to_collection` does. (Regression for the bypass where adding one
        // `order` JSON key skipped the guard.)
        let err_generic = store
            .create_generic_relationship(
                &interior.id,
                &coll_id,
                "member_of",
                None,
                &json!({"order": 5.0}),
            )
            .await
            .expect_err("member_of via the generic path must reject an interior node");
        assert_eq!(
            tree_violation(&err_generic).rule,
            TreeInvariantRule::MemberOfNotRoot,
            "generic-path rejection must carry the same rule"
        );
        // A non-member_of generic edge is unaffected by the rule.
        assert!(
            store
                .create_generic_relationship(&interior.id, &root_id, "mentions", None, &json!({}))
                .await
                .is_ok(),
            "the root-only rule must not touch non-member_of generic edges"
        );

        // Person-node membership is EXEMPT — it makes the person a member of the
        // collection rather than filing the person as content — even when the
        // person node is interior.
        let interior_person = store
            .create_child_node_atomic(&root_id, "person", "", json!({}), None)
            .await?;
        assert!(
            store
                .add_to_collection(&interior_person.id, &coll_id, &json!({}))
                .await
                .is_ok(),
            "person-node member_of edges are exempt from the root-only rule"
        );

        // Collections nest through member_of, and are always roots: an
        // interior collection cannot be created to file in the first place.
        let nested_coll = Node::new("collection".to_string(), "Nested".to_string(), json!({}));
        let nested_coll_id = nested_coll.id.clone();
        store.create_node(nested_coll, None, None).await?;
        assert!(
            store
                .add_to_collection(&nested_coll_id, &coll_id, &json!({}))
                .await
                .is_ok(),
            "a root collection may nest in another"
        );
        let err = store
            .create_child_node_atomic(&root_id, "collection", "Interior", json!({}), None)
            .await
            .expect_err("a collection cannot be created under a parent");
        assert_eq!(tree_violation(&err).rule, TreeInvariantRule::MustBeRoot);

        // End-to-end: a task inside a filed project still works. The project
        // ROOT is filed into the collection; the task lives under it as an
        // interior node and carries NO membership of its own — it is grouped with
        // its root. Creating it must succeed (it is not a membership write).
        let project = Node::new("project".to_string(), "Project".to_string(), json!({}));
        let project_id = project.id.clone();
        store.create_node(project, None, None).await?;
        store
            .add_to_collection(&project_id, &coll_id, &json!({}))
            .await?; // project root filed
        let task = store
            .create_child_node_atomic(&project_id, "task", "a task", json!({}), None)
            .await?;
        assert!(
            store.get_node_memberships(&task.id).await?.is_empty(),
            "an interior task under a filed project holds no membership of its own"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_bulk_root_only_membership_is_enforced() -> Result<()> {
        // The bulk path (`bulk_add_to_collections`) is what a batched caller
        // calls directly, so the same rule must gate incoming edges.
        let (store, _t) = create_test_store().await?;

        let coll = Node::new("collection".to_string(), "Coll".to_string(), json!({}));
        let coll_id = coll.id.clone();
        store.create_node(coll, None, None).await?;

        let r1 = Node::new("text".to_string(), "root 1".to_string(), json!({}));
        let r1_id = r1.id.clone();
        store.create_node(r1, None, None).await?;
        let r2 = Node::new("text".to_string(), "root 2".to_string(), json!({}));
        let r2_id = r2.id.clone();
        store.create_node(r2, None, None).await?;

        // An all-root batch applies cleanly.
        let created = store
            .bulk_add_to_collections(&[
                (r1_id.clone(), coll_id.clone()),
                (r2_id.clone(), coll_id.clone()),
            ])
            .await?;
        assert_eq!(created.len(), 2, "both root memberships must be created");

        // A batch containing ONE interior node is refused (bulk-path parity): an
        // incoming non-root membership edge cannot slip in via the bulk path.
        let interior = store
            .create_child_node_atomic(&r1_id, "text", "interior child", json!({}), None)
            .await?;
        let r3 = Node::new("text".to_string(), "root 3".to_string(), json!({}));
        let r3_id = r3.id.clone();
        store.create_node(r3, None, None).await?;
        let err = store
            .bulk_add_to_collections(&[
                (r3_id.clone(), coll_id.clone()),
                (interior.id.clone(), coll_id.clone()),
            ])
            .await
            .expect_err("a bulk batch with an interior node must be refused");
        assert!(
            err.to_string().contains(&interior.id),
            "the rejection must name the offending interior node; got: {err}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_bulk_add_skips_collection_hierarchy_cycle() -> Result<()> {
        // The bulk path is a batched caller's direct entry point, and a cyclic
        // collection pair (concurrently written by two devices) can land
        // there. It must skip the cycle-forming edge — never write a collection as a
        // descendant of itself — while still applying the batch's valid edges.
        let (store, _t) = create_test_store().await?;

        let mk_coll = |name: &str| Node::new("collection".to_string(), name.to_string(), json!({}));

        // Cross-batch: A is already a member of B (so A is a descendant of B).
        let a = mk_coll("A");
        let a_id = a.id.clone();
        store.create_node(a, None, None).await?;
        let b = mk_coll("B");
        let b_id = b.id.clone();
        store.create_node(b, None, None).await?;
        let first = store
            .bulk_add_to_collections(&[(a_id.clone(), b_id.clone())])
            .await?;
        assert_eq!(first.len(), 1, "A member_of B is a valid first edge");

        // A later batch carries the cycle-closing B member_of A plus a valid edge.
        let root = Node::new("text".to_string(), "root".to_string(), json!({}));
        let root_id = root.id.clone();
        store.create_node(root, None, None).await?;
        let created = store
            .bulk_add_to_collections(&[
                (b_id.clone(), a_id.clone()), // cycle: B would become a descendant of itself
                (root_id.clone(), a_id.clone()),
            ])
            .await?;
        assert_eq!(
            created.len(),
            1,
            "only the valid root membership lands; the cyclic edge is skipped"
        );
        assert!(
            created.iter().all(|(_, member, _, _)| member != &b_id),
            "the cyclic B member_of A edge must not be created"
        );

        // Intra-batch: both opposing edges arrive in ONE batch. The cycle check runs
        // against the transaction, so the second edge sees the first and is skipped.
        let c = mk_coll("C");
        let c_id = c.id.clone();
        store.create_node(c, None, None).await?;
        let d = mk_coll("D");
        let d_id = d.id.clone();
        store.create_node(d, None, None).await?;
        let both = store
            .bulk_add_to_collections(&[(c_id.clone(), d_id.clone()), (d_id.clone(), c_id.clone())])
            .await?;
        assert_eq!(
            both.len(),
            1,
            "one direction lands; the same-batch reverse edge is skipped as a cycle"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_reparent_guard_rejects_moving_a_member_under_a_parent() -> Result<()> {
        // ADR-059 §2 (reparent side): the store's `move_node` chokepoint rejects
        // giving a `has_child` parent to a node that holds a `member_of` edge, so
        // the service `move_node` reparent path is covered (the bulk path,
        // `bulk_create_has_child`, calls the same guard). Non-members move
        // freely; move-to-root is allowed; collection and person nodes are exempt.
        let (store, _t) = create_test_store().await?;

        let coll = Node::new("collection".to_string(), "Coll".to_string(), json!({}));
        let coll_id = coll.id.clone();
        store.create_node(coll, None, None).await?;

        let parent = Node::new("text".to_string(), "parent".to_string(), json!({}));
        let parent_id = parent.id.clone();
        store.create_node(parent, None, None).await?;

        // A root member cannot be moved under a parent.
        let member = Node::new("text".to_string(), "root member".to_string(), json!({}));
        let member_id = member.id.clone();
        store.create_node(member, None, None).await?;
        store
            .add_to_collection(&member_id, &coll_id, &json!({}))
            .await?;
        let err = store
            .move_node(&member_id, Some(&parent_id), None)
            .await
            .expect_err("store must reject reparenting a collection member");
        let violation = tree_violation(&err);
        assert_eq!(violation.rule, TreeInvariantRule::MemberOfNotRoot);
        assert_eq!(violation.node_id.as_deref(), Some(member_id.as_str()));
        assert_eq!(
            violation.related_ids,
            vec![coll_id.clone()],
            "rejection must name the collection"
        );

        // Moving the same member to root is allowed (the guard only fires on gaining a parent).
        assert!(
            store.move_node(&member_id, None, None).await.is_ok(),
            "moving a member to root must be allowed"
        );

        // A non-member node moves under a parent freely.
        let plain = Node::new("text".to_string(), "plain".to_string(), json!({}));
        let plain_id = plain.id.clone();
        store.create_node(plain, None, None).await?;
        assert!(
            store
                .move_node(&plain_id, Some(&parent_id), None)
                .await
                .is_ok(),
            "a non-member node must move under a parent freely"
        );

        // Person-node membership is exempt: an interior person member is allowed.
        let person = Node::new("person".to_string(), String::new(), json!({}));
        let person_id = person.id.clone();
        store.create_node(person, None, None).await?;
        store
            .add_to_collection(&person_id, &coll_id, &json!({}))
            .await?;
        assert!(
            store
                .move_node(&person_id, Some(&parent_id), None)
                .await
                .is_ok(),
            "person-node membership is exempt from the reparent rule"
        );

        // The bulk attach path (`bulk_create_has_child`) is gated
        // too, symmetric with the forward `bulk_add_to_collections` guard: a batch
        // that would give a parent to a root member is rejected.
        let bulk_member = Node::new("text".to_string(), "bulk member".to_string(), json!({}));
        let bulk_member_id = bulk_member.id.clone();
        store.create_node(bulk_member, None, None).await?;
        store
            .add_to_collection(&bulk_member_id, &coll_id, &json!({}))
            .await?;
        let plain2 = Node::new("text".to_string(), "plain2".to_string(), json!({}));
        let plain2_id = plain2.id.clone();
        store.create_node(plain2, None, None).await?;
        let bulk_err = store
            .bulk_create_has_child(&[
                (parent_id.clone(), plain2_id.clone(), 1.0),
                (parent_id.clone(), bulk_member_id.clone(), 2.0),
            ])
            .await
            .expect_err("bulk_create_has_child must reject attaching a root member to a parent");
        let violation = tree_violation(&bulk_err);
        assert_eq!(violation.rule, TreeInvariantRule::MemberOfNotRoot);
        assert_eq!(violation.node_id.as_deref(), Some(bulk_member_id.as_str()));
        Ok(())
    }

    #[tokio::test]
    async fn test_append_order_uses_negative_sibling_not_default() -> Result<()> {
        // appending after a sibling whose order is <= 0 must compute from
        // that real max, not fall back to the first-item default. A sibling at
        // -1.0 (a legitimate prepend result) → next order 0.0 (= -1.0 + 1.0), NOT
        // the buggy 1.0 the `last_order > 0.0` sentinel produced.
        let (store, _t) = create_test_store().await?;

        let coll = Node::new("collection".to_string(), "C".to_string(), json!({}));
        let cid = coll.id.clone();
        store.create_node(coll, None, None).await?;
        let m = Node::new("text".to_string(), "m".to_string(), json!({}));
        let mid = m.id.clone();
        store.create_node(m, None, None).await?;
        store.add_to_collection(&mid, &cid, &json!({})).await?; // member_of: in_node=member, out_node=collection

        store
            .write()
            .await
            .execute(
                "UPDATE relationship SET properties = json_set(properties, '$.order', -1.0) \
                 WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = 'member_of'",
                libsql::params![mid.clone(), cid.clone()],
            )
            .await?;

        let next = store.get_next_member_order(&cid).await?;
        assert_eq!(
            next, 0.0,
            "append after a sibling at -1.0 should be 0.0, not the 1.0 first-item default"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_persisted_version_distinguishes_missing_from_present() -> Result<()> {
        // the primitive that disambiguates a no-op version-checked update —
        // a real row reports Some(version); a missing row (incl. a date-format id
        // that get_node would virtualize) reports None, NOT a phantom version.
        let (store, _t) = create_test_store().await?;

        let node = Node::new("text".to_string(), "x".to_string(), json!({}));
        let nid = node.id.clone();
        let created = store.create_node(node, None, None).await?;
        assert_eq!(store.persisted_version(&nid).await?, Some(created.version));

        assert_eq!(store.persisted_version("does-not-exist").await?, None);
        // A date-format id with no real row must report None (no virtual v1).
        assert_eq!(store.persisted_version("2026-01-01").await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn test_bulk_delete_removes_all_in_one_transaction() -> Result<()> {
        // bulk_delete deletes every existing target (all-or-nothing) and
        // returns the deleted nodes; a missing id is simply skipped.
        let (store, _t) = create_test_store().await?;

        let mut ids = Vec::new();
        for i in 0..3 {
            let n = Node::new("text".to_string(), format!("n{i}"), json!({}));
            ids.push(n.id.clone());
            store.create_node(n, None, None).await?;
        }
        ids.push("never-existed".to_string());

        let deleted = store
            .bulk_delete(&ids, None, crate::db::WriteContext::default())
            .await?;
        assert_eq!(
            deleted.len(),
            3,
            "only the 3 existing nodes are reported deleted"
        );

        for id in ids.iter().take(3) {
            assert!(
                store.get_node(id).await?.is_none(),
                "node {id} should be gone"
            );
        }
        Ok(())
    }

    /// `bulk_delete`'s `DELETE FROM node WHERE id IN (...)` used to build one
    /// unchunked placeholder list sized to the whole input — the same
    /// unchunked-past-SQLite's-32766-ceiling defect fixed elsewhere in this
    /// module (see `nodes::large_subtree_chunking_tests`), just missed in
    /// that sweep because `get_nodes_by_ids` a few lines above it in the same
    /// function was already correctly chunked and easy to mistake for
    /// covering the whole function. 1,000 ids (> the production `ID_CHUNK` =
    /// 900, so the DELETE spans 2 chunks: 900 + 100) is enough to exercise
    /// the chunk-loop without paying the 30k-row FTS5 cost the full
    /// ceiling-proving tests need — seeded via a single multi-row INSERT
    /// rather than 1,000 individual `create_node` round trips, so this stays
    /// fast enough to run unconditionally.
    #[tokio::test]
    async fn test_bulk_delete_spans_multiple_chunks() -> Result<()> {
        let (store, _t) = create_test_store().await?;

        let ids: Vec<String> = (0..1_000)
            .map(|_| uuid::Uuid::new_v4().to_string())
            .collect();
        let now = Utc::now().to_rfc3339();
        let placeholders: Vec<String> = (1..=ids.len())
            .map(|i| format!("(?{i}, 'text', '', '{{}}', NULL, 'active', 1, '{now}', '{now}')"))
            .collect();
        let sql = format!(
            "INSERT INTO node (id, node_type, content, properties, title, lifecycle_status, version, created_at, modified_at) VALUES {}",
            placeholders.join(", ")
        );
        let params: Vec<libsql::Value> = ids
            .iter()
            .map(|id| libsql::Value::Text(id.clone()))
            .collect();
        store.write().await.execute(&sql, params).await?;

        let deleted = store
            .bulk_delete(&ids, None, crate::db::WriteContext::default())
            .await?;
        assert_eq!(deleted.len(), 1_000, "every seeded node reported deleted");

        for id in &ids {
            assert!(
                !store.node_exists(id).await?,
                "node {id} survived the delete — a chunk's DELETE was skipped"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_create_and_get_node() -> Result<()> {
        let (store, _temp_dir) = create_test_store().await?;

        let node = Node::new("text".to_string(), "Test content".to_string(), json!({}));
        let created = store.create_node(node.clone(), None, None).await?;
        assert_eq!(created.id, node.id);
        assert_eq!(created.content, "Test content");

        let fetched = store.get_node(&node.id).await?;
        assert!(fetched.is_some());
        assert_eq!(fetched.unwrap().id, node.id);

        Ok(())
    }

    #[tokio::test]
    async fn test_sqlite_file_format() -> Result<()> {
        // Phase 1 acceptance criterion: verify the file is a valid SQLite file
        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("test_node.db");

        let store = SqliteStore::new(db_path.clone()).await?;

        let node = Node::new("text".to_string(), "Hello SQLite".to_string(), json!({}));
        store.create_node(node, None, None).await?;

        // Verify file exists and starts with SQLite magic bytes
        let file_bytes = std::fs::read(&db_path)?;
        assert!(file_bytes.len() > 16, "DB file too small");
        assert_eq!(
            &file_bytes[0..16],
            b"SQLite format 3\0",
            "Not a valid SQLite file"
        );

        Ok(())
    }

    // ---- sqlite-vec ----

    /// One 768-dim embedding whose only nonzero component is `axis` (a unit vector).
    /// Two such vectors are identical iff they share an axis (cosine sim 1.0) and
    /// orthogonal otherwise (cosine sim 0.0) — handy for deterministic KNN assertions.
    fn unit_embedding(node_id: &str, axis: usize) -> crate::models::NewEmbedding {
        let mut vector = vec![0.0f32; 768];
        vector[axis] = 1.0;
        crate::models::NewEmbedding {
            node_id: node_id.to_string(),
            vector,
            model_name: Some("test-model".to_string()),
            chunk_index: 0,
            chunk_start: 0,
            chunk_end: 100,
            total_chunks: 1,
            content_hash: format!("hash-{axis}"),
            token_count: 10,
        }
    }

    fn unit_query(axis: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; 768];
        v[axis] = 1.0;
        v
    }

    async fn vec_row_count(store: &SqliteStore) -> Result<i64> {
        let mut rows = store
            .read()
            .await?
            .query("SELECT COUNT(*) FROM vec_embeddings", ())
            .await?;
        Ok(rows.next().await?.unwrap().get(0)?)
    }

    #[tokio::test]
    async fn test_get_embeddings_roundtrip() -> Result<()> {
        // read-API: vectors must round-trip out of the le-f32 blob and both
        // chunks come back in order.
        let (store, _tmp) = create_test_store().await?;
        let node = store
            .create_node(
                Node::new("text".to_string(), "vec node".to_string(), json!({})),
                None,
                None,
            )
            .await?;

        let mut e0 = unit_embedding(&node.id, 0);
        e0.total_chunks = 2;
        let mut e1 = unit_embedding(&node.id, 5);
        e1.chunk_index = 1;
        e1.chunk_start = 100;
        e1.chunk_end = 200;
        e1.total_chunks = 2;
        store
            .upsert_embeddings(&node.id, vec![e0, e1], chrono::Utc::now())
            .await?;

        let got = store.get_embeddings(&node.id).await?;
        assert_eq!(got.len(), 2, "both chunks returned");
        assert_eq!(got[0].node, node.id);
        assert_eq!(got[0].chunk_index, 0);
        assert_eq!(got[0].vector.len(), 768);
        assert_eq!(got[0].vector[0], 1.0, "axis-0 unit vector round-trips");
        assert!(!got[0].stale, "freshly upserted vectors are not stale");
        assert_eq!(got[1].chunk_index, 1);
        assert_eq!(got[1].vector[5], 1.0, "axis-5 unit vector round-trips");

        // Every bound column lands where the insert's positional params put it.
        // The values are distinct per column so a transposed pair cannot pass.
        assert_eq!(got[0].dimension, 768);
        assert_eq!(got[0].model_name, "test-model");
        assert_eq!(got[0].chunk_start, 0);
        assert_eq!(got[0].chunk_end, Some(100));
        assert_eq!(got[0].total_chunks, 2);
        assert_eq!(got[0].content_hash.as_deref(), Some("hash-0"));
        assert_eq!(got[0].token_count, Some(10));
        assert_eq!(got[1].chunk_start, 100);
        assert_eq!(got[1].chunk_end, Some(200));
        assert_eq!(got[1].content_hash.as_deref(), Some("hash-5"));

        // A node with no embeddings reads back empty (not an error).
        let other = store
            .create_node(
                Node::new("text".to_string(), "no emb".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        assert!(store.get_embeddings(&other.id).await?.is_empty());
        Ok(())
    }

    /// `row_to_node` reads the node table by column position, so every column
    /// must land in its own field. Each column holds a value no other column
    /// could produce (a title, a non-default lifecycle status and version, and
    /// two different timestamps), so a shifted or transposed position fails.
    #[tokio::test]
    async fn test_row_to_node_round_trips_every_node_column() -> Result<()> {
        let (store, _tmp) = create_test_store().await?;
        store
            .write()
            .await
            .execute(
                "INSERT INTO node (id, node_type, content, properties, title, lifecycle_status, \
                 version, created_at, modified_at) VALUES ('round-trip', 'text', 'body text', \
                 '{\"text\":{\"marker\":7}}', 'A title', 'archived', 7, \
                 '2026-01-02T03:04:05Z', '2026-02-03T04:05:06Z')",
                (),
            )
            .await?;

        let node = store
            .get_node("round-trip")
            .await?
            .expect("the inserted row reads back");
        assert_eq!(node.id, "round-trip");
        assert_eq!(node.node_type, "text");
        assert_eq!(node.content, "body text");
        assert_eq!(node.properties, json!({"text": {"marker": 7}}));
        assert_eq!(node.title.as_deref(), Some("A title"));
        assert_eq!(node.lifecycle_status, "archived");
        assert_eq!(node.version, 7);
        assert_eq!(node.created_at.to_rfc3339(), "2026-01-02T03:04:05+00:00");
        assert_eq!(node.modified_at.to_rfc3339(), "2026-02-03T04:05:06+00:00");
        Ok(())
    }

    /// A properties column that is not valid JSON is an error naming the row,
    /// not an empty object a later write would store over the original text.
    /// The expression indexes on `node.properties` reject a malformed insert,
    /// so the test drops them to stand in for a corrupt database.
    #[tokio::test]
    async fn test_unparseable_properties_json_is_an_error_naming_the_row() -> Result<()> {
        let (store, _tmp) = create_test_store().await?;
        let conn = store.write().await;
        for index in [
            "idx_task_status",
            "idx_task_due_date",
            "idx_task_priority",
            "idx_task_status_due_date",
            "idx_issue_status",
            "idx_project_status",
            "idx_project_priority",
        ] {
            conn.execute(&format!("DROP INDEX {index}"), ()).await?;
        }
        conn.execute(
            "INSERT INTO node (id, node_type, content, properties, lifecycle_status, \
             version, created_at, modified_at) VALUES ('bad-props', 'text', 'x', 'not json', \
             'active', 1, '2026-01-02T03:04:05Z', '2026-01-02T03:04:05Z')",
            (),
        )
        .await?;
        conn.execute(
            "INSERT INTO node (id, node_type, content, properties, lifecycle_status, \
             version, created_at, modified_at) VALUES ('other', 'text', 'y', '{}', \
             'active', 1, '2026-01-02T03:04:05Z', '2026-01-02T03:04:05Z')",
            (),
        )
        .await?;
        conn.execute(
            "INSERT INTO relationship (id, in_node, out_node, relationship_type, properties, \
             created_at, modified_at) VALUES ('bad-rel', 'bad-props', 'other', 'links', \
             '{broken', '2026-01-02T03:04:05Z', '2026-01-02T03:04:05Z')",
            (),
        )
        .await?;
        drop(conn);

        let node_err = store.get_node("bad-props").await.unwrap_err();
        assert!(
            format!("{node_err:#}").contains("bad-props"),
            "{node_err:#}"
        );
        let rel_err = store
            .get_relationship_record("bad-props", "other", "links")
            .await
            .unwrap_err();
        assert!(format!("{rel_err:#}").contains("bad-rel"), "{rel_err:#}");
        Ok(())
    }

    /// A large limit is held to sqlite-vec's largest `k` instead of failing
    /// the query. The limit is past the cap itself, so `k` must be capped after
    /// it is raised to the limit, not before.
    #[tokio::test]
    async fn test_search_embeddings_large_limit_is_held_to_the_knn_cap() -> Result<()> {
        let (store, _tmp) = create_test_store().await?;
        let node = store
            .create_node(
                Node::new("text".to_string(), "vec node".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        store
            .upsert_embeddings(
                &node.id,
                vec![unit_embedding(&node.id, 0)],
                chrono::Utc::now(),
            )
            .await?;

        let results = store
            .search_embeddings(&unit_query(0), 5000, Some(0.5))
            .await?;

        assert_eq!(
            results.first().map(|r| r.node_id.as_str()),
            Some(node.id.as_str())
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_search_embeddings_self_query() -> Result<()> {
        let (store, _tmp) = create_test_store().await?;
        let node = store
            .create_node(
                Node::new("text".to_string(), "vec node".to_string(), json!({})),
                None,
                None,
            )
            .await?;

        store
            .upsert_embeddings(
                &node.id,
                vec![unit_embedding(&node.id, 0)],
                chrono::Utc::now(),
            )
            .await?;

        let results = store
            .search_embeddings(&unit_query(0), 10, Some(0.5))
            .await?;

        assert!(!results.is_empty(), "self-query should match");
        assert_eq!(results[0].node_id, node.id);
        assert!(
            (results[0].max_similarity - 1.0).abs() < 1e-3,
            "self-similarity should be ~1.0, got {}",
            results[0].max_similarity
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_delete_embeddings_clears_vec0() -> Result<()> {
        let (store, _tmp) = create_test_store().await?;
        let node = store
            .create_node(
                Node::new("text".to_string(), "vec node".to_string(), json!({})),
                None,
                None,
            )
            .await?;

        store
            .upsert_embeddings(
                &node.id,
                vec![unit_embedding(&node.id, 0)],
                chrono::Utc::now(),
            )
            .await?;
        assert_eq!(vec_row_count(&store).await?, 1);
        assert!(!store
            .search_embeddings(&unit_query(0), 10, Some(0.5))
            .await?
            .is_empty());

        store.delete_embeddings(&node.id).await?;

        assert_eq!(vec_row_count(&store).await?, 0, "vec0 should be cleared");
        assert!(
            store
                .search_embeddings(&unit_query(0), 10, Some(0.5))
                .await?
                .is_empty(),
            "search should return nothing after delete"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_reupsert_replaces_vec0() -> Result<()> {
        let (store, _tmp) = create_test_store().await?;
        let node = store
            .create_node(
                Node::new("text".to_string(), "vec node".to_string(), json!({})),
                None,
                None,
            )
            .await?;

        // First embed on axis 0, then re-embed on axis 1.
        store
            .upsert_embeddings(
                &node.id,
                vec![unit_embedding(&node.id, 0)],
                chrono::Utc::now(),
            )
            .await?;
        store
            .upsert_embeddings(
                &node.id,
                vec![unit_embedding(&node.id, 1)],
                chrono::Utc::now(),
            )
            .await?;

        assert_eq!(vec_row_count(&store).await?, 1, "no stale duplicate rows");

        // Query by the NEW axis ranks the node highly...
        let by_new = store
            .search_embeddings(&unit_query(1), 10, Some(0.5))
            .await?;
        assert_eq!(by_new[0].node_id, node.id);
        assert!((by_new[0].max_similarity - 1.0).abs() < 1e-3);

        // ...and the OLD axis no longer matches (orthogonal → sim 0).
        let by_old = store
            .search_embeddings(&unit_query(0), 10, Some(0.5))
            .await?;
        assert!(
            by_old.iter().all(|r| r.node_id != node.id),
            "old vector should no longer match"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_upsert_embeddings_batches_across_chunk_boundary() -> Result<()> {
        // embedding/vec_embeddings inserts are now batched into multi-row
        // statements chunked under SQLite's bound-parameter ceiling. Exercise a
        // chunk count large enough to span more than one batch statement.
        let (store, _tmp) = create_test_store().await?;
        let node = store
            .create_node(
                Node::new("text".to_string(), "many chunks".to_string(), json!({})),
                None,
                None,
            )
            .await?;

        let n = 130; // > EMBEDDING_CHUNK (60) and > VEC_CHUNK's per-call fraction
        let embeddings: Vec<_> = (0..n)
            .map(|i| {
                let mut e = unit_embedding(&node.id, i % 768);
                e.chunk_index = i as i32;
                e.total_chunks = n as i32;
                e
            })
            .collect();
        store
            .upsert_embeddings(&node.id, embeddings, chrono::Utc::now())
            .await?;

        let got = store.get_embeddings(&node.id).await?;
        assert_eq!(got.len(), n, "all chunks across batch boundaries persisted");
        assert_eq!(vec_row_count(&store).await?, n as i64);
        for (i, e) in got.iter().enumerate() {
            assert_eq!(e.chunk_index, i as i32, "chunk order preserved");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_create_stale_embedding_markers_bulk_across_chunk_boundary() -> Result<()> {
        // marker inserts are now batched multi-row statements. Exercise a
        // node count large enough to span more than one batch (ID_CHUNK = 180),
        // plus a duplicate node_id to confirm INSERT OR IGNORE still dedupes via
        // idx_emb_unique(node_id, model_name, chunk_index).
        let (store, _tmp) = create_test_store().await?;
        let mut node_ids = Vec::new();
        for i in 0..200 {
            let node = store
                .create_node(
                    Node::new("text".to_string(), format!("root {i}"), json!({})),
                    None,
                    None,
                )
                .await?;
            node_ids.push(node.id);
        }
        // Duplicate the first id to verify OR IGNORE dedupes rather than erroring.
        node_ids.push(node_ids[0].clone());

        // A fresh database already holds a marker for each core schema.
        async fn stale_markers(store: &SqliteStore) -> Result<i64> {
            let mut rows = store
                .read()
                .await?
                .query("SELECT COUNT(*) FROM embedding WHERE stale = 1", ())
                .await?;
            Ok(rows.next().await?.unwrap().get(0)?)
        }
        let before = stale_markers(&store).await?;

        let created = store.create_stale_embedding_markers_bulk(&node_ids).await?;
        assert_eq!(created, node_ids.len());

        assert_eq!(
            stale_markers(&store).await? - before,
            200,
            "one marker per distinct node, duplicate ignored by unique index"
        );
        Ok(())
    }

    /// A typed search scores every node of the type, however many nodes of
    /// other types sit nearer the query.
    ///
    /// It used to take a KNN window over all embeddings (`limit × 50` rows)
    /// and filter by type afterwards. In a graph with more documents near a
    /// query than that window holds, a type with few nodes fell outside it
    /// and the search returned nothing: skill search found no skill.
    #[tokio::test]
    async fn typed_search_finds_a_rare_type_behind_many_nearer_nodes() -> Result<()> {
        let (store, _tmp) = create_test_store().await?;

        // 200 documents identical to the query: more than the 150 rows the
        // old window held for a limit of 3, and every one nearer than a skill.
        for i in 0..200 {
            let node = store
                .create_node(
                    Node::new("text".to_string(), format!("doc {i}"), json!({})),
                    None,
                    None,
                )
                .await?;
            store
                .upsert_embeddings(
                    &node.id,
                    vec![unit_embedding(&node.id, 0)],
                    chrono::Utc::now(),
                )
                .await?;
        }

        // Three skills, each further from the query than every document.
        let mut skill_ids = Vec::new();
        for i in 0..3 {
            let node = store
                .create_node(
                    Node::new("skill".to_string(), format!("skill {i}"), json!({})),
                    None,
                    None,
                )
                .await?;
            let mut embedding = unit_embedding(&node.id, 0);
            embedding.vector[1 + i] = 1.0;
            store
                .upsert_embeddings(&node.id, vec![embedding], chrono::Utc::now())
                .await?;
            skill_ids.push(node.id);
        }

        let results = store
            .search_embeddings_by_node_type(&unit_query(0), "skill", 3, Some(0.0))
            .await?;

        let mut found: Vec<String> = results.iter().map(|r| r.node_id.clone()).collect();
        found.sort();
        skill_ids.sort();
        assert_eq!(
            found, skill_ids,
            "every skill is scored, not only those inside a window over all embeddings"
        );
        for result in &results {
            // cos(45°) for the similarity, then the full-density composite.
            assert!(
                (result.max_similarity - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-6,
                "similarity {} is not the exact cosine",
                result.max_similarity
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_mark_stale_excludes_from_search() -> Result<()> {
        let (store, _tmp) = create_test_store().await?;
        let node = store
            .create_node(
                Node::new("text".to_string(), "vec node".to_string(), json!({})),
                None,
                None,
            )
            .await?;

        store
            .upsert_embeddings(
                &node.id,
                vec![unit_embedding(&node.id, 0)],
                chrono::Utc::now(),
            )
            .await?;
        store.mark_root_embedding_stale(&node.id).await?;

        assert_eq!(
            vec_row_count(&store).await?,
            0,
            "stale node removed from vec0"
        );
        assert!(
            store
                .search_embeddings(&unit_query(0), 10, Some(0.5))
                .await?
                .is_empty(),
            "stale embeddings must not be searchable"
        );
        Ok(())
    }

    /// A root whose content was replaced wholesale keeps its old rows; they
    /// must turn stale (and leave the vector index) with a fresh retry budget.
    #[tokio::test]
    async fn test_requeue_root_embeddings_stales_existing_rows() -> Result<()> {
        let (store, _tmp) = create_test_store().await?;
        let node = store
            .create_node(
                Node::new("text".to_string(), "old text".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        let written = store
            .upsert_embeddings(
                &node.id,
                vec![unit_embedding(&node.id, 0)],
                chrono::Utc::now(),
            )
            .await?;
        assert!(written, "the vectors were written");
        // Seeded nodes may sit in the queue too; only this root matters.
        assert!(
            !store
                .get_stale_embedding_root_ids(None, 0, 3)
                .await?
                .contains(&node.id),
            "freshly embedded"
        );

        store
            .record_embedding_error(&node.id, "inference failed")
            .await?;
        let vectors_before = vec_row_count(&store).await?;
        assert!(vectors_before >= 1, "the old vector is indexed");

        store
            .requeue_root_embeddings(std::slice::from_ref(&node.id))
            .await?;

        assert_eq!(
            vec_row_count(&store).await?,
            vectors_before - 1,
            "old vector not searchable"
        );
        assert!(
            store
                .get_stale_embedding_root_ids(None, 0, 3)
                .await?
                .contains(&node.id),
            "root is queued again"
        );
        let rows = store.get_embeddings(&node.id).await?;
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|r| r.stale && r.error_count == 0));

        let bare = store
            .create_node(
                Node::new("text".to_string(), "no rows".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        store
            .requeue_root_embeddings(std::slice::from_ref(&bare.id))
            .await?;
        assert!(store
            .get_stale_embedding_root_ids(None, 0, 3)
            .await?
            .contains(&bare.id));
        Ok(())
    }

    /// A node whose embedding failed every retry has no real vector: its
    /// rows hold the queue marker's placeholder (or the vector of content it
    /// no longer has). Neither search path may score them.
    #[tokio::test]
    async fn test_a_node_that_used_up_its_retries_is_never_scored() -> Result<()> {
        let (store, _tmp) = create_test_store().await?;
        let node = store
            .create_node(
                Node::new("text".to_string(), "never embedded".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        // The marker's placeholder is the unit vector on axis 0, so the
        // query below matches it exactly.
        store.create_stale_embedding_marker(&node.id).await?;
        for _ in 0..3 {
            store
                .record_embedding_error(&node.id, "inference failed")
                .await?;
        }
        assert!(
            !store
                .get_stale_embedding_root_ids(None, 0, 3)
                .await?
                .contains(&node.id),
            "its retries are used up"
        );

        let typed = store
            .search_embeddings_by_node_type(&unit_query(0), "text", 10, Some(0.0))
            .await?;
        assert!(
            typed.iter().all(|r| r.node_id != node.id),
            "the typed scan must not score a placeholder vector"
        );
        let knn = store
            .search_embeddings(&unit_query(0), 10, Some(0.0))
            .await?;
        assert!(knn.iter().all(|r| r.node_id != node.id));
        Ok(())
    }

    #[tokio::test]
    async fn test_stale_marker_never_in_knn() -> Result<()> {
        let (store, _tmp) = create_test_store().await?;
        let node = store
            .create_node(
                Node::new("text".to_string(), "marker node".to_string(), json!({})),
                None,
                None,
            )
            .await?;

        // A placeholder marker carries a dummy unit [1,0,0,...] vector but stale=1.
        store.create_stale_embedding_marker(&node.id).await?;

        assert_eq!(
            vec_row_count(&store).await?,
            0,
            "markers not mirrored to vec0"
        );
        // Search by the placeholder's own vector must not surface the marker node.
        let results = store
            .search_embeddings(&unit_query(0), 10, Some(0.5))
            .await?;
        assert!(
            results.iter().all(|r| r.node_id != node.id),
            "stale marker must never appear in KNN results"
        );
        Ok(())
    }

    /// An edit lands while a node is being embedded, so its stale mark is
    /// newer than the read the vectors were computed from. The write keeps
    /// the mark, so the node is embedded again with the edit, rather than
    /// replace it with vectors of the old content marked fresh.
    #[tokio::test]
    async fn test_upsert_keeps_a_stale_mark_made_after_the_read() -> Result<()> {
        let (store, _tmp) = create_test_store().await?;
        let node = store
            .create_node(
                Node::new("text".to_string(), "edited node".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        store
            .upsert_embeddings(&node.id, vec![unit_embedding(&node.id, 0)], Utc::now())
            .await?;

        let read_at = Utc::now();
        store.mark_root_embedding_stale(&node.id).await?;
        let written = store
            .upsert_embeddings(&node.id, vec![unit_embedding(&node.id, 1)], read_at)
            .await?;

        assert!(!written, "the vectors of the read are not written");
        let rows = store.get_embeddings(&node.id).await?;
        assert!(
            !rows.is_empty() && rows.iter().all(|e| e.stale),
            "the edit's stale mark is kept"
        );
        assert_eq!(
            rows[0].vector[1], 0.0,
            "the vectors of the read are not written"
        );
        assert!(
            store
                .get_stale_embedding_root_ids(None, 0, 3)
                .await?
                .contains(&node.id),
            "the node is embedded again"
        );
        assert_eq!(vec_row_count(&store).await?, 0, "nothing is searchable");
        Ok(())
    }

    /// Two embeds of one node overlap, and the one that read later wrote
    /// first. The earlier read's vectors are older than what is stored, so
    /// they do not replace it.
    #[tokio::test]
    async fn test_upsert_keeps_vectors_from_a_later_read() -> Result<()> {
        let (store, _tmp) = create_test_store().await?;
        let node = store
            .create_node(
                Node::new("text".to_string(), "twice embedded".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        store.create_stale_embedding_marker(&node.id).await?;

        let earlier_read = Utc::now();
        store
            .upsert_embeddings(&node.id, vec![unit_embedding(&node.id, 2)], Utc::now())
            .await?;
        let written = store
            .upsert_embeddings(&node.id, vec![unit_embedding(&node.id, 1)], earlier_read)
            .await?;
        assert!(!written, "the earlier read's vectors are not written");

        let rows = store.get_embeddings(&node.id).await?;
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].stale);
        assert_eq!(rows[0].vector[2], 1.0, "the later read's vectors stay");
        Ok(())
    }

    /// The mark that queued a node is older than the read that embeds it, so
    /// the vectors include everything it marked and replace it.
    #[tokio::test]
    async fn test_upsert_replaces_a_stale_mark_made_before_the_read() -> Result<()> {
        let (store, _tmp) = create_test_store().await?;
        let node = store
            .create_node(
                Node::new("text".to_string(), "queued node".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        store.create_stale_embedding_marker(&node.id).await?;

        let read_at = Utc::now();
        let written = store
            .upsert_embeddings(&node.id, vec![unit_embedding(&node.id, 1)], read_at)
            .await?;

        assert!(written);
        let rows = store.get_embeddings(&node.id).await?;
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].stale, "the vectors replace the mark");
        assert_eq!(rows[0].vector[1], 1.0);
        assert!(!store
            .get_stale_embedding_root_ids(None, 0, 3)
            .await?
            .contains(&node.id));
        let hits = store
            .search_embeddings(&unit_query(1), 10, Some(0.5))
            .await?;
        assert!(hits.iter().any(|r| r.node_id == node.id));
        Ok(())
    }

    /// A gated DELETE that removes nothing is only a version conflict when the
    /// persisted version actually differs. A child at its expected version with
    /// no `has_child` edge (a root) must fail as a plain error, not surface as a
    /// conflict carrying equal expected and actual versions.
    #[tokio::test]
    async fn test_move_children_to_parent_store_root_child_is_not_a_conflict() -> Result<()> {
        let (store, _temp) = create_test_store().await?;

        let new_parent = Node::new("text".to_string(), "New Parent".to_string(), json!({}));
        let new_parent_id = new_parent.id.clone();
        store.create_node(new_parent, None, None).await?;

        let root = Node::new("text".to_string(), "Root".to_string(), json!({}));
        let root_id = root.id.clone();
        store.create_node(root, None, None).await?;
        let root_version = store.get_node(&root_id).await?.unwrap().version;

        let err =
            move_children_to_parent(&store, &new_parent_id, &[(root_id.as_str(), root_version)])
                .await
                .expect_err("a root child has no edge to replace");
        assert!(
            err.downcast_ref::<VersionConflict>().is_none(),
            "a missing parent edge is not a version conflict, got: {err:#}"
        );
        assert!(
            err.to_string().contains("has no parent edge to replace"),
            "expected the missing-parent-edge error, got: {err:#}"
        );
        assert_eq!(store.get_parent_id(&root_id).await?, None);

        Ok(())
    }

    /// The batch move checks for a cycle against the tree it writes into: a
    /// child cannot be moved under its own descendant, and nothing moves.
    #[tokio::test]
    async fn test_move_children_to_parent_store_refuses_a_cycle() -> Result<()> {
        let (store, _temp) = create_test_store().await?;

        let root = Node::new("text".to_string(), "Root".to_string(), json!({}));
        let root_id = root.id.clone();
        store.create_node(root, None, None).await?;
        let child = Node::new("text".to_string(), "Child".to_string(), json!({}));
        let child_id = child.id.clone();
        store.create_node(child, None, None).await?;
        store.move_node(&child_id, Some(&root_id), None).await?;
        let grandchild = Node::new("text".to_string(), "Grandchild".to_string(), json!({}));
        let grandchild_id = grandchild.id.clone();
        store.create_node(grandchild, None, None).await?;
        store
            .move_node(&grandchild_id, Some(&child_id), None)
            .await?;
        let child_version = store.get_node(&child_id).await?.unwrap().version;

        let err = move_children_to_parent(
            &store,
            &grandchild_id,
            &[(child_id.as_str(), child_version)],
        )
        .await
        .expect_err("a child cannot be moved under its own descendant");
        let violation = err
            .downcast_ref::<TreeInvariantViolation>()
            .unwrap_or_else(|| panic!("expected a typed TreeInvariantViolation, got: {err:#}"));
        assert_eq!(violation.rule, TreeInvariantRule::Cycle);
        assert_eq!(
            store.get_parent_id(&child_id).await?.as_deref(),
            Some(root_id.as_str()),
            "the refused move must leave the child where it was"
        );
        assert_eq!(
            store.get_parent_id(&grandchild_id).await?.as_deref(),
            Some(child_id.as_str())
        );

        Ok(())
    }

    /// The cycle guard searches the whole subtree, not a depth-capped prefix:
    /// attaching the top of a 120-level chain under its deepest node is refused.
    #[tokio::test]
    async fn test_has_child_cycle_guard_sees_past_one_hundred_levels() -> Result<()> {
        let (store, _temp) = create_test_store().await?;

        let top = Node::new("text".to_string(), "top".to_string(), json!({}));
        let top_id = top.id.clone();
        store.create_node(top, None, None).await?;
        let mut parent_id = top_id.clone();
        for level in 0..120 {
            let node = Node::new("text".to_string(), format!("level {level}"), json!({}));
            let node_id = node.id.clone();
            store.create_node(node, None, None).await?;
            store.move_node(&node_id, Some(&parent_id), None).await?;
            parent_id = node_id;
        }

        let err = store
            .move_node(&top_id, Some(&parent_id), None)
            .await
            .expect_err("the top of a deep chain cannot move under its deepest node");
        let violation = err
            .downcast_ref::<TreeInvariantViolation>()
            .unwrap_or_else(|| panic!("expected a typed TreeInvariantViolation, got: {err:#}"));
        assert_eq!(violation.rule, TreeInvariantRule::Cycle);
        assert_eq!(store.get_parent_id(&top_id).await?, None);

        Ok(())
    }

    /// A bulk batch cannot close a `has_child` loop: a reversed pair and an
    /// edge from a root onto its own descendant are skipped, the rest attach.
    #[tokio::test]
    async fn test_bulk_create_has_child_skips_edges_that_close_a_loop() -> Result<()> {
        let (store, _temp) = create_test_store().await?;

        let mut ids = Vec::new();
        for content in ["a", "b", "c", "d"] {
            let node = Node::new("text".to_string(), content.to_string(), json!({}));
            ids.push(node.id.clone());
            store.create_node(node, None, None).await?;
        }
        let (a, b, c, d) = (&ids[0], &ids[1], &ids[2], &ids[3]);

        let outcome = store
            .bulk_create_has_child(&[
                (a.clone(), b.clone(), 1.0),
                (b.clone(), a.clone(), 2.0),
                (b.clone(), c.clone(), 3.0),
                (c.clone(), a.clone(), 4.0),
                (c.clone(), d.clone(), 5.0),
            ])
            .await?;

        assert_eq!(
            outcome.created,
            vec![
                (a.clone(), b.clone(), 1.0),
                (b.clone(), c.clone(), 3.0),
                (c.clone(), d.clone(), 5.0),
            ]
        );
        assert_eq!(
            outcome.skipped_cycles,
            vec![(b.clone(), a.clone()), (c.clone(), a.clone())],
            "the skipped edges are reported"
        );
        assert_eq!(store.get_parent_id(a).await?, None);

        Ok(())
    }

    // C3c: store-layer atomicity — exercises the in-transaction version check
    // that the service-level pre-validation cannot catch (concurrent version bump).
    #[tokio::test]
    async fn test_move_children_to_parent_store_rejects_stale_version() -> Result<()> {
        let (store, _temp) = create_test_store().await?;

        let parent = Node::new("text".to_string(), "Parent".to_string(), json!({}));
        let parent_id = parent.id.clone();
        store.create_node(parent, None, None).await?;

        let new_parent = Node::new("text".to_string(), "New Parent".to_string(), json!({}));
        let new_parent_id = new_parent.id.clone();
        store.create_node(new_parent, None, None).await?;

        // Create children and wire parent edges via move_node (store layer).
        let child1 = Node::new("text".to_string(), "Child 1".to_string(), json!({}));
        let child1_id = child1.id.clone();
        let child1_version = child1.version;
        store.create_node(child1, None, None).await?;
        store.move_node(&child1_id, Some(&parent_id), None).await?;

        let child2 = Node::new("text".to_string(), "Child 2".to_string(), json!({}));
        let child2_id = child2.id.clone();
        // Use a stale version (0) — this bypasses service-level pre-validation,
        // so only the in-transaction SELECT changes() check catches the mismatch.
        let stale_version: i64 = 0;
        store.create_node(child2, None, None).await?;
        store.move_node(&child2_id, Some(&parent_id), None).await?;

        let result = move_children_to_parent(
            &store,
            &new_parent_id,
            &[
                (child1_id.as_str(), child1_version),
                (child2_id.as_str(), stale_version),
            ],
        )
        .await;

        let err = result.expect_err("stale version should cause store-level failure");
        let conflict = err
            .downcast_ref::<VersionConflict>()
            .unwrap_or_else(|| panic!("expected a typed VersionConflict, got: {err:#}"));
        let child2_actual = store.get_node(&child2_id).await?.unwrap().version;
        assert_eq!(
            conflict,
            &VersionConflict {
                node_id: child2_id.clone(),
                expected: stale_version,
                actual: child2_actual,
            }
        );

        // ALL-OR-NOTHING: child1 must NOT have moved (transaction was rolled back).
        let parent_of_child1 = store.get_parent_id(&child1_id).await?;
        assert_eq!(
            parent_of_child1.as_deref(),
            Some(parent_id.as_str()),
            "child1 should still be under original parent after rollback"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_move_node_cross_parent_leaves_exactly_one_edge() -> Result<()> {
        // the cross-parent move deletes the old has_child edge and inserts
        // the new one in ONE transaction. After a successful move the node must
        // have EXACTLY ONE has_child edge, pointing at the new parent — never zero
        // (orphaned root, the bug when a non-transactional INSERT failed after the
        // DELETE committed) and never two (old edge left behind).
        let (store, _temp) = create_test_store().await?;

        let parent_a = Node::new("text".to_string(), "Parent A".to_string(), json!({}));
        let parent_a_id = parent_a.id.clone();
        store.create_node(parent_a, None, None).await?;

        let parent_b = Node::new("text".to_string(), "Parent B".to_string(), json!({}));
        let parent_b_id = parent_b.id.clone();
        store.create_node(parent_b, None, None).await?;

        let child = Node::new("text".to_string(), "Child".to_string(), json!({}));
        let child_id = child.id.clone();
        store.create_node(child, None, None).await?;

        // Wire under A, then move to B — this exercises the cross-parent branch.
        store.move_node(&child_id, Some(&parent_a_id), None).await?;
        store.move_node(&child_id, Some(&parent_b_id), None).await?;

        let mut rows = store
            .read()
            .await?
            .query(
                "SELECT in_node FROM relationship WHERE out_node = ?1 AND relationship_type = 'has_child'",
                libsql::params![child_id.clone()],
            )
            .await?;
        let mut parents: Vec<String> = Vec::new();
        while let Some(row) = rows.next().await? {
            parents.push(row.get(0)?);
        }
        assert_eq!(
            parents,
            vec![parent_b_id.clone()],
            "after a cross-parent move the child must have exactly one has_child edge, under the new parent"
        );
        assert_eq!(
            store.get_parent_id(&child_id).await?.as_deref(),
            Some(parent_b_id.as_str()),
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_move_children_to_parent_store_success_and_order() -> Result<()> {
        let (store, _temp) = create_test_store().await?;

        let parent = Node::new("text".to_string(), "Parent".to_string(), json!({}));
        let parent_id = parent.id.clone();
        store.create_node(parent, None, None).await?;

        let new_parent = Node::new("text".to_string(), "New Parent".to_string(), json!({}));
        let new_parent_id = new_parent.id.clone();
        store.create_node(new_parent, None, None).await?;

        let mut child_ids = Vec::new();
        let mut child_versions = Vec::new();
        for i in 0..3 {
            let child = Node::new("text".to_string(), format!("Child {}", i), json!({}));
            let cid = child.id.clone();
            let ver = child.version;
            store.create_node(child, None, None).await?;
            store.move_node(&cid, Some(&parent_id), None).await?;
            child_ids.push(cid);
            child_versions.push(ver);
        }

        let pairs: Vec<(&str, i64)> = child_ids
            .iter()
            .zip(child_versions.iter())
            .map(|(id, &ver)| (id.as_str(), ver))
            .collect();

        let orders = move_children_to_parent(&store, &new_parent_id, &pairs).await?;

        assert_eq!(orders.len(), 3);
        // Orders must be strictly increasing (sibling order preserved).
        assert!(orders[0] < orders[1] && orders[1] < orders[2]);

        // All children now live under new_parent.
        let new_children = store.get_children(&new_parent_id).await?;
        let new_ids: Vec<&str> = new_children.iter().map(|n| n.id.as_str()).collect();
        for id in &child_ids {
            assert!(
                new_ids.contains(&id.as_str()),
                "child {} should be under new_parent",
                id
            );
        }

        Ok(())
    }

    /// Moving children into a NON-EMPTY parent must APPEND after its existing
    /// children, not restart at 1.0, 2.0… The existing children are seeded via
    /// `create_child_node_atomic` (which appends at 1.0, 2.0), so the old code —
    /// which assigned the moved children a fresh 1.0, 2.0 ignoring existing
    /// siblings — collided their order keys. Deterministic, single-threaded.
    #[tokio::test]
    async fn move_children_into_non_empty_parent_appends_without_collision() -> Result<()> {
        let (store, _temp) = create_test_store().await?;

        // new_parent already holds two children at orders 1.0 and 2.0.
        let new_parent = Node::new("text".to_string(), "New Parent".to_string(), json!({}));
        let new_parent_id = new_parent.id.clone();
        store.create_node(new_parent, None, None).await?;
        for i in 0..2 {
            store
                .create_child_node_atomic(
                    &new_parent_id,
                    "text",
                    &format!("existing {i}"),
                    json!({}),
                    None,
                )
                .await?;
        }

        // Two children under a source parent, to be moved across.
        let src = Node::new("text".to_string(), "Src".to_string(), json!({}));
        let src_id = src.id.clone();
        store.create_node(src, None, None).await?;
        let mut moved_ids = Vec::new();
        let mut moved_vers = Vec::new();
        for i in 0..2 {
            let c = Node::new("text".to_string(), format!("moving {i}"), json!({}));
            let cid = c.id.clone();
            let ver = c.version;
            store.create_node(c, None, None).await?;
            store.move_node(&cid, Some(&src_id), None).await?;
            moved_ids.push(cid);
            moved_vers.push(ver);
        }
        let pairs: Vec<(&str, i64)> = moved_ids
            .iter()
            .zip(moved_vers.iter())
            .map(|(id, &v)| (id.as_str(), v))
            .collect();
        let mut moved_orders = move_children_to_parent(&store, &new_parent_id, &pairs).await?;

        // All four children now live under new_parent.
        let children = store.get_children(&new_parent_id).await?;
        assert_eq!(
            children.len(),
            4,
            "new_parent should hold 2 existing + 2 moved"
        );

        // Every sibling order key is distinct — no collision with the existing
        // children (the old code produced 1.0, 1.0, 2.0, 2.0 here).
        let mut rows = store
            .read()
            .await?
            .query(
                "SELECT json_extract(properties, '$.order') FROM relationship \
                 WHERE in_node = ?1 AND relationship_type = 'has_child'",
                libsql::params![new_parent_id.clone()],
            )
            .await?;
        let mut orders: Vec<f64> = Vec::new();
        while let Some(r) = rows.next().await? {
            orders.push(r.get::<f64>(0)?);
        }
        assert_eq!(orders.len(), 4);
        orders.sort_by(|a, b| a.partial_cmp(b).unwrap());
        for pair in orders.windows(2) {
            assert!(
                (pair[1] - pair[0]).abs() > f64::EPSILON,
                "colliding sibling order keys after move into non-empty parent: {orders:?}"
            );
        }

        // The moved children hold the two LARGEST order keys — appended after the
        // existing children rather than overlapping them.
        moved_orders.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(
            moved_orders,
            vec![orders[2], orders[3]],
            "moved children should be appended after existing (orders: {orders:?})"
        );

        Ok(())
    }

    /// two `SqliteStore`s opened against the same file (simulating a dev +
    /// production daemon both holding the DB) must not surface SQLITE_BUSY as a
    /// hard error on the loser of a write race. `busy_timeout` (a per-connection
    /// session setting, applied in `apply_connection_pragmas`) makes the second
    /// writer retry until the first releases its lock, instead of failing
    /// immediately.
    ///
    /// Requires a multi-thread runtime: libsql's local connection executes
    /// synchronously (no `spawn_blocking`), so on a current-thread runtime the
    /// lock-holder and writer tasks would starve each other instead of running
    /// concurrently.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_concurrent_writers_retry_instead_of_erroring_on_busy() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let db_path = temp_dir.path().join("shared.db");

        let store_a = SqliteStore::new(db_path.clone()).await?;
        let store_b = SqliteStore::new(db_path.clone()).await?;

        // Hold store_a's write lock open in a background task. Cloning the
        // connection out of the guard is deliberate: this test drives raw
        // BEGIN IMMEDIATE / COMMIT to hold a real SQLite write lock, which is
        // exactly the cross-store contention the store-wide guard cannot cover.
        let conn_a = store_a.write().await.clone();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel::<()>();
        let hold_task = tokio::spawn(async move {
            conn_a.execute("BEGIN IMMEDIATE", ()).await?;
            conn_a
                .execute(
                    "INSERT INTO node (id, node_type, content, properties, lifecycle_status, version, created_at, modified_at) VALUES ('lock-holder', 'text', '', '{}', 'active', 1, '2026-01-01', '2026-01-01')",
                    (),
                )
                .await?;
            let _ = locked_tx.send(());
            // Hold the lock until the test tells us to release it.
            let _ = release_rx.await;
            conn_a.execute("COMMIT", ()).await?;
            anyhow::Ok(())
        });

        locked_rx
            .await
            .context("lock holder failed to acquire write lock")?;

        // store_b attempts a write while store_a holds the lock. Without
        // busy_timeout this fails immediately with SQLITE_BUSY; with it, the
        // write blocks until store_a commits (well under the 5s timeout) then
        // succeeds.
        let write_task = tokio::spawn(async move {
            let node = Node::new("text".to_string(), "from store_b".to_string(), json!({}));
            store_b.create_node(node, None, None).await
        });

        // Release store_a's lock shortly after store_b's write is issued, so the
        // retry path is actually exercised rather than racing a lock that's
        // already free.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let _ = release_tx.send(());

        hold_task.await.context("lock holder task panicked")??;
        write_task
            .await
            .context("writer task panicked")?
            .context("store_b write should retry and succeed, not error with SQLITE_BUSY")?;

        Ok(())
    }

    /// Regression for the concurrent-reorder race: many sibling reorders
    /// running at once must all succeed and leave the parent with exactly N
    /// children carrying N distinct fractional-order keys. Without the store's
    /// write guard, the read → compute → write-back interleaves, so concurrent
    /// moves compute order keys against the same stale snapshot — producing
    /// errored moves and/or colliding order values.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_reorders_keep_all_children_with_distinct_order() -> Result<()> {
        let (store, _t) = create_test_store().await?;

        let parent = Node::new("text".to_string(), "parent".to_string(), json!({}));
        let parent_id = parent.id.clone();
        store.create_node(parent, None, None).await?;

        const N: usize = 16;
        let mut child_ids = Vec::new();
        for i in 0..N {
            let c = Node::new("text".to_string(), format!("c{i}"), json!({}));
            let cid = c.id.clone();
            store.create_node(c, None, None).await?;
            // Wire under the parent (move_node with a None sibling inserts at the
            // beginning; exact position doesn't matter for this setup).
            store.move_node(&cid, Some(&parent_id), None).await?;
            child_ids.push(cid);
        }

        // Concurrently move every child to the beginning — maximum contention on
        // the sibling-order read/compute/write.
        let mut handles = Vec::new();
        for cid in &child_ids {
            let store = store.clone();
            let cid = cid.clone();
            let parent_id = parent_id.clone();
            handles.push(tokio::spawn(async move {
                store.move_node(&cid, Some(&parent_id), None).await
            }));
        }
        for h in handles {
            h.await
                .expect("reorder task panicked")
                .expect("a concurrent reorder returned an error");
        }

        // No child was lost or duplicated.
        let children = store.get_children(&parent_id).await?;
        assert_eq!(
            children.len(),
            N,
            "concurrent reorders lost/duplicated a child"
        );

        // Every sibling still has a distinct order key (no colliding writes).
        let mut rows = store
            .read()
            .await?
            .query(
                "SELECT json_extract(properties, '$.order') FROM relationship \
                 WHERE in_node = ?1 AND relationship_type = 'has_child'",
                libsql::params![parent_id.clone()],
            )
            .await?;
        let mut orders: Vec<f64> = Vec::new();
        while let Some(r) = rows.next().await? {
            orders.push(r.get::<f64>(0)?);
        }
        assert_eq!(orders.len(), N, "expected {N} sibling edges");
        orders.sort_by(|a, b| a.partial_cmp(b).unwrap());
        for pair in orders.windows(2) {
            assert!(
                (pair[1] - pair[0]).abs() > f64::EPSILON,
                "colliding sibling order keys after concurrent reorders: {orders:?}"
            );
        }

        Ok(())
    }

    /// A read-path method must not hold its own result cursor open across a
    /// nested call to another store method.
    ///
    /// `ReadRows` owns its reader connection until it drops, so a nested
    /// `self.read()` issued while the outer cursor is still live checks out a
    /// *second* connection and neither goes back to the pool until the whole
    /// function returns. That doubles the connections a single sequential call
    /// pins, halving effective concurrency against `MAX_IDLE_READERS` and
    /// inflating the pool's peak.
    ///
    /// Each of these methods reads rows and then consults another store method
    /// with what it found, so each is a place the mistake is easy to make.
    /// Driven sequentially with nothing else in flight, one connection at a
    /// time is all any of them needs.
    ///
    /// Covers all ten sites. Every `peak()` assertion is paired with a check
    /// that the fixture actually reaches the nested call — without one, a
    /// fixture that matches no row leaves the assertion passing vacuously
    /// against the very bug it exists to catch.
    #[tokio::test]
    async fn a_read_path_does_not_pin_a_second_connection_for_a_nested_read() -> Result<()> {
        let (store, _t) = create_test_store().await?;

        // A collection with a member, so `get_collection_by_name` finds a row and
        // then resolves it via the nested `get_node`.
        let mut collection_node = Node::new("collection".to_string(), String::new(), json!({}));
        collection_node.title = Some("Reading".to_string());
        let collection = store.create_node(collection_node, None, None).await?;

        let parent = store
            .create_node(
                Node::new("text".to_string(), "parent".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        // A real `has_child` edge, so the subtree walk takes its multi-node path
        // rather than the single-root early return.
        store
            .create_child_node_atomic(&parent.id, "text", "child", json!({}), None)
            .await?;

        // A `mentions` edge INTO `parent`, so `get_incoming_mention_containers`
        // finds a source and goes on to resolve its container.
        let mentioner = store
            .create_node(
                Node::new("text".to_string(), "mentions parent".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        assert_eq!(
            store
                .bulk_create_mentions(&[(mentioner.id.clone(), parent.id.clone())])
                .await?,
            1,
            "fixture must create the mention the assertion below depends on"
        );

        // An embedding on a root node, so both KNN searches return a hit and go
        // on to resolve it via the nested `get_node`.
        let embedded = store
            .create_node(
                Node::new("text".to_string(), "embedded".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        store
            .upsert_embeddings(
                &embedded.id,
                vec![unit_embedding(&embedded.id, 0)],
                chrono::Utc::now(),
            )
            .await?;

        // A root node filed into a collection, so `assert_may_gain_parent` finds
        // an offender and goes on to call `get_node_memberships` for the message.
        let member = store
            .create_node(
                Node::new("text".to_string(), "root member".to_string(), json!({})),
                None,
                None,
            )
            .await?;
        assert!(
            store
                .add_to_collection(&member.id, &collection.id, &json!({}))
                .await?
                .is_some(),
            "fixture must file the member, or the offender path below is never reached"
        );

        // Each case: the method, and the nested store call it must not hold a
        // cursor across.
        let gauge = store.readers_in_flight();

        gauge.reset_peak();
        store.get_all_schemas().await?;
        assert_eq!(
            gauge.peak(),
            1,
            "get_all_schemas held a cursor across get_all_schema_declarations"
        );

        gauge.reset_peak();
        assert_eq!(
            store
                .get_subtree_with_relationships(&parent.id)
                .await?
                .0
                .len(),
            2,
            "fixture must produce a real subtree, not the single-root early return"
        );
        assert_eq!(
            gauge.peak(),
            1,
            "get_subtree_with_relationships held a cursor across a nested read"
        );

        gauge.reset_peak();
        assert!(
            store.get_collection_by_name("Reading").await?.is_some(),
            "fixture must match, or the nested get_node below is never reached"
        );
        assert_eq!(
            gauge.peak(),
            1,
            "get_collection_by_name held a cursor across get_node"
        );

        gauge.reset_peak();
        assert_eq!(
            store
                .get_collections_by_names(&["Reading".to_string()])
                .await?
                .len(),
            1,
            "fixture must match, or the nested get_node below is never reached"
        );
        assert_eq!(
            gauge.peak(),
            1,
            "get_collections_by_names held a cursor across get_node"
        );

        gauge.reset_peak();
        assert_eq!(
            store
                .get_incoming_mention_containers(&parent.id)
                .await?
                .len(),
            1,
            "fixture must produce a mention source, or the nested reads are never reached"
        );
        assert_eq!(
            gauge.peak(),
            1,
            "get_incoming_mention_containers held a cursor across a nested read"
        );

        gauge.reset_peak();
        assert!(
            store.get_schema_node("task").await?.is_some(),
            "fixture must find a seeded core schema, or get_schema_declarations is never reached"
        );
        assert_eq!(
            gauge.peak(),
            1,
            "get_schema_node held a cursor across get_schema_declarations"
        );

        // The offender path: a node holding `member_of` may not gain a parent, and
        // building that rejection consults `get_node_memberships`.
        gauge.reset_peak();
        assert!(
            store
                .assert_may_gain_parent(&[(parent.id.as_str(), member.id.as_str())])
                .await
                .is_err(),
            "fixture must trip the root-only membership guard, or the nested read is never reached"
        );
        assert_eq!(
            gauge.peak(),
            1,
            "assert_may_gain_parent held a cursor across get_node_memberships"
        );

        gauge.reset_peak();
        assert!(
            !store
                .search_embeddings(&unit_query(0), 10, Some(0.5))
                .await?
                .is_empty(),
            "fixture must return a KNN hit, or the nested get_node is never reached"
        );
        assert_eq!(
            gauge.peak(),
            1,
            "search_embeddings held a cursor across get_node"
        );

        gauge.reset_peak();
        assert!(
            !store
                .search_embeddings_by_node_type(&unit_query(0), "text", 10, Some(0.5))
                .await?
                .is_empty(),
            "fixture must return a typed KNN hit, or the nested get_node is never reached"
        );
        assert_eq!(
            gauge.peak(),
            1,
            "search_embeddings_by_node_type held a cursor across get_node"
        );

        // A single-root subtree takes the early-return branch, which reaches
        // `get_node` from a different point in the same function.
        gauge.reset_peak();
        store.get_subtree_with_relationships(&collection.id).await?;
        assert_eq!(
            gauge.peak(),
            1,
            "get_subtree_with_relationships held a cursor across get_node on the leaf path"
        );

        Ok(())
    }

    /// The read path must be physically incapable of writing. `ReadConn` gives
    /// compile-time enforcement; `PRAGMA query_only` is the runtime backstop for
    /// anything that reaches the reader connection another way.
    #[tokio::test]
    async fn read_connection_is_query_only() -> Result<()> {
        let (store, _t) = create_test_store().await?;

        let mut rows = store.read().await?.query("PRAGMA query_only", ()).await?;
        let flag: i64 = rows
            .next()
            .await?
            .expect("query_only returns a row")
            .get(0)?;
        assert_eq!(flag, 1, "read connection must be query_only");

        // And the writer must NOT be, or every write would fail.
        let mut rows = store.write().await.query("PRAGMA query_only", ()).await?;
        let flag: i64 = rows
            .next()
            .await?
            .expect("query_only returns a row")
            .get(0)?;
        assert_eq!(flag, 0, "writer connection must stay writable");

        Ok(())
    }

    /// `bulk_add_to_collections` derives every target collection's base order
    /// from one batched `MAX()` read rather than a round trip per collection.
    /// This locks in that the batched form reproduces the per-collection
    /// semantics it replaced: append AFTER a collection's existing members,
    /// independently per collection, and start a fresh sequence for an empty
    /// one — with no order key reused inside a collection.
    #[tokio::test]
    async fn bulk_add_appends_after_existing_members_per_collection() -> Result<()> {
        async fn member_orders(store: &SqliteStore, collection_id: &str) -> Result<Vec<f64>> {
            let mut rows = store
                .read()
                .await?
                .query(
                    "SELECT json_extract(properties, '$.order') FROM relationship \
                     WHERE out_node = ?1 AND relationship_type = 'member_of'",
                    libsql::params![collection_id.to_string()],
                )
                .await?;
            let mut orders = Vec::new();
            while let Some(row) = rows.next().await? {
                orders.push(row.get::<Option<f64>>(0)?.unwrap_or(0.0));
            }
            orders.sort_by(|a, b| a.partial_cmp(b).unwrap());
            Ok(orders)
        }

        let (store, _t) = create_test_store().await?;

        let new_node = |content: &str, node_type: &str| {
            let n = Node::new(node_type.to_string(), content.to_string(), json!({}));
            (n.id.clone(), n)
        };

        let (seeded_id, seeded) = new_node("seeded", "collection");
        store.create_node(seeded, None, None).await?;
        let (empty_id, empty) = new_node("empty", "collection");
        store.create_node(empty, None, None).await?;

        // One pre-existing member in `seeded`; `empty` has none.
        let (first_id, first) = new_node("first", "text");
        store.create_node(first, None, None).await?;
        store
            .add_to_collection(&first_id, &seeded_id, &json!({}))
            .await?;
        let seeded_before = member_orders(&store, &seeded_id).await?;
        assert_eq!(seeded_before.len(), 1);

        let mut ids = Vec::new();
        for i in 0..4 {
            let (id, n) = new_node(&format!("m{i}"), "text");
            store.create_node(n, None, None).await?;
            ids.push(id);
        }

        // Both collections filled in a single call, which is what makes the
        // batched read have to keep them apart.
        store
            .bulk_add_to_collections(&[
                (ids[0].clone(), seeded_id.clone()),
                (ids[1].clone(), seeded_id.clone()),
                (ids[2].clone(), empty_id.clone()),
                (ids[3].clone(), empty_id.clone()),
            ])
            .await?;

        let seeded_after = member_orders(&store, &seeded_id).await?;
        assert_eq!(seeded_after.len(), 3, "seeded collection kept every member");
        for pair in seeded_after.windows(2) {
            assert!(
                pair[1] - pair[0] > f64::EPSILON,
                "colliding member order keys in the seeded collection: {seeded_after:?}"
            );
        }
        assert!(
            seeded_after[1] > seeded_before[0] && seeded_after[2] > seeded_before[0],
            "bulk-added members must land AFTER the pre-existing member: \
             before {seeded_before:?}, after {seeded_after:?}"
        );

        let empty_after = member_orders(&store, &empty_id).await?;
        assert_eq!(empty_after.len(), 2, "empty collection took both members");
        assert!(
            empty_after[1] - empty_after[0] > f64::EPSILON,
            "colliding member order keys in the empty collection: {empty_after:?}"
        );

        Ok(())
    }

    /// An edge `order` stored as a whole JSON number (`{"order": 5}`) comes
    /// back from `json_extract` as an INTEGER, not a REAL, and the driver's
    /// `f64` conversion panics on an INTEGER. Every read of an existing
    /// sibling or member order must take it as the number it is. One test
    /// per read site, so each one is pinned on its own.
    mod integer_edge_order {
        use super::*;

        async fn new_node(store: &SqliteStore, node_type: &str) -> Result<String> {
            let node = Node::new(node_type.to_string(), "n".to_string(), json!({}));
            let id = node.id.clone();
            store.create_node(node, None, None).await?;
            Ok(id)
        }

        /// The stored `order` of the `in_node -[rel_type]-> out_node` edge:
        /// its SQL type and its value.
        async fn stored_order(
            store: &SqliteStore,
            in_node: &str,
            out_node: &str,
            rel_type: &str,
        ) -> Result<(String, f64)> {
            let mut rows = store
                .read()
                .await?
                .query(
                    "SELECT typeof(json_extract(properties, '$.order')), \
                            CAST(json_extract(properties, '$.order') AS REAL) \
                     FROM relationship \
                     WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = ?3",
                    libsql::params![
                        in_node.to_string(),
                        out_node.to_string(),
                        rel_type.to_string()
                    ],
                )
                .await?;
            let row = rows.next().await?.context("no such edge")?;
            Ok((row.get::<String>(0)?, row.get::<f64>(1)?))
        }

        /// Store `in_node -[rel_type]-> out_node` with the caller's
        /// whole-number `order`, as the generic relationship write stores
        /// caller edge data, and check it really landed as an INTEGER.
        async fn integer_order_edge(
            store: &SqliteStore,
            in_node: &str,
            out_node: &str,
            rel_type: &str,
            order: i64,
        ) -> Result<()> {
            store
                .create_generic_relationship(
                    in_node,
                    out_node,
                    rel_type,
                    None,
                    &json!({ "order": order }),
                )
                .await?;
            assert_eq!(
                stored_order(store, in_node, out_node, rel_type).await?,
                ("integer".to_string(), order as f64),
                "the setup must store an INTEGER order"
            );
            Ok(())
        }

        /// A collection whose one member sits at integer order 5.
        async fn collection_with_integer_member(store: &SqliteStore) -> Result<String> {
            let collection = new_node(store, "collection").await?;
            let member = new_node(store, "text").await?;
            integer_order_edge(store, &member, &collection, "member_of", 5).await?;
            Ok(collection)
        }

        /// A parent whose one child sits at integer order 5, and that child.
        async fn parent_with_integer_child(store: &SqliteStore) -> Result<(String, String)> {
            let parent = new_node(store, "text").await?;
            let child = new_node(store, "text").await?;
            integer_order_edge(store, &parent, &child, "has_child", 5).await?;
            Ok((parent, child))
        }

        #[tokio::test]
        async fn next_member_order_follows_an_integer_order() -> Result<()> {
            let (store, _t) = create_test_store().await?;
            let collection = collection_with_integer_member(&store).await?;
            assert_eq!(store.get_next_member_order(&collection).await?, 6.0);
            Ok(())
        }

        #[tokio::test]
        async fn add_to_collection_appends_after_an_integer_order() -> Result<()> {
            let (store, _t) = create_test_store().await?;
            let collection = collection_with_integer_member(&store).await?;
            let member = new_node(&store, "text").await?;
            let (_, props) = store
                .add_to_collection(&member, &collection, &json!({}))
                .await?
                .context("the member was not added")?;
            assert_eq!(props["order"], json!(6.0));
            Ok(())
        }

        #[tokio::test]
        async fn bulk_add_to_collections_appends_after_an_integer_order() -> Result<()> {
            let (store, _t) = create_test_store().await?;
            let collection = collection_with_integer_member(&store).await?;
            let member = new_node(&store, "text").await?;
            store
                .bulk_add_to_collections(&[(member.clone(), collection.clone())])
                .await?;
            assert_eq!(
                stored_order(&store, &member, &collection, "member_of").await?,
                ("real".to_string(), 6.0)
            );
            Ok(())
        }

        #[tokio::test]
        async fn relationship_orders_read_an_integer_order() -> Result<()> {
            let (store, _t) = create_test_store().await?;
            let collection = collection_with_integer_member(&store).await?;
            assert_eq!(
                store
                    .get_relationship_orders(&collection, "member_of", "out_node")
                    .await?,
                vec![Some(5.0)]
            );
            Ok(())
        }

        #[tokio::test]
        async fn append_child_edge_appends_after_an_integer_order() -> Result<()> {
            let (store, _t) = create_test_store().await?;
            let (parent, _) = parent_with_integer_child(&store).await?;
            let child = new_node(&store, "text").await?;
            let (order, _) = store.append_child_edge(&parent, &child).await?;
            assert_eq!(order, 6.0);
            Ok(())
        }

        #[tokio::test]
        async fn create_child_node_appends_after_an_integer_order() -> Result<()> {
            let (store, _t) = create_test_store().await?;
            let (parent, _) = parent_with_integer_child(&store).await?;
            let child = store
                .create_child_node_atomic(&parent, "text", "new child", json!({}), None)
                .await?;
            assert_eq!(
                stored_order(&store, &parent, &child.id, "has_child").await?,
                ("real".to_string(), 6.0)
            );
            Ok(())
        }

        #[tokio::test]
        async fn has_child_edge_in_tx_places_after_an_integer_order() -> Result<()> {
            let (store, _t) = create_test_store().await?;
            let (parent, first) = parent_with_integer_child(&store).await?;
            let child = new_node(&store, "text").await?;
            let placement = store
                .with_transaction(move |tx| {
                    Box::pin(async move {
                        SqliteStore::create_has_child_edge_in_tx(tx, &parent, &child, Some(&first))
                            .await
                    })
                })
                .await?;
            assert_eq!(placement.order, 6.0);
            Ok(())
        }

        #[tokio::test]
        async fn move_node_places_after_an_integer_order() -> Result<()> {
            let (store, _t) = create_test_store().await?;
            let (parent, first) = parent_with_integer_child(&store).await?;
            let moving = new_node(&store, "text").await?;
            let placement = store
                .move_node(&moving, Some(&parent), Some(&first))
                .await?;
            assert_eq!(placement.order, 6.0);
            Ok(())
        }

        /// The re-spread rewrites only keys that are not already on their
        /// rank, so an integer order equal to its rank stays an INTEGER, and
        /// the move's second sibling read meets it.
        #[tokio::test]
        async fn move_node_rereads_an_integer_order_after_a_respread() -> Result<()> {
            let (store, _t) = create_test_store().await?;
            let parent = new_node(&store, "text").await?;
            let first = new_node(&store, "text").await?;
            integer_order_edge(&store, &parent, &first, "has_child", 1).await?;
            let second = new_node(&store, "text").await?;
            store
                .create_generic_relationship(
                    &parent,
                    &second,
                    "has_child",
                    None,
                    &json!({ "order": 1.00001 }),
                )
                .await?;

            let moving = new_node(&store, "text").await?;
            let placement = store
                .move_node(&moving, Some(&parent), Some(&first))
                .await?;

            assert_eq!(
                placement.respread,
                vec![(second.clone(), 2.0)],
                "the collapsed gap must re-spread the second sibling only"
            );
            assert_eq!(
                stored_order(&store, &parent, &first, "has_child").await?,
                ("integer".to_string(), 1.0),
                "the first sibling keeps its INTEGER order through the re-spread"
            );
            assert_eq!(placement.order, 1.5);
            Ok(())
        }

        #[tokio::test]
        async fn move_children_to_parent_appends_after_an_integer_order() -> Result<()> {
            let (store, _t) = create_test_store().await?;
            let (parent, _) = parent_with_integer_child(&store).await?;
            // The moved child needs a parent edge to replace.
            let source = new_node(&store, "text").await?;
            let moving = Node::new("text".to_string(), "moving".to_string(), json!({}));
            let (moving_id, version) = (moving.id.clone(), moving.version);
            store.create_node(moving, None, None).await?;
            store.move_node(&moving_id, Some(&source), None).await?;
            assert_eq!(
                move_children_to_parent(&store, &parent, &[(moving_id.as_str(), version)]).await?,
                vec![6.0]
            );
            Ok(())
        }
    }

    /// A cursor left open by one task must not pin another task's reads to a
    /// stale snapshot.
    ///
    /// A SQLite connection with a partially consumed statement sits in an
    /// implicit read transaction, and every later statement on that same
    /// connection is stuck on its snapshot until it finishes. Because these
    /// cursors are drained across `await` points, a single shared reader
    /// connection makes this trivially reachable — including "read the row I
    /// just committed" returning nothing. Each in-flight read therefore gets a
    /// connection of its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_open_cursor_does_not_make_other_reads_stale() -> Result<()> {
        let (store, _t) = create_test_store().await?;

        // Seed a row so the cursor below actually opens a read transaction.
        store
            .create_node(
                Node::new("text".to_string(), "seed".to_string(), json!({})),
                None,
                None,
            )
            .await?;

        // Hold a partially consumed cursor open for the rest of the test.
        let mut held = store.read().await?.query("SELECT id FROM node", ()).await?;
        assert!(held.next().await?.is_some(), "expected at least one row");

        // Commit a new node while that cursor is open…
        let fresh = Node::new("text".to_string(), "fresh".to_string(), json!({}));
        let fresh_id = fresh.id.clone();
        store.create_node(fresh, None, None).await?;

        // …and a read must still see it.
        assert!(
            store.get_node(&fresh_id).await?.is_some(),
            "a read was pinned to a stale snapshot by another task's open cursor"
        );

        drop(held);
        Ok(())
    }

    /// A read issued while another task has a transaction open must see the
    /// database as it was BEFORE that transaction — not its uncommitted rows.
    ///
    /// Sharing one connection with the writer fails this: SQLite shows a connection its
    /// own uncommitted writes, so the reader observes a row that is about to be
    /// rolled back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_does_not_observe_an_open_transaction() -> Result<()> {
        let (store, _t) = create_test_store().await?;

        let ghost_id = uuid::Uuid::new_v4().to_string();

        let db = store.write().await;
        let tx = db.transaction().await?;
        tx.execute(
            "INSERT INTO node (id, node_type, content, properties, title, lifecycle_status, version, created_at, modified_at) \
             VALUES (?1, 'text', 'uncommitted', '{}', NULL, 'active', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            libsql::params![ghost_id.clone()],
        )
        .await?;

        // Read from another task. `timeout` so that a read path which wrongly
        // waits on the write lock fails the test instead of hanging it.
        let reader = {
            let store = store.clone();
            let id = ghost_id.clone();
            tokio::spawn(async move { store.get_node(&id).await })
        };
        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), reader)
            .await
            .context("a concurrent read blocked on the open transaction")???;
        assert!(
            seen.is_none(),
            "read observed a row from another task's uncommitted transaction"
        );

        // Rolling back must leave nothing behind either.
        tx.rollback().await?;
        drop(db);
        assert!(store.get_node(&ghost_id).await?.is_none());

        Ok(())
    }

    /// The data-loss scenario: an acknowledged single-statement write must not
    /// be absorbed into — and rolled back with — another task's transaction.
    ///
    /// Sharing one connection with the writer, the update below runs INSIDE the open
    /// transaction, reports success to its caller, and then vanishes when that
    /// transaction rolls back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_write_is_not_absorbed_by_another_tasks_transaction() -> Result<()> {
        let (store, _t) = create_test_store().await?;

        let keeper = Node::new("text".to_string(), "before".to_string(), json!({}));
        let keeper_id = keeper.id.clone();
        store.create_node(keeper, None, None).await?;

        // Open a transaction and leave it open, as a long import would.
        let db = store.write().await;
        let tx = db.transaction().await?;
        tx.execute(
            "INSERT INTO node (id, node_type, content, properties, title, lifecycle_status, version, created_at, modified_at) \
             VALUES ('doomed-import-row', 'text', 'x', '{}', NULL, 'active', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            (),
        )
        .await?;

        // An unrelated edit lands concurrently.
        let editor = {
            let store = store.clone();
            let id = keeper_id.clone();
            tokio::spawn(async move {
                store
                    .update_node(
                        &id,
                        NodeUpdate {
                            content: Some("after".to_string()),
                            ..Default::default()
                        },
                        None,
                        crate::db::WriteContext::default(),
                    )
                    .await
            })
        };

        // It must be waiting, not executing on our connection.
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert!(
            !editor.is_finished(),
            "a concurrent write completed while another task held an open transaction — \
             it ran inside that transaction"
        );

        // The import fails and rolls back.
        tx.rollback().await?;
        drop(db);

        tokio::time::timeout(std::time::Duration::from_secs(5), editor)
            .await
            .context("the queued write never completed after the transaction ended")???;

        assert!(
            store.get_node("doomed-import-row").await?.is_none(),
            "the rolled-back import row must be gone"
        );
        assert_eq!(
            store.get_node(&keeper_id).await?.expect("keeper").content,
            "after",
            "the acknowledged edit was rolled back with an unrelated transaction"
        );

        Ok(())
    }

    /// A second transaction must queue behind the first, not fail with
    /// "cannot start a transaction within a transaction".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_transaction_queues_instead_of_erroring() -> Result<()> {
        let (store, _t) = create_test_store().await?;

        let parent = Node::new("text".to_string(), "parent".to_string(), json!({}));
        let parent_id = parent.id.clone();
        store.create_node(parent, None, None).await?;

        let db = store.write().await;
        let tx = db.transaction().await?;

        let second = {
            let store = store.clone();
            let parent_id = parent_id.clone();
            tokio::spawn(async move {
                store
                    .create_child_node_atomic(&parent_id, "text", "child", json!({}), None)
                    .await
            })
        };

        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert!(
            !second.is_finished(),
            "a second transaction started while the first was still open"
        );

        tx.rollback().await?;
        drop(db);

        let child = tokio::time::timeout(std::time::Duration::from_secs(5), second)
            .await
            .context("the queued transaction never completed")??
            .context("second transaction failed instead of queueing")?;

        assert_eq!(store.get_children(&parent_id).await?.len(), 1);
        assert_eq!(child.content, "child");

        Ok(())
    }
}
