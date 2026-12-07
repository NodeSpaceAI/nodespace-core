//! `nodespace diagnostics` — print a developer-facing summary of the daemon's
//! database state. Mirrors the now-deleted Tauri `get_database_diagnostics`
//! command but lives in the CLI because the intended audience (developers
//! debugging persistence) uses the shell, not the desktop UI.
//!
//! With multiple local databases (ADR-053) the report enumerates the whole
//! registry and runs node/root/schema counts against the *targeted* database —
//! the one selected by `--database`, or the daemon's default when none is given.

use anyhow::Result;
use clap::Args;
use nodespace_daemon::nodespace::{
    Empty, GetAllSchemasRequest, GetDaemonMemoryRequest, GetDaemonVersionRequest,
    ListDatabasesRequest, NodeSortOrder, QueryNodesSimpleRequest,
};
use nodespace_daemon::DatabaseServiceClient;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use tonic::transport::Channel;

use super::database::{refusal, requirement_note, status_str};
use crate::NodeClient;

/// How many recent node IDs to report.
const RECENT_LIMIT: usize = 10;

#[derive(Args, Debug)]
pub struct DiagnosticsArgs {}

/// One registered database as reported by the diagnostics enumeration.
#[derive(Debug)]
pub struct DatabaseSummary {
    pub id: String,
    pub name: String,
    pub path: String,
    pub is_default: bool,
    pub status: String,
    /// The extensions the database requires that this build does not support;
    /// empty unless the daemon refuses it (ADR-083 §2).
    pub unsupported_extensions: Vec<String>,
    /// What a refused database needs, as the human listing appends it; empty
    /// for any other database.
    pub requirement_note: String,
    /// The refusal message of a refused database, `None` for any other.
    pub refusal: Option<String>,
}

#[derive(Debug)]
pub struct DiagnosticsReport {
    /// Every database registered with the daemon.
    pub databases: Vec<DatabaseSummary>,
    /// The running daemon's version, `None` when it could not be read.
    pub daemon_version: Option<String>,
    /// The version of the binary hosting the daemon, `None` when the daemon
    /// did not report one (it predates the field, or its host never set it).
    pub daemon_binary_version: Option<String>,
    /// Id of the database the counts below were computed against.
    pub targeted_database_id: String,
    /// On-disk path of the targeted database.
    pub targeted_database_path: String,
    /// Size on disk of the targeted database, `None` when the file is absent.
    pub database_size_bytes: Option<u64>,
    /// Resident set size of the *daemon* process, not of this CLI process.
    /// `None` when the RPC failed or the daemon could not read its own
    /// footprint. See [`total_node_count`] — a missing reading is "unknown",
    /// never 0.
    ///
    /// [`total_node_count`]: DiagnosticsReport::total_node_count
    pub daemon_rss_bytes: Option<u64>,
    /// `None` when the query that would produce the count failed — the count
    /// is unknown, which is not the same fact as "the database is empty".
    pub total_node_count: Option<usize>,
    /// `None` when the roots query failed. See [`total_node_count`].
    ///
    /// [`total_node_count`]: DiagnosticsReport::total_node_count
    pub root_node_count: Option<usize>,
    /// `None` when the schema query failed. See [`total_node_count`].
    ///
    /// [`total_node_count`]: DiagnosticsReport::total_node_count
    pub schema_count: Option<i32>,
    /// `None` when the node query these are derived from failed; `Some(vec![])`
    /// when it succeeded and the database genuinely has no nodes.
    pub recent_node_ids: Option<Vec<String>>,
    /// RPC/IO failures. A non-empty list means part of the report is unknown,
    /// and `run` exits non-zero rather than presenting a partial report as a
    /// success.
    pub errors: Vec<String>,
    /// Conditions that don't invalidate the report but qualify it. Currently
    /// unused: `total_node_count`/`root_node_count` come from count-only
    /// RPCs (exact regardless of database size) and `recent_node_ids` from a
    /// small server-ordered page, so there is no truncation case left to
    /// warn about. Kept as an extension point and because `run`/`print_*`
    /// already surface it.
    pub warnings: Vec<String>,
}

