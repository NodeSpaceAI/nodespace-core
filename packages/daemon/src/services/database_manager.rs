//! Registry and lifecycle skeleton for the daemon's local databases (ADR-053:
//! "One Daemon, Multiple Local Databases").
//!
//! One daemon process serves N registered databases behind its single socket.
//! This module owns the persistent registry — the list of known databases plus
//! which one is the default — and the in-memory map of currently-open
//! databases. Each open database's per-database service set ([`DatabaseServices`])
//! is built on demand by [`DatabaseManager::get_or_open`] from the shared
//! [`SharedContext`] and cached here.
//!
//! The registry persists to a dedicated `~/.nodespace/databases.toml`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use nodespace_core::models::EmbeddingConfig;
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Mutex as AsyncMutex, RwLock, RwLockWriteGuard};
use ulid::Ulid;

use super::assembly::{
    build_database_services, unsupported_required_extensions, DatabaseServices, SharedContext,
};

/// How often the idle reaper scans open databases for eviction (ADR-053:
/// per-database compute scoping).
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// Default idle window before a non-default, non-active database is evicted.
/// Overridable via `NODESPACE_DB_IDLE_SECS`.
const DEFAULT_IDLE_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Resolve the idle-eviction window, honoring `NODESPACE_DB_IDLE_SECS` (seconds)
/// when set to a valid non-zero value; otherwise the built-in default.
fn idle_window() -> Duration {
    match std::env::var("NODESPACE_DB_IDLE_SECS") {
        Ok(raw) => match raw.parse::<u64>() {
            Ok(secs) if secs > 0 => Duration::from_secs(secs),
            _ => DEFAULT_IDLE_WINDOW,
        },
        Err(_) => DEFAULT_IDLE_WINDOW,
    }
}

/// Stable identifier for a registered database.
///
/// Backed by a ULID string: lexicographically sortable and monotonic by
/// creation time, so registry order and creation order agree without a
/// separate sort key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DatabaseId(String);

impl DatabaseId {
    /// Generate a fresh identifier for a newly registered database.
    pub fn generate() -> Self {
        Self(Ulid::new().to_string())
    }

    /// Borrow the identifier as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for DatabaseId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl std::fmt::Display for DatabaseId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A single registered database as stored in `databases.toml`.
///
/// Serialized as a `[[databases]]` array-of-tables entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseEntry {
    /// Stable registry identifier (ULID).
    pub id: DatabaseId,
    /// Human-facing label; renamable without touching the file.
    pub name: String,
    /// Absolute path to the database file.
    pub path: PathBuf,
    /// When the entry was registered.
    pub created_at: DateTime<Utc>,
    /// Last time the database was opened, if ever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_opened_at: Option<DateTime<Utc>>,
    /// Keys an extension stores for this database, string to string, written
    /// beside the fields above and kept verbatim through every load and save.
    /// Core interprets none of them (ADR-083 §3); they are written through
    /// [`DatabaseManager::set_extensions`], which refuses the keys above
    /// ([`DEFINED_ENTRY_KEYS`]).
    ///
    /// Values are strings only. An entry carrying any other value (an
    /// integer, boolean, datetime, array or table) fails the registry load
    /// with an error naming the key, rather than having the value dropped
    /// and then erased from the file by the next save: nothing in core
    /// writes one, so it can only come from editing the file by hand.
    #[serde(flatten, deserialize_with = "deserialize_string_extensions")]
    pub extensions: BTreeMap<String, String>,
}

/// The keys of a `[[databases]]` entry that the registry defines itself, as
/// opposed to the extension keys stored beside them. An extension key may
/// not reuse one: on the next load it would be read as the defined field.
const DEFINED_ENTRY_KEYS: [&str; 5] = ["id", "name", "path", "created_at", "last_opened_at"];

/// Deserialize an entry's extension keys, refusing any value that is not a
/// string (see [`DatabaseEntry::extensions`]).
fn deserialize_string_extensions<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    BTreeMap::<String, toml::Value>::deserialize(deserializer)?
        .into_iter()
        .map(|(key, value)| match value {
            toml::Value::String(value) => Ok((key, value)),
            other => Err(serde::de::Error::custom(format!(
                "extension key `{key}` has a value of type {}, but registry extension keys hold strings only",
                other.type_str()
            ))),
        })
        .collect()
}

/// Runtime status of a registered database, derived at read time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseStatus {
    /// The database is currently open and serving requests.
    Open,
    /// The database file exists on disk but is not currently open.
    Closed,
    /// The registry entry points at a path with no database file present.
    Missing,
    /// The database lists, in its settings node's `required_extensions`, an
    /// extension this daemon does not support, so opening it is refused
    /// (ADR-083 §2). [`DatabaseListing::unsupported_extensions`] names them.
    RequiresExtension,
}

/// A registry entry paired with its current runtime status. This is what the
/// `DatabaseService` handler maps onto the proto `DatabaseInfo` response.
#[derive(Debug, Clone)]
pub struct DatabaseListing {
    pub entry: DatabaseEntry,
    pub status: DatabaseStatus,
    pub is_default: bool,
    /// The required extensions this daemon does not support when `status` is
    /// [`DatabaseStatus::RequiresExtension`]; empty otherwise.
    pub unsupported_extensions: Vec<String>,
}

/// An immutable snapshot of the registry plus per-database status.
#[derive(Debug, Clone, Default)]
pub struct RegistrySnapshot {
    pub databases: Vec<DatabaseListing>,
    pub default_database: Option<DatabaseId>,
}

/// The registry file exists but its contents cannot be used: it is empty
/// (what a crash or power loss leaves behind) or does not parse.
///
/// Retrying cannot change the outcome, since the file is the same on every
/// attempt until someone repairs it. The daemon's startup keys its clean exit
/// on this type (see `incompatible_database::stop_cleanly_on_unusable_registry`)
/// so a service manager does not respawn it into the same failure forever. A
/// read failure (permissions, I/O) is deliberately not this type: it may be
/// transient.
#[derive(Debug)]
pub struct RegistryUnusable {
    pub path: PathBuf,
    pub detail: String,
}

impl std::fmt::Display for RegistryUnusable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "database registry {} cannot be used: {}. Restore it from a backup or delete it \
             to start fresh; your database files are untouched",
            self.path.display(),
            self.detail
        )
    }
}

impl std::error::Error for RegistryUnusable {}

impl RegistryUnusable {
    /// Whether `err`, or anything in its context chain, is a [`RegistryUnusable`].
    pub fn find_in(err: &anyhow::Error) -> Option<&RegistryUnusable> {
        err.chain()
            .find_map(|e| e.downcast_ref::<RegistryUnusable>())
    }
}

/// On-disk representation of `~/.nodespace/databases.toml`.
///
/// `Clone` backs [`DatabaseManager::mutate_and_save`]'s "compute a candidate,
/// persist it, then swap it in" shape: cloning is cheap (a `Vec<DatabaseEntry>`
/// plus an `Option<DatabaseId>`), and every mutator computes its next value
/// from a clone of the current one rather than mutating the live registry.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Registry {
    /// Registered databases, in registration order.
    #[serde(default)]
    pub databases: Vec<DatabaseEntry>,
    /// Identifier of the database that serves routing-header-less requests.
    #[serde(default)]
    pub default_database: Option<DatabaseId>,
}

impl Registry {
    /// Load the registry from `path`. A missing file yields an empty registry
    /// rather than an error — first boot has no registry yet. An empty or
    /// whitespace-only file is NOT a first boot: `save` never writes one
    /// (even an empty registry serializes to `databases = []`), so it is what
    /// power loss between the rename and the data flush leaves behind. Loading
    /// it as "no databases" would make the next save erase every registration.
    ///
    /// Decision: `save` keeps no `.bak` of the previous registry. A silent
    /// restore could resurrect removed databases, and failing loudly leaves
    /// the user's files and the broken registry in place for manual repair.
    pub async fn load(path: &Path) -> Result<Self> {
        match tokio::fs::read_to_string(path).await {
            Ok(contents) if contents.trim().is_empty() => Err(RegistryUnusable {
                path: path.to_path_buf(),
                detail: "it is empty (likely truncated by a crash or power loss), and the \
                         daemon refuses to start with no databases"
                    .to_string(),
            }
            .into()),
            Ok(contents) => toml::from_str(&contents).map_err(|e| {
                RegistryUnusable {
                    path: path.to_path_buf(),
                    detail: format!("it could not be parsed: {e}"),
                }
                .into()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => {
                Err(e).with_context(|| format!("reading database registry {}", path.display()))
            }
        }
    }

    /// Persist the registry to `path`, creating the parent directory if needed.
    ///
    /// Writes to a temp file in the same directory as `path` and atomically
    /// renames it into place, rather than writing `path` directly. `rename`
    /// is atomic on POSIX filesystems, so a hard process kill (crash, OOM,
    /// forced shutdown) at any point during the save can never leave a
    /// truncated or otherwise partially-written `databases.toml` on disk —
    /// the visible file is always either the fully-old or the fully-new
    /// content. The temp file lives next to `path` (same directory) so the
    /// rename stays on the same filesystem, which POSIX atomicity requires;
    /// the pid suffix keeps two daemon instances that raced to save the same
    /// registry from colliding on the same temp path.
    ///
    /// The temp file is `sync_all`ed before the rename and the directory is
    /// synced after it (see [`crate::durable_write`]), so the guarantee also
    /// holds across power loss, not just a process kill.
    ///
    /// Known residual gap: the write below runs via `spawn_blocking`,
    /// dispatching the actual syscalls to a blocking-pool thread. Tokio does not retract an
    /// already-dispatched blocking closure when the task polling this
    /// `.await` is aborted or dropped — so if a caller (e.g.
    /// [`DatabaseManager::mutate_and_save`]) is cancelled while parked
    /// here, the write or rename can still complete on disk moments later,
    /// after the caller has already given up on it. Temp-file-plus-rename
    /// does not close this window — it only shrinks it from "however long
    /// the write takes" to "however long the rename syscall takes" — so
    /// this is deliberately left as-is rather than made abort-aware: every
    /// caller only swaps its candidate into live state after this call has
    /// already resolved `Ok` with no further `.await` in between, so a
    /// stray completed write/rename here can never surface as a false
    /// success — it only means the in-memory view can lag the file by one
    /// write until the next `load()` (e.g. process restart) re-reads it.
    pub async fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            // Owner-only from birth: the registry enumerates every database's
            // on-disk path and shares this directory with the socket and the
            // settings file.
            crate::create_dir_owner_only(parent)
                .await
                .with_context(|| format!("creating registry directory {}", parent.display()))?;
        }
        let contents =
            toml::to_string_pretty(self).context("serializing database registry to TOML")?;

        let tmp_file_name = format!(
            "{}.tmp-{}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("databases.toml"),
            std::process::id(),
        );
        let tmp_path = path.with_file_name(tmp_file_name);

        let (stage, target) = (tmp_path.clone(), path.to_path_buf());
        tokio::task::spawn_blocking(move || {
            crate::durable_write::write_durably(&stage, &target, contents.as_bytes())
        })
        .await
        .context("database registry write task panicked")?
        .with_context(|| {
            format!(
                "saving database registry {} (staged at {})",
                path.display(),
                tmp_path.display()
            )
        })?;

        Ok(())
    }

    fn find(&self, id: &DatabaseId) -> Option<&DatabaseEntry> {
        self.databases.iter().find(|e| &e.id == id)
    }

    /// [`Self::find`], or the standard "not registered" error. Every mutator
    /// and lookup in this file needs exactly this "find or fail" shape;
    /// centralizing it here means the error text is written once instead of
    /// independently at every call site.
    fn find_or_err(&self, id: &DatabaseId) -> Result<&DatabaseEntry> {
        self.find(id)
            .ok_or_else(|| anyhow!("no database registered with id {id}"))
    }
}

/// Owns the database registry and the set of currently-open databases.
///
/// Mutates and persists the registry (create/register/remove/set_default/
/// rename/ensure_default). [`DatabaseManager::get_or_open`] lazily assembles a
/// database's [`DatabaseServices`] from the shared [`SharedContext`] and caches
/// the resulting handle so subsequent requests reuse the same open database.
pub struct DatabaseManager {
    /// Path to `~/.nodespace/databases.toml`.
    registry_path: PathBuf,
    /// The persistent registry, guarded for concurrent mutation.
    registry: RwLock<Registry>,
    /// Databases currently open in this process, keyed by id. Populated lazily
    /// by [`DatabaseManager::get_or_open`]; the shared `Arc` is what request
    /// routing hands to the gRPC handlers.
    open: RwLock<HashMap<DatabaseId, Arc<DatabaseServices>>>,
    /// Last time each open database served a routed request (ADR-053:
    /// per-database compute scoping). Drives idle eviction. `Instant` is
    /// monotonic, so this is unaffected by wall-clock changes.
    last_activity: RwLock<HashMap<DatabaseId, Instant>>,
    /// Per-id locks guarding a database's first open. [`Self::get_or_open`]
    /// acquires the lock for `id` before assembling its service set, so two
    /// concurrent callers requesting the same not-yet-open database converge
    /// on a single `build_database_services` call rather than each
    /// independently opening a writer `SqliteStore` connection against the
    /// same file and racing to create its schema on it — `SqliteStore::new`
    /// permits only one writer at a time, so two overlapping opens either
    /// collide on the write lock or, absent proper `busy_timeout`
    /// sequencing, corrupt schema creation outright (see
    /// `nodespace_core::db::schema::create_schema`'s doc comment for what
    /// closes that gap on the SQLite side — this closes it one layer up, so
    /// the daemon never even attempts the race in the first place). A plain
    /// `std::sync::Mutex` guards the map itself since every access is a bare
    /// lookup/insert with no `.await` in the critical section; each entry's
    /// value is an async mutex, held only while its database's assembly is
    /// in flight. [`Self::remove`] prunes an id's entry once it is gone from
    /// the registry, so this tracks only currently-registered ids — it does
    /// not grow across register/remove churn.
    opening: StdMutex<HashMap<DatabaseId, Arc<AsyncMutex<()>>>>,
    /// Serializes [`Self::create`]. A create checks that its path is free,
    /// builds the database file, and only then inserts the registry entry, so
    /// without this two creates of one path could both pass the check, and the
    /// loser's rollback would delete the winner's file.
    create_lock: AsyncMutex<()>,
    /// Process-global build context (PTY manager + embedding model) every
    /// per-database service set is assembled from.
    context: SharedContext,
    /// Bumped whenever the registry or the open set changes, so observers can
    /// re-read [`DatabaseManager::list`] instead of polling it.
    ///
    /// A counter rather than the snapshot itself: building a snapshot takes the
    /// same locks the mutation is holding, so publishing one from inside a
    /// mutation would invite a deadlock. Observers re-read after waking, which
    /// also means a burst of changes collapses into one refresh — `watch` keeps
    /// only the latest value.
    change_tx: watch::Sender<u64>,
    /// Test-only hook: when set, [`Self::mutate_and_save`] parks at this gate
    /// right before persisting, letting cancellation-safety tests suspend a
    /// mutation mid-flight deterministically (see [`SaveGate`]). This field
    /// does not exist at all in a non-test build.
    #[cfg(test)]
    save_gate: std::sync::Mutex<Option<SaveGate>>,
}

/// Test-only synchronization point injected into
/// [`DatabaseManager::mutate_and_save`] so a test can deterministically
/// suspend a mutation mid-persist and then drop (via `JoinHandle::abort`) the
/// future driving it — reproducing the exact "future dropped while parked at
/// the save await" scenario cancellation-safety must survive, without relying
/// on real filesystem/timing races.
#[cfg(test)]
#[derive(Clone, Default)]
struct SaveGate {
    /// Signaled once a mutation has reached (and is now parked inside) the
    /// gate, so the test knows it is safe to abort the driving task.
    entered: Arc<tokio::sync::Notify>,
    /// The gate waits on this before letting the real save proceed. A test
    /// that never signals it — and instead aborts the driving task — is how
    /// cancellation mid-persist is reproduced.
    release: Arc<tokio::sync::Notify>,
}

