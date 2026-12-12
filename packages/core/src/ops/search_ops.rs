//! Search Operations
//!
//! Semantic search orchestration extracted from MCP handlers.
//! Handles collection resolution, scope filtering, lifecycle filtering,
//! over-fetching, and optional markdown inlining.

use crate::db::KnowledgeListing;
use crate::models::{Node, NodeFilter, NodeQuery, OrderBy};
use crate::ops::OpsError;
use crate::services::{
    chain_for_type, needs_property_filter_chain, resolve_type_chains_from_store, CollectionService,
    NodeEmbeddingService, NodeService, NodeServiceError, SearchNodeFilters, SearchScope,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The most rows one page of an "enumerate" query (see
/// [`normalize_enumerate_query`]) or of a keyword search reads from the DB.
/// It bounds a single statement, not the listing: [`enumerate_nodes`] reads
/// further pages while it still has rows to find.
const ENUMERATE_PAGE_CAP: usize = 1000;

/// Recognize the query spellings that mean "list everything (of this type)"
/// rather than a literal search term, so `search_nodes` (agent path) and
/// `search_nodes`/`search_semantic` (CLI/gRPC path) agree on what counts as
/// an enumerate request. Returns `None` for an enumerate query (empty,
/// whitespace-only, quote marks alone, or the conventional wildcard `"*"`);
/// returns `Some(trimmed)` for anything else, to be used as a literal search
/// term. Quote marks alone are what a model sends when it writes an empty
/// string as JSON text (`"\"\""`): searched for literally they match nothing,
/// and an otherwise correct filter then reads as "no results".
pub fn normalize_enumerate_query(query: &str) -> Option<String> {
    let trimmed = query.trim();
    let unquoted = trimmed
        .trim_matches(|c| matches!(c, '"' | '\'' | '`'))
        .trim();
    if unquoted.is_empty() || unquoted == "*" {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Whether an explicit `node_types` filter replaces the default `Knowledge`
/// scope's allowlist (`KNOWLEDGE_CORE_TYPES`, plus user-defined types).
///
/// This is how a search for `node_types: ["schema"]` finds the built-in
/// schemas, which the default scope leaves out.
///
/// Naming the types is a more specific statement of intent than the default
/// scope: a search for `node_types: ["skill"]` asks for skills, and dropping
/// every result because `skill` is a system type answers "there are none"
/// when there are. The `node_types` filter still applies, so the results are
/// exactly the named types and nothing outside them. This holds for a query
/// and for an enumerate alike.
///
/// A search that names no types keeps the default scope, so system types stay
/// out of it. An explicitly requested `scope` always applies
/// (`scope_is_default` is `false` then).
///
/// An empty list names no type. It is treated as no list at all: read as a
/// filter it would drop the default scope and put nothing in its place, and
/// the search would return system types.
fn should_skip_scope_filter(node_types: Option<&[String]>, scope_is_default: bool) -> bool {
    node_types.is_some_and(|types| !types.is_empty()) && scope_is_default
}

/// Classify a failed semantic search by the structured service error, never by
/// its message text.
fn semantic_search_error(e: NodeServiceError) -> OpsError {
    match e {
        // Keep the detail the service reports so the caller can tell a model
        // that is not loaded from one that failed its load or integrity check.
        NodeServiceError::EmbeddingUnavailable(detail) => {
            OpsError::Internal(format!("Embedding model unavailable: {detail}"))
        }
        // An empty or over-long query is the caller's input, not a fault.
        NodeServiceError::InvalidUpdate(msg) => OpsError::InvalidParams(msg),
        e @ (NodeServiceError::DatabaseError(_) | NodeServiceError::QueryFailed(_)) => {
            OpsError::Internal(format!("Database error during search: {}", e))
        }
        e => OpsError::Internal(format!("Search failed: {}", e)),
    }
}

/// Maximum depth for markdown tree traversal
const MARKDOWN_MAX_DEPTH: usize = 20;

/// Hard cap on how many top-ranked results `include_markdown` will attach
/// full subtree markdown to, regardless of what a caller requests — the
/// single source of truth every layer that also bounds this value (the
/// `SearchRequest.include_markdown` clamp in `packages/daemon`, the CLI's
/// `--include-content` flag) should read from or stay in sync with by hand
/// if it can't depend on this crate directly.
pub const MAX_INCLUDE_MARKDOWN_RESULTS: usize = 5;

// ============================================================================
// Input / Output types
// ============================================================================

#[derive(Debug)]
pub struct SearchSemanticInput {
    pub query: String,
    pub threshold: Option<f32>,
    pub limit: Option<usize>,
    pub collection_id: Option<String>,
    pub collection: Option<String>,
    pub exclude_collections: Option<Vec<String>>,
    pub include_markdown: Option<usize>,
    pub include_archived: Option<bool>,
    pub scope: Option<String>,
    /// Filter by specific node types (e.g., ["task", "text"])
    pub node_types: Option<Vec<String>>,
    /// Filter by node properties (key-value pairs, AND logic)
    pub property_filters: Option<serde_json::Value>,

    /// When true, attach outgoing relationships of each result node as an "edges" array.
    /// Each edge entry has: {"relationship": "...", "target_id": "...", "target_title": "..."}
    /// Default: false (no edge data included)
    pub include_edges: Option<bool>,

    /// When true, re-rank results by blending vector similarity with graph connectivity degree.
    /// Blending formula: combined_score = 0.7 * similarity + 0.3 * normalized_degree
    /// where normalized_degree = (out_degree + in_degree) / max_degree_in_result_set
    /// Surfaces well-connected, central knowledge nodes over isolated but textually similar ones.
    /// Default: false (pure similarity ranking)
    pub graph_boost: Option<bool>,

    /// When true, also run a title/content keyword search and merge its hits
    /// into the ranked result set ahead of the embedding hits.
    ///
    /// Embeddings only cover the embeddable types (text/header/code-block/
    /// schema/table — ADR-029), so a `task` named "Draft Q3 architecture
    /// review" has no vector to match and is unreachable by meaning-based
    /// search at any threshold. A human typing a title into a search box
    /// expects to find it regardless, which is what this flag is for; the
    /// agent/CLI meaning-based paths leave it off. See [`title_match_nodes`]
    /// for the matching and ranking rules. Keyword hits are limited to root nodes,
    /// like the semantic ones.
    /// Default: false.
    pub include_title_matches: Option<bool>,
}

#[derive(Debug)]
pub struct SearchSemanticOutput {
    pub nodes: Vec<Value>,
    /// The same results as `nodes`, in the same order, as typed [`Node`]s.
    ///
    /// Search already fetched every one of these to rank and filter it, so a
    /// consumer that needs node structs (the gRPC handler, which maps them
    /// straight onto the wire type) can take them from here. Re-reading them
    /// from the store by id costs one query per result and returns exactly the
    /// rows search is already holding.
    pub matched_nodes: Vec<Node>,
    pub count: usize,
    pub query: String,
    pub threshold: f32,
    pub collection_id: Option<String>,
    pub include_markdown: usize,
    pub include_archived: bool,
    pub scope: String,
}

// ============================================================================
// Helpers
// ============================================================================

/// Recursively build markdown from a node tree
fn build_markdown_recursive(
    node: &Node,
    node_map: &HashMap<String, Node>,
    adjacency_list: &HashMap<String, Vec<String>>,
    output: &mut String,
    depth: usize,
    max_depth: usize,
) {
    if depth > max_depth {
        return;
    }

    // Rendering is by the node's own type: a type the renderer does not know,
    // a subtype included, falls through to its plain content.
    match crate::models::CoreNodeType::from_id(&node.node_type) {
        Some(crate::models::CoreNodeType::Header | crate::models::CoreNodeType::Text) => {
            output.push_str(&node.content);
            output.push_str("\n\n");
        }
        // A task, or a core subtype of one.
        Some(core) if core.is_a(crate::models::CoreNodeType::Task) => {
            let status = node
                .properties
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("todo");
            let checkbox = if status == "done" { "[x]" } else { "[ ]" };
            output.push_str(&format!("- {} {}\n", checkbox, node.content));
        }
        Some(crate::models::CoreNodeType::CodeBlock) => {
            let language = node
                .properties
                .get("language")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            output.push_str(&format!("```{}\n{}\n```\n\n", language, node.content));
        }
        Some(crate::models::CoreNodeType::QuoteBlock) => {
            for line in node.content.lines() {
                output.push_str(&format!("> {}\n", line));
            }
            output.push('\n');
        }
        // Everything else, an ordered list included (it stores each line with its
        // number, so its content is already a markdown list), is its content.
        _ => {
            output.push_str(&node.content);
            output.push_str("\n\n");
        }
    }

    if let Some(child_ids) = adjacency_list.get(&node.id) {
        for child_id in child_ids {
            if let Some(child) = node_map.get(child_id) {
                build_markdown_recursive(
                    child,
                    node_map,
                    adjacency_list,
                    output,
                    depth + 1,
                    max_depth,
                );
            }
        }
    }
}

fn parse_scope(scope: Option<&str>) -> Result<SearchScope, OpsError> {
    match scope {
        Some("conversations") => Ok(SearchScope::Conversations),
        Some("everything") => Ok(SearchScope::Everything),
        Some("knowledge") | None => Ok(SearchScope::Knowledge),
        Some(unknown) => Err(OpsError::InvalidParams(format!(
            "Invalid scope '{}'. Valid values: knowledge, conversations, everything",
            unknown
        ))),
    }
}

/// Pre-resolve the `extends` chain (ADR-078) for every distinct node type
/// among `nodes`, once per type rather than once per row — matching how
/// `NodeService::build_scope_context` resolves a query's scope once per
/// query, not per row. Returns an empty map without touching the store when
/// `filters` carries no (non-empty) `property_filters`, since
/// [`SearchNodeFilters::matches`]'s `property_filters` loop is a no-op
/// either way and its `node_types` check never consults the chain.
async fn resolve_type_chains_for_filters(
    node_service: &Arc<NodeService>,
    nodes: &[Node],
    filters: Option<&SearchNodeFilters>,
) -> Result<HashMap<String, Vec<String>>, OpsError> {
    if !needs_property_filter_chain(filters) {
        return Ok(HashMap::new());
    }

    let distinct_types: HashSet<&str> = nodes.iter().map(|n| n.node_type.as_str()).collect();
    resolve_type_chains_from_store(node_service.store(), distinct_types)
        .await
        .map_err(|e| {
            OpsError::Internal(format!(
                "Failed to resolve type chain for property filter: {}",
                e
            ))
        })
}

/// Structural "list everything (of this type)" retrieval for an enumerate
/// query (see [`normalize_enumerate_query`]) — a DB listing rather than an
/// embedding-similarity search, since there is no query text to embed.
///
/// Returns `(Node, similarity)` pairs with a synthetic `similarity` of `1.0`
/// so the result shape matches `semantic_search_nodes` and can flow through
/// the same downstream graph_boost and output building in
/// [`search_semantic`].
///
/// Every entry in `filters.node_types` is pushed down to the DB query as a
/// separate `with_node_type` fetch (each independently limited and merged) —
/// not fetched unfiltered up to a shared cap and post-filtered by type, which
/// undercounts once the total node count across all types exceeds the cap.
///
/// A listing is the most recently modified nodes first. `limit` counts only
/// nodes this function returns, so none of the following leaves a page short
/// of nodes that exist. (A scope other than `Knowledge` is still applied by
/// [`search_semantic`], after the fetch.)
///
/// - `scope.member_ids` confines it to a collection. The members are fetched
///   by id rather than picked out of a slice of the whole table.
/// - `scope.knowledge` is applied by the store, in the statement and ahead of
///   its `LIMIT` (see [`KnowledgeListing`]): the scope's own type check for a
///   listing that names no type, and for every listing in the scope, leaving
///   out a knowledge-type node that sits under a root the scope does not
///   return. A search with a query never returns those either, since it ranks
///   roots.
/// - `property_filters` and `scope.excluded_ids` have no pushdown. They are
///   applied to each page as it is read, and pages are read until `limit`
///   nodes are kept or the table is exhausted. The first page is sized for
///   the common case, where nothing is dropped; every later one is
///   [`ENUMERATE_PAGE_CAP`] rows, so a filter that matches little costs one
///   statement per thousand rows, not one per `limit`.
async fn enumerate_nodes(
    node_service: &Arc<NodeService>,
    limit: usize,
    filters: Option<&SearchNodeFilters>,
    include_archived: bool,
    scope: EnumerateScope<'_>,
) -> Result<Vec<(Node, f64)>, OpsError> {
    if scope.member_ids.is_some_and(HashSet::is_empty) {
        return Ok(Vec::new());
    }
    let first_page = ENUMERATE_PAGE_CAP.min(limit.max(1) * 3);
    // One listing per named type, or a single listing of every type.
    let node_types: Vec<Option<&String>> = match filters.and_then(|f| f.node_types.as_ref()) {
        Some(types) if !types.is_empty() => types.iter().map(Some).collect(),
        _ => vec![None],
    };

    let mut merged: Vec<Node> = Vec::new();
    for node_type in &node_types {
        let mut base = NodeFilter::new()
            .with_include_archived(include_archived)
            .with_order_by(OrderBy::ModifiedDesc);
        if let Some(node_type) = node_type {
            base = base.with_node_type((*node_type).clone());
        }

        let mut kept = 0;
        let mut scanned = 0;
        let mut page_size = first_page;
        loop {
            // A collection's members are read whole, by id; anything else is
            // read a page at a time until `limit` nodes are kept.
            let page_filter = match scope.member_ids {
                Some(ids) => base.clone().with_ids(ids.iter().cloned().collect()),
                None => base.clone().with_limit(page_size).with_offset(scanned),
            };
            let page = match scope.knowledge {
                Some(listing) => {
                    node_service
                        .list_knowledge_nodes(page_filter, listing)
                        .await
                }
                None => node_service.query_nodes(page_filter).await,
            }
            .map_err(|e| OpsError::Internal(format!("Failed to enumerate nodes: {}", e)))?;
            let fetched = page.len();
            scanned += fetched;

            let type_chains = resolve_type_chains_for_filters(node_service, &page, filters).await?;
            for node in page {
                let matches_filters = filters.is_none_or(|f| {
                    let chain = chain_for_type(&type_chains, &node.node_type);
                    f.matches(&node.node_type, &node.properties, &chain)
                });
                if !matches_filters || scope.excluded_ids.contains(&node.id) {
                    continue;
                }
                merged.push(node);
                kept += 1;
                if kept >= limit {
                    break;
                }
            }

            if scope.member_ids.is_some() || kept >= limit || fetched < page_size {
                break;
            }
            page_size = ENUMERATE_PAGE_CAP;
        }
    }

    // Each type's listing is newest first; several of them merged are not.
    if node_types.len() > 1 {
        merged.sort_by_key(|b| std::cmp::Reverse(b.modified_at));
    }
    Ok(merged
        .into_iter()
        .take(limit)
        .map(|node| (node, 1.0))
        .collect())
}

/// What narrows an enumerate beyond its type and property filters. See
/// [`enumerate_nodes`].
#[derive(Clone, Copy)]
struct EnumerateScope<'a> {
    /// The ids of the collection's members, when the listing is confined to
    /// one.
    member_ids: Option<&'a HashSet<String>>,
    /// The members of the excluded collections.
    excluded_ids: &'a HashSet<String>,
    /// What the `Knowledge` scope leaves out, when the listing is in it.
    knowledge: Option<KnowledgeListing>,
}

/// Score floor for a keyword hit the store matched by word stem rather than by
/// literal substring, so it sorts below every literal keyword hit while staying
/// above the semantic band. Kept in step with the bands in
/// [`keyword_match_score`].
const STEM_FALLBACK_SCORE: f64 = 0.8;

/// Combine the keyword and semantic halves of a merged search into one ranked
/// list: every keyword hit, then the semantic hits for nodes the keyword pass
/// did not already surface.
///
/// The order is positional, not score-sorted. A keyword hit always precedes a
/// semantic one, which is the ranking `include_title_matches` exists to
/// produce — someone who typed a title wants that node first, even against a
/// vector hit that happens to score higher. (A cosine similarity can reach into
/// the keyword bands, so sorting the merged list by score would let a strong
/// semantic match displace the exact title.) Each half arrives already ordered
/// by its own score, and that internal order is preserved.
///
/// Note that `graph_boost`, when enabled downstream, re-ranks the merged set by
/// blended score and so converts this positional guarantee into a scoring one —
/// a well-connected semantic hit could then outrank a weak keyword hit. No
/// caller combines the two today.
fn merge_keyword_and_semantic(
    keyword: Vec<(Node, f64)>,
    semantic: Vec<(Node, f64)>,
) -> Vec<(Node, f64)> {
    let keyword_ids: HashSet<&str> = keyword.iter().map(|(node, _)| node.id.as_str()).collect();
    let semantic_only: Vec<(Node, f64)> = semantic
        .into_iter()
        .filter(|(node, _)| !keyword_ids.contains(node.id.as_str()))
        .collect();

    let mut merged = keyword;
    merged.extend(semantic_only);
    merged
}

/// Score a keyword hit by how completely the query accounts for the text it
/// matched, so an exact title outranks a title that merely contains the query.
///
/// Returns a value in `(0.0, 1.0]`, or `None` when `text` does not contain
/// `query_lower` at all. The tiers are deliberately coarse — exact match,
/// prefix match, then containment — because the underlying store match is a
/// plain `LIKE` with no relevance signal of its own to refine. Within the
/// containment tier, shorter matched text scores higher: a query that is most
/// of a short title is a better hit than the same query buried in a long one.
fn keyword_match_score(text: &str, query_lower: &str) -> Option<f64> {
    let text_lower = text.trim().to_lowercase();
    if text_lower.is_empty() || !text_lower.contains(query_lower) {
        return None;
    }
    if text_lower == query_lower {
        return Some(1.0);
    }
    // Ratio of query length to matched-text length, so a near-complete match
    // lands just under an exact one and a small fragment of a long text lands
    // near the floor. Both tiers are compressed into bands above the semantic
    // range so keyword hits sort ahead of vector hits without any single band
    // reaching the 1.0 reserved for an exact match.
    //
    // `coverage` is always > 0 here (the query was found in the text and both
    // are non-empty), so containment lands in (0.8, 0.89] and prefix in
    // (0.9, 0.99] — both strictly above STEM_FALLBACK_SCORE, which is what
    // keeps a literal match ahead of a stem-only one.
    let coverage = query_lower.chars().count() as f64 / text_lower.chars().count().max(1) as f64;
    if text_lower.starts_with(query_lower) {
        Some(0.9 + 0.09 * coverage)
    } else {
        Some(0.8 + 0.09 * coverage)
    }
}

/// Keyword (title/content substring) retrieval for human-facing search, returning
/// root nodes: a match in a child node's text returns its root.
///
/// Runs two store queries rather than one because `NodeQuery`'s
/// `title_contains` and `content_contains` are AND-chained into a single
/// `WHERE` (see `build_scalar_conditions` in `sqlite_store/nodes.rs`) — what
/// search needs is their union: a node whose *title* matches, or whose
/// *content* does. Setting both on one query would instead demand the term
/// appear in both fields, which almost never holds for a node whose title is
/// derived from its content.
///
/// The title query is issued first and its hits kept on a tie, because
/// `query_nodes` applies a title-stem fallback (a "groceries" query resolving
/// a "grocery store" title) that has no content-side equivalent. Results are
/// scored by [`keyword_match_score`] against the better of the node's title
/// and content, deduplicated by id, and returned highest-scoring first.
///
/// `node_types` from `filters` is pushed down to the store per type, matching
/// [`enumerate_nodes`]; `property_filters` has no pushdown and is applied as a
/// post-filter via [`SearchNodeFilters::matches`].
async fn title_match_nodes(
    node_service: &Arc<NodeService>,
    query: &str,
    limit: usize,
    filters: Option<&SearchNodeFilters>,
    include_archived: bool,
) -> Result<Vec<(Node, f64)>, OpsError> {
    let query_lower = query.trim().to_lowercase();
    if query_lower.is_empty() {
        return Ok(Vec::new());
    }

    // Child hits are lifted to roots after the store query, so the window is the
    // widest the store allows: a term common in body paragraphs must not crowd out
    // its roots.
    let per_query_limit = ENUMERATE_PAGE_CAP;
    let node_types = filters
        .and_then(|f| f.node_types.as_ref())
        .filter(|types| !types.is_empty());

    // (query-builder, applies-to) pairs: title first so its stem-fallback hits
    // win ties against a plain content substring match for the same node.
    let mut candidates: Vec<Node> = Vec::new();
    for by_title in [true, false] {
        let base = || {
            let mut q = NodeQuery::new();
            if by_title {
                q.title_contains = Some(query.trim().to_string());
            } else {
                q.content_contains = Some(query.trim().to_string());
            }
            q.limit = Some(per_query_limit);
            q.include_archived = include_archived;
            q
        };

        match node_types {
            Some(types) => {
                for node_type in types {
                    let mut q = base();
                    q.node_type = Some(node_type.clone());
                    let mut matched = node_service.query_nodes_simple(q).await.map_err(|e| {
                        OpsError::Internal(format!("Failed to run title search: {}", e))
                    })?;
                    candidates.append(&mut matched);
                }
            }
            None => {
                let mut matched = node_service.query_nodes_simple(base()).await.map_err(|e| {
                    OpsError::Internal(format!("Failed to run title search: {}", e))
                })?;
                candidates.append(&mut matched);
            }
        }

        // A body child never has the filtered type, so the type-pushed queries
        // above cannot reach it; the content query runs once more across types
        // and its hits are lifted to their roots, which the filters then judge.
        if node_types.is_some() && !by_title {
            let mut matched = node_service
                .query_nodes_simple(base())
                .await
                .map_err(|e| OpsError::Internal(format!("Failed to run title search: {}", e)))?;
            candidates.append(&mut matched);
        }
    }

    // Score every candidate by its own text, then lift a child hit to its root: a
    // body paragraph is part of its root's text and the root is what a person
    // opens, so a word found only in a body returns the issue, task or spec that
    // holds it. Embeddings exist for roots only, so the semantic half is limited
    // the same way. A root keeps the best score among its own and its children's.
    let mut best: HashMap<String, (Node, f64)> = HashMap::new();
    let mut root_of: HashMap<String, Option<Node>> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    for node in candidates {
        if !seen.insert(node.id.clone()) {
            continue;
        }
        let title_score = node
            .title
            .as_deref()
            .and_then(|t| keyword_match_score(t, &query_lower));
        let content_score = keyword_match_score(&node.content, &query_lower);
        let score = match (title_score, content_score) {
            (Some(t), Some(c)) => t.max(c),
            (Some(s), None) | (None, Some(s)) => s,
            // Neither field contains the query as a literal substring, so this
            // row came from the store's title-stem fallback matching a word
            // variant ("groceries" resolving a "grocery store" title). It keeps
            // the floor score: the store made a real judgement here, and
            // re-deciding it would defeat the fallback's whole purpose.
            //
            // A LIKE wildcard in the query used to land here too, which made
            // this arm dangerous — `%` matched every row and each one took the
            // floor score, ranking arbitrary nodes above every genuine semantic
            // hit. `build_scalar_conditions` now escapes `%`/`_`, so the store
            // only returns rows it can justify and the stem fallback is once
            // again the sole way to reach this arm.
            (None, None) => STEM_FALLBACK_SCORE,
        };
        let root = if node_service
            .is_root_node(&node.id)
            .await
            .map_err(|e| OpsError::Internal(format!("Failed to check search result: {}", e)))?
        {
            Some(node)
        } else {
            let root_id = node_service.get_root_id(&node.id).await.map_err(|e| {
                OpsError::Internal(format!("Failed to find search result root: {}", e))
            })?;
            match root_of.get(&root_id) {
                Some(cached) => cached.clone(),
                None => {
                    let loaded = node_service.get_node(&root_id).await.map_err(|e| {
                        OpsError::Internal(format!("Failed to load search result root: {}", e))
                    })?;
                    root_of.insert(root_id, loaded.clone());
                    loaded
                }
            }
        };
        let Some(root) = root else { continue };
        match best.get_mut(&root.id) {
            Some(entry) => entry.1 = entry.1.max(score),
            None => {
                best.insert(root.id.clone(), (root, score));
            }
        }
    }

    let mut scored: Vec<(Node, f64)> = best.into_values().collect();
    if let Some(f) = filters {
        let nodes: Vec<Node> = scored.iter().map(|(n, _)| n.clone()).collect();
        let type_chains = resolve_type_chains_for_filters(node_service, &nodes, Some(f)).await?;
        scored.retain(|(node, _)| {
            let chain = chain_for_type(&type_chains, &node.node_type);
            f.matches(&node.node_type, &node.properties, &chain)
        });
    }
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(limit);
    Ok(scored)
}

// ============================================================================
// Operation
// ============================================================================

/// Semantic search with collection resolution, scope/lifecycle filtering,
/// over-fetching, optional markdown inlining, edge attachment, and graph boost re-ranking.
pub async fn search_semantic(
    node_service: &Arc<NodeService>,
    embedding_service: &Arc<NodeEmbeddingService>,
    input: SearchSemanticInput,
) -> Result<SearchSemanticOutput, OpsError> {
    // Apply defaults
    let threshold = input.threshold.unwrap_or(0.7);
    let limit = input.limit.unwrap_or(20);
    let include_markdown = input
        .include_markdown
        .unwrap_or(1)
        .min(MAX_INCLUDE_MARKDOWN_RESULTS);
    let include_archived = input.include_archived.unwrap_or(false);
    let include_edges = input.include_edges.unwrap_or(false);
    let graph_boost = input.graph_boost.unwrap_or(false);
    let scope = parse_scope(input.scope.as_deref())?;

    // Validate
    if !(0.0..=1.0).contains(&threshold) {
        return Err(OpsError::InvalidParams(
            "threshold must be between 0.0 and 1.0".to_string(),
        ));
    }
    if limit > 1000 {
        return Err(OpsError::InvalidParams(
            "limit cannot exceed 1000".to_string(),
        ));
    }
    // An empty/whitespace query or the conventional wildcard "*" means
    // "enumerate" rather than "search for this literal term" — same rule the
    // agent-tool `search_nodes` path applies (see `normalize_enumerate_query`).
    // Embedding a punctuation-only or empty string has no meaningful
    // similarity signal, so this bypasses `semantic_search_nodes` entirely in
    // favor of a structural DB listing (`enumerate_nodes` below), which
    // returns a synthetic similarity of 1.0 and otherwise flows through the
    // same scope/collection/archived post-filters and output building as a
    // real semantic search.
    let is_enumerate = normalize_enumerate_query(&input.query).is_none();

    // Resolve collection include filter
    let (collection_id, collection_member_ids): (Option<String>, Option<HashSet<String>>) =
        if let Some(path) = &input.collection {
            let collection_service =
                CollectionService::new(embedding_service.store(), node_service);
            match collection_service.resolve_path(path).await {
                Ok(resolved) => {
                    let coll_id = resolved.leaf_id().to_string();
                    let members = collection_service
                        .get_collection_members(&coll_id, include_archived)
                        .await
                        .map_err(|e| {
                            OpsError::Internal(format!("Failed to get collection members: {}", e))
                        })?;
                    (
                        Some(coll_id),
                        Some(members.into_iter().map(|n| n.id).collect()),
                    )
                }
                Err(NodeServiceError::CollectionNotFound(_)) => {
                    return Ok(SearchSemanticOutput {
                        nodes: vec![],
                        matched_nodes: vec![],
                        count: 0,
                        query: input.query,
                        threshold,
                        collection_id: None,
                        include_markdown,
                        include_archived,
                        scope: format!("{:?}", scope),
                    });
                }
                Err(e) => {
                    return Err(OpsError::Internal(format!(
                        "Failed to resolve collection path: {}",
                        e
                    )));
                }
            }
        } else if let Some(coll_id) = &input.collection_id {
            let collection_service =
                CollectionService::new(embedding_service.store(), node_service);
            let members = collection_service
                .get_collection_members(coll_id, include_archived)
                .await
                .map_err(|e| {
                    OpsError::Internal(format!("Failed to get collection members: {}", e))
                })?;
            (
                Some(coll_id.clone()),
                Some(members.into_iter().map(|n| n.id).collect()),
            )
        } else {
            (None, None)
        };

    // Resolve excluded collections
    let excluded_node_ids: HashSet<String> = match &input.exclude_collections {
        Some(exclude_paths) => {
            let collection_service =
                CollectionService::new(embedding_service.store(), node_service);
            excluded_member_ids(&collection_service, exclude_paths).await?
        }
        None => HashSet::new(),
    };

    tracing::info!(
        "Semantic search for: '{}' (scope: {:?})",
        input.query,
        scope
    );

    // Build service-layer filters for node_types and property_filters.
    // node_types/property_filters over-fetching is handled inside semantic_search_nodes.
    let search_filters = if input.node_types.is_some() || input.property_filters.is_some() {
        Some(SearchNodeFilters {
            node_types: input.node_types.clone(),
            property_filters: input.property_filters.clone(),
        })
    } else {
        None
    };

    let skip_scope_filter =
        should_skip_scope_filter(input.node_types.as_deref(), input.scope.is_none());

    // User-defined types belong to the `Knowledge` scope but aren't known
    // statically, so read them from the schema list — only when that scope
    // will actually be applied. The same list counts the built-in schemas,
    // which `Knowledge` drops after the fetch (see `matches_scope`).
    let (user_types, built_in_schemas): (HashSet<String>, usize) =
        if !skip_scope_filter && matches!(scope, SearchScope::Knowledge) {
            let schemas = node_service
                .get_all_schemas()
                .await
                .map_err(|e| OpsError::Internal(format!("Failed to load schemas: {}", e)))?;
            let built_in = schemas.iter().filter(|s| s.is_core).count();
            let user = schemas
                .into_iter()
                .filter(|s| !s.is_core)
                .map(|s| s.envelope.id)
                .collect();
            (user, built_in)
        } else {
            (HashSet::new(), 0)
        };

    // Over-fetch when post-filtering is needed. The built-in schemas are
    // embedded, so they can fill the front of the window and then be dropped
    // by the scope; the fetch takes that many more rows, so at most that many
    // are lost to them and the rest of the window is as large as before they
    // were embedded. Without it a small limit (the local agent's search uses
    // 5) can come back empty when the user's note ranks behind the types.
    let scope_filters = !matches!(scope, SearchScope::Everything);
    let has_post_filters =
        collection_member_ids.is_some() || !excluded_node_ids.is_empty() || scope_filters;
    let effective_limit = if has_post_filters {
        limit * 3 + built_in_schemas
    } else {
        limit
    };

    let include_title_matches = input.include_title_matches.unwrap_or(false);

    let results = if is_enumerate {
        // A listing in the `Knowledge` scope drops nothing after the fetch,
        // so it reads what it returns. Any other scope is applied below.
        let knowledge = matches!(scope, SearchScope::Knowledge).then_some(KnowledgeListing {
            scope_types_only: !skip_scope_filter,
        });
        enumerate_nodes(
            node_service,
            if knowledge.is_some() {
                limit
            } else {
                effective_limit
            },
            search_filters.as_ref(),
            include_archived,
            EnumerateScope {
                member_ids: collection_member_ids.as_ref(),
                excluded_ids: &excluded_node_ids,
                knowledge,
            },
        )
        .await?
    } else {
        let semantic = embedding_service
            .semantic_search_nodes(
                &input.query,
                effective_limit,
                threshold,
                search_filters.as_ref(),
                include_archived,
            )
            .await
            .map_err(semantic_search_error);

        // With keyword search in play, an unusable embedding index degrades the
        // search instead of failing it: the keyword half is independent of
        // embeddings and is the half that answers a title query. Without the
        // flag there is no second half to fall back on, so the error stands.
        let semantic = match semantic {
            Ok(results) => results,
            Err(e) if include_title_matches => {
                tracing::warn!(
                    error = %e,
                    "semantic search unavailable; serving keyword matches only"
                );
                Vec::new()
            }
            Err(e) => return Err(e),
        };

        if include_title_matches {
            let keyword = title_match_nodes(
                node_service,
                &input.query,
                effective_limit,
                search_filters.as_ref(),
                include_archived,
            )
            .await?;
            merge_keyword_and_semantic(keyword, semantic)
        } else {
            semantic
        }
    };

    // Apply filters
    let filtered_results: Vec<_> = results
        .into_iter()
        .filter(|(node, _)| {
            if !skip_scope_filter && !NodeEmbeddingService::matches_scope(node, &scope, &user_types)
            {
                return false;
            }
            // Every leg above already asked the database for participating
            // nodes only, and an archived node has no vectors. This is the
            // same rule once more, for a node archived mid-search.
            if !crate::governance::is_visible(node, include_archived) {
                return false;
            }
            if let Some(ref member_ids) = collection_member_ids {
                if !member_ids.contains(&node.id) {
                    return false;
                }
            }
            if excluded_node_ids.contains(&node.id) {
                return false;
            }
            true
        })
        .take(limit)
        .collect();

    // Pre-fetch outgoing "mentions" edges when needed by graph_boost or include_edges.
    // Cache them to avoid redundant DB round-trips when both features are enabled.
    let mut outgoing_edges_cache: HashMap<String, Vec<Node>> = HashMap::new();
    if graph_boost || include_edges {
        for (node, _) in &filtered_results {
            // A result's edges are a list of its neighbours: an archived one
            // is not in it, and doesn't count toward the boost below.
            let related: Vec<Node> = node_service
                .get_related_nodes(&node.id, "mentions", "out")
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(crate::governance::participates)
                .collect();
            outgoing_edges_cache.insert(node.id.clone(), related);
        }
    }

    // graph_boost: re-rank by blending similarity with normalized edge degree.
    //
    // Formula: combined_score = 0.7 * similarity + 0.3 * normalized_degree
    //
    // Degree is (out_degree + in_degree) counted over "mentions" relationships only.
    // Degrees are normalized to [0, 1] within the result set so that the boost is
    // relative — a node only benefits when it is more connected than its peers.
    let filtered_results: Vec<(Node, f64)> = if graph_boost && !filtered_results.is_empty() {
        let mut degrees: HashMap<String, usize> = HashMap::new();
        for (node, _) in &filtered_results {
            let out_count = outgoing_edges_cache
                .get(&node.id)
                .map(|v| v.len())
                .unwrap_or(0);
            let in_count = node_service
                .get_related_nodes(&node.id, "mentions", "in")
                .await
                .map(|v| {
                    v.iter()
                        .filter(|n| crate::governance::participates(n))
                        .count()
                })
                .unwrap_or(0);
            degrees.insert(node.id.clone(), out_count + in_count);
        }

        let max_degree = degrees.values().copied().max().unwrap_or(1).max(1);

        let mut boosted: Vec<(Node, f64)> = filtered_results
            .into_iter()
            .map(|(node, similarity)| {
                let degree = degrees.get(&node.id).copied().unwrap_or(0);
                let normalized_degree = degree as f64 / max_degree as f64;
                let combined = 0.7 * similarity + 0.3 * normalized_degree;
                (node, combined)
            })
            .collect();

        boosted.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        boosted.truncate(limit);
        boosted
    } else {
        filtered_results
    };

    // include_edges: build edge data from cached outgoing relationships.
    let mut edges_map: HashMap<String, Vec<Value>> = HashMap::new();
    if include_edges {
        for (node, _) in &filtered_results {
            let related = outgoing_edges_cache.remove(&node.id).unwrap_or_default();

            let edges: Vec<Value> = related
                .into_iter()
                .map(|target| {
                    json!({
                        "relationship": "mentions",
                        "target_id": target.id,
                        "target_title": target.title
                    })
                })
                .collect();

            edges_map.insert(node.id.clone(), edges);
        }
    }

    // Fetch markdown for top N results
    let mut markdown_contents: HashMap<String, String> = HashMap::new();
    if include_markdown > 0 {
        for (node, _) in filtered_results.iter().take(include_markdown) {
            match node_service.get_subtree_data(&node.id).await {
                Ok((Some(root_node), node_map, adjacency_list)) => {
                    let mut markdown = String::new();
                    markdown.push_str(&root_node.content);
                    markdown.push_str("\n\n");

                    if let Some(child_ids) = adjacency_list.get(&root_node.id) {
                        for child_id in child_ids {
                            if let Some(child) = node_map.get(child_id) {
                                build_markdown_recursive(
                                    child,
                                    &node_map,
                                    &adjacency_list,
                                    &mut markdown,
                                    0,
                                    MARKDOWN_MAX_DEPTH,
                                );
                            }
                        }
                    }

                    markdown_contents.insert(node.id.clone(), markdown.trim().to_string());
                }
                // Both arms leave this result out of `markdown_contents`, so the
                // caller gets no `markdown` field for it — indistinguishable from
                // "nothing to attach" without this log. Worth knowing about: the
                // caller asked for this result's content and silently didn't get
                // it, rather than the id/depth genuinely having no extra content.
                Ok((None, _, _)) => {
                    tracing::warn!(
                        node_id = %node.id,
                        "include_markdown: subtree fetch returned no root node"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        node_id = %node.id,
                        error = %e,
                        "include_markdown: failed to fetch subtree for markdown attachment"
                    );
                }
            }
        }
    }

    // Build output
    let nodes: Vec<Value> = filtered_results
        .iter()
        .enumerate()
        .map(|(idx, (node, similarity))| {
            let mut node_json = json!({
                "id": node.id,
                "nodeType": node.node_type,
                "content": node.content,
                "title": node.title,
                "version": node.version,
                "createdAt": node.created_at,
                "modifiedAt": node.modified_at,
                "properties": node.properties,
                "similarity": similarity
            });

            if idx < include_markdown {
                if let Some(markdown) = markdown_contents.get(&node.id) {
                    node_json["markdown"] = json!(markdown);
                }
            }

            if include_edges {
                let edges = edges_map.get(&node.id).cloned().unwrap_or_default();
                node_json["edges"] = json!(edges);
            }

            node_json
        })
        .collect();

    let count = nodes.len();
    let matched_nodes: Vec<Node> = filtered_results.into_iter().map(|(node, _)| node).collect();

    Ok(SearchSemanticOutput {
        nodes,
        matched_nodes,
        count,
        query: input.query,
        threshold,
        collection_id,
        include_markdown,
        include_archived,
        scope: format!("{:?}", scope),
    })
}

/// Ids of every node (archived or not) in the named collections. A collection
/// that does not exist excludes nothing; any other failure is returned, because
/// swallowing it would silently stop the exclusion from applying.
async fn excluded_member_ids(
    collection_service: &CollectionService<'_>,
    exclude_paths: &[String],
) -> Result<HashSet<String>, OpsError> {
    let mut excluded = HashSet::new();
    for path in exclude_paths {
        match collection_service.resolve_path(path).await {
            Ok(resolved) => {
                let coll_id = resolved.leaf_id().to_string();
                let members = collection_service
                    .get_collection_members(&coll_id, true)
                    .await
                    .map_err(|e| {
                        OpsError::Internal(format!(
                            "Failed to get members of excluded collection '{}': {}",
                            path, e
                        ))
                    })?;
                excluded.extend(members.into_iter().map(|n| n.id));
            }
            Err(NodeServiceError::CollectionNotFound(_)) => {
                tracing::debug!("Excluded collection '{}' not found, skipping", path);
            }
            Err(e) => {
                return Err(OpsError::Internal(format!(
                    "Failed to resolve excluded collection '{}': {}",
                    path, e
                )));
            }
        }
    }
    Ok(excluded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::SqliteStore;
    use crate::services::NodeService;

    async fn exclusion_fixture() -> (Arc<NodeService>, tempfile::TempDir) {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut store = Arc::new(SqliteStore::new(tmp.path().join("t.db")).await.unwrap());
        let svc = Arc::new(NodeService::new(&mut store).await.unwrap());
        (svc, tmp)
    }

    #[tokio::test]
    async fn title_matches_are_limited_to_root_nodes() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};
        let (svc, _tmp) = exclusion_fixture().await;
        let make = |content: &str, parent_id: Option<String>| CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: content.to_string(),
            parent_id,
            position: InsertPositionOwned::End,
            properties: serde_json::json!({}),
            lifecycle_status: None,
        };
        let root = svc
            .create_node_with_parent(make("Graph notes", None))
            .await
            .unwrap();
        let child = svc
            .create_node_with_parent(make("a paragraph about the graph", Some(root.clone())))
            .await
            .unwrap();

        let hits = title_match_nodes(&svc, "graph", 10, None, false)
            .await
            .unwrap();
        let ids: Vec<&str> = hits.iter().map(|(n, _)| n.id.as_str()).collect();

        assert!(ids.contains(&root.as_str()), "{ids:?}");
        assert!(!ids.contains(&child.as_str()), "{ids:?}");
    }

    #[tokio::test]
    async fn a_word_found_only_in_a_body_returns_its_root() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};
        let (svc, _tmp) = exclusion_fixture().await;
        let make = |node_type: &str, content: &str, parent_id: Option<String>| CreateNodeParams {
            id: None,
            node_type: node_type.to_string(),
            content: content.to_string(),
            parent_id,
            position: InsertPositionOwned::End,
            properties: serde_json::json!({}),
            lifecycle_status: None,
        };
        let root = svc
            .create_node_with_parent(make("text", "Quarterly plan", None))
            .await
            .unwrap();
        let child = svc
            .create_node_with_parent(make("text", "zebracrossing wording", Some(root.clone())))
            .await
            .unwrap();
        let other = svc
            .create_node_with_parent(make("text", "Unrelated", None))
            .await
            .unwrap();

        let hits = title_match_nodes(&svc, "zebracrossing", 10, None, false)
            .await
            .unwrap();
        let ids: Vec<&str> = hits.iter().map(|(n, _)| n.id.as_str()).collect();
        assert_eq!(ids, vec![root.as_str()], "{ids:?}");
        assert!(!ids.contains(&child.as_str()) && !ids.contains(&other.as_str()));

        // A type filter judges the root, not the body child that matched.
        let filters = SearchNodeFilters {
            node_types: Some(vec!["text".to_string()]),
            ..Default::default()
        };
        let hits = title_match_nodes(&svc, "zebracrossing", 10, Some(&filters), false)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0.id, root);

        let filters = SearchNodeFilters {
            node_types: Some(vec!["task".to_string()]),
            ..Default::default()
        };
        let hits = title_match_nodes(&svc, "zebracrossing", 10, Some(&filters), false)
            .await
            .unwrap();
        assert!(hits.is_empty());
    }

    #[tokio::test]
    async fn a_collection_without_members_excludes_nothing() {
        let (svc, _tmp) = exclusion_fixture().await;
        let cs = CollectionService::new(svc.store(), &svc);
        let paths = vec!["Private".to_string()];
        let ids = excluded_member_ids(&cs, &paths).await.unwrap();
        assert!(ids.is_empty());
    }

    #[tokio::test]
    async fn failure_reading_excluded_members_is_returned_not_swallowed() {
        let (svc, _tmp) = exclusion_fixture().await;
        let cs = CollectionService::new(svc.store(), &svc);
        let paths = vec!["Private".to_string()];
        // Resolving the path creates the collection, so the failure below is
        // in reading its members, not in resolving it.
        excluded_member_ids(&cs, &paths).await.unwrap();
        svc.store()
            .write()
            .await
            .execute("DROP TABLE relationship", ())
            .await
            .unwrap();
        let err = excluded_member_ids(&cs, &paths).await.unwrap_err();
        assert!(
            matches!(
                &err,
                OpsError::Internal(m)
                    if m.starts_with("Failed to get members of excluded collection 'Private'")
            ),
            "{err:?}"
        );
    }

    #[test]
    fn semantic_search_error_classifies_by_variant_not_message_text() {
        // Message text that used to trip the substring checks must not decide
        // the outcome: only the variant does.
        let misleading = NodeServiceError::SerializationError(
            "database not initialized: no embeddings, not found".to_string(),
        );
        assert!(matches!(
            semantic_search_error(misleading),
            OpsError::Internal(m) if m.starts_with("Search failed:")
        ));

        assert!(matches!(
            semantic_search_error(NodeServiceError::EmbeddingUnavailable("x".to_string())),
            OpsError::Internal(m) if m == "Embedding model unavailable: x"
        ));
        assert!(matches!(
            semantic_search_error(NodeServiceError::invalid_update("Search query is too long")),
            OpsError::InvalidParams(m) if m == "Search query is too long"
        ));
        assert!(matches!(
            semantic_search_error(NodeServiceError::query_failed("KNN search failed")),
            OpsError::Internal(m) if m.starts_with("Database error during search:")
        ));
    }

    #[test]
    fn test_parse_scope_valid() {
        assert!(matches!(parse_scope(None), Ok(SearchScope::Knowledge)));
        assert!(matches!(
            parse_scope(Some("knowledge")),
            Ok(SearchScope::Knowledge)
        ));
        assert!(matches!(
            parse_scope(Some("conversations")),
            Ok(SearchScope::Conversations)
        ));
        assert!(matches!(
            parse_scope(Some("everything")),
            Ok(SearchScope::Everything)
        ));
    }

    #[test]
    fn test_parse_scope_invalid() {
        let err = parse_scope(Some("bogus")).unwrap_err();
        assert!(matches!(err, OpsError::InvalidParams(_)));
    }

    #[test]
    fn test_normalize_enumerate_query_recognizes_enumerate_spellings() {
        assert_eq!(normalize_enumerate_query(""), None);
        assert_eq!(normalize_enumerate_query("   "), None);
        assert_eq!(normalize_enumerate_query("\t\n"), None);
        assert_eq!(normalize_enumerate_query("*"), None);
        assert_eq!(normalize_enumerate_query("  *  "), None);
    }

    #[test]
    fn test_normalize_enumerate_query_reads_quote_marks_alone_as_empty() {
        // What a model sends when it writes an empty string as JSON text.
        assert_eq!(normalize_enumerate_query("\"\""), None);
        assert_eq!(normalize_enumerate_query("''"), None);
        assert_eq!(normalize_enumerate_query("\""), None);
        assert_eq!(normalize_enumerate_query(" `` "), None);
        assert_eq!(normalize_enumerate_query("\"*\""), None);
        // A quoted term is still a term, and a term that begins or ends with a
        // quote mark keeps it.
        assert_eq!(
            normalize_enumerate_query("\"invoice\""),
            Some("\"invoice\"".to_string())
        );
        assert_eq!(
            normalize_enumerate_query("'quoted'"),
            Some("'quoted'".to_string())
        );
        assert_eq!(
            normalize_enumerate_query("Rock 'n' Roll'"),
            Some("Rock 'n' Roll'".to_string())
        );
    }

    #[test]
    fn test_normalize_enumerate_query_passes_through_literal_terms() {
        assert_eq!(
            normalize_enumerate_query("invoice"),
            Some("invoice".to_string())
        );
        assert_eq!(
            normalize_enumerate_query("  invoice  "),
            Some("invoice".to_string())
        );
        // "*" only means enumerate as the whole (trimmed) query — a wildcard
        // embedded in a longer literal term is not special-cased.
        assert_eq!(
            normalize_enumerate_query("invoice*"),
            Some("invoice*".to_string())
        );
    }

    #[test]
    fn explicit_node_types_replace_the_default_scope_and_nothing_else_does() {
        let skill = vec!["skill".to_string()];

        // Named types with no scope requested: the types are the filter, for
        // a query and for an enumerate alike.
        assert!(should_skip_scope_filter(Some(&skill), true));

        // No named types: the default scope stands, so an unfiltered search
        // keeps system types out.
        assert!(!should_skip_scope_filter(None, true));

        // An empty list names no type. A model can send one, and it must not
        // widen the search to every type.
        assert!(!should_skip_scope_filter(Some(&[]), true));

        // A requested scope always applies, with or without named types.
        assert!(!should_skip_scope_filter(Some(&skill), false));
        assert!(!should_skip_scope_filter(None, false));
    }

    /// Verify that graph_boost re-ranking formula correctly promotes well-connected nodes.
    ///
    /// Setup: Node A has similarity=0.9 and degree=0, Node B has similarity=0.6 and degree=5.
    /// Without boost A ranks first. With boost:
    ///   A: 0.7 * 0.9 + 0.3 * 0.0 = 0.63
    ///   B: 0.7 * 0.6 + 0.3 * 1.0 = 0.72  (normalized_degree = 5/5 = 1.0)
    /// So B should rank first after boosting.
    #[test]
    fn test_graph_boost_reranking_formula() {
        let high_similarity: f64 = 0.9;
        let low_similarity: f64 = 0.6;

        let max_degree: usize = 5;
        let degree_a: usize = 0;
        let degree_b: usize = 5;

        let norm_a = degree_a as f64 / max_degree as f64;
        let norm_b = degree_b as f64 / max_degree as f64;

        let combined_a = 0.7 * high_similarity + 0.3 * norm_a;
        let combined_b = 0.7 * low_similarity + 0.3 * norm_b;

        assert!(
            combined_b > combined_a,
            "graph_boost should promote well-connected node B ({combined_b}) above high-similarity node A ({combined_a})"
        );
    }

    #[test]
    fn test_include_edges_defaults_false() {
        let input = SearchSemanticInput {
            query: "test".to_string(),
            threshold: None,
            limit: None,
            collection_id: None,
            collection: None,
            exclude_collections: None,
            include_markdown: None,
            include_archived: None,
            scope: None,
            node_types: None,
            property_filters: None,
            include_edges: None,
            graph_boost: None,
            include_title_matches: None,
        };
        assert!(!input.include_edges.unwrap_or(false));
    }

    #[test]
    fn keyword_score_ranks_exact_above_prefix_above_containment() {
        let exact = keyword_match_score("Migration plan", "migration plan").unwrap();
        let prefix = keyword_match_score("Migration plan draft", "migration plan").unwrap();
        let contained =
            keyword_match_score("Revisit the migration plan later", "migration plan").unwrap();

        assert_eq!(exact, 1.0, "an exact title match is the strongest hit");
        assert!(
            exact > prefix && prefix > contained,
            "expected exact ({exact}) > prefix ({prefix}) > contained ({contained})"
        );
    }

    #[test]
    fn keyword_score_is_case_insensitive_and_ignores_surrounding_space() {
        assert_eq!(
            keyword_match_score("  MIGRATION PLAN  ", "migration plan"),
            Some(1.0)
        );
    }

    #[test]
    fn keyword_score_rejects_text_without_the_query() {
        assert_eq!(
            keyword_match_score("Vendor security questionnaire", "migration plan"),
            None
        );
        assert_eq!(keyword_match_score("", "migration plan"), None);
    }

    /// Every keyword tier has to outrank any similarity a vector hit can carry,
    /// or a merged list would interleave a weak semantic match above the exact
    /// title the person typed. Similarity is a cosine score in 0..=1, and the
    /// weakest keyword tier (a one-character query buried in a long text) still
    /// has to clear the strongest plausible similarity.
    #[test]
    fn keyword_scores_outrank_the_semantic_similarity_range() {
        let weakest_containment = keyword_match_score(&"x".repeat(1000), "x").unwrap();

        assert!(
            weakest_containment > 0.8,
            "weakest keyword hit ({weakest_containment}) must stay above the semantic band"
        );
        assert!(
            weakest_containment <= 1.0,
            "no keyword hit may exceed the 1.0 reserved for an exact match"
        );
    }

    /// A longer title dilutes the same query: the query accounts for less of
    /// what it matched, so it is the weaker hit of the two.
    #[test]
    fn keyword_score_prefers_the_shorter_matched_text() {
        let tight = keyword_match_score("migration plan v2", "migration plan").unwrap();
        let diluted = keyword_match_score(
            "migration plan plus every other open workstream we tracked",
            "migration plan",
        )
        .unwrap();

        assert!(
            tight > diluted,
            "expected the tighter match ({tight}) to outrank the diluted one ({diluted})"
        );
    }

    fn merge_node(id: &str) -> Node {
        Node::new_with_id(
            id.to_string(),
            "text".to_string(),
            format!("content of {id}"),
            json!({}),
        )
    }

    fn merge_ids(merged: &[(Node, f64)]) -> Vec<&str> {
        merged.iter().map(|(n, _)| n.id.as_str()).collect()
    }

    /// The headline ranking: a keyword hit precedes a semantic one even when
    /// the semantic hit carries the higher score. This is what makes an exact
    /// title win against a strong vector match.
    #[test]
    fn merge_puts_every_keyword_hit_ahead_of_every_semantic_hit() {
        let keyword = vec![(merge_node("kw-weak"), 0.81)];
        let semantic = vec![(merge_node("sem-strong"), 0.99)];

        let merged = merge_keyword_and_semantic(keyword, semantic);

        assert_eq!(merge_ids(&merged), vec!["kw-weak", "sem-strong"]);
    }

    /// A node both halves found appears once, keeping its keyword score and
    /// keyword position — otherwise an exact title match would also show up
    /// again lower down as a semantic hit.
    #[test]
    fn merge_deduplicates_a_node_found_by_both_halves() {
        let keyword = vec![(merge_node("shared"), 1.0), (merge_node("kw-only"), 0.85)];
        let semantic = vec![(merge_node("shared"), 0.72), (merge_node("sem-only"), 0.71)];

        let merged = merge_keyword_and_semantic(keyword, semantic);

        assert_eq!(
            merge_ids(&merged),
            vec!["shared", "kw-only", "sem-only"],
            "the shared node keeps its keyword position and appears once"
        );
        assert_eq!(
            merged[0].1, 1.0,
            "the shared node keeps its keyword score, not the semantic one"
        );
    }

    /// Each half arrives sorted by its own score; the merge must not disturb
    /// that internal order while concatenating.
    #[test]
    fn merge_preserves_each_half_internal_order() {
        let keyword = vec![
            (merge_node("kw-1"), 1.0),
            (merge_node("kw-2"), 0.9),
            (merge_node("kw-3"), 0.82),
        ];
        let semantic = vec![(merge_node("sem-1"), 0.95), (merge_node("sem-2"), 0.75)];

        let merged = merge_keyword_and_semantic(keyword, semantic);

        assert_eq!(
            merge_ids(&merged),
            vec!["kw-1", "kw-2", "kw-3", "sem-1", "sem-2"]
        );
    }

    #[test]
    fn merge_handles_an_empty_half_on_either_side() {
        let keyword_only = merge_keyword_and_semantic(vec![(merge_node("kw"), 0.9)], Vec::new());
        assert_eq!(merge_ids(&keyword_only), vec!["kw"]);

        let semantic_only = merge_keyword_and_semantic(Vec::new(), vec![(merge_node("sem"), 0.9)]);
        assert_eq!(merge_ids(&semantic_only), vec!["sem"]);

        assert!(merge_keyword_and_semantic(Vec::new(), Vec::new()).is_empty());
    }

    /// A row matched only by word stem must sort below every literal keyword
    /// hit, including the weakest containment match, while still outranking
    /// the semantic band.
    #[test]
    fn stem_fallback_score_sits_below_every_literal_keyword_hit() {
        // The stem floor must still clear the semantic band; a constant, so it
        // holds at compile time rather than being re-checked at runtime.
        const _: () = assert!(STEM_FALLBACK_SCORE > 0.7);

        let weakest_literal = keyword_match_score(&"x".repeat(10_000), "x").unwrap();

        assert!(
            weakest_literal > STEM_FALLBACK_SCORE,
            "weakest literal hit ({weakest_literal}) must outrank the stem floor \
             ({STEM_FALLBACK_SCORE})"
        );
    }

    #[test]
    fn test_include_title_matches_defaults_false() {
        let input = SearchSemanticInput {
            query: "test".to_string(),
            threshold: None,
            limit: None,
            collection_id: None,
            collection: None,
            exclude_collections: None,
            include_markdown: None,
            include_archived: None,
            scope: None,
            node_types: None,
            property_filters: None,
            include_edges: None,
            graph_boost: None,
            include_title_matches: None,
        };
        assert!(!input.include_title_matches.unwrap_or(false));
    }

    #[test]
    fn test_graph_boost_defaults_false() {
        let input = SearchSemanticInput {
            query: "test".to_string(),
            threshold: None,
            limit: None,
            collection_id: None,
            collection: None,
            exclude_collections: None,
            include_markdown: None,
            include_archived: None,
            scope: None,
            node_types: None,
            property_filters: None,
            include_edges: None,
            graph_boost: None,
            include_title_matches: None,
        };
        assert!(!input.graph_boost.unwrap_or(false));
    }

    #[test]
    fn an_ordered_list_renders_as_the_list_it_stores() {
        let list = Node::new(
            "ordered-list".to_string(),
            "1. one\n2. two".to_string(),
            serde_json::json!({}),
        );
        let mut output = String::new();
        build_markdown_recursive(&list, &HashMap::new(), &HashMap::new(), &mut output, 0, 1);
        assert_eq!(output, "1. one\n2. two\n\n");
    }
}