pub async fn run(
    node_client: &mut NodeClient,
    db_client: &mut DatabaseServiceClient<Channel>,
    target_id: Option<&str>,
    _args: DiagnosticsArgs,
    json_output: bool,
) -> Result<()> {
    // A refused database fails here, before anything is printed, so the
    // top-level `render_refusal` prints the refusal exactly as it does for
    // every other routed command.
    let report = collect(node_client, db_client, target_id).await?;
    if json_output {
        print_json(&report)?;
    } else {
        print_human(&report);
    }

    // A report with failed queries is not a successful diagnostics run: the
    // counts it shows are "unknown", not zero. Exiting non-zero keeps a
    // scripted caller (and a reader skimming the tail of the output) from
    // reading a partial report as a clean bill of health.
    if !report.errors.is_empty() {
        anyhow::bail!(
            "diagnostics incomplete: {} query/IO failure(s) — see the Errors section above",
            report.errors.len()
        );
    }
    Ok(())
}

/// Build a diagnostics report: enumerate the registry via `DatabaseService.List`
/// and count nodes/roots/schemas in the targeted database via `node_client`
/// (which already carries the routing header for that database).
///
/// Split out from `run` so integration tests can drive it against a tempdir
/// daemon. `target_id` is the resolved id of the selected database, or `None`
/// for the daemon's default.
///
/// Fails with the daemon's status when the targeted database is refused for
/// requiring an extension this build does not support (ADR-083 §2): such a
/// database has no report to give. Every other failed query is recorded in
/// the report's `errors`.
pub async fn collect(
    node_client: &mut NodeClient,
    db_client: &mut DatabaseServiceClient<Channel>,
    target_id: Option<&str>,
) -> Result<DiagnosticsReport> {
    let mut errors: Vec<String> = Vec::new();
    // No longer mutated: total_node_count/root_node_count come from
    // count-only RPCs (exact regardless of database size) and
    // recent_node_ids from a small server-ordered page, so there is no
    // truncation case left to warn about. See the `warnings` field doc.
    let mut warnings: Vec<String> = Vec::new();

    // A CLI and daemon from different releases qualify every figure below, so
    // say so in the report. Neither a mismatch nor a daemon too old to report
    // its version fails the report: both are warnings.
    let mut daemon_binary_version = None;
    let (daemon_version, version_warning) = match node_client
        .get_daemon_version(GetDaemonVersionRequest {})
        .await
    {
        Ok(response) => {
            let inner = response.into_inner();
            daemon_binary_version = non_empty(inner.binary_version);
            crate::version_skew::diagnostics_version(
                crate::version_skew::CLI_VERSION,
                Ok(inner.version),
            )
        }
        Err(status) => {
            crate::version_skew::diagnostics_version(crate::version_skew::CLI_VERSION, Err(&status))
        }
    };
    warnings.extend(version_warning);

    // Enumerate the registry.
    let (databases, default_id) = match db_client.list(ListDatabasesRequest {}).await {
        Ok(response) => {
            let inner = response.into_inner();
            let summaries: Vec<DatabaseSummary> = inner
                .databases
                .iter()
                .map(|d| DatabaseSummary {
                    id: d.id.clone(),
                    name: d.name.clone(),
                    path: d.path.clone(),
                    is_default: d.is_default,
                    status: status_str(d.status).to_string(),
                    unsupported_extensions: d.unsupported_extensions.clone(),
                    requirement_note: requirement_note(d),
                    refusal: refusal(d),
                })
                .collect();
            (summaries, inner.default_database_id)
        }
        Err(e) => {
            record_failure("ListDatabases", e, &mut errors)?;
            (Vec::new(), String::new())
        }
    };

    // Identify the targeted database: an explicit selection by id, otherwise the
    // registry's default. Its path drives the size-on-disk figure; the node
    // client is already routed to the same database by its header.
    let targeted = match target_id {
        Some(id) => databases.iter().find(|d| d.id == id),
        None => databases
            .iter()
            .find(|d| d.is_default)
            .or_else(|| databases.iter().find(|d| d.id == default_id)),
    };
    let (targeted_database_id, targeted_database_path) = match targeted {
        Some(d) => (d.id.clone(), d.path.clone()),
        None => {
            match target_id {
                Some(id) => errors.push(format!("targeted database '{id}' is not registered")),
                None => errors.push("no default database is set".to_string()),
            }
            (String::new(), String::new())
        }
    };

    let database_size_bytes = if !targeted_database_path.is_empty() {
        let path = Path::new(&targeted_database_path);
        if path.exists() {
            Some(database_size(path, &mut errors))
        } else {
            None
        }
    } else {
        None
    };

    // Total node count via the count-only RPC: O(1) response size regardless
    // of database size, unlike the old approach of pulling up to 100,000 full
    // records purely to call `.len()` on the result.
    let total_node_count = match node_client
        .count_nodes(QueryNodesSimpleRequest {
            own_scope: false,
            with_root: false,
            include_archived: false,
            id: None,
            mentioned_by: None,
            content_contains: None,
            title_contains: None,
            node_type: None,
            limit: 0,
            offset: 0,
            order_by: NodeSortOrder::Unspecified as i32,
        })
        .await
    {
        Ok(response) => Some(response.into_inner().count as usize),
        Err(e) => {
            record_failure("CountNodes", e, &mut errors)?;
            None
        }
    };

    let root_node_count = match node_client.count_roots(Empty {}).await {
        Ok(response) => Some(response.into_inner().count as usize),
        Err(e) => {
            record_failure("CountRoots", e, &mut errors)?;
            None
        }
    };

    // Fetch only the RECENT_LIMIT most-recently-created nodes, server-sorted
    // (order_by=CREATED_DESC applied — and enforced — before LIMIT), rather
    // than pulling a large batch and sorting it client-side. This is both
    // cheaper and more correct: a client-side sort over a limit-truncated
    // batch can miss genuinely recent nodes if the database has more rows
    // than the batch size, which a server-side ORDER BY + LIMIT cannot.
    let recent_node_ids = match node_client
        .query_nodes_simple(QueryNodesSimpleRequest {
            own_scope: false,
            with_root: false,
            include_archived: false,
            id: None,
            mentioned_by: None,
            content_contains: None,
            title_contains: None,
            node_type: None,
            limit: RECENT_LIMIT as u32,
            offset: 0,
            order_by: NodeSortOrder::CreatedDesc as i32,
        })
        .await
    {
        Ok(response) => Some(
            response
                .into_inner()
                .nodes
                .into_iter()
                .map(|n| n.id)
                .collect::<Vec<String>>(),
        ),
        Err(e) => {
            record_failure("QueryNodesSimple", e, &mut errors)?;
            // Deliberately NOT an empty Vec: stays `None` so the report says
            // "unknown" rather than reporting a failed query as a zero-node
            // database.
            None
        }
    };

    let schema_count = match node_client.get_all_schemas(GetAllSchemasRequest {}).await {
        Ok(response) => Some(response.into_inner().schemas_json.len() as i32),
        Err(e) => {
            record_failure("GetAllSchemas", e, &mut errors)?;
            None
        }
    };

    // Memory is the daemon's, so only the daemon can measure it — this CLI
    // process's own RSS would be a different and useless number. An unset
    // `rss_bytes` means the daemon could not read its own footprint; record
    // that as an error so the figure reads "unknown" rather than passing for
    // a measurement.
    let daemon_rss_bytes = match node_client
        .get_daemon_memory(GetDaemonMemoryRequest {})
        .await
    {
        Ok(response) => {
            let rss = response.into_inner().rss_bytes;
            if rss.is_none() {
                errors.push(
                    "GetDaemonMemory returned no reading: the daemon could not \
                     determine its own process memory"
                        .to_string(),
                );
            }
            rss
        }
        Err(e) => {
            record_failure("GetDaemonMemory", e, &mut errors)?;
            None
        }
    };

    Ok(DiagnosticsReport {
        daemon_version,
        daemon_binary_version,
        databases,
        targeted_database_id,
        targeted_database_path,
        database_size_bytes,
        daemon_rss_bytes,
        total_node_count,
        root_node_count,
        schema_count,
        recent_node_ids,
        errors,
        warnings,
    })
}