/// True if `path` lives under a system temporary directory. macOS purges
/// `$TMPDIR` (`/var/folders/**`) and `/tmp` periodically, so any database file
/// stored there is doomed. Used to catch a registry whose default database was
/// seeded with a throwaway path by a temp-DB run (ADR-053).
fn is_under_system_temp(path: &Path) -> bool {
    // `std::env::temp_dir()` is this process's `$TMPDIR`; also cover the
    // well-known temp roots directly (and their macOS `/private` twins) so the
    // check holds regardless of the daemon's own `$TMPDIR`.
    let mut roots: Vec<PathBuf> = vec![std::env::temp_dir()];
    for extra in [
        "/tmp",
        "/private/tmp",
        "/var/folders",
        "/private/var/folders",
    ] {
        roots.push(PathBuf::from(extra));
    }
    roots.iter().any(|root| path.starts_with(root))
}

/// Decide whether the registry's default database is doomed: its file lives
/// under a system temp directory while the registry itself does not. A registry
/// that itself lives under a temp dir is an intentionally isolated test/dev
/// environment, where a temp default is expected and must be left alone.
fn default_is_doomed(registry_path: &Path, default_path: &Path) -> bool {
    !is_under_system_temp(registry_path) && is_under_system_temp(default_path)
}

impl DatabaseManager {
    /// Load the manager, reading any existing registry from `registry_path`.
    /// `context` is the process-global build context used to assemble each
    /// database's service set on first open.
    pub async fn load(registry_path: PathBuf, context: SharedContext) -> Result<Self> {
        let registry = Registry::load(&registry_path).await?;
        Ok(Self {
            registry_path,
            registry: RwLock::new(registry),
            open: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            opening: StdMutex::new(HashMap::new()),
            create_lock: AsyncMutex::new(()),
            context,
            change_tx: watch::channel(0).0,
            #[cfg(test)]
            save_gate: std::sync::Mutex::new(None),
        })
    }

