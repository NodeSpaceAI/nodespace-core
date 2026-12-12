//! tonic `ImportService` implementation backed by `nodespace-core`.
//!
//! Preserves the two-phase pipeline from `commands/import.rs`:
//!   Phase 1 — file reads (`tokio::fs`), markdown parsing and link resolution
//!             (CPU-bound, on the blocking pool), in bounded chunks
//!   Phase 2 — DB writes in per-chunk transactions (an explicit partial import on
//!             failure), collection assignment, mention creation (async background)
//!
//! Progress events are streamed back to the caller via a tokio channel that
//! bridges the background task to the tonic server-streaming response.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nodespace_core::markdown::{
    content_without_title_line, prepare_nodes_from_markdown, root_content_for_title,
    split_front_matter, transform_links_in_nodes_with_mentions, PreparedNode,
};
use nodespace_core::models::CoreNodeType;
use nodespace_core::services::{
    CollectionService, NodeService as CoreNodeService, MAX_COLLECTION_DEPTH,
};
use nodespace_core::SqliteStore;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

use crate::nodespace::{
    import_service_server::ImportService as GrpcImportService, FileImportResult,
    ImportMarkdownFilesRequest, ImportMarkdownRequest, ImportOptions, ImportProgressEvent,
};

const CHANNEL_BUFFER: usize = 64;

/// Maximum files accepted by one `ImportMarkdownFiles` call.
///
/// Every file of a batch import is parsed and held in memory until phase 2
/// writes it (the cross-file link index spans the whole batch), so the batch
/// size bounds the daemon's peak memory. The cap is deliberately far above real
/// usage — the project's own docs import is a few hundred files and large
/// personal vaults run to low thousands — so it only rejects absurd requests
/// (a mistaken import of a home directory or a dependency tree) with an
/// actionable error rather than a daemon that stalls or runs out of memory.
pub(crate) const MAX_IMPORT_FILES: usize = 5_000;

/// Largest file, in bytes, an import will read. The daemon reads each source
/// whole into memory (and a batch holds many parsed files at once), so a
/// larger file is rejected with a per-file error instead of being read. Real
/// markdown notes are kilobytes; 10 MiB is far above any document and far
/// below a log or database dump named `.md`.
pub(crate) const MAX_IMPORT_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// Most bytes of file content one batch import will read in total. Every file
/// of a batch is held, parsed, until phase 2 writes it, so this bounds the
/// batch's memory independent of the file-count and per-file caps.
pub(crate) const MAX_IMPORT_BATCH_BYTES: u64 = 256 * 1024 * 1024;

/// Extensions (compared case-insensitively) a file must have to be imported.
const MARKDOWN_EXTENSIONS: &[&str] = &["md", "markdown"];

/// Files read and parsed together in phase 1 of a batch import. Raw file
/// contents are held only per chunk and dropped once parsed, and each chunk's
/// CPU-bound parse runs in a single blocking-pool task. The parsed nodes of
/// every file are still kept until phase 2 writes them, so peak memory grows
/// with the whole import — [`MAX_IMPORT_FILES`] is what bounds it.
const PHASE1_CHUNK_SIZE: usize = 32;

/// Node rows written by one phase-2 insert. A chunk is a whole number of files
/// (a file's subtree never spans two chunks) committed in its own transaction,
/// so this bounds both the rows built for one insert and how long one write
/// transaction holds the store. Files are added until the chunk reaches the
/// budget, so a single file larger than it becomes a chunk of its own.
const PHASE2_CHUNK_NODES: usize = 1_000;

/// Stable namespace for deriving deterministic import root ids from a document's
/// identity key (its source directory plus its path relative to it).
/// Re-importing the same file from the same source therefore addresses the same
/// root node, which is what makes re-import idempotent (no duplicate documents,
/// no orphan "ghost" roots). This UUID is arbitrary but MUST stay fixed —
/// changing it re-keys every imported document.
const IMPORT_ROOT_NAMESPACE: uuid::Uuid = uuid::Uuid::from_bytes([
    0x9a, 0x1d, 0x2b, 0x7c, 0x4e, 0x63, 0x5f, 0x81, 0xa2, 0xc3, 0xd4, 0xe5, 0xf6, 0x07, 0x18, 0x29,
]);

/// Derive a document's root node id deterministically from its identity key
/// (see [`import_identity_key`]): the same file of the same source directory
/// always yields the same root id, and the same relative path in another
/// source directory yields another.
fn deterministic_root_id(key: &str) -> String {
    uuid::Uuid::new_v5(&IMPORT_ROOT_NAMESPACE, key.as_bytes()).to_string()
}