/// Record the failed `rpc` in `errors`, unless the daemon refused the database
/// for requiring an unsupported extension. That status is returned as the
/// error itself, so `render_refusal` can find it in the error chain.
fn record_failure(rpc: &str, status: tonic::Status, errors: &mut Vec<String>) -> Result<()> {
    if nodespace_proto::requires_extension::unsupported_extensions(&status).is_some() {
        return Err(status.into());
    }
    errors.push(format!("{rpc} failed: {}", crate::status_text(&status)));
    Ok(())
}

/// On-disk size of the database at `path`.
///
/// libsql/SQLite stores the database as a single file (plus optional `-wal`
/// and `-shm` sidecars), so the common case is a file: size it and its
/// sidecars. A directory is also handled (recursively summed) so the helper
/// stays correct if the path ever points at a containing directory.
///
/// IO errors are accumulated into `errors` so a permissions issue surfaces
/// in the report rather than silently producing a zero byte count — that
/// failure mode is precisely what an operator running `nodespace
/// diagnostics` is usually trying to debug.
fn database_size(path: &Path, errors: &mut Vec<String>) -> u64 {
    // A registered path may be a symlink to the real file; size the target
    // (and its sidecars, which sit beside the target) rather than the link.
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let path = resolved.as_path();
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => directory_size(path, errors),
        Ok(meta) if meta.is_file() => {
            let mut total = meta.len();
            // Include the WAL/SHM sidecars libsql may write alongside the file.
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                for suffix in ["-wal", "-shm"] {
                    let sidecar = path.with_file_name(format!("{name}{suffix}"));
                    if let Ok(sidecar_meta) = fs::symlink_metadata(&sidecar) {
                        if sidecar_meta.is_file() {
                            total += sidecar_meta.len();
                        }
                    }
                }
            }
            total
        }
        Ok(_) => 0, // symlink or other special type at the top level: skip
        Err(e) => {
            errors.push(format!("stat {} failed: {e}", path.display()));
            0
        }
    }
}