    /// Observe registry/open-set changes. Wake, then call
    /// [`DatabaseManager::list`] for the current state.
    ///
    /// Used by the tray's Databases submenu, which would otherwise keep showing
    /// the registry as it was when the daemon booted.
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.change_tx.subscribe()
    }

    /// Signal that the registry or the open set changed.
    ///
    /// Deliberately takes no locks: callers invoke it *after* releasing theirs,
    /// so a woken observer calling `list()` cannot deadlock against the mutation
    /// that woke it.
    fn notify_changed(&self) {
        self.change_tx.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Arm the test-only [`SaveGate`] so the next [`Self::mutate_and_save`]
    /// parks right before persisting instead of proceeding straight to disk.
    #[cfg(test)]
    fn set_save_gate(&self, gate: SaveGate) {
        *self.save_gate.lock().unwrap() = Some(gate);
    }

    /// Disarm the test-only [`SaveGate`], restoring normal (non-suspending)
    /// persist behavior.
    #[cfg(test)]
    fn clear_save_gate(&self) {
        *self.save_gate.lock().unwrap() = None;
    }

    /// Default registry path `<nodespace_dir>/databases.toml`.
    ///
    /// Resolved through [`crate::nodespace_dir`] so it follows `NODESPACE_HOME`
    /// in lockstep with the database path — redirecting one without the other is
    /// exactly what let a temp-DB test run poison the real user's registry
    /// (ADR-053).
    pub fn default_registry_path() -> Result<PathBuf> {
        Ok(crate::nodespace_dir()?.join("databases.toml"))
    }

    /// Snapshot every registered database with its current status.
    ///
    /// A database that is not open is checked for extensions it requires that
    /// this daemon does not support, by the same read-only probe the open
    /// guard runs (ADR-083 §2), so a database that was never opened is still
    /// reported as [`DatabaseStatus::RequiresExtension`]. The probe writes
    /// nothing, neither to the database nor to the registry. A database it
    /// cannot read is reported as closed: opening it reports the error.
    pub async fn list(&self) -> RegistrySnapshot {
        // Copy the snapshot out under the locks, then probe without them: a
        // probe reads a file, and the registry must not wait on disk.
        let (entries, default_database) = {
            let registry = self.registry.read().await;
            let open = self.open.read().await;
            let entries: Vec<(DatabaseEntry, bool)> = registry
                .databases
                .iter()
                .map(|entry| (entry.clone(), open.contains_key(&entry.id)))
                .collect();
            (entries, registry.default_database.clone())
        };
        let mut databases = Vec::with_capacity(entries.len());
        for (entry, is_open) in entries {
            let (status, unsupported_extensions) = if is_open {
                (DatabaseStatus::Open, Vec::new())
            } else if !entry.path.exists() {
                (DatabaseStatus::Missing, Vec::new())
            } else {
                match unsupported_required_extensions(&entry.path, &self.context).await {
                    Ok(unsupported) if !unsupported.is_empty() => {
                        (DatabaseStatus::RequiresExtension, unsupported)
                    }
                    Ok(_) => (DatabaseStatus::Closed, Vec::new()),
                    Err(e) => {
                        tracing::debug!(
                            database_id = %entry.id,
                            error = format!("{e:#}"),
                            "could not read a closed database's required extensions"
                        );
                        (DatabaseStatus::Closed, Vec::new())
                    }
                }
            };
            let is_default = default_database.as_ref() == Some(&entry.id);
            databases.push(DatabaseListing {
                entry,
                status,
                is_default,
                unsupported_extensions,
            });
        }
        RegistrySnapshot {
            databases,
            default_database,
        }
    }

    /// The directory managed databases are created in: `database/` beside this
    /// manager's registry file.
    ///
    /// Derived from where the registry lives, not from the ambient home. In the
    /// daemon the registry is `<nodespace dir>/databases.toml` (see
    /// [`Self::default_registry_path`]), so this is `<nodespace dir>/database`;
    /// a manager loaded from a registry elsewhere (an in-process one in a test)
    /// keeps its databases beside that registry instead of writing into the
    /// user's real home.
    fn managed_database_dir(&self) -> PathBuf {
        self.registry_path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join("database")
    }

    /// Create a brand-new database under `name`. When `path` is `None` the
    /// daemon derives a path under its managed database directory
    /// ([`Self::managed_database_dir`]).
    ///
    /// The database file is created and opened BEFORE the registry entry is
    /// persisted, so the registry never advertises a database whose file does
    /// not exist. The open handle is cached, so a freshly created database
    /// reports [`DatabaseStatus::Open`] and serves routed requests immediately.
    /// If registration fails after the file was created, the creation is rolled
    /// back — the handle is closed and the just-created file removed — leaving
    /// the daemon exactly as it was before the call. The same rollback runs if
    /// the future is dropped part-way (a cancelled RPC).
    pub async fn create(&self, name: String, path: Option<PathBuf>) -> Result<DatabaseEntry> {
        let _creating = self.create_lock.lock().await;
        let id = DatabaseId::generate();
        let path = match path {
            Some(path) => path,
            None => self.managed_database_dir().join(format!("{id}.db")),
        };
        // Creating on top of an existing file would silently adopt (and share)
        // foreign data; `register` is the path for existing database files.
        // This check is also what makes the rollback below safe: any file at
        // `path` afterwards is one this call created.
        if path.exists() {
            return Err(anyhow!(
                "a file already exists at {}; use register to add an existing database",
                path.display()
            ));
        }

        // An entry whose file is missing still owns its path: a second entry
        // there would become two independent databases on one file once the
        // first file reappears.
        let wanted = file_identity(&path).await;
        for entry in &self.registry.read().await.databases {
            if file_identity(&entry.path).await == wanted {
                return Err(anyhow!(
                    "{} is already registered as database '{}'",
                    path.display(),
                    entry.name
                ));
            }
        }

        // From here the path holds a file this call created. The rollback runs
        // whether registration fails or this future is dropped (a client
        // disconnect, a deadline) at any await below. The service set lives
        // only in the rollback until it is cached, so nothing else keeps its
        // store open when the files are removed.
        let mut rollback = CreateRollback::new(id.clone(), path.clone());

        // Create and open the database (file, schema, service set) first.
        let (services, _embed_task) = build_database_services(&path, &self.context, id.as_str())
            .await
            .with_context(|| format!("creating database file {}", path.display()))?;
        rollback.services = Some(Arc::new(services));

        // Hold the id's open lock from registration until the handle is
        // cached: a request routed to the id as soon as `insert_entry`
        // persists it waits in `get_or_open` and then finds this handle,
        // instead of racing a second open of the same file. A create that
        // does not finish takes the id's entry back out of the lock map.
        let mut opening_entry = OpeningEntryGuard::new(self, id.clone());
        let opening = self.opening_lock(&id);
        let _opening_guard = opening.lock().await;

        // A future dropped while `insert_entry` saves can leave the registry
        // entry in place (the save may still complete) with the file already
        // removed by the rollback; that entry reports `Missing`.
        let entry = match self.insert_entry(id.clone(), name, path.clone()).await {
            Ok(entry) => entry,
            Err(e) => {
                // Registration failed → roll back the creation: shut the
                // service set down and remove the file this call just
                // created, so a failed create leaves no half-registered
                // state behind.
                rollback.run().await;
                return Err(e);
            }
        };
        // Registered: the file is now the registry's. From here a dropped
        // future only has the service set left to shut down.
        rollback.keep_files = true;

        {
            let mut open = self.open.write().await;
            // Taken only once the lock is held, with no await after, so the
            // set is never in a local that a cancellation could drop.
            if let Some(services) = rollback.services.take() {
                open.insert(id.clone(), services);
            }
        }
        opening_entry.disarm();
        self.touch(&id).await;
        self.notify_changed();
        Ok(entry)
    }

    /// The lock serializing the first open of `id` (see the `opening` field).
    fn opening_lock(&self, id: &DatabaseId) -> Arc<AsyncMutex<()>> {
        let mut opening = self.opening.lock().unwrap_or_else(|e| e.into_inner());
        opening
            .entry(id.clone())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    /// Register an existing database file already present on disk. The name is
    /// derived from the file stem. Registering never creates or moves files, so
    /// the file must already exist — a registry entry pointing at nothing would
    /// report [`DatabaseStatus::Missing`] forever. Use
    /// [`DatabaseManager::create`] for a new database.
    ///
    /// Deduplicates by canonical path: if an existing entry already resolves
    /// to the same file (a literal re-registration, a different relative
    /// path, or a symlink to the same target), that entry is returned as-is
    /// instead of minting a second one. Without this, one SQLite file could
    /// be served as two independent open databases — two `SqliteStore`/
    /// `NodeService`/event-bus/embedding-processor graphs racing each other
    /// on shared on-disk state, with writes through one id invisible to the
    /// other's `WatchNodes` subscribers.
    pub async fn register(&self, path: PathBuf) -> Result<DatabaseEntry> {
        if !path.exists() {
            return Err(anyhow!(
                "no database file exists at {}; use create to make a new database",
                path.display()
            ));
        }
        // Safe to canonicalize now — `path.exists()` above already guarantees
        // this resolves; a relative path or a symlink is normalized to the
        // same absolute, symlink-resolved form an already-registered entry
        // for the same underlying file would also resolve to.
        let canonical = tokio::fs::canonicalize(&path)
            .await
            .with_context(|| format!("failed to resolve path {}", path.display()))?;

        // Hold the write lock across the duplicate check AND the insert
        // below — see `insert_entry_locked`'s doc comment for why a
        // read-then-separately-acquired-write pattern would leave a race.
        let registry = self.registry.write().await;
        for entry in &registry.databases {
            // An existing entry whose file no longer exists (status
            // `Missing`) can't canonicalize and is skipped — it can't be the
            // same file as `path`, which does exist.
            if let Ok(existing_canonical) = tokio::fs::canonicalize(&entry.path).await {
                if existing_canonical == canonical {
                    return Ok(entry.clone());
                }
            }
        }

        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| "database".to_owned());
        let id = DatabaseId::generate();
        self.insert_entry_locked(registry, id, name, path).await
    }

    /// Compute a candidate registry, persist it, and only then splice it into
    /// the live `RwLock` — with no `.await` between the save resolving and
    /// the swap, so cancellation of the calling future can only ever observe
    /// "nothing happened" or "fully happened," never a half-applied mutation.
    ///
    /// `mutate` receives the *current* registry and returns the candidate
    /// next value; it does not touch `registry` itself. That is what makes
    /// this cancellation-safe where the previous `persist_or_rollback` design
    /// was not: that version mutated the live registry in the caller *before*
    /// entering the save `await`, so a future dropped while parked there left
    /// the mutation applied with neither a restore nor `notify_changed` ever
    /// having run (a client disconnect, a `tonic` timeout, a `select!`, or a
    /// shutdown signal mid-mutation). Here, nothing observable changes until
    /// `candidate.save(..)` has already resolved `Ok` — at which point the
    /// remaining code (the assignment, the notify) runs synchronously to
    /// completion with no further await point, so it cannot be interrupted:
    /// Rust futures can only be dropped while parked at an `.await`, not
    /// mid-poll of synchronous code. If the future is dropped while still
    /// parked at the save, `registry` (still holding the untouched pre-call
    /// value) is simply dropped via its own `Drop`, releasing the write lock
    /// with the live registry exactly as it was.
    ///
    /// Every registry mutator below funnels through this one helper so that
    /// property holds everywhere, not just in whichever mutator happened to
    /// get it right — which is exactly how `set_default` first shipped
    /// without it.
    ///
    /// One residual gap this does not close: cancellation *inside*
    /// `candidate.save(..)` itself, below — see the note on
    /// [`Registry::save`]. That gap can only ever leave a stray write
    /// completing on disk after the fact, never a false success, so it is
    /// out of scope for the "no half-applied mutation" guarantee this
    /// helper exists to provide.
    async fn mutate_and_save(
        &self,
        mut registry: RwLockWriteGuard<'_, Registry>,
        mutate: impl FnOnce(&Registry) -> Registry,
    ) -> Result<()> {
        let candidate = mutate(&registry);
        #[cfg(test)]
        {
            // The `MutexGuard` must not live across the `.await` below (it
            // would make this whole future non-`Send`), so the lock is taken
            // and released in this separate statement, before the gate is
            // ever awaited.
            let gate = self.save_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
        }
        candidate.save(&self.registry_path).await?;
        *registry = candidate;
        drop(registry);
        self.notify_changed();
        Ok(())
    }

    /// Unregister a database. This only removes the registry entry — it never
    /// deletes the underlying database file. If the removed database was the
    /// default, the default is cleared. Persists via
    /// [`Self::mutate_and_save`], which computes and saves the post-removal
    /// registry before it ever becomes the live one, so a failed (or
    /// cancelled) save leaves `list()` reporting the database as still
    /// present, never gone when it is still on disk.
    ///
    /// Removes at most one entry, by `id`'s first match — consistent with
    /// every other lookup in this file (`rename`, `set_default`,
    /// `set_extensions`, `get_or_open`, `resolve_database_id`, `Registry::find`
    /// all resolve `id` to a single entry), and with [`DatabaseId`]'s own
    /// contract as a unique key. A registry file that was hand-edited into
    /// having duplicate ids is already in an unsupported state; leaving a
    /// second, id-colliding entry in place after removing the first is no
    /// worse than every other method here already implicitly assuming
    /// uniqueness.
    pub async fn remove(&self, id: &DatabaseId) -> Result<()> {
        // An unregistered id fails here, before it can record a per-id lock.
        self.registry.read().await.find_or_err(id)?;
        // Serialize with an in-flight `get_or_open(id)`: that call resolves the
        // path, then builds the service set without holding the registry lock.
        // Closing before it finishes would find nothing open, and its result
        // would then be cached for a database that is no longer registered.
        // Waiting for the per-id lock lets the open finish first, so the close
        // below retires it. Lock order matches `get_or_open`: per-id lock, then
        // registry.
        let lock = self.opening_lock(id);
        let _opening_guard = lock.lock().await;
        let registry = self.registry.write().await;
        registry.find_or_err(id)?;
        self.mutate_and_save(registry, |registry| {
            let mut next = registry.clone();
            if let Some(index) = next.databases.iter().position(|e| &e.id == id) {
                next.databases.remove(index);
            }
            if next.default_database.as_ref() == Some(id) {
                next.default_database = None;
            }
            next
        })
        .await?;
        // Tear down the database's compute (processor + event watcher) as well as
        // its registry entry — unregistering must not leave a detached watcher
        // running (ADR-053: per-database compute scoping). Uses the no-notify
        // variant: `mutate_and_save` already notified observers of the
        // registry change above (covering the case where the removed database
        // was never opened, so the ordinary `close` below would be a no-op),
        // and calling the public `close` here too would double-notify for a
        // database that happened to be open at removal time.
        self.close_without_notify(id).await;
        // `id` is gone from the registry now, so its per-id opening lock (see
        // that field's doc comment) has nothing left to guard: no future
        // `get_or_open(id)` can succeed past the registry lookup. Drop the
        // entry rather than leaving it — `DatabaseId::generate()` mints a
        // fresh ULID per registration, so a register-open-remove cycle
        // (a supported workflow, e.g. scratch databases) would otherwise
        // accumulate an orphaned lock per cycle for the life of the process.
        // A `get_or_open(id)` queued on this lock holds a clone of the `Arc`;
        // removing the map entry doesn't affect it, and once it gets the lock
        // it fails at the registry lookup.
        self.opening
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        Ok(())
    }

    /// Mark a registered database as the default served for header-less
    /// requests. Persists via [`Self::mutate_and_save`]: the new default is
    /// only computed as a candidate and saved before it ever becomes the live
    /// default, so a failed (or cancelled) save leaves the previous default
    /// in place.
    pub async fn set_default(&self, id: &DatabaseId) -> Result<()> {
        let registry = self.registry.write().await;
        registry.find_or_err(id)?;
        self.mutate_and_save(registry, |registry| {
            let mut next = registry.clone();
            next.default_database = Some(id.clone());
            next
        })
        .await
    }

    /// Rename the human-facing label of a registered database. Does not touch
    /// the underlying file. Persists via [`Self::mutate_and_save`]: the
    /// renamed candidate is saved before it ever becomes the live registry,
    /// so a failed (or cancelled) save leaves the previous name in place.
    pub async fn rename(&self, id: &DatabaseId, name: String) -> Result<()> {
        let registry = self.registry.write().await;
        registry.find_or_err(id)?;
        self.mutate_and_save(registry, |registry| {
            let mut next = registry.clone();
            if let Some(entry) = next.databases.iter_mut().find(|e| &e.id == id) {
                entry.name = name;
            }
            next
        })
        .await
    }

    /// Write extension keys on a registered database's entry (ADR-083 §3).
    ///
    /// Each `(key, value)` sets `key` to `value`, or removes it when the value
    /// is `None`. The entries apply in order, so a repeated key ends with its
    /// last value, and all of them land in one save. Core interprets none of
    /// the keys or values. A key the registry defines itself
    /// ([`DEFINED_ENTRY_KEYS`]) is rejected before anything is written, and an
    /// unregistered `id` fails as not found. Persists via
    /// [`Self::mutate_and_save`]: a failed (or cancelled) save leaves the
    /// previous keys in place, and only a successful one notifies
    /// [`Self::subscribe_changes`] subscribers.
    pub async fn set_extensions(
        &self,
        id: &DatabaseId,
        entries: &[(String, Option<String>)],
    ) -> Result<()> {
        if let Some((key, _)) = entries
            .iter()
            .find(|(key, _)| DEFINED_ENTRY_KEYS.contains(&key.as_str()))
        {
            return Err(anyhow!(
                "`{key}` is a key the database registry defines; it cannot be used as an extension key"
            ));
        }
        let registry = self.registry.write().await;
        registry.find_or_err(id)?;
        self.mutate_and_save(registry, |registry| {
            let mut next = registry.clone();
            if let Some(entry) = next.databases.iter_mut().find(|e| &e.id == id) {
                for (key, value) in entries {
                    match value {
                        Some(value) => {
                            entry.extensions.insert(key.clone(), value.clone());
                        }
                        None => {
                            entry.extensions.remove(key);
                        }
                    }
                }
            }
            next
        })
        .await
    }

    /// Ensure a default database is registered, returning its id.
    ///
    /// On first boot the registry is empty; this registers `path` under `name`
    /// and marks it the default so header-less requests always have a database
    /// to route to (ADR-053). Idempotent: if a default is already set it is
    /// returned untouched, and if the registry has entries but no default the
    /// first entry is adopted rather than registering a duplicate. Never
    /// re-adds `path` or overrides an existing default.
    pub async fn ensure_default_registered(
        &self,
        name: String,
        path: PathBuf,
    ) -> Result<DatabaseId> {
        // Fast path: a default is already set.
        if let Some(id) = self.registry.read().await.default_database.clone() {
            return Ok(id);
        }
        // Take the write lock and re-check — a concurrent caller may have
        // registered the default between the read above and this acquire.
        let registry = self.registry.write().await;
        if let Some(id) = registry.default_database.clone() {
            return Ok(id);
        }
        // Entries exist but no default → adopt the first as default.
        if let Some(first) = registry.databases.first() {
            let id = first.id.clone();
            self.mutate_and_save(registry, {
                let id = id.clone();
                move |registry| {
                    let mut next = registry.clone();
                    next.default_database = Some(id.clone());
                    next
                }
            })
            .await?;
            return Ok(id);
        }
        // Empty registry → register the default database.
        let id = DatabaseId::generate();
        self.mutate_and_save(registry, {
            let id = id.clone();
            move |registry| {
                let mut next = registry.clone();
                next.databases.push(DatabaseEntry {
                    id: id.clone(),
                    name,
                    path,
                    created_at: Utc::now(),
                    last_opened_at: None,
                    extensions: BTreeMap::new(),
                });
                next.default_database = Some(id.clone());
                next
            }
        })
        .await?;
        Ok(id)
    }

    /// The on-disk path of the default database, if a default is set.
    ///
    /// This is the path the daemon actually serves for header-less requests —
    /// resolved from the registry, not the `NODESPACED_DB_PATH`/default the
    /// caller passed at boot — so callers can log the truth rather than a value
    /// the registry may override.
    pub async fn default_database_path(&self) -> Option<PathBuf> {
        let registry = self.registry.read().await;
        let id = registry.default_database.as_ref()?;
        registry.find(id).map(|entry| entry.path.clone())
    }

    /// Guard against silent data loss (ADR-053): if the registry's default
    /// database points under a system temp directory — which the OS periodically
    /// purges — replace it with a fresh default at `standard_path` so the daemon
    /// never serves a disappearing database as the user's "Default".
    ///
    /// A no-op when there is no default, when the default already lives at a
    /// durable path, or when the registry itself lives under a temp directory
    /// (an intentionally isolated test/dev environment). Returns the new default
    /// id when a repair occurred.
    pub async fn repair_doomed_default(&self, standard_path: &Path) -> Result<Option<DatabaseId>> {
        let doomed = {
            let registry = self.registry.read().await;
            match registry
                .default_database
                .as_ref()
                .and_then(|id| registry.find(id))
            {
                Some(entry) if default_is_doomed(&self.registry_path, &entry.path) => {
                    entry.path.clone()
                }
                _ => return Ok(None),
            }
        };
        let new_id = self.set_standard_default(standard_path).await?;
        tracing::warn!(
            doomed_path = %doomed.display(),
            repaired_to = %standard_path.display(),
            "registry default database pointed under a system temp directory (the OS purges these); re-pointed the default to the standard location to prevent silent data loss"
        );
        Ok(Some(new_id))
    }

    /// Drop the current default entry (if any) and register a fresh "Default"
    /// at `standard_path`, marking it the default. Persists via
    /// [`Self::mutate_and_save`]: the candidate (doomed entry removed, fresh
    /// one added) is saved before it ever becomes the live registry, so a
    /// failed (or cancelled) save leaves neither the doomed entry gone nor
    /// the new one half-registered. Returns the new id. The doomed file
    /// itself is never touched — only the registry entry is replaced. Runs on
    /// every daemon boot via [`Self::repair_doomed_default`], so a save
    /// failure here is not a rare edge path.
    async fn set_standard_default(&self, standard_path: &Path) -> Result<DatabaseId> {
        let registry = self.registry.write().await;
        let standard_path = standard_path.to_path_buf();
        // An entry that already names the standard file becomes the default
        // instead of gaining a twin: two entries on one file are two
        // independent open databases.
        let standard_identity = file_identity(&standard_path).await;
        let mut existing = None;
        for entry in &registry.databases {
            if file_identity(&entry.path).await == standard_identity {
                existing = Some(entry.id.clone());
                break;
            }
        }
        let id = existing.clone().unwrap_or_else(DatabaseId::generate);
        self.mutate_and_save(registry, {
            let id = id.clone();
            move |registry| {
                let mut next = registry.clone();
                // `id`s are unique (see `DatabaseId`'s docs), so at most one
                // entry matches the previous default.
                if let Some(prev) = next.default_database.take() {
                    if prev != id {
                        if let Some(index) = next.databases.iter().position(|e| e.id == prev) {
                            next.databases.remove(index);
                        }
                    }
                }
                if existing.is_none() {
                    next.databases.push(DatabaseEntry {
                        id: id.clone(),
                        name: "Default".to_string(),
                        path: standard_path.clone(),
                        created_at: Utc::now(),
                        last_opened_at: None,
                        extensions: BTreeMap::new(),
                    });
                }
                next.default_database = Some(id.clone());
                next
            }
        })
        .await?;
        Ok(id)
    }

    /// Resolve the database a request targets from its `x-ns-database-id`
    /// routing header (ADR-053).
    ///
    /// An explicit header selects a registered database; an absent header
    /// routes to the default so existing single-database clients keep working
    /// unchanged. Errors if the header names an unregistered database, or if it
    /// is absent and no default has been set.
    pub async fn resolve_database_id(&self, header: Option<&str>) -> Result<DatabaseId> {
        let registry = self.registry.read().await;
        match header {
            Some(raw) => {
                let id = DatabaseId::from(raw.to_string());
                registry.find_or_err(&id)?;
                Ok(id)
            }
            None => registry
                .default_database
                .clone()
                .ok_or_else(|| anyhow!("no default database is set")),
        }
    }

    /// Return the per-database service set for `id`, assembling (opening) it
    /// lazily on first request and caching it for reuse.
    ///
    /// A cached handle is returned immediately; otherwise the registry entry's
    /// path is resolved and its [`DatabaseServices`] are built from the shared
    /// [`SharedContext`], cached, and returned. Errors if `id` is not
    /// registered.
    ///
    /// Concurrent first-opens of the same id converge on a single assembly:
    /// [`Self::opening`] serializes callers per-id BEFORE any of them touches
    /// SQLite, so only one ever calls `build_database_services` (which opens
    /// the writer connection and runs `create_schema`) for a given id at a
    /// time — every other concurrent caller waits on the same lock and then
    /// takes the fast path above once the first caller finishes. Opens of
    /// *distinct* ids still don't serialize against each other, since each id
    /// gets its own lock. This used to be enforced only after the fact (build
    /// twice, keep whichever landed first, shut the other down) — that let
    /// two callers open independent writer connections to the same file at
    /// the same time, which is exactly the shape `create_schema`'s
    /// transaction-wrap doc comment describes as unsafe otherwise.
    pub async fn get_or_open(&self, id: &DatabaseId) -> Result<Arc<DatabaseServices>> {
        // Fast path: already open.
        if let Some(services) = self.open.read().await.get(id).cloned() {
            self.touch(id).await;
            return Ok(services);
        }

        let lock = self.opening_lock(id);
        let _opening_guard = lock.lock().await;

        // Re-check now that we hold the per-id lock: another caller may have
        // finished opening this exact id while we were waiting for it.
        if let Some(services) = self.open.read().await.get(id).cloned() {
            self.touch(id).await;
            return Ok(services);
        }

        // Resolve the registry entry's on-disk path before the (slow) build.
        let path = {
            let registry = self.registry.read().await;
            registry.find_or_err(id)?.path.clone()
        };

        // Assemble the service set (opens SQLite, seeds schema). Held only by
        // this one caller for this id, per the lock above — no concurrent
        // assembly of the same database can be racing this. The per-database
        // embedding-wiring task is detached, matching the boot path.
        // `last_opened_at` bookkeeping is deferred.
        let (services, _embed_task) = build_database_services(&path, &self.context, id.as_str())
            .await
            .with_context(|| format!("opening database {id}"))?;

        Ok(self.cache_or_discard(id, Arc::new(services)).await)
    }

    /// Publish `services` as the open handle for `id`.
    ///
    /// [`Self::get_or_open`]'s per-id lock means, in practice, nothing else
    /// can have cached `id` between that caller resolving the path and
    /// calling here — so the `existing` branch below should never trigger
    /// from that call site. It stays as a defensive re-check rather than a
    /// bare insert because this is the one place that would need to know how
    /// to retire a loser if that ever stopped being true: `services.shutdown()`
    /// is not optional cleanup. `build_database_services` starts the set's
    /// background work (ai-chat event watcher, embedding wiring) *before* it
    /// returns, and letting an unwanted `Arc` simply fall out of scope stops
    /// none of it — the watcher task holds a clone of the very `NodeService`
    /// that owns the event sender it is waiting on, so its channel can never
    /// close and it runs — pinning a second store, node service, and
    /// processor — for the rest of the process's life, unreachable from
    /// `close`/`close_all` because the registry never listed it.
    async fn cache_or_discard(
        &self,
        id: &DatabaseId,
        services: Arc<DatabaseServices>,
    ) -> Arc<DatabaseServices> {
        let mut open = self.open.write().await;
        if let Some(existing) = open.get(id).cloned() {
            drop(open);
            services.shutdown().await;
            self.touch(id).await;
            return existing;
        }
        open.insert(id.clone(), services.clone());
        drop(open);
        self.touch(id).await;
        // The open set changed: observers showing an open/closed marker need this.
        self.notify_changed();
        services
    }

    /// Record that `id` just served a request, resetting its idle timer
    /// (ADR-053: per-database compute scoping).
    async fn touch(&self, id: &DatabaseId) {
        self.last_activity
            .write()
            .await
            .insert(id.clone(), Instant::now());
    }

    /// Close one open database, dropping only that database's compute — its
    /// `EmbeddingProcessor`, event watcher, and any turn still in flight
    /// (ADR-053: per-database compute scoping). Returns `true` if the database
    /// was open.
    ///
    /// This never touches the process-global embedding model: the shared NLP
    /// engine and its GPU context stay up for the other databases. Releasing the
    /// GPU context is one-way and belongs solely to daemon shutdown. Callers must
    /// not close the default or the active database.
    pub async fn close(&self, id: &DatabaseId) -> bool {
        let closed = self.close_without_notify(id).await;
        if closed {
            self.notify_changed();
        }
        closed
    }

    /// Core of [`Self::close`] without the notify. `remove` uses this
    /// directly: it already notifies once (unconditionally, via
    /// `mutate_and_save`) for the registry change, and would otherwise
    /// double-notify — once for the registry, once more here — when the
    /// removed database happened to be open.
    async fn close_without_notify(&self, id: &DatabaseId) -> bool {
        let services = self.open.write().await.remove(id);
        self.last_activity.write().await.remove(id);
        let Some(services) = services else {
            return false;
        };
        services.shutdown().await;
        true
    }

    /// Close every open database (ADR-053: per-database compute scoping),
    /// dropping each one's processor and event watcher. Called on daemon
    /// shutdown before the process-global GPU context is released exactly once.
    pub async fn shutdown_all(&self) {
        let mut open = self.open.write().await;
        for services in open.values() {
            services.shutdown().await;
        }
        open.clear();
        self.last_activity.write().await.clear();
    }

    /// Spawn the background idle reaper (ADR-053: per-database compute scoping).
    ///
    /// Every [`IDLE_CHECK_INTERVAL`] it evicts each open database that is all of:
    /// not the default, not the active database, idle beyond the configured
    /// window, and not mid-drain on embeddings. Evicted databases reopen
    /// transparently on their next request via [`DatabaseManager::get_or_open`].
    /// The default and active databases are never evicted, so a single-database
    /// install is unaffected.
    pub fn spawn_idle_reaper(self: &Arc<Self>) {
        let this = Arc::clone(self);
        let window = idle_window();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(IDLE_CHECK_INTERVAL);
            // Skip the immediate first tick so nothing is evicted at boot.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                this.evict_idle_databases(window).await;
            }
        });
    }

    /// Evict every open database that has been idle longer than `window` and is
    /// neither the default, the active database, mid-drain on embeddings, nor
    /// mid-turn on ai-chat (ADR-053: per-database compute scoping).
    ///
    /// "Idle" here is purely RPC-driven: `last_activity` only advances when a
    /// request routes through the manager, and a running ai-chat turn never
    /// does — it works entirely through handles it cloned when the database was
    /// opened. A turn is also not protected by the active-database check, since
    /// that follows the app's foreground `WatchNodes` stream and moves the
    /// moment the user switches databases. Left to the activity clock alone, a
    /// long turn on a backgrounded database would therefore look exactly like an
    /// abandoned one; the explicit in-flight check below is what tells them
    /// apart.
    pub async fn evict_idle_databases(&self, window: Duration) {
        let default_id = self.registry.read().await.default_database.clone();
        let active_id = self.context.scheduler.active_id();
        let now = Instant::now();

        // Collect candidates under the read locks, then close them afterward so
        // we never hold `open` while awaiting the per-database writes in `close`.
        let candidates: Vec<(DatabaseId, Arc<DatabaseServices>)> = {
            let open = self.open.read().await;
            let activity = self.last_activity.read().await;
            open.iter()
                .filter(|(id, _)| default_id.as_ref() != Some(*id))
                .filter(|(id, _)| active_id.as_deref() != Some(id.as_str()))
                .filter(|(id, _)| {
                    // A database with no recorded activity has only just been
                    // inserted into `open` (the touch lands a moment later) — treat
                    // it as freshly used, never as idle, so it can't be evicted in
                    // that window.
                    activity
                        .get(*id)
                        .map(|seen| now.duration_since(*seen) > window)
                        .unwrap_or(false)
                })
                .map(|(id, services)| (id.clone(), services.clone()))
                .collect()
        };

        for (id, services) in candidates {
            // Never evict a database with an ai-chat turn in flight. Closing
            // under a running turn does not stop it reaching the store — it
            // holds its own handles — so the turn would keep writing to a
            // database the manager has forgotten, and the next request would
            // reopen it, find the chat node still `processing`, and recover it
            // into a second concurrent run of the same turn.
            if services.local_agent.has_active_turns().await {
                continue;
            }
            // Never evict a database with embedding work still queued — its
            // processor is mid-drain.
            if has_pending_embeddings(&services).await {
                continue;
            }
            if self.close(&id).await {
                tracing::info!(
                    database_id = %id,
                    "Evicted idle database (ADR-053 per-database compute scoping)"
                );
            }
        }
    }

    /// Push a new entry into the registry and persist it. The first registered
    /// database becomes the default. Persists via [`Self::mutate_and_save`]:
    /// the candidate (with the new entry appended) is saved before it ever
    /// becomes the live registry, so a failed (or cancelled) save leaves the
    /// registry map exactly as it was, never drifting from the file on disk.
    async fn insert_entry(
        &self,
        id: DatabaseId,
        name: String,
        path: PathBuf,
    ) -> Result<DatabaseEntry> {
        let registry = self.registry.write().await;
        self.insert_entry_locked(registry, id, name, path).await
    }

    /// Same as [`Self::insert_entry`], but taking a write guard the caller
    /// already holds instead of acquiring its own.
    ///
    /// [`Self::register`] needs this: it must decide whether to insert a new
    /// entry based on a check (does any existing entry already resolve to
    /// this file?) that has to hold the write lock continuously through the
    /// insert, otherwise two concurrent `register` calls for the same path
    /// could both pass the check before either has inserted, minting two
    /// registry entries over one file anyway.
    async fn insert_entry_locked(
        &self,
        registry: RwLockWriteGuard<'_, Registry>,
        id: DatabaseId,
        name: String,
        path: PathBuf,
    ) -> Result<DatabaseEntry> {
        let entry = DatabaseEntry {
            id: id.clone(),
            name,
            path,
            created_at: Utc::now(),
            last_opened_at: None,
            extensions: BTreeMap::new(),
        };
        self.mutate_and_save(registry, {
            let entry = entry.clone();
            move |registry| {
                let mut next = registry.clone();
                next.databases.push(entry.clone());
                if next.default_database.is_none() {
                    next.default_database = Some(id.clone());
                }
                next
            }
        })
        .await?;
        Ok(entry)
    }
}