/// The source of an import: its base directory, symlinks resolved so that two
/// spellings of one directory agree. A directory that cannot be resolved is
/// used as given.
fn canonical_source(base_dir: &Path) -> String {
    std::fs::canonicalize(base_dir)
        .unwrap_or_else(|_| base_dir.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// The identity key of an imported document: its source directory (see
/// [`canonical_source`]) and its path relative to it. Two trees that happen to
/// hold a same-named file at the same relative position never share a root,
/// whatever collection they import into; the same tree re-imported from the
/// same location addresses the same root.
fn import_identity_key(source: &str, relative_path: &str) -> String {
    format!("{source}\u{0}{relative_path}")
}

/// A document with its front matter split off: the document to import and how
/// many keys the block held.
///
/// An imported root is a `text` node, which declares no field, and no schema
/// admits a key it does not declare (ADR-112 section 11). The keys are not
/// turned into properties and are not dropped: the block is kept as the last
/// child of the document, a code block of the YAML as written, where every
/// surface that shows the document shows it.
///
/// A document that is only front matter has no first line to title it: its title
/// is "Untitled" (the file's name, when the title comes from it), and the block
/// is its one child. The block is a fenced code block, with a fence longer than
/// any run of backticks in it. This importer reads a fence's end as any line that
/// starts with three backticks, so a block with such a line is kept as a quote
/// instead, line for line.
fn split_document(content: String, title_from_filename: bool) -> (String, usize) {
    let Some(front) = split_front_matter(&content) else {
        return (content, 0);
    };
    let keys = front.fields.len();
    if keys == 0 {
        return (front.body, 0);
    }
    // The block as it was written: from the opening line to the closing one.
    let lines: Vec<&str> = content.lines().collect();
    let close = lines
        .iter()
        .skip(1)
        .position(|l| matches!(l.trim_end_matches('\r'), "---" | "..."))
        .map_or(0, |i| i + 1);
    let block = lines[..=close].join("\n");
    let rendered = if lines[..=close]
        .iter()
        .any(|l| l.trim_start().starts_with("```"))
    {
        lines[..=close]
            .iter()
            .map(|l| {
                if l.is_empty() {
                    ">".to_string()
                } else {
                    format!("> {l}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        let longest = block.split(|c| c != '`').map(str::len).max().unwrap_or(0);
        let fence = "`".repeat(longest.max(2) + 1);
        format!("{fence}yaml\n{block}\n{fence}")
    };
    let body = front.body.trim_end();
    if body.trim().is_empty() {
        let title = if title_from_filename {
            ""
        } else {
            "Untitled\n\n"
        };
        return (format!("{title}{rendered}\n"), keys);
    }
    (format!("{body}\n\n{rendered}\n"), keys)
}

#[derive(Clone)]
pub struct ImportServiceImpl {
    node_service: Arc<CoreNodeService>,
}

impl ImportServiceImpl {
    pub fn new(node_service: Arc<CoreNodeService>) -> Self {
        Self { node_service }
    }

    /// Resolve which database this request targets (ADR-053) and return that
    /// database's import service. The routing contract lives in
    /// [`crate::db_routing::routed_database_services`]: a header selects a
    /// registered database, header-less requests hit the default, and with no
    /// routing middleware installed a header-less request falls back to `self`
    /// while a header-carrying one is rejected.
    async fn route<T>(&self, request: &Request<T>) -> Result<ImportServiceImpl, Status> {
        crate::db_routing::route_or_self(self, request, |s| &s.import).await
    }
}

// ---------------------------------------------------------------------------
// tonic service trait
// ---------------------------------------------------------------------------

#[tonic::async_trait]
impl GrpcImportService for ImportServiceImpl {
    type ImportMarkdownStream = ReceiverStream<Result<ImportProgressEvent, Status>>;
    type ImportMarkdownFilesStream = ReceiverStream<Result<ImportProgressEvent, Status>>;

    async fn import_markdown(
        &self,
        request: Request<ImportMarkdownRequest>,
    ) -> Result<Response<Self::ImportMarkdownStream>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let opts = req.options.unwrap_or_default();
        let node_service = Arc::clone(&this.node_service);

        let (tx, rx) = mpsc::channel(CHANNEL_BUFFER);

        tokio::spawn(async move {
            run_single_file_import(node_service, req.file_path, opts, tx).await;
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn import_markdown_files(
        &self,
        request: Request<ImportMarkdownFilesRequest>,
    ) -> Result<Response<Self::ImportMarkdownFilesStream>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        if let Some(status) = oversized_batch_error(req.file_paths.len()) {
            return Err(status);
        }
        let opts = req.options.unwrap_or_default();
        let node_service = Arc::clone(&this.node_service);

        let (tx, rx) = mpsc::channel(CHANNEL_BUFFER);

        tokio::spawn(async move {
            run_batch_import(node_service, req.file_paths, opts, tx).await;
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

// ---------------------------------------------------------------------------
// Single-file import
// ---------------------------------------------------------------------------

async fn run_single_file_import(
    node_service: Arc<CoreNodeService>,
    file_path: String,
    opts: ImportOptions,
    tx: mpsc::Sender<Result<ImportProgressEvent, Status>>,
) {
    let path = PathBuf::from(&file_path);

    let result = import_single_file(&node_service, &path, &opts).await;

    let _ = tx
        .send(Ok(ImportProgressEvent {
            step: 9,
            step_name: "complete".to_string(),
            message: if result.success {
                format!(
                    "Imported {} ({} nodes{})",
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&file_path),
                    result.nodes_created,
                    match result.front_matter_keys {
                        0 => String::new(),
                        n => format!(", {n} front matter keys"),
                    }
                )
            } else {
                format!(
                    "Failed: {}",
                    result.error.as_deref().unwrap_or("unknown error")
                )
            },
            current: 1,
            total: 1,
            results: vec![proto_file_result(result)],
        }))
        .await;
}

async fn import_single_file(
    node_service: &CoreNodeService,
    path: &Path,
    opts: &ImportOptions,
) -> LocalFileImportResult {
    let content = match read_import_file(path).await {
        Ok(c) => c,
        Err(msg) => return LocalFileImportResult::error(path.to_string_lossy().to_string(), &msg),
    };

    let (collection, is_archived) = if opts.auto_collection_routing {
        let base_dir = if opts.base_directory.is_empty() {
            path.parent().unwrap_or(Path::new(".")).to_path_buf()
        } else {
            PathBuf::from(&opts.base_directory)
        };
        let meta = derive_collection_metadata(path, &base_dir);
        (Some(meta.collection), meta.is_archived)
    } else if !opts.collection.is_empty() {
        (Some(opts.collection.trim().to_string()), false)
    } else {
        (None, false)
    };

    let (content, front_matter_keys) = split_document(content, opts.use_filename_as_title);

    let title = if opts.use_filename_as_title {
        path.file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Untitled".to_string())
    } else {
        content
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Untitled".to_string())
    };

    // Deterministic root id from the file's identity key (source directory plus
    // path relative to it; the file's own directory when no base is set), so a
    // re-import addresses the same document root.
    let source_dir = if opts.base_directory.is_empty() {
        path.parent().unwrap_or(Path::new(".")).to_path_buf()
    } else {
        PathBuf::from(&opts.base_directory)
    };
    let import_key = path
        .strip_prefix(&source_dir)
        .unwrap_or(path)
        .to_string_lossy()
        .to_string();
    let root_id = deterministic_root_id(&import_identity_key(
        &canonical_source(&source_dir),
        &import_key,
    ));

    match import_markdown_content(
        node_service,
        &root_id,
        &title,
        &content,
        DocumentOptions {
            title_from_filename: opts.use_filename_as_title,
            is_archived,
            replace: opts.replace,
        },
    )
    .await
    {
        Ok((root_id, nodes_created)) => {
            // A document left untouched stored nothing.
            let front_matter_keys = if nodes_created == 0 {
                0
            } else {
                front_matter_keys
            };
            if let Some(ref coll) = collection {
                let collection_service = CollectionService::new(node_service.store(), node_service);
                if let Err(e) = collection_service
                    .add_to_collection_by_path(&root_id, coll)
                    .await
                {
                    // The nodes are committed but the document is not in the
                    // requested collection, so the file is not fully imported:
                    // report failure (as the batch path does) and no collection.
                    return LocalFileImportResult {
                        file_path: path.to_string_lossy().to_string(),
                        root_id: Some(root_id),
                        nodes_created,
                        front_matter_keys,
                        success: false,
                        error: Some(format!("Imported but failed to add to collection: {}", e)),
                        collection: None,
                        archived: is_archived,
                    };
                }
            }
            LocalFileImportResult {
                file_path: path.to_string_lossy().to_string(),
                root_id: Some(root_id),
                nodes_created,
                front_matter_keys,
                success: true,
                error: None,
                collection,
                archived: is_archived,
            }
        }
        Err(e) => LocalFileImportResult::error(path.to_string_lossy().to_string(), &e),
    }
}

// ---------------------------------------------------------------------------
// Batch import (two-phase pipeline)
// ---------------------------------------------------------------------------

async fn run_batch_import(
    node_service: Arc<CoreNodeService>,
    file_paths: Vec<String>,
    opts: ImportOptions,
    tx: mpsc::Sender<Result<ImportProgressEvent, Status>>,
) {
    let total_files = file_paths.len();

    let base_dir = if !opts.base_directory.is_empty() {
        PathBuf::from(&opts.base_directory)
    } else {
        file_paths
            .first()
            .map(|p| {
                PathBuf::from(p)
                    .parent()
                    .unwrap_or(Path::new("."))
                    .to_path_buf()
            })
            .unwrap_or_else(|| PathBuf::from("."))
    };
    let source = canonical_source(&base_dir);

    // ========================================================================
    // PHASE 1: Read, parse and link-resolve every file (in memory)
    // ========================================================================

    send_progress(
        &tx,
        1,
        "scanning",
        "Scanning folder...",
        0,
        total_files,
        vec![],
    )
    .await;

    let mut prepared_files: Vec<PreparedFileImport> = Vec::new();
    let mut failed_results: Vec<LocalFileImportResult> = Vec::new();
    let mut parsed_count = 0usize;
    let mut batch_bytes = 0u64;

    // Read and parse in bounded chunks: reads go through `tokio::fs` so they
    // never park a runtime worker, and each chunk's raw contents are dropped as
    // soon as they are parsed. Link resolution below still runs once over every
    // prepared file, so cross-file links resolve regardless of chunk boundaries.
    for (chunk_index, chunk) in file_paths.chunks(PHASE1_CHUNK_SIZE).enumerate() {
        let mut chunk_reads: Vec<FileReadResult> = Vec::with_capacity(chunk.len());

        for (offset, file_path) in chunk.iter().enumerate() {
            let path = PathBuf::from(file_path);
            let filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(file_path)
                .to_string();

            send_progress(
                &tx,
                2,
                "reading",
                &format!("Reading: {}", filename),
                chunk_index * PHASE1_CHUNK_SIZE + offset + 1,
                total_files,
                vec![],
            )
            .await;

            let content = match read_import_file(&path).await {
                Ok(content) => content,
                Err(msg) => {
                    failed_results.push(LocalFileImportResult::error(file_path.clone(), &msg));
                    continue;
                }
            };
            if let Err(msg) = charge_batch_bytes(&mut batch_bytes, content.len() as u64) {
                failed_results.push(LocalFileImportResult::error(file_path.clone(), &msg));
                continue;
            }

            let (collection_path, is_archived) = if opts.auto_collection_routing {
                let meta = derive_collection_metadata(&path, &base_dir);
                (Some(meta.collection), meta.is_archived)
            } else if !opts.collection.is_empty() {
                // Trimmed because the resolved-collections map is keyed by
                // the trimmed path; an untrimmed lookup key would miss it.
                (Some(opts.collection.trim().to_string()), false)
            } else {
                (None, false)
            };
            let relative_path = path
                .strip_prefix(&base_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            let identity_key = import_identity_key(&source, &relative_path);
            chunk_reads.push(FileReadResult {
                path,
                content,
                relative_path,
                identity_key,
                collection_path,
                is_archived,
            });
        }

        if chunk_reads.is_empty() {
            continue;
        }

        // Markdown parsing is CPU-bound and scales with file size, so it runs on
        // the blocking pool rather than an async worker shared with other RPCs.
        let chunk_files: Vec<String> = chunk_reads
            .iter()
            .map(|f| f.path.to_string_lossy().to_string())
            .collect();
        let use_filename_as_title = opts.use_filename_as_title;
        let parsed = tokio::task::spawn_blocking(move || {
            chunk_reads
                .into_iter()
                .map(|file_read| prepare_file_import(file_read, use_filename_as_title))
                .collect::<Vec<_>>()
        })
        .await;

        match parsed {
            Ok(outcomes) => {
                for (filename, outcome) in outcomes {
                    parsed_count += 1;
                    send_progress(
                        &tx,
                        3,
                        "parsing",
                        &format!("Parsed: {}", filename),
                        parsed_count,
                        total_files,
                        vec![],
                    )
                    .await;
                    match outcome {
                        Ok(prepared) => prepared_files.push(prepared),
                        Err(failed) => failed_results.push(failed),
                    }
                }
            }
            Err(join_err) => {
                // A parser panic takes the whole chunk with it; report each of
                // its files as failed instead of silently dropping them.
                tracing::error!("Markdown parse task aborted: {join_err}");
                parsed_count += chunk_files.len();
                failed_results.extend(chunk_files.into_iter().map(|f| {
                    LocalFileImportResult::error(
                        f,
                        &format!("Failed to parse markdown: parser aborted ({join_err})"),
                    )
                }));
            }
        }
    }

    send_progress(
        &tx,
        4,
        "resolving",
        "Resolving internal links...",
        0,
        prepared_files.len(),
        vec![],
    )
    .await;

    // Resolve links across the whole import (one global file→root-id index),
    // off the async workers: it rewrites every node's content.
    let prepared_files =
        match tokio::task::spawn_blocking(move || resolve_import_links(prepared_files)).await {
            Ok(resolved) => resolved,
            Err(join_err) => {
                tracing::error!("Import link resolution aborted: {join_err}");
                let _ = tx
                    .send(Err(Status::internal(format!(
                        "import link resolution aborted unexpectedly: {join_err}"
                    ))))
                    .await;
                return;
            }
        };

    // Collect unique collection paths
    let unique_collections: Vec<String> = prepared_files
        .iter()
        .filter_map(|f| f.collection_path.clone())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();

    // Result skeletons for every parsed file; phase 2 fills in each outcome
    // from what actually committed. (failed_results holds phase-1 failures.)
    let mut phase1_results: Vec<LocalFileImportResult> = prepared_files
        .iter()
        .map(|p| LocalFileImportResult {
            file_path: p.file_path.to_string_lossy().to_string(),
            root_id: Some(p.root_id.clone()),
            nodes_created: 0,
            front_matter_keys: p.front_matter_keys,
            success: true,
            error: None,
            collection: p.collection_path.clone(),
            archived: p.is_archived,
        })
        .collect();

    // ========================================================================
    // PHASE 2: DB operations (background task, results streamed back via tx)
    // ========================================================================

    let unique_collections_count = unique_collections.len();
    let replace = opts.replace;
    let store = Arc::clone(node_service.store());
    let node_service_clone = (*node_service).clone();
    let tx_bg = tx.clone();
    let tx_guard = tx.clone();

    let phase2 = tokio::spawn(async move {
        // A failure that concerns the whole import rather than one chunk (the
        // collections could not be resolved, or the mentions not written).
        // Nodes may still have committed, so it marks every otherwise
        // successful file failed rather than reporting a false "complete".
        let mut import_error: Option<String> = None;

        send_progress(
            &tx_bg,
            5,
            "collections",
            &format!("Creating {} collections...", unique_collections_count),
            0,
            unique_collections_count,
            vec![],
        )
        .await;

        let collection_service = CollectionService::new(&store, &node_service_clone);
        // Each path resolves on its own, so one that cannot form a valid
        // hierarchy (a repeated name closing a cycle, a blank segment) fails
        // only the files routed to it and not every file in the import.
        let mut collection_map: HashMap<String, String> = HashMap::new();
        let mut collection_failures: HashMap<String, String> = HashMap::new();
        for path in &unique_collections {
            match collection_service
                .bulk_resolve_collections(std::slice::from_ref(path))
                .await
            {
                Ok(resolved) => collection_map.extend(resolved),
                Err(e) => {
                    tracing::error!("Failed to resolve collection '{}': {:?}", path, e);
                    collection_failures.insert(path.clone(), e.to_string());
                }
            }
        }

        let mut writer = Phase2Writer::new(node_service_clone, Arc::clone(&store), replace);
        writer.collection_map = collection_map;

        // Idempotent re-import: a document's root id is deterministic, so a
        // matching id already in the store means this file was imported before.
        // `--replace` refreshes it in place; without it, the existing document
        // is left untouched (skipped) so a plain re-import never duplicates.
        // Without this answer every document would be misclassified, so a
        // failed check imports nothing.
        let root_ids: Vec<String> = prepared_files.iter().map(|p| p.root_id.clone()).collect();
        match store.get_nodes_by_ids(&root_ids).await {
            Ok(map) => writer.existing_roots = map.into_keys().collect(),
            Err(e) => {
                tracing::error!("Failed to check for existing roots: {:?}", e);
                writer.halted = Some(format!("Not imported: existing-document check failed: {e}"));
            }
        }

        // Insert in chunks of whole files, each committed in its own
        // transaction, so neither the rows held for one insert nor one write
        // transaction grows with the import. A file's subtree never spans two
        // chunks. The same deterministic root id can appear twice in one batch
        // (a duplicated or symlinked file); each document is handled once.
        let total_docs = root_ids
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len();
        let mut seen_roots: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut chunk: Vec<PreparedFileImport> = Vec::new();
        let mut chunk_nodes = 0usize;
        let mut docs_done = 0usize;
        let mut files = prepared_files.into_iter().peekable();
        while let Some(prepared) = files.next() {
            if seen_roots.insert(prepared.root_id.clone()) {
                chunk_nodes += 1 + prepared.children.len();
                chunk.push(prepared);
            }
            if chunk.is_empty() || (chunk_nodes < PHASE2_CHUNK_NODES && files.peek().is_some()) {
                continue;
            }
            docs_done += chunk.len();
            writer.write_chunk(std::mem::take(&mut chunk)).await;
            chunk_nodes = 0;
            send_progress(
                &tx_bg,
                6,
                "importing",
                &format!("Imported {} nodes...", writer.nodes_written),
                docs_done,
                total_docs,
                vec![],
            )
            .await;
        }

        send_progress(
            &tx_bg,
            7,
            "assigning",
            &format!(
                "Assigned {} collection memberships",
                writer.memberships_assigned
            ),
            writer.memberships_assigned,
            writer.memberships_assigned,
            vec![],
        )
        .await;

        // Mentions go in only after every chunk, so a link into a later chunk
        // finds its target. Only documents that committed contribute sources;
        // `bulk_create_mentions` skips a pair whose target does not exist (a
        // link into a document whose chunk failed).
        let mentions = std::mem::take(&mut writer.mentions);
        send_progress(
            &tx_bg,
            8,
            "references",
            &format!("Creating {} references...", mentions.len()),
            0,
            mentions.len(),
            vec![],
        )
        .await;

        if !mentions.is_empty() {
            match store.bulk_create_mentions(&mentions).await {
                Ok(count) => tracing::info!("Bulk created {} mentions", count),
                Err(e) => {
                    tracing::error!("Failed to bulk create mentions: {:?}", e);
                    import_error.get_or_insert_with(|| format!("Reference creation failed: {e}"));
                }
            }
        }

        for r in phase1_results.iter_mut() {
            let outcome = r.root_id.as_ref().and_then(|rid| writer.outcomes.get(rid));
            match outcome {
                Some(DocOutcome::Written { nodes, .. }) => r.nodes_created = *nodes,
                Some(DocOutcome::Skipped) => r.front_matter_keys = 0,
                Some(DocOutcome::Failed { nodes, error }) => {
                    r.front_matter_keys = 0;
                    r.nodes_created = *nodes;
                    r.success = false;
                    r.error = Some(error.clone());
                }
                None => {
                    r.success = false;
                    r.error = Some("Not imported".to_string());
                }
            }
        }
        // Fold any import-wide failure into the per-file results so the caller
        // sees a non-success outcome instead of a false "complete" — the disease
        // behind "nodes land with zero member_of edges while the CLI reports
        // success".
        apply_phase2_error(&mut phase1_results, &import_error);
        let collection_error = apply_collection_failures(&mut phase1_results, &collection_failures);

        let mut summary = format!(
            "Imported {} files ({} nodes)",
            writer.new_docs, writer.nodes_written
        );
        let front_matter_keys: usize = phase1_results.iter().map(|r| r.front_matter_keys).sum();
        if front_matter_keys > 0 {
            summary.push_str(&format!(", {front_matter_keys} front matter keys"));
        }
        if writer.refreshed_docs > 0 {
            summary.push_str(&format!(", {} refreshed", writer.refreshed_docs));
        }
        if writer.skipped_docs > 0 {
            summary.push_str(&format!(", {} already present", writer.skipped_docs));
        }
        let mut all_results: Vec<LocalFileImportResult> = failed_results;
        all_results.append(&mut phase1_results);

        let failed_docs = all_results.iter().filter(|r| !r.success).count();
        let message = match import_error
            .as_ref()
            .or(writer.first_error.as_ref())
            .or(collection_error.as_ref())
        {
            Some(err) => {
                let mut message =
                    format!("Import completed with errors: {err}. {summary}, {failed_docs} failed");
                // A committed document's links into an unimported one are
                // already rewritten, but their mentions were skipped. A plain
                // re-import skips the committed document, so only --replace
                // re-creates those mentions.
                if writer.halted.is_some() {
                    message.push_str(
                        "; re-run with --replace to complete the import and its references",
                    );
                }
                message
            }
            None => summary,
        };

        let proto_results: Vec<FileImportResult> =
            all_results.into_iter().map(proto_file_result).collect();

        send_progress(
            &tx_bg,
            9,
            "complete",
            &message,
            total_files,
            total_files,
            proto_results,
        )
        .await;
    });

    // A panic or cancellation in phase 2 aborts the task before it can send its
    // terminal event, which would otherwise leave the stream to simply end after
    // the last progress message — indistinguishable from success to the CLI.
    // Await the handle and, on abnormal termination, close the stream with an
    // error so the failure is never silent.
    tokio::spawn(async move {
        if let Err(join_err) = phase2.await {
            tracing::error!("Import phase 2 aborted: {join_err}");
            let _ = tx_guard
                .send(Err(Status::internal(format!(
                    "import phase 2 aborted unexpectedly: {join_err}"
                ))))
                .await;
        }
    });
}

/// Fold an import-wide phase-2 failure into every per-file result that still
/// reports success. Nodes may have committed, but the files are not fully
/// imported (unlinked from their collection, or missing their mentions), so
/// their results must report failure rather than a false success. A file that
/// already failed keeps its own, more specific error. No-op when `error` is
/// `None`.
fn apply_phase2_error(results: &mut [LocalFileImportResult], error: &Option<String>) {
    if let Some(err) = error {
        for r in results.iter_mut().filter(|r| r.success) {
            r.success = false;
            r.error = Some(err.clone());
        }
    }
}

/// Fail the files routed to a collection path that could not be resolved,
/// leaving every other file's result alone. Returns the first failure, for the
/// summary message.
fn apply_collection_failures(
    results: &mut [LocalFileImportResult],
    failures: &HashMap<String, String>,
) -> Option<String> {
    let mut first: Option<String> = None;
    for r in results.iter_mut().filter(|r| r.success) {
        let Some(path) = r.collection.as_ref() else {
            continue;
        };
        if let Some(err) = failures.get(path) {
            let message = format!("Collection resolution failed for '{path}': {err}");
            r.success = false;
            r.error = Some(message.clone());
            first.get_or_insert(message);
        }
    }
    first
}

/// One node row for `bulk_create_hierarchy_trusted`:
/// (id, node_type, content, parent_id, order, properties).
type HierarchyRow = (
    String,
    String,
    String,
    Option<String>,
    f64,
    serde_json::Value,
);

/// What phase 2 did with one document, keyed by its root id.
enum DocOutcome {
    /// Its nodes committed: a new document, or one refreshed by `--replace`.
    Written { nodes: usize },
    /// Already present and not replaced; nothing was written.
    Skipped,
    /// Not imported (`nodes == 0`), or its nodes committed but a follow-up
    /// step for it failed.
    Failed { nodes: usize, error: String },
}

/// Phase-2 writes of a batch import, one chunk of whole files at a time.
///
/// Each chunk's nodes commit in their own transaction, so the import is a
/// partial import by design: a chunk that fails rolls back only itself, its
/// files are reported failed, and no later chunk is attempted — every file
/// after it is reported not imported. Files of earlier chunks stay imported.
/// Every step that assumes a document's nodes exist — refreshing a replaced
/// root, pruning its old subtree, collection membership, archival, mention
/// sources — runs only for documents whose chunk committed.
struct Phase2Writer {
    node_service: CoreNodeService,
    store: Arc<SqliteStore>,
    replace: bool,
    existing_roots: std::collections::HashSet<String>,
    collection_map: HashMap<String, String>,
    outcomes: HashMap<String, DocOutcome>,
    /// Mentions sourced in committed documents, created after the last chunk.
    mentions: Vec<(String, String)>,
    /// Once set, the error every remaining file is reported with; no further
    /// chunk is written.
    halted: Option<String>,
    first_error: Option<String>,
    nodes_written: usize,
    new_docs: usize,
    refreshed_docs: usize,
    skipped_docs: usize,
    memberships_assigned: usize,
}

impl Phase2Writer {
    fn new(node_service: CoreNodeService, store: Arc<SqliteStore>, replace: bool) -> Self {
        Self {
            node_service,
            store,
            replace,
            existing_roots: std::collections::HashSet::new(),
            collection_map: HashMap::new(),
            outcomes: HashMap::new(),
            mentions: Vec::new(),
            halted: None,
            first_error: None,
            nodes_written: 0,
            new_docs: 0,
            refreshed_docs: 0,
            skipped_docs: 0,
            memberships_assigned: 0,
        }
    }

    /// Record that `root_id` failed. A document whose nodes already committed
    /// keeps its node count; the first error recorded for a document wins.
    fn fail(&mut self, root_id: &str, error: &str) {
        self.first_error.get_or_insert_with(|| error.to_string());
        let nodes = match self.outcomes.get(root_id) {
            Some(DocOutcome::Written { nodes }) => *nodes,
            Some(DocOutcome::Failed { .. }) => return,
            Some(DocOutcome::Skipped) | None => 0,
        };
        self.outcomes.insert(
            root_id.to_string(),
            DocOutcome::Failed {
                nodes,
                error: error.to_string(),
            },
        );
    }

    async fn write_chunk(&mut self, chunk: Vec<PreparedFileImport>) {
        if let Some(reason) = self.halted.clone() {
            for file in &chunk {
                self.fail(&file.root_id, &reason);
            }
            return;
        }

        let mut rows: Vec<HierarchyRow> = Vec::new();
        // Documents this chunk writes: (root id, node count, refreshed).
        let mut written: Vec<(String, usize, bool)> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        // A replaced document's new root content and old child ids, applied
        // only once its fresh subtree has committed.
        let mut refreshed_roots: Vec<(String, String)> = Vec::new();
        let mut prune: Vec<String> = Vec::new();
        let mut chunk_mentions: Vec<(String, String)> = Vec::new();
        let mut memberships: Vec<(String, String)> = Vec::new();
        let mut archived: Vec<String> = Vec::new();

        for file in chunk {
            let exists = self.existing_roots.contains(&file.root_id);
            if exists && self.replace {
                match self.node_service.get_descendants(&file.root_id).await {
                    Ok(desc) => prune.extend(desc.into_iter().map(|n| n.id)),
                    Err(e) => {
                        tracing::error!(
                            "Failed to read existing subtree for {}: {:?}",
                            file.root_id,
                            e
                        );
                        self.fail(&file.root_id, &format!("Subtree replace failed: {e}"));
                        continue;
                    }
                }
                refreshed_roots.push((file.root_id.clone(), file.root_content));
            } else if !exists {
                rows.push((
                    file.root_id.clone(),
                    CoreNodeType::Text.as_str().to_string(),
                    file.root_content,
                    None,
                    1.0,
                    serde_json::json!({}),
                ));
            }

            // Collection membership is idempotent (existing edges are skipped),
            // so re-asserting it for every document — new, replaced, or
            // skipped — both wires up new docs and repairs any that lost their
            // edge in an earlier partial import.
            if let Some(coll_id) = file
                .collection_path
                .as_ref()
                .and_then(|path| self.collection_map.get(path))
            {
                memberships.push((file.root_id.clone(), coll_id.clone()));
            }
            if file.is_archived {
                archived.push(file.root_id.clone());
            }

            if exists && !self.replace {
                // Already imported and not refreshing: its existing subtree
                // stays, and it stays a valid link target for other docs.
                skipped.push(file.root_id);
                continue;
            }

            written.push((file.root_id.clone(), 1 + file.children.len(), exists));
            for child in file.children {
                let parent = child.parent_id.or_else(|| Some(file.root_id.clone()));
                rows.push((
                    child.id,
                    child.node_type,
                    child.content,
                    parent,
                    child.order,
                    child.properties,
                ));
            }
            chunk_mentions.extend(file.mentions);
        }

        let row_count = rows.len();
        if let Err(e) = self.node_service.bulk_create_hierarchy_trusted(rows).await {
            // The chunk rolled back as a whole: none of its documents changed,
            // so a replaced document still has its previous subtree.
            tracing::error!("Failed to bulk create an import chunk: {:?}", e);
            let error = format!("Node insertion failed: {e}");
            for (root_id, _, _) in &written {
                self.fail(root_id, &error);
            }
            // An already-present document had nothing to insert and is intact,
            // but its membership and archival re-assertion never ran.
            let unverified = format!("Not re-verified: its import chunk failed ({error})");
            for root_id in &skipped {
                self.fail(root_id, &unverified);
            }
            self.halted = Some(format!(
                "Not imported: an earlier import chunk failed ({error})"
            ));
            return;
        }
        tracing::info!("Bulk created {} nodes", row_count);
        self.nodes_written += row_count;
        self.mentions.extend(chunk_mentions);
        for (root_id, nodes, refreshed) in written {
            if refreshed {
                self.refreshed_docs += 1;
            } else {
                self.new_docs += 1;
            }
            self.outcomes.insert(root_id, DocOutcome::Written { nodes });
        }
        self.skipped_docs += skipped.len();
        for root_id in skipped {
            self.outcomes.insert(root_id, DocOutcome::Skipped);
        }

        // Refresh each replaced root in place (its id, and so its inbound
        // links and mentions, survive), then prune its OLD children. Both wait
        // for the fresh subtree to commit, so a failed chunk never truncates
        // or retitles a document.
        for (root_id, content) in &refreshed_roots {
            let update = nodespace_core::NodeUpdate::new().with_content(content.clone());
            if let Err(e) = refresh_root(&self.node_service, root_id, update).await {
                tracing::error!("Failed to refresh root {}: {}", root_id, e);
                self.fail(root_id, &format!("Root refresh failed: {e}"));
            }
        }
        if !prune.is_empty() {
            if let Err(e) = self.node_service.bulk_delete(prune.clone()).await {
                tracing::error!(
                    "Failed to prune {} stale node(s) after replace: {}",
                    prune.len(),
                    e
                );
                let error = format!("Stale subtree prune failed: {e}");
                for (root_id, _) in &refreshed_roots {
                    self.fail(root_id, &error);
                }
            }
        }
        // A replaced root keeps its id but gets a fresh child subtree, so its
        // content effectively changed — re-mark it stale so it re-embeds. New
        // roots already get their markers inside bulk_create_hierarchy_trusted.
        if !refreshed_roots.is_empty() {
            let root_ids: Vec<String> = refreshed_roots.into_iter().map(|(r, _)| r).collect();
            if let Err(e) = self.store.requeue_root_embeddings(&root_ids).await {
                tracing::warn!(
                    "Failed to re-mark {} replaced root(s) stale: {}",
                    root_ids.len(),
                    e
                );
            }
        }

        if !memberships.is_empty() {
            // Route through the notifying variant so each new `member_of` edge
            // emits a RelationshipCreated event that every subscriber sees. The
            // raw `store.bulk_add_to_collections` writes the rows but emits
            // nothing, so no subscriber would learn of these memberships.
            match self
                .node_service
                .bulk_add_to_collections_notify(&memberships)
                .await
            {
                Ok(count) => {
                    tracing::info!("Bulk assigned {} collection memberships", count);
                    self.memberships_assigned += count;
                }
                Err(e) => {
                    tracing::error!("Failed to bulk add to collections: {:?}", e);
                    let error = format!("Collection assignment failed: {e}");
                    for (root_id, _) in &memberships {
                        self.fail(root_id, &error);
                    }
                }
            }
        }

        // Lifecycle is the node's envelope field and nothing else: it is
        // written through the generic update, never as a property (ADR-087 §4).
        for root_id in &archived {
            if let Err(e) = self
                .store
                .update_node(
                    root_id,
                    archive_update(),
                    Some("import".to_string()),
                    nodespace_core::WriteContext::default(),
                )
                .await
            {
                tracing::error!("Failed to archive imported root {}: {}", root_id, e);
                self.fail(root_id, &format!("Archive failed: {e}"));
            }
        }
    }
}

/// Apply `update` to an existing document root through the service, so its
/// title is re-derived and search stays current, and the change is announced.
async fn refresh_root(
    node_service: &CoreNodeService,
    root_id: &str,
    update: nodespace_core::NodeUpdate,
) -> Result<(), String> {
    let root = node_service
        .get_node(root_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("node {root_id} not found"))?;
    node_service
        .update_node(root_id, root.version, update)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// The generic update that archives a node.
fn archive_update() -> nodespace_core::NodeUpdate {
    nodespace_core::NodeUpdate::new()
        .with_lifecycle_status(nodespace_core::governance::ARCHIVED.to_string())
}

/// The rejection for a batch import larger than [`MAX_IMPORT_FILES`], checked
/// before any work starts; `None` when the batch is within the limit.
fn oversized_batch_error(file_count: usize) -> Option<Status> {
    (file_count > MAX_IMPORT_FILES).then(|| {
        Status::invalid_argument(format!(
            "Import batch exceeds maximum of {MAX_IMPORT_FILES} files (got {file_count}); \
             import sub-folders separately or narrow the selection with exclude patterns"
        ))
    })
}

/// Whether `path` names a markdown file by extension (`.md`, `.markdown`).
fn is_markdown_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        MARKDOWN_EXTENSIONS
            .iter()
            .any(|m| e.eq_ignore_ascii_case(m))
    })
}

fn not_markdown_error(path: &Path) -> String {
    format!(
        "Not a markdown file: {} (only .md and .markdown files can be imported)",
        path.display()
    )
}

fn too_large_error(len: u64) -> String {
    format!("File is too large to import ({len} bytes; the limit is {MAX_IMPORT_FILE_BYTES} bytes)")
}

/// Read one import source through `tokio::fs`, so the read runs on the blocking
/// pool instead of parking an async worker. Errors are user-facing messages.
///
/// Only markdown files are read. The extension is checked on the named path,
/// then the path is resolved (symlinks followed) and the resolved path's
/// extension is checked too; the file is then opened once, by its resolved
/// path, and everything else (regular file, size) is decided from the opened
/// handle, so the checks and the read cannot see different files. A fully
/// atomic check of a symlink's target is not portable (an open handle does not
/// carry its path on every platform), so a parent directory swapped between
/// the resolve and the open is the one remaining window. The read itself is
/// capped at [`MAX_IMPORT_FILE_BYTES`] in case the file grows after the check.
async fn read_import_file(path: &Path) -> Result<String, String> {
    use tokio::io::AsyncReadExt;

    if !is_markdown_path(path) {
        return Err(not_markdown_error(path));
    }
    let resolved = match tokio::fs::canonicalize(path).await {
        Ok(resolved) => resolved,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("File does not exist".to_string());
        }
        Err(e) => return Err(format!("Failed to read file: {e}")),
    };
    if !is_markdown_path(&resolved) {
        return Err(not_markdown_error(path));
    }
    let file = match tokio::fs::File::open(&resolved).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("File does not exist".to_string());
        }
        Err(e) => return Err(format!("Failed to read file: {e}")),
    };
    let meta = file
        .metadata()
        .await
        .map_err(|e| format!("Failed to read file: {e}"))?;
    if !meta.is_file() {
        return Err("Path is not a file".to_string());
    }
    if meta.len() > MAX_IMPORT_FILE_BYTES {
        return Err(too_large_error(meta.len()));
    }
    let mut bytes = Vec::new();
    file.take(MAX_IMPORT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| format!("Failed to read file: {e}"))?;
    if bytes.len() as u64 > MAX_IMPORT_FILE_BYTES {
        return Err(too_large_error(bytes.len() as u64));
    }
    String::from_utf8(bytes).map_err(|_| "Failed to read file: not valid UTF-8 text".to_string())
}

/// Adds `len` to the batch's running byte total, or explains why the batch
/// cannot take another file ([`MAX_IMPORT_BATCH_BYTES`]).
fn charge_batch_bytes(total: &mut u64, len: u64) -> Result<(), String> {
    match total.checked_add(len) {
        Some(sum) if sum <= MAX_IMPORT_BATCH_BYTES => {
            *total = sum;
            Ok(())
        }
        _ => Err(format!(
            "Import batch is too large: reading this file would exceed the batch limit of \
             {MAX_IMPORT_BATCH_BYTES} bytes; import fewer files at a time"
        )),
    }
}

/// Parse one read file into its import root and child nodes. Synchronous and
/// CPU-bound — call from the blocking pool. Returns the display filename with
/// the outcome so the caller can report progress.
fn prepare_file_import(
    file_read: FileReadResult,
    use_filename_as_title: bool,
) -> (String, Result<PreparedFileImport, LocalFileImportResult>) {
    let filename = file_read
        .path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&file_read.relative_path)
        .to_string();

    let (content, front_matter_keys) = split_document(file_read.content, use_filename_as_title);

    let title = if use_filename_as_title {
        file_read
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Untitled".to_string())
    } else {
        content
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Untitled".to_string())
    };

    let root_id = deterministic_root_id(&file_read.identity_key);

    let root_content = root_content_for_title(&title, use_filename_as_title);

    let content_for_children = content_without_title_line(&content, &title, use_filename_as_title);

    let outcome = match prepare_nodes_from_markdown(&content_for_children, Some(root_id.clone())) {
        Ok(children) => Ok(PreparedFileImport {
            file_path: file_read.path,
            root_id,
            root_content,
            front_matter_keys,
            is_archived: file_read.is_archived,
            collection_path: file_read.collection_path,
            children,
            mentions: Vec::new(),
        }),
        Err(e) => Err(LocalFileImportResult::error(
            file_read.path.to_string_lossy().to_string(),
            &format!("Failed to parse markdown: {:?}", e),
        )),
    };
    (filename, outcome)
}

/// Rewrite links between imported files to `nodespace://` references and
/// record each file's resulting mentions on it. The file→root-id index spans
/// every prepared file of the import, so links resolve across the whole batch.
/// Synchronous and CPU-bound — call from the blocking pool.
fn resolve_import_links(mut prepared_files: Vec<PreparedFileImport>) -> Vec<PreparedFileImport> {
    let file_to_uuid_map: HashMap<PathBuf, String> = prepared_files
        .iter()
        .map(|f| (f.file_path.clone(), f.root_id.clone()))
        .collect();

    for prepared in &mut prepared_files {
        let result = transform_links_in_nodes_with_mentions(
            &mut prepared.children,
            &file_to_uuid_map,
            Some(&prepared.file_path),
            &prepared.root_id,
        );
        prepared.mentions = result.mentions;
    }
    prepared_files
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

async fn send_progress(
    tx: &mpsc::Sender<Result<ImportProgressEvent, Status>>,
    step: u32,
    step_name: &str,
    message: &str,
    current: usize,
    total: usize,
    results: Vec<FileImportResult>,
) {
    let _ = tx
        .send(Ok(ImportProgressEvent {
            step,
            step_name: step_name.to_string(),
            message: message.to_string(),
            current: current as u32,
            total: total as u32,
            results,
        }))
        .await;
}

fn proto_file_result(r: LocalFileImportResult) -> FileImportResult {
    FileImportResult {
        file_path: r.file_path,
        root_id: r.root_id.unwrap_or_default(),
        nodes_created: r.nodes_created as u32,
        front_matter_keys: r.front_matter_keys as u32,
        success: r.success,
        error: r.error.unwrap_or_default(),
        collection: r.collection.unwrap_or_default(),
        archived: r.archived,
    }
}

// ---------------------------------------------------------------------------
// Smart collection routing (ported from commands/import.rs)
// ---------------------------------------------------------------------------

/// Longest directory prefix a special folder keeps above its fixed name: one
/// below the collection path depth limit (the fixed name takes the last level).
const MAX_ROUTED_PREFIX_DEPTH: usize = MAX_COLLECTION_DEPTH - 1;

struct CollectionMetadata {
    collection: String,
    is_archived: bool,
}

/// The routed collection path is trimmed, as the resolved-collections map is
/// keyed by the trimmed path: a folder named with an edge space would
/// otherwise miss its own entry and lose the membership.
fn derive_collection_metadata(file_path: &Path, base_dir: &Path) -> CollectionMetadata {
    let mut meta = route_collection_metadata(file_path, base_dir);
    meta.collection = meta.collection.trim().to_string();
    meta
}

fn route_collection_metadata(file_path: &Path, base_dir: &Path) -> CollectionMetadata {
    let stripped = file_path.strip_prefix(base_dir);
    let under_base = stripped.is_ok();
    let relative = stripped.unwrap_or(file_path);
    let segments: Vec<&str> = relative
        .parent()
        .unwrap_or(Path::new(""))
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();

    // Special folders route to a fixed collection name wherever they sit in the
    // path. The directories ABOVE the matched folder stay in the collection path
    // (`docs-sync-smoke/archived/x.md` -> `Docs Sync Smoke:Archived`), exactly as
    // every other directory is joined from all its segments below. Dropping them
    // put `Archived`/`ADR`/`Lessons` outside the import's own top collection.
    // Matching is by whole path segment, so it is the same for a top-level
    // folder, a nested one and a Windows path.
    let special_folder = |names: &[&str], collection: &str, is_archived: bool| {
        let idx = segments
            .iter()
            .position(|s| names.iter().any(|n| s.eq_ignore_ascii_case(n)))?;
        let mut path: Vec<String> = segments[..idx].iter().map(|s| to_title_case(s)).collect();
        // A prefix that cannot be a collection path (a directory with no
        // letters, the ':' delimiter in a name such as a drive letter, or a
        // chain deeper than a collection path may be) falls back to the bare
        // name, as these folders always routed before.
        // A file outside the base directory has no meaningful prefix either (its
        // segments are the absolute path).
        if !under_base
            || path.len() > MAX_ROUTED_PREFIX_DEPTH
            || path.iter().any(|p| p.trim().is_empty() || p.contains(':'))
        {
            path.clear();
        }
        path.push(collection.to_string());
        Some(CollectionMetadata {
            collection: path.join(":"),
            is_archived,
        })
    };

    if let Some(meta) = special_folder(&["archived"], "Archived", true) {
        return meta;
    }
    if let Some(meta) = special_folder(&["decisions", "adr"], "ADR", false) {
        return meta;
    }
    if let Some(meta) = special_folder(&["lessons"], "Lessons", false) {
        return meta;
    }

    if segments
        .first()
        .map(|s| s.eq_ignore_ascii_case("troubleshooting"))
        .unwrap_or(false)
    {
        return CollectionMetadata {
            collection: "Troubleshooting".to_string(),
            is_archived: false,
        };
    }

    if segments
        .first()
        .map(|s| s.eq_ignore_ascii_case("architecture"))
        .unwrap_or(false)
    {
        let sub_segments: Vec<&str> = segments.iter().skip(1).copied().collect();

        if sub_segments
            .first()
            .map(|s| s.eq_ignore_ascii_case("components"))
            .unwrap_or(false)
        {
            return CollectionMetadata {
                collection: "Components".to_string(),
                is_archived: false,
            };
        }

        if sub_segments
            .first()
            .map(|s| s.eq_ignore_ascii_case("business-logic"))
            .unwrap_or(false)
        {
            return CollectionMetadata {
                collection: "Business Logic".to_string(),
                is_archived: false,
            };
        }

        if sub_segments
            .first()
            .map(|s| s.eq_ignore_ascii_case("development"))
            .unwrap_or(false)
        {
            let dev_sub: Vec<&str> = sub_segments.iter().skip(1).copied().collect();
            if !dev_sub.is_empty() {
                let nested = dev_sub
                    .iter()
                    .map(|s| to_title_case(s))
                    .collect::<Vec<_>>()
                    .join(":");
                return CollectionMetadata {
                    collection: format!("Development:{}", nested),
                    is_archived: false,
                };
            }
            return CollectionMetadata {
                collection: "Development".to_string(),
                is_archived: false,
            };
        }

        if sub_segments
            .first()
            .map(|s| s.eq_ignore_ascii_case("core"))
            .unwrap_or(false)
        {
            return CollectionMetadata {
                collection: "Architecture:Core".to_string(),
                is_archived: false,
            };
        }

        if !sub_segments.is_empty() {
            let arch_sub = sub_segments
                .iter()
                .map(|s| to_title_case(s))
                .collect::<Vec<_>>()
                .join(":");
            return CollectionMetadata {
                collection: format!("Architecture:{}", arch_sub),
                is_archived: false,
            };
        }

        return CollectionMetadata {
            collection: "Architecture".to_string(),
            is_archived: false,
        };
    }

    if segments
        .first()
        .map(|s| s.eq_ignore_ascii_case("performance"))
        .unwrap_or(false)
    {
        return CollectionMetadata {
            collection: "Performance".to_string(),
            is_archived: false,
        };
    }

    if segments
        .first()
        .map(|s| s.eq_ignore_ascii_case("testing"))
        .unwrap_or(false)
    {
        return CollectionMetadata {
            collection: "Testing".to_string(),
            is_archived: false,
        };
    }

    if segments.is_empty() {
        return CollectionMetadata {
            collection: "Docs".to_string(),
            is_archived: false,
        };
    }

    let collection = segments
        .iter()
        .map(|s| to_title_case(s))
        .collect::<Vec<_>>()
        .join(":");

    CollectionMetadata {
        collection,
        is_archived: false,
    }
}

fn to_title_case(s: &str) -> String {
    s.split(['-', '_'])
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().chain(chars).collect(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// Internal data types (not exposed over wire)
// ---------------------------------------------------------------------------

struct PreparedFileImport {
    file_path: PathBuf,
    root_id: String,
    root_content: String,
    /// How many keys the document's front matter held.
    front_matter_keys: usize,
    is_archived: bool,
    collection_path: Option<String>,
    children: Vec<PreparedNode>,
    /// (source node id, target node id) for each link in this file that
    /// resolved to a document of the import; filled by link resolution.
    mentions: Vec<(String, String)>,
}

struct FileReadResult {
    path: PathBuf,
    content: String,
    relative_path: String,
    /// Key the root id is derived from; see [`import_identity_key`].
    identity_key: String,
    collection_path: Option<String>,
    is_archived: bool,
}

struct LocalFileImportResult {
    file_path: String,
    root_id: Option<String>,
    nodes_created: usize,
    /// Front matter keys stored on the root.
    front_matter_keys: usize,
    success: bool,
    error: Option<String>,
    collection: Option<String>,
    archived: bool,
}

impl LocalFileImportResult {
    fn error(file_path: String, msg: &str) -> Self {
        Self {
            file_path,
            root_id: None,
            nodes_created: 0,
            front_matter_keys: 0,
            success: false,
            error: Some(msg.to_string()),
            collection: None,
            archived: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Markdown content importer (from commands/import.rs)
// ---------------------------------------------------------------------------

/// What an import says about one document beyond its text.
struct DocumentOptions {
    /// The title is the file's name rather than its first line.
    title_from_filename: bool,
    is_archived: bool,
    /// Refresh a document imported before instead of leaving it untouched.
    replace: bool,
}

async fn import_markdown_content(
    node_service: &CoreNodeService,
    root_id: &str,
    title: &str,
    content: &str,
    options: DocumentOptions,
) -> Result<(String, usize), String> {
    let DocumentOptions {
        title_from_filename,
        is_archived,
        replace,
    } = options;
    let root_content = root_content_for_title(title, title_from_filename);

    let content_for_children = content_without_title_line(content, title, title_from_filename);

    // Parsing is CPU-bound and scales with file size; keep it off the async
    // workers shared with other RPCs. The parser is given the root, as on
    // every other import path, so it places top-level nodes under it itself
    // and one document parses the same way whichever path imports it.
    let parse_root = root_id.to_string();
    let prepared_nodes = tokio::task::spawn_blocking(move || {
        prepare_nodes_from_markdown(&content_for_children, Some(parse_root))
    })
    .await
    .map_err(|e| format!("Failed to parse markdown: parser aborted ({e})"))?
    .map_err(|e| format!("Failed to parse markdown: {:?}", e))?;

    // Idempotent re-import: the root id is deterministic, so an existing node
    // means this document was imported before. `--replace` refreshes it;
    // otherwise leave it untouched so a plain re-import never duplicates.
    let exists = node_service
        .get_node(root_id)
        .await
        .map_err(|e| format!("Failed to check existing document: {}", e))?
        .is_some();

    if exists && !replace {
        // A document imported before stays untouched, but its archival is
        // asserted again so a run that was cut short cannot leave an archived
        // document live.
        let already_archived = node_service
            .get_node(root_id)
            .await
            .map_err(|e| format!("Failed to check existing document: {}", e))?
            .is_some_and(|root| !nodespace_core::governance::participates(&root));
        if is_archived && !already_archived {
            node_service
                .store()
                .update_node(
                    root_id,
                    archive_update(),
                    Some("import".to_string()),
                    nodespace_core::WriteContext::default(),
                )
                .await
                .map_err(|e| format!("Failed to archive imported root: {}", e))?;
        }
        return Ok((root_id.to_string(), 0));
    }

    // A new document's root and body go in one transaction, so a rejected
    // body leaves no bodiless root behind. A replaced document's body lands
    // first and its root is refreshed only afterwards, so a failed insert
    // leaves the previous title, archival and content intact.
    let mut rows: Vec<(
        String,
        String,
        String,
        Option<String>,
        f64,
        serde_json::Value,
    )> = Vec::with_capacity(prepared_nodes.len() + 1);
    if !exists {
        rows.push((
            root_id.to_string(),
            CoreNodeType::Text.as_str().to_string(),
            root_content.clone(),
            None,
            1.0,
            serde_json::json!({}),
        ));
    }
    rows.extend(prepared_nodes.iter().map(|n| {
        (
            n.id.clone(),
            n.node_type.clone(),
            n.content.clone(),
            n.parent_id.clone(),
            n.order,
            n.properties.clone(),
        )
    }));

    // Everything that makes the document what the import says it is happens in
    // the insert's own transaction: a new archived root is archived before it
    // is ever visible, and a replaced document's root refresh and prune of the
    // old children commit with the fresh subtree or not at all. Lifecycle is
    // the node's envelope field and nothing else, never a property (ADR-087 §4).
    let mut follow_up = nodespace_core::services::TrustedImportFollowUp::default();
    if exists {
        // Old child ids captured before insert; pruned in the same transaction
        // as the fresh subtree. Refresh in place: keep + update the root
        // (non-destructive) so inbound links/mentions survive.
        let descendants = node_service
            .get_descendants(root_id)
            .await
            .map_err(|e| format!("Failed to read existing subtree: {}", e))?;
        follow_up.prune_ids = descendants.into_iter().map(|n| n.id).collect();
        let mut update = nodespace_core::NodeUpdate::new().with_content(root_content);
        if is_archived {
            update = update.with_lifecycle_status(nodespace_core::governance::ARCHIVED.to_string());
        }
        follow_up.refresh_root = Some((root_id.to_string(), update));
    } else if is_archived {
        follow_up.archive_ids.push(root_id.to_string());
    }

    let nodes_created = node_service
        .bulk_create_hierarchy_trusted_with(rows, follow_up)
        .await
        .map_err(|e| format!("Failed to bulk create nodes: {}", e))?
        .len();

    // On replace, re-mark the (kept) root stale so it re-embeds with the new
    // content.
    if exists && !is_archived {
        if let Err(e) = node_service
            .store()
            .requeue_root_embeddings(&[root_id.to_string()])
            .await
        {
            tracing::warn!("Failed to re-mark replaced root {} stale: {}", root_id, e);
        }
    }

    Ok((root_id.to_string(), nodes_created))
}

#[cfg(test)]
mod tests {
    #[test]
    fn title_line_is_dropped_only_when_it_is_the_title_source() {
        use super::content_without_title_line as strip;
        assert_eq!(strip("Notes\nsome text", "Notes", false), "some text");
        assert_eq!(strip("\n\nNotes\nsome text", "Notes", false), "some text");
        assert_eq!(
            strip("Notes\nsome text", "Notes", true),
            "Notes\nsome text",
            "a filename-derived title keeps the first line as body"
        );
        assert_eq!(strip("Other\nbody", "Notes", false), "Other\nbody");
    }

    use super::*;
    use crate::db_routing::DATABASE_ID_HEADER;
    use crate::services::database_manager::DatabaseManager;
    use crate::services::SharedContext;
    use nodespace_agent::pty::PtySessionManager;
    use nodespace_core::services::EmbeddingScheduler;
    use nodespace_core::SqliteStore;
    use nodespace_nlp_engine::EmbeddingService;
    use tokio::sync::watch;

    /// Build a bare `NodeService` over a fresh on-disk store. The returned
    /// `TempDir` owns the database file and must be kept alive for the test.
    async fn new_service_and_dir() -> (CoreNodeService, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Arc::new(SqliteStore::new(dir.path().join("db")).await.unwrap());
        let node_service = CoreNodeService::new(&mut store).await.unwrap();
        (node_service, dir)
    }

    /// Drive `run_batch_import` to completion, draining its progress stream
    /// until the terminal step-9 event (which the daemon sends only after every
    /// phase-2 DB write has committed).
    async fn run_batch_and_wait(
        node_service: Arc<CoreNodeService>,
        files: Vec<String>,
        opts: ImportOptions,
    ) -> ImportProgressEvent {
        let (tx, mut rx) = mpsc::channel::<Result<ImportProgressEvent, Status>>(CHANNEL_BUFFER);
        // Drain concurrently: a large import emits more progress events than
        // the channel buffers, so the producer must not wait on this reader.
        let drain = tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                match event {
                    Ok(e) if e.step == 9 => return e,
                    Ok(_) => {}
                    Err(status) => panic!("import stream failed: {status}"),
                }
            }
            panic!("import stream ended without a completion event");
        });
        run_batch_import(node_service, files, opts, tx).await;
        drain.await.unwrap()
    }

    /// Root id of the file at `relative` under the source directory `base`.
    fn root_of(base: &Path, relative: &str) -> String {
        deterministic_root_id(&import_identity_key(&canonical_source(base), relative))
    }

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

    fn ok_result(file: &str) -> LocalFileImportResult {
        LocalFileImportResult {
            file_path: file.to_string(),
            root_id: Some(format!("root-{file}")),
            nodes_created: 3,
            front_matter_keys: 0,
            success: true,
            error: None,
            collection: Some("docs".to_string()),
            archived: false,
        }
    }

    /// An import-wide phase-2 failure must mark every successful file result
    /// failed so the CLI cannot report a false "complete" while nodes are left
    /// unlinked from collections (the "searchable but unbrowsable" state). A
    /// file that already failed keeps its own error. No error → untouched.
    #[test]
    fn phase2_error_marks_successful_results_failed() {
        let mut results = vec![ok_result("a.md"), ok_result("b.md")];

        apply_phase2_error(&mut results, &None);
        assert!(results.iter().all(|r| r.success && r.error.is_none()));

        results[1].success = false;
        results[1].error = Some("Node insertion failed: rejected".to_string());
        apply_phase2_error(
            &mut results,
            &Some("Collection resolution failed: boom".to_string()),
        );
        assert!(results.iter().all(|r| !r.success));
        assert_eq!(
            results[0].error.as_deref(),
            Some("Collection resolution failed: boom")
        );
        assert_eq!(
            results[1].error.as_deref(),
            Some("Node insertion failed: rejected"),
            "a file's own failure is not overwritten",
        );
    }

    /// A collection path that cannot resolve fails only the files routed to it.
    #[test]
    fn collection_failures_fail_only_the_files_routed_to_that_path() {
        let mut results = vec![ok_result("a.md"), ok_result("b.md"), ok_result("c.md")];
        results[1].collection = Some("bad:bad".to_string());
        results[2].collection = None;
        let failures = HashMap::from([("bad:bad".to_string(), "cycle".to_string())]);

        let first = apply_collection_failures(&mut results, &failures);

        assert!(results[0].success && results[2].success);
        assert!(!results[1].success);
        assert_eq!(
            results[1].error.as_deref(),
            Some("Collection resolution failed for 'bad:bad': cycle")
        );
        assert_eq!(first, results[1].error);
        assert_eq!(
            apply_collection_failures(&mut results, &HashMap::new()),
            None
        );
    }

    /// A phase-2 writer over a fresh store plus one body-less document whose
    /// root is claimed to exist already but is absent from the store, so any
    /// follow-up update of that root fails.
    async fn writer_with_vanished_root(
        replace: bool,
        is_archived: bool,
    ) -> (Phase2Writer, PreparedFileImport, tempfile::TempDir) {
        let (ns, dir) = new_service_and_dir().await;
        let store = Arc::clone(ns.store());
        let root_id = deterministic_root_id("vanished.md");
        let mut writer = Phase2Writer::new(ns, store, replace);
        writer.existing_roots.insert(root_id.clone());
        let file = PreparedFileImport {
            file_path: PathBuf::from("vanished.md"),
            root_id,
            root_content: "Vanished".to_string(),
            front_matter_keys: 0,
            is_archived,
            collection_path: None,
            children: Vec::new(),
            mentions: Vec::new(),
        };
        (writer, file, dir)
    }

    /// A replaced root whose refresh update fails is reported failed, not
    /// written.
    #[tokio::test]
    async fn batch_root_refresh_failure_fails_the_document() {
        let (mut writer, file, _dir) = writer_with_vanished_root(true, false).await;
        let root_id = file.root_id.clone();

        writer.write_chunk(vec![file]).await;

        match writer.outcomes.get(&root_id) {
            Some(DocOutcome::Failed { error, .. }) => {
                assert!(error.starts_with("Root refresh failed"), "got: {error}")
            }
            other => panic!("expected a failed outcome, got {:?}", other.is_some()),
        }
        assert!(writer.first_error.is_some());
    }

    /// An imported document whose archive update fails is reported failed
    /// instead of silently staying active.
    #[tokio::test]
    async fn batch_archive_failure_fails_the_document() {
        let (mut writer, file, _dir) = writer_with_vanished_root(false, true).await;
        let root_id = file.root_id.clone();

        writer.write_chunk(vec![file]).await;

        match writer.outcomes.get(&root_id) {
            Some(DocOutcome::Failed { error, .. }) => {
                assert!(error.starts_with("Archive failed"), "got: {error}")
            }
            other => panic!("expected a failed outcome, got {:?}", other.is_some()),
        }
        assert!(writer.first_error.is_some());
    }

    /// Paragraphs per test note. With its root and link paragraph a note is
    /// `PARAGRAPHS + 2` nodes, so a few dozen notes fill one phase-2 chunk.
    const PARAGRAPHS: usize = 20;
    /// Notes in a chunked-import test, and the note whose content trips the
    /// reject rule: it lands in the third chunk, and a fourth chunk follows.
    const NOTES: usize = 170;
    const POISONED: usize = 120;
    /// Notes per phase-2 chunk: files are added until the node budget is met.
    const NOTES_PER_CHUNK: usize = PHASE2_CHUNK_NODES.div_ceil(PARAGRAPHS + 2);
    /// The first note of the chunk holding the poisoned note.
    const FAILED_CHUNK_START: usize = POISONED / NOTES_PER_CHUNK * NOTES_PER_CHUNK;
    const _: () = assert!(
        FAILED_CHUNK_START >= 2 * NOTES_PER_CHUNK
            && FAILED_CHUNK_START + NOTES_PER_CHUNK < NOTES
            && 60 < FAILED_CHUNK_START
            && NOTES_PER_CHUNK <= 60,
        "the poisoned note must fall in a later chunk, with a chunk after it, \
         and note 0's link target (note 60) in an earlier, different chunk",
    );

    fn note_name(i: usize) -> String {
        format!("note-{i:03}.md")
    }

    /// Write the test vault: note `i` has a heading and `PARAGRAPHS`
    /// paragraphs starting with `tag`, and links to note `(i + 60) % NOTES`, so
    /// links cross chunks. Returns every note's path.
    fn write_notes(src: &Path, tag: &str, poisoned: Option<usize>) -> Vec<String> {
        std::fs::create_dir_all(src).unwrap();
        (0..NOTES)
            .map(|i| {
                let mut body = format!("# {tag} Note {i}\n\n");
                for p in 0..PARAGRAPHS {
                    let marker = if poisoned == Some(i) && p == 0 {
                        " POISON"
                    } else {
                        ""
                    };
                    body.push_str(&format!("{tag} paragraph {p}{marker}.\n\n"));
                }
                let target = note_name((i + 60) % NOTES);
                body.push_str(&format!("See [the linked note](./{target}).\n"));
                let path = src.join(note_name(i));
                std::fs::write(&path, body).unwrap();
                path.to_str().unwrap().to_string()
            })
            .collect()
    }

    /// Reject creating any text node whose content contains `POISON`, so the
    /// insert of whichever chunk holds the poisoned note fails and rolls back.
    fn activate_poison_rule(ns: &Arc<CoreNodeService>) -> nodespace_core::PlaybookEngine {
        let engine = nodespace_core::PlaybookEngine::new(Arc::clone(ns));
        ns.set_playbook_lifecycle(engine.lifecycle().clone());
        let play = nodespace_core::Node::new(
            "play".to_string(),
            "import-poison-play".to_string(),
            serde_json::json!({ "play": { "rules": [{
                "name": "reject-poison",
                "class": "invariant",
                "description": "Test rule",
                "trigger": { "type": "graph_event", "on": "node_created", "select": { "target_type": "text" } },
                "conditions": [{ "expr": "node.content.contains('POISON')", "description": "Test condition" }],
                "actions": [{ "description": "Test action", "action_type": "reject", "params": { "message": "poisoned" } }]
            }] } }),
        );
        engine
            .lifecycle()
            .write()
            .unwrap()
            .activate_play(&play)
            .expect("play must parse and activate");
        engine
    }

    fn result_for(done: &ImportProgressEvent, i: usize) -> &FileImportResult {
        done.results
            .iter()
            .find(|r| r.file_path.ends_with(&note_name(i)))
            .unwrap_or_else(|| panic!("no result for note {i}"))
    }

    /// A single-file import stores a list-led document in reading order. A
    /// numbered item takes no children, so the lines indented below it follow
    /// it as siblings under the same parent, here the document root: the
    /// file's body opens with the list, with no heading or paragraph above it.
    #[tokio::test]
    async fn single_file_import_keeps_content_under_a_numbered_item_in_reading_order() {
        let (ns, _dir) = new_service_and_dir().await;
        let root_id = deterministic_root_id("setup.md");
        let content =
            "# Setup\n- Install\n  1. Download deps\n     - bun\n     - cargo\n  2. Build\n     continuation line\n- Run\n  - quickly";

        import_markdown_content(
            &ns,
            &root_id,
            "# Setup",
            content,
            DocumentOptions {
                title_from_filename: false,
                is_archived: false,
                replace: false,
            },
        )
        .await
        .expect("the document imports");

        let mut outline: Vec<(usize, String)> = Vec::new();
        let mut stack = vec![(root_id, 0usize)];
        while let Some((id, depth)) = stack.pop() {
            let node = ns.get_node(&id).await.unwrap().unwrap();
            let children = ns.get_children(&id).await.unwrap();
            outline.push((depth, node.content));
            stack.extend(children.into_iter().rev().map(|c| (c.id, depth + 1)));
        }
        let read: Vec<(usize, &str)> = outline.iter().map(|(d, c)| (*d, c.as_str())).collect();
        assert_eq!(
            read,
            vec![
                (0, "Setup"),
                (1, "Install"),
                (1, "1. Download deps"),
                (1, "bun"),
                (1, "cargo"),
                (1, "2. Build"),
                (1, "continuation line"),
                (1, "Run"),
                (2, "quickly"),
            ]
        );
    }

    /// Ids of the nodes deleted by events already queued on `rx`.
    fn deleted_ids(
        rx: &mut tokio::sync::broadcast::Receiver<nodespace_core::db::events::EventEnvelope>,
    ) -> Vec<String> {
        let mut ids = Vec::new();
        while let Ok(envelope) = rx.try_recv() {
            if let nodespace_core::db::events::DomainEvent::NodeDeleted { id, .. } = envelope.event
            {
                ids.push(id);
            }
        }
        ids.sort();
        ids
    }

    async fn root_title_hits(ns: &CoreNodeService, term: &str, root_id: &str) -> bool {
        let query = nodespace_core::NodeQuery {
            title_contains: Some(term.to_string()),
            ..Default::default()
        };
        ns.store()
            .query_nodes(query)
            .await
            .unwrap()
            .iter()
            .any(|n| n.id == root_id)
    }

    /// `--replace` on one file whose heading changed retitles the document
    /// for title search and announces every pruned child as deleted.
    #[tokio::test]
    async fn single_file_replace_retitles_root_and_emits_delete_events() {
        let (ns, dir) = new_service_and_dir().await;
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let path = src.join("guide.md");
        std::fs::write(&path, "# Oldtitle\n\nAlpha.\n\nBeta.\n").unwrap();
        let opts = ImportOptions {
            base_directory: src.to_str().unwrap().to_string(),
            ..Default::default()
        };
        let r1 = import_single_file(&ns, &path, &opts).await;
        assert!(r1.success, "{:?}", r1.error);
        let root_id = r1.root_id.unwrap();
        assert!(root_title_hits(&ns, "Oldtitle", &root_id).await);
        let mut old_children: Vec<String> = ns
            .get_descendants(&root_id)
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        old_children.sort();
        assert!(!old_children.is_empty());

        std::fs::write(&path, "# Newtitle\n\nGamma.\n").unwrap();
        let mut rx = ns.subscribe_to_events();
        let r2 = import_single_file(
            &ns,
            &path,
            &ImportOptions {
                replace: true,
                ..opts
            },
        )
        .await;
        assert!(r2.success, "{:?}", r2.error);

        assert_eq!(
            ns.get_node(&root_id).await.unwrap().unwrap().content,
            "Newtitle"
        );
        assert!(
            root_title_hits(&ns, "Newtitle", &root_id).await,
            "title search finds the new title"
        );
        assert!(
            !root_title_hits(&ns, "Oldtitle", &root_id).await,
            "the old title no longer matches"
        );
        assert_eq!(
            deleted_ids(&mut rx),
            old_children,
            "each pruned child is announced"
        );
    }

    /// The batch path retitles a replaced root and announces its pruned
    /// children the same way.
    #[tokio::test]
    async fn batch_replace_retitles_root_and_emits_delete_events() {
        let (ns, dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("guide.md"), "# Oldtitle\n\nAlpha.\n\nBeta.\n").unwrap();
        let files = vec![src.join("guide.md").to_str().unwrap().to_string()];
        let opts = ImportOptions {
            base_directory: src.to_str().unwrap().to_string(),
            ..Default::default()
        };
        run_batch_and_wait(Arc::clone(&ns), files.clone(), opts.clone()).await;
        let root_id = root_of(&src, "guide.md");
        assert!(root_title_hits(&ns, "Oldtitle", &root_id).await);
        let mut old_children: Vec<String> = ns
            .get_descendants(&root_id)
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        old_children.sort();
        assert!(!old_children.is_empty());

        std::fs::write(src.join("guide.md"), "# Newtitle\n\nGamma.\n").unwrap();
        let mut rx = ns.subscribe_to_events();
        run_batch_and_wait(
            Arc::clone(&ns),
            files,
            ImportOptions {
                replace: true,
                ..opts
            },
        )
        .await;

        assert!(
            root_title_hits(&ns, "Newtitle", &root_id).await,
            "title search finds the new title"
        );
        assert!(
            !root_title_hits(&ns, "Oldtitle", &root_id).await,
            "the old title no longer matches"
        );
        assert_eq!(
            deleted_ids(&mut rx),
            old_children,
            "each pruned child is announced"
        );
    }

    /// A single-file import whose body insert is rejected writes nothing: no
    /// bodiless root is left behind, so importing the fixed file again
    /// creates the document instead of reporting an empty success.
    #[tokio::test]
    async fn single_file_import_with_rejected_body_leaves_no_root() {
        let (ns, _dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let _engine = activate_poison_rule(&ns);
        let root_id = deterministic_root_id("plan.md");

        let result = import_markdown_content(
            &ns,
            &root_id,
            "# Plan",
            "# Plan\n\nfine\n\nPOISON line\n",
            DocumentOptions {
                title_from_filename: false,
                is_archived: false,
                replace: false,
            },
        )
        .await;
        assert!(result.is_err(), "the rejected body fails the import");
        assert!(
            ns.get_node(&root_id).await.unwrap().is_none(),
            "a failed import must not leave its root behind"
        );

        let (_, created) = import_markdown_content(
            &ns,
            &root_id,
            "# Plan",
            "# Plan\n\nfine\n",
            DocumentOptions {
                title_from_filename: false,
                is_archived: false,
                replace: false,
            },
        )
        .await
        .expect("the corrected file imports");
        assert_eq!(created, 2, "root plus its body");
        assert_eq!(ns.get_children(&root_id).await.unwrap().len(), 1);
    }

    /// A single-file import whose requested collection cannot be assigned is a
    /// failed import: `success` is false, the error says why, and the result
    /// does not claim the collection.
    #[tokio::test]
    async fn single_file_import_with_unassignable_collection_fails() {
        let (ns, dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let file = dir.path().join("notes.md");
        std::fs::write(&file, "# Notes\n\nBody.\n").unwrap();
        let opts = ImportOptions {
            collection: "docs::rust".to_string(),
            ..Default::default()
        };

        let result = import_single_file(&ns, &file, &opts).await;
        assert!(!result.success, "collection assignment failed");
        assert!(result
            .error
            .as_deref()
            .is_some_and(|e| e.contains("collection")));
        assert!(result.collection.is_none(), "no collection is claimed");
        assert!(
            result.root_id.is_some(),
            "the committed root is still reported"
        );

        let ok = ImportOptions {
            collection: "docs".to_string(),
            replace: true,
            ..Default::default()
        };
        let result = import_single_file(&ns, &file, &ok).await;
        assert!(result.success, "{:?}", result.error);
        assert_eq!(result.collection.as_deref(), Some("docs"));
    }

    /// A `--replace` whose body insert is rejected leaves the existing
    /// document exactly as it was: same root content, same children.
    #[tokio::test]
    async fn single_file_replace_with_rejected_body_keeps_the_previous_document() {
        let (ns, _dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let root_id = deterministic_root_id("plan.md");
        import_markdown_content(
            &ns,
            &root_id,
            "# Old Plan",
            "# Old Plan\n\nold body\n",
            DocumentOptions {
                title_from_filename: false,
                is_archived: false,
                replace: false,
            },
        )
        .await
        .expect("first import");
        let _engine = activate_poison_rule(&ns);

        let result = import_markdown_content(
            &ns,
            &root_id,
            "# New Plan",
            "# New Plan\n\nPOISON body\n",
            DocumentOptions {
                title_from_filename: false,
                is_archived: true,
                replace: true,
            },
        )
        .await;
        assert!(result.is_err());

        let root = ns.get_node(&root_id).await.unwrap().unwrap();
        assert_eq!(root.content, "Old Plan", "root must not be retitled");
        let children = ns.get_children(&root_id).await.unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].content, "old body");
    }

    /// Re-importing a document that is already present, without `--replace`,
    /// still asserts its archival, so a run cut short before the archive
    /// cannot leave an archived document permanently live.
    #[tokio::test]
    async fn single_file_reimport_reasserts_archival() {
        let (ns, _dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let root_id = deterministic_root_id("old.md");
        import_markdown_content(
            &ns,
            &root_id,
            "# Old",
            "# Old\n\nbody\n",
            DocumentOptions {
                title_from_filename: false,
                is_archived: false,
                replace: false,
            },
        )
        .await
        .expect("first import");
        assert_eq!(
            ns.get_node(&root_id)
                .await
                .unwrap()
                .unwrap()
                .lifecycle_status,
            "active"
        );

        let (_, created) = import_markdown_content(
            &ns,
            &root_id,
            "# Old",
            "# Old\n\nbody\n",
            DocumentOptions {
                title_from_filename: false,
                is_archived: true,
                replace: false,
            },
        )
        .await
        .expect("re-import");
        assert_eq!(created, 0, "nothing is rewritten");
        assert_eq!(
            ns.get_node(&root_id)
                .await
                .unwrap()
                .unwrap()
                .lifecycle_status,
            "archived"
        );
    }

    /// Re-importing an archived document without `--replace` writes nothing:
    /// the root keeps its version.
    #[tokio::test]
    async fn single_file_reimport_of_an_archived_document_writes_nothing() {
        let (ns, _dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let root_id = deterministic_root_id("old.md");
        let content = "# Old\n\nbody\n";
        import_markdown_content(
            &ns,
            &root_id,
            "# Old",
            content,
            DocumentOptions {
                title_from_filename: false,
                is_archived: true,
                replace: false,
            },
        )
        .await
        .expect("first import");
        let before = ns.get_node(&root_id).await.unwrap().unwrap().version;

        import_markdown_content(
            &ns,
            &root_id,
            "# Old",
            content,
            DocumentOptions {
                title_from_filename: false,
                is_archived: true,
                replace: false,
            },
        )
        .await
        .expect("re-import");
        assert_eq!(
            ns.get_node(&root_id).await.unwrap().unwrap().version,
            before
        );
    }

    /// A replace of an archived document commits the new children, the
    /// refreshed root and the prune of the old children together.
    #[tokio::test]
    async fn single_file_replace_refreshes_and_prunes_together() {
        let (ns, _dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let root_id = deterministic_root_id("plan.md");
        import_markdown_content(
            &ns,
            &root_id,
            "# Old",
            "# Old\n\nold body\n",
            DocumentOptions {
                title_from_filename: false,
                is_archived: true,
                replace: false,
            },
        )
        .await
        .expect("first import");
        assert_eq!(
            ns.get_node(&root_id)
                .await
                .unwrap()
                .unwrap()
                .lifecycle_status,
            "archived",
            "a new archived document commits archived"
        );

        import_markdown_content(
            &ns,
            &root_id,
            "# New",
            "# New\n\nnew body\n",
            DocumentOptions {
                title_from_filename: false,
                is_archived: true,
                replace: true,
            },
        )
        .await
        .expect("replace");
        let root = ns.get_node(&root_id).await.unwrap().unwrap();
        assert_eq!(root.content, "New");
        assert_eq!(root.lifecycle_status, "archived");
        let children = ns.get_children(&root_id).await.unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].content, "new body");
    }

    /// A failed insert in a later chunk makes the import an explicit partial
    /// import: notes of earlier committed chunks are imported (and reported
    /// so), while the failed chunk and every chunk after it write nothing and
    /// report failure. Links between committed notes in different chunks
    /// still become mentions.
    #[tokio::test]
    async fn batch_import_failure_in_a_later_chunk_is_an_explicit_partial_import() {
        let (ns, dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let src = dir.path().join("vault");
        let files = write_notes(&src, "Fresh", Some(POISONED));
        let _engine = activate_poison_rule(&ns);

        let opts = ImportOptions {
            base_directory: src.to_str().unwrap().to_string(),
            auto_collection_routing: true,
            ..Default::default()
        };
        let done = run_batch_and_wait(Arc::clone(&ns), files, opts).await;

        assert!(
            done.message
                .starts_with("Import completed with errors: Node insertion failed"),
            "terminal message names the failure: {}",
            done.message
        );
        assert!(
            done.message
                .contains(&format!("Imported {FAILED_CHUNK_START} files"))
                && done
                    .message
                    .contains(&format!("{} failed", NOTES - FAILED_CHUNK_START))
                && done
                    .message
                    .ends_with("re-run with --replace to complete the import and its references"),
            "terminal message states what committed and how to recover: {}",
            done.message
        );

        for i in 0..NOTES {
            let result = result_for(&done, i);
            let root = root_of(&src, &note_name(i));
            let stored = ns.get_node(&root).await.unwrap();
            if i < FAILED_CHUNK_START {
                assert!(result.success, "note {i} committed: {result:?}");
                assert_eq!(result.nodes_created as usize, PARAGRAPHS + 2);
                assert!(stored.is_some(), "note {i} imported");
                assert!(
                    !ns.store()
                        .get_node_memberships(&root)
                        .await
                        .unwrap()
                        .is_empty(),
                    "note {i} is in its collection",
                );
                continue;
            }
            assert!(!result.success, "note {i} did not commit: {result:?}");
            assert_eq!(result.nodes_created, 0);
            assert!(stored.is_none(), "note {i} left nothing behind");
            let expected = if i < FAILED_CHUNK_START + NOTES_PER_CHUNK {
                "Node insertion failed"
            } else {
                "Not imported: an earlier import chunk failed"
            };
            assert!(
                result.error.starts_with(expected),
                "note {i} error: {}",
                result.error
            );
        }

        // Note 0 links to note 60, in the next chunk: both committed, so the
        // cross-chunk link is a mention.
        let target = root_of(&src, &note_name(60));
        assert_eq!(ns.get_mentioned_by(&target).await.unwrap().len(), 1);
    }

    /// `--replace` never loses a document's previous content to a failed
    /// chunk: documents in committed chunks are refreshed, while those in the
    /// failed chunk and after it keep their old subtree untouched.
    #[tokio::test]
    async fn replace_keeps_previous_subtree_when_its_chunk_fails() {
        let (ns, dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let src = dir.path().join("vault");
        let files = write_notes(&src, "Original", None);
        let opts = ImportOptions {
            base_directory: src.to_str().unwrap().to_string(),
            ..Default::default()
        };
        let first = run_batch_and_wait(Arc::clone(&ns), files.clone(), opts.clone()).await;
        assert!(first.results.iter().all(|r| r.success), "{}", first.message);

        write_notes(&src, "Revised", Some(POISONED));
        let _engine = activate_poison_rule(&ns);
        let opts_replace = ImportOptions {
            replace: true,
            ..opts
        };
        let done = run_batch_and_wait(Arc::clone(&ns), files, opts_replace).await;
        assert!(
            done.message
                .contains(&format!("{FAILED_CHUNK_START} refreshed")),
            "{}",
            done.message
        );

        for i in 0..NOTES {
            let root = root_of(&src, &note_name(i));
            let children = ns.get_descendants(&root).await.unwrap();
            assert_eq!(
                children.len(),
                PARAGRAPHS + 1,
                "note {i} has exactly one subtree"
            );
            let tag = if i < FAILED_CHUNK_START {
                "Revised"
            } else {
                "Original"
            };
            assert!(
                children
                    .iter()
                    .filter(|n| n.content.contains("paragraph"))
                    .all(|n| n.content.starts_with(tag)),
                "note {i} holds its {tag} content",
            );
            let stored_root = ns.get_node(&root).await.unwrap().expect("root kept");
            assert_eq!(
                stored_root.content,
                format!("{tag} Note {i}"),
                "note {i}'s root is refreshed only with its committed subtree",
            );
            assert_eq!(
                result_for(&done, i).success,
                i < FAILED_CHUNK_START,
                "note {i}"
            );
        }
    }

    /// A request naming an unregistered database is rejected at the routing
    /// boundary (ADR-053), never silently served from the default.
    #[tokio::test]
    async fn import_rejects_unregistered_database_header() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(
            DatabaseManager::load(dir.path().join("databases.toml"), test_context())
                .await
                .unwrap(),
        );
        let default_id = manager
            .ensure_default_registered("Default".into(), dir.path().join("db.db"))
            .await
            .unwrap();
        let svc = manager
            .get_or_open(&default_id)
            .await
            .unwrap()
            .import
            .clone();

        let mut req = Request::new(ImportMarkdownRequest {
            file_path: "/nonexistent.md".into(),
            options: None,
        });
        req.extensions_mut().insert(manager.clone());
        req.metadata_mut()
            .insert(DATABASE_ID_HEADER, "ZZZ-UNREGISTERED".parse().unwrap());
        assert_eq!(
            svc.import_markdown(req).await.unwrap_err().code(),
            tonic::Code::NotFound
        );
    }

    #[test]
    fn batch_size_cap_accepts_the_limit_and_rejects_beyond_it() {
        assert!(oversized_batch_error(0).is_none());
        assert!(oversized_batch_error(MAX_IMPORT_FILES).is_none());
        let err = oversized_batch_error(MAX_IMPORT_FILES + 1).expect("over the limit");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(
            err.message()
                .contains(&format!("maximum of {MAX_IMPORT_FILES} files")),
            "error names the limit: {}",
            err.message()
        );
        assert!(
            err.message()
                .contains(&format!("got {}", MAX_IMPORT_FILES + 1)),
            "error names the requested size: {}",
            err.message()
        );
    }

    /// The cap is enforced at the RPC boundary, before any file is touched.
    #[tokio::test]
    async fn import_markdown_files_rejects_oversized_batch() {
        let (ns, _dir) = new_service_and_dir().await;
        let svc = ImportServiceImpl::new(Arc::new(ns));
        let request = Request::new(ImportMarkdownFilesRequest {
            file_paths: vec!["/nonexistent.md".to_string(); MAX_IMPORT_FILES + 1],
            options: None,
        });
        match svc.import_markdown_files(request).await {
            Ok(_) => panic!("an oversized batch must be rejected"),
            Err(status) => assert_eq!(status.code(), tonic::Code::InvalidArgument),
        }
    }

    /// A batch spanning many phase-1 chunks imports every file, and links whose
    /// source and target land in different chunks still resolve to mentions.
    #[tokio::test]
    async fn large_batch_import_resolves_links_across_chunks() {
        const FILES: usize = 300;
        const LINK_STRIDE: usize = 97;
        const { assert!(FILES > PHASE1_CHUNK_SIZE * 4 && LINK_STRIDE > PHASE1_CHUNK_SIZE) };

        let (ns, dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let src = dir.path().join("vault");
        std::fs::create_dir_all(&src).unwrap();
        let name = |i: usize| format!("note-{i:03}.md");
        let mut files = Vec::with_capacity(FILES + 1);
        for i in 0..FILES {
            let target = name((i + LINK_STRIDE) % FILES);
            std::fs::write(
                src.join(name(i)),
                format!("# Note {i}\n\nSee [the next note](./{target}) for more.\n"),
            )
            .unwrap();
            files.push(src.join(name(i)).to_str().unwrap().to_string());
        }
        // A missing file fails on its own without failing the rest of the batch.
        let missing = src.join("missing.md").to_str().unwrap().to_string();
        files.push(missing.clone());

        let opts = ImportOptions {
            base_directory: src.to_str().unwrap().to_string(),
            ..Default::default()
        };
        let done = run_batch_and_wait(Arc::clone(&ns), files, opts).await;

        assert_eq!(done.results.len(), FILES + 1);
        let failed: Vec<_> = done.results.iter().filter(|r| !r.success).collect();
        assert_eq!(failed.len(), 1, "only the missing file fails: {failed:?}");
        assert_eq!(failed[0].file_path, missing);
        assert_eq!(failed[0].error, "File does not exist");

        for i in 0..FILES {
            let root = root_of(&src, &name(i));
            assert!(
                ns.get_node(&root).await.unwrap().is_some(),
                "note {i} imported"
            );
            let inbound = ns.get_mentioned_by(&root).await.unwrap();
            assert_eq!(inbound.len(), 1, "note {i} is linked from exactly one note");
        }

        // The link text itself is rewritten to the target's root id.
        let first_children = ns.get_descendants(&root_of(&src, &name(0))).await.unwrap();
        let target_root = root_of(&src, &name(LINK_STRIDE));
        assert!(
            first_children
                .iter()
                .any(|n| n.content.contains(&format!("nodespace://{target_root}"))),
            "note 0 links to note {LINK_STRIDE} across chunk boundaries",
        );
    }

    /// A document's root id is a pure function of its base-directory-relative
    /// path: the same path always yields the same (valid) id, different paths
    /// yield different ids. This determinism is what makes re-import idempotent.
    #[test]
    fn deterministic_root_id_is_stable_and_path_sensitive() {
        assert_eq!(
            deterministic_root_id("architecture/system-overview.md"),
            deterministic_root_id("architecture/system-overview.md"),
        );
        assert_ne!(
            deterministic_root_id("architecture/system-overview.md"),
            deterministic_root_id("architecture/data-layer.md"),
        );
        assert!(uuid::Uuid::parse_str(&deterministic_root_id("any/path.md")).is_ok());
    }

    /// A document root holds the plain title: a first-line title loses its
    /// heading marker, whatever its level, and a filename-derived title is
    /// used as is.
    #[test]
    fn root_content_is_the_plain_title() {
        for first_line in ["# Title", "## Title", "###### Title", "Title", "#  Title  "] {
            assert_eq!(root_content_for_title(first_line, false), "Title");
        }
        // Not a heading marker: no space after it, or more than six `#`.
        assert_eq!(root_content_for_title("#tag", false), "#tag");
        assert_eq!(
            root_content_for_title("####### Seven", false),
            "####### Seven"
        );
        // A marker with no title after it, or a tab after it, is kept as written.
        assert_eq!(root_content_for_title("# ", false), "#");
        assert_eq!(root_content_for_title("#\tTitle", false), "#\tTitle");
        assert_eq!(root_content_for_title("# C# notes", true), "# C# notes");
    }

    /// Only markdown files are read, by single and batch import alike; nothing
    /// is created for any other file, and the file's text never reaches the graph.
    #[tokio::test]
    async fn non_markdown_files_are_refused_by_single_and_batch_import() {
        let (ns, dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let before = ns.store().count_nodes_by_type("text").await.unwrap();
        let mut paths = Vec::new();
        for name in ["secret.txt", "config", "notes.md.bak", "page.html", ".env"] {
            let p = src.join(name);
            std::fs::write(&p, "# Secret\n\nTOKEN=hunter2\n").unwrap();
            paths.push(p);
        }
        let opts = ImportOptions::default();
        for p in &paths {
            let r = import_single_file(&ns, p, &opts).await;
            assert!(!r.success, "{p:?} must be refused");
            assert!(
                r.error.as_deref().unwrap().contains("Not a markdown file"),
                "{p:?}: {:?}",
                r.error
            );
            assert_eq!(r.nodes_created, 0);
        }
        let files = paths
            .iter()
            .map(|p| p.to_str().unwrap().to_string())
            .collect();
        let done = run_batch_and_wait(Arc::clone(&ns), files, opts).await;
        assert_eq!(done.results.len(), paths.len());
        assert!(done.results.iter().all(|r| !r.success));
        assert_eq!(
            ns.store().count_nodes_by_type("text").await.unwrap(),
            before,
            "a refused import creates no nodes"
        );
    }

    #[tokio::test]
    async fn markdown_extension_check_is_case_insensitive_and_covers_markdown() {
        let (ns, dir) = new_service_and_dir().await;
        for name in ["a.MD", "b.markdown", "c.Md"] {
            let p = dir.path().join(name);
            std::fs::write(&p, "# Title\n\nBody.\n").unwrap();
            let r = import_single_file(&ns, &p, &ImportOptions::default()).await;
            assert!(r.success, "{name}: {:?}", r.error);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_markdown_named_symlink_to_a_non_markdown_file_is_refused() {
        let (ns, dir) = new_service_and_dir().await;
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "# Secret\n").unwrap();
        let link = dir.path().join("link.md");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let r = import_single_file(&ns, &link, &ImportOptions::default()).await;
        assert!(!r.success);
        assert!(r.error.unwrap().contains("Not a markdown file"));
    }

    #[test]
    fn batch_byte_cap_accepts_up_to_the_limit_and_rejects_beyond_it() {
        let mut total = 0u64;
        assert!(charge_batch_bytes(&mut total, MAX_IMPORT_BATCH_BYTES - 1).is_ok());
        assert!(charge_batch_bytes(&mut total, 1).is_ok());
        assert_eq!(total, MAX_IMPORT_BATCH_BYTES);
        let err = charge_batch_bytes(&mut total, 1).unwrap_err();
        assert!(err.contains("Import batch is too large"), "{err}");
        assert_eq!(
            total, MAX_IMPORT_BATCH_BYTES,
            "a refused file is not charged"
        );
        assert!(charge_batch_bytes(&mut 1, u64::MAX).is_err());
    }

    /// A file of exactly the cap is read; one byte more fails with a clear
    /// error (checked from metadata, so the oversized file is never read).
    #[tokio::test]
    async fn import_file_over_the_size_cap_fails_and_the_cap_itself_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let at_cap = dir.path().join("at-cap.md");
        let f = std::fs::File::create(&at_cap).unwrap();
        f.set_len(MAX_IMPORT_FILE_BYTES).unwrap();
        let text = read_import_file(&at_cap)
            .await
            .expect("exactly the cap is read");
        assert_eq!(text.len() as u64, MAX_IMPORT_FILE_BYTES);

        let over = dir.path().join("over.md");
        let f = std::fs::File::create(&over).unwrap();
        f.set_len(MAX_IMPORT_FILE_BYTES + 1).unwrap();
        let err = read_import_file(&over).await.unwrap_err();
        assert!(err.contains("too large"), "{err}");
        assert!(err.contains(&MAX_IMPORT_FILE_BYTES.to_string()), "{err}");
    }

    #[tokio::test]
    async fn oversized_file_creates_no_nodes_in_single_and_batch_import() {
        let (ns, dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let over = dir.path().join("huge.md");
        let f = std::fs::File::create(&over).unwrap();
        f.set_len(MAX_IMPORT_FILE_BYTES + 1).unwrap();
        let before = ns.store().count_nodes_by_type("text").await.unwrap();
        let r = import_single_file(&ns, &over, &ImportOptions::default()).await;
        assert!(!r.success);
        assert!(r.error.unwrap().contains("too large"));
        let done = run_batch_and_wait(
            Arc::clone(&ns),
            vec![over.to_str().unwrap().to_string()],
            ImportOptions::default(),
        )
        .await;
        assert!(!done.results[0].success);
        assert!(done.results[0].error.contains("too large"));
        assert_eq!(
            ns.store().count_nodes_by_type("text").await.unwrap(),
            before
        );
    }

    /// Single-file path: a plain re-import of an unchanged file is a no-op (the
    /// deterministic root id resolves to the same document, nothing is created,
    /// nothing duplicates); `--replace` keeps that root id while refreshing its
    /// child subtree from the fresh parse.
    #[tokio::test]
    async fn reimport_single_file_is_idempotent_and_replace_refreshes() {
        let (ns, dir) = new_service_and_dir().await;
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let path = src.join("guide.md");
        std::fs::write(&path, "# Guide\n\nAlpha.\n\n## Section\n\nBeta.\n").unwrap();

        let opts = ImportOptions {
            base_directory: src.to_str().unwrap().to_string(),
            ..Default::default()
        };

        // First import creates the document.
        let r1 = import_single_file(&ns, &path, &opts).await;
        assert!(r1.success, "first import failed: {:?}", r1.error);
        assert!(r1.nodes_created > 0);
        let root_id = r1.root_id.clone().expect("root id");
        let root = ns.get_node(&root_id).await.unwrap().expect("root node");
        assert!(CoreNodeType::Text.is_exactly(&root.node_type));
        assert_eq!(root.content, "Guide");
        let text_nodes_after_first = ns.store().count_nodes_by_type("text").await.unwrap();
        let subtree_after_first = ns.get_descendants(&root_id).await.unwrap().len();
        assert!(subtree_after_first > 0);

        // Plain re-import: same root id, nothing created, no duplication.
        let r2 = import_single_file(&ns, &path, &opts).await;
        assert!(r2.success);
        assert_eq!(r2.nodes_created, 0, "a plain re-import must create nothing");
        assert_eq!(r2.root_id.as_deref(), Some(root_id.as_str()));
        assert_eq!(
            ns.store().count_nodes_by_type("text").await.unwrap(),
            text_nodes_after_first,
            "a plain re-import must not duplicate any node",
        );

        // Edit the file (drop the section), re-import with --replace: the root
        // id is kept (inbound links survive) and the subtree is refreshed.
        std::fs::write(&path, "# Guide\n\nAlpha revised.\n").unwrap();
        let opts_replace = ImportOptions {
            replace: true,
            ..opts.clone()
        };
        let r3 = import_single_file(&ns, &path, &opts_replace).await;
        assert!(r3.success, "replace import failed: {:?}", r3.error);
        assert_eq!(
            r3.root_id.as_deref(),
            Some(root_id.as_str()),
            "replace keeps the root id",
        );
        let root = ns
            .get_node(&root_id)
            .await
            .unwrap()
            .expect("root node survives replace");
        assert!(CoreNodeType::Text.is_exactly(&root.node_type));
        assert_eq!(root.content, "Guide");
        let subtree_after_replace = ns.get_descendants(&root_id).await.unwrap().len();
        assert!(
            subtree_after_replace < subtree_after_first,
            "replace pruned the removed section (was {subtree_after_first}, now {subtree_after_replace})",
        );
        assert!(
            ns.store().count_nodes_by_type("text").await.unwrap() <= text_nodes_after_first,
            "replace refreshes in place — it must never grow the document set",
        );
    }

    /// A document under an `archived/` directory is imported archived, on
    /// both import paths. Lifecycle is the node's envelope field and nothing
    /// else (ADR-087 §4): the importer writes no `lifecycle_status` property.
    #[tokio::test]
    async fn an_archived_document_is_archived_on_the_envelope_only() {
        fn assert_archived_on_the_envelope(node: &nodespace_core::Node) {
            assert_eq!(node.lifecycle_status, "archived");
            let properties = node.properties.to_string();
            assert!(
                !properties.contains("lifecycle_status"),
                "lifecycle must not be stored as a property: {properties}"
            );
        }

        let (ns, dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("archived")).unwrap();
        let single = src.join("archived").join("old-plan.md");
        std::fs::write(&single, "# Old plan\n\nSuperseded.\n").unwrap();
        let batched = src.join("archived").join("old-notes.md");
        std::fs::write(&batched, "# Old notes\n\nKept for the record.\n").unwrap();
        let opts = ImportOptions {
            base_directory: src.to_str().unwrap().to_string(),
            auto_collection_routing: true,
            ..Default::default()
        };

        // Single-file path, and again with --replace (the refresh-in-place
        // branch archives through the same update).
        for replace in [false, true] {
            let opts = ImportOptions {
                replace,
                ..opts.clone()
            };
            let result = import_single_file(&ns, &single, &opts).await;
            assert!(result.success, "import failed: {:?}", result.error);
            assert!(result.archived);
            let root = ns
                .get_node(result.root_id.as_deref().expect("root id"))
                .await
                .unwrap()
                .expect("the root was imported");
            assert_archived_on_the_envelope(&root);
        }

        // Batch path.
        let done = run_batch_and_wait(
            ns.clone(),
            vec![batched.to_str().unwrap().to_string()],
            opts,
        )
        .await;
        let result = &done.results[0];
        assert!(result.success, "batch import failed: {}", result.error);
        assert!(result.archived);
        let root = ns
            .get_node(&result.root_id)
            .await
            .unwrap()
            .expect("the root was imported");
        assert_archived_on_the_envelope(&root);

        // An archived document is in no list.
        let roots = ns.get_roots(None, None, false).await.unwrap();
        assert!(!roots.iter().any(|n| n.id == root.id));
    }

    /// Batch path (the `import dir` pipeline used for the docs corpus): a plain
    /// re-import never duplicates, and `--replace` keeps each document's root id
    /// (so an inbound `[[link]]` survives) and its collection membership.
    #[tokio::test]
    async fn batch_reimport_does_not_duplicate_and_replace_keeps_roots() {
        let (ns, dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.md"), "# Doc A\n\nSee [[Doc B]] for more.\n").unwrap();
        std::fs::write(src.join("b.md"), "# Doc B\n\nBody of B.\n").unwrap();
        let files = vec![
            src.join("a.md").to_str().unwrap().to_string(),
            src.join("b.md").to_str().unwrap().to_string(),
        ];
        let opts = ImportOptions {
            base_directory: src.to_str().unwrap().to_string(),
            auto_collection_routing: true,
            ..Default::default()
        };

        // First import: both roots exist and are assigned to a collection.
        run_batch_and_wait(Arc::clone(&ns), files.clone(), opts.clone()).await;
        let id_a = root_of(&src, "a.md");
        let id_b = root_of(&src, "b.md");
        for (id, title) in [(&id_a, "Doc A"), (&id_b, "Doc B")] {
            let root = ns.get_node(id).await.unwrap().expect("root created");
            assert!(CoreNodeType::Text.is_exactly(&root.node_type));
            assert_eq!(root.content, title);
        }
        let text_nodes_after_first = ns.store().count_nodes_by_type("text").await.unwrap();
        assert!(
            !ns.store()
                .get_node_memberships(&id_a)
                .await
                .unwrap()
                .is_empty(),
            "Doc A is assigned to a collection",
        );

        // Plain batch re-import: no duplication.
        run_batch_and_wait(Arc::clone(&ns), files.clone(), opts.clone()).await;
        assert_eq!(
            ns.store().count_nodes_by_type("text").await.unwrap(),
            text_nodes_after_first,
            "a plain batch re-import must not duplicate",
        );
        assert!(ns.get_node(&id_a).await.unwrap().is_some());
        assert!(ns.get_node(&id_b).await.unwrap().is_some());

        // Batch re-import with --replace: roots keep their ids, still no
        // duplication, membership intact.
        let opts_replace = ImportOptions {
            replace: true,
            ..opts.clone()
        };
        run_batch_and_wait(Arc::clone(&ns), files.clone(), opts_replace).await;
        assert_eq!(
            ns.store().count_nodes_by_type("text").await.unwrap(),
            text_nodes_after_first,
            "replacing unchanged docs must keep the node count stable",
        );
        assert_eq!(
            ns.get_node(&id_a).await.unwrap().map(|n| n.content),
            Some("Doc A".to_string()),
            "Doc A root kept across replace, with its plain title",
        );
        assert!(
            ns.get_node(&id_b).await.unwrap().is_some(),
            "Doc B root kept across replace",
        );
        assert!(
            !ns.store()
                .get_node_memberships(&id_a)
                .await
                .unwrap()
                .is_empty(),
            "collection membership survives replace",
        );
    }

    /// A directory path that cannot form a collection hierarchy (a repeated
    /// name closing a cycle) fails only its own file; the other file still
    /// imports and joins its collection.
    #[tokio::test]
    async fn an_unresolvable_collection_path_fails_only_its_own_files() {
        let (ns, dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let src = dir.path().join("vault");
        std::fs::create_dir_all(src.join("mypkg/mypkg")).unwrap();
        std::fs::create_dir_all(src.join("ok")).unwrap();
        std::fs::write(src.join("mypkg/mypkg/a.md"), "# A\n").unwrap();
        std::fs::write(src.join("ok/b.md"), "# B\n").unwrap();
        let files = vec![
            src.join("mypkg/mypkg/a.md").to_str().unwrap().to_string(),
            src.join("ok/b.md").to_str().unwrap().to_string(),
        ];
        let opts = ImportOptions {
            base_directory: src.to_str().unwrap().to_string(),
            auto_collection_routing: true,
            ..Default::default()
        };

        let done = run_batch_and_wait(Arc::clone(&ns), files, opts).await;

        let result = |suffix: &str| {
            done.results
                .iter()
                .find(|r| r.file_path.ends_with(suffix))
                .unwrap_or_else(|| panic!("no result for {suffix}"))
        };
        let a = result("a.md");
        assert!(!a.success, "{a:?}");
        assert!(
            a.error.contains("Collection resolution failed for"),
            "{}",
            a.error
        );
        let b = result("b.md");
        assert!(b.success, "{b:?}");
        assert!(
            !ns.store()
                .get_node_memberships(&root_of(&src, "ok/b.md"))
                .await
                .unwrap()
                .is_empty(),
            "b is in its collection",
        );
    }

    /// Import `README.md` of `base` as its own tree under the given options.
    async fn import_readme(
        ns: &Arc<CoreNodeService>,
        base: &Path,
        replace: bool,
        collection: &str,
        auto: bool,
    ) {
        let opts = ImportOptions {
            base_directory: base.to_str().unwrap().to_string(),
            collection: collection.to_string(),
            auto_collection_routing: auto,
            replace,
            ..Default::default()
        };
        let files = vec![base.join("README.md").to_str().unwrap().to_string()];
        run_batch_and_wait(Arc::clone(ns), files, opts).await;
    }

    fn write_readme(dir: &Path, name: &str, title: &str) -> PathBuf {
        let d = dir.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("README.md"), format!("# {title}\n")).unwrap();
        d
    }

    async fn titles(ns: &CoreNodeService) -> Vec<String> {
        let mut t: Vec<String> = ns
            .query_nodes_by_type("text", true)
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.content)
            .collect();
        t.sort();
        t
    }

    /// Two trees holding a same-named file at the same relative path stay two
    /// documents whatever the collection mode (auto-routing, the same explicit
    /// collection, none), with or without `--replace`: neither import skips or
    /// overwrites the other. Re-importing a tree from its own location is
    /// idempotent.
    #[tokio::test]
    async fn same_relative_path_in_different_trees_stays_distinct() {
        for (collection, auto) in [("", true), ("shared", false), ("", false)] {
            let (ns, dir) = new_service_and_dir().await;
            let ns = Arc::new(ns);
            let alpha = write_readme(dir.path(), "alpha", "Alpha Readme");
            let beta = write_readme(dir.path(), "beta", "Beta Readme");

            import_readme(&ns, &alpha, false, collection, auto).await;
            import_readme(&ns, &beta, false, collection, auto).await;
            assert_eq!(
                titles(&ns).await,
                ["Alpha Readme", "Beta Readme"],
                "{collection:?} {auto}"
            );

            import_readme(&ns, &beta, true, collection, auto).await;
            import_readme(&ns, &alpha, false, collection, auto).await;
            assert_eq!(
                titles(&ns).await,
                ["Alpha Readme", "Beta Readme"],
                "{collection:?} {auto}"
            );
            assert!(ns
                .get_node(&root_of(&alpha, "README.md"))
                .await
                .unwrap()
                .is_some());
            assert!(ns
                .get_node(&root_of(&beta, "README.md"))
                .await
                .unwrap()
                .is_some());
        }
    }

    /// Single-file import follows the same identity: same-named files of
    /// different directories are different documents.
    #[tokio::test]
    async fn single_file_import_keys_by_source_directory() {
        let (ns, dir) = new_service_and_dir().await;
        for name in ["gamma", "delta"] {
            let d = write_readme(dir.path(), name, &format!("{name} readme"));
            let opts = ImportOptions {
                base_directory: d.to_str().unwrap().to_string(),
                ..Default::default()
            };
            let r = import_single_file(&ns, &d.join("README.md"), &opts).await;
            assert!(r.success, "{:?}", r.error);
            // Without a base directory the file's own directory is the source.
            let r = import_single_file(&ns, &d.join("README.md"), &ImportOptions::default()).await;
            assert!(r.success, "{:?}", r.error);
        }
        assert_eq!(titles(&ns).await.len(), 2);
    }

    /// The demo-repair case: a document already in the store but MISSING its
    /// topic-collection membership (its content landed only in the default
    /// collection) regains that membership from a plain re-import — no
    /// `--replace`, no duplication. This is the self-heal path the demo re-seed
    /// relies on: routing is re-derived and every root's membership is
    /// re-asserted, so a root that lost (or never had) its topic edge gets wired
    /// up in place.
    #[tokio::test]
    async fn reimport_reasserts_missing_collection_membership() {
        let (ns, dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        // base_directory is the repo root; the file under architecture/ routes to
        // the "Architecture" collection.
        let arch = dir.path().join("architecture");
        std::fs::create_dir_all(&arch).unwrap();
        std::fs::write(arch.join("overview.md"), "# Overview\n\nBody.\n").unwrap();
        let files = vec![arch.join("overview.md").to_str().unwrap().to_string()];
        let opts = ImportOptions {
            base_directory: dir.path().to_str().unwrap().to_string(),
            auto_collection_routing: true,
            ..Default::default()
        };

        // First import: the doc root joins its topic collection.
        run_batch_and_wait(Arc::clone(&ns), files.clone(), opts.clone()).await;
        let root_id = root_of(dir.path(), "architecture/overview.md");
        let memberships_before = ns.store().get_node_memberships(&root_id).await.unwrap();
        assert!(
            !memberships_before.is_empty(),
            "doc routed into a collection on first import",
        );
        let topic_coll = memberships_before[0].clone();

        // Simulate the broken demo state: strip the topic membership so the root
        // is present but orphaned from its collection (unbrowsable there).
        CollectionService::new(ns.store(), &ns)
            .remove_from_collection(&root_id, &topic_coll)
            .await
            .unwrap();
        assert!(
            ns.store()
                .get_node_memberships(&root_id)
                .await
                .unwrap()
                .is_empty(),
            "membership removed — the root is now orphaned from its collection",
        );
        let text_nodes_before = ns.store().count_nodes_by_type("text").await.unwrap();

        // Plain re-import (no --replace) must re-assert the lost membership and
        // create no new node.
        run_batch_and_wait(Arc::clone(&ns), files.clone(), opts.clone()).await;
        assert!(
            ns.store()
                .get_node_memberships(&root_id)
                .await
                .unwrap()
                .contains(&topic_coll),
            "plain re-import re-asserts the lost topic-collection membership (self-heal)",
        );
        assert_eq!(
            ns.store().count_nodes_by_type("text").await.unwrap(),
            text_nodes_before,
            "self-heal adds only the missing edge — it must not duplicate any node",
        );
    }
    #[test]
    fn routed_collection_path_has_no_edge_whitespace() {
        let meta = derive_collection_metadata(Path::new("/base/Notes /a.md"), Path::new("/base"));
        assert_eq!(meta.collection, "Notes");
        let meta = derive_collection_metadata(Path::new("/base/ Drafts/a.md"), Path::new("/base"));
        assert_eq!(meta.collection, "Drafts");
    }

    fn route(base: &str, file: &str) -> (String, bool) {
        let meta = derive_collection_metadata(&Path::new(base).join(file), Path::new(base));
        (meta.collection, meta.is_archived)
    }

    /// The special folders (`archived/`, `decisions/`, `adr/`, `lessons/`) keep
    /// the directories above them, so an import whose base directory holds ONE
    /// docs folder yields a single tree rather than a second top-level one.
    #[test]
    fn special_folders_keep_the_directories_above_them() {
        let b = "/base";
        assert_eq!(
            route(b, "docs-sync-smoke/archived/a.md"),
            ("Docs Sync Smoke:Archived".to_string(), true)
        );
        assert_eq!(
            route(b, "docs-sync-smoke/archived/architecture/ai/a.md"),
            ("Docs Sync Smoke:Archived".to_string(), true)
        );
        assert_eq!(
            route(b, "docs-sync-smoke/decisions/001.md"),
            ("Docs Sync Smoke:ADR".to_string(), false)
        );
        assert_eq!(
            route(b, "docs-sync-smoke/adr/001.md"),
            ("Docs Sync Smoke:ADR".to_string(), false)
        );
        assert_eq!(
            route(b, "my-team/docs/Lessons/x.md"),
            ("My Team:Docs:Lessons".to_string(), false)
        );
        // A prefix that cannot be a collection path falls back to the bare name.
        let outside =
            derive_collection_metadata(Path::new("/elsewhere/archived/a.md"), Path::new("/base"));
        assert_eq!(outside.collection, "Archived");
        assert_eq!(route(b, "_/archived/a.md"), ("Archived".to_string(), true));
        assert_eq!(
            route(b, "a/b/c/d/e/f/g/h/i/j/decisions/x.md"),
            ("ADR".to_string(), false)
        );
        assert_eq!(
            route(b, "a/b/c/d/e/f/g/h/i/decisions/x.md"),
            ("A:B:C:D:E:F:G:H:I:ADR".to_string(), false)
        );
        // Decisions win over lessons.
        assert_eq!(
            route(b, "lessons/decisions/x.md"),
            ("Lessons:ADR".to_string(), false)
        );
        // The same folders next to ordinary ones route under the same prefix.
        assert_eq!(
            route(b, "docs-sync-smoke/architecture/a.md").0,
            "Docs Sync Smoke:Architecture"
        );
    }

    /// With the docs folder itself as the base directory the names are the
    /// top-level ones, and a top-level `decisions/` is an ADR folder like a
    /// nested one (it used to fall through to a collection named `Decisions`).
    #[test]
    fn special_folders_at_the_base_directory_are_top_level() {
        let b = "/base";
        assert_eq!(route(b, "archived/a.md"), ("Archived".to_string(), true));
        assert_eq!(route(b, "decisions/001.md"), ("ADR".to_string(), false));
        assert_eq!(route(b, "adr/001.md"), ("ADR".to_string(), false));
        assert_eq!(route(b, "lessons/x.md"), ("Lessons".to_string(), false));
        assert_eq!(route(b, "readme.md"), ("Docs".to_string(), false));
        // Archived wins over a decisions folder below it.
        assert_eq!(
            route(b, "archived/decisions/001.md"),
            ("Archived".to_string(), true)
        );
    }

    /// End to end: importing the PARENT of a docs folder nests every routed
    /// collection, the special folders included, under the one top collection.
    #[tokio::test]
    async fn auto_routing_nests_special_folders_under_the_top_collection() {
        let (ns, dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let docs = dir.path().join("docs-sync-smoke");
        let mut files = Vec::new();
        for rel in [
            "README.md",
            "architecture/a.md",
            "archived/old.md",
            "decisions/001.md",
        ] {
            let p = docs.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "# Title\n\nBody.\n").unwrap();
            files.push(p.to_str().unwrap().to_string());
        }
        let opts = ImportOptions {
            base_directory: dir.path().to_str().unwrap().to_string(),
            auto_collection_routing: true,
            ..Default::default()
        };
        run_batch_and_wait(Arc::clone(&ns), files, opts).await;

        let entries = ns
            .store()
            .get_all_collections_with_member_counts()
            .await
            .unwrap();
        let name_of = |id: &str| {
            entries
                .iter()
                .find(|(n, _, _)| n.id == id)
                .map(|(n, _, _)| n.content.clone())
                .unwrap()
        };
        let mut edges: Vec<(String, Vec<String>)> = entries
            .iter()
            .map(|(n, _, parents)| {
                let mut p: Vec<String> = parents.iter().map(|id| name_of(id)).collect();
                p.sort();
                (n.content.clone(), p)
            })
            .collect();
        edges.sort();
        let top = vec!["Docs Sync Smoke".to_string()];
        assert_eq!(
            edges,
            vec![
                ("ADR".to_string(), top.clone()),
                ("Architecture".to_string(), top.clone()),
                ("Archived".to_string(), top.clone()),
                ("Docs Sync Smoke".to_string(), vec![]),
            ],
            "every routed collection hangs under the single top collection",
        );
    }

    #[test]
    fn separator_edges_do_not_leave_blanks_in_routed_names() {
        let b = "/base";
        assert_eq!(route(b, "_posts/a.md").0, "Posts");
        assert_eq!(route(b, "notes-/a.md").0, "Notes");
        assert_eq!(route(b, "_posts/archived-/a.md").0, "Posts:Archived");
        assert_eq!(route(b, "my__notes/a.md").0, "My Notes");
    }

    /// Folders that start or end with a separator still receive their members.
    #[tokio::test]
    async fn auto_routing_keeps_membership_for_separator_edged_folders() {
        let (ns, dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let mut files = Vec::new();
        for rel in ["_posts/a.md", "_posts/archived-/b.md", "notes-/c.md"] {
            let p = dir.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "# Title\n\nBody.\n").unwrap();
            files.push(p.to_str().unwrap().to_string());
        }
        let opts = ImportOptions {
            base_directory: dir.path().to_str().unwrap().to_string(),
            auto_collection_routing: true,
            ..Default::default()
        };
        run_batch_and_wait(Arc::clone(&ns), files, opts).await;

        let entries = ns
            .store()
            .get_all_collections_with_member_counts()
            .await
            .unwrap();
        let count = |name: &str| {
            entries
                .iter()
                .find(|(n, _, _)| n.content == name)
                .map(|(_, c, _)| *c)
        };
        assert_eq!(count("Posts"), Some(1));
        assert_eq!(count("Archived"), Some(1));
        assert_eq!(count("Notes"), Some(1));
    }

    // ------------------------------------------------------------------
    // Front matter
    // ------------------------------------------------------------------

    const FRONT_MATTER_DOC: &str = "---\nauthor: ann\ncount: 3\ndraft: true\ntags: [a, b]\nowner:\n  team: core\n---\n# The Title\n\nBody text.\n";

    /// Import one file through the single-file path and the batch path, and
    /// return both roots' nodes (content, properties) and results.
    async fn import_both_ways(
        content: &str,
    ) -> (
        CoreNodeService,
        [(String, LocalFileImportResult); 2],
        tempfile::TempDir,
    ) {
        let (ns, dir) = new_service_and_dir().await;
        let ns_arc = Arc::new(ns);
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let single = src.join("single.md");
        let batch = src.join("batch.md");
        std::fs::write(&single, content).unwrap();
        std::fs::write(&batch, content).unwrap();
        let opts = ImportOptions {
            base_directory: src.to_str().unwrap().to_string(),
            ..Default::default()
        };

        let single_result = import_single_file(&ns_arc, &single, &opts).await;
        let single_root = single_result.root_id.clone().expect("single root");

        let done = run_batch_and_wait(
            Arc::clone(&ns_arc),
            vec![batch.to_str().unwrap().to_string()],
            opts,
        )
        .await;
        let r = &done.results[0];
        assert!(r.success, "{}", r.error);
        let batch_result = LocalFileImportResult {
            file_path: r.file_path.clone(),
            root_id: Some(r.root_id.clone()),
            nodes_created: r.nodes_created as usize,
            front_matter_keys: r.front_matter_keys as usize,
            success: r.success,
            error: None,
            collection: None,
            archived: false,
        };
        let batch_root = r.root_id.clone();
        let ns = Arc::try_unwrap(ns_arc).ok().expect("sole owner");
        (
            ns,
            [(single_root, single_result), (batch_root, batch_result)],
            dir,
        )
    }

    async fn child_kinds(ns: &CoreNodeService, root: &str) -> Vec<(String, String)> {
        ns.get_children(root)
            .await
            .unwrap()
            .into_iter()
            .map(|n| (n.node_type, n.content))
            .collect()
    }

    /// A `text` root declares no field, so no front matter key is turned into
    /// one (ADR-112 section 11). Nothing is lost either: the block is the last
    /// child of the document, a code block holding the YAML as it was written,
    /// which every read surface shows. The result counts the keys it held.
    #[tokio::test]
    async fn front_matter_is_kept_as_a_code_block_and_sets_no_property() {
        let (ns, roots, _dir) = import_both_ways(FRONT_MATTER_DOC).await;
        for (root_id, result) in &roots {
            let root = ns.get_node(root_id).await.unwrap().unwrap();
            assert_eq!(root.node_type, "text");
            assert_eq!(root.content, "The Title");
            assert_eq!(
                root.properties.get("_front_matter"),
                None,
                "{}",
                root.properties
            );
            let props = &root.properties["text"];
            assert!(props.get("author").is_none(), "{props}");
            assert_eq!(result.front_matter_keys, 5);
            // The block sits beneath the document, under the last block of the
            // body, as any fenced block that follows a line of text does.
            let below: Vec<(String, String)> = ns
                .get_descendants(root_id)
                .await
                .unwrap()
                .into_iter()
                .map(|n| (n.node_type, n.content))
                .collect();
            let fence = below
                .iter()
                .find(|(kind, _)| kind == "code-block")
                .unwrap_or_else(|| panic!("the front matter block is a code block: {below:?}"));
            for written in ["author: ann", "count: 3", "draft: true", "team: core"] {
                assert!(fence.1.contains(written), "{written}: {:?}", fence.1);
            }
            assert!(below.contains(&("text".to_string(), "Body text.".to_string())));
        }
    }

    /// The fence is longer than any run of backticks in the block, and a line
    /// that starts with three backticks makes the block a quote.
    #[test]
    fn the_front_matter_block_is_fenced_or_quoted_by_what_it_holds() {
        let (inline, keys) = split_document(
            "---\nnote: \"a ``` b\"\n---\n# T\n\nBody.\n".to_string(),
            false,
        );
        assert_eq!(keys, 1);
        assert!(
            inline.contains("````yaml\n---\nnote: \"a ``` b\"\n---\n````"),
            "{inline}"
        );
        let (plain, _) = split_document("---\na: 1\n---\n# T\n\nB.\n".to_string(), false);
        assert!(plain.contains("```yaml\n---\na: 1\n---\n```"), "{plain}");
        let (quoted, _) = split_document(
            "---\nnote: |\n  ```\n  more\n---\n# T\n\nB.\n".to_string(),
            false,
        );
        assert!(
            quoted.contains("> ---\n> note: |\n>   ```\n>   more\n> ---"),
            "{quoted}"
        );
        assert!(!quoted.contains("yaml"), "{quoted}");
    }

    async fn descendants_of(ns: &CoreNodeService, root: &str) -> Vec<(String, String)> {
        ns.get_descendants(root)
            .await
            .unwrap()
            .into_iter()
            .map(|n| (n.node_type, n.content))
            .collect()
    }

    /// A document of front matter alone has no first line to title it: the root
    /// is "Untitled" and the block is its one child.
    #[tokio::test]
    async fn a_front_matter_only_document_is_untitled_and_keeps_its_block() {
        let (ns, roots, _dir) = import_both_ways("---\nauthor: ann\n---\n").await;
        for (root_id, result) in &roots {
            let root = ns.get_node(root_id).await.unwrap().unwrap();
            assert_eq!(root.content, "Untitled");
            assert_eq!(result.front_matter_keys, 1);
            let below = descendants_of(&ns, root_id).await;
            assert_eq!(below.len(), 1, "{below:?}");
            assert_eq!(below[0].0, "code-block");
            assert!(below[0].1.contains("author: ann"), "{below:?}");
        }
    }

    /// A value holding backticks does not end the block early: a run of them
    /// inside a line gets a longer fence, and a line that starts with three
    /// keeps the block as a quote, every line of it.
    #[tokio::test]
    async fn backticks_in_front_matter_do_not_break_the_block() {
        let inline = "---\nnote: \"a ``` b\"\n---\n# Title\n\nBody.\n";
        let (ns, roots, _dir) = import_both_ways(inline).await;
        for (root_id, _) in &roots {
            let below = descendants_of(&ns, root_id).await;
            let fence = below
                .iter()
                .find(|(k, _)| k == "code-block")
                .expect("a code block");
            assert!(fence.1.contains("note: \"a ``` b\""), "{below:?}");
            assert!(
                below.contains(&("text".to_string(), "Body.".to_string())),
                "{below:?}"
            );
        }
        let at_line_start = "---\nnote: |\n  ```\n  more\n---\n# Title\n\nBody.\n";
        let (ns, roots, _dir) = import_both_ways(at_line_start).await;
        for (root_id, _) in &roots {
            let below = descendants_of(&ns, root_id).await;
            let quote = below
                .iter()
                .find(|(k, _)| k == "quote-block")
                .expect("a quote block");
            assert!(quote.1.contains("more"), "{below:?}");
            assert!(
                below.contains(&("text".to_string(), "Body.".to_string())),
                "{below:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_dash_line_that_is_not_front_matter_is_a_horizontal_line() {
        // Not closed around a YAML mapping.
        for doc in [
            "---\nnot a mapping\n---\n# Title\n\nBody\n",
            "---\n# Title\n\nBody\n",
            "---\n- a\n- b\n---\n# Title\n",
        ] {
            let (ns, roots, _dir) = import_both_ways(doc).await;
            for (root_id, result) in &roots {
                let root = ns.get_node(root_id).await.unwrap().unwrap();
                assert_eq!(root.content, "---", "{doc:?}");
                assert_eq!(result.front_matter_keys, 0, "{doc:?}");
                assert!(root.properties["text"]
                    .as_object()
                    .is_none_or(|o| o.is_empty()));
            }
        }
    }

    #[tokio::test]
    async fn a_dash_line_after_the_first_line_is_a_horizontal_line() {
        let doc = "# Title\n\n---\nauthor: ann\n---\n\nBody\n";
        let (ns, roots, _dir) = import_both_ways(doc).await;
        for (root_id, result) in &roots {
            let root = ns.get_node(root_id).await.unwrap().unwrap();
            assert_eq!(root.content, "Title");
            assert_eq!(result.front_matter_keys, 0);
            let kinds = child_kinds(&ns, root_id).await;
            assert!(
                kinds.iter().any(|(t, _)| t == "horizontal-line"),
                "{kinds:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_file_without_front_matter_imports_unchanged() {
        let (ns, roots, _dir) = import_both_ways("# Title\n\nBody\n").await;
        for (root_id, result) in &roots {
            let root = ns.get_node(root_id).await.unwrap().unwrap();
            assert_eq!(root.content, "Title");
            assert_eq!(result.front_matter_keys, 0);
            assert!(root.properties["text"]
                .as_object()
                .is_none_or(|o| o.is_empty()));
            assert_eq!(
                child_kinds(&ns, root_id).await,
                vec![("text".to_string(), "Body".to_string())]
            );
        }
    }

    #[tokio::test]
    async fn the_first_heading_marker_is_stripped_from_the_root_in_every_shape() {
        for first in ["# Title", "## Title", "Title"] {
            let doc = format!("---\na: 1\n---\n{first}\n\nBody\n");
            let (ns, roots, _dir) = import_both_ways(&doc).await;
            for (root_id, _) in &roots {
                let root = ns.get_node(root_id).await.unwrap().unwrap();
                assert_eq!(root.content, "Title", "{first:?}");
            }
        }
    }

    /// A body parsed under a new node gives the same child types, content and
    /// order as importing the same text as a file.
    #[tokio::test]
    async fn a_created_documents_body_matches_the_same_text_imported() {
        let body = "Intro.\n\n## Steps\n\n1. one\n2. two\n\n```rust\nfn main() {}\n```\n\n- bullet\n\n> quoted\n";
        let text = format!("# Doc\n\n{body}");

        let (ns, dir) = new_service_and_dir().await;
        let ns = Arc::new(ns);
        let file = dir.path().join("doc.md");
        std::fs::write(&file, &text).unwrap();
        let imported = import_single_file(&ns, &file, &ImportOptions::default()).await;
        assert!(imported.success, "{:?}", imported.error);

        let created = nodespace_core::ops::node_ops::create_document_node(
            &ns,
            nodespace_core::ops::node_ops::CreateNodeInput {
                id: None,
                node_type: "decision".to_string(),
                content: text.clone(),
                parent_id: None,
                position: nodespace_core::services::InsertPositionOwned::End,
                properties: serde_json::json!({}),
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                relationships: Vec::new(),
            },
        )
        .await
        .unwrap();

        async fn outline(ns: &CoreNodeService, root: &str) -> Vec<(usize, String, String)> {
            let mut out = Vec::new();
            let mut stack = vec![(root.to_string(), 0usize)];
            while let Some((id, depth)) = stack.pop() {
                let children = ns.get_children(&id).await.unwrap();
                if depth > 0 {
                    let node = ns.get_node(&id).await.unwrap().unwrap();
                    out.push((depth, node.node_type, node.content));
                }
                stack.extend(children.into_iter().rev().map(|c| (c.id, depth + 1)));
            }
            out
        }
        let from_file = outline(&ns, imported.root_id.as_deref().unwrap()).await;
        let from_create = outline(&ns, &created.node_id).await;
        assert!(!from_file.is_empty());
        assert_eq!(from_create, from_file);
    }
}