/// Recursive directory size. Symlinks are intentionally not followed —
/// `DirEntry::file_type` uses `lstat`, so a symlinked directory inside the
/// database directory cannot trigger an infinite descent. This also means
/// symlinked entries don't contribute to the total; do not "fix" this back to
/// `fs::metadata()` (which follows symlinks) without reintroducing loop protection.
fn directory_size(path: &Path, errors: &mut Vec<String>) -> u64 {
    let mut total = 0u64;
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) => {
            errors.push(format!("read_dir {} failed: {e}", path.display()));
            return 0;
        }
    };

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                errors.push(format!("dir entry under {} failed: {e}", path.display()));
                continue;
            }
        };
        let entry_path: PathBuf = entry.path();
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(e) => {
                errors.push(format!("file_type {} failed: {e}", entry_path.display()));
                continue;
            }
        };

        if file_type.is_file() {
            match entry.metadata() {
                Ok(meta) => total += meta.len(),
                Err(e) => errors.push(format!("metadata {} failed: {e}", entry_path.display())),
            }
        } else if file_type.is_dir() {
            total += directory_size(&entry_path, errors);
        }
        // Symlinks and other special types: intentionally skipped (see above).
    }
    total
}

fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// Rendered in place of any figure whose source query failed. Never print a
/// number there: a reader skimming the report must not be able to mistake a
/// failed query for a genuine zero.
const UNKNOWN: &str = "unknown (query failed — see Errors below)";

fn or_unknown<T: std::fmt::Display>(value: Option<T>) -> String {
    match value {
        Some(v) => v.to_string(),
        None => UNKNOWN.to_string(),
    }
}

/// A reported version, `None` when the daemon sent an empty one.
fn non_empty(version: String) -> Option<String> {
    Some(version).filter(|v| !v.is_empty())
}

/// The two daemon version lines: the hosting binary's own version and the core
/// library version, each "unknown" when not reported.
fn version_lines(binary: Option<&str>, core: Option<&str>) -> String {
    format!(
        "Daemon binary:    {}\nCore version:     {}\n",
        binary.unwrap_or("unknown"),
        core.unwrap_or("unknown")
    )
}