/// A key that two registry paths share exactly when they name the same
/// database file. An existing file resolves through symlinks; a missing one
/// resolves its parent folder and keeps the file name, so a registered entry
/// whose file is gone still matches a path that would recreate it.
async fn file_identity(path: &Path) -> PathBuf {
    if let Ok(canonical) = tokio::fs::canonicalize(path).await {
        return canonical;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => match tokio::fs::canonicalize(parent).await {
            Ok(parent) => parent.join(name),
            Err(_) => path.to_path_buf(),
        },
        _ => path.to_path_buf(),
    }
}

/// Undoes a [`DatabaseManager::create`] that does not finish: closes the
/// service set it built and removes the file it created.
///
/// It runs explicitly on a failed registration ([`Self::run`]) and, through
/// `Drop`, when the create future is dropped part-way (the RPC was cancelled).
/// `Drop` cannot await, so it hands the same work to a spawned task. It holds
/// no reference to the manager: the service set stays out of the open set until
/// registration has succeeded, so there is nothing to unregister.
struct CreateRollback {
    id: DatabaseId,
    path: PathBuf,
    /// The built service set, until it is cached as the open handle.
    services: Option<Arc<DatabaseServices>>,
    /// Set once the registry owns the file, so only the service set is closed.
    keep_files: bool,
}

impl CreateRollback {
    fn new(id: DatabaseId, path: PathBuf) -> Self {
        Self {
            id,
            path,
            services: None,
            keep_files: false,
        }
    }

    /// Roll back now, and leave nothing for `Drop`. The fields are cleared
    /// only once the work is done, so a drop part-way repeats it.
    async fn run(&mut self) {
        #[cfg(test)]
        let mut closed = true;
        if let Some(services) = &self.services {
            services.shutdown().await;
            #[cfg(test)]
            {
                closed = services.is_shut_down();
            }
        }
        // The rollback held the only handle: dropping it closes the store
        // before the files go.
        self.services = None;
        if !self.keep_files {
            remove_database_files(&self.path).await;
        }
        self.keep_files = true;
        #[cfg(test)]
        if closed {
            record_rolled_back(&self.path);
        }
    }

    /// `Drop`'s share of the rollback, for a set that still needs closing.
    async fn undo(services: Arc<DatabaseServices>, path: PathBuf, remove: bool) {
        services.shutdown().await;
        #[cfg(test)]
        let closed = services.is_shut_down();
        drop(services);
        if remove {
            remove_database_files(&path).await;
        }
        #[cfg(test)]
        if closed {
            record_rolled_back(&path);
        }
    }
}

impl Drop for CreateRollback {
    fn drop(&mut self) {
        let services = self.services.take();
        let remove = !self.keep_files;
        if services.is_none() && !remove {
            return;
        }
        tracing::warn!(
            database_id = %self.id,
            path = %self.path.display(),
            "database create did not finish; rolling it back"
        );
        match (services, tokio::runtime::Handle::try_current()) {
            (Some(services), Ok(runtime)) => {
                runtime.spawn(Self::undo(services, self.path.clone(), remove));
            }
            // No set to close (the build itself failed or was dropped), or no
            // runtime to close it on: remove the files now. Doing it on a
            // spawned task would let a quick retry of the same path create a
            // new database that the task then strips of its sidecars.
            (services, _) => {
                // Closing the store comes before the files go.
                drop(services);
                if remove {
                    remove_database_files_sync(&self.path);
                }
            }
        }
    }
}

/// Takes `id` back out of the manager's open-lock map when a create does not
/// finish; [`DatabaseManager::remove`] prunes it for a registered id.
struct OpeningEntryGuard<'a> {
    manager: &'a DatabaseManager,
    id: DatabaseId,
    armed: bool,
}

impl<'a> OpeningEntryGuard<'a> {
    fn new(manager: &'a DatabaseManager, id: DatabaseId) -> Self {
        Self {
            manager,
            id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OpeningEntryGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut opening = self
                .manager
                .opening
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // Another caller still holding this mutex (a `get_or_open` waiter)
            // must keep sharing it with later callers, or a third caller would
            // mint a fresh one and open the same file twice.
            if opening
                .get(&self.id)
                .is_some_and(|lock| Arc::strong_count(lock) == 1)
            {
                opening.remove(&self.id);
            }
        }
    }
}

/// Paths whose create was rolled back after the service set was confirmed shut
/// down and dropped; lets a test observe that the rollback really did that.
#[cfg(test)]
static ROLLED_BACK: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn record_rolled_back(path: &Path) {
    ROLLED_BACK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(path.to_path_buf());
}

/// The database file and its sidecars, the sidecars first: the file is what a
/// retry checks for, so while it exists no new database can start there.
fn database_file_candidates(path: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for suffix in ["-wal", "-shm"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        candidates.push(PathBuf::from(file));
    }
    candidates.push(path.to_path_buf());
    candidates
}

/// Blocking twin of [`remove_database_files`], for `Drop`.
fn remove_database_files_sync(path: &Path) {
    for candidate in database_file_candidates(path) {
        match std::fs::remove_file(&candidate) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                path = %candidate.display(),
                error = %e,
                "failed to remove database file while rolling back a failed create"
            ),
        }
    }
}

/// Best-effort removal of a database file and its SQLite sidecars (`-wal`,
/// `-shm`) while rolling back a failed create. Failures are logged rather than
/// returned — the caller is already unwinding a more meaningful error.
async fn remove_database_files(path: &Path) {
    let candidates = database_file_candidates(path);
    for candidate in candidates {
        match tokio::fs::remove_file(&candidate).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                path = %candidate.display(),
                error = %e,
                "failed to remove database file while rolling back a failed create"
            ),
        }
    }
}