fn print_human(r: &DiagnosticsReport) {
    println!("NodeSpace Diagnostics");
    println!("─────────────────────────────────────");
    if r.databases.is_empty() {
        println!("Registered databases: (none)");
    } else {
        println!("Registered databases:");
        for d in &r.databases {
            let marker = if d.is_default { "*" } else { " " };
            println!(
                "  {marker} {} [{}] {} — {}{}",
                d.name, d.status, d.id, d.path, d.requirement_note
            );
        }
    }
    println!();
    println!("Targeted database: {}", r.targeted_database_id);
    println!("Targeted path:     {}", r.targeted_database_path);
    match r.database_size_bytes {
        Some(bytes) => println!("Database size:     {}", format_size(bytes)),
        None => println!("Database size:     n/a"),
    }
    // Unlike the database file (which can be legitimately absent, hence "n/a"),
    // a live daemon always has an RSS — a missing figure here is only ever a
    // failure, so it gets the louder UNKNOWN treatment.
    println!("CLI version:      {}", crate::version_skew::CLI_VERSION);
    print!(
        "{}",
        version_lines(
            r.daemon_binary_version.as_deref(),
            r.daemon_version.as_deref()
        )
    );
    match r.daemon_rss_bytes {
        Some(bytes) => println!("Daemon memory:     {}", format_size(bytes)),
        None => println!("Daemon memory:     {UNKNOWN}"),
    }
    println!("Total nodes:       {}", or_unknown(r.total_node_count));
    println!("Root nodes:        {}", or_unknown(r.root_node_count));
    println!("Schemas:           {}", or_unknown(r.schema_count));
    match &r.recent_node_ids {
        None => println!("Recent node IDs:   {UNKNOWN}"),
        Some(ids) if ids.is_empty() => println!("Recent node IDs:   (none)"),
        Some(ids) => println!("Recent node IDs:   {}", ids.join(", ")),
    }
    if !r.warnings.is_empty() {
        println!();
        println!("Warnings:");
        for warning in &r.warnings {
            println!("  - {warning}");
        }
    }
    if !r.errors.is_empty() {
        println!();
        println!("Errors:");
        for err in &r.errors {
            println!("  - {err}");
        }
    }
}

fn print_json(r: &DiagnosticsReport) -> Result<()> {
    let value = json!({
        "databases": r.databases.iter().map(|d| json!({
            "id": d.id,
            "name": d.name,
            "path": d.path,
            "is_default": d.is_default,
            "status": d.status,
            "unsupported_extensions": d.unsupported_extensions,
            "refusal": d.refusal,
        })).collect::<Vec<_>>(),
        "cli_version": crate::version_skew::CLI_VERSION,
        "daemon_version": r.daemon_version,
        "daemon_binary_version": r.daemon_binary_version,
        "targeted_database_id": r.targeted_database_id,
        "targeted_database_path": r.targeted_database_path,
        "database_size_bytes": r.database_size_bytes,
        "daemon_rss_bytes": r.daemon_rss_bytes,
        "total_node_count": r.total_node_count,
        "root_node_count": r.root_node_count,
        "schema_count": r.schema_count,
        "recent_node_ids": r.recent_node_ids,
        "errors": r.errors,
        "warnings": r.warnings,
    });
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_lines_show_binary_and_core_on_separate_lines() {
        assert_eq!(
            super::version_lines(Some("0.1.9"), Some("0.3.14")),
            "Daemon binary:    0.1.9\nCore version:     0.3.14\n"
        );
    }

    #[test]
    fn an_unset_binary_version_shows_as_unknown() {
        assert_eq!(super::non_empty(String::new()), None);
        assert_eq!(
            super::version_lines(super::non_empty(String::new()).as_deref(), Some("0.3.14")),
            "Daemon binary:    unknown\nCore version:     0.3.14\n"
        );
    }

    use super::*;

    #[test]
    fn format_size_picks_units() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(2048), "2.00 KB");
        assert_eq!(format_size(5 * 1024 * 1024), "5.00 MB");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024), "3.00 GB");
    }

    #[test]
    fn directory_size_handles_missing_path() {
        let p = Path::new("/nonexistent/path/for/diagnostics/test");
        let mut errors = Vec::new();
        assert_eq!(directory_size(p, &mut errors), 0);
        assert_eq!(
            errors.len(),
            1,
            "missing path should surface a read_dir error"
        );
        assert!(errors[0].contains("read_dir"));
    }

    #[test]
    fn directory_size_sums_nested_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join("a.txt"), vec![0u8; 100]).expect("write a");
        let nested = tmp.path().join("nested");
        fs::create_dir(&nested).expect("create nested");
        fs::write(nested.join("b.bin"), vec![0u8; 250]).expect("write b");

        let mut errors = Vec::new();
        let total = directory_size(tmp.path(), &mut errors);
        assert_eq!(total, 350, "should sum files across nested dirs");
        assert!(
            errors.is_empty(),
            "happy path must not produce errors: {errors:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn database_size_follows_a_symlinked_database_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let real = tmp.path().join("real.db");
        fs::write(&real, vec![0u8; 300]).expect("write db");
        fs::write(tmp.path().join("real.db-wal"), vec![0u8; 20]).expect("write wal");
        let link = tmp.path().join("link.db");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        let mut errors = Vec::new();
        assert_eq!(database_size(&link, &mut errors), 320);
        assert!(errors.is_empty(), "{errors:?}");
    }
}