/// Whether a database still has stale embeddings queued (ADR-053). Used to hold
/// off idle eviction while its processor is mid-drain. A database whose model
/// has not yet wired (or has none) has no processor running, so it reports no
/// pending work.
async fn has_pending_embeddings(services: &DatabaseServices) -> bool {
    let guard = services.embedding_state.read().await;
    let Some(ready) = guard.as_ref() else {
        return false;
    };
    // Debounce window `0` counts every stale root, not just those past debounce —
    // any queued work should defer eviction.
    match ready
        .embedding_service
        .store()
        .get_stale_embedding_root_ids(None, 0, EmbeddingConfig::default().max_retries)
        .await
    {
        Ok(ids) => !ids.is_empty(),
        Err(e) => {
            tracing::warn!(error = %e, "failed to check pending embeddings during idle sweep");
            // On error, be conservative and treat the database as busy.
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nodespace_agent::pty::PtySessionManager;
    use nodespace_core::services::EmbeddingScheduler;
    use nodespace_nlp_engine::EmbeddingService;
    use tokio::sync::watch;

    /// A model-less build context: `has_model = false` makes
    /// [`build_database_services`] skip all embedding wiring, so the watch
    /// channel is never consumed and dropping the sender is harmless.
    fn test_context() -> SharedContext {
        let (_tx, model) = watch::channel::<Option<Arc<EmbeddingService>>>(None);
        SharedContext {
            pty_manager: Arc::new(PtySessionManager::new()),
            acp_sessions: Arc::new(crate::services::acp_sessions::AcpSessions::for_daemon()),
            model,
            has_model: false,
            scheduler: Arc::new(EmbeddingScheduler::new()),
            serving_ended: tokio_util::sync::CancellationToken::new(),
            subtree_gate_factory: Arc::new(std::sync::OnceLock::new()),
            local_agent: crate::SharedLocalAgent::new(),
            extensions: crate::DaemonExtensions::none(),
        }
    }

    /// Build a `DatabaseManager` backed by a fresh temp directory, returning
    /// the manager, the `TempDir` (keep it alive for the duration of the
    /// test — dropping it deletes the directory), and the registry file path
    /// within it. Every test that needs to break persistence
    /// ([`break_registry_persistence`]) or reload from disk needs that path;
    /// returning it here means those tests don't each independently
    /// reconstruct `dir.path().join("databases.toml")`.
    async fn temp_manager() -> (DatabaseManager, tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let registry_path = dir.path().join("databases.toml");
        (
            DatabaseManager::load(registry_path.clone(), test_context())
                .await
                .unwrap(),
            dir,
            registry_path,
        )
    }

    /// With no path, a database is created beside the manager's own registry,
    /// not under the ambient home: a manager loaded from a temp dir must never
    /// write into the user's real `~/.nodespace/database/`.
    #[tokio::test]
    async fn create_without_a_path_stays_beside_the_registry() {
        let (mgr, dir, _registry_path) = temp_manager().await;

        let created = mgr.create("Work".into(), None).await.unwrap();

        assert_eq!(
            created.path.parent(),
            Some(dir.path().join("database").as_path())
        );
        assert!(created.path.exists());
    }

    #[tokio::test]
    async fn ensure_default_registers_on_empty_and_is_idempotent() {
        let (mgr, _dir, _registry_path) = temp_manager().await;
        let id = mgr
            .ensure_default_registered("Default".into(), PathBuf::from("/tmp/ns.db"))
            .await
            .unwrap();

        let snap = mgr.list().await;
        assert_eq!(snap.databases.len(), 1);
        assert_eq!(snap.default_database.as_ref(), Some(&id));
        assert!(snap.databases[0].is_default);

        // A second call is a no-op: same id, no new entry, name not overridden.
        let again = mgr
            .ensure_default_registered("Other".into(), PathBuf::from("/tmp/other.db"))
            .await
            .unwrap();
        assert_eq!(again, id);
        let snap = mgr.list().await;
        assert_eq!(snap.databases.len(), 1);
        assert_eq!(snap.databases[0].entry.name, "Default");
    }

    #[test]
    fn default_is_doomed_flags_temp_default_under_a_durable_registry() {
        let temp_default = std::env::temp_dir().join("throwaway").join("db");
        let durable_registry = PathBuf::from("/durable-home/.nodespace/databases.toml");
        let durable_default = PathBuf::from("/durable-home/.nodespace/database/nodespace.db");

        // Durable registry + temp default → doomed (the poisoning we repair).
        assert!(default_is_doomed(&durable_registry, &temp_default));
        // Durable registry + durable default → healthy.
        assert!(!default_is_doomed(&durable_registry, &durable_default));
        // Isolated registry (itself under temp) → never doomed; a temp default
        // is intentional there, and repairing it would clobber test fixtures.
        let temp_registry = std::env::temp_dir().join("iso").join("databases.toml");
        assert!(!default_is_doomed(&temp_registry, &temp_default));
    }

    #[tokio::test]
    async fn repair_doomed_default_is_noop_for_isolated_registry() {
        // temp_manager's registry lives under a temp dir → isolated env, so even
        // a temp default must be left alone. This is what keeps the daemon's own
        // test suites from "repairing" (and clobbering) their own fixtures.
        let (mgr, _dir, _registry_path) = temp_manager().await;
        let temp_db = std::env::temp_dir().join("iso-db").join("nodespace.db");
        mgr.ensure_default_registered("Default".into(), temp_db.clone())
            .await
            .unwrap();

        let repaired = mgr
            .repair_doomed_default(&PathBuf::from(
                "/durable-home/.nodespace/database/nodespace.db",
            ))
            .await
            .unwrap();

        assert!(repaired.is_none());
        assert_eq!(mgr.default_database_path().await.as_ref(), Some(&temp_db));
    }

    #[tokio::test]
    async fn set_standard_default_replaces_the_previous_default() {
        let (mgr, _dir, _registry_path) = temp_manager().await;
        let doomed = std::env::temp_dir().join("old").join("db");
        mgr.ensure_default_registered("Default".into(), doomed)
            .await
            .unwrap();

        let standard = PathBuf::from("/durable-home/.nodespace/database/nodespace.db");
        let new_id = mgr.set_standard_default(&standard).await.unwrap();

        // Exactly one entry — the doomed one is gone, replaced by the standard
        // default the registry now serves.
        let snap = mgr.list().await;
        assert_eq!(snap.databases.len(), 1);
        assert_eq!(snap.default_database.as_ref(), Some(&new_id));
        assert_eq!(mgr.default_database_path().await.as_ref(), Some(&standard));
    }

    /// Opening a database in a folder the user chose must not change that
    /// folder's mode: only daemon-owned directories are narrowed to owner-only.
    #[cfg(unix)]
    #[tokio::test]
    async fn create_leaves_the_mode_of_a_caller_chosen_folder_alone() {
        use std::os::unix::fs::PermissionsExt;
        let (mgr, dir, _registry_path) = temp_manager().await;
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::set_permissions(&project, std::fs::Permissions::from_mode(0o755)).unwrap();

        mgr.create("Work".into(), Some(project.join("work.db")))
            .await
            .unwrap();

        let mode = std::fs::metadata(&project).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    /// A missing parent of a caller-chosen path is created, so create still
    /// works for a new folder.
    #[tokio::test]
    async fn create_makes_a_missing_parent_of_a_caller_chosen_path() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let path = dir.path().join("new").join("nested").join("work.db");

        mgr.create("Work".into(), Some(path.clone())).await.unwrap();

        assert!(path.exists());
    }

    #[tokio::test]
    async fn set_standard_default_reuses_an_entry_already_at_the_standard_path() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let standard = dir.path().join("database").join("nodespace.db");
        let existing = mgr
            .ensure_default_registered("Default".into(), standard.clone())
            .await
            .unwrap();
        let doomed = std::env::temp_dir()
            .join("doomed-scratch")
            .join("scratch.db");
        let doomed_id = mgr
            .insert_entry(DatabaseId::generate(), "scratch".into(), doomed)
            .await
            .unwrap()
            .id;
        mgr.set_default(&doomed_id).await.unwrap();

        let id = mgr.set_standard_default(&standard).await.unwrap();

        let snap = mgr.list().await;
        let at_standard = snap
            .databases
            .iter()
            .filter(|d| d.entry.path == standard)
            .count();
        assert_eq!(at_standard, 1, "one file must have exactly one entry");
        assert_eq!(id, existing);
        assert_eq!(snap.default_database.as_ref(), Some(&existing));
        assert!(snap.databases.iter().all(|d| d.entry.id != doomed_id));
    }

    #[tokio::test]
    async fn create_refuses_the_path_of_a_registered_entry_whose_file_is_missing() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let path = dir.path().join("gone.db");
        mgr.insert_entry(DatabaseId::generate(), "Gone".into(), path.clone())
            .await
            .unwrap();
        assert!(!path.exists());

        let err = mgr.create("Again".into(), Some(path.clone())).await;

        assert!(err.is_err(), "second entry for one file must be refused");
        assert_eq!(mgr.list().await.databases.len(), 1);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn concurrent_creates_of_one_path_yield_one_entry() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let path = dir.path().join("race.db");

        let (a, b) = tokio::join!(
            mgr.create("A".into(), Some(path.clone())),
            mgr.create("B".into(), Some(path.clone()))
        );

        assert_eq!(a.is_ok() as u8 + b.is_ok() as u8, 1);
        assert_eq!(mgr.list().await.databases.len(), 1);
        assert!(path.exists(), "the winner's file must survive the loser");
    }

    #[tokio::test]
    async fn set_standard_default_rolls_back_when_save_fails() {
        let (mgr, _dir, registry_path) = temp_manager().await;
        let doomed = std::env::temp_dir()
            .join("doomed-for-set-standard-default-rollback-test")
            .join("db");
        let doomed_id = mgr
            .ensure_default_registered("Default".into(), doomed.clone())
            .await
            .unwrap();

        break_registry_persistence(&registry_path).await;

        let standard = PathBuf::from("/durable-home/.nodespace/database/nodespace.db");
        mgr.set_standard_default(&standard).await.unwrap_err();

        // Pre-call state fully restored: the doomed entry is still
        // registered (not replaced by a new, unpersisted one) and still the
        // default. Runs on every daemon boot via `repair_doomed_default`, so
        // a failed save here must not leave the registry worse off than
        // either the pre- or post-repair state.
        let snap = mgr.list().await;
        assert_eq!(snap.databases.len(), 1, "the doomed entry must be restored");
        assert_eq!(snap.databases[0].entry.id, doomed_id);
        assert_eq!(snap.databases[0].entry.path, doomed);
        assert_eq!(snap.default_database.as_ref(), Some(&doomed_id));

        // With persistence restored, the same call succeeds cleanly.
        tokio::fs::remove_dir(&registry_path).await.unwrap();
        let new_id = mgr.set_standard_default(&standard).await.unwrap();
        let snap = mgr.list().await;
        assert_eq!(snap.databases.len(), 1);
        assert_eq!(snap.databases[0].entry.id, new_id);
        assert_eq!(snap.default_database.as_ref(), Some(&new_id));
    }

    #[tokio::test]
    async fn ensure_default_registered_empty_registry_rolls_back_when_save_fails() {
        let (mgr, dir, registry_path) = temp_manager().await;

        break_registry_persistence(&registry_path).await;

        mgr.ensure_default_registered("Default".into(), dir.path().join("db"))
            .await
            .unwrap_err();

        // Pre-call state restored: no entry, no default.
        let snap = mgr.list().await;
        assert!(snap.databases.is_empty());
        assert_eq!(snap.default_database, None);

        // With persistence restored, the same call succeeds cleanly.
        tokio::fs::remove_dir(&registry_path).await.unwrap();
        let id = mgr
            .ensure_default_registered("Default".into(), dir.path().join("db"))
            .await
            .unwrap();
        let snap = mgr.list().await;
        assert_eq!(snap.databases.len(), 1);
        assert_eq!(snap.default_database.as_ref(), Some(&id));
    }

    #[tokio::test]
    async fn ensure_default_registered_adopt_first_rolls_back_when_save_fails() {
        let (mgr, dir, registry_path) = temp_manager().await;

        // Reach "entries exist, no default" through the public API (rather
        // than only the state ensure_default_registered itself would
        // produce): register two, then remove the default one — exactly
        // what a caller unregistering the current default does in practice.
        let first = mgr
            .ensure_default_registered("First".into(), dir.path().join("first.db"))
            .await
            .unwrap();
        let second_path = dir.path().join("second.db");
        std::fs::write(&second_path, b"").unwrap();
        let second = mgr.register(second_path).await.unwrap();
        mgr.remove(&first).await.unwrap();
        assert_eq!(mgr.list().await.default_database, None);

        break_registry_persistence(&registry_path).await;

        mgr.ensure_default_registered("Ignored".into(), dir.path().join("ignored.db"))
            .await
            .unwrap_err();

        // Pre-call state restored: still no default, no new entry, the
        // surviving entry untouched.
        let snap = mgr.list().await;
        assert_eq!(snap.default_database, None);
        assert_eq!(snap.databases.len(), 1);
        assert_eq!(snap.databases[0].entry.id, second.id);

        // With persistence restored, the same call succeeds and adopts
        // `second` as the default.
        tokio::fs::remove_dir(&registry_path).await.unwrap();
        let adopted = mgr
            .ensure_default_registered("Ignored".into(), dir.path().join("ignored.db"))
            .await
            .unwrap();
        assert_eq!(adopted, second.id);
        assert_eq!(mgr.list().await.default_database.as_ref(), Some(&second.id));
    }

    /// A `databases.toml` whose one entry carries two extension keys beside
    /// the fields the registry defines.
    const REGISTRY_WITH_EXTENSION_KEYS: &str = r#"
default_database = "01J00000000000000000000000"

[[databases]]
id = "01J00000000000000000000000"
name = "Work"
path = "/tmp/work.db"
created_at = "2026-01-02T03:04:05Z"
plugin_state = "keep"
plugin_label = "blue"
"#;

    /// A registry file whose one entry carries `line` beside the fields the
    /// registry defines.
    fn registry_with_entry_line(line: &str) -> String {
        format!(
            "[[databases]]\nid = \"01J00000000000000000000000\"\nname = \"Work\"\n\
             path = \"/tmp/work.db\"\ncreated_at = \"2026-01-02T03:04:05Z\"\n{line}\n"
        )
    }

    /// Register one database and return the manager, its temp dir, the
    /// registry path and the database's id.
    async fn manager_with_one_database() -> (DatabaseManager, tempfile::TempDir, PathBuf, DatabaseId)
    {
        let (mgr, dir, registry_path) = temp_manager().await;
        let id = mgr
            .ensure_default_registered("Default".into(), dir.path().join("db"))
            .await
            .unwrap();
        (mgr, dir, registry_path, id)
    }

    fn set(key: &str, value: &str) -> (String, Option<String>) {
        (key.to_string(), Some(value.to_string()))
    }

    fn unset(key: &str) -> (String, Option<String>) {
        (key.to_string(), None)
    }

    fn string_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// Extension keys load as strings beside the defined fields, survive a
    /// save and reload, and a second save of what was loaded writes the same
    /// file.
    #[tokio::test]
    async fn extension_keys_round_trip_through_load_and_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("databases.toml");
        std::fs::write(&path, REGISTRY_WITH_EXTENSION_KEYS).unwrap();

        let loaded = Registry::load(&path).await.unwrap();
        let entry = &loaded.databases[0];
        assert_eq!(entry.id.as_str(), "01J00000000000000000000000");
        assert_eq!(entry.name, "Work");
        assert_eq!(entry.path, PathBuf::from("/tmp/work.db"));
        assert_eq!(entry.created_at.to_rfc3339(), "2026-01-02T03:04:05+00:00");
        assert_eq!(
            entry.extensions,
            string_map(&[("plugin_label", "blue"), ("plugin_state", "keep")]),
            "only the keys the registry does not define load into extensions"
        );

        loaded.save(&path).await.unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        let reloaded = Registry::load(&path).await.unwrap();
        assert_eq!(reloaded.databases[0].extensions, entry.extensions);
        assert_eq!(reloaded.databases[0].id, entry.id);
        assert_eq!(reloaded.databases[0].created_at, entry.created_at);
        assert_eq!(reloaded.default_database, loaded.default_database);

        reloaded.save(&path).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
    }

    /// `Registry::save` persists through the durable helper: file sync, then
    /// rename, then directory sync.
    #[tokio::test]
    async fn registry_save_syncs_the_file_then_renames_then_syncs_the_directory() {
        use crate::durable_write::tests::{record_writes_to, Step};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("databases.toml");
        let log = record_writes_to(&path);
        Registry::default().save(&path).await.unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            [Step::SyncTemp, Step::Rename, Step::SyncDir]
        );
    }

    /// A zero-length or whitespace-only registry is what a crash leaves behind;
    /// it must not load as "no databases" (the next save would erase every
    /// registration). A genuinely absent file is still a first boot.
    #[tokio::test]
    async fn an_empty_registry_file_is_corrupt_but_an_absent_one_is_first_boot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("databases.toml");

        let first_boot = Registry::load(&path).await.unwrap();
        assert!(first_boot.databases.is_empty() && first_boot.default_database.is_none());

        for body in ["", "   \n\t\n"] {
            std::fs::write(&path, body).unwrap();
            let err = format!("{:#}", Registry::load(&path).await.unwrap_err());
            assert!(err.contains("it is empty"), "got: {err}");
            assert!(DatabaseManager::load(path.clone(), test_context())
                .await
                .is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body, "left alone");
        }
    }

    /// An empty registry that `save` itself wrote must load back (it is not
    /// zero-length), so the corruption check never rejects our own output.
    #[tokio::test]
    async fn a_saved_empty_registry_loads_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("databases.toml");
        Registry::default().save(&path).await.unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().trim().is_empty());
        let loaded = Registry::load(&path).await.unwrap();
        assert!(loaded.databases.is_empty());
    }

    /// A value that is not a string is never carried: the registry fails to
    /// load, with an error naming the key, for every TOML value type other
    /// than a string.
    #[tokio::test]
    async fn a_non_string_extension_value_fails_the_registry_load() {
        let cases = [
            ("plugin_count = 3", "integer"),
            ("plugin_ratio = 0.5", "float"),
            ("plugin_flag = true", "boolean"),
            ("plugin_seen = 2026-02-03T04:05:06Z", "datetime"),
            ("plugin_labels = [\"a\", \"b\"]", "array"),
            ("plugin_extra = { level = 3 }", "table"),
        ];
        for (line, kind) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("databases.toml");
            std::fs::write(&path, registry_with_entry_line(line)).unwrap();
            let key = line.split(' ').next().unwrap();

            let err = format!("{:#}", Registry::load(&path).await.unwrap_err());
            assert!(
                err.contains(&format!("extension key `{key}` has a value of type {kind}"))
                    && err.contains("strings only"),
                "a {kind} value must fail the load naming `{key}`, got: {err}"
            );
            assert!(
                DatabaseManager::load(path, test_context()).await.is_err(),
                "the manager must not start on a registry carrying a {kind} value"
            );
        }

        // The same entry with a string value loads, so the failures above
        // come from the value's type alone.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("databases.toml");
        std::fs::write(&path, registry_with_entry_line("plugin_count = \"3\"")).unwrap();
        let loaded = Registry::load(&path).await.unwrap();
        assert_eq!(
            loaded.databases[0].extensions,
            string_map(&[("plugin_count", "3")])
        );
    }

    /// `DEFINED_ENTRY_KEYS` is exactly the set of keys a fully populated entry
    /// serializes, so a field added to `DatabaseEntry` cannot be shadowed by
    /// an extension key that `set_extensions` failed to refuse.
    #[test]
    fn defined_entry_keys_match_the_serialized_entry() {
        let entry = DatabaseEntry {
            id: DatabaseId::from("01J00000000000000000000000".to_string()),
            name: "Work".into(),
            path: PathBuf::from("/tmp/work.db"),
            created_at: Utc::now(),
            last_opened_at: Some(Utc::now()),
            extensions: BTreeMap::new(),
        };
        let table: BTreeMap<String, toml::Value> =
            toml::from_str(&toml::to_string(&entry).unwrap()).unwrap();
        let mut serialized: Vec<&str> = table.keys().map(String::as_str).collect();
        let mut defined = DEFINED_ENTRY_KEYS.to_vec();
        serialized.sort_unstable();
        defined.sort_unstable();
        assert_eq!(serialized, defined);
    }

    /// Several keys land in one save: subscribers see exactly one change, and
    /// the keys are on disk afterwards.
    #[tokio::test]
    async fn set_extensions_writes_every_entry_in_one_save() {
        let (mgr, _dir, registry_path, id) = manager_with_one_database().await;
        let before = *mgr.subscribe_changes().borrow();

        mgr.set_extensions(
            &id,
            &[
                set("plugin_state", "keep"),
                set("plugin_label", "blue"),
                set("plugin_mode", "on"),
            ],
        )
        .await
        .unwrap();

        let after = *mgr.subscribe_changes().borrow();
        assert_eq!(
            after.wrapping_sub(before),
            1,
            "all entries must be written in a single save"
        );
        let expected = string_map(&[
            ("plugin_label", "blue"),
            ("plugin_mode", "on"),
            ("plugin_state", "keep"),
        ]);
        assert_eq!(mgr.list().await.databases[0].entry.extensions, expected);
        let on_disk = Registry::load(&registry_path).await.unwrap();
        assert_eq!(on_disk.databases[0].extensions, expected);
    }

    /// `None` removes a key and leaves the others; a later entry for the same
    /// key wins over an earlier one.
    #[tokio::test]
    async fn set_extensions_none_removes_a_key() {
        let (mgr, _dir, registry_path, id) = manager_with_one_database().await;
        mgr.set_extensions(
            &id,
            &[set("plugin_state", "keep"), set("plugin_label", "blue")],
        )
        .await
        .unwrap();

        mgr.set_extensions(
            &id,
            &[
                unset("plugin_state"),
                set("plugin_label", "red"),
                unset("plugin_absent"),
            ],
        )
        .await
        .unwrap();
        let expected = string_map(&[("plugin_label", "red")]);
        assert_eq!(mgr.list().await.databases[0].entry.extensions, expected);
        assert_eq!(
            Registry::load(&registry_path).await.unwrap().databases[0].extensions,
            expected
        );

        mgr.set_extensions(&id, &[set("plugin_label", "green"), unset("plugin_label")])
            .await
            .unwrap();
        assert!(mgr.list().await.databases[0].entry.extensions.is_empty());
    }

    /// A key that is not a bare TOML key (one with a dot or a space, or an
    /// empty one) is written quoted, so it loads back as the same flat key.
    /// Written bare, a dotted key would load as a nested table and fail the
    /// load.
    #[tokio::test]
    async fn set_extensions_round_trips_keys_that_need_quoting() {
        let (mgr, _dir, registry_path, id) = manager_with_one_database().await;

        mgr.set_extensions(
            &id,
            &[set("ext.key", "a"), set("ext key", "b"), set("", "c")],
        )
        .await
        .unwrap();

        let reloaded = DatabaseManager::load(registry_path, test_context())
            .await
            .unwrap();
        assert_eq!(
            reloaded.list().await.databases[0].entry.extensions,
            string_map(&[("", "c"), ("ext key", "b"), ("ext.key", "a")])
        );
    }

    /// An unregistered id fails as not found, and nothing is written or
    /// announced.
    #[tokio::test]
    async fn set_extensions_for_an_unknown_id_is_not_found() {
        let (mgr, _dir, registry_path, _id) = manager_with_one_database().await;
        let file_before = std::fs::read_to_string(&registry_path).unwrap();
        let changes = mgr.subscribe_changes();

        let unknown = DatabaseId::from("01JUNKNOWN0000000000000000".to_string());
        let err = mgr
            .set_extensions(&unknown, &[set("plugin_state", "keep")])
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("no database registered with id 01JUNKNOWN0000000000000000"),
            "got: {err}"
        );
        assert!(!changes.has_changed().unwrap());
        assert_eq!(
            std::fs::read_to_string(&registry_path).unwrap(),
            file_before
        );
    }

    /// Each key the registry defines is refused, whether set or removed, even
    /// alongside valid keys: nothing is written, the live entry is unchanged
    /// and subscribers are not notified.
    #[tokio::test]
    async fn set_extensions_rejects_each_key_the_registry_defines() {
        let (mgr, _dir, registry_path, id) = manager_with_one_database().await;
        let file_before = std::fs::read_to_string(&registry_path).unwrap();
        let entry_before = mgr.list().await.databases[0].entry.clone();
        let changes = mgr.subscribe_changes();

        for key in ["id", "name", "path", "created_at", "last_opened_at"] {
            for entry in [set(key, "x"), unset(key)] {
                let err = mgr
                    .set_extensions(&id, &[set("plugin_state", "keep"), entry])
                    .await
                    .unwrap_err();
                assert!(
                    err.to_string()
                        .contains(&format!("`{key}` is a key the database registry defines")),
                    "`{key}` must be refused, got: {err}"
                );
            }
        }

        assert!(
            !changes.has_changed().unwrap(),
            "a refused call must not notify"
        );
        assert_eq!(
            std::fs::read_to_string(&registry_path).unwrap(),
            file_before
        );
        let entry_after = &mgr.list().await.databases[0].entry;
        assert!(entry_after.extensions.is_empty());
        assert_eq!(entry_after.name, entry_before.name);
        assert_eq!(entry_after.path, entry_before.path);
    }

    /// A failed save leaves the previous keys live and notifies no one; once
    /// persistence works again the same call succeeds and notifies.
    #[tokio::test]
    async fn set_extensions_rolls_back_when_save_fails() {
        let (mgr, _dir, registry_path, id) = manager_with_one_database().await;
        mgr.set_extensions(&id, &[set("plugin_state", "a")])
            .await
            .unwrap();

        break_registry_persistence(&registry_path).await;
        let changes = mgr.subscribe_changes();

        mgr.set_extensions(&id, &[set("plugin_state", "b"), set("plugin_label", "c")])
            .await
            .unwrap_err();

        assert_eq!(
            mgr.list().await.databases[0].entry.extensions,
            string_map(&[("plugin_state", "a")]),
            "the previous keys must stay live after a failed save"
        );
        assert!(
            !changes.has_changed().unwrap(),
            "a failed save must not notify subscribers"
        );

        tokio::fs::remove_dir(&registry_path).await.unwrap();
        mgr.set_extensions(&id, &[set("plugin_state", "b"), set("plugin_label", "c")])
            .await
            .unwrap();
        assert!(
            changes.has_changed().unwrap(),
            "a successful set_extensions must notify subscribers"
        );
        assert_eq!(
            mgr.list().await.databases[0].entry.extensions,
            string_map(&[("plugin_label", "c"), ("plugin_state", "b")])
        );
    }

    /// A registry mutation rewrites the whole file; the extension keys of the
    /// entry it touches come through unchanged.
    #[tokio::test]
    async fn a_rename_keeps_extension_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("databases.toml");
        std::fs::write(&path, REGISTRY_WITH_EXTENSION_KEYS).unwrap();
        let before = Registry::load(&path).await.unwrap();
        let mgr = DatabaseManager::load(path.clone(), test_context())
            .await
            .unwrap();

        mgr.rename(&before.databases[0].id, "Renamed".into())
            .await
            .unwrap();

        let after = Registry::load(&path).await.unwrap();
        assert_eq!(after.databases[0].name, "Renamed");
        assert_eq!(
            after.databases[0].extensions,
            before.databases[0].extensions
        );
        assert_eq!(mgr.list().await.databases[0].entry.extensions.len(), 2);
    }

    /// Put a directory at `registry_path`, so any subsequent `Registry::save`
    /// fails — the temp-file write beside it still succeeds, but the final
    /// rename onto a directory does not — without touching any in-memory
    /// state. The one shared way every save-*failure* test below (and
    /// `failed_create_rolls_back_and_leaves_the_daemon_serviceable`) breaks
    /// persistence — distinct from the cancellation tests further down,
    /// which suspend a real save mid-flight via `SaveGate` rather than
    /// making it fail outright. Tolerates `registry_path` not existing yet —
    /// a manager that has never successfully saved has no file there to
    /// remove first.
    async fn break_registry_persistence(registry_path: &Path) {
        match tokio::fs::remove_file(registry_path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!("failed to remove {}: {e}", registry_path.display()),
        }
        tokio::fs::create_dir(registry_path).await.unwrap();
    }

    #[tokio::test]
    async fn remove_rolls_back_when_save_fails() {
        let (mgr, dir, registry_path) = temp_manager().await;

        // Two entries, so removing the first also exercises index-preserving
        // restoration rather than a trivial single-element case.
        let first = mgr
            .ensure_default_registered("First".into(), dir.path().join("first.db"))
            .await
            .unwrap();
        let second_path = dir.path().join("second.db");
        std::fs::write(&second_path, b"").unwrap();
        let second = mgr.register(second_path).await.unwrap();

        break_registry_persistence(&registry_path).await;

        mgr.remove(&first).await.unwrap_err();

        // Pre-call state fully restored: both entries present, in their
        // original order (not the removed one pushed to the end), and the
        // default — cleared in memory as part of the same mutation — back in
        // place.
        let snap = mgr.list().await;
        assert_eq!(snap.databases.len(), 2, "removed entry must be restored");
        assert_eq!(
            snap.databases[0].entry.id, first,
            "restored entry must be back at its original index"
        );
        assert_eq!(snap.databases[1].entry.id, second.id);
        assert_eq!(
            snap.default_database.as_ref(),
            Some(&first),
            "default cleared in memory must be restored on a failed save"
        );

        // With persistence restored, the same removal succeeds cleanly. `first`
        // was never opened (Closed), so `close()`'s own notify is a no-op —
        // this exercises `remove`'s unconditional notify on success.
        tokio::fs::remove_dir(&registry_path).await.unwrap();
        let changes = mgr.subscribe_changes();
        mgr.remove(&first).await.unwrap();
        assert!(
            changes.has_changed().unwrap(),
            "a successful remove must notify subscribers even for a database that was never opened"
        );
        let snap = mgr.list().await;
        assert_eq!(snap.databases.len(), 1);
        assert_eq!(snap.databases[0].entry.id, second.id);
    }

    #[tokio::test]
    async fn remove_of_a_non_default_entry_rolls_back_without_touching_the_default() {
        let (mgr, dir, registry_path) = temp_manager().await;

        // `first` becomes the default (first entry ever registered); `second`
        // is not. This is the scenario `remove_rolls_back_when_save_fails`
        // does not cover — it only removes the entry that IS the default, so
        // the apply phase there always clears `default_database` and a bug
        // that instead unconditionally *assigns* `default_database` in the
        // rollback (rather than restoring it only when the apply phase
        // touched it) would go unnoticed.
        let first = mgr
            .ensure_default_registered("First".into(), dir.path().join("first.db"))
            .await
            .unwrap();
        let second_path = dir.path().join("second.db");
        std::fs::write(&second_path, b"").unwrap();
        let second = mgr.register(second_path).await.unwrap();
        assert_eq!(mgr.list().await.default_database.as_ref(), Some(&first));

        break_registry_persistence(&registry_path).await;

        // Remove the NON-default database. The apply phase never touches
        // `default_database` at all in this case.
        mgr.remove(&second.id).await.unwrap_err();

        let snap = mgr.list().await;
        assert_eq!(snap.databases.len(), 2, "removed entry must be restored");
        assert_eq!(
            snap.default_database.as_ref(),
            Some(&first),
            "the default must be untouched by a failed removal of a different, non-default entry"
        );
    }

    #[tokio::test]
    async fn remove_of_an_open_database_notifies_exactly_once() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let entry = mgr
            .create("Open".into(), Some(dir.path().join("open.db")))
            .await
            .unwrap();
        // `create` opens the database as a side effect of registering it.
        assert_eq!(
            mgr.list().await.databases[0].status,
            DatabaseStatus::Open,
            "precondition: the database must be open for this test to exercise the close() path"
        );

        let before = *mgr.subscribe_changes().borrow();
        mgr.remove(&entry.id).await.unwrap();
        let after = *mgr.subscribe_changes().borrow();

        // `remove` notifies once for the registry change (via
        // `mutate_and_save`); closing the open handle must not notify a
        // second time for what is, to a subscriber, a single logical event.
        assert_eq!(
            after.wrapping_sub(before),
            1,
            "removing an open database must notify exactly once, not twice"
        );
    }

    /// `remove` must wait for an in-flight `get_or_open` of the same id, which
    /// holds the per-id lock while it builds the service set, so the set that
    /// open produces is closed by the removal and not left running.
    #[tokio::test]
    async fn remove_waits_for_an_in_flight_open_of_the_same_id() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let id = mgr
            .ensure_default_registered("Scratch".into(), dir.path().join("scratch.db"))
            .await
            .unwrap();
        let mgr = Arc::new(mgr);
        let lock = {
            let mut opening = mgr.opening.lock().unwrap();
            opening
                .entry(id.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        let in_flight_open = lock.lock().await;

        let remover = {
            let mgr = Arc::clone(&mgr);
            let id = id.clone();
            tokio::spawn(async move { mgr.remove(&id).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !remover.is_finished(),
            "remove must wait while an open of the same id is in flight"
        );
        assert_eq!(
            mgr.list().await.databases.len(),
            1,
            "the entry must stay registered until the open has finished"
        );

        drop(in_flight_open);
        remover.await.unwrap().unwrap();
        assert!(mgr.list().await.databases.is_empty());
    }

    /// Whichever way a concurrent `get_or_open` and `remove` of one id
    /// interleave, no service set may stay open for the removed id.
    #[tokio::test]
    async fn concurrent_open_and_remove_leave_no_open_set_for_a_removed_id() {
        for round in 0..6 {
            let (mgr, dir, _registry_path) = temp_manager().await;
            let id = mgr
                .ensure_default_registered("Scratch".into(), dir.path().join("scratch.db"))
                .await
                .unwrap();
            let mgr = Arc::new(mgr);
            let opener = {
                let (mgr, id) = (Arc::clone(&mgr), id.clone());
                tokio::spawn(async move { mgr.get_or_open(&id).await.map(|_| ()) })
            };
            let remover = {
                let (mgr, id) = (Arc::clone(&mgr), id.clone());
                tokio::spawn(async move {
                    tokio::task::yield_now().await;
                    mgr.remove(&id).await
                })
            };
            let _ = opener.await.unwrap();
            remover.await.unwrap().unwrap();
            assert!(
                !mgr.open.read().await.contains_key(&id),
                "round {round}: a removed database must not stay open"
            );
        }
    }

    /// A dropped create guard must keep the id's opening lock while another
    /// caller still holds it, and prune it once nobody does.
    #[tokio::test]
    async fn opening_entry_guard_keeps_a_lock_another_caller_holds() {
        let (mgr, _dir, _registry_path) = temp_manager().await;
        let id = DatabaseId::generate();

        let held = mgr.opening_lock(&id);
        drop(OpeningEntryGuard::new(&mgr, id.clone()));
        assert!(
            mgr.opening.lock().unwrap().contains_key(&id),
            "a lock still held by another caller must stay in the map"
        );

        drop(held);
        drop(OpeningEntryGuard::new(&mgr, id.clone()));
        assert!(
            !mgr.opening.lock().unwrap().contains_key(&id),
            "an unheld lock must be pruned"
        );
    }

    /// `remove` must prune the removed id's per-id opening lock, not just its
    /// registry entry and open handle.
    ///
    /// `DatabaseId::generate()` mints a fresh ULID per registration, so a
    /// register→open→remove cycle (a supported workflow: scratch/test
    /// databases, or any scripted create-then-delete flow) would otherwise
    /// leave an orphaned `Arc<AsyncMutex<()>>` behind on every cycle, growing
    /// `opening` unboundedly across a long-lived daemon process.
    #[tokio::test]
    async fn remove_prunes_the_id_from_the_opening_lock_map() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let db_path = dir.path().join("scratch.db");
        let id = mgr
            .ensure_default_registered("Scratch".into(), db_path)
            .await
            .unwrap();
        // `get_or_open` (not `create`, which builds its service set directly
        // and never touches `opening`) is what records the per-id lock.
        mgr.get_or_open(&id).await.unwrap();
        assert!(
            mgr.opening.lock().unwrap().contains_key(&id),
            "precondition: opening the database through get_or_open must record its per-id lock"
        );

        mgr.remove(&id).await.unwrap();

        assert!(
            !mgr.opening.lock().unwrap().contains_key(&id),
            "remove must drop the id's opening lock, not leave it orphaned"
        );
    }

    #[tokio::test]
    async fn rename_rolls_back_when_save_fails() {
        let (mgr, dir, registry_path) = temp_manager().await;
        let id = mgr
            .ensure_default_registered("Original".into(), dir.path().join("db"))
            .await
            .unwrap();

        break_registry_persistence(&registry_path).await;

        mgr.rename(&id, "Renamed".into()).await.unwrap_err();

        // list() must still report the pre-call name — a rename that only
        // "succeeded" in memory would silently revert on the next restart.
        let snap = mgr.list().await;
        assert_eq!(snap.databases[0].entry.name, "Original");

        // With persistence restored, the same rename succeeds cleanly.
        tokio::fs::remove_dir(&registry_path).await.unwrap();
        mgr.rename(&id, "Renamed".into()).await.unwrap();
        assert_eq!(mgr.list().await.databases[0].entry.name, "Renamed");
    }

    #[tokio::test]
    async fn set_default_rolls_back_when_save_fails() {
        let (mgr, dir, registry_path) = temp_manager().await;
        let first = mgr
            .ensure_default_registered("First".into(), dir.path().join("first.db"))
            .await
            .unwrap();
        let second_path = dir.path().join("second.db");
        std::fs::write(&second_path, b"").unwrap();
        let second = mgr.register(second_path).await.unwrap();

        break_registry_persistence(&registry_path).await;

        mgr.set_default(&second.id).await.unwrap_err();

        // The previous default must still be reported — not the one that only
        // got as far as being written into memory before the save failed.
        assert_eq!(mgr.list().await.default_database.as_ref(), Some(&first));

        // With persistence restored, the same call succeeds cleanly and
        // notifies subscribers (matching insert_entry/rename).
        tokio::fs::remove_dir(&registry_path).await.unwrap();
        let changes = mgr.subscribe_changes();
        mgr.set_default(&second.id).await.unwrap();
        assert!(
            changes.has_changed().unwrap(),
            "a successful set_default must notify subscribers"
        );
        assert_eq!(mgr.list().await.default_database.as_ref(), Some(&second.id));
    }

    #[tokio::test]
    async fn resolve_database_id_routes_header_and_default() {
        let (mgr, _dir, _registry_path) = temp_manager().await;
        let default = mgr
            .ensure_default_registered("Default".into(), PathBuf::from("/tmp/ns.db"))
            .await
            .unwrap();

        // Absent header routes to the default.
        assert_eq!(mgr.resolve_database_id(None).await.unwrap(), default);
        // An explicit registered id routes to that id.
        assert_eq!(
            mgr.resolve_database_id(Some(default.as_str()))
                .await
                .unwrap(),
            default
        );

        // Registering a second database does not change routing of header-less
        // requests, and the second id routes explicitly.
        let second_path = _dir.path().join("second.db");
        std::fs::write(&second_path, b"").unwrap();
        let second = mgr.register(second_path).await.unwrap();
        assert_eq!(
            mgr.resolve_database_id(Some(second.id.as_str()))
                .await
                .unwrap(),
            second.id
        );
        assert_eq!(mgr.resolve_database_id(None).await.unwrap(), default);

        // An unregistered id is an error, not a silent fallback to the default.
        assert!(mgr
            .resolve_database_id(Some("ZZZ-NOT-REGISTERED"))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn resolve_without_default_errors() {
        let (mgr, _dir, _registry_path) = temp_manager().await;
        assert!(mgr.resolve_database_id(None).await.is_err());
    }

    #[tokio::test]
    async fn create_creates_and_opens_the_database_file_before_registering() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let path = dir.path().join("fresh.db");

        let entry = mgr
            .create("Fresh".into(), Some(path.clone()))
            .await
            .unwrap();

        // The database file exists on disk the moment create returns — the
        // registry never advertises a database with no file behind it.
        assert!(path.exists(), "create must create the database file");

        // The fresh database is open and, as the first registration, default.
        let snap = mgr.list().await;
        assert_eq!(snap.databases.len(), 1);
        assert_eq!(snap.databases[0].status, DatabaseStatus::Open);
        assert!(snap.databases[0].is_default);
        assert_eq!(snap.default_database.as_ref(), Some(&entry.id));

        // The handle cached by create is the one routing reuses — no second open.
        let first = mgr.get_or_open(&entry.id).await.unwrap();
        let second = mgr.get_or_open(&entry.id).await.unwrap();
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[tokio::test]
    async fn create_rejects_an_existing_file() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let path = dir.path().join("existing.db");
        std::fs::write(&path, b"data").unwrap();

        let err = mgr
            .create("Clobber".into(), Some(path.clone()))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("already exists"),
            "unexpected error: {err}"
        );

        // Nothing was registered and the existing file is untouched.
        assert!(mgr.list().await.databases.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), b"data");
    }

    #[tokio::test]
    async fn failed_create_rolls_back_and_leaves_the_daemon_serviceable() {
        let (mgr, dir, registry_path) = temp_manager().await;

        // Register + open a healthy default first, as the daemon boot path does.
        let default_path = dir.path().join("default.db");
        let default_id = mgr
            .ensure_default_registered("Default".into(), default_path)
            .await
            .unwrap();
        mgr.get_or_open(&default_id).await.unwrap();

        // Break registry persistence, so create fails at the registration
        // step — after the database file has already been created.
        break_registry_persistence(&registry_path).await;

        let fresh_path = dir.path().join("fresh.db");
        mgr.create("Fresh".into(), Some(fresh_path.clone()))
            .await
            .unwrap_err();

        // Rolled back: no registry entry, no leftover file, and the default
        // still resolves and serves — a failed create must not wedge routing.
        let snap = mgr.list().await;
        assert_eq!(
            snap.databases.len(),
            1,
            "a failed create must not leave a registry entry"
        );
        assert!(
            !fresh_path.exists(),
            "a failed create must remove the file it created"
        );
        assert_eq!(mgr.resolve_database_id(None).await.unwrap(), default_id);
        assert!(mgr.get_or_open(&default_id).await.is_ok());

        // With persistence restored, the same create succeeds cleanly.
        tokio::fs::remove_dir(&registry_path).await.unwrap();
        let entry = mgr
            .create("Fresh".into(), Some(fresh_path.clone()))
            .await
            .unwrap();
        assert!(fresh_path.exists());
        let snap = mgr.list().await;
        assert_eq!(snap.databases.len(), 2);
        assert_eq!(
            snap.databases
                .iter()
                .find(|d| d.entry.id == entry.id)
                .unwrap()
                .status,
            DatabaseStatus::Open
        );
    }

    #[tokio::test]
    async fn register_requires_an_existing_file() {
        let (mgr, dir, _registry_path) = temp_manager().await;

        // An absent path is rejected — a registration pointing at nothing would
        // report Missing forever.
        let absent = dir.path().join("not-here.db");
        let err = mgr.register(absent).await.unwrap_err();
        assert!(
            err.to_string().contains("no database file exists"),
            "unexpected error: {err}"
        );
        assert!(mgr.list().await.databases.is_empty());

        // An existing file registers (name from the file stem) and reports
        // Closed until first opened.
        let present = dir.path().join("present.db");
        std::fs::write(&present, b"").unwrap();
        mgr.register(present).await.unwrap();
        let snap = mgr.list().await;
        assert_eq!(snap.databases.len(), 1);
        assert_eq!(snap.databases[0].status, DatabaseStatus::Closed);
        assert_eq!(snap.databases[0].entry.name, "present");
        assert!(snap.databases[0].is_default);
    }

    /// Registering the exact same path twice must not create a second
    /// registry entry over the same file — the failure mode this guards
    /// against is two independent open databases (two `SqliteStore`/
    /// `NodeService`/event-bus/embedding-processor graphs) racing each other
    /// on one underlying SQLite file. `register` is idempotent instead:
    /// re-registering an already-registered file returns the SAME entry.
    #[tokio::test]
    async fn register_deduplicates_a_literal_repeat_of_the_same_path() {
        let (mgr, dir, _registry_path) = temp_manager().await;

        let present = dir.path().join("present.db");
        std::fs::write(&present, b"").unwrap();

        let first = mgr.register(present.clone()).await.unwrap();
        let second = mgr.register(present).await.unwrap();

        assert_eq!(
            first.id, second.id,
            "registering the same file twice must return the SAME registry entry, not mint a \
             fresh id for a second one"
        );
        assert_eq!(
            mgr.list().await.databases.len(),
            1,
            "the registry must hold exactly one entry for one underlying file"
        );
    }

    /// Same guarantee as the literal-repeat case above, but reached through a
    /// DIFFERENT string path that still resolves to the same underlying file
    /// (relative vs. absolute) — proving the dedup check compares canonical
    /// paths, not raw path strings, so a caller can't route around it with an
    /// equivalent-but-differently-spelled path.
    #[tokio::test]
    async fn register_deduplicates_by_canonical_path_not_literal_string() {
        let (mgr, dir, _registry_path) = temp_manager().await;

        let present = dir.path().join("present.db");
        std::fs::write(&present, b"").unwrap();

        let canonical = tokio::fs::canonicalize(&present).await.unwrap();
        let first = mgr.register(canonical).await.unwrap();

        // A `./`-relative path is a different string but the same file.
        let relative = dir.path().join(".").join("present.db");
        let second = mgr.register(relative).await.unwrap();

        assert_eq!(
            first.id, second.id,
            "two different (but equivalent) path spellings for the same file must dedupe to \
             the same registry entry"
        );
        assert_eq!(mgr.list().await.databases.len(), 1);
    }

    /// Registering two genuinely DIFFERENT files must still create two
    /// separate entries — the dedup check must not over-match and refuse
    /// legitimate multi-database registration.
    #[tokio::test]
    async fn register_does_not_deduplicate_different_files() {
        let (mgr, dir, _registry_path) = temp_manager().await;

        let first_path = dir.path().join("first.db");
        let second_path = dir.path().join("second.db");
        std::fs::write(&first_path, b"").unwrap();
        std::fs::write(&second_path, b"").unwrap();

        let first = mgr.register(first_path).await.unwrap();
        let second = mgr.register(second_path).await.unwrap();

        assert_ne!(
            first.id, second.id,
            "two distinct files must get two distinct registry entries"
        );
        assert_eq!(mgr.list().await.databases.len(), 2);
    }

    #[tokio::test]
    async fn get_or_open_builds_and_caches_the_service_set() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let db_path = dir.path().join("default.db");
        let id = mgr
            .ensure_default_registered("Default".into(), db_path)
            .await
            .unwrap();

        // First open assembles the service set; the database now reports Open.
        let first = mgr.get_or_open(&id).await.unwrap();
        assert!(matches!(
            mgr.list().await.databases[0].status,
            DatabaseStatus::Open
        ));

        // A second open returns the very same cached handle, not a rebuild.
        let second = mgr.get_or_open(&id).await.unwrap();
        assert!(Arc::ptr_eq(&first, &second));

        // An unregistered id is an error, not a silent fallback to the default.
        assert!(mgr
            .get_or_open(&DatabaseId::from("ZZZ-NOT-REGISTERED".to_string()))
            .await
            .is_err());
    }

    /// Real concurrent callers of `get_or_open` for the same not-yet-open id
    /// must converge on exactly one assembled service set, and none of them
    /// may error.
    ///
    /// Before the per-id lock in `get_or_open`, this shape — several tasks
    /// racing to open the same brand-new database — let each one
    /// independently call `build_database_services`, which opens its own
    /// writer `SqliteStore` connection to the same file and runs
    /// `create_schema` on it. Two such connections opening at the same
    /// instant contend for SQLite's single write lock; a prior ordering bug
    /// in `apply_writer_pragmas` (busy_timeout set AFTER journal_mode, so the
    /// mode switch itself had no retry grace) turned that ordinary
    /// contention into an immediate, hard `SQLITE_BUSY` ("database is
    /// locked") failure instead of a wait. This test exercises that exact
    /// caller shape through the real entry point (not a hand-simulated
    /// race) and asserts every concurrent opener succeeds and shares one
    /// handle.
    ///
    /// `flavor = "multi_thread"` is required, not cosmetic: libsql's local
    /// connection runs synchronously (see `sqlite_store/mod.rs`'s
    /// `test_concurrent_writers_retry_instead_of_erroring_on_busy` comment),
    /// so on the default current-thread runtime, `tokio::spawn`ed tasks never
    /// truly interleave — each one runs to completion before the next is
    /// polled, so every caller after the first trivially hits the
    /// already-open fast path regardless of whether the per-id lock does
    /// anything at all. Under that runtime this test passes identically with
    /// the per-id lock removed entirely, silently providing zero regression
    /// coverage for the exact race it is named for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_get_or_open_of_the_same_new_id_converges_on_one_assembly() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let db_path = dir.path().join("default.db");
        let id = mgr
            .ensure_default_registered("Default".into(), db_path)
            .await
            .unwrap();

        let mgr = Arc::new(mgr);
        let mut handles = Vec::new();
        for _ in 0..8 {
            let mgr = mgr.clone();
            let id = id.clone();
            handles.push(tokio::spawn(async move { mgr.get_or_open(&id).await }));
        }

        let mut results = Vec::new();
        for h in handles {
            results.push(
                h.await
                    .expect("task must not panic")
                    .expect("every concurrent opener of the same id must succeed"),
            );
        }

        for r in &results[1..] {
            assert!(
                Arc::ptr_eq(&results[0], r),
                "concurrent get_or_open callers for the same id must converge on one \
                 assembled service set, not each build (and discard) their own"
            );
        }

        assert!(matches!(
            mgr.list().await.databases[0].status,
            DatabaseStatus::Open
        ));
    }

    /// The loser of a concurrent-open race is torn down, not merely dropped.
    ///
    /// `build_database_services` starts the set's background work before it
    /// returns — the ai-chat event watcher, and a turn is free to start on it
    /// immediately. The watcher task holds a clone of the very `NodeService`
    /// that owns the event sender it waits on, so dropping the `Arc` can never
    /// stop it: it would run for the rest of the process, pinning a second
    /// store and node service, unreachable from `close`/`shutdown_all` because
    /// the registry never listed it. Worse, its own recovery scan can start a
    /// turn the winner is also running, so the same stuck turn executes twice.
    ///
    /// Drives the race deterministically through `cache_or_discard` — the
    /// winner is already cached, so the set handed in is by construction the
    /// loser — and asserts on the two things a torn-down set must be true of:
    /// the turn it had in flight is cancelled, and it accepts no new ones.
    #[tokio::test]
    async fn a_lost_open_race_shuts_the_discarded_service_set_down() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let id = mgr
            .ensure_default_registered("Default".into(), dir.path().join("default.db"))
            .await
            .unwrap();

        // The winner: cached under `id` by an ordinary open.
        let winner = mgr.get_or_open(&id).await.unwrap();

        // The loser: a second, independently assembled set for the same
        // database — exactly what a concurrent caller builds outside the lock.
        let (loser, _embed_task) =
            build_database_services(&dir.path().join("default.db"), &mgr.context, id.as_str())
                .await
                .unwrap();
        let loser = Arc::new(loser);
        let leaked_turn = loser
            .local_agent
            .begin_turn("chat-node")
            .await
            .expect("a freshly built service set must accept a turn");

        let kept = mgr.cache_or_discard(&id, loser.clone()).await;

        assert!(
            Arc::ptr_eq(&kept, &winner),
            "the already-cached handle must win, so every request shares one open database"
        );
        assert!(
            leaked_turn.is_cancelled(),
            "the discarded set's in-flight turn must be cancelled — left running it would keep \
             writing to the database through its own handles and leave the chat node in \
             `processing` for the next open's recovery scan to run a second time"
        );
        assert!(
            loser.local_agent.begin_turn("another-node").await.is_none(),
            "the discarded set must refuse further turns; still accepting them means its \
             shutdown token was never cancelled, so its event watcher is still running too"
        );
        assert!(
            mgr.open.read().await.len() == 1,
            "the open set must still hold exactly one handle for the database"
        );
    }

    /// The idle reaper must not evict a database with an ai-chat turn in
    /// flight.
    ///
    /// A turn records no activity while it runs (it works through handles it
    /// cloned at open time, never routing back through the manager) and loses
    /// the active-database protection the moment the app's foreground stream
    /// moves elsewhere — so on the activity clock alone a long turn is
    /// indistinguishable from an abandoned database. Evicting it does not stop
    /// the turn, it only detaches it: the next request reopens the database,
    /// finds the chat node still `processing`, and recovers it into a second
    /// concurrent run of the same turn.
    #[tokio::test]
    async fn an_in_flight_turn_defers_idle_eviction() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        mgr.ensure_default_registered("Default".into(), dir.path().join("default.db"))
            .await
            .unwrap();
        let second = mgr
            .create("Second".into(), Some(dir.path().join("second.db")))
            .await
            .unwrap();

        let services = mgr.get_or_open(&second.id).await.unwrap();
        let turn = services
            .local_agent
            .begin_turn("chat-node")
            .await
            .expect("turn claim");

        // Age past the window so the only thing standing between this database
        // and eviction is the turn.
        tokio::time::sleep(Duration::from_millis(10)).await;
        mgr.evict_idle_databases(Duration::from_millis(1)).await;

        assert!(
            mgr.open.read().await.contains_key(&second.id),
            "a database with a turn in flight must not be evicted, however idle its RPC clock \
             looks"
        );
        assert!(
            !turn.is_cancelled(),
            "deferring eviction must leave the turn running, not cancel it"
        );

        // Once the turn settles, the ordinary idle rule applies again.
        services.local_agent.end_turn("chat-node").await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        mgr.evict_idle_databases(Duration::from_millis(1)).await;

        assert!(
            !mgr.open.read().await.contains_key(&second.id),
            "with no turn in flight the database must be evicted as usual"
        );
    }

    /// Empirically proves `mutate_and_save` is cancellation-safe: drops the
    /// future driving a mutation while it is genuinely suspended mid-persist
    /// (not merely "before it started") and asserts the live registry is
    /// untouched afterward.
    ///
    /// The old `persist_or_rollback` design applied the mutation to the live
    /// registry *before* entering the save `.await` — so a future dropped
    /// there (a gRPC client disconnect, a `tonic` timeout, a `select!`
    /// racing the call, a shutdown signal mid-mutation) left the mutation
    /// applied in memory with neither `restore()` nor `notify_changed()`
    /// ever having run. This test uses the test-only [`SaveGate`] to
    /// deterministically suspend a real `rename` call at exactly that point,
    /// then `abort()`s the task driving it — a genuine future-drop, not a
    /// simulation — and checks the invariant empirically rather than by
    /// reading the code and asserting intent.
    #[tokio::test]
    async fn dropping_the_future_mid_persist_leaves_the_registry_untouched() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let mgr = Arc::new(mgr);
        let id = mgr
            .ensure_default_registered("Original".into(), dir.path().join("db"))
            .await
            .unwrap();

        let gate = SaveGate::default();
        mgr.set_save_gate(gate.clone());

        // Drive the mutation on a separate task so it can be cancelled from
        // the outside while parked mid-persist.
        let driver = {
            let mgr = mgr.clone();
            let id = id.clone();
            tokio::spawn(async move { mgr.rename(&id, "Renamed".into()).await })
        };

        // Wait until `rename` has computed its candidate and is genuinely
        // parked at the gate, mid-persist — not merely "spawned."
        gate.entered.notified().await;

        // Drop the driving future while it is suspended there. `abort`
        // cancels at the task's next (i.e. current) yield point, dropping
        // the future in place — the write-lock guard it was holding
        // releases via `Drop`, exactly matching a real
        // disconnect/timeout/select!/shutdown cancellation.
        driver.abort();
        let outcome = driver.await;
        assert!(
            outcome.unwrap_err().is_cancelled(),
            "the driving task must have been cancelled, not completed"
        );

        // The live registry must be untouched: still "Original", never
        // half-applied to "Renamed". `mutate_and_save` only swaps the
        // candidate in *after* save resolves, with no further await in
        // between, so a drop mid-save can only ever observe "nothing
        // happened."
        mgr.clear_save_gate();
        let snap = mgr.list().await;
        assert_eq!(
            snap.databases[0].entry.name, "Original",
            "a mutation cancelled mid-persist must leave the live registry exactly as it was"
        );

        // The manager still works correctly for a real, uncancelled call
        // afterward — the gate doesn't leave anything wedged.
        mgr.rename(&id, "Renamed".into()).await.unwrap();
        assert_eq!(mgr.list().await.databases[0].entry.name, "Renamed");
    }

    fn rolled_back(path: &Path) -> bool {
        ROLLED_BACK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|p| p == path)
    }

    /// A create whose registration fails shuts its service set down, removes
    /// the file and leaves no open-lock entry.
    #[tokio::test]
    async fn a_failed_create_closes_the_set_removes_the_file_and_the_lock_entry() {
        let (mgr, dir, registry_path) = temp_manager().await;
        let path = dir.path().join("failed.db");
        break_registry_persistence(&registry_path).await;

        mgr.create("Failed".into(), Some(path.clone()))
            .await
            .unwrap_err();

        assert!(
            rolled_back(&path),
            "the service set was shut down and dropped"
        );
        assert!(!path.exists());
        assert!(mgr.opening.lock().unwrap().is_empty());
        assert!(mgr.open.read().await.is_empty());
    }

    /// A create whose future is dropped while the registry entry is being
    /// saved leaves neither the database file nor an open service set behind,
    /// and the same path can be created again.
    #[tokio::test]
    async fn dropping_a_create_mid_registration_removes_the_file_and_closes_the_set() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let mgr = Arc::new(mgr);
        let path = dir.path().join("cancelled.db");

        let gate = SaveGate::default();
        mgr.set_save_gate(gate.clone());
        let driver = {
            let mgr = mgr.clone();
            let path = path.clone();
            tokio::spawn(async move { mgr.create("Cancelled".into(), Some(path)).await })
        };
        gate.entered.notified().await;
        assert!(path.exists(), "precondition: the file was created");
        driver.abort();
        assert!(driver.await.unwrap_err().is_cancelled());
        mgr.clear_save_gate();

        // The rollback runs on a spawned task; give it a moment.
        for _ in 0..200 {
            if rolled_back(&path) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            rolled_back(&path),
            "the cancelled create's service set must be shut down and dropped"
        );
        assert!(
            !path.exists(),
            "the cancelled create's file must be removed"
        );
        let snap = mgr.list().await;
        assert!(snap.databases.is_empty(), "no registry entry");
        assert!(
            mgr.opening.lock().unwrap().is_empty(),
            "a cancelled create leaves no open-lock entry"
        );

        mgr.create("Again".into(), Some(path.clone()))
            .await
            .unwrap();
        assert!(path.exists());
    }

    /// Same proof as
    /// [`dropping_the_future_mid_persist_leaves_the_registry_untouched`], but
    /// for the "push a new entry" shape (`insert_entry`, reached here via
    /// `register`) rather than mutating an existing entry — the issue's scope
    /// note specifically calls out verifying the push-based mutators
    /// translate cleanly to this design too.
    #[tokio::test]
    async fn dropping_the_future_mid_persist_during_insert_leaves_no_partial_entry() {
        let (mgr, dir, _registry_path) = temp_manager().await;
        let mgr = Arc::new(mgr);

        let gate = SaveGate::default();
        mgr.set_save_gate(gate.clone());

        let path = dir.path().join("fresh.db");
        std::fs::write(&path, b"").unwrap();
        let driver = {
            let mgr = mgr.clone();
            let path = path.clone();
            tokio::spawn(async move { mgr.register(path).await })
        };

        gate.entered.notified().await;
        driver.abort();
        let outcome = driver.await;
        assert!(
            outcome.unwrap_err().is_cancelled(),
            "the driving task must have been cancelled, not completed"
        );

        // Cancelling mid-persist during an insert must leave no partial
        // entry — not a half-registered database, and no default silently
        // adopted.
        mgr.clear_save_gate();
        let snap = mgr.list().await;
        assert!(
            snap.databases.is_empty(),
            "a cancelled insert must leave no registry entry behind"
        );
        assert_eq!(snap.default_database, None);

        // A subsequent real call still works and adopts the entry as default
        // (first-ever registration).
        let entry = mgr.register(path).await.unwrap();
        let snap = mgr.list().await;
        assert_eq!(snap.databases.len(), 1);
        assert_eq!(snap.databases[0].entry.id, entry.id);
        assert_eq!(snap.default_database.as_ref(), Some(&entry.id));
    }

    /// Proves the residual gap documented on [`Registry::save`]: a
    /// `spawn_blocking`-dispatched write is not retracted when the task
    /// polling its `.await` is aborted, so it can complete on disk after the
    /// caller has already given up on it — and that this is at worst
    /// self-healing, never a false success.
    ///
    /// `Registry::save`'s own write is ordinarily too fast (a few hundred
    /// bytes to a local temp dir) to reliably abort mid-flight without a
    /// test-only hook — and `Registry` is a plain `Serialize`/`Deserialize`
    /// on-disk mirror with no business carrying test-only synchronization
    /// state (unlike [`DatabaseManager`], which already has exactly that in
    /// [`SaveGate`], gating a different, earlier point: *before*
    /// `candidate.save(..)` is even called, which is what the
    /// `dropping_the_future_mid_persist_*` tests above exercise). So this
    /// test reproduces the exact primitive `tokio::fs::write` uses
    /// internally — `spawn_blocking` wrapping a synchronous `std::fs::write`
    /// — with an artificial delay standing in for slower disk I/O, purely so
    /// the abort below deterministically lands while the write is still
    /// in-flight rather than racing one that's already finished. Everything
    /// downstream of the dispatch (spawn_blocking's non-cancellability, the
    /// caller never swapping a candidate into live state until after this
    /// call resolves `Ok`) is identical to the real code path.
    #[tokio::test]
    async fn aborting_the_awaiting_task_does_not_retract_a_dispatched_blocking_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("databases.toml");

        let old = Registry::default();
        old.save(&path).await.unwrap();

        let new = Registry {
            databases: vec![],
            default_database: Some(DatabaseId::from("stray-write".to_string())),
        };
        let contents = toml::to_string_pretty(&new).unwrap();

        let started = Arc::new(tokio::sync::Notify::new());
        let started_writer = started.clone();
        let write_path = path.clone();
        let driver = tokio::spawn(async move {
            // Mirrors `tokio::fs::write`'s own shape (and thus
            // `Registry::save`'s): the actual write is dispatched to the
            // blocking pool, and this task merely awaits its `JoinHandle`.
            tokio::task::spawn_blocking(move || {
                started_writer.notify_one();
                // Stand-in for slower disk I/O, so the write is still
                // running when the abort below fires.
                std::thread::sleep(Duration::from_millis(50));
                std::fs::write(write_path, contents)
            })
            .await
            .unwrap()
        });

        // Wait until the write has genuinely started running on the blocking
        // pool — not merely "spawned" — before aborting.
        started.notified().await;
        driver.abort();
        let outcome = driver.await;
        assert!(
            outcome.unwrap_err().is_cancelled(),
            "the driving task must have been cancelled, not completed"
        );

        // Immediately after the abort, the blocking write is still asleep
        // (it hasn't reached `std::fs::write` yet). A `load()` right now —
        // standing in for whatever a real caller's `list()` would report
        // right after giving up on a cancelled `mutate_and_save` — must
        // still reflect the pre-call content: never a false success.
        let immediately_after = Registry::load(&path).await.unwrap();
        assert_eq!(
            immediately_after.default_database, old.default_database,
            "a load() taken right after the abort must not observe the stray write"
        );

        // Give the detached blocking write, unaffected by the abort above,
        // time to actually finish.
        tokio::time::sleep(Duration::from_millis(300)).await;

        // Self-healing: the stray write did land on disk, and a subsequent
        // load — standing in for the daemon's next restart — picks it up.
        let after_restart = Registry::load(&path).await.unwrap();
        assert_eq!(
            after_restart.default_database, new.default_database,
            "the stray completed write must be visible to the next load()"
        );
    }

    /// Regression test for the crash-safety gap tracked separately from the
    /// cancellation-lag one above: `Registry::save` must not write `path`
    /// directly, or a hard kill mid-write (crash, OOM, forced shutdown)
    /// could leave a truncated, unparseable `databases.toml` behind. A
    /// successful save must leave exactly the real file in the directory —
    /// no leftover `.tmp-*` file from the temp-file-plus-rename staging step.
    #[tokio::test]
    async fn save_leaves_no_leftover_temp_file_on_success() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("databases.toml");

        let registry = Registry {
            databases: vec![],
            default_database: Some(DatabaseId::from("d1".to_string())),
        };
        registry.save(&path).await.unwrap();

        let mut entries = tokio::fs::read_dir(dir.path()).await.unwrap();
        let mut names = Vec::new();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        assert_eq!(
            names,
            vec!["databases.toml"],
            "a successful save must leave only the real file behind, no staging temp file"
        );

        let reloaded = Registry::load(&path).await.unwrap();
        assert_eq!(reloaded.default_database, registry.default_database);
    }

    /// A failure while writing the temp-file staging copy (before the
    /// rename that makes it visible at `path`) must leave whatever was
    /// previously saved at `path` completely untouched — never truncated,
    /// never partially overwritten. This is the property that closes the
    /// crash-safety gap: the real path is only ever touched by the atomic
    /// rename, never by the write itself.
    #[tokio::test]
    async fn a_failed_staging_write_leaves_the_previously_saved_registry_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("databases.toml");

        let old = Registry {
            databases: vec![],
            default_database: Some(DatabaseId::from("old".to_string())),
        };
        old.save(&path).await.unwrap();
        let old_contents = tokio::fs::read_to_string(&path).await.unwrap();

        // Force the temp-file write to fail by occupying its exact path
        // with a directory — `tokio::fs::write` onto a directory fails
        // immediately, without ever touching `path` itself.
        let tmp_path = path.with_file_name(format!("databases.toml.tmp-{}", std::process::id()));
        tokio::fs::create_dir(&tmp_path).await.unwrap();

        let new = Registry {
            databases: vec![],
            default_database: Some(DatabaseId::from("new".to_string())),
        };
        new.save(&path).await.unwrap_err();

        let contents_after_failure = tokio::fs::read_to_string(&path).await.unwrap();
        assert_eq!(
            contents_after_failure, old_contents,
            "a failed save must leave the previously-saved registry byte-for-byte intact"
        );
        let reloaded = Registry::load(&path).await.unwrap();
        assert_eq!(
            reloaded.default_database, old.default_database,
            "a failed save must never surface partial or new content on reload"
        );
    }
}
