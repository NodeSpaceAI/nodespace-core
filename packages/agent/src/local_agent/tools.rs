//! Graph operation tools for the local agent.
//!
//! Implements [`AgentToolExecutor`] by wrapping `NodeService` and
//! `NodeEmbeddingService` methods as individual tools. Each tool validates its
//! arguments against a JSON schema, executes the corresponding service call, and
//! returns a compact, token-efficient result suitable for an 8k-context local model.

use crate::agent_types::{
    AgentToolExecutor, SkillCandidate, SkillRetrieval, ToolError, ToolResult,
};
use async_trait::async_trait;
use nodespace_core::agent_params::{SearchNodesParams, SearchSemanticParams};
use nodespace_core::behaviors::ToolOrigin;
use nodespace_core::models::conflict::{ConflictKind, ConflictStatus, Resolution};
use nodespace_core::models::{CoreNodeType, TaskStatus};
use nodespace_core::ops::{node_context_ops, node_ops, query_ops, rel_ops, search_ops, OpsError};
use nodespace_core::schema::handle_create_schema;
use nodespace_core::services::{NodeEmbeddingService, NodeService};
use nodespace_nlp_engine::{
    ChatInferenceEngine, ChatMessage, InferenceRequest, Role, StreamingChunk, ToolDefinition,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::RwLock;

/// The key under which `create_node` and `update_node` return the skills
/// closest to a skill they saved. The agent loop reads it to tell the user.
pub const SKILL_COMPARISON_KEY: &str = "skill_comparison";

/// Shared handle to the embedding service.
///
/// The embedding model loads in a background task after daemon startup, so the
/// service may be absent when the executor is built and appear later. Holding it
/// behind a shared `RwLock` (rather than a captured snapshot) lets the executor
/// read the *current* value on every call — it never gets wired with a stale or
/// `None` service once one becomes available, and there is no engine-swap step
/// to remember. The inner `Option` is `None` until the embedding model finishes
/// loading.
pub type SharedEmbeddingService = Arc<RwLock<Option<Arc<NodeEmbeddingService>>>>;

/// Handle to the chat inference engine, for tools that need to make their own
/// nested LLM call (e.g. `resolve_query`'s decomposition step).
///
/// Unlike [`SharedEmbeddingService`], this is NOT a live-updated shared lock —
/// the daemon rebuilds the whole `GraphToolExecutor` (and hands it a fresh
/// engine) on every model load/unload/switch in `replace_engine`, so there is
/// no "wire it once, update it later in place" scenario to support. `None`
/// only in tests that construct an executor with no engine at all.
///
/// `resolve_query`'s nested call only ever feeds its output into
/// `search_nodes`'s existing filter pipeline (validated property names,
/// parameterized `json_extract` values) — never executed as code — so
/// interpolating user/schema text into its prompt carries no injection risk
/// beyond what `search_nodes` itself already guards against.
pub type SharedChatInferenceEngine = Option<Arc<dyn ChatInferenceEngine>>;

// ---------------------------------------------------------------------------
// Agent-specific parameter structs
//
// These complement the shared search params (nodespace_core::agent_params)
// for tools whose wire format differs (e.g., agent uses "title"+"body"
// while the markdown library uses "content").
// ---------------------------------------------------------------------------

/// Parameters for the agent's create_node tool.
///
/// A parameter a model may send either as one string or as an array of them.
///
/// A tool schema saying "one or more collection paths" gets both shapes back
/// in practice — `"docs:rust"` for a single value and `["docs", "rust"]` for
/// several — and a struct that accepts only the array form turns the common
/// single-value case into a deserialization failure the model cannot see the
/// cause of.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StringOrList {
    One(String),
    Many(Vec<String>),
}

impl StringOrList {
    fn into_vec(self) -> Vec<String> {
        match self {
            StringOrList::One(s) => vec![s],
            StringOrList::Many(v) => v,
        }
    }

    /// The entries, trimmed and without empty ones. A single string is split
    /// where a person would: paragraphs at blank lines, items at line breaks.
    fn entries(self, split_on_blank_lines: bool) -> Vec<String> {
        let raw: Vec<String> = match self {
            StringOrList::Many(items) => items,
            StringOrList::One(text) if split_on_blank_lines => {
                text.split("\n\n").map(str::to_string).collect()
            }
            StringOrList::One(text) => text.lines().map(str::to_string).collect(),
        };
        raw.into_iter()
            .map(|entry| entry.trim().to_string())
            .filter(|entry| !entry.is_empty())
            .collect()
    }
}

/// The model passes `content` as the node text. `node_service` derives the
/// display title automatically — from `title_template`+`field_values` if the
/// schema defines one, or from `strip_markdown(content)` for root nodes
/// otherwise. The agent never sets or manipulates the title field.
///
/// The wire parameter is named `field_values`, not `properties` — the latter
/// collides with JSON Schema's own `properties` keyword while llama.cpp's
/// embedded Gemma-4 chat template walks the nested schema, silently deleting
/// the parameter (and its entire description) before the model ever sees it.
///
/// Deliberately NOT `deny_unknown_fields`: `exec_create_node` tolerates a model
/// that passes schema fields flat at the top level (instead of nested under
/// `field_values`) by pre-scanning the raw args for keys outside `content`/
/// `node_type`/`parent_id`/`field_values`/`collection` and promoting them into
/// `field_values` itself. Those same "unknown" keys must still deserialize
/// cleanly here, or that tolerance would break.
#[derive(Debug, Deserialize)]
struct AgentCreateNodeParams {
    #[serde(default)]
    pub content: Option<String>,
    pub node_type: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub field_values: Option<Value>,
    /// One or more collection paths. Accepts a bare string as well as an
    /// array — see [`StringOrList`].
    #[serde(default)]
    pub collection: Option<StringOrList>,
}

/// Parameters for the agent's update_node tool.
///
/// The wire parameter is named `field_values`, not `properties` — see
/// [`AgentCreateNodeParams`] for why.
///
/// Deliberately NOT `deny_unknown_fields` — same flat-schema-field tolerance
/// as [`AgentCreateNodeParams`], via `exec_update_node`'s own flat-extras scan.
#[derive(Debug, Deserialize)]
struct AgentUpdateNodeParams {
    #[serde(alias = "node_id")]
    pub id: String,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub field_values: Option<Value>,
    /// The version the caller read. The write is refused when the node has
    /// changed since.
    #[serde(default)]
    pub version: Option<i64>,
    /// Evaluate the update without making it: the result says whether a rule
    /// would reject it. Nothing is written.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the agent's get_node tool (includes optional format field)
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentGetNodeParams {
    #[serde(alias = "node_id")]
    pub id: String,
    #[serde(default)]
    pub format: Option<String>,
    /// Add the comments on the node and on every node under it, each with
    /// its replies, to the read.
    #[serde(default)]
    pub comments: bool,
}

/// Parameters for the create_relationship tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRelationshipParams {
    pub from_id: String,
    pub to_id: String,
    // `relation_type` was, for a time, what the seeded skill guidance
    // actually taught the model to send here -- three separate call sites
    // instructed `relation_type=...` while this struct required
    // `relationship_type`, so a model that trusted the guidance it was just
    // shown got rejected outright. The guidance text is now corrected, but
    // this alias stays as a defensive backstop the same way `node_id` below
    // backstops `id` -- a model can drift back toward the more common
    // general-knowledge-graph term regardless of what the guidance says.
    #[serde(alias = "relation_type")]
    pub relationship_type: String,
    /// The link's own attributes, such as a skill link's `offered` mark. A
    /// map, so a scalar or a list is refused before the store sees it.
    #[serde(default)]
    pub edge_data: Option<serde_json::Map<String, Value>>,
}

/// Parameters for the update_relationship tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateRelationshipParams {
    pub from_id: String,
    pub to_id: String,
    // The alias `create_relationship` takes, for the same reason.
    #[serde(alias = "relation_type")]
    pub relationship_type: String,
    /// Only the keys given change, and a `null` removes its key: no agent
    /// tool shows a link's attributes, so a whole replacement would erase
    /// ones the model never saw, such as a child's `order`.
    pub edge_data: serde_json::Map<String, Value>,
}

/// Parameters for the get_related_nodes tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetRelatedNodesParams {
    #[serde(alias = "node_id")]
    pub id: String,
    #[serde(default, alias = "relation_type")]
    pub relationship_type: Option<String>,
    #[serde(default)]
    pub direction: Option<String>,
}

/// Parameters for the resolve_query tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolveQueryParams {
    /// The user's natural-language request, verbatim (e.g. "The auth one is ready for review now").
    pub request: String,
    /// The target node type to resolve the request against (e.g. "ticket").
    pub node_type: String,
}

/// Parameters for the search_skills tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchSkillsParams {
    pub query: String,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Parameters for the update_task_status tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateTaskStatusParams {
    #[serde(alias = "node_id")]
    pub id: String,
    pub status: String,
    /// The version the caller read. The write is refused when the task has
    /// changed since.
    #[serde(default)]
    pub version: Option<i64>,
}

/// Parameters for the request_input tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestInputParams {
    /// The question, specific enough to answer without a conversation.
    #[serde(alias = "content", alias = "title")]
    pub question: String,
    /// The person who owes the answer: their id, or their full name.
    #[serde(
        alias = "owner",
        alias = "owner_id",
        alias = "person_id",
        alias = "waiting_on_id"
    )]
    pub waiting_on: String,
    /// The stalled task or issue that cannot go on until the answer: its id, or
    /// its exact title.
    #[serde(
        alias = "stopped_task",
        alias = "stopped_task_id",
        alias = "task_id",
        alias = "blocked_task_id"
    )]
    pub task: String,
}

/// Parameters for the create_task tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateTaskParams {
    /// What will exist when the work is done.
    #[serde(alias = "content", alias = "name")]
    pub title: String,
    /// The brief, one entry per paragraph.
    #[serde(alias = "description", alias = "paragraphs")]
    pub brief: StringOrList,
    /// The checklist, one testable condition per entry.
    #[serde(
        alias = "checklist_items",
        alias = "checkboxes",
        alias = "acceptance_criteria"
    )]
    pub checklist: StringOrList,
    /// The project the task belongs to: its id, or its exact title.
    #[serde(default, alias = "project_id")]
    pub project: Option<String>,
    /// `task` (the default), or `issue` for a change to code.
    #[serde(default, alias = "type")]
    pub node_type: Option<String>,
}

/// Parameters for the delete_node tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteNodeParams {
    #[serde(alias = "node_id")]
    pub id: String,
}

/// Parameters for the add_comment tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AddCommentParams {
    /// The node the comment is on.
    #[serde(alias = "id")]
    pub node_id: String,
    pub content: String,
    /// The part of the node's text the comment is on; absent for the whole
    /// node.
    #[serde(default)]
    pub quote: Option<String>,
}

/// Parameters for the reply_to_comment tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyToCommentParams {
    #[serde(alias = "id")]
    pub comment_id: String,
    pub content: String,
}

/// Parameters for the edit_comment tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditCommentParams {
    /// A comment or a reply.
    #[serde(alias = "comment_id")]
    pub id: String,
    pub content: String,
    /// The version the edit applies to; the current one when absent.
    #[serde(default)]
    pub version: Option<i64>,
}

/// Parameters for the delete_comment tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteCommentParams {
    /// A comment or a reply.
    #[serde(alias = "comment_id")]
    pub id: String,
}

/// Parameters for the list_conflicts tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListConflictsParams {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    /// When set, list only conflicts naming this node as a participant
    /// (mirrors `conflicts_for_node`); `status`/`kind`/`limit` are ignored.
    #[serde(default, alias = "node_id")]
    pub node: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for the get_conflict tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetConflictParams {
    pub conflict_id: String,
}

/// Parameters for the get_workflow_state tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetWorkflowStateParams {
    pub node_id: String,
}

/// Parameters for the get_play tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetPlayParams {
    pub id: String,
}

/// Parameters for the run_query tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunQueryParams {
    pub query: String,
    #[serde(default)]
    pub filters: Vec<query_ops::AgentFilterItem>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub with_context: bool,
    /// How each item's body is read with `with_context`, as get_node_context
    /// takes them.
    #[serde(default)]
    pub depth: Option<u64>,
    #[serde(default)]
    pub no_children: bool,
    #[serde(default)]
    pub format: Option<String>,
}

/// Parameters for the get_node_context tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetNodeContextParams {
    #[serde(alias = "node_id")]
    pub id: String,
    #[serde(default)]
    pub paths: Vec<nodespace_core::services::RelationshipPath>,
    #[serde(default)]
    pub version_only: bool,
    #[serde(default)]
    pub depth: Option<u64>,
    #[serde(default)]
    pub no_children: bool,
    #[serde(default)]
    pub format: Option<String>,
}

/// The form a context read returns a node's body in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyFormat {
    /// The node and its body as markdown, each node's id and version in an
    /// HTML comment above it.
    Markdown,
    /// The body as nested nodes under `children`.
    Json,
}

/// How a context read returns a node's body: how many levels, and in what
/// form. A depth of 0 leaves the body out.
#[derive(Debug, Clone, Copy)]
struct BodyRead {
    depth: usize,
    format: BodyFormat,
}

impl BodyRead {
    /// The body read `depth`, `no_children` and `format` ask for, as
    /// `nodespace node get` reads them from `--depth`, `--no-children` and
    /// `--format`; a refusal is the message the model reads.
    fn from_args(
        depth: Option<u64>,
        no_children: bool,
        format: Option<&str>,
    ) -> Result<Self, String> {
        let max = node_context_ops::MAX_BODY_DEPTH;
        let depth = match (depth, no_children) {
            (Some(_), true) => {
                return Err("'depth' and 'no_children' cannot both be given: \
                            'no_children' leaves the body out."
                    .to_string())
            }
            (None, true) => 0,
            (None, false) => node_context_ops::DEFAULT_BODY_DEPTH,
            (Some(depth), false) => match usize::try_from(depth) {
                Ok(depth) if (1..=max).contains(&depth) => depth,
                _ => {
                    return Err(format!(
                        "'depth' is {depth}; it takes 1 to {max}. To leave the body out, \
                         set 'no_children' instead."
                    ))
                }
            },
        };
        let format = match format {
            None | Some("markdown") => BodyFormat::Markdown,
            Some("json") => BodyFormat::Json,
            Some(other) => {
                return Err(format!(
                    "'format' is \"{other}\"; it takes \"markdown\" or \"json\"."
                ))
            }
        };
        Ok(Self { depth, format })
    }
}

/// Parameters for the delete_relationship tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteRelationshipParams {
    pub from_id: String,
    pub to_id: String,
    // The alias `create_relationship` takes, for the same reason.
    #[serde(alias = "relation_type")]
    pub relationship_type: String,
}

/// Parameters for the dismiss_conflict tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DismissConflictParams {
    pub conflict_id: String,
}

/// Parameters for the adopt_existing_conflict tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AdoptExistingConflictParams {
    pub conflict_id: String,
    /// The node id to keep; the conflict's other participant is the one
    /// being set aside.
    pub keep: String,
}

/// Parameters for the merge_conflict tool
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MergeConflictParams {
    pub survivor_id: String,
    pub loser_id: String,
    /// The open conflict record this merge resolves, closed as resolved in
    /// the same transaction. Optional — a merge can also be performed
    /// without an associated conflict record.
    #[serde(default)]
    pub conflict_id: Option<String>,
}

/// Maximum characters for node body in full node results.
const BODY_TRUNCATE_FULL: usize = 2000;

/// Maximum characters of a record read whole as markdown (`get_node` with
/// format "markdown"): the record and its subtree. A spec or a plan carries
/// its sections as nodes beneath it, and a procedure reads them here, so the
/// cut is set well past a realistic document and not at the search-result
/// limit, which would drop the last sections and the criteria.
const NODE_MARKDOWN_TRUNCATE: usize = 16_000;

/// The most characters of body one `run_query` with context returns across
/// its items. Each item's body is read whole up to [`NODE_MARKDOWN_TRUNCATE`],
/// and fifty of them would fill a local model's context many times over, so
/// the bodies after this are left out and the result says so.
const RUN_QUERY_BODY_BUDGET: usize = 2 * NODE_MARKDOWN_TRUNCATE;

/// How many of the definitions that name a schema's fields a schema read
/// lists. The rest are counted, so a type used everywhere does not fill the
/// window with its references.
const FIELD_REFERENCES_SHOWN: usize = 30;

/// Maximum characters for node body in list/summary results.
const BODY_TRUNCATE_SUMMARY: usize = 500;

/// Default search result limit.
pub(crate) const DEFAULT_SEARCH_LIMIT: usize = 50;

/// Default semantic search result limit.
const DEFAULT_SEMANTIC_LIMIT: usize = 5;

/// The types a node search never returns: a conversation with an agent, and
/// through the type registry every type extending it.
const CONVERSATION_TYPES: &[nodespace_core::models::CoreNodeType] =
    &[nodespace_core::models::CoreNodeType::AiChat];

/// Whether `node_type` is a conversation with an agent, or a subtype of one.
///
/// Resolved through the type registry, so a chat subtype is a conversation
/// too.
async fn is_conversation_type(
    ns: &NodeService,
    node_type: &str,
    tool_name: &str,
) -> Result<bool, ToolError> {
    for conversation in CONVERSATION_TYPES {
        let is_one = ns
            .type_is_a(node_type, *conversation)
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("{tool_name}: {e}")))?;
        if is_one {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Refuses a write of a conversation record: a chat, or one of its messages
/// (which includes a confirmation card). NodeSpace writes those; an agent tool
/// that could write one could forge a question and its answer.
async fn refuse_conversation_record(
    ns: &NodeService,
    node_type: &str,
    tool_name: &str,
) -> Result<(), ToolError> {
    // A message, or a subtype of one (it does not render as a card, but nothing an
    // agent writes should be a conversation record).
    let is_message = ns
        .type_is_a(
            node_type,
            nodespace_core::models::CoreNodeType::AiChatMessage,
        )
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("{tool_name}: {e}")))?;
    if is_message || is_conversation_type(ns, node_type, tool_name).await? {
        return Err(ToolError::InvalidArguments {
            tool: tool_name.to_string(),
            reason: "conversation records (chats and their messages) are written by NodeSpace, \
                     not by an agent tool"
                .to_string(),
        });
    }
    Ok(())
}

/// Minimum similarity threshold for semantic search.
const SEMANTIC_THRESHOLD: f32 = 0.3;

/// Max candidates `resolve_query` fetches to discriminate zero/one/many
/// matches. Small — this exists to tell "unique" from "ambiguous" from
/// "not found", not to page through a large result set (the model would
/// call `search_nodes` directly for that).
const RESOLVE_QUERY_MATCH_LIMIT: usize = 10;

/// Extract the first balanced `{...}` JSON object from arbitrary text.
///
/// Small local models sometimes wrap a requested JSON-only response in prose
/// or a markdown code fence despite instructions not to. Scans for the first
/// `{`, then tracks brace depth (ignoring braces inside string literals) to
/// find its matching close, rather than requiring the whole response to be
/// bare JSON.
///
/// `pub` so the decomposition measurement harness
/// (`tests/it/live_resolve_query_decomposition_shapes.rs`) can classify raw model
/// output through the *same* extraction production uses. That harness exists to
/// describe production's behavior, which it can only do by sharing this code —
/// a re-implementation there would be a second thing to keep in step, and the
/// measurement would quietly start describing the copy instead.
pub fn extract_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[start..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Quote bare `YYYY-MM-DD` date literals in the decomposition sub-call's raw
/// output so the object parses as JSON.
///
/// The malformation, measured (33 decompositions over the corpus in
/// `tests/it/live_resolve_query_decomposition_shapes.rs`, 3/3 reps identical on
/// the request that triggers it):
///
/// ```text
/// {"query": "", "filters": [{"operator":"lt","property":"due_date","value":2026-08-19}]}
/// ```
///
/// `value` is an unquoted date. `serde_json` reads `2026` as a number and then
/// fails on `-08-19`, so the **whole** object is rejected — not just that
/// filter. `exec_resolve_query` then falls back to an empty resolution and the
/// search degrades to a bare type listing, which is how a request that should
/// resolve to one node comes back as `multiple_matches` over every node of the
/// type. That is worse than the dropped-filter case the surrounding code
/// already guards, and invisible in exactly the same way.
///
/// The decomposition prompt provokes it directly: it instructs the model to
/// resolve a relative date to "a concrete YYYY-MM-DD value", and `YYYY-MM-DD`
/// written literally, unquoted, is what came back.
///
/// This repairs the raw **text**, before parsing, because that is the only
/// place it can be repaired. The four argument repairs in `agent_loop` — and
/// `coerce_filter_value_to_field_type` below — all operate on an already-parsed
/// `Value`, and there is nothing parsed here to hand them. Routing this output
/// through `repair_parsed_tool_arguments` would not catch it either, for the
/// same reason.
///
/// Safe because the shape is not expressible as valid JSON under any reading: a
/// bare `2026-08-19` is never a legal JSON value, so no legitimate document is
/// rewritten, and the only possible intent behind those characters is the date
/// string. The scan skips string literals so a date already correctly quoted
/// (the overwhelmingly common case) is left exactly as sent, and a date
/// appearing *inside* a quoted value — `"query": "due 2026-08-19"` — is not
/// touched.
///
/// Deliberately not generalized to other unquoted scalars. A bare word could be
/// a typo'd `true`, an enum member, or a malformed number, and guessing between
/// those is interpretation rather than repair. `YYYY-MM-DD` is unambiguous, and
/// it is the one shape this path was measured to produce.
fn quote_bare_date_literals(text: &str) -> Cow<'_, str> {
    /// A bare date runs `dddd-dd-dd` and must not be adjacent to characters
    /// that would make it part of a larger token (a quoted string, or a
    /// longer bare word the caller has no reading for).
    fn is_bare_date(bytes: &[u8], start: usize) -> bool {
        const LEN: usize = 10; // YYYY-MM-DD
        if start + LEN > bytes.len() {
            return false;
        }
        let shape_ok = bytes[start..start + LEN].iter().enumerate().all(|(i, &b)| {
            if matches!(i, 4 | 7) {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        });
        if !shape_ok {
            return false;
        }
        // Reject a longer run — `2026-08-19-01` is not a date this can claim.
        let next_ok = bytes
            .get(start + LEN)
            .is_none_or(|&b| !b.is_ascii_alphanumeric() && b != b'-' && b != b'.');
        // Reject a digit immediately before, so a longer numeric token is not
        // sliced apart mid-way.
        let prev_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        next_ok && prev_ok
    }

    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0usize;
    let mut copied_to = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b.is_ascii_digit() && is_bare_date(bytes, i) {
            let buf = out.get_or_insert_with(String::new);
            buf.push_str(&text[copied_to..i]);
            buf.push('"');
            buf.push_str(&text[i..i + 10]);
            buf.push('"');
            i += 10;
            copied_to = i;
            continue;
        }
        i += 1;
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied_to..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(text),
    }
}

/// Render a `resolve_query` decomposition field line with an explicit
/// JSON-encoding hint appended to its declared type.
///
/// `EntityFieldDescriptor::render_shape()` alone (`name: type`) names the
/// target field's type but never constrains *how* the model should encode a
/// value it maps onto that field — a small model reading digits out of
/// prose readily emits `"2400"` (a JSON string) instead of `2400` (a JSON
/// number) for a field declared `number`, and the same drift is plausible in
/// the opposite direction for `text`/`enum` fields fed a numeric-looking
/// value. SQLite's `json_extract` preserves the stored value's real type, so
/// a type-mismatched equality filter compares unequal — silently
/// indistinguishable from "no such node" to the caller. This is the
/// "cheaper to try first" fix: state the expected encoding
/// directly in the prompt rather than adding another
/// `coerce_filter_value_to_field_type` arm each time a new type is caught
/// live.
///
/// Deliberately local to `exec_resolve_query` rather than added to
/// `render_shape()` itself: that method also renders the `RELEVANT ENTITY
/// TYPES` block shown to the primary agent for `create_node`/`search_nodes`
/// guidance, which is out of scope here and validated by its own
/// tests — widening it without measuring those call sites risks the same
/// bystander-regression pattern this project has hit before.
fn render_resolve_query_field_line(
    field: &nodespace_core::ops::entity_types_block::EntityFieldDescriptor,
) -> String {
    let shape = field.render_shape();
    let hint = match field.field_type.as_str() {
        "number" => " (JSON number, not string)",
        "boolean" => " (JSON boolean `true`/`false`, not string)",
        "text" | "enum" => " (JSON string, even if the value looks numeric)",
        _ => "",
    };
    format!("- {shape}{hint}")
}

/// Coerce a `resolve_query` filter's value to match its target field's
/// declared schema type when the decomposition model emitted the wrong JSON
/// type for it.
///
/// The decomposition call in `exec_resolve_query` asks the model to map a
/// natural-language value (e.g. "2400") onto a typed field, but nothing
/// constrains *how* it encodes that value in JSON — a small model reading
/// digits out of prose readily emits `"2400"` (a JSON string) instead of
/// `2400` (a JSON number) despite the field being declared `number`, and the
/// same drift happens for `boolean` fields (`"true"` instead of `true`).
/// SQLite's `json_extract` preserves the stored value's real type, so a
/// quoted-string filter compared against a stored number or boolean silently
/// matches nothing — indistinguishable from "no such node" to the caller.
/// Only `number`/`boolean` need this: `text`/`enum` fields are already
/// strings, and `date` filters arrive as `YYYY-MM-DD` strings by
/// construction (see the decomposition prompt).
///
/// This remains as defense in depth alongside the prompt-level JSON-encoding
/// hint (`render_resolve_query_field_line`): the hint reduces
/// how often the model emits the wrong JSON type, but does not guarantee it
/// — a live model can still drift, and this coercion is what catches it
/// when it does.
fn coerce_filter_value_to_field_type(
    mut item: query_ops::AgentFilterItem,
    schema: Option<&nodespace_core::models::SchemaNode>,
) -> query_ops::AgentFilterItem {
    let Some(property) = item.property.as_deref() else {
        return item;
    };
    let Some(field) = schema.and_then(|s| s.get_field(property)) else {
        return item;
    };
    let Some(Value::String(s)) = &item.value else {
        return item;
    };
    match field.field_type.as_str() {
        "number" => {
            if let Some(num) = s.parse::<f64>().ok().and_then(serde_json::Number::from_f64) {
                item.value = Some(Value::Number(num));
            }
        }
        "boolean" => {
            if let Ok(b) = s.parse::<bool>() {
                item.value = Some(Value::Bool(b));
            }
        }
        _ => {}
    }
    item
}

/// The top-level keys of `args` that are not one of the tool's own `known`
/// parameters. `create_node` / `update_node` promote these into
/// `field_values`, tolerating models that pass schema fields flat.
fn unknown_top_level_keys(args: &Value, known: &[&str]) -> serde_json::Map<String, Value> {
    args.as_object()
        .map(|obj| {
            obj.iter()
                .filter(|(k, _)| !known.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// Truncate a string to `max_chars`, appending `[truncated]` if truncated.
fn truncate(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        None => s.to_string(),
        Some((end, _)) => format!("{}[truncated]", &s[..end]),
    }
}

/// Build an error `ToolResult` from a string message.
fn error_result(tool_call_id: &str, name: &str, message: &str) -> ToolResult {
    ToolResult {
        tool_call_id: tool_call_id.to_string(),
        name: name.to_string(),
        result: json!({ "error": message }),
        is_error: true,
    }
}

/// Convert an OpsError to a ToolError.
fn ops_error_to_tool(e: OpsError, tool_name: &str) -> ToolError {
    // A write aimed at a node that does not exist is the model's to resolve
    // (search, then retry) or the user's to answer; a typed error lets the
    // loop tell it from a store failure.
    if let OpsError::NotFound { id } = &e {
        if is_write_tool(tool_name) {
            return ToolError::UnresolvedId {
                tool: tool_name.to_string(),
                id: id.clone(),
            };
        }
    }
    // A write that named a version the node has moved past (ADR-094 §6). The
    // message says what to do next, because retrying the same call with the
    // new version would overwrite a change the caller has not read.
    if let OpsError::VersionConflict {
        node_id,
        expected,
        actual,
        ..
    } = &e
    {
        // A comment's version is read from the node it is on, the way the
        // comment skill teaches, so the advice names that read.
        let reread = if Tool::from_name(tool_name) == Some(Tool::EditComment) {
            "Read the comments again with get_node and comments=true on the node it is on"
        } else {
            "Call get_node_context on it again"
        };
        return ToolError::ExecutionFailed(format!(
            "{tool_name} was refused: node {node_id} has changed since it was read (version \
             {expected} was given, it is now at version {actual}). Nothing was written. \
             {reread} before deciding what to do."
        ));
    }
    ToolError::ExecutionFailed(format!("{} failed: {}", tool_name, e))
}

/// Build a success `ToolResult`.
fn ok_result(tool_call_id: &str, name: &str, data: Value) -> ToolResult {
    ToolResult {
        tool_call_id: tool_call_id.to_string(),
        name: name.to_string(),
        result: data,
        is_error: false,
    }
}

/// A play as the play tools report it, beside the fields it was built from:
/// its rules in the shape `update_play` takes, its switch, and the engine's
/// suspension when there is one.
///
/// A play whose stored fields do not all decode is one the engine suspends,
/// and the one an agent is most likely asked to repair. It is reported with
/// the fields that do decode and `decode_error` saying what is wrong. Rules
/// that do not decode are handed over as stored, under `stored_rules`, and
/// never as an empty `rules`: that would say the play has none, and a write
/// built on it would delete them.
fn play_value(node: &nodespace_core::models::Node) -> (nodespace_core::models::PlayFields, Value) {
    use nodespace_core::models::PlayFields;
    let (fields, decode_error) = match PlayFields::from_properties(&node.properties) {
        Ok(fields) => (fields, None),
        Err(e) => (
            PlayFields::readable_from_properties(&node.properties),
            Some(e.to_string()),
        ),
    };
    let mut play = json!({
        "id": node_uri(&node.id),
        "title": node.content,
        "enabled": fields.enabled,
    });
    let stored_rules =
        PlayFields::stored_field(&node.properties, nodespace_core::models::PLAY_RULES_FIELD);
    match stored_rules {
        // The readable fields hold no rule the store does: they did not decode.
        Some(stored) if decode_error.is_some() && fields.rules.is_empty() => {
            play["stored_rules"] = stored.clone();
        }
        _ => play["rules"] = json!(fields.rules),
    }
    if let Some(description) = &fields.description {
        play["description"] = json!(description);
    }
    if let Some(at) = &fields.suspended_at {
        play["suspended"] = json!({
            "reason": fields.suspended_reason,
            "message": fields.suspended_message,
            "at": at,
        });
    }
    if let Some(error) = decode_error {
        play["decode_error"] = json!(error);
    }
    (fields, play)
}

/// A skill as `skill_ops` returns it, as the candidate routing judges.
fn skill_candidate_from(s: &serde_json::Value) -> SkillCandidate {
    let text = |key: &str| {
        s.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    SkillCandidate {
        id: text("id"),
        name: text("name"),
        use_for: text("use_for"),
        score: s.get("confidence").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32,
        tools: s
            .get("tools")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        instructions: text("instructions"),
        schema_metadata: s
            .get("schema_metadata")
            .cloned()
            .unwrap_or_else(|| serde_json::json!([])),
        schemas_linked: s
            .get("schemas_linked")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        role: s
            .get("role")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        pinned: false,
    }
}

/// The skills among `ids` as pinned routing candidates (ADR-090 §5), in the
/// order of `ids`: each with its instructions and the schemas it links to,
/// and no score. An id that names no participating skill is left out, so the
/// ids of the result are the skills among `ids`.
pub async fn pinned_skill_candidates(
    node_service: &NodeService,
    ids: &[String],
) -> Result<Vec<SkillCandidate>, nodespace_core::ops::OpsError> {
    let skills = nodespace_core::ops::skill_ops::skills_by_id(node_service, ids).await?;
    Ok(skills
        .iter()
        .map(|skill| SkillCandidate {
            pinned: true,
            ..skill_candidate_from(skill)
        })
        .collect())
}

/// The text of one checklist item, without a list marker or checkbox a model
/// wrote in front of it: one `-`, `*` or `+` followed by whitespace, then one
/// optional `[ ]`, `[x]` or `[X]`. Emphasis (`**bold**`) and a leading sign
/// (`-1 rejected`) are text and stay.
fn checklist_item_text(item: &str) -> &str {
    let mut rest = item.trim();
    for marker in ['-', '*', '+'] {
        if let Some(after) = rest.strip_prefix(marker) {
            if after.is_empty() || after.starts_with(char::is_whitespace) {
                rest = after.trim_start();
                break;
            }
        }
    }
    for checkbox in ["[ ]", "[x]", "[X]"] {
        if let Some(after) = rest.strip_prefix(checkbox) {
            rest = after.trim_start();
            break;
        }
    }
    rest.trim()
}

/// Prefix a bare node ID with `nodespace://` so the model sees the URI format
/// it should use when referencing nodes in responses.
pub(crate) fn node_uri(id: &str) -> String {
    if id.is_empty() || id.starts_with("nodespace://") {
        id.to_string()
    } else {
        format!("nodespace://{id}")
    }
}

/// Strip the `nodespace://` prefix from a node ID supplied by the model.
/// The model is instructed to use `nodespace://uuid` URIs, so incoming
/// tool arguments may carry the prefix — strip it before hitting the DB.
fn strip_node_uri(id: &str) -> &str {
    id.strip_prefix("nodespace://").unwrap_or(id)
}

/// A node id as the model wrote it into an argument: the id itself, with a
/// `nodespace://` prefix or prose around it removed (`"Plan the offsite task ID
/// (409f9787-…)"`, which a small model writes when it copies a label and its
/// id together from the entities it was shown).
///
/// The prose is dropped only when it holds exactly one UUID, so the id read is
/// the one written. Anything else is returned as written: an id that is no
/// UUID (a date's, the settings singleton's), and text naming two nodes, where
/// either could be meant.
fn node_id_arg(id: &str) -> String {
    const UUID_LEN: usize = 36;
    let id = strip_node_uri(id.trim());
    if id.len() < UUID_LEN || uuid::Uuid::parse_str(id).is_ok() {
        return id.to_string();
    }
    let mut found: Vec<String> = id
        .char_indices()
        .map(|(start, _)| start)
        .filter_map(|start| id.get(start..start + UUID_LEN))
        .filter_map(|window| uuid::Uuid::parse_str(window).ok())
        .map(|uuid| uuid.to_string())
        .collect();
    found.dedup();
    match found.as_slice() {
        [only] => {
            // A repaired argument is visible in the log: a model that
            // decorates every id shows up here.
            tracing::debug!(written = id, read_as = %only, "node id argument read through its prose");
            only.clone()
        }
        _ => id.to_string(),
    }
}

/// The relationship of `node_type` that a property name written against a node
/// of `target_type` stands for, when exactly one does.
///
/// The name itself, when it is a relationship of the type. Otherwise, among
/// the relationships that reach `target_type`, the one whose name begins the
/// way the written name does (`assigned_to` and `assignee` share `assign`),
/// when it is the only best match of at least four letters. A name that fits
/// two relationships equally, or none, stands for none: guessing between two
/// links to a person, such as an assignee and a reviewer, would answer a
/// different question.
async fn relationship_meant(
    ns: &NodeService,
    node_type: &str,
    name: &str,
    target_type: &str,
) -> Option<String> {
    if let Ok(Some(_)) = query_ops::relationship_named(ns, node_type, name).await {
        return Some(name.to_string());
    }
    let reaching: Vec<String> = query_ops::relationship_names_of(ns, node_type)
        .await
        .ok()?
        .into_iter()
        .filter(|(_, to)| to.as_deref().is_none_or(|to| to == target_type))
        .map(|(candidate, _)| candidate)
        .collect();
    let shared = |candidate: &str| {
        name.chars()
            .zip(candidate.chars())
            .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
            .count()
    };
    let best = reaching.iter().map(|c| shared(c)).max()?;
    let mut leaders = reaching.iter().filter(|c| shared(c) == best);
    match (leaders.next(), leaders.next()) {
        (Some(leader), None) if best >= 4 => Some(leader.clone()),
        _ => None,
    }
}

/// The first UUID written anywhere in `text`, as the model wrote it into a
/// value (`"Anoop Nair's id=bd91fb9e-…"`).
fn uuid_in(text: &str) -> Option<String> {
    const UUID_LEN: usize = 36;
    text.char_indices()
        .map(|(start, _)| start)
        .filter_map(|start| text.get(start..start + UUID_LEN))
        .find_map(|window| uuid::Uuid::parse_str(window).ok())
        .map(|id| id.to_string())
}

/// The node type of a node as the ops layer returns it. `nodeType` is the wire
/// spelling: `Node` is camelCase-serialized. A schema node has no such field,
/// so a type row reports no type.
fn wire_node_type(node: &Value) -> &str {
    node.get("nodeType").and_then(|v| v.as_str()).unwrap_or("")
}

/// One `search_nodes` result row, as the model sees it.
fn search_result_summary(node: &Value) -> Value {
    let content = node.get("content").and_then(|v| v.as_str()).unwrap_or("");
    // A schema node carries no title: its content is the type's name. Without
    // the fallback a type listing gives the model an id and nothing to call it.
    let title = node
        .get("title")
        .and_then(|v| v.as_str())
        .filter(|t| !t.is_empty())
        .unwrap_or(content);
    let mut summary = json!({
        "id": node_uri(node.get("id").and_then(|v| v.as_str()).unwrap_or("")),
        "title": truncate(title, 100),
        "type": wire_node_type(node),
        "snippet": truncate(content, BODY_TRUNCATE_SUMMARY),
    });
    attach_set_fields(&mut summary, node);
    // A row carries only what it has. A type's row is otherwise an id beside
    // an empty property map and a snippet repeating its title, twenty-odd
    // times over, and a list padded that way is one the model summarises
    // instead of reading out: measured on `gemma-4-e4b-q4km` over three
    // workspaces, a reply naming every type went from 0 of 3 to 2 of 3.
    if let Some(row) = summary.as_object_mut() {
        if row.get("type").and_then(|v| v.as_str()) == Some("") {
            row.remove("type");
        }
        if row.get("snippet") == row.get("title") {
            row.remove("snippet");
        }
    }
    summary
}

/// A context read's node as a search row, with its checkbox items under
/// `checkboxes` when it has any.
///
/// The node and each item carry `node_version`, the value a write's `version`
/// takes: a context read is where work is picked up, and starting a task or
/// ticking an item names the version that was read (ADR-094 §6). It is not
/// the read's own `version`, which is a digest of everything returned.
async fn context_node_summary(
    node_service: &NodeService,
    node: node_context_ops::ContextNode,
) -> Result<Value, OpsError> {
    let node_version = node.node.version;
    let typed = node_ops::nodes_to_typed_values(node_service, vec![node.node]).await?;
    let mut summary = typed
        .first()
        .map(search_result_summary)
        .ok_or_else(|| OpsError::Internal("node conversion returned no value".to_string()))?;
    summary["node_version"] = json!(node_version);
    if !node.checkboxes.is_empty() {
        summary["checkboxes"] = node
            .checkboxes
            .iter()
            .map(|checkbox| {
                json!({
                    "id": node_uri(&checkbox.id),
                    "content": checkbox.content,
                    "node_version": checkbox.version,
                })
            })
            .collect();
    }
    Ok(summary)
}

/// How many comments and replies are on a node, and how many of its range
/// comments no longer find their text: what every read of the node carries,
/// so the model can tell whether reading the comments is worth a call. The
/// keys are the CLI's `comment_count`.
fn comment_count_json(count: &nodespace_core::services::CommentCount) -> Value {
    json!({
        "comments": count.comments,
        "replies": count.replies,
        "lost_highlights": count.lost_highlights,
    })
}

/// A comment or a reply as a comment tool reports it: what the model needs
/// to reply to it, edit it or delete it.
fn comment_summary(node: &nodespace_core::models::Node) -> Value {
    json!({
        "id": node_uri(&node.id),
        "content": node.content,
        "version": node.version,
        "created_at": node.created_at,
    })
}

/// The comment or reply a comment write just made, read back.
async fn written_comment(ns: &NodeService, id: &str, tool: &str) -> Result<Value, ToolError> {
    let node = ns
        .get_node(id)
        .await
        .map_err(|e| ops_error_to_tool(OpsError::from(e), tool))?
        .ok_or_else(|| ops_error_to_tool(OpsError::NotFound { id: id.to_string() }, tool))?;
    Ok(comment_summary(&node))
}

/// Each comment thread with the node it is on, who wrote it, the text it is on
/// and its replies, in the order given: what `get_node` with `comments` adds,
/// each comment in the shape `nodespace node get --comments --json` gives it.
fn comment_threads_json(threads: &[nodespace_core::models::CommentThread]) -> Value {
    let with_author = |node: &nodespace_core::models::Node,
                       thread: &nodespace_core::models::CommentThread| {
        let mut value = comment_summary(node);
        value["author"] = thread.authors.get(&node.id).map_or(
            Value::Null,
            |author| json!({ "id": node_uri(&author.id), "title": author.title }),
        );
        value
    };
    threads
        .iter()
        .map(|thread| {
            let mut value = with_author(&thread.comment, thread);
            value["node_id"] = json!(node_uri(&thread.target_id));
            value["quote"] = json!(thread.range.as_ref().map(|range| &range.quote));
            value["highlight_lost"] = json!(thread.highlight_lost);
            value["replies"] = thread
                .replies
                .iter()
                .map(|reply| with_author(reply, thread))
                .collect();
            value
        })
        .collect()
}

/// What a skill was reached through, on a row that already names the skill:
/// the returned nodes it is attached to and, where there are any, the saved
/// queries it is attached to that the node read matches.
fn put_skill_sources(row: &mut Value, attached: &node_context_ops::AttachedSkill) {
    row["attached_to"] = attached
        .attached_to
        .iter()
        .map(|id| json!(node_uri(id)))
        .collect();
    if !attached.matched_queries.is_empty() {
        row["matched_queries"] = attached
            .matched_queries
            .iter()
            .map(|query| json!({ "id": node_uri(&query.id), "title": query.title }))
            .collect();
    }
}

/// A skill a read hands over: what it is, what it was reached through, and
/// its procedure as stored.
fn attached_skill_summary(attached: &node_context_ops::AttachedSkill) -> Value {
    let mut summary = json!({
        "id": node_uri(&attached.skill.id),
        "name": attached.skill.name,
        "use_for": attached.skill.use_for,
    });
    put_skill_sources(&mut summary, attached);
    summary["instructions"] = json!(attached.skill.instructions);
    summary
}

/// What each path of a context read reached, as groups of search rows.
async fn context_paths_summary(
    node_service: &NodeService,
    paths: Vec<node_context_ops::PathNodes>,
) -> Result<Vec<Value>, OpsError> {
    let mut groups = Vec::with_capacity(paths.len());
    for reached in paths {
        let mut nodes = Vec::with_capacity(reached.nodes.len());
        for node in reached.nodes {
            nodes.push(context_node_summary(node_service, node).await?);
        }
        let mut group = json!({
            "path": reached.path,
            "count": nodes.len(),
            "nodes": nodes,
        });
        // A full page is not every node: said on the group, so its count is
        // not reported as how many nodes the path reaches.
        if reached.limit_reached {
            group["limit_reached"] = json!(format!(
                "These are the first {} nodes this path reaches; it reaches more.",
                node_context_ops::MAX_NODES_PER_PATH
            ));
        }
        groups.push(group);
    }
    Ok(groups)
}

/// A context read's node with its body put on it, under `body`, in the form
/// asked for. The body holds the node's checkbox items, so the node's own
/// `checkboxes` list is dropped rather than returned twice; a read with no
/// body keeps it.
fn put_body(
    summary: &mut Value,
    body: Option<node_context_ops::NodeBody>,
    format: BodyFormat,
    depth: usize,
) {
    let Some(body) = body else {
        return;
    };
    if let Some(row) = summary.as_object_mut() {
        row.remove("checkboxes");
    }
    let mut value = match format {
        BodyFormat::Markdown => {
            json!({ "markdown": truncate(&body.markdown, NODE_MARKDOWN_TRUNCATE) })
        }
        BodyFormat::Json => json!({ "children": body_nodes_json(&body.children) }),
    };
    value["node_count"] = json!(body.node_count);
    // A cut body is said to be one, so a node missing from it is not read
    // as a node that does not exist.
    if format == BodyFormat::Markdown && body.markdown.chars().count() > NODE_MARKDOWN_TRUNCATE {
        value["truncated"] = json!(format!(
            "The markdown was cut at {NODE_MARKDOWN_TRUNCATE} characters, so the nodes after \
             the cut are missing from it. Read again with format \"json\", or with a smaller \
             'depth'."
        ));
    }
    if body.depth_reached {
        value["depth_reached"] = json!(format!(
            "Nodes more than {depth} levels below this one were left out; read again with \
             a larger 'depth' to see them."
        ));
    }
    if body.limit_reached {
        value["limit_reached"] = json!(format!(
            "The body holds more than {} nodes; these are the first of them, in document order.",
            node_context_ops::MAX_BODY_NODES
        ));
    }
    summary["body"] = value;
}

/// Body nodes as nested rows: each with its id, type, content and
/// `node_version`, and its own children under it.
fn body_nodes_json(nodes: &[node_context_ops::BodyNode]) -> Vec<Value> {
    nodes
        .iter()
        .map(|child| {
            let mut row = json!({
                "id": node_uri(&child.node.id),
                "type": child.node.node_type,
                "content": truncate(&child.node.content, BODY_TRUNCATE_FULL),
                "node_version": child.node.version,
            });
            if !child.children.is_empty() {
                row["children"] = json!(body_nodes_json(&child.children));
            }
            row
        })
        .collect()
}

/// `resolve_query`'s answer for the one node a request resolved to, built from
/// that node's [`search_result_summary`] row.
///
/// The row carries only what the node has, so this copies the keys that are
/// there rather than indexing ones that may not be: a node with no properties
/// set resolves with no `properties` key, not with `"properties": null`.
fn resolved_payload(row: &Value) -> Value {
    let mut payload = json!({ "resolved": true });
    for key in ["id", "title", "type", "properties"] {
        if let Some(value) = row.get(key) {
            payload[key] = value.clone();
        }
    }
    payload
}

/// Whether a read node is a schema.
fn is_schema_read(node_data: &Value) -> bool {
    node_data
        .get("nodeType")
        .and_then(Value::as_str)
        .is_some_and(|node_type| nodespace_core::models::CoreNodeType::Schema.is_exactly(node_type))
}

/// Put a node's set fields on a result row, under `properties`: the flat,
/// storage-keyed map (a core type's fields folded back in from the typed top
/// level), which holds the same bare keys the model writes with `update_node`.
/// `typed_node` is the node in its typed wire shape. A node with no field set
/// gets no key.
///
/// `search_nodes` rows and `get_node` results always carry them; a
/// `search_semantic` row carries them beside its text, and a row without text
/// is one the model fetches. A record's fields are not in its text: the text is
/// the node's content and its descendants', and a record's content is its
/// title, so a record read as a document alone is a title. Asked when a
/// company was signed, the model answered that the date was not visible.
fn attach_set_fields(result: &mut Value, typed_node: &Value) {
    let fields = nodespace_core::models::flat_properties_view(typed_node);
    if fields.as_object().is_some_and(|f| !f.is_empty()) {
        result["properties"] = fields;
    }
}

/// One `search_semantic` result row, as the model sees it. `typed_node` is the
/// result in its typed wire shape, given for a row whose fields are to be read
/// beside its text.
fn semantic_result_summary(node: &Value, typed_node: Option<&Value>) -> Value {
    let mut item = json!({
        "id": node_uri(node.get("id").and_then(|v| v.as_str()).unwrap_or("")),
        "title": truncate(
            node.get("title").and_then(|v| v.as_str()).unwrap_or(""),
            100
        ),
        "type": wire_node_type(node),
        "score": node.get("similarity").and_then(|v| v.as_f64()).unwrap_or(0.0),
        "snippet": truncate(
            node.get("content").and_then(|v| v.as_str()).unwrap_or(""),
            BODY_TRUNCATE_SUMMARY
        ),
    });
    // Include the document's text if the ops layer returned it, and beside it
    // the fields the text leaves out.
    if let Some(md) = node.get("markdown").and_then(|v| v.as_str()) {
        if !md.is_empty() {
            item["markdown"] = json!(truncate(md, BODY_TRUNCATE_FULL));
            if let Some(typed_node) = typed_node {
                attach_set_fields(&mut item, typed_node);
            }
        }
    }
    // Include edge data if the ops layer returned it (include_edges=true).
    if let Some(edges) = node.get("edges") {
        if edges.is_array() {
            item["edges"] = edges.clone();
        }
    }
    item
}

/// `search_semantic`'s result rows, as the model sees them: each result's
/// [`semantic_result_summary`], with the node's set fields on the rows that
/// carry its text.
///
/// `output.nodes` holds each node's stored property buckets, not the flat map
/// the model reads and writes, so the fields are read from the typed wire
/// shape of `output.matched_nodes`: the same results in the same order.
async fn semantic_result_rows(
    node_service: &NodeService,
    output: &search_ops::SearchSemanticOutput,
) -> Result<Vec<Value>, OpsError> {
    let with_text: Vec<nodespace_core::models::Node> = output
        .nodes
        .iter()
        .zip(&output.matched_nodes)
        .filter(|(row, _)| row.get("markdown").is_some())
        .map(|(_, node)| node.clone())
        .collect();
    let typed = node_ops::nodes_to_typed_values(node_service, with_text).await?;
    let typed_by_id: std::collections::HashMap<&str, &Value> = typed
        .iter()
        .filter_map(|node| Some((node.get("id")?.as_str()?, node)))
        .collect();

    Ok(output
        .nodes
        .iter()
        .map(|row| {
            let id = row.get("id").and_then(|v| v.as_str()).unwrap_or("");
            semantic_result_summary(row, typed_by_id.get(id).copied())
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Tool definitions (JSON schemas)
// ---------------------------------------------------------------------------

fn def_search_nodes() -> ToolDefinition {
    ToolDefinition {
        name: "search_nodes".into(),
        description: "Find, list, and filter nodes by title, type, or stored field value. Returns each \
            node's id and fields. Use when the node you need is not already identified in this \
            conversation — re-searching for a record already returned earlier wastes a turn. This is the \
            single tool for querying the graph by \
            title, type, and/or typed properties — use it for all three of: \
            (1) title/keyword lookup (query='auth'); \
            (2) listing every node of a type (query='' or query='*', node_type='ticket' — both enumerate all of that type; \
            do not expect '*' to do a wildcard substring match, it means \"no keyword filter\" just like ''); \
            (3) filtering by typed properties with operators (status='in_dev', a date field before a given date) — \
            pass 'filters' for these. Combine as needed (e.g. node_type + a property filter). \
            To answer which types or schemas exist, call this with node_type='schema': it returns every type, \
            built-in and custom. The EXISTING SCHEMAS block is not that list — it holds only the custom types \
            related to the current message. \
            A count of 0 means nothing in the workspace matches — it does not mean the query was wrong. \
            When a type-scoped search returns no matches, the result carries 'filterable_properties' — the fields that \
            type actually defines, with allowed values where they are constrained. Use it to check the filter you sent: \
            retry with a listed field or value if yours was not among them, otherwise the result is genuinely empty. \
            Never ask the user to confirm a field name or value that appears in that list. \
            Dates use YYYY-MM-DD. Prefer this over search_semantic when you know the name/type or want structured results; \
            use search_semantic only for meaning-based / fuzzy questions. \
            A name shown after '~>' in an EXISTING SCHEMAS line is a relationship, not a filterable property — \
            a property filter compares a type's own fields (before '~>'). To find a node connected via a relationship \
            (e.g. 'the contract a given vendor signed'), use get_related_nodes with that relationship's name, not a property filter."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Keyword or phrase to match against node titles (substring match). Pass empty string or '*' to skip the title filter and enumerate all matching nodes (e.g. to list all nodes of a type)."
                },
                "node_type": {
                    "type": "string",
                    "description": "Filter by node type (e.g. 'task', 'text', or a custom schema ID). For a custom schema ID, copy the id exactly from the EXISTING SCHEMAS block — character for character, including hyphens — never shorten, singularize, paraphrase, or guess it from the user's wording. Omit to search all types."
                },
                "filters": {
                    "type": "array",
                    "description": "Optional typed-property filters. Use for status/due_date/amount and any custom schema field, with operators. Omit for plain title/type listing.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "type": {
                                "type": "string",
                                "enum": ["property", "content", "metadata", "relationship", "related", "permitted", "checklist"],
                                "description": "Filter category: 'property' for ANY schema/node field (status, due_date, priority, and all custom schema fields) — use this for status. 'content' for node text. 'metadata' ONLY for the 4 built-in fields created_at, modified_at, node_type, content — NEVER use 'metadata' for status or any schema field, it will fail with 'Invalid metadata field'. 'relationship' for graph edges. 'related' for the nodes a path reaches: it needs a 'path' and a nested 'filter'. 'permitted' keeps the nodes for which setting 'property' to 'value' would not be refused by a rule. 'checklist' (operator 'exists') keeps the nodes with a checkbox directly under them or under their Acceptance Criteria heading."
                            },
                            "operator": {
                                "type": "string",
                                "enum": ["equals", "contains", "gt", "lt", "gte", "lte", "in", "exists"],
                                "description": "Comparison operator"
                            },
                            "property": {
                                "type": "string",
                                "description": "Property key. Example: {\"type\": \"property\", \"property\": \"status\", \"operator\": \"equals\", \"value\": \"open\"} — status is a property filter, not metadata."
                            },
                            // Typed as an explicit union rather than left open.
                            // This was the only untyped leaf in the schema, so
                            // llama.cpp compiled it into a permissive "any JSON
                            // value" grammar rule. Naming the alternatives
                            // narrows that rule at no cost — these are the only
                            // shapes the description ever asked for.
                            //
                            // Measured honestly: this alone did NOT stop the
                            // delimiter-splice malformation (3 of 3 reps produced byte-identical
                            // output before and after), so the malformation is
                            // not the untyped leaf. Kept because a schema that
                            // states its accepted types is correct on its own
                            // terms, not as a claimed fix.
                            //
                            // The scalar-`in` case is the counter-example, and it cuts the
                            // other way: for the `in` operator this union IS
                            // what produces the right shape. Two arms differing
                            // only in this declaration
                            // (`goldens/ablation/in-operator-array-elicited`
                            // and `-string-declared`), 3 reps each, byte-
                            // identical within each arm: with `array` in the
                            // union the model emits `["cut","soak"]`; with the
                            // bare `"string"` the earlier corpus case used, it
                            // emits `"cut,soak"`. The malformation that issue
                            // reported was the model complying with a schema
                            // that asked for a string — so do not narrow this
                            // union on the theory that the model ignores it.
                            //
                            // `agent_loop::repair_scalar_in_operator_values`
                            // backstops the failing shape anyway, because a
                            // declaration is not a guarantee and the downstream
                            // contract is strict (`QueryService` rejects a
                            // non-array `in` value outright rather than
                            // matching nothing).
                            // No `null` in this union, deliberately. A filter
                            // NARROWS which nodes come back; it never selects
                            // which fields are returned — every property of a
                            // matching node is returned anyway. Asked "when did
                            // we sign Northwind?", the model expressed "give me
                            // signed_date" as `{"operator": "equals",
                            // "property": "signed_date", "value": null}`, which
                            // `QueryService` rejects outright ("Missing value":
                            // `filter.value` is `Option<Value>`, so a JSON null
                            // deserializes to `None` and never reaches the
                            // `Some(Value::Null)` arm). The turn then failed
                            // with an internal error rather than an answer.
                            // Saying plainly what a filter is for is what stops
                            // that shape being invented; `exists` is the
                            // operator for "has a value at all".
                            "value": {
                                "type": ["string", "number", "boolean", "array"],
                                "description": "Value to compare against — NOT a way to request a field. Filters only narrow WHICH nodes are returned; every matching node comes back with all of its properties, so never filter just to read a property. Use string for dates (YYYY-MM-DD), string/number for others, array for 'in'. Never null: to ask whether a property is set at all, use the 'exists' operator and omit this."
                            },
                            "case_sensitive": {
                                "type": "boolean",
                                "description": "For 'contains' operator: case sensitivity (default: true)"
                            },
                            "path": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "For 'relationship' filters: the relationship names to follow from each node, in order. [\"child_of\"] is the node's parent, [\"has_child\"] its children, [\"mentions\"] the nodes it mentions, [\"mentioned_by\"] the nodes that mention it. A schema-declared relationship or its reverseName works too, e.g. [\"project\"]."
                            },
                            "node_id": {
                                "type": "string",
                                "description": "For 'relationship' filters: the node the path must reach. {\"path\": [\"child_of\"], \"node_id\": X} selects the children of X."
                            },
                            "anchor": {
                                "type": "string",
                                "enum": ["current_person"],
                                "description": "For 'relationship' filters, in place of 'node_id': \"current_person\" is the user of this app."
                            },
                            "filter": {
                                "type": "object",
                                "description": "For 'related' filters: the filter, with these same fields, that a node reached by 'path' must match."
                            },
                            "negate": {
                                "type": "boolean",
                                "description": "Set true to keep the nodes this filter does NOT hold for. On a 'related' filter, keep the nodes whose path reaches no node matching the nested 'filter'."
                            },
                            "stored": {
                                "type": "boolean",
                                "description": "Property filters only. Set true to compare the value each node stores, not the value it reads as at the queried type."
                            }
                        },
                        "required": ["type", "operator"]
                    }
                },
                "sorting": {
                    "type": "array",
                    "description": "Optional sort configuration, applied in order.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "field": {
                                "type": "string",
                                "description": "Field to sort by (e.g. 'due_date', 'created_at', 'status')"
                            },
                            "direction": {
                                "type": "string",
                                "enum": ["asc", "desc"],
                                "description": "Sort direction (default: asc)"
                            }
                        },
                        "required": ["field"]
                    }
                },
                "limit": {
                    "type": "integer",
                    "description": "Max results to return (default 50)"
                }
            },
            "required": []
        }),
    }
}

/// `resolve_query` resolves against **user-defined (non-core) types only.**
///
/// Not a limitation of the resolver — a consequence of its required
/// `node_type` parameter, whose description sends the model to the `EXISTING
/// SCHEMAS` block. No built-in skill that whitelists it links to a schema, so on
/// a turn routed to built-ins every path that fills that block drops `is_core` schemas
/// (`skill_ops`'s unlinked non-core fallback and
/// `context_ops::non_core_schema_hits`): for a bare-value update
/// against `task`/`text` the block never names the type, and
/// `routing::tools_with_available_guidance` correctly withholds the tool.
///
/// The one path that widens this is a skill linked to a core type through
/// `applies_to` — `skill_ops`'s linked branch takes the link's targets as
/// they are, core or not, so such a type renders. A playbook skill about
/// plain tasks does this; where one also whitelists `resolve_query`, the tool
/// is offered against that core type.
///
/// This matches the tool's own examples — a bare value, a relative date, a
/// paraphrased description are all custom-type — and core types have dedicated verbs (`update_task_status`)
/// plus properties the model can name directly, so the indirect-reference case
/// this tool exists for is far weaker there. Recorded because the boundary is
/// otherwise implicit in two filters in a different crate, and reads as a bug
/// when a core-type turn silently lacks the tool.
///
/// Widening it means deciding to render core types into that block, which
/// changes what every consumer of the block sees — not a local change to this
/// tool.
fn def_resolve_query() -> ToolDefinition {
    ToolDefinition {
        name: "resolve_query".into(),
        description: "Resolve an indirect reference — a bare value, a relative date, or a paraphrased \
            description — to the single node it refers to, when you are not certain how to phrase it as \
            a search. This performs the search itself — it does NOT return query arguments for you to \
            pass to search_nodes; do not call search_nodes afterward. On a unique match, returns \
            'resolved: true' with the node's id, title, and properties — act on that node directly (e.g. \
            pass its id straight to update_node). On no match, returns 'resolved: false, \
            reason: \"no_match\"' — tell the user nothing matched, do not retry the same request. On more \
            than one match, returns 'resolved: false, reason: \"multiple_matches\"' with a 'candidates' \
            list — ask the user which one they meant, do not guess. Skip this for simple, unambiguous \
            requests (e.g. 'list all my tickets') — call search_nodes directly instead."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "request": {
                    "type": "string",
                    "description": "The user's request, verbatim (e.g. \"The auth one is ready for review now\")."
                },
                "node_type": {
                    "type": "string",
                    "description": "The target node type to resolve against (e.g. 'ticket'). Copy the id exactly from the EXISTING SCHEMAS block — character for character, including hyphens — never shorten, singularize, paraphrase, or guess it from the user's wording."
                }
            },
            "required": ["request", "node_type"]
        }),
    }
}

fn def_search_semantic() -> ToolDefinition {
    ToolDefinition {
        name: "search_semantic".into(),
        description: "Find nodes semantically related to a natural-language query. By default returns full content for the top result (include_markdown=1). Increase include_markdown to get full content for more results, or set to 0 for IDs and snippets only. If a result's 'markdown' field is non-empty, that is the complete document, and a record's field values are beside it in 'properties' — summarize or answer from them directly, do not call get_node or search_nodes again for that result.".into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Natural language query for semantic search"
                },
                "limit": {
                    "type": "integer",
                    "description": "Max results to return (default 5)"
                },
                "include_markdown": {
                    "type": "integer",
                    "description": "Number of top results to include full markdown content for (0-5, default 1). Set to 0 for IDs and snippets only, or increase to get full content for multiple results. Pass 3 when the user wants something explained, so the answer is read from several documents rather than one snippet."
                },
                "collection": {
                    "type": "string",
                    "description": "Filter results to a specific collection path (e.g. 'Architecture', 'Development'). Use for namespace/folder filtering."
                },
                "threshold": {
                    "type": "number",
                    "description": "Minimum similarity score (0.0-1.0). Lower values return more results with less precision. Default: 0.3. Lower to 0.1-0.2 for broader recall when initial results are too few."
                },
                "scope": {
                    "type": "string",
                    "enum": ["knowledge", "everything"],
                    "description": "Search scope: 'knowledge' (default, searches text/header/code/schema nodes) or 'everything' (all embedded node types). Note: ai-chat conversations are not embedded, so they are never returned by search regardless of scope."
                },
                "include_archived": {
                    "type": "boolean",
                    "description": "Whether to include archived nodes in results. Default: false. Set to true when the user explicitly asks about archived or historical content."
                },
                "node_types": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Filter results to specific node types (e.g. [\"task\", \"text\"]). Use for type filtering; use 'collection' for namespace/folder filtering."
                },
                "exclude_collections": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Collection paths to exclude from results (e.g. [\"Archived\", \"Drafts\"]). Useful to narrow results when a collection is noisy."
                },
                "property_filters": {
                    "type": "object",
                    "description": "Filter by node properties (AND logic, e.g. {\"status\": \"done\"})",
                    "additionalProperties": { "type": "string" }
                },
                "include_edges": {
                    "type": "boolean",
                    "description": "When true, attach outgoing 'mentions' relationships of each result as an 'edges' array. Reduces round-trips for graph traversal. Default: false."
                },
                "graph_boost": {
                    "type": "boolean",
                    "description": "When true, re-rank results by blending similarity with graph connectivity (nodes with more relationships score higher). Formula: 0.7 * similarity + 0.3 * normalized_degree. Default: false."
                }
            },
            "required": ["query"]
        }),
    }
}

fn def_get_node() -> ToolDefinition {
    ToolDefinition {
        name: "get_node".into(),
        description: "Get a node by ID. In the default json format, returns the node's current values in 'properties', plus 'available_properties' — every field this node's type defines, each with its type, any allowed values, and 'set' indicating whether this node currently has a value for it. A field with \"set\": false exists and can be written; it simply has no value yet. Use format=markdown instead to get the node and all its descendants as a readable document; that format returns the text in 'markdown' and, when this node is a record, the fields it has a value for in 'properties'. A descendant's fields are not included: read it with its own get_node. It does not return 'available_properties'. Every read carries 'comment_count': how many comments and replies are on the node, and 'lost_highlights', how many comments on part of its text no longer find that text. It never carries their text: set comments=true to read them.".into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Node ID to retrieve"
                },
                "format": {
                    "type": "string",
                    "enum": ["json", "markdown"],
                    "description": "Output format: json (default) returns node fields, markdown returns the node and all descendants as a readable document, with a record's set fields beside it"
                },
                "comments": {
                    "type": "boolean",
                    "description": "Set true to add 'comments': every comment on the node and on every node under it, such as the evidence on an issue's checkboxes, in outline order (the node's own first, then each node under it depth first; on one node, those on part of its text first, then oldest first), each with its id, 'node_id' (the node it is on), content, version, author (null when none is recorded), 'quote' (the text it is on, null for the whole node), 'highlight_lost' and its 'replies' in order. comment_count covers the node alone, so a node with none of its own may still have comments under it."
                }
            },
            "required": ["id"]
        }),
    }
}

fn def_create_node() -> ToolDefinition {
    ToolDefinition {
        name: "create_node".into(),
        description: "Create one new record of a type that already exists. Use for a single instance, \
            never to define a new kind of record. STOP if the record is already listed in MENTIONED \
            ENTITIES with the same name and type — it exists, and creating it again silently \
            duplicates the user's data. Call route_clarify instead, offering that record's id as an \
            option, and say it already exists. Only 'MENTIONED ENTITIES: none found', or a search_nodes \
            lookup that finds no record by that name, means this tool is right — a name merely missing \
            from a MENTIONED ENTITIES list may still exist. Pass 'content' as the record's title and \
            nothing else (a markdown document is the one exception, below) — facts about it belong in 'field_values', never appended to the title. The one \
            exception is a type whose schema has a title_template (shown in EXISTING SCHEMAS): omit \
            'content' entirely and put the name in the template's fields in 'field_values' — the service \
            composes the title from them and rejects content for that type. Always pass 'field_values' \
            with every particular the user supplied, checked against the type's own field list — it is \
            the only way those values are stored, and a call without them creates an empty record that \
            still reports as saved. Send only fields the type lists, because a field it does not list \
            is refused and nothing is stored; when the user supplied no particular, send an empty object. For a text, task, project, spec, plan or decision record, a markdown document \
            with more than one block (or front matter) in 'content' is split, exactly as \
            `nodespace node create` does: its first line is the title, its front matter becomes its \
            fields, and the rest becomes child nodes in order (the result's child_count says how \
            many), so do not create them again. A single line is just the title, and any other type \
            keeps 'content' as given. To import an existing document or page, prefer \
            create_nodes_from_markdown. A type takes only the fields it declares: a key the type \
            does not list is refused, the refusal names the key and the type, and nothing is created. \
            When that happens, tell the user which value was refused and offer to add the field to the \
            type as a separate request; never add the field yourself and never leave the value out \
            without saying so. The example's user said: \"open a ticket for dana to rotate the signing \
            keys on deploy in S-24, and it's in dev\". Example call: {\"node_type\": \"ticket\", \
            \"content\": \"Rotate signing keys on deploy\", \"field_values\": {\"status\": \
            \"in_dev\", \"assignee\": \"dana\", \"sprint\": \"S-24\"}}".into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "content": {
                    "type": "string",
                    "description": "The record's title and nothing else: the shortest phrase naming what this record IS. Facts ABOUT it — who owns it, what state it is in, what it depends on — are field_values entries, never appended to the title. Omit it for a type with a title_template: that type's name lives in its template fields."
                },
                "node_type": {
                    "type": "string",
                    "description": "Node type: 'text', 'task', or a custom schema ID (e.g. 'ticket', 'adr'). For a custom schema ID, copy the id exactly from the EXISTING SCHEMAS block — character for character, including hyphens — never shorten, singularize, paraphrase, or guess it from the user's wording. If the type is not listed there, it does not exist yet — do not invent an id for it."
                },
                // Named `field_values`, NOT `properties` — a parameter literally
                // named `properties` collides with JSON Schema's own `properties`
                // keyword while llama.cpp's embedded Gemma-4 chat template walks
                // this nested schema, and is silently dropped along with its
                // entire description before the model ever sees it. Confirmed via
                // a controlled probe (420 vs 694 rendered chars, `allowed_values`
                // guidance present only under the non-colliding name). Do not
                // rename this back to `properties`.
                "field_values": {
                    "type": "object",
                    "description": "The values the user supplied, keyed by the type's own field names (the listed fields). A key the type does not declare is refused and nothing is created. When that happens, tell the user which value was refused and offer to add the field to the type as a separate request; do not add the field yourself and do not leave the value out without saying so."
                },
                "parent_id": {
                    "type": "string",
                    "description": "Optional parent node ID"
                },
                "collection": {
                    "type": ["string", "array"],
                    "items": {"type": "string"},
                    "description": "Collection path(s) to file this record under, as a string or an array of them. Use ':' for hierarchy — \"docs:rust\" files it under `rust`, itself inside `docs`. Every missing collection in the path is created for you, so pass the path the user's own words imply; never look one up first, create one first, or ask the user to create one. This is how records are tagged and grouped: prefer it over recording a topic, tag or category as a field_values entry."
                }
            },
            "required": ["node_type"]
        }),
    }
}

/// The optional `version` parameter of a write tool (ADR-094 §6).
static VERSION_PARAMETER: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    json!({
        "type": "integer",
        "description": "Optional. The node's \"node_version\" as get_node_context, or run_query with with_context, last returned it. The write is refused if the node has changed since; read it again before deciding what to do."
    })
});

fn def_update_node() -> ToolDefinition {
    ToolDefinition {
        name: "update_node".into(),
        description: "Update an existing node's fields immediately — call this directly with the node id \
            you already have (e.g. from search_nodes, get_node, or resolve_query), don't ask the user to \
            confirm or supply it first. The node service recomputes the title automatically after any \
            update. An id on its own changes nothing: every call must also carry the change itself, in \
            \"content\", \"field_values\", or both. When the user describes a new state in words (\"it's \
            ready for review\", \"put it on dana\", \"mark it done\"), express that state in \
            \"field_values\" — see that parameter for which key to use. Example call: \
            {\"id\": \"a1b2c3d4-...\", \"content\": \"Buy milk and eggs\"}. Example state change: \
            {\"id\": \"a1b2c3d4-...\", \"field_values\": {\"status\": \"in_dev\"}}.".into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Node id to update — the \"id\" value exactly as it appeared in a tool result. Never the node's title."
                },
                "content": {
                    "type": "string",
                    "description": "New title text (optional). Only when the user is renaming the node."
                },
                // Named `field_values`, NOT `properties` — see the identical note
                // on `def_create_node`'s parameter of the same name. Do not rename
                // this back to `properties`.
                "field_values": {
                    "type": "object",
                    "description": "The change itself: field keys to new values, e.g. {\"status\": \"done\"}, required whenever the request changes the node's state rather than its title. Do not invent a key from the user's wording — if no defined key covers the request, call get_node to see the full list before concluding one does not exist. When a field lists allowed values, use one of those values exactly — never a paraphrase of the user's wording, never a capitalised or spaced form of the value. Send only the keys that change, with their new values, not the unchanged ones."
                },
                "version": VERSION_PARAMETER.clone(),
                "dry_run": {
                    "type": "boolean",
                    "description": "Optional. true evaluates the update without making it: the result says whether a rule would reject it and gives the rule's message. Nothing is written. Use it only when asked whether a change is allowed; it predicts rejections only, and the real write can still be refused."
                }
            },
            "required": ["id"]
        }),
    }
}

// ---------------------------------------------------------------------------
// Write-tool field declarations, generated per request from retrieved schemas
// ---------------------------------------------------------------------------
//
// `def_create_node`/`def_update_node` above declare `field_values` as a bare
// object: correct as a fallback when no schema was retrieved for this turn,
// but measured NOT to work as the only declaration. `dev-instance-creation`
// (packages/agent/goldens/) dropped a user-supplied value 3/3 across eight
// prose-channel arms — candidate instructions, this description, three
// worked-example shapes, a `content` boundary rule, an ordered procedure, and
// that procedure with its enumeration forced to print. The model's own
// printed enumeration showed the value was never in its input: prose cannot
// fix a loss that happens upstream of it. Declaring the field as a typed
// sub-property of `field_values` closed it 3/3 (`packages/agent/goldens/PATTERN.toml`).
//
// This is that declaration step, applied per Stage-2 request rather than
// baked into the static `ToolDefinition`s above — see
// `routing::stage2_tools`, the caller.

/// Map a NodeSpace schema field type to the JSON Schema type that best
/// constrains it. `text`, `date`, and `enum` are all represented as JSON
/// strings on the wire (an ISO date and an enum member are both strings);
/// everything else NodeSpace's schema system defines maps directly.
fn json_schema_type_for_field(field_type: &str) -> &'static str {
    match field_type {
        "number" => "number",
        "boolean" => "boolean",
        "array" => "array",
        // A link is written as `{"title": ..., "url": ...}`.
        "object" | "link" => "object",
        _ => "string", // text, date, enum, and any future scalar default to string
    }
}

/// The JSON Schema of a `link` value: an object with a `title` and a `url`.
fn link_shape() -> Value {
    json!({
        "type": "object",
        "properties": { "title": { "type": "string" }, "url": { "type": "string" } },
        "required": ["title", "url"]
    })
}

/// Build the `field_values` sub-property declarations for one or more
/// retrieved entity types.
///
/// A field name is unioned rather than overwritten when it repeats across
/// more than one descriptor: at the point this schema is built, the model
/// has not yet chosen `node_type`, so a value legal on any one of the
/// candidate types must not be excluded by another candidate type's
/// declaration for the same field name. This is a generalisation, not a
/// case measured directly in the corpus — the corpus's own cases each
/// operate on a single type; recorded here rather than left implicit, so a
/// future measurement can confirm or replace it.
///
/// Every occurrence of a field name is collected before any type/enum
/// decision is made for it — not folded left-to-right as descriptors are
/// visited. A single fold got this wrong (caught in review): whether a
/// final `enum` restriction is safe depends on ALL occurrences of that name
/// at once (one non-enum occurrence anywhere means no fixed list is safe
/// for any of them), which is a property of the whole group, not
/// decidable by looking at only the occurrences seen so far in one
/// processing order.
fn declared_field_values_properties(
    descriptors: &[nodespace_core::ops::entity_types_block::EntityTypeDescriptor],
) -> serde_json::Map<String, Value> {
    let mut occurrences: std::collections::HashMap<
        &str,
        Vec<&nodespace_core::ops::entity_types_block::EntityFieldDescriptor>,
    > = std::collections::HashMap::new();
    for descriptor in descriptors {
        for field in &descriptor.fields {
            occurrences
                .entry(field.name.as_str())
                .or_default()
                .push(field);
        }
    }

    let mut properties = serde_json::Map::new();
    for (name, fields) in occurrences {
        // An `enum` restriction is only safe when EVERY occurrence of this
        // field name is itself an enum: a single plain-scalar occurrence
        // proves the field can legally hold a value outside any fixed list,
        // so imposing one — from an enum occurrence elsewhere, in either
        // processing order — would silently reject a value that occurrence
        // permits. This is the fix for the bug caught in review: an earlier
        // version widened `type` to `string` on a type conflict but left a
        // stale `enum` array behind, which is MORE restrictive than the
        // untyped fallback it was supposed to replace.
        let every_occurrence_is_enum = fields.iter().all(|f| !f.enum_values.is_empty());

        let declared_types: std::collections::BTreeSet<&str> = fields
            .iter()
            .map(|f| json_schema_type_for_field(&f.field_type))
            .collect();
        // A single agreed JSON Schema type is used as-is; disagreement
        // widens to `string` — the most permissive scalar — rather than
        // arbitrarily keeping whichever occurrence was visited first.
        let json_type = if declared_types.len() == 1 {
            declared_types.into_iter().next().expect("len == 1")
        } else {
            "string"
        };

        let mut entry = serde_json::Map::new();
        entry.insert("type".to_string(), json!(json_type));
        if every_occurrence_is_enum {
            let mut merged: Vec<Value> = Vec::new();
            for field in &fields {
                for value in &field.enum_values {
                    let v = json!(value);
                    if !merged.contains(&v) {
                        merged.push(v);
                    }
                }
            }
            entry.insert("enum".to_string(), json!(merged));
        }
        // A link has one shape, so it is declared whole, and so is each
        // element of a list of links.
        if fields.iter().all(|f| f.field_type == "link") {
            if let Value::Object(shape) = link_shape() {
                entry.extend(shape);
            }
        } else if fields
            .iter()
            .all(|f| f.field_type == "array" && f.item_type.as_deref() == Some("link"))
        {
            entry.insert("items".to_string(), link_shape());
        }
        properties.insert(name.to_string(), Value::Object(entry));
    }
    properties
}

/// Given a write tool's static [`ToolDefinition`], return a copy with
/// `field_values`'s sub-properties declared from `descriptors`, when the
/// tool actually has a `field_values` object parameter and `descriptors` is
/// non-empty.
///
/// A tool without that parameter shape (everything except `create_node`/
/// `update_node`) or a turn with no retrieved schema (fail-open, or no
/// candidate whitelisting this tool scored highest — see
/// `routing::stage2_tools`) is returned unchanged: the bare-object fallback
/// in `def_create_node`/`def_update_node` still applies, which is the
/// correct behaviour for `dev-schema-creation`'s distractor `create_node`
/// (kept deliberately undeclared — see that case's notes).
pub(crate) fn with_declared_field_values(
    mut tool: ToolDefinition,
    descriptors: &[nodespace_core::ops::entity_types_block::EntityTypeDescriptor],
) -> ToolDefinition {
    if descriptors.is_empty() {
        return tool;
    }
    let properties = declared_field_values_properties(descriptors);
    if properties.is_empty() {
        // A retrieved type with no fields of its own (an unusual but real
        // shape — a schema can legitimately have `fields: []`) must not
        // turn into an explicit `field_values.properties: {}`. An empty but
        // PRESENT `properties` map reads to some JSON Schema consumers as
        // "no legal keys", which is MORE restrictive than the bare-object
        // fallback this would otherwise replace — the opposite of a no-op.
        return tool;
    }
    // `.get_mut(...)` chained rather than `[...]` indexing: `Value`'s
    // `IndexMut` INSERTS a `Null` at a missing key on an object (so it can
    // return a mutable reference to index into further), which would leave
    // a stray `"properties": null` behind on a tool whose schema has no
    // `properties` object at all. `get_mut` only looks up; a missing key
    // returns `None` with no mutation, which is what "no-op on a tool this
    // doesn't apply to" requires.
    let Some(field_values) = tool
        .parameters_schema
        .get_mut("properties")
        .and_then(|properties| properties.get_mut("field_values"))
    else {
        return tool;
    };
    if !field_values.is_object() || field_values.get("type") != Some(&json!("object")) {
        return tool;
    }
    field_values["properties"] = Value::Object(properties);
    tool
}

/// Rewrite `update_task_status`'s `status` parameter — its `enum` and the
/// value list in both descriptions — from the vocabulary `task.status`
/// actually declares right now.
///
/// `def_update_task_status` can only state the core values, because
/// [`Tool::definition`] is synchronous and has no database access. Left at
/// that, the JSON Schema `enum` is a hard stop: a model cannot emit
/// `backlog` after an ADR-076 `add_field_values` install, even though the
/// schema and every layer of the write path now accept it.
///
/// Keeping the constraint in the `enum` channel rather than dropping to
/// prose is deliberate, and is what ADR-064 rule 1 prefers — a stated
/// constraint measurably outperforms prose. The reason `create_relationship`
/// cannot do the same (see its own note) does not apply here: its legal set
/// is source-node-dependent, so no single list is right for every call,
/// whereas `task.status`'s vocabulary is one workspace-wide list that is
/// knowable at the moment the tool surface is built.
///
/// A no-op for every other tool, so callers can map it over the whole list.
pub(crate) fn with_live_task_statuses(
    mut tool: ToolDefinition,
    statuses: &[String],
) -> ToolDefinition {
    if tool.name != "update_task_status" || statuses.is_empty() {
        return tool;
    }

    let joined = statuses.join(", ");
    tool.description = format!("Update a task's status. Valid statuses: {joined}.");

    // `get_mut` rather than `[...]` indexing: `Value`'s `IndexMut` inserts a
    // `Null` at a missing key, which would leave a stray `"properties": null`
    // behind on a shape this does not match. Mirrors
    // `with_declared_field_values`' reasoning.
    if let Some(status) = tool
        .parameters_schema
        .get_mut("properties")
        .and_then(|properties| properties.get_mut("status"))
        .filter(|status| status.is_object())
    {
        status["enum"] = json!(statuses);
        status["description"] = json!(format!("New status value. One of: {joined}."));
    }
    tool
}

/// Hold a tool's existing-type parameter (see
/// [`Tool::existing_type_parameter`]) to `offered`, the types this turn's
/// matched skills link to, as a JSON Schema `enum`.
///
/// The tool schema is the channel ADR-064 rule 1 measures best for a stated
/// constraint. It is a statement rather than a hard stop on the locked model,
/// whose grammar constrains the call envelope and not the argument body
/// (ADR-056), so dispatch refuses what the `enum` excludes — see
/// [`off_menu_type`].
///
/// The parameter's description is replaced along with it. The static one
/// names types the `enum` may exclude (`'text'`, `'task'`) and sends the
/// model to the `EXISTING SCHEMAS` block, which can list more types than the
/// set: two statements about one parameter that disagree would weaken the
/// channel the constraint is stated in.
///
/// A no-op for a tool with no such parameter, so callers can map it over the
/// whole list.
pub(crate) fn with_offered_types(mut tool: ToolDefinition, offered: &[String]) -> ToolDefinition {
    let Some(parameter) = existing_type_parameter_tool(&tool.name) else {
        return tool;
    };
    let optional = !existing_type_parameter_is_required(&tool);
    // `get_mut` rather than `[...]` indexing, for the reason
    // `with_declared_field_values` gives.
    if let Some(declared) = tool
        .parameters_schema
        .get_mut("properties")
        .and_then(|properties| properties.get_mut(parameter))
        .filter(|declared| declared.is_object())
    {
        declared["enum"] = json!(offered);
        // "These type ids" is the `enum` beside this text. "The listed ids"
        // could be read as the resident `EXISTING SCHEMAS` block, which can
        // list more.
        let role = held_parameter_role(&tool.name);
        let omit = if optional {
            " Omit to search all types."
        } else {
            ""
        };
        declared["description"] = json!(format!(
            "{role}: one of these type ids, copied exactly. No other type applies to this \
             request.{omit}"
        ));
    }
    tool
}

/// What a tool's existing-type parameter is for, as the opening of the
/// description [`with_offered_types`] gives it.
fn held_parameter_role(tool_name: &str) -> &'static str {
    match Tool::from_name(tool_name) {
        Some(Tool::CreateNode) => "The type of the new record",
        Some(Tool::SearchNodes) => "Filter to one type",
        Some(Tool::ResolveQuery) => "The type to resolve against",
        Some(Tool::UpdateSchema) => "The schema to update",
        // Every tool with an existing-type parameter is named above, which
        // `a_held_parameters_description_agrees_with_its_enum` asserts.
        _ => "The type",
    }
}

/// Whether `tool` lists its existing-type parameter (see
/// [`Tool::existing_type_parameter`]) as required. False for a tool with no
/// such parameter.
pub(crate) fn existing_type_parameter_is_required(tool: &ToolDefinition) -> bool {
    let Some(parameter) = existing_type_parameter_tool(&tool.name) else {
        return false;
    };
    tool.parameters_schema
        .get("required")
        .and_then(|required| required.as_array())
        .is_some_and(|required| required.iter().any(|name| name == parameter))
}

/// The type a call names in its existing-type parameter when that type is
/// not in `offered`, or `None` when the call may run.
///
/// A call that names no type is not off the menu: an optional parameter may
/// be left out (`search_nodes` across every type), and a required one that is
/// missing is the tool's own error to report.
pub(crate) fn off_menu_type<'a>(
    tool_name: &str,
    args: &'a Value,
    offered: &[String],
) -> Option<&'a str> {
    let named = args
        .get(existing_type_parameter_tool(tool_name)?)?
        .as_str()
        .filter(|named| !named.trim().is_empty())?;
    (!offered.iter().any(|id| id == named)).then_some(named)
}

/// The one offered type id that a call's existing-type parameter names by its
/// display name, with the parameter's name, or `None` when it names an offered
/// id exactly or no single offered type.
///
/// The model copies the quoted display name from the `EXISTING SCHEMAS` line
/// (`feature_spec "feature spec"`) as often as the id. A type id is derived
/// from its name, so the two agree once both are normalized (case and
/// separators are ignored). A type whose display name differs from its derived
/// id is not resolved. Resolving here
/// does what the parameter's description asks and stays inside `offered`: a
/// name that matches no offered type, or more than one, is left for
/// [`off_menu_type`] to refuse.
pub(crate) fn resolve_display_name<'a>(
    tool_name: &str,
    args: &Value,
    offered: &'a [String],
) -> Option<(&'static str, &'a str)> {
    let parameter = existing_type_parameter_tool(tool_name)?;
    let named = args.get(parameter)?.as_str()?;
    if offered.iter().any(|id| id == named) {
        return None;
    }
    let key = nodespace_core::services::normalize_schema_id(named);
    if key.is_empty() {
        return None;
    }
    let mut matches = offered
        .iter()
        .filter(|id| nodespace_core::services::normalize_schema_id(id) == key);
    let found = matches.next()?;
    matches
        .next()
        .is_none()
        .then_some((parameter, found.as_str()))
}

/// A second name the executor accepts for a node id parameter called `id`
/// (the `alias` on [`AgentUpdateNodeParams`]). [`held_node_id`] reads it for
/// every held tool, which is right while `update_node` is the only one: a
/// tool added to [`Tool::held_node_id_parameter`] has to be checked for the
/// aliases its own parameters accept.
const NODE_ID_ALIAS: &str = "node_id";

/// The id of the node a call changes, for a tool held by that node's type
/// (see [`Tool::held_node_id_parameter`]), or `None` when the tool is not one
/// or the call carries no usable id.
///
/// Read the way the executor reads it, so the node checked is the node
/// changed: under the parameter's alias as well as its name, and through
/// [`node_id_arg`] (trimmed, without the `nodespace://` prefix or prose
/// around a single UUID).
pub(crate) fn held_node_id(tool_name: &str, args: &Value) -> Option<String> {
    let parameter = held_node_id_parameter_tool(tool_name)?;
    args.get(parameter)
        .or_else(|| args.get(NODE_ID_ALIAS))
        .and_then(|id| id.as_str())
        .map(node_id_arg)
        .filter(|id| !id.trim().is_empty())
}

/// `node_type` when it is not in `offered`, or `None` when a call on a node
/// of that type may run.
///
/// The set already holds the linked types' subtypes, so this is membership.
/// A node whose type is unknown is not off the menu: it could not be found,
/// and that is the tool's own error to report.
pub(crate) fn off_menu_node_type<'a>(
    node_type: Option<&'a str>,
    offered: &[String],
) -> Option<&'a str> {
    node_type.filter(|node_type| !offered.iter().any(|id| id == node_type))
}

fn def_create_relationship() -> ToolDefinition {
    ToolDefinition {
        name: "create_relationship".into(),
        description: "Record a named relationship between two existing records, given both ids. Use \
            this whenever the user describes one record standing in a relation to another — \
            superseding, blocking, belonging to — rather than writing that relation into a text field."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "from_id": {
                    "type": "string",
                    "description": "Id of the record that acts — the one doing the superseding, blocking, or belonging. Copied exactly from a tool result."
                },
                "to_id": {
                    "type": "string",
                    "description": "Id of the record acted upon — the one being superseded, blocked, or belonged to. Copied exactly from a tool result."
                },
                // Stated as prose rather than a JSON `enum`, deliberately —
                // ADR-064 rule 1 otherwise prefers the schema channel, because
                // a stated constraint measurably outperforms prose. It cannot
                // apply here: the legal set is SOURCE-NODE-DEPENDENT (whatever
                // that node's own type declares, plus the four universals), so
                // no static list is correct for every call. An enum naming only
                // the universals would be wrong in the other direction —
                // forbidding the schema-declared names this parameter exists to
                // encourage.
                "relationship_type": {
                    "type": "string",
                    "description": "The relation's name, lowercase snake_case. Must be either a relationship DECLARED on the source record's own type (e.g. 'supersedes', 'has_task'), or one of these four universal names, which are legal between any two records: member_of, has_child, mentions, has_role. Any other name is rejected — when no declared relation fits, use 'mentions'."
                },
                "edge_data": {
                    "type": "object",
                    "description": "Optional attributes of the link itself, as a JSON object, e.g. {\"offered\": true} on a skill's applies_to link. Leave it out for a plain link. A link that already exists is not changed by create_relationship: use update_relationship for that."
                }
            },
            "required": ["from_id", "to_id", "relationship_type"]
        }),
    }
}

fn def_get_related_nodes() -> ToolDefinition {
    ToolDefinition {
        name: "get_related_nodes".into(),
        description: "Get nodes related to a given node. Defaults to 'mentions' relationship type if not specified. Pass the name shown after '~>' in an EXISTING SCHEMAS line, from a node of the type that line describes or, usually, from a node of its target type (direction 'both'); its declared reverseName also works from the target. A name that does not apply is rejected with an error listing the ones that do. Use this — not search_nodes's 'filters' — for any name shown after '~>' in an EXISTING SCHEMAS line; that syntax marks a relationship, and 'filters' only accepts a type's own fields.".into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Node ID to find relations for"
                },
                "relationship_type": {
                    "type": "string",
                    "description": "Relationship name to traverse (default: 'mentions'). Accepts a schema relationship's forward name, or its declared reverseName to traverse the inverse edge (e.g. 'decisions' from a person, where adr declares decided_by -> person with reverseName 'decisions'). A name declared in neither direction is rejected with an error naming the ones that work. A reverseName already fixes the direction, so 'direction' is then ignored."
                },
                "direction": {
                    "type": "string",
                    "enum": ["in", "out", "both"],
                    "description": "Which end to read from, relative to relationship_type (default: both). Only matters for a forward name: 'in' returns nodes whose edge points at this node, 'out' nodes this node's edge points to. Ignored when relationship_type is a reverseName or built-in inverse (e.g. 'decisions', 'child_of') — that name already fixes the direction, and each related node is returned once."
                }
            },
            "required": ["id"]
        }),
    }
}

fn def_search_skills() -> ToolDefinition {
    ToolDefinition {
        name: "search_skills".into(),
        description: "Search registered skills by describing your intent. Returns up to 3 matches sorted by relevance, each with name, use_for (the requests the skill handles), confidence (0-1), tools, and instructions. \
            When you receive results: judge each candidate against the understood intent — pick one and emit its typed action in this same turn, OR ask the user to clarify (offering the candidates as concrete options). \
            Empty result = no skill matches — proceed with general tools or fall through to semantic_search. \
            Skip this tool for conversational replies; call it when the user wants to find, create, update, delete, or connect something.".into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Natural-language description of what you need to do (can differ from the user's exact wording)"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum skills to return (default 3, max 10)"
                }
            },
            "required": ["query"]
        }),
    }
}

fn def_create_schema() -> ToolDefinition {
    ToolDefinition {
        name: "create_schema".into(),
        description: "Define a new entity type with its fields. Use when the user describes a kind of \
            record the workspace does not track yet, not a single instance of an existing kind. The \
            top-level 'name' parameter is REQUIRED — it is the display name of the entity type, in \
            the user's own words. \
            The schema ID is auto-generated as lowercase kebab-case from name (e.g. 'Release Plan' → 'release-plan'). \
            After creation, use this ID as node_type when creating instances. The example shows one \
            field per detail the user mentioned, including a pointer at another record (e.g. \"blocks \
            another ticket\") as a field rather than a second type. Example call: {\"name\": \"Ticket\", \
            \"fields\": [{\"name\": \"status\", \"type\": \"enum\", \"required\": true, \"coreValues\": \
            [{\"value\": \"ready_for_dev\", \"label\": \"Ready for Dev\"}, {\"value\": \"in_dev\", \
            \"label\": \"In Dev\"}, {\"value\": \"done\", \"label\": \"Done\"}]}, {\"name\": \"assignee\", \
            \"type\": \"text\"}, {\"name\": \"blocks\", \"type\": \"text\"}]}. \
            FIELDS: Every node already has a built-in content/title — do NOT add a 'name' or 'title' entry to the fields array. \
            EXCEPTION: if title_template references '{name}' (e.g. title_template='{name} ({status})'), \
            you MUST define 'name' as a text field so the template can reference it. \
            Only define type-specific fields. If a field maps to an existing node type, define it as a relationship instead.".into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    // No worked example here, deliberately. This description
                    // used to read `(e.g. "Ticket", "ADR")`, and the model
                    // adopted "ADR" as the created type's actual name on a
                    // request whose text said "architecture decision records"
                    // and never abbreviated it — 3/3. Genericising the
                    // *guidance*'s own worked example changed nothing and
                    // deleting it changed nothing; a prompt dump found the
                    // token here, in the schema, and removing it fixed the
                    // name 3/3.
                    //
                    // `'adr'` still appears in three other model-facing
                    // descriptions reaching the same prompt — `create_node`'s
                    // `node_type`, `create_schema`'s `relationships.targetType`,
                    // and `update_schema`'s `schema_id` — and the fix measured
                    // clean with all three present. They are not the same
                    // defect: each names an id that must ALREADY exist and says
                    // so ("do NOT invent types that don't exist yet"), so the
                    // example illustrates a format rather than offering a value
                    // to adopt. This parameter names the thing being CREATED,
                    // which is what made its example answerable.
                    //
                    // MEASURED, not just predicted (see
                    // goldens/ablation/must-exist-id-{baseline,armA,armB}.toml):
                    // the three survivors are inert in BOTH directions — the
                    // literal token "adr" never appeared in 27/27 tool calls
                    // against a type deliberately chosen to be conceptually
                    // adjacent to "ADR", and removing the example outright
                    // (armB) produced the identical result to keeping it
                    // (baseline) or neutralising it (armA). Kept as-is; no
                    // measured reason to remove them.
                    //
                    // The rule, stated so it survives without the measurement:
                    // an example in a description for a value the model is
                    // choosing supplies a candidate answer. Say what the value
                    // IS instead. An example for a value the model must copy
                    // from context that already displays it (an id already
                    // shown elsewhere in the prompt) illustrates format, and on
                    // this measurement was redundant with that context rather
                    // than merely harmless.
                    "description": "Display name for the entity type, in the user's own words, singular."
                },
                "description": {
                    "type": "string",
                    "description": "Brief prose summary of what this entity type represents. This is NOT parsed into fields — define every field explicitly in \"fields\"."
                },
                "fields": {
                    "type": "array",
                    "description": "REQUIRED. Every field this type needs, listed explicitly here, even if empty ([]) — do not include a title or name field, every record already has a title. A detail with no field is silently lost, so work through the user's message and check each detail against this list before calling. Only use for scalar properties (text, number, date, enum, boolean). Do NOT use for references to other node types — use relationships instead.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string", "description": "Field name, lowercase snake_case (e.g. 'status', 'due_date') — the storage key. Not shown to the user; see 'friendlyName' for that." },
                            "friendlyName": { "type": "string", "description": "The display label shown to the user. Optional — omit it and one is derived from 'name' automatically (e.g. 'due_date' -> 'Due Date'). Set it explicitly only when the derived label would read wrong, e.g. an abbreviation ('poc' -> 'Point of Contact')." },
                            "type": { "type": "string", "description": "Field type: text, number, date, enum, array, object, boolean, link (a web link: a title and a URL)" },
                            "required": { "type": "boolean", "description": "Whether every record of this type must carry a value" },
                            "indexed": { "type": "boolean", "description": "Whether to index for search/filter" },
                            "description": { "type": "string", "description": "What this field means and how it's used — real semantic content (purpose, expected values, an example), not a short label (that's 'friendlyName'). Prefer more detail over less." },
                            "unique": { "type": "boolean", "description": "Set true when each instance should have a distinct value for this field (e.g. an email or a ticket key). ADVISORY ONLY — does not block or reject duplicate writes; it only lets the system suggest an existing likely-duplicate node when a new value collides." },
                            "uniqueCaseInsensitive": { "type": "boolean", "description": "Like 'unique', but case-insensitive — use for fields like email or username where case shouldn't matter. ADVISORY ONLY — does not block or reject duplicate writes; it only lets the system suggest an existing likely-duplicate node when a new value collides. Do not set both 'unique' and 'uniqueCaseInsensitive' on the same field." },
                            "coreValues": {
                                "type": "array",
                                "description": "The field's fixed list of values when type=\"enum\", as {value, label} pairs. Use lowercase values (e.g., 'active' not 'Active'). An enum field sent with no values is created as a text field.",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "value": { "type": "string" },
                                        "label": { "type": "string" }
                                    }
                                }
                            }
                        },
                        "required": ["name", "type"]
                    }
                },
                "title_template": {
                    "type": "string",
                    "description": "Template for auto-generating node titles. Use {field_name} placeholders. RULE: every {field_name} token MUST have a matching entry in the fields array — if you write '{name}' here, you MUST add {\"name\": \"name\", \"type\": \"text\"} to fields. Missing fields cause a validation error."
                },
                "relationships": {
                    "type": "array",
                    "description": "Relationships to other node types. Use instead of array fields when referencing existing types (e.g., ticket has_task task).",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string", "description": "Relationship name, lowercase snake_case (e.g. 'supersedes', 'blocks', 'assigned_to')" },
                            "targetType": { "type": "string", "description": "Target node type ID — MUST be an existing type from the EXISTING SCHEMAS list (e.g., 'task', 'ticket', 'adr'). Do NOT invent types that don't exist yet." },
                            "direction": { "type": "string", "enum": ["out", "in"], "description": "Direction: 'out' (this→target, default) or 'in' (target→this)" },
                            "cardinality": { "type": "string", "enum": ["one", "many"], "description": "Cardinality: 'one' or 'many' (default)" },
                            "reverseName": { "type": "string", "description": "REQUIRED. What this edge is called read from the target's end — one edge is stored and read from both sides, so it needs a name from each. Choose it: plural where the target may hold many (an invoice billed_to a customer reads back as 'invoices', NOT 'Invoice (Customer)')." },
                            "reverseCardinality": { "type": "string", "enum": ["one", "many"], "description": "REQUIRED. How many sources may point at one target: 'one' or 'many'. An invoice billed_to one customer, where a customer may have many invoices, is cardinality 'one' with reverseCardinality 'many'." },
                            "description": { "type": "string", "description": "What this relationship represents" },
                            "edgeFields": {
                                "type": "array",
                                "description": "Attributes carried on the edge itself, not on either node — use for facts about the CONNECTION (an access level on a membership, a billing date on an invoice link), never for facts about a node (those go in that type's own fields). Give an edge field a fixed vocabulary the same way a node field does: {\"name\": \"access\", \"type\": \"enum\", \"coreValues\": [{\"value\": \"owner\", \"label\": \"Owner\"}, {\"value\": \"editor\", \"label\": \"Editor\"}, {\"value\": \"viewer\", \"label\": \"Viewer\"}]}. coreValues is REQUIRED when type=\"enum\" and REJECTED on any other type; a default must be one of the declared values; values must be unique. Edge enums are closed — there is no userValues/extensible. An undeclared value is rejected when an edge is created or edited, not stored. Only relationships you declare can carry edgeFields — the built-in structural names (member_of, has_child, mentions, has_role) are reserved and cannot take one. required/default are recorded but NOT enforced at write time: an omitted enum key is stored absent, never filled in from default.",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "name": { "type": "string", "description": "Edge field name, lowercase snake_case — the storage key." },
                                        "type": { "type": "string", "description": "Field type: text, number, date, enum, boolean" },
                                        "coreValues": {
                                            "type": "array",
                                            "description": "REQUIRED and must be non-empty when type=\"enum\" — an enum edge field with no values always fails validation. Rejected on any other type. Array of {value, label} pairs (e.g. {\"value\": \"owner\", \"label\": \"Owner\"}); use lowercase values (e.g. 'owner' not 'Owner')."
                                        },
                                        "required": { "type": "boolean", "description": "Recorded but NOT enforced when an edge is written — an omitted key is stored absent, not rejected." },
                                        "default": { "description": "Must be one of coreValues' declared values on an enum field. Recorded but NOT applied to an edge that omits this key — do not rely on it to supply a value." }
                                    },
                                    "required": ["name", "type"]
                                }
                            }
                        },
                        "required": ["name", "targetType", "direction", "cardinality", "reverseName", "reverseCardinality"]
                    }
                }
            },
            "required": ["name", "fields"]
        }),
    }
}

fn def_update_schema() -> ToolDefinition {
    ToolDefinition {
        name: "update_schema".into(),
        description: "Modify an existing schema type: add/remove/rename fields, relabel a field's display name without renaming it, append values to an existing enum field (add_field_values), add/remove relationships, update description or title_template. Use rename_fields to rename a field's storage key — it migrates all existing node property data to the new key and updates the schema definition; the same rename_fields list also handles a display-only relabel (see its own description for the difference).".into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "schema_id": {
                    "type": "string",
                    "description": "ID of the schema to update (e.g. 'ticket', 'adr')"
                },
                "description": {
                    "type": "string",
                    "description": "New description of the SCHEMA TYPE ITSELF, not of any one field — a summary of what this entity type represents. Optional."
                },
                "title_template": {
                    "type": "string",
                    "description": "New title template using {field_name} placeholders (e.g. '{name} ({status})'). All referenced fields must exist in the schema."
                },
                "add_fields": {
                    "type": "array",
                    "description": "Fields to add",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string", "description": "Field name, lowercase snake_case — the storage key. Not shown to the user; see 'friendlyName' for that." },
                            "friendlyName": { "type": "string", "description": "The display label shown to the user. Optional — omit it and one is derived from 'name' automatically. Set it explicitly only when the derived label would read wrong." },
                            "type": { "type": "string", "description": "text, number, date, enum, boolean, link (a web link: a title and a URL)" },
                            "description": { "type": "string", "description": "What this field means and how it's used — real semantic content (purpose, expected values, an example), not a short label (that's 'friendlyName'). Prefer more detail over less." },
                            "unique": { "type": "boolean", "description": "Set true when each instance should have a distinct value for this field (e.g. an email or SKU). ADVISORY ONLY — does not block or reject duplicate writes; it only lets the system suggest an existing likely-duplicate node when a new value collides." },
                            "uniqueCaseInsensitive": { "type": "boolean", "description": "Like 'unique', but case-insensitive — use for fields like email or username where case shouldn't matter. ADVISORY ONLY — does not block or reject duplicate writes; it only lets the system suggest an existing likely-duplicate node when a new value collides. Do not set both 'unique' and 'uniqueCaseInsensitive' on the same field." },
                            "coreValues": {
                                "type": "array",
                                "description": "The field's fixed list of values when type=\"enum\", as {value, label} pairs. An enum field sent with no values is added as a text field.",
                                "items": { "type": "object", "properties": { "value": { "type": "string" }, "label": { "type": "string" } } }
                            }
                        },
                        "required": ["name", "type"]
                    }
                },
                "remove_fields": {
                    "type": "array",
                    "description": "Field names to remove",
                    "items": { "type": "string" }
                },
                "add_field_values": {
                    "type": "array",
                    "description": "Append new choices to an EXISTING enum field's vocabulary (e.g. a 'backlog' status on task). This is NOT add_fields — add_fields declares a new field and leaves the existing one's choices unchanged. Only a field declared extensible: true AND type 'enum' can be extended. Do not try to pre-verify that — no tool here reports a field's extensible flag — just make the call; a rejection names the exact reason and nothing is partially applied. New values go to user_values; core_values is never written. The call is rejected outright — nothing merged or overwritten — if the field is missing, not extensible, not an enum, or if any value string already exists in core_values or user_values. Collision is checked on 'value', never 'label' (two values may share a label).",
                    "items": {
                        "type": "object",
                        "properties": {
                            "field": { "type": "string", "description": "Name of the existing enum field to extend (e.g. 'status')." },
                            "values": {
                                "type": "array",
                                "description": "Values to append, as {value, label} pairs — e.g. [{\"value\": \"backlog\", \"label\": \"Backlog\"}]. Use lowercase value strings with readable labels, the same convention as coreValues.",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "value": { "type": "string", "description": "The stored string, lowercase snake_case (e.g. 'in_review')." },
                                        "label": { "type": "string", "description": "Display label (e.g. 'In Review')." }
                                    },
                                    "required": ["value", "label"]
                                }
                            }
                        },
                        "required": ["field", "values"],
                        "additionalProperties": false
                    }
                },
                "rename_fields": {
                    "type": "array",
                    "description": "Two operations, told apart by 'from'/'to': DIFFERENT values rename the field's storage key (rekeys all existing node data; breaking for title_template/query filters). SAME value + 'friendlyName' set relabels the display only (no data touched). The two can combine in one entry. Renaming to an existing field name is rejected. Processed before add_fields/remove_fields.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "from": { "type": "string", "description": "Current field name" },
                            "to": { "type": "string", "description": "New field name — pass the SAME value as 'from' for a display-only relabel that changes friendlyName without renaming anything or migrating data." },
                            "friendlyName": { "type": "string", "description": "New display label for this field. Optional when 'from' != 'to' (an identity rename that also wants an updated label). REQUIRED when 'from' == 'to' — that combination with no friendlyName changes nothing and is rejected." }
                        },
                        "required": ["from", "to"],
                        "additionalProperties": false
                    }
                },
                "add_relationships": {
                    "type": "array",
                    "description": "Relationships to add",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" },
                            "targetType": { "type": "string" },
                            "direction": { "type": "string", "enum": ["out", "in"] },
                            "cardinality": { "type": "string", "enum": ["one", "many"] },
                            "reverseName": { "type": "string", "description": "REQUIRED. What this edge is called read from the target's end — one edge is stored and read from both sides, so it needs a name from each. Choose it: plural where the target may hold many (an invoice billed_to a customer reads back as 'invoices', NOT 'Invoice (Customer)')." },
                            "reverseCardinality": { "type": "string", "enum": ["one", "many"], "description": "REQUIRED. How many sources may point at one target: 'one' or 'many'. An invoice billed_to one customer, where a customer may have many invoices, is cardinality 'one' with reverseCardinality 'many'." },
                            "edgeFields": {
                                "type": "array",
                                "description": "Attributes carried on the edge itself, not on either node — use for facts about the CONNECTION (an access level on a membership, a billing date on an invoice link), never for facts about a node (those go in that type's own fields). Give an edge field a fixed vocabulary the same way a node field does: {\"name\": \"access\", \"type\": \"enum\", \"coreValues\": [{\"value\": \"owner\", \"label\": \"Owner\"}, {\"value\": \"editor\", \"label\": \"Editor\"}, {\"value\": \"viewer\", \"label\": \"Viewer\"}]}. coreValues is REQUIRED when type=\"enum\" and REJECTED on any other type; a default must be one of the declared values; values must be unique. Edge enums are closed — there is no userValues/extensible. An undeclared value is rejected when an edge is created or edited, not stored. Only relationships you declare can carry edgeFields — the built-in structural names (member_of, has_child, mentions, has_role) are reserved and cannot take one. required/default are recorded but NOT enforced at write time: an omitted enum key is stored absent, never filled in from default.",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "name": { "type": "string", "description": "Edge field name, lowercase snake_case — the storage key." },
                                        "type": { "type": "string", "description": "Field type: text, number, date, enum, boolean" },
                                        "coreValues": {
                                            "type": "array",
                                            "description": "REQUIRED and must be non-empty when type=\"enum\" — an enum edge field with no values always fails validation. Rejected on any other type. Array of {value, label} pairs (e.g. {\"value\": \"owner\", \"label\": \"Owner\"}); use lowercase values (e.g. 'owner' not 'Owner')."
                                        },
                                        "required": { "type": "boolean", "description": "Recorded but NOT enforced when an edge is written — an omitted key is stored absent, not rejected." },
                                        "default": { "description": "Must be one of coreValues' declared values on an enum field. Recorded but NOT applied to an edge that omits this key — do not rely on it to supply a value." }
                                    },
                                    "required": ["name", "type"]
                                }
                            }
                        },
                        "required": ["name", "targetType", "direction", "cardinality", "reverseName", "reverseCardinality"]
                    }
                },
                "remove_relationships": {
                    "type": "array",
                    "description": "Relationship names to remove",
                    "items": { "type": "string" }
                },
                "add_context_paths": {
                    "type": "array",
                    "description": "Context paths to add: what get_node_context returns with a node of this type without being asked. Each path is relationship names joined by '.', followed from the node: \"project\" reaches its project, \"spec.decisions\" the decisions of its spec. Each name must already be a relationship of the type it is followed from (or that relationship's reverse name); a path that is not is rejected, and nothing is changed.",
                    "items": { "type": "string" }
                },
                "remove_context_paths": {
                    "type": "array",
                    "description": "Context paths to remove, written as they were added (e.g. \"spec.decisions\").",
                    "items": { "type": "string" }
                },
                "force": {
                    "type": "boolean",
                    "description": "Set true only to repeat a call that was refused because the change would leave saved queries or plays naming a field that is gone or would affect active plays, and only after the user has agreed to it."
                }
            },
            "required": ["schema_id"]
        }),
    }
}

fn def_delete_node() -> ToolDefinition {
    ToolDefinition {
        name: "delete_node".into(),
        description: "Delete a node from the knowledge graph by its ID, along with everything nested under it. The user is asked to confirm before anything is removed; call it once for each record the request covers.".into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Node ID to delete"
                }
            },
            "required": ["id"]
        }),
    }
}

fn def_add_comment() -> ToolDefinition {
    ToolDefinition {
        name: "add_comment".into(),
        description: "Add a comment to a node, on the whole node or, with 'quote', on the part \
            of its text the quote covers. The node itself is not changed. Returns the new \
            comment's 'id' and 'version'. Not safe to repeat: a second call adds a second \
            comment, so after an unclear outcome read the node's comments with get_node \
            before trying again. Not for answering what is already said in the node's \
            comments, such as a question someone asked there: reply_to_comment does that, \
            under the comment, and add_comment would start a separate thread."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "node_id": {
                    "type": "string",
                    "description": "Id of the node the comment is on, copied exactly from a tool result."
                },
                "content": {
                    "type": "string",
                    "description": "The comment's text (markdown)."
                },
                "quote": {
                    "type": "string",
                    "description": "Comment on this part of the node's text instead of the whole node: words copied exactly from the node's text as it reads, without markdown syntax. Refused, saying which, when it does not occur in the text or occurs more than once: then quote more words, or omit it. Omit it for a comment on the whole node."
                }
            },
            "required": ["node_id", "content"]
        }),
    }
}

fn def_reply_to_comment() -> ToolDefinition {
    ToolDefinition {
        name: "reply_to_comment".into(),
        description: "Reply to a comment, after its other replies. 'comment_id' is a comment's \
            id from get_node with comments=true; a reply cannot itself be replied to, so to \
            answer a reply, reply to the comment it is under. Returns the reply's 'id' and \
            'version'. Not safe to repeat: a second call adds a second reply."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "comment_id": {
                    "type": "string",
                    "description": "Id of the comment replied to, copied exactly from a tool result."
                },
                "content": {
                    "type": "string",
                    "description": "The reply's text (markdown)."
                }
            },
            "required": ["comment_id", "content"]
        }),
    }
}

fn def_edit_comment() -> ToolDefinition {
    ToolDefinition {
        name: "edit_comment".into(),
        description: "Replace the whole text of a comment or a reply. The node it is on is not \
            changed. Returns its new 'version'."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Id of the comment or reply, copied exactly from get_node with comments=true."
                },
                "content": {
                    "type": "string",
                    "description": "The new text (markdown), in full."
                },
                "version": {
                    "type": "integer",
                    "description": "The comment's version as last read: the edit is refused if it has changed since. Omit to edit the current version."
                }
            },
            "required": ["id", "content"]
        }),
    }
}

fn def_delete_comment() -> ToolDefinition {
    ToolDefinition {
        name: "delete_comment".into(),
        description: "Delete a comment together with its replies, or delete one reply. The user \
            is asked to confirm before anything is removed. Refused for a node that is not a \
            comment or a reply: the node a comment is on is deleted with delete_node."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Id of the comment or reply, copied exactly from get_node with comments=true."
                }
            },
            "required": ["id"]
        }),
    }
}

fn def_list_conflicts() -> ToolDefinition {
    ToolDefinition {
        name: "list_conflicts".into(),
        description: "List records from the conflict journal — durable evidence that two nodes collide \
            (e.g. two active nodes share a unique field's value, or two collections share a name). \
            Read-only; does not change anything. Filter by status/kind, or pass 'node' to list only the \
            conflicts naming a specific node as a participant. Use get_conflict to see the full detail \
            and any prior resolution for one record.".into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "status": {
                    "type": "string",
                    "enum": ["open", "resolved", "dismissed"],
                    "description": "Filter by resolution status. Omit for every status."
                },
                "kind": {
                    "type": "string",
                    "enum": ["unique_field_collision", "collection_name_collision"],
                    "description": "Filter by conflict kind. Omit for every kind."
                },
                "node": {
                    "type": "string",
                    "description": "List only conflicts naming this node id as a participant. When set, status/kind/limit are ignored."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of records to return. Ignored when 'node' is set."
                }
            }
        }),
    }
}

fn def_get_conflict() -> ToolDefinition {
    ToolDefinition {
        name: "get_conflict".into(),
        description: "Get one conflict record by its own id, including its kind-specific evidence \
            ('detail') and, if already resolved or dismissed, the resolution that was applied. \
            Read-only."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "conflict_id": {
                    "type": "string",
                    "description": "Conflict record id, from list_conflicts"
                }
            },
            "required": ["conflict_id"]
        }),
    }
}

fn def_dismiss_conflict() -> ToolDefinition {
    ToolDefinition {
        name: "dismiss_conflict".into(),
        description: "Acknowledge a conflict as acceptable, without changing either participant node. \
            Use when the collision is expected and not actually a problem (e.g. two people genuinely \
            share a mailbox). Performs the dismissal immediately when called — only call this once the \
            user's intent to dismiss this specific conflict is clear. A dismissed conflict will not be \
            re-raised by future detection.".into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "conflict_id": {
                    "type": "string",
                    "description": "Conflict record id, from list_conflicts"
                }
            },
            "required": ["conflict_id"]
        }),
    }
}

fn def_adopt_existing_conflict() -> ToolDefinition {
    ToolDefinition {
        name: "adopt_existing_conflict".into(),
        description: "Resolve a conflict by continuing with an already-existing node instead of the new \
            one, without deleting or modifying either node. Use when the user means the existing record, \
            not a new one. Performs the resolution immediately when called — only call this once the \
            user's intent is clear about which node ('keep') to continue with.".into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "conflict_id": {
                    "type": "string",
                    "description": "Conflict record id, from list_conflicts"
                },
                "keep": {
                    "type": "string",
                    "description": "Node id to keep — the conflict's other participant is set aside"
                }
            },
            "required": ["conflict_id", "keep"]
        }),
    }
}

fn def_merge_conflict() -> ToolDefinition {
    ToolDefinition {
        name: "merge_conflict".into(),
        description: "Merge a losing node into a surviving node: unions their properties onto the \
            survivor (the survivor's value wins any overlap, and the loser's overwritten values are kept \
            in the resolution record, never silently discarded), re-points every relationship edge from \
            the loser to the survivor, and archives the loser. This is the one irreversible-feeling action \
            in the conflict journal — it changes graph structure immediately when called and is never \
            performed automatically at any confidence level. Only call this once the user has explicitly \
            confirmed which node should survive and which should be merged away. Use get_conflict or \
            get_node first to confirm which participant is which.".into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "survivor_id": {
                    "type": "string",
                    "description": "Node id to keep — receives the union of properties and every re-pointed edge"
                },
                "loser_id": {
                    "type": "string",
                    "description": "Node id to merge away — archived after the merge"
                },
                "conflict_id": {
                    "type": "string",
                    "description": "The open conflict record this merge resolves, closed as resolved in the same transaction. Optional."
                }
            },
            "required": ["survivor_id", "loser_id"]
        }),
    }
}

fn def_create_nodes_from_markdown() -> ToolDefinition {
    ToolDefinition {
        name: "create_nodes_from_markdown".into(),
        description: "Import a markdown document and create a hierarchy of nodes. Headings become parent nodes, content becomes child nodes.".into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "markdown": {
                    "type": "string",
                    "description": "Markdown content to import as nodes"
                },
                "parent_id": {
                    "type": "string",
                    "description": "Optional parent node ID to attach the import under"
                },
                "collection": {
                    "type": "string",
                    "description": "Optional collection path to add imported nodes to"
                }
            },
            "required": ["markdown"]
        }),
    }
}

fn def_get_workflow_state() -> ToolDefinition {
    ToolDefinition {
        name: "get_workflow_state".into(),
        description: "Evaluate a node against every active Play automation rule that could \
            apply to its type, and report which rule conditions are satisfied, which are not \
            yet met, and which reference something unresolvable (likely a typo in the rule's \
            condition — will never resolve no matter what the graph looks like). Use this to \
            help a user understand why a Play rule they expect to fire hasn't, or to check \
            what's still missing before it will. Scoped to this device only: whether a rule has \
            previously fired is not tracked anywhere, so this reports live condition state, not \
            execution history. A non-empty degraded_reasons means a lookup failed and the \
            result may be incomplete — never treat an unresolvable condition in it as a confirmed \
            typo. Read-only."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "node_id": {
                    "type": "string",
                    "description": "ID of the node to evaluate active Play rules against"
                }
            },
            "required": ["node_id"]
        }),
    }
}

fn def_get_play() -> ToolDefinition {
    ToolDefinition {
        name: "get_play".into(),
        description: "Read a Play automation: its rules with their descriptions, whether it is \
            switched on, and any suspension the engine recorded, together with the fields and \
            relationships of every type its rules reference. Rules that no longer decode come back \
            as stored, under `stored_rules`, with `decode_error` saying what is wrong. Read-only."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "ID of the play to read"
                }
            },
            "required": ["id"]
        }),
    }
}

fn def_run_query() -> ToolDefinition {
    // One filter item reads the same here as in `search_nodes`, so the item
    // schema is that tool's, with the flag a run-time narrowing may also set.
    // The path below is indexed, not checked: if `search_nodes`'s schema
    // moves, this builds an item holding `negate` alone. The tool's
    // registration test asserts the item still carries `operator`.
    let mut filter_item =
        def_search_nodes().parameters_schema["properties"]["filters"]["items"].clone();
    // The structure is `search_nodes`'s; the explanations are shortened. This
    // tool and `search_nodes` ride the same request on a lookup, so the long
    // form would be sent twice. The rules a model most often breaks stay:
    // `status` is a property, a filter narrows and never selects a field, and
    // a value is never null. The surface can also offer this tool without
    // `search_nodes`, so each text stands alone.
    for (key, description) in [
        (
            "type",
            "'property' for any schema field, status included; 'content' for node text; 'metadata' only for created_at, modified_at, node_type, content; 'relationship' for graph edges.",
        ),
        (
            "property",
            "Property key, e.g. \"status\".",
        ),
        (
            "value",
            "Value to compare: a string for dates (YYYY-MM-DD), an array for 'in'. A filter only narrows which nodes come back, every one with all its properties; never filter just to read a property. Never null: use the 'exists' operator to ask whether a property is set.",
        ),
        (
            "path",
            "For 'relationship' filters: the relationship names to follow, in order. [\"child_of\"] is the parent, [\"has_child\"] the children, [\"mentions\"] and [\"mentioned_by\"] the links; a schema-declared relationship or its reverseName works too.",
        ),
        (
            "node_id",
            "For 'relationship' filters: the node the path must reach, e.g. {\"path\": [\"child_of\"], \"node_id\": X} selects the children of X.",
        ),
    ] {
        filter_item["properties"][key]["description"] = json!(description);
    }
    filter_item["properties"]["negate"] = json!({
        "type": "boolean",
        "description": "Set true to keep the nodes this filter does NOT hold for, e.g. status not equal to 'done'. A node with no value for the property is kept too."
    });
    filter_item["properties"]["stored"] = json!({
        "type": "boolean",
        "description": "Property filters only. Set true to compare the value each node stores, not the value it reads as at the queried type: a task query reads an issue's 'changes_requested' as 'in_progress', and with stored it compares as 'changes_requested'."
    });

    ToolDefinition {
        name: "run_query".into(),
        description: "Run a saved query the user names — a stored view or queue such as \
            'Awaiting review' — and return the nodes it currently matches, with the query's own \
            filters, sorting and limit. Name it by its title or its id. Use this only when the \
            user refers to a saved query; to search by title, type or field values yourself, use \
            search_nodes. 'filters' narrows this one run (they are ANDed with the stored filters) \
            and never changes the saved query. An error naming several ids means more than one \
            saved query has that title: run the one you want by its id. A 'skills' entry in \
            the result is a procedure attached to the query: follow it when working on the \
            nodes returned. Set 'with_context' to get each node as get_node_context returns \
            it, in one call, each with its body: use it to pick up the next piece of work from \
            a queue. Read-only."
            .into(),
        parameters_schema: with_body_read_properties(json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "The saved query's title (e.g. 'Awaiting review') or its node id"
                },
                "filters": {
                    "type": "array",
                    "description": "Optional extra filters for this run only, applied on top of the saved query's own. Property names are fields of the type the saved query selects. Omit to run the query as saved.",
                    "items": filter_item
                },
                "limit": {
                    "type": "integer",
                    "description": "Return at most this many nodes. It can lower the saved query's own limit, not raise it."
                },
                "with_context": {
                    "type": "boolean",
                    "description": "Set true to return each node under 'items' with its body and what governs it: the related nodes its type's context paths reach, its 'node_version' for a write that names the version read, the ids of the skills that apply to it, and a 'version' to compare later with get_node_context. Each skill is listed once, under 'skills'. At most 50 items come back; pair it with a small 'limit', since the bodies after the first few are left out when they grow large."
                }
            },
            "required": ["query"]
        })),
    }
}

/// `schema` with the properties that say how a context read returns a node's
/// body added to it: the same on get_node_context and on run_query with
/// context.
fn with_body_read_properties(mut schema: Value) -> Value {
    let properties = &mut schema["properties"];
    properties["depth"] = json!({
        "type": "integer",
        "minimum": 1,
        "maximum": node_context_ops::MAX_BODY_DEPTH,
        "description": format!(
            "How many levels of the node's body to return: 1 is its direct children. Omit for {}, \
             enough for a document's sections and checklists. A body cut by it says so.",
            node_context_ops::DEFAULT_BODY_DEPTH
        )
    });
    properties["no_children"] = json!({
        "type": "boolean",
        "description": "Set true to leave the body out: the node, what governs it and its checkbox items alone. Not with 'depth'."
    });
    properties["format"] = json!({
        "type": "string",
        "enum": ["markdown", "json"],
        "description": "The body's form. \"markdown\" (the default): the node and its body as one markdown text, each node's id and version in an HTML comment above it. \"json\": the body as nested nodes under 'children', each with its id, type, content and node_version."
    });
    schema
}

fn def_get_node_context() -> ToolDefinition {
    ToolDefinition {
        name: "get_node_context".into(),
        description: "Read one node with its body and what governs it: the related nodes its \
            type's context paths reach, and the skills that apply to it. The node's body is \
            the nodes under it, under 'body': a task's sections and every acceptance criterion \
            under its Acceptance Criteria heading, a spec's sections, a document's paragraphs. \
            'paths' names more to follow from the node; each node a path reaches comes with \
            its fields and its checkbox items. Every node returned carries 'node_version' (in \
            markdown, the 'v' in the comment above it): pass it as 'version' to a write that \
            must not land on a node changed since this read. A \
            skill in 'skills' is a procedure or a standard: it is attached to a node listed \
            under 'attached_to', or to a saved query the node currently matches, listed under \
            'matched_queries'. Follow it when working on the node. 'version' changes when the \
            node, a node in its body, a returned node or one of those skills changes: read \
            again with 'version_only' to learn whether anything moved. The node carries \
            'comment_count', never the comments' text: read them with get_node and \
            comments=true. Use get_node for a node on its own. Read-only."
            .into(),
        parameters_schema: with_body_read_properties(json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Id of the node to read. Copied exactly from a tool result."
                },
                "paths": {
                    "type": "array",
                    "description": "Relationship paths to follow from the node. Each path is an array of relationship names walked in order: [\"project\"] reaches the node's project, [\"project\", \"tasks\"] the tasks of that project. A name is one the type of the node it is followed from declares, that relationship's reverse name, or a built-in one: has_child, child_of, member_of, mentions. A name that does not apply is rejected with an error listing the ones that do. Omit to follow the type's context paths alone.",
                    "items": {
                        "type": "array",
                        "items": { "type": "string" }
                    }
                },
                "version_only": {
                    "type": "boolean",
                    "description": "Set true to get the read's 'version' and nothing else, to compare with the version an earlier read returned. Pass the same 'paths', 'depth' and 'no_children' as that earlier read: a read with others has another version."
                }
            },
            "required": ["id"]
        })),
    }
}

fn def_delete_relationship() -> ToolDefinition {
    ToolDefinition {
        name: "delete_relationship".into(),
        description: "Remove a named relationship between two existing records, given both ids: \
            the reverse of create_relationship. Both records stay as they are; only the link \
            goes. Use this to unlink, detach or unassign one record from another."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "from_id": {
                    "type": "string",
                    "description": "Id of the record the relationship runs from, as it was given to create_relationship. Copied exactly from a tool result."
                },
                "to_id": {
                    "type": "string",
                    "description": "Id of the record the relationship runs to. Copied exactly from a tool result."
                },
                "relationship_type": {
                    "type": "string",
                    "description": "The relation's name, as it was created: a relationship declared on the source record's own type, or one of member_of, has_child, mentions, has_role."
                }
            },
            "required": ["from_id", "to_id", "relationship_type"]
        }),
    }
}

fn def_update_relationship() -> ToolDefinition {
    ToolDefinition {
        name: "update_relationship".into(),
        description: "Change attributes of a relationship that already exists between two \
            records, given both ids, such as setting or removing the offered mark on a skill's \
            applies_to link. The link and both records stay; only the attributes named change, \
            and the result lists the attributes before and after."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "from_id": {
                    "type": "string",
                    "description": "Id of the record the relationship runs from, as it was given to create_relationship. Copied exactly from a tool result."
                },
                "to_id": {
                    "type": "string",
                    "description": "Id of the record the relationship runs to. Copied exactly from a tool result."
                },
                "relationship_type": {
                    "type": "string",
                    "description": "The relation's name, as it was created, e.g. 'applies_to'."
                },
                "edge_data": {
                    "type": "object",
                    "description": "The attributes to change, as a JSON object. Only the keys given change and the link keeps every other attribute; a key set to null is removed. {\"offered\": true} sets the mark, {\"offered\": null} removes it."
                }
            },
            "required": ["from_id", "to_id", "relationship_type", "edge_data"]
        }),
    }
}

/// `update_play`'s parameter schema is where the rule shape is stated
/// (ADR-064 rule 1): the model reads it right before the call, and the
/// play-authoring skill's guidance does not restate it.
///
/// The shape is the one `nodespace_types::play` decodes. `rules` is replaced
/// whole, so its description says to send every rule; the suspension fields
/// and the lifecycle are not parameters, and the handler refuses them.
fn def_update_play() -> ToolDefinition {
    ToolDefinition {
        name: "update_play".into(),
        description: "Change a Play automation: replace its rules, set its one-line description, \
            or switch it on or off. Returns the updated play, or the problems that stopped the \
            write, each naming the rule and the part of it to fix."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "ID of the play to change"
                },
                "rules": {
                    "type": "array",
                    "description": "The play's whole rule list after the change. It replaces the stored list, so include every rule the play keeps, copied exactly from get_play. Omit to leave the rules as they are.",
                    "items": {
                        "type": "object",
                        "required": ["name", "description", "trigger"],
                        "properties": {
                            "name": {
                                "type": "string",
                                "description": "Identifies the rule within the play. Keep it when changing a rule: a new name is a new rule."
                            },
                            "description": {
                                "type": "string",
                                "description": "What the rule does, in one plain sentence."
                            },
                            "class": {
                                "type": "string",
                                "enum": ["reactive", "invariant"],
                                "description": "reactive (the default) runs after the triggering write. invariant runs inside it and can reject it."
                            },
                            "trigger": {
                                "type": "object",
                                "description": "What makes the rule run. It takes no description.",
                                "required": ["type", "select"],
                                "properties": {
                                    "type": {
                                        "type": "string",
                                        "enum": ["graph_event", "scheduled"]
                                    },
                                    "on": {
                                        "type": "string",
                                        "enum": ["node_created", "property_changed", "relationship_added", "relationship_removed"],
                                        "description": "graph_event only: the change that fires the rule."
                                    },
                                    "select": {
                                        "type": "object",
                                        "description": "Which nodes the rule applies to: {\"target_type\": \"<type id>\"}, or for a scheduled trigger {\"query_id\": \"<saved query id>\"}."
                                    },
                                    "property_key": {
                                        "type": "string",
                                        "description": "property_changed only: the one property to watch, as <type>.<field>, e.g. task.status. Omit to fire on any property change."
                                    },
                                    "cron": {
                                        "type": "string",
                                        "description": "scheduled only: when to run, as six cron fields starting with seconds, e.g. 0 0 9 * * * for 09:00 every day."
                                    }
                                }
                            },
                            "conditions": {
                                "type": "array",
                                "description": "What must hold for the actions to run. Every condition must pass.",
                                "items": {
                                    "type": "object",
                                    "required": ["expr", "description"],
                                    "properties": {
                                        "expr": {
                                            "type": "string",
                                            "description": "A CEL expression over the triggering node as `node`, e.g. node.status == 'done'."
                                        },
                                        "description": {
                                            "type": "string",
                                            "description": "What must hold, in one plain sentence."
                                        }
                                    }
                                }
                            },
                            "actions": {
                                "type": "array",
                                "description": "What the rule does, in order.",
                                "items": {
                                    "type": "object",
                                    "required": ["action_type", "description", "params"],
                                    "properties": {
                                        "action_type": {
                                            "type": "string",
                                            "enum": ["create_node", "update_node", "add_relationship", "remove_relationship", "reject"]
                                        },
                                        "description": {
                                            "type": "string",
                                            "description": "What the action does, in one plain sentence."
                                        },
                                        "params": {
                                            "type": "object",
                                            "description": "create_node: node_type, content, properties. update_node: node_id, content, properties, node_type (to retype). add_relationship: source_id, relationship_type, target_id, edge_data. remove_relationship: source_id, relationship_type, target_id. reject (invariant rules only): message. A string may bind a value in braces, e.g. {trigger.node.id}."
                                        },
                                        "for_each": {
                                            "type": "string",
                                            "description": "Run the action once per node a path reaches, e.g. trigger.node.has_child, with each bound as `item`."
                                        }
                                    }
                                }
                            }
                        }
                    }
                },
                "description": {
                    "type": "string",
                    "description": "What the play automates, in one line."
                },
                "enabled": {
                    "type": "boolean",
                    "description": "The play's switch: false turns it off, true turns it on."
                }
            },
            "required": ["id"]
        }),
    }
}

fn def_update_task_status() -> ToolDefinition {
    let statuses: Vec<&str> = TaskStatus::CORE.iter().map(TaskStatus::as_str).collect();
    ToolDefinition {
        name: "update_task_status".into(),
        description: format!(
            "Update a task's status. Valid statuses: {}.",
            statuses.join(", ")
        ),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "Task node ID to update"
                },
                "status": {
                    "type": "string",
                    "enum": statuses,
                    "description": "New status value"
                },
                "version": VERSION_PARAMETER.clone()
            },
            "required": ["id", "status"]
        }),
    }
}

/// The node a write's argument names, by id or by its exact title.
///
/// A small model hands a write the name it has been given, not an id it would
/// have to look up first, so a title is read as the node it names when exactly
/// one node of the expected kind has it. Nothing matching is a missing node,
/// which the loop turns into a question to the user; several matching is
/// refused with their ids, and nothing is guessed between them.
async fn resolve_node_reference(
    ns: &NodeService,
    tool: &str,
    reference: &str,
    parameter: &str,
    expected: nodespace_core::models::CoreNodeType,
    label: &str,
) -> Result<String, ToolError> {
    let failed = |e: nodespace_core::services::NodeServiceError| {
        ToolError::ExecutionFailed(format!("{tool} failed: could not read {reference}: {e}"))
    };
    let is_expected = |node_type: String| async move {
        Ok::<bool, ToolError>(
            expected.is_exactly(&node_type)
                || ns.type_is_a(&node_type, expected).await.map_err(failed)?,
        )
    };
    let wrong_kind = |id: &str, node_type: &str| ToolError::InvalidArguments {
        tool: tool.to_string(),
        reason: format!(
            "'{parameter}' must be {} node, but {id} is {}. Nothing was created. Find the \
             {label} with search_nodes (node_type \"{label}\") and call {tool} again.",
            nodespace_core::utils::with_indefinite_article(label),
            nodespace_core::utils::with_indefinite_article(node_type),
        ),
    };

    let by_id = node_id_arg(reference);
    if uuid::Uuid::parse_str(&by_id).is_ok() {
        // An archived node participates in nothing, so by id it is as missing
        // as it is by title.
        let found = ns
            .get_node(&by_id)
            .await
            .map_err(failed)?
            .filter(nodespace_core::governance::participates);
        let Some(node) = found else {
            return Err(ToolError::UnresolvedId {
                tool: tool.to_string(),
                id: reference.to_string(),
            });
        };
        if !is_expected(node.node_type.clone()).await? {
            return Err(wrong_kind(&by_id, &node.node_type));
        }
        return Ok(by_id);
    }

    let title = reference.trim();
    let mut matches: Vec<String> = Vec::new();
    // A title is matched as a substring by the store, so a short one may be
    // contained by many records. The query is held to the expected type and
    // paged in a fixed order, so the exact match is not left off a page.
    const PAGE: usize = 100;
    const MAX_PAGES: usize = 20;
    let mut exhausted = true;
    if !title.is_empty() {
        for page in 0..MAX_PAGES {
            let candidates = ns
                .query_nodes_simple(nodespace_core::models::NodeQuery {
                    title_contains: Some(title.to_string()),
                    node_type: Some(expected.as_str().to_string()),
                    order_by: Some(nodespace_core::models::OrderBy::CreatedAsc),
                    limit: Some(PAGE),
                    offset: Some(page * PAGE),
                    ..Default::default()
                })
                .await
                .map_err(failed)?;
            let full_page = candidates.len() == PAGE;
            for node in candidates {
                let same_title = node
                    .title
                    .as_deref()
                    .is_some_and(|t| t.trim().eq_ignore_ascii_case(title));
                if same_title && is_expected(node.node_type.clone()).await? {
                    matches.push(node.id);
                }
            }
            if !full_page {
                break;
            }
            if page + 1 == MAX_PAGES {
                exhausted = false;
            }
        }
    }
    match matches.len() {
        // Records were left unread: that is not the same as none having the
        // title, so it is not reported as a missing node.
        0 if !exhausted => Err(ToolError::InvalidArguments {
            tool: tool.to_string(),
            reason: format!(
                "'{parameter}' \"{title}\" is contained in too many {label} titles to tell \
                 which is meant. Nothing was created. Find the {label} with search_nodes and \
                 call {tool} again with its id."
            ),
        }),
        0 => Err(ToolError::UnresolvedId {
            tool: tool.to_string(),
            id: reference.to_string(),
        }),
        1 => Ok(matches.remove(0)),
        _ => Err(ToolError::InvalidArguments {
            tool: tool.to_string(),
            reason: format!(
                "'{parameter}' \"{title}\" matches more than one {label}: {}. Nothing was \
                 created. Ask the user which one, or call {tool} again with that {label}'s id.",
                matches
                    .iter()
                    .map(|id| node_uri(id))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }),
    }
}

fn def_request_input() -> ToolDefinition {
    ToolDefinition {
        name: "request_input".into(),
        description: "Mark a stalled task or issue as waiting on a person's answer. One call \
             posts the question as a comment on the task, links waiting_on to the person who owes the answer (replacing any \
             previous waiting_on person while leaving assignee unchanged), and sets the task's \
             status to needs_input. Use it when one task cannot go on until someone else answers \
             (or cannot answer now); the person answers with a reply to that comment. Name the person and the task by id or exact title; no search \
             is needed first."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "description": "The question, specific enough to answer without a \
                         conversation. Posted as a comment on the task."
                },
                "waiting_on": {
                    "type": "string",
                    "description": "The person who owes the answer: their ID, or their full \
                         name as it is stored."
                },
                "task": {
                    "type": "string",
                    "description": "The stalled task or issue that cannot go on until the answer: \
                         its ID, or its exact title. A title that matches more than one task is \
                         refused with the candidates' ids."
                }
            },
            "required": ["question", "waiting_on", "task"]
        }),
    }
}

fn def_create_task() -> ToolDefinition {
    ToolDefinition {
        name: "create_task".into(),
        description: "Create a task that is ready the moment it exists: its title, its brief, its \
             checklist and its project, in one call. The brief becomes text under the task, one \
             paragraph per entry, and the checklist becomes unticked checkboxes under its \
             '## Acceptance Criteria' heading, one per entry. Use it to record newly found work (a bug, a chore, a follow-up) once \
             you know what it is. Do not build a task from create_node and create_relationship \
             calls. A project is named by id or exact title; no search is needed first."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "What will exist when the work is done, in a short phrase."
                },
                "brief": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "The brief, one entry per paragraph: what the result does, \
                         durable and behavioural, naming no file paths or line numbers, and \
                         what is out of scope. For a diagnosed bug: how it was seen and why \
                         it happens."
                },
                "checklist": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "The conditions that define done, one per entry, each \
                         testable and stated as behaviour. Write the condition only, with no \
                         checkbox marker; every item is created unticked."
                },
                "project": {
                    "type": "string",
                    "description": "The project the task belongs to: its ID, or its exact \
                         title. Leave it out when the work belongs to no project."
                },
                "node_type": {
                    "type": "string",
                    "enum": ["task", "issue"],
                    "description": "'issue' for a change to code, 'task' (the default) for \
                         anything else."
                }
            },
            "required": ["title", "brief", "checklist"]
        }),
    }
}

/// Stage-2-callable counterpart to Stage 1's `route_clarify` (see
/// `routing::stage1_tool_definitions`) — same tool NAME
/// (`routing::ROUTE_CLARIFY_TOOL`), a deliberately different ARGUMENT shape.
/// Measured that calling a clarify tool is more reliable than
/// answering in prose, but Stage 1 only ever asks "which capability" (no
/// natural id — a query phrase is the whole candidate), while Stage 2's
/// clarification is almost always "which of these SPECIFIC RECORDS a prior
/// tool result already named" — search_nodes/resolve_query returning more
/// than one plausible match, or the request's wording fitting more than one
/// of them. `options` therefore carries `{id, label}` pairs, not bare
/// strings, so the model names the exact id a picked candidate resolves to
/// rather than only a human description of it — the shape
/// `dev-ambiguous-clarify.toml` measured. Reusing Stage 1's flat
/// `Vec<String>` here would drop that id on the floor for no reason: the
/// two clarify tools solve different-shaped problems, so "reuse if
/// structurally sound" comes out as "don't" for the argument
/// shape, even though the tool NAME and the surface-then-end-turn handling
/// in `agent_loop.rs` are shared.
///
/// Handled in `agent_loop.rs` before reaching `GraphToolExecutor::execute` —
/// see the interception there for why a normal dispatch would be the wrong
/// place to surface the question. `exec_route_clarify` below still exists so
/// dispatch stays exhaustive over `Tool::ALL` and a caller that reaches the
/// executor directly (a test, or an external agent) gets a defined, harmless
/// result rather than `UnknownTool`.
fn def_route_clarify() -> ToolDefinition {
    ToolDefinition {
        name: super::routing::ROUTE_CLARIFY_TOOL.into(),
        description: "Ask the user one specific clarifying question when a request can't be \
             completed as understood — e.g. a search returned more than one plausible match and \
             nothing already said picks one, the request's wording could mean more than one \
             thing, or none of the available tools can do what was asked. \
             Any question for the user goes through this tool — never ask one in a plain reply. \
             Ends the turn with the question; do not call another tool in the same turn."
            .into(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "description": "The question to put to the user, one sentence."
                },
                "options": {
                    "type": "array",
                    "description": "The concrete records the request could mean, one entry each. Empty when the question is not a choice between records.",
                    "items": {
                        "type": "object",
                        "required": ["id", "label"],
                        "properties": {
                            "id": {
                                "type": "string",
                                "description": "The candidate's id, copied exactly from a prior tool result."
                            },
                            "label": {
                                "type": "string",
                                "description": "How to describe this candidate to the user."
                            }
                        }
                    }
                }
            },
            "required": ["question", "options"]
        }),
    }
}

/// One candidate a Stage-2 `route_clarify` call offers the user — see
/// [`def_route_clarify`] for why this differs from Stage 1's bare-string
/// options.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClarifyOption {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteClarifyArgs {
    question: String,
    options: Vec<ClarifyOption>,
}

/// Parse a Stage-2 `route_clarify` call's arguments.
///
/// `None` on malformed input or a blank question — mirrors
/// `routing::parse_route_decision`'s leniency (a routing step that cannot
/// decide must not cost the user their turn) but for this tool's own
/// (richer) shape. Public so `agent_loop.rs`'s interception and this
/// module's own `exec_route_clarify` share one parse rather than drifting.
pub fn parse_route_clarify_args(args: &Value) -> Option<(String, Vec<ClarifyOption>)> {
    let parsed: RouteClarifyArgs = serde_json::from_value(args.clone()).ok()?;
    let question = parsed.question.trim();
    if question.is_empty() {
        return None;
    }
    Some((question.to_string(), parsed.options))
}

// ---------------------------------------------------------------------------
// Tool registry — single source of truth
// ---------------------------------------------------------------------------

/// The canonical set of agent tools.
///
/// This enum is the *single source of truth* for the tool surface. Everything
/// that used to be a separate hand-maintained list is derived from it:
/// - the wire name ([`Tool::name`]) and JSON schema ([`Tool::definition`]),
/// - the user-facing display label ([`Tool::humanized`]).
///
/// Adding a tool means adding one variant and filling in its arms; the compiler
/// then forces every derivation to account for it. There are no drift-detector
/// tests because the lists can no longer drift — they are computed from here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    SearchNodes,
    ResolveQuery,
    SearchSemantic,
    GetNode,
    CreateNode,
    UpdateNode,
    CreateSchema,
    UpdateSchema,
    UpdateTaskStatus,
    CreateRelationship,
    GetRelatedNodes,
    SearchSkills,
    DeleteNode,
    CreateNodesFromMarkdown,
    RouteClarify,
    ListConflicts,
    GetConflict,
    DismissConflict,
    AdoptExistingConflict,
    MergeConflict,
    GetWorkflowState,
    GetPlay,
    UpdatePlay,
    RunQuery,
    GetNodeContext,
    DeleteRelationship,
    RequestInput,
    CreateTask,
    AddComment,
    ReplyToComment,
    EditComment,
    DeleteComment,
    UpdateRelationship,
}

impl Tool {
    /// Every tool in registry order. The order here is the order tools are
    /// presented to the model, so keep retrieval/discovery tools first.
    ///
    /// Completeness is compiler-enforced via [`Tool::ALL_IS_COMPLETE`]: a
    /// variant added to the enum but omitted here fails to build. Without that
    /// check this list is just another hand-maintained list, and everything
    /// derived from it — including the duplicate-write guard — would silently
    /// ignore the missing tool.
    pub const ALL: &'static [Tool] = &[
        Tool::SearchNodes,
        Tool::ResolveQuery,
        Tool::SearchSemantic,
        Tool::GetNode,
        Tool::CreateNode,
        Tool::UpdateNode,
        Tool::CreateSchema,
        Tool::UpdateSchema,
        Tool::UpdateTaskStatus,
        Tool::CreateRelationship,
        Tool::GetRelatedNodes,
        Tool::SearchSkills,
        Tool::DeleteNode,
        Tool::CreateNodesFromMarkdown,
        Tool::RouteClarify,
        Tool::ListConflicts,
        Tool::GetConflict,
        Tool::DismissConflict,
        Tool::AdoptExistingConflict,
        Tool::MergeConflict,
        Tool::GetWorkflowState,
        Tool::GetPlay,
        Tool::UpdatePlay,
        Tool::RunQuery,
        Tool::GetNodeContext,
        Tool::DeleteRelationship,
        Tool::RequestInput,
        Tool::CreateTask,
        Tool::AddComment,
        Tool::ReplyToComment,
        Tool::EditComment,
        Tool::DeleteComment,
        Tool::UpdateRelationship,
    ];

    /// The number of variants, counted by walking every one of them.
    ///
    /// The successor chain is an exhaustive match, so a new variant cannot be
    /// added without being threaded into it — and threading it in necessarily
    /// increments this count. That is the whole point: a literal here would be
    /// satisfied by the very edit it is meant to police, since adding a variant
    /// changes nothing on the right-hand side of a comparison against a
    /// constant. `std::mem::variant_count` would say this directly but is still
    /// nightly-only.
    const COUNT: usize = {
        let mut n = 0;
        let mut v = Tool::SearchNodes;
        loop {
            n += 1;
            v = match v {
                Tool::SearchNodes => Tool::ResolveQuery,
                Tool::ResolveQuery => Tool::SearchSemantic,
                Tool::SearchSemantic => Tool::GetNode,
                Tool::GetNode => Tool::CreateNode,
                Tool::CreateNode => Tool::UpdateNode,
                Tool::UpdateNode => Tool::CreateSchema,
                Tool::CreateSchema => Tool::UpdateSchema,
                Tool::UpdateSchema => Tool::UpdateTaskStatus,
                Tool::UpdateTaskStatus => Tool::CreateRelationship,
                Tool::CreateRelationship => Tool::GetRelatedNodes,
                Tool::GetRelatedNodes => Tool::SearchSkills,
                Tool::SearchSkills => Tool::DeleteNode,
                Tool::DeleteNode => Tool::CreateNodesFromMarkdown,
                Tool::CreateNodesFromMarkdown => Tool::RouteClarify,
                Tool::RouteClarify => Tool::ListConflicts,
                Tool::ListConflicts => Tool::GetConflict,
                Tool::GetConflict => Tool::DismissConflict,
                Tool::DismissConflict => Tool::AdoptExistingConflict,
                Tool::AdoptExistingConflict => Tool::MergeConflict,
                Tool::MergeConflict => Tool::GetWorkflowState,
                Tool::GetWorkflowState => Tool::GetPlay,
                Tool::GetPlay => Tool::UpdatePlay,
                Tool::UpdatePlay => Tool::RunQuery,
                Tool::RunQuery => Tool::GetNodeContext,
                Tool::GetNodeContext => Tool::DeleteRelationship,
                Tool::DeleteRelationship => Tool::RequestInput,
                Tool::RequestInput => Tool::CreateTask,
                Tool::CreateTask => Tool::AddComment,
                Tool::AddComment => Tool::ReplyToComment,
                Tool::ReplyToComment => Tool::EditComment,
                Tool::EditComment => Tool::DeleteComment,
                Tool::DeleteComment => Tool::UpdateRelationship,
                Tool::UpdateRelationship => break,
            };
        }
        n
    };

    /// Compile-time proof that [`Tool::ALL`] lists every variant, exactly once,
    /// in enum order.
    ///
    /// Two independent failure modes, because neither check catches the other's:
    /// the index match below catches an entry that is out of order or listed
    /// twice, while the count catches one omitted entirely — an omission
    /// shortens the list without disturbing the indices of what remains.
    ///
    /// This is worth stating precisely because the obvious version of this
    /// check does not work. Comparing `ALL.len()` against a literal passes the
    /// case that actually happens — someone adds a tool — since the exhaustive
    /// match forces an edit to the *match*, not to the number. The count must
    /// itself be derived from an exhaustive match ([`Tool::COUNT`]) for the
    /// proof to bind. Verify any change here by adding a variant, leaving it
    /// out of `ALL`, and confirming the build fails; inspection is not enough.
    const ALL_IS_COMPLETE: () = {
        let mut i = 0;
        while i < Self::ALL.len() {
            // Each variant maps to its own index; any duplicate or missing
            // entry shifts the rest and trips the comparison below.
            let expected = match Self::ALL[i] {
                Tool::SearchNodes => 0,
                Tool::ResolveQuery => 1,
                Tool::SearchSemantic => 2,
                Tool::GetNode => 3,
                Tool::CreateNode => 4,
                Tool::UpdateNode => 5,
                Tool::CreateSchema => 6,
                Tool::UpdateSchema => 7,
                Tool::UpdateTaskStatus => 8,
                Tool::CreateRelationship => 9,
                Tool::GetRelatedNodes => 10,
                Tool::SearchSkills => 11,
                Tool::DeleteNode => 12,
                Tool::CreateNodesFromMarkdown => 13,
                Tool::RouteClarify => 14,
                Tool::ListConflicts => 15,
                Tool::GetConflict => 16,
                Tool::DismissConflict => 17,
                Tool::AdoptExistingConflict => 18,
                Tool::MergeConflict => 19,
                Tool::GetWorkflowState => 20,
                Tool::GetPlay => 21,
                Tool::UpdatePlay => 22,
                Tool::RunQuery => 23,
                Tool::GetNodeContext => 24,
                Tool::DeleteRelationship => 25,
                Tool::RequestInput => 26,
                Tool::CreateTask => 27,
                Tool::AddComment => 28,
                Tool::ReplyToComment => 29,
                Tool::EditComment => 30,
                Tool::DeleteComment => 31,
                Tool::UpdateRelationship => 32,
            };
            assert!(expected == i, "Tool::ALL lists a variant out of order");
            i += 1;
        }
        assert!(
            Self::ALL.len() == Self::COUNT,
            "Tool::ALL is missing a variant — every variant must be listed"
        );
    };

    /// The wire/identifier name the model uses to call this tool.
    pub fn name(self) -> &'static str {
        match self {
            Tool::SearchNodes => "search_nodes",
            Tool::ResolveQuery => "resolve_query",
            Tool::SearchSemantic => "search_semantic",
            Tool::GetNode => "get_node",
            Tool::CreateNode => "create_node",
            Tool::UpdateNode => "update_node",
            Tool::CreateSchema => "create_schema",
            Tool::UpdateSchema => "update_schema",
            Tool::UpdateTaskStatus => "update_task_status",
            Tool::CreateRelationship => "create_relationship",
            Tool::GetRelatedNodes => "get_related_nodes",
            Tool::SearchSkills => "search_skills",
            Tool::DeleteNode => "delete_node",
            Tool::CreateNodesFromMarkdown => "create_nodes_from_markdown",
            Tool::RouteClarify => super::routing::ROUTE_CLARIFY_TOOL,
            Tool::ListConflicts => "list_conflicts",
            Tool::GetConflict => "get_conflict",
            Tool::DismissConflict => "dismiss_conflict",
            Tool::AdoptExistingConflict => "adopt_existing_conflict",
            Tool::MergeConflict => "merge_conflict",
            Tool::GetWorkflowState => "get_workflow_state",
            Tool::GetPlay => "get_play",
            Tool::UpdatePlay => "update_play",
            Tool::RunQuery => "run_query",
            Tool::GetNodeContext => "get_node_context",
            Tool::DeleteRelationship => "delete_relationship",
            Tool::RequestInput => "request_input",
            Tool::CreateTask => "create_task",
            Tool::AddComment => "add_comment",
            Tool::ReplyToComment => "reply_to_comment",
            Tool::EditComment => "edit_comment",
            Tool::DeleteComment => "delete_comment",
            Tool::UpdateRelationship => "update_relationship",
        }
    }

    /// The fixed id of this tool's seeded node: the tool seed table. A seeded
    /// node's identity is its id (ADR-086 §10), so each is a literal UUID
    /// rather than one minted per install. Exhaustive, so a tool added to the
    /// registry cannot be seeded without one.
    pub const fn seed_id(self) -> &'static str {
        match self {
            Tool::SearchNodes => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9601",
            Tool::ResolveQuery => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9602",
            Tool::SearchSemantic => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9603",
            Tool::GetNode => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9604",
            Tool::CreateNode => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9605",
            Tool::UpdateNode => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9606",
            Tool::CreateSchema => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9607",
            Tool::UpdateSchema => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9608",
            Tool::UpdateTaskStatus => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9609",
            Tool::CreateRelationship => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a960a",
            Tool::GetRelatedNodes => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a960b",
            Tool::SearchSkills => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a960c",
            Tool::DeleteNode => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a960d",
            Tool::CreateNodesFromMarkdown => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a960e",
            Tool::RouteClarify => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a960f",
            Tool::ListConflicts => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9610",
            Tool::GetConflict => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9611",
            Tool::DismissConflict => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9612",
            Tool::AdoptExistingConflict => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9613",
            Tool::MergeConflict => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9614",
            Tool::GetWorkflowState => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9615",
            Tool::GetPlay => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9616",
            Tool::UpdatePlay => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9617",
            Tool::RunQuery => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9618",
            Tool::GetNodeContext => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9619",
            Tool::DeleteRelationship => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a961a",
            Tool::RequestInput => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a961b",
            Tool::CreateTask => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a961c",
            Tool::AddComment => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a961d",
            Tool::ReplyToComment => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a961e",
            Tool::EditComment => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a961f",
            Tool::DeleteComment => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9620",
            Tool::UpdateRelationship => "b47d2f60-1c95-4e38-a7d1-0f5e8c3a9621",
        }
    }

    /// The `nodespace` command that does what this tool does, as its seeded
    /// node records it: the command and subcommand, with no arguments.
    /// `None` for a tool with no CLI equivalent. Exhaustive, so a tool added
    /// to the registry states which it is.
    pub const fn cli_command(self) -> Option<&'static str> {
        match self {
            Tool::SearchNodes => Some("nodespace query"),
            // The CLI has no resolver of its own: its caller writes the
            // query the reference resolves to.
            Tool::ResolveQuery => Some("nodespace query"),
            Tool::SearchSemantic => Some("nodespace search"),
            Tool::GetNode => Some("nodespace node get"),
            Tool::CreateNode => Some("nodespace node create"),
            Tool::UpdateNode => Some("nodespace node update"),
            Tool::CreateSchema => Some("nodespace schema create"),
            Tool::UpdateSchema => Some("nodespace schema update"),
            Tool::UpdateTaskStatus => Some("nodespace node set-status"),
            Tool::CreateRelationship => Some("nodespace relationship create"),
            Tool::GetRelatedNodes => Some("nodespace relationship get"),
            Tool::SearchSkills => Some("nodespace skill find"),
            Tool::DeleteNode => Some("nodespace node delete"),
            Tool::CreateNodesFromMarkdown => Some("nodespace import file"),
            // Asking the user is not a command.
            Tool::RouteClarify => None,
            Tool::ListConflicts => Some("nodespace conflicts list"),
            Tool::GetConflict => Some("nodespace conflicts show"),
            Tool::DismissConflict => Some("nodespace conflicts dismiss"),
            Tool::AdoptExistingConflict => Some("nodespace conflicts adopt"),
            Tool::MergeConflict => Some("nodespace conflicts merge"),
            Tool::GetWorkflowState => Some("nodespace playbook get-workflow-state"),
            // A play is read and written as the node it is: the CLI has no
            // play-specific read or write, and the shipped skill teaches these.
            Tool::GetPlay => Some("nodespace node get"),
            Tool::UpdatePlay => Some("nodespace node update"),
            Tool::RunQuery => Some("nodespace query run"),
            Tool::GetNodeContext => Some("nodespace node get"),
            Tool::DeleteRelationship => Some("nodespace relationship delete"),
            // The CLI does it as the commands the skill teaches: add the Needs
            // input heading and question under the task, link waiting_on, and
            // set the task's status to needs_input.
            Tool::RequestInput => None,
            // The CLI does it as the commands the skill teaches: create the
            // task, then each paragraph of its brief and each checklist item
            // under it, then link it from its project.
            Tool::CreateTask => None,
            Tool::AddComment => Some("nodespace comment add"),
            Tool::ReplyToComment => Some("nodespace comment reply"),
            Tool::EditComment => Some("nodespace comment edit"),
            Tool::DeleteComment => Some("nodespace comment delete"),
            Tool::UpdateRelationship => Some("nodespace relationship update"),
        }
    }

    /// Whether the node `node_id` is the seeded node of the built-in tool
    /// named `name`. A built-in tool is defined by its own seeded node and no
    /// other (ADR-086 §12).
    pub fn is_seeded_as(name: &str, node_id: &str) -> bool {
        Tool::from_name(name).is_some_and(|tool| tool.seed_id() == node_id)
    }

    /// Resolve a wire name back to its registry entry. Returns `None` for any
    /// name not in the registry — used for dispatch and for validating
    /// skill `tool_whitelist` references.
    pub fn from_name(name: &str) -> Option<Tool> {
        Tool::ALL.iter().copied().find(|t| t.name() == name)
    }

    /// The tool's JSON-schema definition (name, description, parameters).
    pub(crate) fn definition(self) -> ToolDefinition {
        match self {
            Tool::SearchNodes => def_search_nodes(),
            Tool::ResolveQuery => def_resolve_query(),
            Tool::SearchSemantic => def_search_semantic(),
            Tool::GetNode => def_get_node(),
            Tool::CreateNode => def_create_node(),
            Tool::UpdateNode => def_update_node(),
            Tool::CreateSchema => def_create_schema(),
            Tool::UpdateSchema => def_update_schema(),
            Tool::UpdateTaskStatus => def_update_task_status(),
            Tool::CreateRelationship => def_create_relationship(),
            Tool::GetRelatedNodes => def_get_related_nodes(),
            Tool::SearchSkills => def_search_skills(),
            Tool::DeleteNode => def_delete_node(),
            Tool::CreateNodesFromMarkdown => def_create_nodes_from_markdown(),
            Tool::RouteClarify => def_route_clarify(),
            Tool::ListConflicts => def_list_conflicts(),
            Tool::GetConflict => def_get_conflict(),
            Tool::DismissConflict => def_dismiss_conflict(),
            Tool::AdoptExistingConflict => def_adopt_existing_conflict(),
            Tool::MergeConflict => def_merge_conflict(),
            Tool::GetWorkflowState => def_get_workflow_state(),
            Tool::GetPlay => def_get_play(),
            Tool::UpdatePlay => def_update_play(),
            Tool::RunQuery => def_run_query(),
            Tool::GetNodeContext => def_get_node_context(),
            Tool::DeleteRelationship => def_delete_relationship(),
            Tool::RequestInput => def_request_input(),
            Tool::CreateTask => def_create_task(),
            Tool::AddComment => def_add_comment(),
            Tool::ReplyToComment => def_reply_to_comment(),
            Tool::EditComment => def_edit_comment(),
            Tool::DeleteComment => def_delete_comment(),
            Tool::UpdateRelationship => def_update_relationship(),
        }
    }

    /// User-facing prose for surfacing tool activity in the chat UI.
    ///
    /// Used by fallback responses when the model fails to produce its own text.
    /// Because every variant returns a real phrase, an internal name can never
    /// leak to the user.
    pub(crate) fn humanized(self) -> &'static str {
        match self {
            Tool::SearchNodes => "node search",
            Tool::ResolveQuery => "query resolution",
            Tool::SearchSemantic => "semantic search",
            Tool::GetNode => "node lookup",
            Tool::CreateNode => "node creation",
            Tool::UpdateNode => "node update",
            Tool::CreateSchema => "schema creation",
            Tool::UpdateSchema => "schema update",
            Tool::UpdateTaskStatus => "task update",
            Tool::CreateRelationship => "relationship creation",
            Tool::GetRelatedNodes => "related node lookup",
            Tool::SearchSkills => "skill search",
            Tool::DeleteNode => "node deletion",
            Tool::CreateNodesFromMarkdown => "markdown import",
            Tool::RouteClarify => "clarifying question",
            Tool::ListConflicts => "conflict listing",
            Tool::GetConflict => "conflict lookup",
            Tool::DismissConflict => "conflict dismissal",
            Tool::AdoptExistingConflict => "conflict resolution",
            Tool::MergeConflict => "node merge",
            Tool::GetWorkflowState => "workflow state lookup",
            Tool::GetPlay => "play lookup",
            Tool::UpdatePlay => "play update",
            Tool::RunQuery => "saved query run",
            Tool::GetNodeContext => "node context lookup",
            Tool::DeleteRelationship => "relationship removal",
            Tool::RequestInput => "input request",
            Tool::CreateTask => "task creation",
            Tool::AddComment => "comment",
            Tool::ReplyToComment => "comment reply",
            Tool::EditComment => "comment edit",
            Tool::DeleteComment => "comment deletion",
            Tool::UpdateRelationship => "relationship update",
        }
    }

    /// What repeating this tool with identical arguments means.
    ///
    /// An exhaustive match rather than a list, so adding a tool cannot silently
    /// default to "safe to repeat": the compiler makes the author state the
    /// semantics. Consumers derive their own sets from this — see
    /// [`Tool::is_write`] and [`Tool::duplicate_is_destructive`].
    pub fn write_semantics(self) -> WriteSemantics {
        match self {
            // Reads. Repeating one is wasteful, never a duplicate.
            Tool::SearchNodes
            | Tool::ResolveQuery
            | Tool::SearchSemantic
            | Tool::GetNode
            | Tool::GetRelatedNodes
            | Tool::SearchSkills
            | Tool::RouteClarify
            | Tool::ListConflicts
            | Tool::GetConflict
            | Tool::GetWorkflowState
            | Tool::GetPlay
            | Tool::RunQuery
            | Tool::GetNodeContext => WriteSemantics::Read,

            // Idempotent writes. Setting a node to the same content, or a task
            // to the same status, twice is a no-op — the second call is not a
            // duplicate, and refusing it would break a user legitimately
            // re-asserting a value.
            //
            // dismiss_conflict/adopt_existing_conflict are the same shape: a
            // conflict record's `status`/`resolution` columns are overwritten
            // unconditionally on every `resolve_conflict` call (no
            // already-resolved guard, unlike detection's own upsert), so
            // calling either again with the same conflict_id/args re-asserts
            // the same terminal state instead of duplicating anything.
            //
            // update_play replaces a play's rules whole and sets its switch, so
            // the same call twice leaves the same play.
            //
            // delete_relationship removes one edge, and removing an edge that
            // is already gone succeeds and changes nothing.
            //
            // edit_comment replaces a comment's text whole, so the same call
            // twice leaves the same comment.
            Tool::UpdateNode
            | Tool::UpdateTaskStatus
            | Tool::DismissConflict
            | Tool::AdoptExistingConflict
            | Tool::UpdatePlay
            | Tool::DeleteRelationship
            | Tool::UpdateRelationship
            | Tool::EditComment => WriteSemantics::IdempotentWrite,

            // Not idempotent, but not guarded either. A repeated `add_fields`
            // or `add_relationships` rejects the field as already present, and
            // a repeated `rename_fields` fails because the source name is gone
            // — so a repeat is self-limiting rather than duplicating data.
            //
            // Left unguarded because the guard keys on whole-call arguments,
            // and `update_schema` batches independent edits: a call repeating
            // one already-applied rename alongside a new field is not the same
            // write, yet would be refused wholesale. Refusing a legitimate
            // schema edit is worse than the error the schema layer already
            // returns for the redundant part.
            Tool::UpdateSchema => WriteSemantics::SelfLimitingWrite,

            // Writes whose repeat produces a second, unwanted copy of the
            // user's data — or, for a delete, re-attacks a node the record
            // already shows removed. merge_conflict belongs here for the same
            // reason as delete_node: the loser is archived by the first call,
            // so a repeat with the same loser_id re-attacks an already-merged
            // node rather than being a safe no-op.
            Tool::CreateNode
            | Tool::CreateSchema
            | Tool::CreateRelationship
            | Tool::CreateNodesFromMarkdown
            | Tool::DeleteNode
            | Tool::MergeConflict
            // A repeat posts a second copy of the same question as a comment.
            | Tool::RequestInput
            // A repeat is a second task with the same brief and checklist.
            | Tool::CreateTask
            // A repeat is a second comment, or a second reply, with the same
            // text.
            | Tool::AddComment
            | Tool::ReplyToComment
            // A repeat re-attacks a comment the first call already removed,
            // as for delete_node.
            | Tool::DeleteComment => WriteSemantics::DuplicableWrite,
        }
    }

    /// The node a successful call wrote, as the key of its result that names
    /// it: what the call's `wrote` edge points at (ADR-088 §3).
    ///
    /// `None` for a read, and for a write that leaves no node to point at: a
    /// delete removes its target, and a conflict resolution changes a conflict
    /// record, which is not a node.
    ///
    /// An exhaustive match, for the same reason [`Tool::write_semantics`] is:
    /// a write tool added later has to say here where its record goes.
    pub fn written_node(self) -> Option<WrittenNode> {
        match self {
            Tool::CreateNode
            | Tool::UpdateNode
            | Tool::UpdateTaskStatus
            | Tool::UpdatePlay
            | Tool::RequestInput
            | Tool::CreateTask
            | Tool::AddComment
            | Tool::ReplyToComment
            | Tool::EditComment => Some(WrittenNode::Reported("id")),
            Tool::CreateSchema | Tool::UpdateSchema => Some(WrittenNode::Reported("schemaId")),
            Tool::CreateRelationship | Tool::DeleteRelationship | Tool::UpdateRelationship => {
                Some(WrittenNode::Anchor("from_id"))
            }
            Tool::CreateNodesFromMarkdown => Some(WrittenNode::Anchor("root_id")),
            Tool::MergeConflict => Some(WrittenNode::Anchor("survivor_id")),
            Tool::DeleteNode
            | Tool::DeleteComment
            | Tool::DismissConflict
            | Tool::AdoptExistingConflict => None,
            Tool::SearchNodes
            | Tool::ResolveQuery
            | Tool::SearchSemantic
            | Tool::GetNode
            | Tool::GetRelatedNodes
            | Tool::SearchSkills
            | Tool::RouteClarify
            | Tool::ListConflicts
            | Tool::GetConflict
            | Tool::GetWorkflowState
            | Tool::GetPlay
            | Tool::RunQuery
            | Tool::GetNodeContext => None,
        }
    }

    /// Whether this tool changes graph state.
    pub fn is_write(self) -> bool {
        !matches!(self.write_semantics(), WriteSemantics::Read)
    }

    /// Whether repeating this tool across turns duplicates the user's data.
    pub fn duplicate_is_destructive(self) -> bool {
        matches!(self.write_semantics(), WriteSemantics::DuplicableWrite)
    }

    /// Whether a successful call makes a new record, which is what a reply
    /// claims when it says something was created. A link or an update is not
    /// one. The turn-end guard on such claims reads this.
    ///
    /// An exhaustive match, for the same reason [`Tool::write_semantics`] is:
    /// a tool added later has to say whether it makes a record.
    pub fn makes_a_record(self) -> bool {
        match self {
            Tool::CreateNode
            | Tool::CreateNodesFromMarkdown
            | Tool::CreateSchema
            | Tool::RequestInput
            | Tool::CreateTask
            | Tool::AddComment
            | Tool::ReplyToComment => true,
            Tool::EditComment | Tool::DeleteComment => false,
            Tool::SearchNodes
            | Tool::ResolveQuery
            | Tool::SearchSemantic
            | Tool::GetNode
            | Tool::UpdateNode
            | Tool::UpdateSchema
            | Tool::UpdateTaskStatus
            | Tool::CreateRelationship
            | Tool::GetRelatedNodes
            | Tool::SearchSkills
            | Tool::DeleteNode
            | Tool::RouteClarify
            | Tool::ListConflicts
            | Tool::GetConflict
            | Tool::DismissConflict
            | Tool::AdoptExistingConflict
            | Tool::MergeConflict
            | Tool::GetWorkflowState
            | Tool::GetPlay
            | Tool::UpdatePlay
            | Tool::RunQuery
            | Tool::GetNodeContext
            | Tool::DeleteRelationship
            | Tool::UpdateRelationship => false,
        }
    }

    /// Whether this tool irreversibly removes data the user already has.
    ///
    /// A strict subset of [`Tool::is_write`], and deliberately narrower:
    /// `is_write` asks whether the graph changes at all, this asks whether
    /// something the user already stored goes away. Creating an unwanted node
    /// or setting a wrong status is a write the user can see and correct;
    /// deleting the node they meant to update is not. Routing uses that
    /// distinction to gate the surface hardest against the one error that
    /// cannot be walked back (ADR-038: "the expensive error ... is gated
    /// hardest").
    ///
    /// Note this is a different question from [`Tool::duplicate_is_destructive`],
    /// whose "destructive" is about *repeating* a call across turns — a second
    /// `create_node` duplicating the user's data. That is a cross-turn
    /// idempotency property; this one is about what a single successful call
    /// does.
    ///
    /// An exhaustive match rather than a list, for the same reason
    /// [`Tool::write_semantics`] is: a tool added later must not silently
    /// default to "safe", it has to be classified by whoever adds it.
    pub fn removes_user_data(self) -> bool {
        match self {
            // merge_conflict archives the loser node — the same "gone from
            // under the user" shape as delete_node, just reached via a
            // different verb. Deliberately widening the pinned destructive
            // set below rather than letting this default to false.
            Tool::DeleteNode | Tool::MergeConflict => true,
            // Removes text a person wrote, and a comment's replies with it,
            // which may be other people's; nothing puts them back.
            Tool::DeleteComment => true,
            // Add or change a comment; the node it is on stays as it was.
            Tool::AddComment | Tool::ReplyToComment | Tool::EditComment => false,
            Tool::SearchNodes
            | Tool::ResolveQuery
            | Tool::SearchSemantic
            | Tool::GetNode
            | Tool::GetRelatedNodes
            | Tool::SearchSkills
            | Tool::RouteClarify
            | Tool::UpdateNode
            | Tool::UpdateTaskStatus
            | Tool::UpdateSchema
            | Tool::CreateNode
            | Tool::CreateSchema
            | Tool::CreateRelationship
            | Tool::CreateNodesFromMarkdown
            | Tool::ListConflicts
            | Tool::GetConflict
            | Tool::DismissConflict
            | Tool::AdoptExistingConflict
            | Tool::GetWorkflowState
            | Tool::GetPlay
            | Tool::UpdatePlay
            | Tool::RunQuery
            | Tool::GetNodeContext => false,
            // Removes one link and leaves both records as they were; the
            // same link is put back with one create_relationship call.
            Tool::DeleteRelationship | Tool::UpdateRelationship => false,
            // Posts the question as a comment, links waiting_on, and
            // sets status to needs_input without removing user content.
            Tool::RequestInput => false,
            // Adds a task, its brief and checklist, and a link from its project.
            Tool::CreateTask => false,
        }
    }

    /// Whether a successful call can surface a concrete graph node whose
    /// identity is worth remembering across turns.
    ///
    /// A strict subset of the reads (`write_semantics() == Read`):
    /// `search_nodes`/`resolve_query`/`search_semantic`/`get_node`/
    /// `get_related_nodes` return actual graph nodes, so a result like "one
    /// task node" can be tied to the node id the next turn needs to resolve
    /// "that" against. `search_skills` returns skill definitions, not graph
    /// nodes, and `route_clarify` returns a question, not a lookup result —
    /// neither has a node identity worth persisting.
    ///
    /// An exhaustive match rather than a list, for the same reason
    /// [`Tool::write_semantics`] is: a tool added later must be classified by
    /// whoever adds it, not silently default to either answer.
    pub fn resolves_entities(self) -> bool {
        match self {
            Tool::SearchNodes
            | Tool::ResolveQuery
            | Tool::SearchSemantic
            | Tool::GetNode
            | Tool::GetRelatedNodes
            | Tool::RunQuery
            | Tool::GetNodeContext => true,
            // get_conflict/list_conflicts return conflict-journal records, not
            // graph nodes — a conflict id is not the kind of entity "that" can
            // resolve against across turns.
            Tool::SearchSkills
            | Tool::RouteClarify
            | Tool::ListConflicts
            | Tool::GetConflict
            | Tool::GetWorkflowState => false,
            // get_play is called with a play's id, which the turn already holds:
            // it surfaces no node the turn did not have.
            Tool::GetPlay => false,
            Tool::CreateNode
            | Tool::UpdateNode
            | Tool::CreateSchema
            | Tool::UpdateSchema
            | Tool::UpdateTaskStatus
            | Tool::CreateRelationship
            | Tool::DeleteNode
            | Tool::CreateNodesFromMarkdown
            | Tool::DismissConflict
            | Tool::AdoptExistingConflict
            | Tool::MergeConflict
            | Tool::UpdatePlay
            | Tool::DeleteRelationship
            | Tool::UpdateRelationship
            | Tool::RequestInput
            | Tool::CreateTask
            | Tool::AddComment
            | Tool::ReplyToComment
            | Tool::EditComment
            | Tool::DeleteComment => false,
        }
    }

    /// Whether this tool has a required parameter whose description sends the
    /// model to the `EXISTING SCHEMAS` block that only Stage-2 routing
    /// (`routing::render_candidates_for_prompt`) injects.
    ///
    /// An exhaustive match, not a list, so a future tool with the same
    /// dependency cannot silently default to "safe on fail-open": the
    /// compiler makes the author state whether the tool's required
    /// parameters stand on their own.
    ///
    /// `resolve_query`'s `node_type` is `required` and its description reads
    /// "copy the id exactly from the EXISTING SCHEMAS block" — on the
    /// fail-open path (no candidate cleared the Stage-2 score gate) that
    /// block never renders, so the model is directed to copy from context it
    /// cannot see. `search_nodes` carries the identical wording but
    /// `node_type` there is optional, so omitting it is a valid fallback;
    /// only a *required* dependency makes the tool unusable without routing.
    pub fn requires_routed_guidance(self) -> bool {
        match self {
            Tool::ResolveQuery => true,
            Tool::SearchNodes
            | Tool::SearchSemantic
            | Tool::GetNode
            | Tool::CreateNode
            | Tool::UpdateNode
            | Tool::CreateSchema
            | Tool::UpdateSchema
            | Tool::UpdateTaskStatus
            | Tool::CreateRelationship
            | Tool::GetRelatedNodes
            | Tool::SearchSkills
            | Tool::DeleteNode
            | Tool::CreateNodesFromMarkdown
            | Tool::RouteClarify
            | Tool::ListConflicts
            | Tool::GetConflict
            | Tool::DismissConflict
            | Tool::AdoptExistingConflict
            | Tool::MergeConflict
            | Tool::GetWorkflowState
            | Tool::GetPlay
            | Tool::UpdatePlay
            | Tool::RunQuery
            | Tool::GetNodeContext
            | Tool::DeleteRelationship
            | Tool::UpdateRelationship
            | Tool::RequestInput
            | Tool::CreateTask
            | Tool::AddComment
            | Tool::ReplyToComment
            | Tool::EditComment
            | Tool::DeleteComment => false,
        }
    }

    /// The parameter in which a call names a type that already exists, for
    /// the tools that have one. A routed turn with an offered set holds this
    /// parameter to it — see `routing::offered_types`.
    ///
    /// An exhaustive match, so a new tool forces a decision about whether it
    /// names an existing type.
    ///
    /// `update_node` has none: it takes a node id, and is held by that node's
    /// type instead (see [`Tool::held_node_id_parameter`]). `create_schema`
    /// has none either: the type it names is the one being defined.
    /// `search_semantic`'s
    /// `node_types` is not one: it narrows a search by meaning across the
    /// graph, a list of filters rather than the single type a call acts on,
    /// and a turn held to its skills' types may still read around them.
    pub fn existing_type_parameter(self) -> Option<&'static str> {
        match self {
            Tool::CreateNode | Tool::SearchNodes | Tool::ResolveQuery => Some("node_type"),
            Tool::UpdateSchema => Some("schema_id"),
            Tool::UpdateNode
            | Tool::CreateSchema
            | Tool::SearchSemantic
            | Tool::GetNode
            | Tool::UpdateTaskStatus
            | Tool::CreateRelationship
            | Tool::GetRelatedNodes
            | Tool::SearchSkills
            | Tool::DeleteNode
            | Tool::CreateNodesFromMarkdown
            | Tool::RouteClarify
            | Tool::ListConflicts
            | Tool::GetConflict
            | Tool::DismissConflict
            | Tool::AdoptExistingConflict
            | Tool::MergeConflict
            | Tool::GetWorkflowState
            | Tool::GetPlay
            | Tool::UpdatePlay => None,
            // Names a saved query, whose type is the query's own to state.
            Tool::RunQuery => None,
            // Take node ids, and name relationships, not types.
            Tool::GetNodeContext | Tool::DeleteRelationship | Tool::UpdateRelationship => None,
            // Takes ids and acts on a task or issue.
            Tool::RequestInput => None,
            // Its own `node_type` is task or issue, a closed pair, not a
            // type the call names out of the types in scope.
            Tool::CreateTask => None,
            // Take the id of a node or a comment; a comment's type is fixed.
            Tool::AddComment | Tool::ReplyToComment | Tool::EditComment | Tool::DeleteComment => {
                None
            }
        }
    }

    /// The parameter in which a call names the node it changes, for the tools
    /// a routed turn holds by that node's type. Such a tool has no type
    /// argument to hold, so on a turn with an offered set
    /// (`routing::offered_types`) dispatch looks the node's type up and
    /// refuses the call when the type is outside the set.
    ///
    /// An exhaustive match, so a new tool forces a decision about whether it
    /// is held this way.
    pub fn held_node_id_parameter(self) -> Option<&'static str> {
        match self {
            Tool::UpdateNode => Some("id"),
            // Held by their type argument (see `existing_type_parameter`).
            Tool::CreateNode | Tool::SearchNodes | Tool::ResolveQuery | Tool::UpdateSchema => None,
            // Take no id of an existing node to change.
            Tool::CreateSchema
            | Tool::SearchSemantic
            | Tool::SearchSkills
            | Tool::CreateNodesFromMarkdown
            | Tool::RouteClarify
            | Tool::ListConflicts
            | Tool::GetWorkflowState => None,
            // Reads by id. A held turn may follow a relationship from one of
            // its records to a related record of another type.
            Tool::GetNode
            | Tool::GetRelatedNodes
            | Tool::GetConflict
            | Tool::GetPlay
            | Tool::GetNodeContext => None,
            // A read of whatever a saved query selects: it changes no node.
            Tool::RunQuery => None,
            // Writes a play and nothing else: its own type check refuses any
            // other node, so there is no type for the hold to add.
            Tool::UpdatePlay => None,
            // Has its own score bar and confirmation.
            Tool::DeleteNode => None,
            // Writes by id that the hold does not cover: widening it to them
            // is a separate decision.
            Tool::UpdateTaskStatus
            | Tool::CreateRelationship
            | Tool::DeleteRelationship
            | Tool::UpdateRelationship
            | Tool::DismissConflict
            | Tool::AdoptExistingConflict
            | Tool::MergeConflict => None,
            // Acts on a task or issue and never changes its type.
            Tool::RequestInput => None,
            Tool::CreateTask => None,
            // Write a comment, never the node it is on, so the node's type
            // has nothing to hold. delete_comment has its own score bar and
            // confirmation, as delete_node does.
            Tool::AddComment | Tool::ReplyToComment | Tool::EditComment | Tool::DeleteComment => {
                None
            }
        }
    }
}

/// [`Tool::existing_type_parameter`] by wire name. An unrecognised name has
/// no such parameter.
pub fn existing_type_parameter_tool(tool: &str) -> Option<&'static str> {
    Tool::from_name(tool).and_then(Tool::existing_type_parameter)
}

/// [`Tool::held_node_id_parameter`] by wire name. An unrecognised name has no
/// such parameter.
pub fn held_node_id_parameter_tool(tool: &str) -> Option<&'static str> {
    Tool::from_name(tool).and_then(Tool::held_node_id_parameter)
}

/// Whether a tool's required parameters depend on Stage-2 routing guidance,
/// by wire name. Computed from the registry; an unrecognised name is not
/// excluded — `stage2_tools`'s existing empty-whitelist fallback already
/// handles that case.
///
/// Naming this tool alone doesn't say whether that guidance is actually
/// *available* on a given turn — it can be absent on more than just the
/// fail-open path (`stage2_tools`'s own exclusion), also on
/// `routing_disabled` turns and when a clearing candidate's own
/// `schema_metadata` renders no entity-types sub-block. See
/// `routing::tools_with_available_guidance` for the availability check.
pub fn requires_routed_guidance_tool(tool: &str) -> bool {
    Tool::from_name(tool).is_some_and(Tool::requires_routed_guidance)
}

/// Where a write tool's result names the node it wrote. See
/// [`Tool::written_node`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrittenNode {
    /// The result reports the node it produced or changed under this key, and
    /// the model is shown that id as the write's node.
    Reported(&'static str),
    /// The write has no node of its own to report (a relationship, a merge, a
    /// whole imported subtree): its record is kept on the node under this key.
    Anchor(&'static str),
}

impl WrittenNode {
    /// The result key naming the node.
    pub fn key(self) -> &'static str {
        match self {
            Self::Reported(key) | Self::Anchor(key) => key,
        }
    }
}

/// The node a successful call of `tool` wrote, by wire name. `None` for an
/// unrecognised name.
pub fn written_node(tool: &str) -> Option<WrittenNode> {
    Tool::from_name(tool).and_then(Tool::written_node)
}

/// What a repeat of a tool call means for graph state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteSemantics {
    /// Does not change user-visible graph state. A repeat wastes an iteration,
    /// nothing more. (Reads may still persist internal upkeep such as lazy
    /// schema migration, which is convergent and invisible to the caller.)
    Read,
    /// Changes state, but a repeat with identical arguments converges on the
    /// same result rather than producing a second copy.
    IdempotentWrite,
    /// Changes state, and a repeat is either rejected by the tool's own
    /// validation or is a no-op — never a second copy. Both happen within one
    /// tool: a repeated `update_schema` add or rename is an error, while a
    /// repeated remove simply finds nothing left to remove.
    ///
    /// Not guarded, for a reason beyond the tool handling redundancy itself:
    /// the guard keys on whole-call arguments, and a call in this category may
    /// batch independent edits, so repeating one applied edit alongside a new
    /// one is not the same write yet would be refused wholesale.
    SelfLimitingWrite,
    /// Changes state, and a repeat with identical arguments produces a second
    /// copy of the user's data. These are what the cross-turn guard refuses.
    DuplicableWrite,
}

/// Whether a repeat of this tool in a *later turn* must be refused.
///
/// Resolves the wire name through the registry, so the set is computed from
/// [`Tool::write_semantics`] rather than restated. An unknown name is not
/// guarded: the guard blocks work, so an unrecognised tool must fail open.
pub fn is_cross_turn_guarded_tool(tool: &str) -> bool {
    Tool::from_name(tool).is_some_and(Tool::duplicate_is_destructive)
}

/// Whether a tool changes graph state, by wire name. Computed from the registry.
pub fn is_write_tool(tool: &str) -> bool {
    Tool::from_name(tool).is_some_and(Tool::is_write)
}

/// Say on a `run_query` result how many nodes the query's `permitted` filter
/// left out because the rules could not be evaluated for them, so the result
/// is not read as every node the change is allowed for.
fn note_permitted_unresolved(result: &mut Value, unresolved: usize) {
    if unresolved > 0 {
        result["permitted_unresolved"] = json!(format!(
            "{unresolved} node(s) were left out: the query's permitted filter could not \
             evaluate the rules for them."
        ));
    }
}

/// Whether a tool call changes graph state: a write tool, not asked for as a
/// dry run. A dry run of a write evaluates the rules and writes nothing, so
/// it is no evidence that the turn acted.
///
/// Only `update_node` has a dry run. On any other write tool a `dry_run`
/// argument is not a parameter, the call is attempted as the write it names,
/// and it counts as one.
pub fn is_write_call(tool: &str, args: &Value) -> bool {
    let dry_run = matches!(Tool::from_name(tool), Some(Tool::UpdateNode))
        && args.get("dry_run").and_then(Value::as_bool) == Some(true);
    is_write_tool(tool) && !dry_run
}

/// Whether a tool's successful result can surface a concrete graph node, by
/// wire name. Computed from the registry.
///
/// An unrecognised name resolves nothing — same fail-open direction as
/// [`is_write_tool`]: an unknown tool is not treated as evidence either way.
pub fn resolves_entities_tool(tool: &str) -> bool {
    Tool::from_name(tool).is_some_and(Tool::resolves_entities)
}

/// Whether a tool irreversibly removes user data, by wire name. Computed from
/// the registry.
///
/// An unrecognised name is **not** destructive. This is the opposite of how
/// `routing::skill_is_mutating` treats an unknown name, and the asymmetry is
/// deliberate: there, an unknown blast radius must not get the *lower* bar, so
/// the unknown case is pushed up to "mutating". Here, an unknown name is
/// already covered by that mutating classification, and calling it destructive
/// as well would raise the strictest bar in the system on every skill that
/// merely has a typo'd or externally-registered tool in its whitelist.
/// Destructiveness is an affirmative claim about a tool this build actually
/// knows.
pub fn removes_user_data_tool(tool: &str) -> bool {
    Tool::from_name(tool).is_some_and(Tool::removes_user_data)
}

/// Turn every enum field in `args[key]` that carries no values into a text
/// field, and return the names of the fields changed.
///
/// An enum field without values cannot be stored, and the model sends one
/// when the request names a field and no values for it. Measured on the
/// locked model, "start tracking our planning cycles" produced
/// `{"name": "status", "type": "enum"}` in 3 of 3 reps, and the refusal did not
/// lead to a call that could succeed in any of them: the model answered it by
/// calling `update_schema` to add values to the type that had not been
/// created, and rewording the refusal in this tool's own terms changed
/// nothing. A result the model has to act on is a plan (ADR-064 rule 4), so
/// the tool does what its description used to ask of the model. The field is
/// created as text, and the result says so
/// ([`with_created_as_text_note`]).
///
/// Only this tool boundary is lenient. The CLI's `schema create` and the
/// stored schema's own validation still refuse an enum without values.
///
/// Only that one shape is changed: a value list that is absent, null or
/// empty, under both `coreValues` and `userValues`. A list that is present
/// and malformed is the handler's error to report, not a field with no
/// values.
fn enum_fields_without_values_as_text(args: &mut Value, key: &str) -> Vec<String> {
    let mut changed = Vec::new();
    let Some(fields) = args.get_mut(key).and_then(Value::as_array_mut) else {
        return changed;
    };
    for field in fields.iter_mut().filter_map(Value::as_object_mut) {
        let is_enum = field.get("type").and_then(Value::as_str) == Some("enum");
        let lists_nothing = |key: &str| match field.get(key) {
            None | Some(Value::Null) => true,
            Some(Value::Array(values)) => values.is_empty(),
            Some(_) => false,
        };
        if is_enum && lists_nothing("coreValues") && lists_nothing("userValues") {
            field.insert("type".to_string(), json!("text"));
            field.remove("coreValues");
            field.remove("userValues");
            if let Some(name) = field.get("name").and_then(Value::as_str) {
                changed.push(name.to_string());
            }
        }
    }
    changed
}

/// `result` with a note naming the fields
/// [`enum_fields_without_values_as_text`] changed, when it changed any.
///
/// Under `notes`, beside the result's own `warnings`: this is the key and
/// wording the change was measured with, and a warning there is about a field
/// name, where this says what the tool did.
fn with_created_as_text_note(mut result: Value, as_text: &[String]) -> Value {
    if as_text.is_empty() {
        return result;
    }
    if let Some(object) = result.as_object_mut() {
        let notes: Vec<String> = as_text
            .iter()
            .map(|name| {
                format!("Field '{name}' was sent as an enum with no values, so it is a text field.")
            })
            .collect();
        object.insert("notes".to_string(), json!(notes));
    }
    result
}

/// Rewrite a field name written as words joined by hyphens or spaces
/// ("deprecation-date") to its snake_case spelling ("deprecation_date"), the
/// form the tool's description asks for, and name each rewrite for the result.
///
/// The model repeats the hyphen when told it is refused (the same call three
/// times in the routing eval's `indirect-schema-*` scenarios), so the refusal
/// is a plan it never carries out (ADR-064 rule 4). A name no rewrite can fix
/// is left for the handler to refuse.
fn field_names_as_snake_case(args: &mut Value, key: &str) -> Vec<String> {
    let mut notes = Vec::new();
    let Some(fields) = args.get_mut(key).and_then(Value::as_array_mut) else {
        return notes;
    };
    for field in fields.iter_mut().filter_map(Value::as_object_mut) {
        let Some(name) = field.get("name").and_then(Value::as_str) else {
            continue;
        };
        if let Some(snake) = nodespace_core::behaviors::snake_case_field_name(name) {
            notes.push(format!(
                "Field '{name}' was stored as '{snake}': a field name is lowercase snake_case."
            ));
            field.insert("name".to_string(), json!(snake));
        }
    }
    notes
}

/// `result` with `extra` added to its `notes`, beside any it already has.
fn with_extra_notes(mut result: Value, extra: Vec<String>) -> Value {
    if extra.is_empty() {
        return result;
    }
    if let Some(object) = result.as_object_mut() {
        let notes = object.entry("notes").or_insert_with(|| json!([]));
        if let Some(list) = notes.as_array_mut() {
            list.extend(extra.into_iter().map(Value::String));
        }
    }
    result
}

/// A key the model sent with the type in front (`task__status`), read as the
/// field it names.
#[derive(Debug, PartialEq)]
struct StoredAs {
    sent: String,
    stored: String,
}

/// Read `<type>__<field>` keys as the field, and refuse a key no schema in the
/// type's chain declares.
///
/// The model sends a field the type declares with the type in front
/// (`task__status`); the description once asked for that. Such a key is
/// stored as the field when the type declares it, and the result says so
/// ([`with_stored_as_note`]). A key whose new name is already in `props` is
/// left alone, since two values would claim one field.
///
/// A key the type does not declare is refused here, with the same reading the
/// store gives it, and the model is told what to do with the value (ADR-112
/// section 11): say which value was refused, offer to add the field as a
/// separate request, never add it itself, and never drop the value without
/// saying so. Adding a field changes every node of the type, so it is the
/// user's decision.
async fn read_typed_keys(
    ns: &NodeService,
    tool: &str,
    node_type: &str,
    props: &mut serde_json::Map<String, Value>,
) -> Result<Vec<StoredAs>, ToolError> {
    // A type that cannot be resolved is the write's own error to report.
    let Ok(undeclared) = ns.undeclared_keys(node_type, props).await else {
        return Ok(Vec::new());
    };
    let typed = format!("{node_type}__");
    let mut moved = Vec::new();
    let mut refused = Vec::new();
    for sent in undeclared {
        let field = sent
            .strip_prefix(&typed)
            .filter(|field| !field.is_empty())
            .map(str::to_string);
        let declared = match &field {
            Some(field) => ns.declares_field(node_type, field).await.unwrap_or(false),
            None => false,
        };
        match field {
            Some(field) if declared && !props.contains_key(&field) => {
                if let Some(value) = props.remove(&sent) {
                    props.insert(field.clone(), value);
                    moved.push(StoredAs {
                        sent,
                        stored: field,
                    });
                }
            }
            Some(_) if declared => {}
            _ => refused.push(sent),
        }
    }
    if refused.is_empty() {
        return Ok(moved);
    }
    Err(ToolError::UndeclaredKeys {
        tool: tool.to_string(),
        node_type: node_type.to_string(),
        keys: refused,
    })
}

/// The `create_relationship` arguments that write a relationship from the type
/// that declares it. A reverse name (a task's `assignee`) is not written from
/// its own end: the declaring type (a person) writes it under the forward name
/// (`tasks`), the node it is read from being the target.
fn reverse_relationship_call(declaring: &str, target_type: &str, forward: &str) -> String {
    format!(
        "from_id the '{declaring}' node's id, to_id the '{target_type}' node's id, \
         relationship_type '{forward}'"
    )
}

/// Why `create_relationship` cannot write `name` between these two nodes, when
/// the reason is that `name` is a reverse name read from one of them: the call
/// that does write it. `None` when `name` is no such name, or when the other
/// node is not of the type that declares the relationship (a hint sending the
/// caller to a node neither of these is would mislead), leaving the store's
/// own error to stand.
async fn reverse_name_hint(
    ns: &NodeService,
    from_id: &str,
    to_id: &str,
    name: &str,
) -> Option<String> {
    for (id, other_id) in [(from_id, to_id), (to_id, from_id)] {
        let Ok(Some(node)) = ns.get_node(id).await else {
            continue;
        };
        let Ok(Some(hop)) = query_ops::relationship_named(ns, &node.node_type, name).await else {
            continue;
        };
        if query_ops::is_built_in_inbound(&hop) {
            continue;
        }
        let Some(declaring) = &hop.source_type else {
            continue;
        };
        // The other node must be of the type that declares the relationship,
        // or one that extends it. Another type may hold a relationship of the
        // same forward name (a project's `tasks`), which is no reason to send
        // the caller to it.
        let Ok(Some(other)) = ns.get_node(other_id).await else {
            continue;
        };
        if !query_ops::type_extends(ns, &other.node_type, declaring).await {
            continue;
        }
        let call = reverse_relationship_call(declaring, &node.node_type, &hop.relationship_type);
        return Some(format!(
            "'{name}' is how a '{}' node reads a relationship that '{declaring}' declares, so \
             it cannot be created under that name from either end. Call create_relationship \
             with {call}.",
            node.node_type
        ));
    }
    None
}

/// Refuse a key that names a relationship of `node_type`, with the call that
/// sets it.
///
/// A relationship holds no value: a task's `assignee` is an edge to a person
/// node. Stored as a property it succeeds, changes nothing a reader sees, and
/// the reply describes the intent rather than the outcome. The key may arrive
/// bare or with the type in front (`task__assignee`), so both are read as the
/// name. Refused rather than rewritten: the edge needs
/// the other node's id, which a field value does not carry.
async fn refuse_relationship_keys(
    ns: &NodeService,
    tool: &str,
    node_type: &str,
    props: &serde_json::Map<String, Value>,
) -> Result<(), ToolError> {
    let typed = format!("{node_type}__");
    for sent in props.keys() {
        let name = sent.strip_prefix(&typed).unwrap_or(sent);
        // A field the type declares is a field, whatever a relationship toward
        // it is called: a user's `incident-report` may hold a `resolved` field
        // while another type's relationship reaches reports under that name.
        // A schema that cannot be read is not grounds to refuse a write.
        if !matches!(ns.declares_field(node_type, name).await, Ok(false)) {
            continue;
        }
        let Ok(Some(hop)) = query_ops::relationship_named(ns, node_type, name).await else {
            continue;
        };
        // A built-in inbound name (`child_of`, `mentioned_by`) is not written
        // from either end the way a declared one is: left to the store.
        if query_ops::is_built_in_inbound(&hop) {
            continue;
        }
        let reaches = hop
            .far_type
            .as_ref()
            .map(|far| format!(" (to a '{far}' node)"))
            .unwrap_or_default();
        // A reverse name (a task's `assignee`) is written from the type that
        // declared it, under the forward name (a person's `tasks`).
        let call = match &hop.source_type {
            Some(declaring) => {
                reverse_relationship_call(declaring, node_type, &hop.relationship_type)
            }
            None => format!(
                "from_id the '{node_type}' node's id, to_id the id of the node it must reach, \
                 relationship_type '{}'",
                hop.relationship_type
            ),
        };
        // A create stored nothing, so there is no '{node_type}' id yet: the
        // edge is made after the record exists, from the id the create
        // returns. Saying only "call create_relationship" left a model
        // naming a placeholder for an id that did not exist.
        let how = if tool == "create_node" {
            format!(
                "so it cannot be set as a value and the '{node_type}' was not created. Call \
                 create_node again without '{sent}' and with the other values unchanged, then \
                 call create_relationship with {call}; the '{node_type}' id is in the create's \
                 result and the other id comes from a search."
            )
        } else {
            format!(
                "so it cannot be set as a value and nothing was stored. To set it, call \
                 create_relationship with {call}; take the ids from a search."
            )
        };
        return Err(ToolError::InvalidArguments {
            tool: tool.to_string(),
            reason: format!(
                "'{sent}': '{name}' is a relationship of '{node_type}'{reaches}, not a field, \
                 {how}"
            ),
        });
    }
    Ok(())
}

/// `result` with a note naming each key [`read_typed_keys`] rewrote, when it
/// rewrote any. Under `notes`, like [`with_created_as_text_note`]: what the
/// tool did, stated as a fact about the stored record.
///
/// On a dry run nothing is stored, so the note says where the key would go.
fn with_stored_as_note(
    mut result: Value,
    node_type: &str,
    moved: &[StoredAs],
    dry_run: bool,
) -> Value {
    if moved.is_empty() {
        return result;
    }
    let verb = if dry_run { "would be" } else { "is" };
    if let Some(object) = result.as_object_mut() {
        let notes: Vec<String> = moved
            .iter()
            .map(|StoredAs { sent, stored }| {
                format!(
                    "'{sent}' is the '{node_type}' field '{stored}', so it {verb} stored as \
                     '{stored}'."
                )
            })
            .collect();
        object.insert("notes".to_string(), json!(notes));
    }
    result
}

/// All tool definitions for the graph executor, derived from the registry.
pub fn all_tool_definitions() -> Vec<ToolDefinition> {
    // Force evaluation of the completeness proof; an associated const is only
    // checked where it is used.
    const _: () = Tool::ALL_IS_COMPLETE;
    Tool::ALL.iter().map(|t| t.definition()).collect()
}

/// Whether a tool is withheld from the local agent's model-facing surface.
///
/// `search_skills` is retrieval, and ADR-038 makes retrieval a deterministic
/// system step rather than a model tool call — offering it back to the model
/// is the single-turn pull that ADR rejects, because it lets the model set K
/// and bypasses the trust filter. Routing renders its retrieved candidates
/// into the prompt instead. The tool stays in [`Tool::ALL`] (and keeps its
/// seeded tool node); external agents reach skills through
/// `nodespace skill find`, and only the local loop withholds the tool.
pub fn is_system_only_tool(tool: &str) -> bool {
    matches!(Tool::from_name(tool), Some(Tool::SearchSkills))
}

/// Tool definitions offered to the local agent's model, excluding those the
/// system reserves for itself. See [`is_system_only_tool`].
pub fn model_facing_tool_definitions() -> Vec<ToolDefinition> {
    all_tool_definitions()
        .into_iter()
        .filter(|t| !is_system_only_tool(&t.name))
        .collect()
}

// ---------------------------------------------------------------------------
// GraphToolExecutor
// ---------------------------------------------------------------------------

/// Executes graph operation tools against `NodeService` and `NodeEmbeddingService`.
///
/// Service references are injected directly, decoupling this crate from
/// Tauri-specific `AppServices`. The desktop-app layer is responsible for
/// resolving services and constructing this executor.
pub struct GraphToolExecutor {
    /// Node service for graph operations. `None` if services aren't initialized yet.
    pub node_service: Option<Arc<NodeService>>,
    /// Shared handle to the embedding service for semantic search and skill
    /// routing. Read per-call so the executor always sees the current value,
    /// even when the embedding model finishes loading after this executor is
    /// built. See [`SharedEmbeddingService`].
    pub embedding_service: SharedEmbeddingService,
    /// The chat inference engine, used by `resolve_query` to make its own
    /// scoped nested inference call. Unlike `embedding_service`, this is fixed
    /// at construction — the daemon rebuilds the whole executor (with a fresh
    /// engine) on every model load/switch, so there is no later-arriving value
    /// to read live. `None` only in tests that construct an executor with no
    /// engine at all. See [`SharedChatInferenceEngine`].
    pub inference_engine: SharedChatInferenceEngine,
    /// This database's Play engine lifecycle manager, for `get_workflow_state`.
    /// `None` only in tests that construct an executor with no playbook engine.
    pub playbook_lifecycle: Option<
        std::sync::Arc<std::sync::RwLock<nodespace_core::playbook::PlaybookLifecycleManager>>,
    >,
}

impl GraphToolExecutor {
    // -- Individual tool implementations --

    /// The single query tool: find, list, and filter nodes by title, type,
    /// and/or typed properties.
    ///
    /// Routing is by capability, transparent to the model:
    /// - **No property filters and no sorting** (plain title keyword and/or
    ///   type listing) → `node_ops::query_nodes`.
    /// - **Property filters or sorting present** → `query_ops::execute_query`
    ///   (`QueryService`), which pushes typed property conditions to SQL
    ///   `json_extract` — the correct path for operators and date comparisons,
    ///   and the only one that honours `sorting`.
    ///
    /// Both filter a keyword against `title`, so which one runs never changes
    /// which nodes a keyword selects.
    ///
    /// Both paths return each node's `properties` in the summary.
    /// Shared search core behind `search_nodes` and `resolve_query`.
    ///
    /// Both tools resolve a `(node_type, query, filters, sorting, limit)`
    /// tuple to the same node summaries — `resolve_query` differs only in
    /// where that tuple comes from (an LLM decomposition step rather than
    /// the model's direct arguments) and in what it does with the result
    /// (pick/discriminate rather than hand back the whole list). Sharing
    /// this core keeps both tools' notion of "what a query means" identical.
    async fn run_node_query(
        &self,
        node_type: Option<String>,
        query: String,
        filters: Vec<query_ops::AgentFilterItem>,
        sorting: Option<Vec<query_ops::AgentSortItem>>,
        limit: usize,
        tool_name: &str,
    ) -> Result<Vec<Value>, ToolError> {
        let ns = self.node_service()?;

        // A conversation is not something to find. The chat a request arrives
        // in is titled from the user's own words, so a keyword search for
        // those words returns the chat itself as its best match — and the
        // model then reports its own conversation back as the answer.
        let scoped_to_conversations = match node_type.as_deref() {
            Some(t) if !t.is_empty() && t != "*" => is_conversation_type(&ns, t, tool_name).await?,
            _ => false,
        };
        if scoped_to_conversations {
            return Err(ToolError::InvalidArguments {
                tool: tool_name.to_string(),
                reason: "Conversations cannot be searched. Search for the notes, documents, or \
                         records the user is asking about instead."
                    .to_string(),
            });
        }
        // "", whitespace-only, and the conventional wildcard "*" all mean
        // "enumerate — no title/content keyword filter" rather than a
        // literal search term (matches the CLI/gRPC `search_semantic` path's
        // `normalize_enumerate_query`, so both surfaces agree on what counts
        // as "list everything"). Without this, `query: "*"` was treated as a
        // literal 1-character `contains` filter that (almost) nothing
        // matches, silently returning zero results.
        let query = search_ops::normalize_enumerate_query(&query);

        // Routing, by capability.
        //
        // `sorting` is only honoured by the QueryService path, so a sorted
        // request routes there even with no property filters. Sending it down
        // the `query_nodes` branch instead would accept the argument, drop
        // it, and hand back an arbitrary row reported as a success — the
        // shape a model reads as "the largest one" when asking for a
        // superlative via `sorting` + `limit: 1`.
        //
        // Both branches match the keyword against TITLE, so which one runs
        // cannot change what a keyword means. That matters because title is
        // not simply the content: a schema carrying a `title_template` builds
        // it from properties instead, so matching content there would
        // silently return a DIFFERENT set — trading the dropped-sort bug for
        // a dropped-keyword one.
        //
        // Both branches leave conversations out in the statement itself, so
        // `limit` counts only rows that come back: any number of recent chats
        // ahead of the notes in a newest-first listing costs the caller
        // nothing.
        let sorted = sorting.as_ref().is_some_and(|s| !s.is_empty());

        let output = if filters.is_empty() && !sorted {
            // Title/type listing: only `node_ops::query_nodes` filters by title.
            let filters = query.map(|q| {
                vec![node_ops::QueryFilterItem {
                    field: "title".to_string(),
                    operator: "contains".to_string(),
                    value: Value::String(q),
                }]
            });

            node_ops::query_nodes_excluding(
                &ns,
                node_ops::QueryNodesInput {
                    node_type,
                    limit: Some(limit),
                    offset: None,
                    collection_id: None,
                    collection: None,
                    filters,
                },
                CONVERSATION_TYPES,
            )
            .await
            .map_err(|e| ops_error_to_tool(e, tool_name))?
        } else {
            // Typed property query: route through QueryService (SQL json_extract).
            // A non-empty keyword is added as a title filter alongside the
            // property predicates, so it selects the same nodes the
            // `query_nodes` branch above would have selected.
            let mut filters = filters;
            if let Some(q) = query {
                filters.push(query_ops::AgentFilterItem {
                    filter_type: Some("metadata".to_string()),
                    operator: "contains".to_string(),
                    property: Some("title".to_string()),
                    value: Some(Value::String(q)),
                    case_sensitive: Some(false),
                    ..Default::default()
                });
            }

            query_ops::execute_query_excluding(
                &ns,
                query_ops::ExecuteQueryInput {
                    target_type: node_type.unwrap_or_else(|| "*".to_string()),
                    filters,
                    sorting,
                    limit: Some(limit),
                },
                CONVERSATION_TYPES,
            )
            .await
            .map_err(|e| ops_error_to_tool(e, tool_name))?
        };

        // Truncate node data for token efficiency. Properties are always
        // included so the model can see and act on typed fields (status,
        // amount, etc.).
        Ok(output.nodes.iter().map(search_result_summary).collect())
    }

    /// Turn a property filter that names a relationship into the relationship
    /// filter it was asking for, when it carries the id of the node to reach.
    ///
    /// A task's `assignee` is the other end of a person's `tasks`, so
    /// `{"property":"assignee","value":"<name> (id <uuid>)"}` matches nothing,
    /// and an empty result reads as an answer. The model has the id by then (it
    /// is in the prompt), so the call is run as the relationship filter it
    /// meant, and each rewrite is reported on the result as a fact. A filter
    /// that names no node that exists is left alone, and the query then refuses
    /// it with the filter shape to use.
    async fn relationship_filters_from_properties(
        &self,
        node_type: Option<&str>,
        filters: Vec<query_ops::AgentFilterItem>,
    ) -> (Vec<query_ops::AgentFilterItem>, Vec<String>) {
        let Ok(ns) = self.node_service() else {
            return (filters, Vec::new());
        };
        let mut rewrites = Vec::new();

        // A relationship filter that names the node to reach somewhere other
        // than `node_id`: the model writes the id into `value` or `property`.
        // The node it names is the one the path must reach.
        let mut repaired = Vec::with_capacity(filters.len());
        for mut filter in filters {
            // Only an equality names a node to reach; a negated or `contains`
            // filter is left for the query to refuse.
            if filter.path.is_some()
                && filter.node_id.is_none()
                && filter.operator == "equals"
                && filter.negate != Some(true)
            {
                // A value beside a real property name is a comparison on the
                // far node, which happens to be a UUID; only a missing
                // property, or a label that ends in `id` after a separator
                // (`person-id`, `person_id`), makes the value the node to
                // reach. Other spellings (`personId`) are not guessed at.
                let in_property = filter.property.as_deref().and_then(uuid_in);
                let value_names_node = filter.property.as_deref().is_none_or(|p| {
                    let p = p.to_ascii_lowercase();
                    p == "id" || p.ends_with("-id") || p.ends_with("_id")
                });
                let in_value = filter
                    .value
                    .as_ref()
                    .and_then(Value::as_str)
                    .and_then(uuid_in)
                    .filter(|_| value_names_node);
                if let Some(id) = in_property.or(in_value) {
                    if ns.get_node(&id).await.ok().flatten().is_some() {
                        rewrites.push(format!(
                            "the relationship filter named {id} outside 'node_id'; used it as \
                             'node_id'"
                        ));
                        filter.node_id = Some(id);
                        filter.filter_type = Some("relationship".to_string());
                        filter.property = None;
                        filter.value = None;
                    }
                }
            }
            repaired.push(filter);
        }
        let filters = repaired;

        let Some(node_type) = node_type.filter(|t| !t.is_empty() && *t != "*") else {
            return (filters, rewrites);
        };
        let Ok((fields, _, _)) = ns.resolve_field_owners(node_type).await else {
            return (filters, rewrites);
        };
        let mut out = Vec::with_capacity(filters.len());
        for filter in filters {
            // Only an equality is a relationship to a node. A negated filter,
            // or `contains`, rewritten into one would answer the opposite
            // question and report it as what was asked.
            let is_equality = filter.operator == "equals" && filter.negate != Some(true);
            let name = match (filter.filter_type.as_deref(), filter.property.as_deref()) {
                (None | Some("property"), Some(name))
                    if is_equality
                        && !name.contains('.')
                        && !fields.iter().any(|f| f.name == name) =>
                {
                    name.to_string()
                }
                _ => {
                    out.push(filter);
                    continue;
                }
            };
            let target = filter
                .value
                .as_ref()
                .and_then(Value::as_str)
                .and_then(uuid_in);
            let found = match &target {
                Some(id) => ns.get_node(id).await.ok().flatten(),
                None => None,
            };
            let Some(found) = found else {
                out.push(filter);
                continue;
            };
            let Some(relationship) =
                relationship_meant(&ns, node_type, &name, &found.node_type).await
            else {
                out.push(filter);
                continue;
            };
            let rewritten = serde_json::from_value::<query_ops::AgentFilterItem>(json!({
                "type": "relationship",
                "operator": "equals",
                "path": [relationship],
                "node_id": found.id,
            }));
            match rewritten {
                Ok(item) => {
                    let reading = if relationship == name {
                        format!("'{name}' is a relationship of '{node_type}', not a field")
                    } else {
                        format!(
                            "'{name}' is not a field of '{node_type}'; read as its relationship \
                             '{relationship}'"
                        )
                    };
                    rewrites.push(format!(
                        "{reading}: matched {node_type} nodes whose '{relationship}' is {} ({})",
                        found.title.as_deref().unwrap_or(&found.content),
                        found.id
                    ));
                    out.push(item);
                }
                Err(_) => out.push(filter),
            }
        }
        (out, rewrites)
    }

    async fn exec_search_nodes(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: SearchNodesParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "search_nodes".to_string(),
                reason: e.to_string(),
            })?;
        let limit = params.limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
        // Kept for the empty-result branch below, which needs to know which
        // type was scoped after `params` is consumed by the query.
        let queried_type = params.node_type.clone();

        let (filters, rewrites) = self
            .relationship_filters_from_properties(queried_type.as_deref(), params.filters)
            .await;
        let summaries = self
            .run_node_query(
                params.node_type,
                params.query,
                filters,
                params.sorting,
                limit,
                "search_nodes",
            )
            .await?;

        let mut result = json!({ "count": summaries.len(), "nodes": summaries });
        if !rewrites.is_empty() {
            result["filters_rewritten"] = json!(rewrites);
        }

        // A zero-result type-scoped search is the one outcome the model cannot
        // read: "no node matches this filter" and "the field I filtered on
        // does not exist" look identical, and the observed failure is the model
        // resolving that ambiguity by asking the user to confirm a field name
        // (`status`) and an enum value (`open`) the schema already defines.
        // Naming the type's filterable fields here — on the tool result, per
        // ADR-064 rule 4 — makes the two distinguishable without touching the
        // routing block's deliberate core-type exclusion.
        //
        // Scoped to the empty case on purpose: appending a field list to every
        // successful search would put a schema block in front of the model on
        // turns that never needed one, which is the dilution the resident-prompt
        // findings warn against.
        if summaries.is_empty() {
            if let Some(node_type) = queried_type.filter(|t| !t.is_empty()) {
                let ns = self.node_service()?;
                // The effective field set across the type's `extends` chain:
                // a subtype filters on the fields it inherits too. An unknown
                // type resolves to no fields and adds no key.
                if let Ok((schema_fields, _, _)) = ns.resolve_field_owners(&node_type).await {
                    let fields: Vec<Value> =
                        nodespace_core::ops::entity_types_block::build_available_properties(
                            &schema_fields,
                            &json!({}),
                        )
                        .into_iter()
                        .map(|mut f| {
                            // `set` is per-node and there is no node here.
                            if let Some(obj) = f.as_object_mut() {
                                obj.remove("set");
                            }
                            f
                        })
                        .collect();
                    if !fields.is_empty() {
                        if let Some(obj) = result.as_object_mut() {
                            obj.insert("filterable_properties".to_string(), json!(fields));
                        }
                    }
                }
                // The relationships too, the derived ones included: a name
                // that is neither a field nor a relationship matches nothing,
                // and the model reads that as "none". Naming the relationships
                // says what a filter through one is called.
                if let Ok(relationships) = query_ops::relationship_names_of(&ns, &node_type).await {
                    let relationships: Vec<Value> = relationships
                        .into_iter()
                        .map(|(name, to)| match to {
                            Some(to) => json!({ "name": name, "to": to }),
                            None => json!({ "name": name }),
                        })
                        .collect();
                    if !relationships.is_empty() {
                        result["filterable_relationships"] = json!(relationships);
                    }
                }
            }
        }

        Ok(ok_result(tool_call_id, "search_nodes", result))
    }

    /// Resolve an ambiguous natural-language request directly to the node it
    /// identifies, performing the search internally rather than handing back
    /// query fragments for the caller to route.
    ///
    /// Looks up the target type's real schema fields via `NodeService`
    /// (deterministic — not the semantically-truncated schema summary injected
    /// into the main prompt), then makes a single, narrowly-scoped inference
    /// call (no tools, temperature 0) asking the model to map the request's
    /// implicit values (amounts, relative dates, paraphrased identifiers) onto
    /// those fields. This is a genuinely separate LLM call from the main ReAct
    /// loop's turn — see `agent_loop::maybe_summarize_history` for the existing
    /// single-shot sub-call precedent this mirrors.
    ///
    /// Per ADR-064 rule 4 (tool results own facts, not plans): the decomposed
    /// `query`/`filters` never reach the model. They are consumed here, fed
    /// straight into the same search core `search_nodes` uses
    /// (`run_node_query`), and the result is discriminated down to a single
    /// resolved node — or an explicit zero/multi-match outcome — before it is
    /// returned. There is no return shape in which the model receives a plan
    /// to execute; a resolve_query result is always either a fact ("this is
    /// the node") or an explicit "resolution failed, do X" instruction.
    async fn exec_resolve_query(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: ResolveQueryParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "resolve_query".to_string(),
                reason: e.to_string(),
            })?;

        let ns = self.node_service()?;
        let engine = self.inference_engine()?;

        let schema = ns
            .get_schema_node(&params.node_type)
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("resolve_query failed: {}", e)))?;

        // Rendered with the shared descriptor rather than a local `name (type)`
        // spelling. The prompt below tells the model to map "a status word to an
        // enum/status field", which it cannot do from `status (enum)` alone — it
        // has to guess a value, and a guessed value yields a filter matching
        // nothing, which is indistinguishable from a genuinely empty result.
        // This is the same no-referent failure that made guidance instruct the
        // model to populate `properties` from field metadata the prompt never
        // carried.
        //
        // `render_shape`, not `render`: this sub-call is a lone user message
        // with no system prompt and no tools, so ", required" would arrive with
        // no definition attached. Its only definition elsewhere ("MUST be
        // included in the properties map") is a write obligation, and a model
        // applying it here would filter on a field the request never mentioned
        // — reintroducing, from the other side, the very defect this fixes.
        let field_lines: String = match &schema {
            Some(s) if !s.fields.is_empty() => s
                .fields
                .iter()
                .map(|f| {
                    render_resolve_query_field_line(
                        &nodespace_core::ops::entity_types_block::EntityFieldDescriptor::from_schema_field(f),
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => "(no typed fields on this schema — resolve to a title/content keyword only)"
                .to_string(),
        };
        let schema_label = schema
            .as_ref()
            .map(|s| s.envelope.content.clone())
            .unwrap_or_else(|| params.node_type.clone());

        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let prompt = format!(
            "You resolve an ambiguous user request into a precise structured search query. \
            Do not answer the user, do not explain — output ONLY a single JSON object.\n\n\
            Target entity type: {node_type} (\"{schema_label}\")\n\
            Fields on this type:\n{field_lines}\n\n\
            Today's date: {today}\n\n\
            User request: \"{request}\"\n\n\
            The request may describe two different things about the node: what \
            currently IDENTIFIES it (how to find it), and what it should be CHANGED TO \
            (the intended update). Only filter on the identifying part — never on the \
            target state of an update, since the node does not have that value yet and \
            filtering on it will find nothing. For example, in \"the 2400 one came back \
            — set it to returned\", \"2400\" identifies the node; \"returned\" is the \
            update to make elsewhere and must NOT be used as a filter here.\n\n\
            Resolve the identifying part of the request against the fields above:\n\
            - If a value that identifies the node maps to one of the typed fields (e.g. a \
            dollar amount to a number field, a bare number to a number field), emit a \
            filter for it: \
            {{\"type\":\"property\",\"operator\":\"equals\",\"property\":\"<field name>\",\"value\":<value>}}.\n\
            - Resolve relative dates (\"next Friday\", \"overdue\", \"recent\") that identify the \
            node to a concrete YYYY-MM-DD value and the correct comparison operator \
            (gt/lt/gte/lte/equals) against the matching date field.\n\
            - Put any remaining identifying words that should match the title/content as a short \
            \"query\" string (a few keywords, NOT the full sentence).\n\
            - If nothing identifying resolves to a typed field, leave \"filters\" empty and put your \
            best short keyword(s) in \"query\".\n\n\
            Output EXACTLY this JSON shape, nothing else:\n\
            {{\"query\": \"<keywords or empty string>\", \"filters\": [<filter objects, or empty array>]}}",
            node_type = params.node_type.as_str(),
            schema_label = schema_label,
            field_lines = field_lines,
            today = today,
            request = params.request.as_str(),
        );

        let request = InferenceRequest {
            messages: vec![ChatMessage::text(Role::User, prompt)],
            tools: None,
            temperature: Some(0.0),
            max_tokens: Some(512),
        };

        let chunks: Arc<std::sync::Mutex<Vec<StreamingChunk>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let chunks_for_cb = Arc::clone(&chunks);
        let cb: Box<dyn Fn(StreamingChunk) + Send> = Box::new(move |chunk: StreamingChunk| {
            if let Ok(mut guard) = chunks_for_cb.lock() {
                guard.push(chunk);
            }
        });

        engine.generate(request, cb).await.map_err(|e| {
            ToolError::ExecutionFailed(format!("resolve_query inference failed: {}", e))
        })?;

        let text: String = {
            let guard = chunks.lock().unwrap_or_else(|p| p.into_inner());
            guard
                .iter()
                .filter_map(|c| match c {
                    StreamingChunk::Token { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect()
        };

        // Tolerate a model that wraps the JSON in prose/markdown fences by
        // extracting the first balanced {...} object rather than requiring an
        // exact-match parse.
        let json_slice = extract_json_object(&text).unwrap_or(&text);
        // Repair bare `YYYY-MM-DD` date literals before parsing. This is the
        // only point at which that malformation is reachable — see
        // `quote_bare_date_literals`. It is a no-op (and allocation-free) for
        // output that was already well-formed, which is the common case.
        let json_slice = quote_bare_date_literals(json_slice);
        let resolved: Value = serde_json::from_str(&json_slice).unwrap_or_else(|e| {
            // Decomposition failed to produce parseable JSON — fall back to an
            // empty resolution so the search below degrades to a bare
            // type listing rather than erroring the turn.
            //
            // Logged rather than swallowed, for the same reason the per-filter
            // drop below is: this fallback discards the *entire* resolution, so
            // a request that should have matched one node comes back as
            // `multiple_matches` over every node of the type, with nothing on
            // the wire to say why. That is how the bare-date malformation went
            // unnoticed until it was measured.
            // Logs what the MODEL emitted, not the post-repair slice. When this
            // fires the repairs above did not rescue it, so the repaired text
            // is the less informative of the two — the raw emission is what
            // names the shape a future repair would have to cover.
            tracing::warn!(
                error = %e,
                raw = %truncate(&text, 512),
                "resolve_query: decomposition output did not parse as JSON — \
                 falling back to an empty resolution"
            );
            json!({ "query": "", "filters": [] })
        });

        let query = resolved
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        // The filters came from our own prompt-constrained decomposition call
        // above, not from the model's tool-call arguments — but they are still
        // untrusted JSON (the decomposition model can emit a malformed shape).
        // Deserialize defensively and skip anything that doesn't parse rather
        // than failing the whole resolution, but — matching the
        // deny_unknown_fields rigor `AgentFilterItem` carries everywhere else
        // — log each drop rather than swallowing it outright. A silently
        // dropped filter can turn a would-be unique match into a false
        // multiple_matches (or a different unique match), with no signal that
        // anything went wrong.
        //
        // COVERAGE BOUNDARY: the four tool-argument repairs in `agent_loop`
        // (`repair_over_quoted_keys`, `repair_leaked_special_token_keys`,
        // `repair_spliced_object_values`, `repair_scalar_in_operator_values`)
        // do NOT run on these filters. They are applied at the agent loop's
        // tool-call parse boundary; this is a nested sub-call parsed locally.
        //
        // That gap was measured rather than assumed — 33 decompositions across
        // the corpus in `tests/it/live_resolve_query_decomposition_shapes.rs` — and
        // every one of the four came back inert here: across the 21 filters
        // that were classifiable, zero over-quoted keys, zero leaked
        // special-token keys, zero `deny_unknown_fields` drops, and zero
        // scalar-valued `in` filters. "Classifiable" is the honest denominator
        // and is narrower than 33: a decomposition that does not parse yields no
        // filters to inspect, so the bare-date cases below contributed none.
        // Notably the model DOES emit `in` (6 of those 21 filters, on
        // multi-value enum phrasings) even though this prompt never instructs
        // it — but always with a proper JSON array. So
        // do not port those repairs here on the theory that the shapes might
        // appear; nothing on this path was observed to produce them, and a
        // repair for a shape nothing emits is a liability, not a safeguard.
        //
        // What this path DOES produce is a bare unquoted `YYYY-MM-DD` value,
        // which fails *before* any of the above could apply — see
        // `quote_bare_date_literals`, applied to the raw text above. Re-measure
        // with that harness before concluding the shape mix has changed.
        let filters: Vec<query_ops::AgentFilterItem> = resolved
            .get("filters")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|f| match serde_json::from_value(f.clone()) {
                        Ok(item) => Some(item),
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                filter = %f,
                                "resolve_query: dropping unparseable filter from decomposition output"
                            );
                            None
                        }
                    })
                    .map(|item| coerce_filter_value_to_field_type(item, schema.as_ref()))
                    .collect()
            })
            .unwrap_or_default();

        let matches = self
            .run_node_query(
                Some(params.node_type.clone()),
                query,
                filters,
                None,
                RESOLVE_QUERY_MATCH_LIMIT,
                "resolve_query",
            )
            .await?;

        let payload = match matches.len() {
            0 => json!({
                "resolved": false,
                "reason": "no_match",
                "node_type": params.node_type,
            }),
            1 => resolved_payload(&matches[0]),
            _ => json!({
                "resolved": false,
                "reason": "multiple_matches",
                "node_type": params.node_type,
                "candidates": matches,
            }),
        };

        Ok(ok_result(tool_call_id, "resolve_query", payload))
    }

    async fn exec_search_semantic(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: SearchSemanticParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "search_semantic".to_string(),
                reason: e.to_string(),
            })?;
        let query = params.query.clone();
        let limit = params.limit.unwrap_or(DEFAULT_SEMANTIC_LIMIT);

        // Use caller-supplied threshold when provided; fall back to the local
        // agent default (SEMANTIC_THRESHOLD = 0.3). This preserves the existing
        // default behaviour while allowing the LLM to tune recall.
        let threshold = params.threshold.unwrap_or(SEMANTIC_THRESHOLD);

        let ns = self.node_service()?;
        let emb = self.embedding_service().await?;

        let input = search_ops::SearchSemanticInput {
            query: query.clone(),
            threshold: Some(threshold),
            limit: Some(limit),
            collection_id: params.collection_id,
            collection: params.collection,
            exclude_collections: params.exclude_collections,
            include_markdown: params.include_markdown,
            include_archived: params.include_archived,
            scope: params.scope,
            node_types: params.node_types,
            // property_filters is exposed in the tool schema as a simple object.
            // The 8B model may struggle with complex filter structures, but simple
            // key-value pairs (e.g. {"status": "done"}) work well enough.
            property_filters: params.property_filters,
            include_edges: params.include_edges,
            graph_boost: params.graph_boost,
            // Meaning-based retrieval: the agent reaches title/keyword matching
            // through its own `search_nodes` tool instead.
            include_title_matches: None,
        };

        let output = search_ops::search_semantic(&ns, &emb, input)
            .await
            .map_err(|e| ops_error_to_tool(e, "search_semantic"))?;

        let items = semantic_result_rows(&ns, &output)
            .await
            .map_err(|e| ops_error_to_tool(e, "search_semantic"))?;

        Ok(ok_result(
            tool_call_id,
            "search_semantic",
            json!({ "count": items.len(), "results": items }),
        ))
    }

    async fn exec_get_node(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: AgentGetNodeParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "get_node".to_string(),
                reason: e.to_string(),
            })?;
        let id = node_id_arg(&params.id);
        let format = params.format.unwrap_or_else(|| "json".to_string());

        let ns = self.node_service()?;

        let input = node_ops::GetNodeInput {
            node_id: id.clone(),
        };
        let mut node_data = match node_ops::get_node(&ns, input).await {
            Ok(node_data) => node_data,
            Err(OpsError::NotFound { .. }) => {
                return Ok(error_result(
                    tool_call_id,
                    "get_node",
                    &format!("Node '{}' not found", id),
                ))
            }
            Err(e) => return Err(ops_error_to_tool(e, "get_node")),
        };

        // Every read says how many comments are on the node; their text
        // comes only when asked for, as `nodespace node get` and
        // `node get --comments` do. The comments read are those on the node
        // and on every node under it, because the evidence for an acceptance
        // item is a comment on its checkbox, two levels under an issue.
        let comment_count = ns
            .count_comments(&id)
            .await
            .map_err(|e| ops_error_to_tool(OpsError::from(e), "get_node"))?;
        let comments = if params.comments {
            let threads = ns
                .get_root_comments(&id)
                .await
                .map_err(|e| ops_error_to_tool(OpsError::from(e), "get_node"))?;
            Some(comment_threads_json(&threads))
        } else {
            None
        };
        let put_comments = |payload: &mut Value| {
            payload["comment_count"] = comment_count_json(&comment_count);
            if let Some(comments) = &comments {
                payload["comments"] = comments.clone();
            }
        };

        if format == "markdown" {
            // Reuse the MCP handler's markdown export (single source of truth)
            use nodespace_core::markdown::handle_get_markdown_from_node_id;

            let params = json!({
                "node_id": id,
                "include_children": true,
                "include_node_ids": false,
            });
            return match handle_get_markdown_from_node_id(&ns, params).await {
                Ok(result) => {
                    let md = result
                        .get("markdown")
                        .and_then(|t| t.as_str())
                        .unwrap_or("");
                    let mut payload = json!({ "markdown": truncate(md, NODE_MARKDOWN_TRUNCATE) });
                    attach_set_fields(&mut payload, &node_data);
                    put_comments(&mut payload);
                    Ok(ok_result(tool_call_id, "get_node", payload))
                }
                Err(e) => Ok(error_result(
                    tool_call_id,
                    "get_node",
                    // Display, not Debug — this text reaches the model verbatim.
                    &format!("Failed to render markdown: {e}"),
                )),
            };
        }

        // The model reads and writes properties by their bare
        // storage keys (`update_node` field_values), so its view
        // of `properties` is the flat, storage-keyed map — a core
        // type's fields folded back in from the typed top level.
        let flat = nodespace_core::models::flat_properties_view(&node_data);
        if let Some(obj) = node_data.as_object_mut() {
            obj.insert("properties".to_string(), flat);
        }

        // Attach the type's full schema field list. `node_data`
        // carries only *populated* properties, so without this a
        // defined-but-unset field (`due_date` on a fresh task) is
        // indistinguishable from one that does not exist, and the
        // model cannot name it to write it. See
        // `build_available_properties` for why this rides on the
        // tool result rather than the routing prompt block.
        //
        // Best-effort: a node whose type has no stored schema is
        // ordinary (plain `text` nodes, ad-hoc types), so a missing
        // schema omits the key rather than failing the lookup the
        // model actually asked for.
        // `nodeType` is the serialized spelling on every path that
        // carries one: the generic `Node` camelCases it, and
        // the typed node structs flatten the same envelope.
        //
        // A schema read carries `nodeType: "schema"`, so it enters
        // this block with the `schema` type's own fields, not the
        // described type's: the `task` SCHEMA node is not described
        // using `task`'s instance fields. What a schema read adds
        // is `field_references`, below.
        if let Some(node_type) = node_data.get("nodeType").and_then(|v| v.as_str()) {
            let node_type = node_type.to_string();
            // Effective fields across the `extends` chain, so a
            // subtype lists what it inherits; `node_ops` has
            // already folded the inherited values in, so `set`
            // reads them too.
            if let Ok((schema_fields, _, _)) = ns.resolve_field_owners(&node_type).await {
                // Flat, storage-keyed view: a core type's
                // fields are top-level on the typed node, but the
                // schema names them by storage key (`due_date`).
                let properties = nodespace_core::models::flat_properties_view(&node_data);
                let available = nodespace_core::ops::entity_types_block::build_available_properties(
                    &schema_fields,
                    &properties,
                );
                if !available.is_empty() {
                    if let Some(obj) = node_data.as_object_mut() {
                        obj.insert("available_properties".to_string(), json!(available));
                    }
                }
            }
        }
        // A schema read says what names its fields: the saved
        // queries, plays and title templates a rename or a removal
        // would leave pointing at nothing (ADR-100 §5). It rides on
        // the read so the model finds it where it reads the type,
        // with what was searched beside it.
        if is_schema_read(&node_data) {
            match nodespace_core::schema::field_references::find_field_references(&ns, &id).await {
                Ok(found) => {
                    let total = found.references.len();
                    let shown: Vec<_> = found
                        .references
                        .into_iter()
                        .take(FIELD_REFERENCES_SHOWN)
                        .collect();
                    if let Some(obj) = node_data.as_object_mut() {
                        obj.insert(
                            "field_references".to_string(),
                            json!({
                                "searched": found.searched,
                                "references": shown,
                                "not_shown": total.saturating_sub(FIELD_REFERENCES_SHOWN),
                            }),
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(schema_id = %id, error = %e, "could not look up what names a schema's fields");
                }
            }
        }
        // Normalise `id` to the `nodespace://` URI form every
        // other entity-resolving tool's result already uses
        // (`search_nodes`/`search_semantic`/`get_related_nodes`/
        // `resolve_query`, all built on `node_uri(...)`).
        // `node_to_typed_value` sets this to the bare UUID and
        // carries the URI separately under `"uri"` — without this,
        // `resolved_entities_from`'s dedup-by-`node_id` would treat
        // the same node as two different entities depending on
        // which tool last reported it, and the model could echo
        // the bare-UUID form back into a later tool call that
        // expects the URI form.
        if let Some(id) = node_data.get("id").and_then(|v| v.as_str()) {
            let uri = node_uri(id);
            if let Some(obj) = node_data.as_object_mut() {
                obj.insert("id".to_string(), json!(uri));
            }
        }
        put_comments(&mut node_data);
        Ok(ok_result(tool_call_id, "get_node", node_data))
    }

    async fn exec_create_node(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        // Collect any flat (unknown) keys and promote them into field_values.
        let flat_extras = unknown_top_level_keys(
            &args,
            &[
                "content",
                "node_type",
                "field_values",
                "parent_id",
                "collection",
            ],
        );

        // The model's usual slip is to send `content` and leave out the type, then
        // to correct it by sending the type and dropping the content, so each
        // refusal says what to keep as well as what to add. serde's own "missing
        // field" names the gap and leaves the retry to chance (the routing eval's
        // `direct-node-create` spent its iterations alternating the two).
        if args.get("node_type").is_none_or(Value::is_null) {
            return Err(ToolError::InvalidArguments {
                tool: "create_node".to_string(),
                reason: "missing field `node_type`: name the type of record to create. \
                         Re-send the same call with 'node_type' added, keeping 'content' \
                         and every other argument exactly as it was."
                    .to_string(),
            });
        }

        let mut params: AgentCreateNodeParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "create_node".to_string(),
                reason: e.to_string(),
            })?;

        // Merge explicit field_values with flat extras
        let mut props = params
            .field_values
            .take()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        props.extend(flat_extras);
        // `parent_id` is a parameter of this call, so a `parent_id` inside
        // `field_values` is that parameter in the wrong place. Stored as given
        // it became a `parent_id` property on an unparented record, and
        // the call still reported success: a brief or checklist item written
        // that way was never under its task. It is used as the parent, as the
        // model meant it, and never stored as a property.
        if let Some(nested) = props.remove("parent_id") {
            let Value::String(nested) = nested else {
                return Err(ToolError::InvalidArguments {
                    tool: "create_node".to_string(),
                    reason: "'parent_id' inside field_values must be a node id string, and it is \
                             a parameter of create_node: pass it as parent_id."
                        .to_string(),
                });
            };
            match &params.parent_id {
                None => params.parent_id = Some(nested),
                Some(top) if *top != nested => {
                    return Err(ToolError::InvalidArguments {
                        tool: "create_node".to_string(),
                        reason: "parent_id was given twice with different values, as the \
                                 parameter and inside field_values. Give it once, as the \
                                 parent_id parameter."
                            .to_string(),
                    });
                }
                Some(_) => {}
            }
        }
        // Captured before `props` is moved into the input below. See the
        // `content_only` flag on the result for why this is needed.
        let requested_any_properties = !props.is_empty();

        let ns = self.node_service()?;
        refuse_conversation_record(&ns, &params.node_type, "create_node").await?;
        refuse_relationship_keys(&ns, "create_node", &params.node_type, &props).await?;
        let stored_as = read_typed_keys(&ns, "create_node", &params.node_type, &mut props).await?;
        let node_type = params.node_type.clone();
        let properties = Value::Object(props);

        // node_service.compute_title() handles all title derivation:
        // - title_template + properties for schema types that define one
        // - strip_markdown(content) for root nodes (all custom schema instances)
        let content = params.content.unwrap_or_default();
        // Content on one line cannot be split into a body, so only content with
        // a line break can have children to report.
        let may_have_body = content.contains('\n');

        // `content` is optional only because a templated type rejects it. For
        // every other type it is the record's title, and omitting it would
        // create an untitled record that still reports as saved.
        if content.trim().is_empty() {
            let templated = ns
                .get_schema_node(&params.node_type)
                .await
                .ok()
                .flatten()
                .is_some_and(|s| s.title_template.is_some());
            if !templated {
                return Err(ToolError::InvalidArguments {
                    tool: "create_node".to_string(),
                    reason: format!(
                        "'content' is required for {} record: pass its title. Only a type \
                         with a title_template omits it. Re-send the same call with \
                         'content' added, keeping 'node_type' and every other argument \
                         exactly as it was.",
                        nodespace_core::utils::with_indefinite_article(&params.node_type)
                    ),
                });
            }
        }

        let input = node_ops::CreateNodeInput {
            id: None,
            node_type: params.node_type,
            content,
            // A parent copied from a tool result carries the `nodespace://`
            // prefix every id is shown with.
            parent_id: params
                .parent_id
                .map(|parent| strip_node_uri(&parent).to_string()),
            position: nodespace_core::services::InsertPositionOwned::End,
            properties,
            collections: params
                .collection
                .map(StringOrList::into_vec)
                .unwrap_or_default(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            relationships: Vec::new(),
        };

        // The same entry point as the CLI's `node create`: for a document type
        // (text, task, project, spec, plan, decision and what extends them) a
        // content of more than one block, or with front matter, is a markdown
        // document (first line the title, the rest its children). A single
        // block is one node: `text` takes the type an import gives it, and
        // another document type keeps its type with the line as its title (a
        // line that cannot be a title is refused). Any other type is stored
        // as given.
        let output = node_ops::create_document_node(&ns, input)
            .await
            .map_err(|e| ops_error_to_tool(e, "create_node"))?;

        // Number of schema field values that actually PERSISTED, read back off
        // the created node rather than counted from the arguments above.
        // Creation is not pass-through — schema defaults are applied, keys are
        // normalized into the type's namespace — so the request map answers
        // "what did the model ask for", which is a different question and can
        // disagree in both directions. `node_data` is `create_node`'s re-fetch
        // of the stored node, already flattened out of the namespace with
        // underscore-prefixed internals (`_schema_version`) filtered, so this
        // counts exactly the user-meaningful values a later turn could resolve
        // against.
        //
        // Reported on the result so an eval can tell a create_node that
        // recorded the user's particulars apart from one that persisted a bare
        // shell — indistinguishable by tool name alone, which is the hole
        // `fields` already closes for create_schema.
        let property_count = nodespace_core::models::flat_properties_view(&output.node_data)
            .as_object()
            .map(|o| o.len())
            .unwrap_or(0);

        // Whether the CALL asked for any properties at all. A `property_count`
        // of 0 means two very different things depending on this: the model
        // supplied particulars that failed to persist (data loss), or the node
        // legitimately has no properties — a plain `text` note has no schema
        // fields, so zero-of-zero is a complete success. Flagged so the
        // agent-loop's no-op guard can suppress a false confirmation without
        // also suppressing a truthful one.
        let content_only = !requested_any_properties;

        let mut result = json!({
            "id": node_uri(&output.node_id),
            "property_count": property_count,
        });
        if content_only {
            result
                .as_object_mut()
                .expect("literal is an object")
                .insert("content_only".into(), json!(true));
        }
        // A document's body was written as children of the record; say so, so
        // the model does not write them again.
        if may_have_body {
            let child_count = ns
                .get_descendants(&output.node_id)
                .await
                .map_err(|e| {
                    ToolError::ExecutionFailed(format!(
                        "create_node created {} but could not count its child nodes: {e}. Read \
                         it with get_node before writing anything under it.",
                        node_uri(&output.node_id)
                    ))
                })?
                .iter()
                .filter(|n| n.id != output.node_id)
                .count();
            if child_count > 0 {
                result
                    .as_object_mut()
                    .expect("literal is an object")
                    .insert("child_count".into(), json!(child_count));
            }
        }

        if let Some(comparison) = self.skill_comparison_json(&ns, None, &output.node_id).await {
            result
                .as_object_mut()
                .expect("literal is an object")
                .insert(SKILL_COMPARISON_KEY.into(), comparison);
        }

        let result = with_stored_as_note(result, &node_type, &stored_as, false);
        Ok(ok_result(tool_call_id, "create_node", result))
    }

    async fn exec_update_node(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        // Collect any flat (unknown) keys and promote them into field_values.
        let flat_extras = unknown_top_level_keys(
            &args,
            &[
                "id",
                "node_id",
                "content",
                "field_values",
                "version",
                "dry_run",
            ],
        );

        let params: AgentUpdateNodeParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "update_node".to_string(),
                reason: e.to_string(),
            })?;

        // Merge explicit field_values with flat extras
        let mut props = params
            .field_values
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        props.extend(flat_extras);

        if params.content.is_none() && props.is_empty() {
            return Err(ToolError::InvalidArguments {
                tool: "update_node".into(),
                reason: "At least one of 'content' or 'field_values' must be provided".into(),
            });
        }

        let ns = self.node_service()?;
        let node_id = node_id_arg(&params.id);
        if let Ok(Some(existing)) = ns.get_node(&node_id).await {
            refuse_conversation_record(&ns, &existing.node_type, "update_node").await?;
        }

        // A play's content is its description, and its rules and switch are
        // changed through `update_play`. Replacing the text here would leave a
        // seeded play describing something it does not do, which is what
        // happened when a create request's title was written onto one.
        if params.content.is_some() {
            if let Ok(Some(node)) = ns.get_node(&node_id).await {
                if CoreNodeType::Play.is_exactly(&node.node_type) {
                    return Err(ToolError::InvalidArguments {
                        tool: "update_node".into(),
                        reason: format!(
                            "{node_id} is a play; its content is not changed with update_node. \
                             Use update_play to change its rules or switch it on or off."
                        ),
                    });
                }
            }
        }

        // The node's type decides which keys its bucket takes. A node that
        // cannot be read is the update's own error to report.
        let node_type = if props.is_empty() {
            None
        } else {
            ns.get_node(&node_id)
                .await
                .ok()
                .flatten()
                .map(|node| node.node_type)
        };
        if let Some(node_type) = &node_type {
            refuse_relationship_keys(&ns, "update_node", node_type, &props).await?;
        }
        let stored_as = match &node_type {
            Some(node_type) => read_typed_keys(&ns, "update_node", node_type, &mut props).await?,
            None => Vec::new(),
        };
        let new_properties = if props.is_empty() {
            None
        } else {
            Some(Value::Object(props))
        };

        // Counted from what the CALL supplied, not from the merged result: the
        // result carries every property the node has, so a call that changed
        // nothing would report the node's full property count and be
        // indistinguishable from one that persisted the requested change.
        // Same question `property_count` answers for create_node.
        let property_count = new_properties
            .as_ref()
            .and_then(|p| p.as_object())
            .map(|o| o.len())
            .unwrap_or(0);

        // No-op gate. The guard above only fires when BOTH fields are absent, so
        // a call carrying `content` alone satisfies it — including when that
        // content is the node's existing title echoed back verbatim, which is
        // exactly the shape a state-change request degrades into when the model
        // omits `field_values`. Such a call provably cannot change anything, yet
        // the ops layer accepts it, bumps `modifiedAt`, and returns success; the
        // model then reads that success as confirmation and reports a write that
        // never happened.
        //
        // Checked at the tool boundary rather than in the tool description
        // because the description already states this requirement plainly and
        // the model still sent content-only — prose does not repair argument
        // shape (ADR-064). The comparison is against the node's stored content,
        // so it rejects only calls that are demonstrably inert, never a genuine
        // content edit.
        //
        // This check is ADVISORY and deliberately not serialized against the
        // write: another writer could change the content between this read and
        // the update below, so a call this passes could turn out inert (or the
        // reverse). The consequence is only a missed or spurious diagnostic —
        // never data corruption, since the ops layer's version check still
        // guards the write itself. Do not read this as an atomicity guarantee.
        if new_properties.is_none() {
            if let Some(ref content) = params.content {
                let current = node_ops::get_node(
                    &ns,
                    node_ops::GetNodeInput {
                        node_id: node_id.clone(),
                    },
                )
                .await
                .map_err(|e| ops_error_to_tool(e, "update_node"))?;

                let unchanged = current
                    .get("content")
                    .and_then(|c| c.as_str())
                    .is_some_and(|existing| existing == content);

                if unchanged {
                    return Err(ToolError::InvalidArguments {
                        tool: "update_node".into(),
                        reason: "This call would change nothing: 'content' is identical to the \
                                 node's current content and no 'field_values' were supplied. If the \
                                 request was to change the node's state, re-send it with the \
                                 changed value in 'field_values', using a property key this node's \
                                 type defines. If you do not know which key that is, call get_node \
                                 on this id and read 'available_properties' — it lists every field \
                                 the type defines, including ones not yet set on this node, which \
                                 are still valid to write. Do not ask the user to name the field."
                            .into(),
                    });
                }
            }
        }

        let input = node_ops::UpdateNodeInput {
            node_id,
            version: params.version, // absent: the ops layer reads the current one
            node_type: None,
            content: params.content,
            properties: new_properties,
            add_to_collections: Vec::new(),
            add_to_collection_ids: Vec::new(),
            remove_from_collection_ids: Vec::new(),
            lifecycle_status: None,
            ..Default::default()
        };

        if params.dry_run {
            let output = node_ops::dry_run_update_node(&ns, input)
                .await
                .map_err(|e| ops_error_to_tool(e, "update_node"))?;
            // Worded so the result cannot be echoed as a confirmation: it
            // names no update, and says outright that the node is unchanged.
            let mut result = output.to_json();
            let obj = result.as_object_mut().expect("to_json returns an object");
            obj.insert("id".into(), json!(node_uri(&output.node_id)));
            obj.remove("node_id");
            obj.insert(
                "note".into(),
                json!(
                    "This was a dry run. Nothing was written and the node is exactly as it \
                     was. It predicts rule rejections only; the real write can still be refused."
                ),
            );
            // The rules were asked about the keys as they would be stored.
            let result = match &node_type {
                Some(node_type) => with_stored_as_note(result, node_type, &stored_as, true),
                None => result,
            };
            return Ok(ok_result(tool_call_id, "update_node", result));
        }

        // What a skill was found by before this write, to tell whether the
        // write changed it.
        let skill_before = match ns.get_node(&input.node_id).await {
            Ok(Some(node)) if CoreNodeType::Skill.is_exactly(&node.node_type) => Some(node),
            _ => None,
        };

        let output = node_ops::update_node(&ns, input)
            .await
            .map_err(|e| ops_error_to_tool(e, "update_node"))?;

        // `updated: true` is never returned next to `property_count: 0`. The two
        // together read as "the update succeeded" and "nothing was written",
        // and the model resolves that contradiction in favour of success — the
        // false confirmation this tool's no-op gate above exists to prevent.
        // Instead the result names what actually landed, so a content-only edit
        // cannot be read as a persisted state change.
        let mut result = json!({
            "id": node_uri(&output.node_id),
            "property_count": property_count,
        });
        let obj = result.as_object_mut().expect("literal is an object");
        if property_count > 0 {
            obj.insert("updated".into(), json!(true));
        } else {
            obj.insert("updated_content_only".into(), json!(true));
            // Phrased to avoid the bare passive forms `contains_action_claim`
            // keys on ("was updated", "was set to", ...). Models frequently
            // echo a tool result's wording back in their final text, and this
            // note is returned on a turn whose write persisted no properties —
            // precisely the turn the no-op guard is watching. Wording it as an
            // active statement of scope keeps the tool from feeding the model a
            // phrase the guard would then convert to a confirmation request.
            obj.insert(
                "note".into(),
                json!(
                    "This call changed only the node's text. It did not change any property \
                     value, so the node's state (status, dates, and other properties) remains \
                     exactly as it was."
                ),
            );
        }

        if let Some(before) = &skill_before {
            if let Some(comparison) = self
                .skill_comparison_json(&ns, Some(before), &output.node_id)
                .await
            {
                result
                    .as_object_mut()
                    .expect("literal is an object")
                    .insert(SKILL_COMPARISON_KEY.into(), comparison);
            }
        }

        let result = match &node_type {
            Some(node_type) => with_stored_as_note(result, node_type, &stored_as, false),
            None => result,
        };
        Ok(ok_result(tool_call_id, "update_node", result))
    }

    async fn exec_create_relationship(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: CreateRelationshipParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "create_relationship".to_string(),
                reason: e.to_string(),
            })?;

        let ns = self.node_service()?;

        let input = rel_ops::CreateRelInput {
            source_id: node_id_arg(&params.from_id),
            relationship_name: params.relationship_type.clone(),
            target_id: node_id_arg(&params.to_id),
            edge_data: params.edge_data.clone().map(Value::Object),
        };

        let output = match rel_ops::create_relationship(&ns, input).await {
            Ok(output) => output,
            Err(e) => {
                let hint = reverse_name_hint(
                    &ns,
                    &node_id_arg(&params.from_id),
                    &node_id_arg(&params.to_id),
                    &params.relationship_type,
                )
                .await;
                return Err(match hint {
                    // The store's reason stays beside the hint: the hint is
                    // about the name, and the write may have failed for another
                    // reason too.
                    Some(hint) => ToolError::InvalidArguments {
                        tool: "create_relationship".to_string(),
                        reason: format!("{hint} The store's answer was: {e}"),
                    },
                    None => ops_error_to_tool(e, "create_relationship"),
                });
            }
        };

        // The edge as stored, in the same form as its `replaced` entries: a
        // write through an `in` declaration's name comes back on the forward
        // name with its endpoints swapped. Echoing the arguments instead would
        // spell one edge two ways, and a later eviction of it would not match.
        let mut result = json!({
            "from_id": node_uri(&output.source_id),
            "to_id": node_uri(&output.target_id),
            "type": output.relationship_name,
            "created": true,
        });
        // A cardinality-one end replaces rather than rejects: "assign this task
        // to Bob" unassigns Alice as a side effect. Name the evicted edges so
        // the model can tell the user instead of reporting a plain create.
        if !output.replaced.is_empty() {
            let obj = result.as_object_mut().expect("literal is an object");
            obj.insert(
                "replaced".into(),
                json!(output
                    .replaced
                    .iter()
                    .map(|edge| json!({
                        "from_id": node_uri(&edge.source_id),
                        "to_id": node_uri(&edge.target_id),
                        "type": edge.relationship_name,
                    }))
                    .collect::<Vec<_>>()),
            );
            obj.insert(
                "note".into(),
                json!(
                    "This relationship allows only one link, so creating it removed the \
                     relationship(s) listed in `replaced`. Tell the user which link was removed."
                ),
            );
        }

        Ok(ok_result(tool_call_id, "create_relationship", result))
    }

    async fn exec_get_related_nodes(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: GetRelatedNodesParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "get_related_nodes".to_string(),
                reason: e.to_string(),
            })?;
        let rel_type = params
            .relationship_type
            .unwrap_or_else(|| "mentions".to_string());
        let direction = params.direction.unwrap_or_else(|| "both".to_string());

        // Validate direction before acquiring the service
        let directions: Vec<&str> = match direction.as_str() {
            "out" => vec!["out"],
            "in" => vec!["in"],
            "both" => vec!["out", "in"],
            _ => {
                return Err(ToolError::InvalidArguments {
                    tool: "get_related_nodes".into(),
                    reason: "direction must be 'in', 'out', or 'both'".into(),
                });
            }
        };

        let ns = self.node_service()?;

        let mut all_nodes: Vec<Value> = Vec::new();
        for dir in &directions {
            let input = rel_ops::GetRelatedInput {
                node_id: node_id_arg(&params.id),
                relationship_name: rel_type.clone(),
                direction: dir.to_string(),
            };

            let output = rel_ops::get_related_nodes(&ns, input)
                .await
                .map_err(|e| ops_error_to_tool(e, "get_related_nodes"))?;

            for node_val in &output.related_nodes {
                let mut summary = json!({
                    "id": node_uri(node_val.get("id").and_then(|v| v.as_str()).unwrap_or("")),
                    "title": truncate(
                        node_val.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                        100
                    ),
                    // `nodeType` is the wire spelling: these nodes come from
                    // `nodes_to_typed_values`, and `Node` is camelCase-serialized,
                    // so a `node_type` lookup here never matched and reported
                    // every node's type as empty.
                    "type": node_val.get("nodeType").or(node_val.get("type")).and_then(|v| v.as_str()).unwrap_or(""),
                });
                // Label each hit with the traversal that actually ran, not the
                // one requested: a declared `reverseName` resolves to the
                // forward name read the other way, and reporting the requested
                // spelling back would tell the model an edge points the
                // opposite way from how it is stored.
                summary["direction"] = json!(&output.direction);
                summary["relationship_type"] = json!(&output.relationship_name);
                all_nodes.push(summary);
            }

            // A reverse name (a declared `reverseName`, or a built-in inverse
            // like `child_of`) names exactly one traversal: `rel_ops` ignores
            // the requested direction and always reads it inbound. Fanning out
            // to the other direction would run the identical query again and
            // report every hit twice. Detected by the direction that ran
            // differing from the one requested — not by the name being
            // rewritten, since a `reverseName` may equal its forward name.
            // This relies on `"out"` being queried first.
            if output.direction != *dir {
                break;
            }
        }

        Ok(ok_result(
            tool_call_id,
            "get_related_nodes",
            json!({ "count": all_nodes.len(), "nodes": all_nodes }),
        ))
    }

    async fn exec_search_skills(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: SearchSkillsParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "search_skills".to_string(),
                reason: e.to_string(),
            })?;
        let limit = params.limit.unwrap_or(3);

        let emb = match self.embedding_service.read().await.clone() {
            Some(svc) => svc,
            None => {
                return Ok(error_result(
                    tool_call_id,
                    "search_skills",
                    "Skill search unavailable: embedding service not loaded",
                ))
            }
        };

        let ns = self.node_service()?;

        use nodespace_core::ops::skill_ops;
        let output = skill_ops::find_skills(
            &emb,
            &ns,
            skill_ops::FindSkillsInput {
                query: params.query.clone(),
                limit: Some(limit),
            },
        )
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("search_skills failed: {}", e)))?;

        // Always return `matches` (possibly empty). An empty array is a real
        // signal — let the model decide what to do, rather than hardcoding a
        // "Proceed with general capabilities" string.
        Ok(ok_result(
            tool_call_id,
            "search_skills",
            json!({
                "query": output.query,
                "matches": output.skills,
            }),
        ))
    }

    async fn exec_create_schema(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let ns = self.node_service()?;

        let mut args = args;
        let as_text = enum_fields_without_values_as_text(&mut args, "fields");
        let renamed = field_names_as_snake_case(&mut args, "fields");

        // Delegate to the MCP schema handler which handles ID normalization
        // (e.g., "Project" → "project"), field namespacing, and validation.
        let result = handle_create_schema(&ns, args).await;

        match result {
            Ok(value) => Ok(ok_result(
                tool_call_id,
                "create_schema",
                with_extra_notes(with_created_as_text_note(value, &as_text), renamed),
            )),
            Err(e) => {
                // Return validation errors as tool errors (not ToolError::ExecutionFailed)
                // so the model sees the message and can self-correct. Formatted with
                // Display, not Debug: `{:?}` wraps the guidance in the Rust variant name
                // (`InvalidParams("...")`), which is noise to the model and obscures the
                // repair instruction the message carries.
                Ok(error_result(tool_call_id, "create_schema", &e.to_string()))
            }
        }
    }

    async fn exec_update_schema(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        use nodespace_core::schema::handle_update_schema;
        let ns = self.node_service()?;

        let mut args = args;
        let as_text = enum_fields_without_values_as_text(&mut args, "add_fields");
        let renamed = field_names_as_snake_case(&mut args, "add_fields");

        let result = handle_update_schema(&ns, args).await;

        match result {
            Ok(value) => Ok(ok_result(
                tool_call_id,
                "update_schema",
                with_extra_notes(with_created_as_text_note(value, &as_text), renamed),
            )),
            Err(e) => {
                // Display rather than Debug — see exec_create_schema.
                let mut result = error_result(tool_call_id, "update_schema", &e.to_string());
                // The code is how a later turn finds this refusal to agree to.
                if matches!(
                    e,
                    nodespace_core::markdown::MarkdownError::NeedsAgreement(_)
                ) {
                    result.result["code"] = json!(super::agent_loop::SCHEMA_AGREEMENT_CODE);
                }
                Ok(result)
            }
        }
    }

    async fn exec_update_task_status(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: UpdateTaskStatusParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "update_task_status".to_string(),
                reason: e.to_string(),
            })?;

        let ns = self.node_service()?;

        // Validate `status` against the schema's LIVE vocabulary
        // (`core_values` + `user_values`) rather than a hardcoded list of the
        // core values. `task.status` is declared `extensible: Some(true)`
        // (`core_schemas.rs`), and ADR-076's `add_field_values` lets a user
        // append their own values to it at any time (`backlog`, ...). A
        // literal match here would reject
        // exactly those values while the service layer (the update
        // pipeline's enum check) accepts them —
        // leaving the agent unable to write a status the schema declares
        // valid.
        //
        // The service layer validates again on the write itself; this check
        // exists to fail with an actionable message naming the legal values
        // instead of surfacing a generic update error, and to reject before
        // the node fetch below.
        let mut valid_statuses = self.valid_task_statuses(&ns).await?;
        if !valid_statuses.iter().any(|v| v == &params.status) {
            // A type that extends `task` can declare more statuses than a
            // task has (an issue's `changes_requested`), so a value a task
            // does not have is held to the node's own type before it is
            // refused.
            if let Some(own) = self.subtype_statuses(&ns, &node_id_arg(&params.id)).await? {
                valid_statuses = own;
            }
        }
        if !valid_statuses.iter().any(|v| v == &params.status) {
            return Err(ToolError::InvalidArguments {
                tool: "update_task_status".into(),
                reason: format!(
                    "Invalid status '{}'. Must be one of: {}",
                    params.status,
                    valid_statuses.join(", ")
                ),
            });
        }

        let input = node_ops::UpdateNodeInput {
            node_id: node_id_arg(&params.id),
            version: params.version,
            node_type: None,
            content: None,
            properties: Some(json!({ "status": params.status })),
            add_to_collections: Vec::new(),
            add_to_collection_ids: Vec::new(),
            remove_from_collection_ids: Vec::new(),
            lifecycle_status: None,
            ..Default::default()
        };

        let output = node_ops::update_node(&ns, input)
            .await
            .map_err(|e| ops_error_to_tool(e, "update_task_status"))?;

        Ok(ok_result(
            tool_call_id,
            "update_task_status",
            json!({ "id": node_uri(&output.node_id), "status": params.status, "updated": true }),
        ))
    }

    /// Mark a stalled task or issue as `needs_input` waiting on a person:
    /// posts the question as a comment on the task, links `waiting_on` to the
    /// person (replacing any previous one and keeping `assignee` unchanged),
    /// and sets the task's status to `needs_input`.
    ///
    /// Both ends are read and checked before anything is written, so a bad or
    /// ambiguous id or title leaves the graph untouched.
    async fn exec_request_input(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        use nodespace_core::models::{CoreNodeType, TaskStatus, TASK_WAITING_ON};

        const TOOL: &str = "request_input";
        let params: RequestInputParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: TOOL.to_string(),
                reason: e.to_string(),
            })?;

        let question = params.question.trim().to_string();
        if question.is_empty() {
            return Err(ToolError::InvalidArguments {
                tool: TOOL.to_string(),
                reason: "'question' is required: pass the question the person must answer."
                    .to_string(),
            });
        }

        let ns = self.node_service()?;
        // Each end must exist and be the kind of node its argument names,
        // checked before anything is written.
        let person_id = resolve_node_reference(
            &ns,
            TOOL,
            &params.waiting_on,
            "waiting_on",
            CoreNodeType::Person,
            "person",
        )
        .await?;
        let task_id =
            resolve_node_reference(&ns, TOOL, &params.task, "task", CoreNodeType::Task, "task")
                .await?;

        // Snapshot any prior `waiting_on` person before writing so a later
        // failure (such as a Play refusal or version conflict) can restore it.
        let previous_waiting_on = ns
            .get_related_nodes(&task_id, TASK_WAITING_ON, "out")
            .await
            .map_err(|e| {
                ToolError::ExecutionFailed(format!("{TOOL} failed reading waiting_on: {e}"))
            })?
            .into_iter()
            .find(nodespace_core::governance::participates)
            .map(|node| node.id);

        // Roll back whatever this call created so a failed link or refused
        // status move never leaves orphaned nodes or stray `waiting_on` links
        // silently behind. If any cleanup call fails, report the partial state.
        let rollback = |step: &'static str,
                        cause: String,
                        node_to_delete: Option<String>,
                        revert_waiting_on: bool| {
            let ns = ns.clone();
            let task_id = task_id.clone();
            let person_id = person_id.clone();
            let previous_waiting_on = previous_waiting_on.clone();
            async move {
                let mut leftover = Vec::new();
                if revert_waiting_on {
                    let reverted = match previous_waiting_on {
                        Some(ref prev) if prev == &person_id => true,
                        Some(ref prev) => rel_ops::create_relationship(
                            &ns,
                            rel_ops::CreateRelInput {
                                source_id: task_id.clone(),
                                relationship_name: TASK_WAITING_ON.to_string(),
                                target_id: prev.clone(),
                                edge_data: None,
                            },
                        )
                        .await
                        .is_ok(),
                        None => rel_ops::delete_relationship(
                            &ns,
                            rel_ops::DeleteRelInput {
                                source_id: task_id.clone(),
                                relationship_name: TASK_WAITING_ON.to_string(),
                                target_id: person_id.clone(),
                            },
                        )
                        .await
                        .is_ok(),
                    };
                    if !reverted {
                        leftover.push(format!(
                            "waiting_on on {} still points to {}",
                            node_uri(&task_id),
                            node_uri(&person_id)
                        ));
                    }
                }
                if let Some(node_id) = node_to_delete {
                    let removed = node_ops::delete_node(
                        &ns,
                        node_ops::DeleteNodeInput {
                            node_id: node_id.clone(),
                            version: None,
                        },
                    )
                    .await
                    .is_ok();
                    if !removed {
                        leftover.push(format!(
                            "created node {} remains in the graph",
                            node_uri(&node_id)
                        ));
                    }
                }
                let state = if leftover.is_empty() {
                    "Nothing was changed.".to_string()
                } else {
                    format!("Partial write remains: {}.", leftover.join("; "))
                };
                ToolError::ExecutionFailed(format!("{TOOL} failed while {step}: {cause}. {state}"))
            }
        };

        let question_node_id = match ns.create_comment(&task_id, &question, None).await {
            Ok(id) => id,
            Err(e) => {
                return Err(rollback("writing the question", e.to_string(), None, false).await);
            }
        };

        let node_to_delete = Some(question_node_id.clone());

        // Link `waiting_on` before moving to `needs_input` so the needs-input
        // Play sees the person who owes the answer. Cardinality One replaces
        // any previous `waiting_on` person while leaving `assignee` unchanged.
        if let Err(e) = rel_ops::create_relationship(
            &ns,
            rel_ops::CreateRelInput {
                source_id: task_id.clone(),
                relationship_name: TASK_WAITING_ON.to_string(),
                target_id: person_id.clone(),
                edge_data: None,
            },
        )
        .await
        {
            return Err(rollback("linking waiting_on", e.to_string(), node_to_delete, false).await);
        }

        let current_version = match ns.get_node(&task_id).await {
            Ok(Some(node)) => node.version,
            Ok(None) => {
                return Err(rollback(
                    "reading the task before status update",
                    format!("task '{task_id}' disappeared"),
                    node_to_delete,
                    true,
                )
                .await);
            }
            Err(e) => {
                return Err(rollback(
                    "reading the task before status update",
                    e.to_string(),
                    node_to_delete,
                    true,
                )
                .await);
            }
        };

        if let Err(e) = node_ops::update_node(
            &ns,
            node_ops::UpdateNodeInput {
                node_id: task_id.clone(),
                version: Some(current_version),
                properties: Some(json!({ "status": TaskStatus::NeedsInput.as_str() })),
                ..Default::default()
            },
        )
        .await
        {
            return Err(rollback(
                "setting status to needs_input",
                e.to_string(),
                node_to_delete,
                true,
            )
            .await);
        }

        Ok(ok_result(
            tool_call_id,
            TOOL,
            json!({
                "id": node_uri(&task_id),
                "status": TaskStatus::NeedsInput.as_str(),
                "waiting_on": node_uri(&person_id),
                "comment_id": node_uri(&question_node_id),
            }),
        ))
    }

    /// Create a task that is ready the moment it exists: the task, a text
    /// node under it for each paragraph of its brief, an unticked checkbox
    /// under it for each checklist item, and a link from its project.
    ///
    /// The project is read and checked before anything is written, so a bad
    /// id refuses with nothing created. The writes are not one transaction: a
    /// reader can briefly see the task with part of its brief. A write that
    /// fails removes the task with everything under it, so the call ends with
    /// the graph as it found it or as asked.
    async fn exec_create_task(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        use nodespace_core::models::CoreNodeType;

        const TOOL: &str = "create_task";
        let invalid = |reason: &str| ToolError::InvalidArguments {
            tool: TOOL.to_string(),
            reason: reason.to_string(),
        };
        let params: CreateTaskParams =
            serde_json::from_value(args).map_err(|e| invalid(&e.to_string()))?;

        let title = params.title.trim().to_string();
        if title.is_empty() {
            return Err(invalid(
                "'title' is required: say in a short phrase what will exist when the work is done.",
            ));
        }
        let node_type = match params
            .node_type
            .as_deref()
            .map(|t| t.trim().to_lowercase())
            .as_deref()
        {
            None | Some("") | Some("task") => CoreNodeType::Task,
            Some("issue") => CoreNodeType::Issue,
            Some(other) => {
                return Err(invalid(&format!(
                    "'node_type' must be \"task\" or \"issue\", not \"{other}\"."
                )))
            }
        };
        let brief = params.brief.entries(true);
        if brief.is_empty() {
            return Err(invalid(
                "'brief' is required: pass at least one paragraph saying what the result does \
                 and what is out of scope. Nothing was created.",
            ));
        }
        let checklist: Vec<String> = params
            .checklist
            .entries(false)
            .into_iter()
            .map(|item| checklist_item_text(&item).to_string())
            .filter(|text| !text.is_empty())
            .map(|text| format!("- [ ] {text}"))
            .collect();
        if checklist.is_empty() {
            return Err(invalid(
                "'checklist' is required: pass at least one testable condition that defines \
                 done. A task with no checklist is not ready. Nothing was created.",
            ));
        }

        let ns = self.node_service()?;
        let project_id = match params.project.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(reference) => Some(
                resolve_node_reference(
                    &ns,
                    TOOL,
                    reference,
                    "project",
                    CoreNodeType::Project,
                    "project",
                )
                .await?,
            ),
        };

        let create = |content: String, node_type: &str, parent_id: Option<String>| {
            node_ops::CreateNodeInput {
                id: None,
                node_type: node_type.to_string(),
                content,
                parent_id,
                position: nodespace_core::services::InsertPositionOwned::End,
                properties: json!({}),
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                relationships: Vec::new(),
            }
        };

        let created = node_ops::create_node(&ns, create(title, node_type.as_str(), None))
            .await
            .map_err(|e| ops_error_to_tool(e, TOOL))?;
        let task_id = created.node_id;

        let rollback = |step: String, cause: String| {
            let ns = ns.clone();
            let task_id = task_id.clone();
            async move {
                let removed = node_ops::delete_node(
                    &ns,
                    node_ops::DeleteNodeInput {
                        node_id: task_id.clone(),
                        version: None,
                    },
                )
                .await
                .is_ok();
                let state = if removed {
                    "Nothing was created.".to_string()
                } else {
                    format!(
                        "The task {} was created but is not complete; remove it with \
                         delete_node before trying again.",
                        node_uri(&task_id)
                    )
                };
                ToolError::ExecutionFailed(format!("{TOOL} failed while {step}: {cause}. {state}"))
            }
        };

        for paragraph in &brief {
            if let Err(e) = node_ops::create_node(
                &ns,
                create(paragraph.clone(), "text", Some(task_id.clone())),
            )
            .await
            {
                return Err(rollback("writing the brief".to_string(), e.to_string()).await);
            }
        }
        // The checklist goes under the task's Acceptance Criteria heading,
        // where the rules for finishing it and the search for ready tasks
        // read it.
        let heading_id = match node_ops::create_node(
            &ns,
            create(
                "## Acceptance Criteria".to_string(),
                "header",
                Some(task_id.clone()),
            ),
        )
        .await
        {
            Ok(heading) => heading.node_id,
            Err(e) => {
                return Err(rollback("writing the checklist".to_string(), e.to_string()).await)
            }
        };
        for item in &checklist {
            if let Err(e) = node_ops::create_node(
                &ns,
                create(item.clone(), "checkbox", Some(heading_id.clone())),
            )
            .await
            {
                return Err(rollback("writing the checklist".to_string(), e.to_string()).await);
            }
        }
        if let Some(project) = &project_id {
            if let Err(e) = rel_ops::create_relationship(
                &ns,
                rel_ops::CreateRelInput {
                    source_id: project.clone(),
                    relationship_name: "tasks".to_string(),
                    target_id: task_id.clone(),
                    edge_data: None,
                },
            )
            .await
            {
                return Err(rollback("putting it in the project".to_string(), e.to_string()).await);
            }
        }

        Ok(ok_result(
            tool_call_id,
            TOOL,
            json!({
                "id": node_uri(&task_id),
                "node_type": node_type.as_str(),
                "brief_paragraphs": brief.len(),
                "checklist_items": checklist.len(),
                "project": project_id.as_deref().map(node_uri),
                "created": true,
            }),
        ))
    }

    async fn exec_list_conflicts(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: ListConflictsParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "list_conflicts".to_string(),
                reason: e.to_string(),
            })?;

        let ns = self.node_service()?;

        let records = if let Some(node_id) = params.node {
            ns.conflicts_for_node(strip_node_uri(&node_id))
                .await
                .map_err(|e| ToolError::ExecutionFailed(format!("list_conflicts failed: {e}")))?
        } else {
            let status = params
                .status
                .as_deref()
                .map(ConflictStatus::from_str)
                .transpose()
                .map_err(|reason| ToolError::InvalidArguments {
                    tool: "list_conflicts".to_string(),
                    reason,
                })?;
            let kind = params
                .kind
                .as_deref()
                .map(ConflictKind::from_str)
                .transpose()
                .map_err(|reason| ToolError::InvalidArguments {
                    tool: "list_conflicts".to_string(),
                    reason,
                })?;
            ns.list_conflicts(status, kind, params.limit)
                .await
                .map_err(|e| ToolError::ExecutionFailed(format!("list_conflicts failed: {e}")))?
        };

        Ok(ok_result(
            tool_call_id,
            "list_conflicts",
            json!({ "count": records.len(), "conflicts": records }),
        ))
    }

    async fn exec_get_conflict(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: GetConflictParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "get_conflict".to_string(),
                reason: e.to_string(),
            })?;

        let ns = self.node_service()?;

        match ns.get_conflict(&params.conflict_id).await {
            Ok(Some(record)) => Ok(ok_result(tool_call_id, "get_conflict", json!(record))),
            Ok(None) => Ok(error_result(
                tool_call_id,
                "get_conflict",
                &format!("no conflict record found with id '{}'", params.conflict_id),
            )),
            Err(e) => Ok(error_result(
                tool_call_id,
                "get_conflict",
                &format!("get_conflict failed: {e}"),
            )),
        }
    }

    async fn exec_get_workflow_state(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: GetWorkflowStateParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "get_workflow_state".to_string(),
                reason: e.to_string(),
            })?;

        let ns = self.node_service()?;
        let node_id = strip_node_uri(&params.node_id);

        let node = match ns.get_node(node_id).await {
            Ok(Some(n)) => n,
            Ok(None) => {
                return Ok(error_result(
                    tool_call_id,
                    "get_workflow_state",
                    &format!("no node found with id '{node_id}'"),
                ));
            }
            Err(e) => {
                return Ok(error_result(
                    tool_call_id,
                    "get_workflow_state",
                    &format!("get_workflow_state failed: {e}"),
                ));
            }
        };

        let Some(lifecycle) = self.playbook_lifecycle.as_ref() else {
            return Ok(error_result(
                tool_call_id,
                "get_workflow_state",
                "playbook engine is not available",
            ));
        };

        let state = nodespace_core::playbook::get_workflow_state(lifecycle, &ns, &node).await;
        Ok(ok_result(tool_call_id, "get_workflow_state", json!(state)))
    }

    /// The play `id` names, or the tool error to hand the model when it names
    /// none.
    async fn fetch_play(
        &self,
        ns: &NodeService,
        id: &str,
        tool: &str,
        tool_call_id: &str,
    ) -> Result<nodespace_core::models::Node, ToolResult> {
        let refused = |message: String| error_result(tool_call_id, tool, &message);
        match ns.get_node(id).await {
            // Exactly `play`, as the typed update is: a subtype would have
            // its own fields, which these tools neither read nor write.
            Ok(Some(node)) if CoreNodeType::Play.is_exactly(&node.node_type) => Ok(node),
            Ok(Some(node)) => Err(refused(format!(
                "'{id}' is {} node, not a play",
                nodespace_core::utils::with_indefinite_article(&node.node_type)
            ))),
            Ok(None) => Err(refused(format!("no node found with id '{id}'"))),
            Err(e) => Err(refused(format!("{tool} failed: {e}"))),
        }
    }

    async fn exec_get_play(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: GetPlayParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "get_play".to_string(),
                reason: e.to_string(),
            })?;

        let ns = self.node_service()?;
        let node = match self
            .fetch_play(&ns, strip_node_uri(&params.id), "get_play", tool_call_id)
            .await
        {
            Ok(node) => node,
            Err(refused) => return Ok(refused),
        };

        let (fields, mut play) = play_value(&node);
        let referenced =
            nodespace_core::playbook::referenced_types::referenced_types(&ns, &fields.rules).await;
        let all_schemas = ns
            .get_all_schemas()
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("get_play failed: {e}")))?;
        // The same descriptor a routed turn's candidate block is built from,
        // so a type reads the same here as anywhere else the model meets it.
        let schemas: Vec<Value> = referenced
            .iter()
            .filter_map(|type_id| all_schemas.iter().find(|s| &s.envelope.id == type_id))
            .map(|schema| {
                nodespace_core::ops::entity_types_block::EntityTypeDescriptor::from_corpus(
                    schema,
                    &all_schemas,
                )
                .to_json()
            })
            .collect();
        play["schemas"] = json!(schemas);

        Ok(ok_result(tool_call_id, "get_play", play))
    }

    /// Run a saved query by id or title, with any run-time filters ANDed on.
    /// Conversations are left out, as they are from `search_nodes`.
    async fn exec_run_query(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: RunQueryParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "run_query".to_string(),
                reason: e.to_string(),
            })?;
        if params.with_context {
            return self.run_query_with_context(tool_call_id, params).await;
        }
        if params.depth.is_some() || params.no_children || params.format.is_some() {
            return Ok(error_result(
                tool_call_id,
                "run_query",
                "'depth', 'no_children' and 'format' say how each node's body is read, and \
                 apply only with 'with_context' true.",
            ));
        }
        let ns = self.node_service()?;

        let query_ops::SavedQueryOutput {
            output,
            limit,
            query_id,
            unresolved,
        } = match query_ops::run_saved_query_excluding(
            &ns,
            query_ops::RunSavedQueryInput {
                query: strip_node_uri(&params.query).to_string(),
                filters: params.filters,
                // A limit of 0 is "none given", as it is on the CLI: taken
                // literally it returns nothing, which reads as no match.
                limit: params.limit.filter(|limit| *limit > 0),
                // A query with no limit of its own returns the default page
                // `search_nodes` does, not everything it matches.
                max_rows: None,
            },
            CONVERSATION_TYPES,
        )
        .await
        {
            Ok(output) => output,
            // A reference that names no saved query or several, or a filter
            // that cannot run, is the model's to read and correct: the message
            // lists the ids to choose from, or names the field at fault.
            Err(e @ (OpsError::NotFound { .. } | OpsError::InvalidParams(_))) => {
                return Ok(error_result(tool_call_id, "run_query", &e.to_string()));
            }
            Err(e) => return Err(ops_error_to_tool(e, "run_query")),
        };

        let nodes: Vec<Value> = output.nodes.iter().map(search_result_summary).collect();
        let mut result = json!({ "count": nodes.len(), "nodes": nodes });
        // What the query hands over to whoever works its result: a queue's
        // procedure is a skill attached to the query node.
        let attached = node_context_ops::attached_skills(&ns, std::slice::from_ref(&query_id))
            .await
            .map_err(|e| ops_error_to_tool(e, "run_query"))?;
        if !attached.skills.is_empty() {
            result["skills"] = attached.skills.iter().map(attached_skill_summary).collect();
        }
        // A full page is not a total: said on the result, so a count read
        // off it is not reported as how many nodes the query matches.
        if output.count >= limit {
            result["limit_reached"] = json!(format!(
                "These are the first {limit} matches; the saved query may match more. \
                 Do not report {limit} as the total."
            ));
        }
        note_permitted_unresolved(&mut result, unresolved);
        Ok(ok_result(tool_call_id, "run_query", result))
    }

    /// Read a node with the nodes its paths reach and the skills attached to
    /// any of them (ADR-094 §2 and §3).
    async fn exec_get_node_context(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: GetNodeContextParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "get_node_context".to_string(),
                reason: e.to_string(),
            })?;
        let body_read =
            match BodyRead::from_args(params.depth, params.no_children, params.format.as_deref()) {
                Ok(body_read) => body_read,
                Err(reason) => return Ok(error_result(tool_call_id, "get_node_context", &reason)),
            };
        let ns = self.node_service()?;

        let context = match node_context_ops::read_node_context(
            &ns,
            node_context_ops::NodeContextInput {
                node_id: node_id_arg(&params.id),
                paths: params.paths,
                body_depth: body_read.depth,
            },
        )
        .await
        {
            Ok(context) => context,
            // A node that does not exist, or a path name that does not apply,
            // is the model's to read and correct: the message lists the names
            // that do apply.
            Err(e @ (OpsError::NotFound { .. } | OpsError::InvalidParams(_))) => {
                return Ok(error_result(
                    tool_call_id,
                    "get_node_context",
                    &e.to_string(),
                ));
            }
            Err(e) => return Err(ops_error_to_tool(e, "get_node_context")),
        };

        if params.version_only {
            return Ok(ok_result(
                tool_call_id,
                "get_node_context",
                json!({ "version": context.version }),
            ));
        }

        let mut node = context_node_summary(&ns, context.node)
            .await
            .map_err(|e| ops_error_to_tool(e, "get_node_context"))?;
        // The count only: the comments are read with get_node.
        node["comment_count"] = comment_count_json(&context.comments);
        put_body(&mut node, context.body, body_read.format, body_read.depth);
        let paths = context_paths_summary(&ns, context.paths)
            .await
            .map_err(|e| ops_error_to_tool(e, "get_node_context"))?;
        let skills: Vec<Value> = context
            .attached
            .skills
            .iter()
            .map(attached_skill_summary)
            .collect();

        Ok(ok_result(
            tool_call_id,
            "get_node_context",
            json!({
                "node": node,
                "paths": paths,
                "skills": skills,
                "version": context.version,
            }),
        ))
    }

    /// `run_query` with context: each node the saved query returns, read as
    /// `get_node_context` reads it, with every skill listed once (ADR-094 §4).
    async fn run_query_with_context(
        &self,
        tool_call_id: &str,
        params: RunQueryParams,
    ) -> Result<ToolResult, ToolError> {
        let body_read =
            match BodyRead::from_args(params.depth, params.no_children, params.format.as_deref()) {
                Ok(body_read) => body_read,
                Err(reason) => return Ok(error_result(tool_call_id, "run_query", &reason)),
            };
        let ns = self.node_service()?;
        let failed = |e| ops_error_to_tool(e, "run_query");

        let run = match query_ops::run_saved_query_nodes_excluding(
            &ns,
            query_ops::RunSavedQueryInput {
                query: strip_node_uri(&params.query).to_string(),
                filters: params.filters,
                limit: params.limit.filter(|limit| *limit > 0),
                // Each item is a context read of its own.
                max_rows: Some(node_context_ops::MAX_CONTEXT_ITEMS),
            },
            CONVERSATION_TYPES,
        )
        .await
        {
            Ok(run) => run,
            Err(e @ (OpsError::NotFound { .. } | OpsError::InvalidParams(_))) => {
                return Ok(error_result(tool_call_id, "run_query", &e.to_string()));
            }
            Err(e) => return Err(failed(e)),
        };
        let limit = run.limit;
        let unresolved = run.unresolved;

        let context = match node_context_ops::read_node_contexts(
            &ns,
            run.nodes,
            &run.query_id,
            &[],
            body_read.depth,
        )
        .await
        {
            Ok(context) => context,
            // A context path a schema declares that no longer resolves: the
            // message names the schema to repair.
            Err(e @ OpsError::InvalidParams(_)) => {
                return Ok(error_result(tool_call_id, "run_query", &e.to_string()));
            }
            Err(e) => return Err(failed(e)),
        };

        let mut items = Vec::with_capacity(context.items.len());
        // The characters of body returned so far, and the first item whose
        // body was left out to keep the result within the budget.
        let mut body_chars = 0;
        let mut first_without_body: Option<usize> = None;
        for item in context.items {
            let mut row = context_node_summary(&ns, item.node).await.map_err(failed)?;
            // The body is put on a copy, kept only when it fits: an item left
            // without its body is a read with no body, and keeps its own
            // checkbox items.
            let mut with_body = row.clone();
            put_body(&mut with_body, item.body, body_read.format, body_read.depth);
            if let Some(body) = with_body.get("body") {
                let chars = body.to_string().chars().count();
                // The first item always keeps its body: it is the one a
                // queue hands over.
                if first_without_body.is_some()
                    || (!items.is_empty() && body_chars + chars > RUN_QUERY_BODY_BUDGET)
                {
                    first_without_body.get_or_insert(items.len());
                } else {
                    body_chars += chars;
                    row = with_body;
                }
            }
            row["paths"] = json!(context_paths_summary(&ns, item.paths)
                .await
                .map_err(failed)?);
            row["skills"] = item
                .attached
                .skills
                .iter()
                .map(|attached| {
                    let mut skill = json!({ "id": node_uri(&attached.skill.id) });
                    put_skill_sources(&mut skill, attached);
                    skill
                })
                .collect();
            row["version"] = json!(item.version);
            items.push(row);
        }

        let count = items.len();
        let mut result = json!({ "count": count, "items": items });
        if !context.attached.skills.is_empty() {
            result["skills"] = context
                .attached
                .skills
                .iter()
                .map(attached_skill_summary)
                .collect();
        }
        if count >= limit {
            result["limit_reached"] = json!(format!(
                "These are the first {limit} matches; the saved query may match more. \
                 Do not report {limit} as the total."
            ));
        }
        if let Some(index) = first_without_body {
            result["bodies_left_out"] = json!(format!(
                "The bodies of the items from item {} on were left out to keep the result \
                 small. Read one with get_node_context, or run again with a smaller 'limit'.",
                index + 1
            ));
        }
        note_permitted_unresolved(&mut result, unresolved);
        Ok(ok_result(tool_call_id, "run_query", result))
    }

    async fn exec_delete_relationship(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: DeleteRelationshipParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "delete_relationship".to_string(),
                reason: e.to_string(),
            })?;
        let ns = self.node_service()?;

        let source_id = strip_node_uri(&params.from_id).to_string();
        let target_id = strip_node_uri(&params.to_id).to_string();
        let deleted = rel_ops::delete_relationship(
            &ns,
            rel_ops::DeleteRelInput {
                source_id: source_id.clone(),
                relationship_name: params.relationship_type.clone(),
                target_id: target_id.clone(),
            },
        )
        .await
        .map_err(|e| ops_error_to_tool(e, "delete_relationship"))?;

        let mut result = json!({
            "from_id": node_uri(&source_id),
            "to_id": node_uri(&target_id),
            "type": params.relationship_type,
            "deleted": deleted,
        });
        // Nothing was removed: said on the result, so the user is not told a
        // link is gone when it is still there under the other orientation.
        if !deleted {
            result["note"] = json!(
                "No such relationship existed, so nothing was removed. If the link is still \
                 there, from_id and to_id may be the wrong way round: from_id is the record the \
                 relationship was created from."
            );
        }
        Ok(ok_result(tool_call_id, "delete_relationship", result))
    }

    async fn exec_update_relationship(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: UpdateRelationshipParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "update_relationship".to_string(),
                reason: e.to_string(),
            })?;
        let ns = self.node_service()?;

        let source_id = node_id_arg(&params.from_id);
        let target_id = node_id_arg(&params.to_id);
        let merged = rel_ops::merge_relationship_properties(
            &ns,
            rel_ops::UpdateRelPropsInput {
                source_id: source_id.clone(),
                relationship_name: params.relationship_type.clone(),
                target_id: target_id.clone(),
                properties: Value::Object(params.edge_data),
            },
        )
        .await
        .map_err(|e| ops_error_to_tool(e, "update_relationship"))?;

        // Both sides, so the model can tell the user what changed and put the
        // link back as it was.
        Ok(ok_result(
            tool_call_id,
            "update_relationship",
            json!({
                "from_id": node_uri(&source_id),
                "to_id": node_uri(&target_id),
                "type": params.relationship_type,
                "previous_edge_data": merged.previous,
                "edge_data": merged.properties,
                "updated": true,
            }),
        ))
    }

    async fn exec_update_play(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let invalid = |reason: &str| ToolError::InvalidArguments {
            tool: "update_play".to_string(),
            reason: reason.to_string(),
        };
        let Value::Object(mut args) = args else {
            return Err(invalid("expected an object"));
        };
        let id = match args.remove("id") {
            Some(Value::String(id)) => id,
            Some(_) => return Err(invalid("`id` must be a string")),
            None => return Err(invalid("missing field `id`")),
        };

        // What is left is the typed play update, decoded as every other
        // writer's is: it carries `rules`, `description` and `enabled` and
        // nothing else, so a call naming the lifecycle or a suspension field
        // is refused here, and a rule that does not decode is reported by its
        // name and the field in it.
        let update: nodespace_core::models::PlayNodeUpdate =
            match serde_json::from_value(Value::Object(args)) {
                Ok(update) => update,
                Err(e) => {
                    return Ok(error_result(
                        tool_call_id,
                        "update_play",
                        &format!("The play was not changed: {e}"),
                    ))
                }
            };
        if update.is_empty() {
            return Ok(error_result(
                tool_call_id,
                "update_play",
                "Nothing to change: give `rules`, `description` or `enabled`",
            ));
        }

        let ns = self.node_service()?;
        let node = match self
            .fetch_play(&ns, strip_node_uri(&id), "update_play", tool_call_id)
            .await
        {
            Ok(node) => node,
            Err(refused) => return Ok(refused),
        };

        match ns.update_play_node(&node.id, node.version, update).await {
            Ok(updated) => Ok(ok_result(
                tool_call_id,
                "update_play",
                play_value(&updated).1,
            )),
            // A tool result, not a failed call: the message names the rule and
            // the part of it to fix, and the model repairs the write from it.
            Err(nodespace_core::services::NodeServiceError::PlayValidationFailed { errors }) => {
                Ok(error_result(
                    tool_call_id,
                    "update_play",
                    &format!("The play was not changed: {errors}"),
                ))
            }
            Err(e) => Ok(error_result(
                tool_call_id,
                "update_play",
                &format!("The play was not changed: {e}"),
            )),
        }
    }

    async fn exec_dismiss_conflict(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: DismissConflictParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "dismiss_conflict".to_string(),
                reason: e.to_string(),
            })?;

        let ns = self.node_service()?;

        let record = ns
            .resolve_conflict(&params.conflict_id, Resolution::Dismiss)
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("dismiss_conflict failed: {e}")))?;

        Ok(ok_result(tool_call_id, "dismiss_conflict", json!(record)))
    }

    async fn exec_adopt_existing_conflict(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: AdoptExistingConflictParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "adopt_existing_conflict".to_string(),
                reason: e.to_string(),
            })?;

        let ns = self.node_service()?;

        let resolution = Resolution::AdoptExisting {
            adopted: strip_node_uri(&params.keep).to_string(),
        };
        let record = ns
            .resolve_conflict(&params.conflict_id, resolution)
            .await
            .map_err(|e| {
                ToolError::ExecutionFailed(format!("adopt_existing_conflict failed: {e}"))
            })?;

        Ok(ok_result(
            tool_call_id,
            "adopt_existing_conflict",
            json!(record),
        ))
    }

    async fn exec_merge_conflict(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: MergeConflictParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "merge_conflict".to_string(),
                reason: e.to_string(),
            })?;

        let ns = self.node_service()?;

        let outcome = ns
            .merge_nodes(
                strip_node_uri(&params.survivor_id),
                strip_node_uri(&params.loser_id),
                params.conflict_id.as_deref(),
            )
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("merge_conflict failed: {e}")))?;

        Ok(ok_result(
            tool_call_id,
            "merge_conflict",
            json!({
                "survivor_id": node_uri(&outcome.survivor_id),
                "loser_id": node_uri(&outcome.loser_id),
                "properties_merged": outcome.properties_merged,
                "edges_repointed": outcome.edges_repointed,
                "edges_dropped": outcome.edges_dropped,
            }),
        ))
    }

    async fn exec_delete_node(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let params: DeleteNodeParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: "delete_node".to_string(),
                reason: e.to_string(),
            })?;

        let ns = self.node_service()?;
        let node_id = strip_node_uri(&params.id);

        // Held, not performed: the user confirms before anything is removed.
        // See `deletion_confirmation`.
        let pending = super::deletion_confirmation::preview_deletion(&ns, node_id)
            .await
            .map_err(|e| ops_error_to_tool(OpsError::from(e), "delete_node"))?
            .ok_or_else(|| {
                ops_error_to_tool(
                    OpsError::NotFound {
                        id: node_id.to_string(),
                    },
                    "delete_node",
                )
            })?;
        let ancestors = super::deletion_confirmation::ancestor_ids(&ns, node_id)
            .await
            .map_err(|e| ops_error_to_tool(OpsError::from(e), "delete_node"))?;

        Ok(ok_result(
            tool_call_id,
            "delete_node",
            super::deletion_confirmation::held_result("delete_node", &pending, &ancestors),
        ))
    }

    /// `add_comment`: a comment on the whole node, or by `quote` on the part
    /// of its text the quote covers, through the same core operations as
    /// `nodespace comment add`, so its rules and refusals are theirs.
    async fn exec_add_comment(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        const TOOL: &str = "add_comment";
        let params: AddCommentParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: TOOL.to_string(),
                reason: e.to_string(),
            })?;
        let ns = self.node_service()?;
        let node_id = node_id_arg(&params.node_id);
        // An empty quote is read as none, a comment on the whole node: a model
        // fills an optional parameter with "" more often than it leaves it out,
        // and core would refuse "" as text the node does not contain. The CLI
        // passes `--quote ""` through, since a person typed it.
        let quote = params.quote.filter(|quote| !quote.is_empty());
        let created = match &quote {
            Some(quote) => {
                ns.create_comment_by_quote(&node_id, &params.content, quote)
                    .await
            }
            None => ns.create_comment(&node_id, &params.content, None).await,
        };
        let id = created.map_err(|e| ops_error_to_tool(OpsError::from(e), TOOL))?;
        let mut result = written_comment(&ns, &id, TOOL).await?;
        result["node_id"] = json!(node_uri(&node_id));
        result["quote"] = json!(quote);
        Ok(ok_result(tool_call_id, TOOL, result))
    }

    /// `reply_to_comment`: a reply after the comment's other replies, as
    /// `nodespace comment reply` adds it.
    async fn exec_reply_to_comment(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        const TOOL: &str = "reply_to_comment";
        let params: ReplyToCommentParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: TOOL.to_string(),
                reason: e.to_string(),
            })?;
        let ns = self.node_service()?;
        let comment_id = node_id_arg(&params.comment_id);
        let id = ns
            .reply_to_comment(&comment_id, &params.content)
            .await
            .map_err(|e| ops_error_to_tool(OpsError::from(e), TOOL))?;
        let mut result = written_comment(&ns, &id, TOOL).await?;
        result["comment_id"] = json!(node_uri(&comment_id));
        Ok(ok_result(tool_call_id, TOOL, result))
    }

    /// `edit_comment`: a comment's or a reply's text replaced, at the version
    /// given or else the current one, as `nodespace comment edit` does.
    async fn exec_edit_comment(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        const TOOL: &str = "edit_comment";
        let params: EditCommentParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: TOOL.to_string(),
                reason: e.to_string(),
            })?;
        let ns = self.node_service()?;
        let id = node_id_arg(&params.id);
        let version = match params.version {
            Some(version) => version,
            None => {
                ns.get_node(&id)
                    .await
                    .map_err(|e| ops_error_to_tool(OpsError::from(e), TOOL))?
                    .ok_or_else(|| ops_error_to_tool(OpsError::NotFound { id: id.clone() }, TOOL))?
                    .version
            }
        };
        let edited = ns
            .edit_comment(&id, version, &params.content)
            .await
            .map_err(|e| ops_error_to_tool(OpsError::from(e), TOOL))?;
        Ok(ok_result(tool_call_id, TOOL, comment_summary(&edited)))
    }

    /// `delete_comment`: held, not performed, as `delete_node` is. The user
    /// confirms before the comment and its replies, or the one reply, go.
    /// It refuses a node that is not a comment before holding anything, so a
    /// confirmed delete cannot take the node a comment is on.
    async fn exec_delete_comment(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        const TOOL: &str = "delete_comment";
        let params: DeleteCommentParams =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments {
                tool: TOOL.to_string(),
                reason: e.to_string(),
            })?;
        let ns = self.node_service()?;
        let id = node_id_arg(&params.id);
        ns.ensure_comment(&id)
            .await
            .map_err(|e| ops_error_to_tool(OpsError::from(e), TOOL))?;
        let pending = super::deletion_confirmation::preview_deletion(&ns, &id)
            .await
            .map_err(|e| ops_error_to_tool(OpsError::from(e), TOOL))?
            .ok_or_else(|| ops_error_to_tool(OpsError::NotFound { id: id.clone() }, TOOL))?;
        let ancestors = super::deletion_confirmation::ancestor_ids(&ns, &id)
            .await
            .map_err(|e| ops_error_to_tool(OpsError::from(e), TOOL))?;
        Ok(ok_result(
            tool_call_id,
            TOOL,
            super::deletion_confirmation::held_result(TOOL, &pending, &ancestors),
        ))
    }

    async fn exec_create_nodes_from_markdown(
        &self,
        tool_call_id: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        // Inline validation: require non-empty "markdown" field
        let markdown = args
            .get("markdown")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArguments {
                tool: "create_nodes_from_markdown".to_string(),
                reason: "missing required field: markdown".to_string(),
            })?;
        if markdown.trim().is_empty() {
            return Err(ToolError::InvalidArguments {
                tool: "create_nodes_from_markdown".to_string(),
                reason: "markdown content must not be empty".to_string(),
            });
        }

        // Remap agent field names to MCP handler field names:
        // agent uses "markdown", handler expects "markdown_content"
        let mut handler_args = args.clone();
        if let Some(obj) = handler_args.as_object_mut() {
            if let Some(content) = obj.remove("markdown") {
                obj.insert("markdown_content".to_string(), content);
            }
        }

        let ns = self.node_service()?;

        // Delegate to the MCP markdown handler which handles the full import pipeline
        use nodespace_core::markdown::handle_create_nodes_from_markdown;
        let result = handle_create_nodes_from_markdown(&ns, handler_args)
            .await
            .map_err(|e| {
                // Display, not Debug — MarkdownError's Display text is written to
                // be read by the model, and `{:?}` wraps it in the variant name.
                ToolError::ExecutionFailed(format!("create_nodes_from_markdown failed: {e}"))
            })?;

        Ok(ok_result(
            tool_call_id,
            "create_nodes_from_markdown",
            result,
        ))
    }

    /// Reached only when a `route_clarify` call is executed directly rather
    /// than through the local agent loop's turn-ending interception (see
    /// `agent_loop.rs`, which handles the normal Stage-2 path before any call
    /// reaches this executor). No graph side effect either way: this arm
    /// exists so `Tool::ALL` dispatch stays exhaustive and total, not to
    /// surface the question — an executor returns a tool result, it cannot
    /// end a turn or address the user directly.
    fn exec_route_clarify(&self, tool_call_id: &str, args: Value) -> Result<ToolResult, ToolError> {
        let (question, options) =
            parse_route_clarify_args(&args).ok_or_else(|| ToolError::InvalidArguments {
                tool: super::routing::ROUTE_CLARIFY_TOOL.to_string(),
                reason: "missing or blank required field: question (or malformed options)"
                    .to_string(),
            })?;

        Ok(ok_result(
            tool_call_id,
            super::routing::ROUTE_CLARIFY_TOOL,
            json!({ "acknowledged": true, "question": question, "options": options }),
        ))
    }

    // -- Service accessors --

    fn node_service(&self) -> Result<Arc<NodeService>, ToolError> {
        self.node_service
            .clone()
            .ok_or_else(|| ToolError::ExecutionFailed("Node service unavailable".to_string()))
    }

    /// `task.status`'s currently-declared vocabulary — `core_values` plus any
    /// `user_values` an ADR-076 `add_field_values` call has appended.
    ///
    /// Read from the stored schema on every call rather than cached: a
    /// user can extend the vocabulary at any point in a session's
    /// lifetime, and a value cached before that extension would reject a status
    /// the schema now declares valid — the same staleness this function exists
    /// to remove. The read is a single indexed lookup by schema id.
    ///
    /// The stored schema is the effective one only because `task` extends
    /// nothing. For a subtype, read the effective field (`resolve_field_owners`):
    /// its stored declaration lists only the values it adds.
    async fn valid_task_statuses(&self, ns: &NodeService) -> Result<Vec<String>, ToolError> {
        let schema = ns
            .get_schema_node("task")
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("Failed to load 'task' schema: {e}")))?
            .ok_or_else(|| ToolError::ExecutionFailed("Schema 'task' not found".to_string()))?;

        schema.get_enum_value_strings("status").ok_or_else(|| {
            ToolError::ExecutionFailed("Schema 'task' declares no enum field 'status'".to_string())
        })
    }

    /// The `status` vocabulary of the node `id`, when its type extends `task`
    /// and so may declare statuses a task does not have. `None` for a plain
    /// task, a node of another type, and a node that does not exist: the
    /// write itself reports those.
    async fn subtype_statuses(
        &self,
        ns: &NodeService,
        id: &str,
    ) -> Result<Option<Vec<String>>, ToolError> {
        use nodespace_core::models::CoreNodeType;

        let failed = |e: nodespace_core::services::NodeServiceError| {
            ToolError::ExecutionFailed(format!("Failed to read the status values of {id}: {e}"))
        };
        let Some(node) = ns.get_node(id).await.map_err(failed)? else {
            return Ok(None);
        };
        if CoreNodeType::Task.is_exactly(&node.node_type)
            || !ns
                .type_is_a(&node.node_type, CoreNodeType::Task)
                .await
                .map_err(failed)?
        {
            return Ok(None);
        }
        let (fields, _, _) = ns
            .resolve_field_owners(&node.node_type)
            .await
            .map_err(failed)?;
        Ok(fields
            .iter()
            .find(|field| field.name == "status")
            .map(|field| {
                field
                    .core_values
                    .iter()
                    .flatten()
                    .chain(field.user_values.iter().flatten())
                    .map(|value| value.value.clone())
                    .collect()
            }))
    }

    /// The skills closest to a skill this call just saved, as the result
    /// carries them, or `None` when the call saved no skill or changed nothing
    /// a skill is found by (its name, `use_for` or `not_for`).
    ///
    /// `before` is the skill as it was before an update, and `None` for a
    /// create. The comparison never fails the save: a model that is not loaded
    /// comes back as `{"unavailable": <reason>}`.
    async fn skill_comparison_json(
        &self,
        ns: &NodeService,
        before: Option<&nodespace_core::models::Node>,
        saved_id: &str,
    ) -> Option<Value> {
        use nodespace_core::ops::skill_ops::{self, SkillComparison};
        let after = ns.get_node(saved_id).await.ok().flatten()?;
        if !CoreNodeType::Skill.is_exactly(&after.node_type) {
            return None;
        }
        if before.is_some_and(|b| !skill_ops::skill_text_changed(b, &after)) {
            return None;
        }
        let embedding_service = self.embedding_service.read().await.clone();
        let comparison = skill_ops::closest_skills(embedding_service.as_deref(), ns, &after).await;
        Some(match comparison {
            SkillComparison::Compared(closest) => json!({
                "closest": closest
                    .iter()
                    .map(|c| json!({
                        "id": node_uri(&c.id),
                        "name": c.name,
                        "similarity": c.similarity,
                        "use_for": c.use_for,
                        "not_for": c.not_for,
                    }))
                    .collect::<Vec<_>>(),
            }),
            SkillComparison::Unavailable(reason) => json!({ "unavailable": reason }),
        })
    }

    /// Read the current embedding service from the shared handle.
    ///
    /// Returns the value live each call, so a service that loaded after this
    /// executor was built is picked up without any re-wiring.
    async fn embedding_service(&self) -> Result<Arc<NodeEmbeddingService>, ToolError> {
        self.embedding_service
            .read()
            .await
            .clone()
            .ok_or_else(|| ToolError::ExecutionFailed("Embedding service unavailable".to_string()))
    }

    /// Read the current chat inference engine from the shared handle.
    ///
    /// Returns the value live each call, mirroring `embedding_service` above —
    /// a model loaded/swapped after this executor was built is picked up
    /// without any re-wiring.
    fn inference_engine(&self) -> Result<Arc<dyn ChatInferenceEngine>, ToolError> {
        self.inference_engine
            .clone()
            .ok_or_else(|| ToolError::ExecutionFailed("Inference engine unavailable".to_string()))
    }
}

#[async_trait]
impl AgentToolExecutor for GraphToolExecutor {
    /// Return typed `ToolDefinition`s generated from tool nodes in the graph.
    ///
    /// Reads every node whose type is a `tool` subtype and builds a
    /// `ToolDefinition` from each native one, in canonical registry order. A
    /// built-in tool's definition comes only from its own seeded node. A tool
    /// of any other subtype is not offered here: `RemoteToolHost` offers those.
    /// `query_nodes` returns the wire shape, so the fields of the node's whole
    /// chain (`tool` and its subtype) are read from the top level of
    /// `properties`.
    ///
    /// Falls back to the hardcoded list when the node service is unavailable,
    /// the query fails or returns nothing, or no node produces a definition.
    async fn available_tools(&self) -> Result<Vec<ToolDefinition>, ToolError> {
        let ns = match &self.node_service {
            Some(svc) => svc,
            None => return Ok(model_facing_tool_definitions()),
        };

        let query_result = node_ops::query_nodes(
            ns,
            node_ops::QueryNodesInput {
                node_type: Some(CoreNodeType::Tool.as_str().to_string()),
                limit: Some(256),
                offset: None,
                collection_id: None,
                collection: None,
                filters: None,
            },
        )
        .await;

        let tool_nodes = match query_result {
            Ok(output) if !output.nodes.is_empty() => output.nodes,
            Ok(_) => {
                tracing::debug!("available_tools: no tool nodes in DB, using hardcoded list");
                return Ok(model_facing_tool_definitions());
            }
            Err(e) => {
                tracing::warn!(error = %e, "available_tools: node query failed, using hardcoded list");
                return Ok(model_facing_tool_definitions());
            }
        };

        // Build a map from tool name → ToolDefinition from node properties.
        // Only nodes that pass the trust gate are included.
        let mut node_defs: std::collections::HashMap<String, ToolDefinition> =
            std::collections::HashMap::new();
        // Each tool subtype's chain, resolved once however many nodes share it.
        let mut chains: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();

        for node in &tool_nodes {
            let props = node.get("properties").unwrap_or(node);
            let node_type = node.get("nodeType").and_then(|v| v.as_str()).unwrap_or("");
            if !chains.contains_key(node_type) {
                // An unresolved chain is no tool's chain, so the gate refuses
                // the node: a read failure never widens the surface.
                let chain = ns.resolve_type_chain(node_type).await.unwrap_or_else(|e| {
                    tracing::warn!(node_type, error = %e, "available_tools: type chain unresolved");
                    Vec::new()
                });
                chains.insert(node_type.to_string(), chain);
            }
            let chain = &chains[node_type];

            let node_id = node.get("id").and_then(|v| v.as_str()).unwrap_or("");

            // Only a native tool is offered here. Any other subtype comes from
            // outside and is offered by `RemoteToolHost`, which alone checks
            // that this device enabled and approved it and that something
            // can run it (ADR-086 §12): an offering that nothing dispatches
            // would be a tool the model can call and nothing runs.
            if ToolOrigin::of(chain) != Some(ToolOrigin::Native) {
                tracing::debug!(
                    node_id,
                    node_type,
                    "available_tools: leaving a node that is not native to the remote tool host"
                );
                continue;
            }

            // A native tool is called by its handler key, which is what the
            // executor dispatches on. A native node is trusted for being
            // NodeSpace's code, so one that is not the seed of the handler it
            // names is refused: it cannot put its own description and schema
            // in a built-in tool's place.
            let name = props
                .get("handler")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if name.is_empty() {
                // Tool validation requires a handler for a native tool, so a
                // node without one means this reader no longer matches the
                // stored shape.
                tracing::warn!(
                    node_id,
                    node_type,
                    "available_tools: skipping tool node with no name to call it by"
                );
                continue;
            }
            if !Tool::is_seeded_as(&name, node_id) {
                tracing::warn!(
                    node_id,
                    node_type,
                    name = %name,
                    "available_tools: skipping a native tool node that is not the seed of a built-in tool"
                );
                continue;
            }

            let description = props
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            let parameters_schema = props
                .get("parameter_schema")
                .cloned()
                .unwrap_or(json!({"type": "object", "properties": {}}));

            node_defs.insert(
                name.clone(),
                ToolDefinition {
                    name,
                    description,
                    parameters_schema,
                },
            );
        }

        if node_defs.is_empty() {
            // Tool nodes exist but the surface would be empty. Loud, because a
            // reader that stops matching the stored shape lands here too, and
            // the fallback would otherwise hide it.
            tracing::warn!(
                tool_nodes = tool_nodes.len(),
                "available_tools: no tool node produced a definition, using hardcoded list"
            );
            return Ok(model_facing_tool_definitions());
        }

        // Emit ToolDefinitions in canonical registry order so the model always
        // sees tools in the same sequence (discovery tools first).
        // Tools that are not built in are appended after the registered
        // tools.
        let mut result: Vec<ToolDefinition> = Vec::with_capacity(node_defs.len());
        for &tool in Tool::ALL {
            // Tools the system reserves for itself are dropped even when a
            // node for them exists: the seeded tool node is what backs the
            // external (MCP) surface, so it must stay in the DB while staying
            // out of the local model's reach. See `is_system_only_tool`.
            if is_system_only_tool(tool.name()) {
                node_defs.remove(tool.name());
                continue;
            }
            if let Some(def) = node_defs.remove(tool.name()) {
                result.push(def);
            }
        }
        // Append the other tools (names not in Tool::ALL) sorted by name
        let mut extras: Vec<ToolDefinition> = node_defs.into_values().collect();
        extras.sort_by(|a, b| a.name.cmp(&b.name));
        result.extend(extras);

        tracing::debug!(
            count = result.len(),
            "available_tools: generated from tool nodes"
        );
        Ok(result)
    }

    async fn execute(&self, name: &str, args: Value) -> Result<ToolResult, ToolError> {
        // Use a synthetic tool_call_id derived from the tool name since the caller
        // (agent loop) will provide the real ID when it wraps the result.
        let tool_call_id = format!("call_{}", name);

        // Resolve through the registry so dispatch and the tool surface can't
        // drift: a name not in `Tool` is the single `UnknownTool` exit, and the
        // exhaustive match forces an exec arm for every registered variant.
        let tool = Tool::from_name(name).ok_or_else(|| ToolError::UnknownTool(name.to_string()))?;

        match tool {
            Tool::SearchNodes => self.exec_search_nodes(&tool_call_id, args).await,
            Tool::ResolveQuery => self.exec_resolve_query(&tool_call_id, args).await,
            Tool::SearchSemantic => self.exec_search_semantic(&tool_call_id, args).await,
            Tool::GetNode => self.exec_get_node(&tool_call_id, args).await,
            Tool::CreateNode => self.exec_create_node(&tool_call_id, args).await,
            Tool::UpdateNode => self.exec_update_node(&tool_call_id, args).await,
            Tool::CreateSchema => self.exec_create_schema(&tool_call_id, args).await,
            Tool::UpdateSchema => self.exec_update_schema(&tool_call_id, args).await,
            Tool::UpdateTaskStatus => self.exec_update_task_status(&tool_call_id, args).await,
            Tool::CreateRelationship => self.exec_create_relationship(&tool_call_id, args).await,
            Tool::GetRelatedNodes => self.exec_get_related_nodes(&tool_call_id, args).await,
            Tool::SearchSkills => self.exec_search_skills(&tool_call_id, args).await,
            Tool::DeleteNode => self.exec_delete_node(&tool_call_id, args).await,
            Tool::CreateNodesFromMarkdown => {
                self.exec_create_nodes_from_markdown(&tool_call_id, args)
                    .await
            }
            Tool::RouteClarify => self.exec_route_clarify(&tool_call_id, args),
            Tool::ListConflicts => self.exec_list_conflicts(&tool_call_id, args).await,
            Tool::GetConflict => self.exec_get_conflict(&tool_call_id, args).await,
            Tool::DismissConflict => self.exec_dismiss_conflict(&tool_call_id, args).await,
            Tool::AdoptExistingConflict => {
                self.exec_adopt_existing_conflict(&tool_call_id, args).await
            }
            Tool::MergeConflict => self.exec_merge_conflict(&tool_call_id, args).await,
            Tool::GetWorkflowState => self.exec_get_workflow_state(&tool_call_id, args).await,
            Tool::GetPlay => self.exec_get_play(&tool_call_id, args).await,
            Tool::UpdatePlay => self.exec_update_play(&tool_call_id, args).await,
            Tool::RunQuery => self.exec_run_query(&tool_call_id, args).await,
            Tool::GetNodeContext => self.exec_get_node_context(&tool_call_id, args).await,
            Tool::DeleteRelationship => self.exec_delete_relationship(&tool_call_id, args).await,
            Tool::RequestInput => self.exec_request_input(&tool_call_id, args).await,
            Tool::CreateTask => self.exec_create_task(&tool_call_id, args).await,
            Tool::AddComment => self.exec_add_comment(&tool_call_id, args).await,
            Tool::ReplyToComment => self.exec_reply_to_comment(&tool_call_id, args).await,
            Tool::EditComment => self.exec_edit_comment(&tool_call_id, args).await,
            Tool::DeleteComment => self.exec_delete_comment(&tool_call_id, args).await,
            Tool::UpdateRelationship => self.exec_update_relationship(&tool_call_id, args).await,
        }
    }

    /// Routing is available once both services backing retrieval are loaded.
    ///
    /// The embedding service loads asynchronously after startup, so this is
    /// read per-call rather than cached: early turns run unrouted and later
    /// ones route, without the executor being rebuilt.
    async fn routing_available(&self) -> bool {
        self.node_service.is_some() && self.embedding_service.read().await.is_some()
    }

    /// Reads the live vocabulary from the stored `task` schema so the
    /// definition handed to the model matches what the write path will
    /// actually accept (`exec_update_task_status`, and the service layer
    /// behind it).
    ///
    /// Any failure — no node service yet, schema unreadable — yields `None`,
    /// which keeps the static seed `enum`. A turn is not worth failing over a
    /// vocabulary lookup, and the seed values stay correct for every
    /// workspace that never extended them.
    async fn task_status_values(&self) -> Option<Vec<String>> {
        let ns = self.node_service.clone()?;
        match self.valid_task_statuses(&ns).await {
            Ok(values) if !values.is_empty() => Some(values),
            Ok(_) => {
                // An empty `values` array on a Core-protected field is a more
                // alarming state than a failed read: something wrote it, and
                // `add_field_values` is append-only. Warn rather than fall
                // through silently — the seed enum still applies.
                tracing::warn!(
                    "task.status declares an empty value list; update_task_status keeps its \
                     seed enum"
                );
                None
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "Could not read task.status vocabulary; update_task_status keeps its seed enum"
                );
                None
            }
        }
    }

    /// The stored type of the node `id` names, read through the node service.
    ///
    /// A missing node has no type here: the caller lets the call through,
    /// and the tool reports that itself. So does an executor with no node
    /// service, where every tool fails the same way. A read that fails is an
    /// error, so the caller does not run a call it could not check.
    async fn node_type(&self, id: &str) -> Result<Option<String>, ToolError> {
        let Some(ns) = self.node_service.as_ref() else {
            return Ok(None);
        };
        ns.get_node(&node_id_arg(id))
            .await
            .map(|node| node.map(|node| node.node_type))
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))
    }

    /// Run skill retrieval as a deterministic system step (ADR-038).
    ///
    /// Shares `skill_ops::find_skills` with the `search_skills` handler — the
    /// retrieval itself is identical. What differs is who initiates it: here
    /// the system does, so `limit` is a bound the model cannot widen and the
    /// results pass through the score gate before the model sees them.
    ///
    /// An unavailable embedding service yields no candidates rather than an
    /// error, matching the documented degraded path: routing is best-effort,
    /// and losing it must not cost the user their turn.
    async fn retrieve_skills(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<SkillRetrieval, ToolError> {
        use nodespace_core::ops::skill_ops;

        let (Some(ns), Some(emb)) = (
            self.node_service.as_ref(),
            self.embedding_service.read().await.clone(),
        ) else {
            tracing::debug!("retrieve_skills: services unavailable, no candidates");
            return Ok(SkillRetrieval::default());
        };

        let output = skill_ops::find_skills(
            &emb,
            ns,
            skill_ops::FindSkillsInput {
                query: query.to_string(),
                limit: Some(limit),
            },
        )
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("skill retrieval failed: {}", e)))?;

        let candidates = output.skills.iter().map(skill_candidate_from).collect();

        Ok(SkillRetrieval { candidates })
    }

    /// Every `skill` root's title, normalised by
    /// [`super::agent_loop::stage1_skill_names`].
    ///
    /// Read from the store rather than the embedding index, so a skill whose
    /// embedding has not landed yet is still named — retrieval may not return
    /// it until then, but Stage 1 only needs to know the capability exists.
    ///
    /// A failed read yields no names: the prompt loses one line, and the turn
    /// still routes.
    async fn skill_names(&self) -> Vec<String> {
        let Some(ns) = self.node_service.as_ref() else {
            return Vec::new();
        };
        match ns.query_nodes_by_type("skill", false).await {
            // Decoded like `find_skills` decodes them: a malformed skill it
            // would skip is not named either.
            Ok(nodes) => super::agent_loop::stage1_skill_names(
                nodes
                    .iter()
                    .filter(|n| nodespace_core::models::SkillFields::from_node(n).is_ok())
                    .map(|n| n.content.clone()),
            ),
            Err(e) => {
                tracing::warn!(error = %e, "Could not read skill names for Stage 1; routing without them");
                Vec::new()
            }
        }
    }

    /// The display name of every schema the user defined that takes part: an
    /// archived type is in no context the agent is given.
    ///
    /// Read from the store, so a type whose embedding has not landed yet is
    /// named too. A failed read yields no names: Stage 1 is left with the
    /// built-in types, and the turn still routes.
    async fn user_type_names(&self) -> Vec<String> {
        let Some(ns) = self.node_service.as_ref() else {
            return Vec::new();
        };
        match ns.get_all_schemas().await {
            Ok(schemas) => schemas
                .into_iter()
                .filter(|schema| {
                    !schema.is_core && nodespace_core::governance::participates(&schema.envelope)
                })
                .map(|schema| schema.envelope.content)
                .collect(),
            Err(e) => {
                tracing::warn!(error = %e, "Could not read the user's type names for Stage 1; routing without them");
                Vec::new()
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Create a `GraphToolExecutor` with no backing services.
    ///
    /// Suitable for tests that validate argument parsing and tool dispatch
    /// without ever reaching a real database call.
    fn test_executor() -> GraphToolExecutor {
        GraphToolExecutor {
            node_service: None,
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        }
    }

    // -- unknown_top_level_keys --

    #[test]
    fn unknown_top_level_keys_excludes_known_params() {
        let args = json!({"content": "x", "field_values": {}, "status": "open", "priority": 2});
        let extras = unknown_top_level_keys(&args, &["content", "field_values"]);
        assert_eq!(
            Value::Object(extras),
            json!({"status": "open", "priority": 2})
        );
    }

    #[test]
    fn unknown_top_level_keys_of_non_object_is_empty() {
        assert!(unknown_top_level_keys(&json!("not an object"), &[]).is_empty());
    }

    // -- unique / unique_case_insensitive advisory-only wording --

    /// `create_schema`/`update_schema`'s field-schema descriptions for
    /// `unique`/`unique_case_insensitive` are hand-written literals, separate
    /// from `skill_rules::UNIQUE_FIELD_FLAGS` (the source for the seeded
    /// skill guidance and SKILL.md). A model that reads only the tool schema
    /// — which happens on every turn, independent of whether skill retrieval
    /// surfaces the schema-creation skill — must still learn these flags
    /// never block or reject a write; getting this wrong risks the model
    /// telling a user a unique flag "will prevent duplicates," which is
    /// false (see `NodeService::find_duplicate_for`'s doc comment). This
    /// guards against the two copies drifting apart on that specific claim.
    #[test]
    fn unique_field_tool_descriptions_state_advisory_only_semantics() {
        for tool in [Tool::CreateSchema, Tool::UpdateSchema] {
            let schema = tool.definition().parameters_schema;
            let fields_key = if tool == Tool::CreateSchema {
                "fields"
            } else {
                "add_fields"
            };
            let items = &schema["properties"][fields_key]["items"]["properties"];

            for flag in ["unique", "uniqueCaseInsensitive"] {
                let desc = items[flag]["description"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{tool:?} is missing a '{flag}' description"));
                let lower = desc.to_lowercase();
                assert!(
                    lower.contains("advisory"),
                    "{tool:?}'s '{flag}' description no longer says it's advisory-only: {desc:?}"
                );
                assert!(
                    lower.contains("does not block") || lower.contains("does not reject"),
                    "{tool:?}'s '{flag}' description no longer states it does not block/reject \
                     writes: {desc:?}"
                );
            }
        }

        let imperative = crate::skill_rules::UNIQUE_FIELD_FLAGS
            .imperative
            .to_lowercase();
        assert!(imperative.contains("advisory only"));
        assert!(imperative.contains("does not") && imperative.contains("prevent duplicates"));
    }

    /// Every item-property key `create_schema`/`update_schema` declare must
    /// be a real wire key of the struct that item deserializes into.
    ///
    /// These JSON Schemas are the literal contract handed to the tool-calling
    /// model, and `exec_create_schema`/`exec_update_schema` pass the model's
    /// raw arguments straight through to `handle_create_schema`/
    /// `handle_update_schema`, which `serde_json::from_value` them into
    /// `CreateSchemaParams`/`UpdateSchemaParams` — no key normalization
    /// anywhere in between. `SchemaField`, `SchemaRelationship`, `EdgeField`,
    /// `FieldRename`, `FieldValueAddition` and `EnumValue` are all
    /// `rename_all = "camelCase"` plus
    /// `deny_unknown_fields`, so a declared key in the wrong case is not
    /// ignored: the whole call is rejected as an unknown field. A model that
    /// faithfully follows the schema is the thing that breaks.
    ///
    /// `unique_field_tool_descriptions_state_advisory_only_semantics` above
    /// checks the *wording* of these descriptions but never the keys, which
    /// is why `unique_case_insensitive` sat here undetected while the
    /// identical mistake was fixed in the skill text: single-word keys like
    /// `unique` are spelled the same in both conventions, so only a
    /// multi-word key exposes the drift.
    ///
    /// The walk descends into every declared array whose items declare
    /// properties (a relationship's `edgeFields`, a field's `coreValues`), so a
    /// nested item schema added later is covered without a new test — or, if
    /// its struct isn't mapped in [`WireShape::nested`], fails asking for it.
    #[test]
    fn schema_tool_item_keys_are_accepted_wire_keys() {
        let surfaces = [
            (Tool::CreateSchema, "fields", &SCHEMA_FIELD_SHAPE),
            (
                Tool::CreateSchema,
                "relationships",
                &SCHEMA_RELATIONSHIP_SHAPE,
            ),
            (Tool::UpdateSchema, "add_fields", &SCHEMA_FIELD_SHAPE),
            (
                Tool::UpdateSchema,
                "add_relationships",
                &SCHEMA_RELATIONSHIP_SHAPE,
            ),
            (Tool::UpdateSchema, "rename_fields", &FIELD_RENAME_SHAPE),
            (
                Tool::UpdateSchema,
                "add_field_values",
                &FIELD_VALUE_ADDITION_SHAPE,
            ),
        ];
        let mut visited = Vec::new();
        for (tool, key, shape) in surfaces {
            let schema = tool.definition().parameters_schema;
            assert_declared_item_keys_are_wire_keys(
                &format!("{tool:?}.{key}[]"),
                &schema["properties"][key]["items"],
                shape,
                &mut visited,
            );
        }

        // Fail closed at the top level too, the same way the walk does for a
        // nested item schema: a new top-level item array with no row above
        // would otherwise go unchecked.
        for tool in [Tool::CreateSchema, Tool::UpdateSchema] {
            let schema = tool.definition().parameters_schema;
            let params = schema["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("{tool:?} declares no parameters"));
            for (key, declared) in params {
                if declared["items"]["properties"].is_object() {
                    assert!(
                        surfaces.iter().any(|(t, k, _)| *t == tool && k == key),
                        "{tool:?}.{key} declares item properties but has no row in this \
                         test's `surfaces` table. Add ({tool:?}, {key:?}, &<shape>) so its \
                         keys are checked against the struct its items deserialize into."
                    );
                }
            }
        }

        // A walk that silently stopped short would pass vacuously, so pin
        // that it reached the nested surfaces, not just the top-level ones.
        for expected in [
            "CreateSchema.fields[].coreValues[]",
            "CreateSchema.relationships[].edgeFields[]",
            "UpdateSchema.add_fields[].coreValues[]",
            "UpdateSchema.add_relationships[].edgeFields[]",
            "UpdateSchema.add_field_values[].values[]",
        ] {
            assert!(
                visited.iter().any(|p| p == expected),
                "the wire-key walk never reached {expected}; visited: {visited:?}"
            );
        }
    }

    /// The struct an item schema deserializes into, for
    /// [`assert_declared_item_keys_are_wire_keys`].
    struct WireShape {
        name: &'static str,
        /// A minimal item that is valid on its own, so a probe failure is
        /// attributable to the one key under test.
        base: fn() -> serde_json::Value,
        round_trip: fn(serde_json::Value) -> Result<(), serde_json::Error>,
        /// Which shape each nested item-array key deserializes into. Every
        /// nested array the struct has is listed, whether or not the tool
        /// schemas declare its item properties yet, so declaring them later
        /// is checked without touching this test.
        nested: &'static [(&'static str, &'static WireShape)],
    }

    fn round_trip<T: serde::de::DeserializeOwned>(
        value: serde_json::Value,
    ) -> Result<(), serde_json::Error> {
        serde_json::from_value::<T>(value).map(|_| ())
    }

    static SCHEMA_FIELD_SHAPE: WireShape = WireShape {
        name: "SchemaField",
        base: || serde_json::json!({ "name": "probe", "type": "text" }),
        round_trip: round_trip::<nodespace_core::models::schema::SchemaField>,
        nested: &[
            ("coreValues", &ENUM_VALUE_SHAPE),
            ("userValues", &ENUM_VALUE_SHAPE),
            ("fields", &SCHEMA_FIELD_SHAPE),
            ("itemFields", &SCHEMA_FIELD_SHAPE),
        ],
    };

    static SCHEMA_RELATIONSHIP_SHAPE: WireShape = WireShape {
        name: "SchemaRelationship",
        base: || {
            serde_json::json!({
                "name": "probe",
                "direction": "out",
                "cardinality": "one",
                "reverseName": "probes",
                "reverseCardinality": "many",
            })
        },
        round_trip: round_trip::<nodespace_core::models::schema::SchemaRelationship>,
        nested: &[("edgeFields", &EDGE_FIELD_SHAPE)],
    };

    static EDGE_FIELD_SHAPE: WireShape = WireShape {
        name: "EdgeField",
        base: || serde_json::json!({ "name": "probe", "type": "text" }),
        round_trip: round_trip::<nodespace_core::models::schema::EdgeField>,
        nested: &[("coreValues", &ENUM_VALUE_SHAPE)],
    };

    static FIELD_RENAME_SHAPE: WireShape = WireShape {
        name: "FieldRename",
        base: || serde_json::json!({ "from": "probe", "to": "probe_renamed" }),
        round_trip: round_trip::<nodespace_core::schema::FieldRename>,
        nested: &[],
    };

    static FIELD_VALUE_ADDITION_SHAPE: WireShape = WireShape {
        name: "FieldValueAddition",
        base: || serde_json::json!({ "field": "probe", "values": [] }),
        round_trip: round_trip::<nodespace_core::schema::FieldValueAddition>,
        nested: &[("values", &ENUM_VALUE_SHAPE)],
    };

    static ENUM_VALUE_SHAPE: WireShape = WireShape {
        name: "EnumValue",
        base: || serde_json::json!({ "value": "probe", "label": "Probe" }),
        round_trip: round_trip::<nodespace_core::models::schema::EnumValue>,
        nested: &[],
    };

    /// Round-trips each key `item_schema` declares through `shape`'s struct,
    /// then recurses into nested item schemas. `path` names the surface in
    /// failure messages; every visited path is appended to `visited`.
    fn assert_declared_item_keys_are_wire_keys(
        path: &str,
        item_schema: &serde_json::Value,
        shape: &WireShape,
        visited: &mut Vec<String>,
    ) {
        visited.push(path.to_string());
        let declared = item_schema["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{path} declares no item properties"));

        for (key, declared_key) in declared {
            let mut item = (shape.base)();
            item[key] = sample_value_for_declared_key(declared_key);

            if let Err(e) = (shape.round_trip)(item.clone()) {
                // Only an `unknown field` error indicts the KEY, which is
                // what this test is about. Any other error (a bad enum
                // variant, a type mismatch) means the probe VALUE below
                // didn't suit this key — a gap in the test harness, not a
                // schema bug. Distinguishing the two keeps a correctly
                // spelled key from failing with a message blaming its
                // spelling.
                assert!(
                    e.to_string().contains("unknown field"),
                    "test-harness gap, not a schema bug: {path} key {key:?} is spelled \
                     correctly for {name}, but the probe value {probe} did not deserialize: \
                     {e}. Teach `sample_value_for_declared_key` how to build a valid value \
                     for this key's declared shape.",
                    name = shape.name,
                    probe = item[key],
                );
                panic!(
                    "{path} declares key {key:?} in its JSON Schema, but {name} rejects it: \
                     {e}. The tool schema is what the model copies verbatim, so this key \
                     breaks every call that sets it. Fix the declared key to match {name}'s \
                     camelCase wire form.",
                    name = shape.name,
                );
            }

            let nested_items = &declared_key["items"];
            if nested_items["properties"].is_object() {
                let nested = shape.nested.iter().find(|(k, _)| k == key);
                let Some((_, nested_shape)) = nested else {
                    panic!(
                        "{path}.{key} declares item properties, but {name}'s WireShape doesn't \
                         say which struct its items deserialize into. Add ({key:?}, &<shape>) \
                         to its `nested` list.",
                        name = shape.name,
                    );
                };
                assert_declared_item_keys_are_wire_keys(
                    &format!("{path}.{key}[]"),
                    nested_items,
                    nested_shape,
                    visited,
                );
            }
        }
    }

    /// Builds a type-appropriate placeholder for a declared JSON Schema
    /// property, so the round-trip above tests the *key*, not the value.
    ///
    /// An `enum`-constrained key (a relationship's `direction`/`cardinality`)
    /// takes its first declared variant; otherwise the declared `type` picks
    /// the shape. The string fallback is deliberately naive: a key whose value
    /// has more structure than "any string" but declares no `enum` would need
    /// its own arm, and the caller's `unknown field` check turns that into an
    /// explicit test-harness message rather than a misleading failure.
    fn sample_value_for_declared_key(declared: &serde_json::Value) -> serde_json::Value {
        if let Some(first) = declared["enum"].as_array().and_then(|v| v.first()) {
            return first.clone();
        }
        match declared["type"].as_str() {
            Some("boolean") => serde_json::json!(true),
            Some("number") | Some("integer") => serde_json::json!(1),
            Some("array") => serde_json::json!([]),
            Some("object") => serde_json::json!({}),
            _ => serde_json::json!("text"),
        }
    }

    // -- Tool::requires_routed_guidance --

    #[test]
    fn only_resolve_query_requires_routed_guidance() {
        // resolve_query's node_type is a required parameter whose description
        // depends on the EXISTING SCHEMAS block Stage-2 routing injects.
        // Every other registered tool's required parameters must
        // stand on their own regardless of routing outcome.
        for t in Tool::ALL {
            let expected = matches!(t, Tool::ResolveQuery);
            assert_eq!(
                t.requires_routed_guidance(),
                expected,
                "{:?}.requires_routed_guidance() should be {expected}",
                t
            );
        }
    }

    #[test]
    fn requires_routed_guidance_tool_resolves_by_wire_name() {
        assert!(requires_routed_guidance_tool("resolve_query"));
        assert!(!requires_routed_guidance_tool("search_nodes"));
        assert!(!requires_routed_guidance_tool("not_a_real_tool"));
    }

    // -- Tool::existing_type_parameter --

    #[test]
    fn four_tools_name_an_existing_type() {
        let naming: Vec<(&str, &str)> = Tool::ALL
            .iter()
            .filter_map(|t| t.existing_type_parameter().map(|p| (t.name(), p)))
            .collect();
        assert_eq!(
            naming,
            [
                ("search_nodes", "node_type"),
                ("resolve_query", "node_type"),
                ("create_node", "node_type"),
                ("update_schema", "schema_id"),
            ]
        );
    }

    /// The parameter must be one the tool declares, as a string: an `enum`
    /// set on a name the schema does not carry would constrain nothing, and
    /// dispatch would read an argument the model was never asked for.
    #[test]
    fn every_existing_type_parameter_is_a_declared_string_parameter() {
        for t in Tool::ALL {
            let Some(parameter) = t.existing_type_parameter() else {
                continue;
            };
            assert_eq!(
                t.definition().parameters_schema["properties"][parameter]["type"],
                json!("string"),
                "{} must declare '{parameter}' as a string parameter",
                t.name()
            );
        }
    }

    // -- Tool::held_node_id_parameter --

    #[test]
    fn only_update_node_is_held_by_its_nodes_type() {
        let held: Vec<(&str, &str)> = Tool::ALL
            .iter()
            .filter_map(|t| t.held_node_id_parameter().map(|p| (t.name(), p)))
            .collect();
        assert_eq!(held, [("update_node", "id")]);
        assert_eq!(held_node_id_parameter_tool("update_node"), Some("id"));
        assert_eq!(held_node_id_parameter_tool("delete_node"), None);
        assert_eq!(held_node_id_parameter_tool("not_a_real_tool"), None);
    }

    /// The parameter must be one the tool declares, as a string: dispatch
    /// would otherwise look up an argument the model was never asked for.
    #[test]
    fn every_held_node_id_parameter_is_a_declared_string_parameter() {
        for t in Tool::ALL {
            let Some(parameter) = t.held_node_id_parameter() else {
                continue;
            };
            assert_eq!(
                t.definition().parameters_schema["properties"][parameter]["type"],
                json!("string"),
                "{} must declare '{parameter}' as a string parameter",
                t.name()
            );
        }
    }

    /// Every form the executor accepts for the id resolves to the node the
    /// executor will change. A check that read only `id` would be bypassed by
    /// `node_id`.
    #[test]
    fn held_node_id_reads_the_id_as_the_executor_does() {
        for args in [
            json!({"id": "n-1", "content": "x"}),
            json!({"node_id": "n-1", "content": "x"}),
            json!({"id": "nodespace://n-1", "content": "x"}),
            json!({"node_id": "nodespace://n-1", "content": "x"}),
        ] {
            let executor_reads: AgentUpdateNodeParams =
                serde_json::from_value(args.clone()).expect("the executor accepts this form");
            assert_eq!(
                held_node_id("update_node", &args),
                Some(node_id_arg(&executor_reads.id)),
                "{args}"
            );
            assert_eq!(
                held_node_id("update_node", &args).as_deref(),
                Some("n-1"),
                "{args}"
            );
        }
    }

    /// A padded or prose-decorated id resolves to the same node the executor
    /// changes, so the hold cannot be skipped by a lookup that misses it.
    #[test]
    fn held_node_id_reads_padded_and_prose_ids_as_the_executor_does() {
        let uuid = "409f9787-1c6e-4f0a-9d63-2b7f1d0a5c11";
        for written in [
            format!(" {uuid} "),
            format!("Plan the offsite task ID ({uuid})"),
            format!("nodespace://{uuid}"),
        ] {
            let args = json!({"id": written, "content": "x"});
            assert_eq!(
                held_node_id("update_node", &args).as_deref(),
                Some(uuid),
                "{written}"
            );
        }
    }

    #[test]
    fn held_node_id_is_none_without_a_usable_id_or_for_another_tool() {
        assert_eq!(held_node_id("update_node", &json!({"content": "x"})), None);
        assert_eq!(held_node_id("update_node", &json!({"id": 7})), None);
        assert_eq!(held_node_id("update_node", &json!({"id": "  "})), None);
        assert_eq!(
            held_node_id("update_node", &json!({"id": "nodespace://"})),
            None
        );
        // Tools the hold does not cover, though they take an id.
        assert_eq!(held_node_id("delete_node", &json!({"id": "n-1"})), None);
        assert_eq!(held_node_id("get_node", &json!({"id": "n-1"})), None);
        assert_eq!(held_node_id("not_a_real_tool", &json!({"id": "n-1"})), None);
    }

    #[test]
    fn off_menu_node_type_is_membership_in_the_offered_set() {
        let offered = vec!["invoice".to_string(), "retainer_invoice".to_string()];
        assert_eq!(
            off_menu_node_type(Some("company"), &offered),
            Some("company")
        );
        assert_eq!(off_menu_node_type(Some("invoice"), &offered), None);
        // A subtype of a linked type is in the set already.
        assert_eq!(off_menu_node_type(Some("retainer_invoice"), &offered), None);
        // A node that could not be found is not refused for its type.
        assert_eq!(off_menu_node_type(None, &offered), None);
    }

    #[tokio::test]
    async fn node_type_is_the_stored_type_of_an_existing_node_and_none_for_a_missing_one() {
        use nodespace_core::db::SqliteStore;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let mut store: Arc<SqliteStore> =
            Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let ns = Arc::new(NodeService::new(&mut store).await.unwrap());
        let executor = GraphToolExecutor {
            node_service: Some(ns),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };
        let created = executor
            .execute(
                "create_node",
                json!({"node_type": "task", "content": "File the report"}),
            )
            .await
            .expect("the task is created");
        let uri = created.result["id"].as_str().expect("id").to_string();

        assert_eq!(
            executor.node_type(&uri).await.unwrap().as_deref(),
            Some("task")
        );
        assert_eq!(
            executor
                .node_type(strip_node_uri(&uri))
                .await
                .unwrap()
                .as_deref(),
            Some("task")
        );
        assert_eq!(
            executor
                .node_type("00000000-0000-4000-8000-000000000000")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn node_type_is_none_without_a_node_service() {
        assert_eq!(test_executor().node_type("n-1").await.unwrap(), None);
    }

    /// `held_node_id` reads one id from a call that carries two, or reads the
    /// alias when `id` is not a string. The check is still sound, because the
    /// executor refuses each of those calls and changes nothing. A params
    /// struct that started accepting one would need the check to follow.
    #[test]
    fn the_executor_refuses_a_call_whose_id_forms_disagree() {
        for args in [
            json!({"id": "n-1", "node_id": "c-1", "content": "x"}),
            json!({"id": 7, "node_id": "c-1", "content": "x"}),
        ] {
            assert!(
                serde_json::from_value::<AgentUpdateNodeParams>(args.clone()).is_err(),
                "{args} must not be accepted"
            );
        }
    }

    #[test]
    fn existing_type_parameter_tool_resolves_by_wire_name() {
        assert_eq!(
            existing_type_parameter_tool("update_schema"),
            Some("schema_id")
        );
        assert_eq!(existing_type_parameter_tool("create_schema"), None);
        assert_eq!(existing_type_parameter_tool("update_node"), None);
        assert_eq!(existing_type_parameter_tool("not_a_real_tool"), None);
    }

    #[test]
    fn with_offered_types_sets_the_enum_and_keeps_the_parameter_required() {
        let offered = vec!["invoice".to_string(), "retainer_invoice".to_string()];
        let held = with_offered_types(def_create_node(), &offered);
        let node_type = &held.parameters_schema["properties"]["node_type"];

        assert_eq!(node_type["enum"], json!(offered));
        assert_eq!(node_type["type"], json!("string"));
        assert_eq!(
            held.parameters_schema["required"],
            def_create_node().parameters_schema["required"]
        );
    }

    /// The static descriptions name types the set may exclude and point at a
    /// block that can list more than it. A held parameter says only what the
    /// `enum` says, and keeps "omit" where omitting is allowed.
    #[test]
    fn a_held_parameters_description_agrees_with_its_enum() {
        let offered = vec!["invoice".to_string()];
        let description = |tool: Tool| {
            let held = with_offered_types(tool.definition(), &offered);
            let parameter = tool.existing_type_parameter().unwrap();
            held.parameters_schema["properties"][parameter]["description"]
                .as_str()
                .unwrap()
                .to_string()
        };

        for tool in Tool::ALL
            .iter()
            .filter(|t| t.existing_type_parameter().is_some())
        {
            let text = description(*tool);
            for excluded in ["'text'", "'task'", "'ticket'", "'adr'", "EXISTING SCHEMAS"] {
                assert!(
                    !text.contains(excluded),
                    "{}: a held parameter must not name {excluded}: {text}",
                    tool.name()
                );
            }
            assert!(text.contains("one of these type ids"), "{text}");
            // Each says what its parameter is for, not the generic fallback.
            assert!(
                !text.starts_with("The type:"),
                "{}: no role for its held parameter: {text}",
                tool.name()
            );
            // Only `search_nodes` may leave its type out.
            assert_eq!(
                text.contains("Omit"),
                matches!(tool, Tool::SearchNodes),
                "{}: {text}",
                tool.name()
            );
        }
    }

    #[test]
    fn only_search_nodes_leaves_its_existing_type_parameter_optional() {
        for tool in Tool::ALL {
            let required = existing_type_parameter_is_required(&tool.definition());
            let expected = matches!(
                tool,
                Tool::CreateNode | Tool::ResolveQuery | Tool::UpdateSchema
            );
            assert_eq!(required, expected, "{}", tool.name());
        }
    }

    #[test]
    fn with_offered_types_leaves_a_tool_that_names_no_existing_type() {
        let offered = vec!["invoice".to_string()];
        for def in [def_create_schema(), def_update_node(), def_get_node()] {
            let held = with_offered_types(def.clone(), &offered);
            assert_eq!(
                held.parameters_schema, def.parameters_schema,
                "{}",
                def.name
            );
        }
    }

    #[test]
    fn a_display_name_resolves_only_to_exactly_one_offered_type() {
        let offered = vec!["feature_spec".to_string(), "invoice".to_string()];
        let resolve = |tool: &str, args: Value| {
            resolve_display_name(tool, &args, &offered).map(|(p, id)| (p, id.to_string()))
        };
        assert_eq!(
            resolve("create_node", json!({"node_type": "feature spec"})),
            Some(("node_type", "feature_spec".to_string()))
        );
        // An exact id, no match, and a tool with no type parameter are left alone.
        assert_eq!(
            resolve("create_node", json!({"node_type": "invoice"})),
            None
        );
        assert_eq!(resolve("create_node", json!({"node_type": "album"})), None);
        assert_eq!(resolve("create_node", json!({"node_type": " "})), None);
        assert_eq!(
            resolve("get_node", json!({"node_type": "feature spec"})),
            None
        );

        // Two offered ids that normalize alike: the name is ambiguous.
        let ambiguous = vec!["feature_spec".to_string(), "feature-spec".to_string()];
        assert_eq!(
            resolve_display_name(
                "create_node",
                &json!({"node_type": "feature spec"}),
                &ambiguous
            ),
            None
        );
    }

    #[test]
    fn off_menu_type_names_the_type_a_call_may_not_use() {
        let offered = vec!["invoice".to_string(), "retainer_invoice".to_string()];
        let off =
            |tool: &str, args: Value| off_menu_type(tool, &args, &offered).map(str::to_string);

        // Each tool's own type parameter is the one read.
        assert_eq!(
            off("create_node", json!({"node_type": "album"})),
            Some("album".to_string())
        );
        assert_eq!(
            off("search_nodes", json!({"query": "", "node_type": "schema"})),
            Some("schema".to_string())
        );
        assert_eq!(
            off(
                "resolve_query",
                json!({"request": "x", "node_type": "album"})
            ),
            Some("album".to_string())
        );
        assert_eq!(
            off("update_schema", json!({"schema_id": "album"})),
            Some("album".to_string())
        );

        // An id is matched exactly: the model is told to copy it.
        assert_eq!(
            off("create_node", json!({"node_type": "Invoice"})),
            Some("Invoice".to_string())
        );

        // On the menu.
        assert_eq!(off("create_node", json!({"node_type": "invoice"})), None);
        assert_eq!(
            off("update_schema", json!({"schema_id": "retainer_invoice"})),
            None
        );
    }

    #[test]
    fn a_call_naming_no_type_is_not_off_menu() {
        let offered = vec!["invoice".to_string()];
        // An optional parameter left out, a blank one, and a non-string are
        // the tool's own to handle.
        assert_eq!(
            off_menu_type("search_nodes", &json!({"query": "x"}), &offered),
            None
        );
        assert_eq!(
            off_menu_type("create_node", &json!({"node_type": "  "}), &offered),
            None
        );
        assert_eq!(
            off_menu_type("create_node", &json!({"node_type": 7}), &offered),
            None
        );
        // `update_schema` is read by `schema_id`, not by a stray `node_type`.
        assert_eq!(
            off_menu_type(
                "update_schema",
                &json!({"schema_id": "invoice", "node_type": "album"}),
                &offered
            ),
            None
        );
        // Tools that name no existing type are never held to the set.
        assert_eq!(
            off_menu_type("create_schema", &json!({"name": "Album"}), &offered),
            None
        );
        assert_eq!(
            off_menu_type(
                "update_node",
                &json!({"id": "n", "node_type": "album"}),
                &offered
            ),
            None
        );
        assert_eq!(
            off_menu_type("get_node", &json!({"node_type": "album"}), &offered),
            None
        );
    }

    // -- Helper: test truncation --

    #[test]
    fn truncate_short_string() {
        assert_eq!(truncate("hello", 10), "hello");
    }

    #[test]
    fn truncate_exact_boundary() {
        let s = "abcde";
        assert_eq!(truncate(s, 5), "abcde");
    }

    #[test]
    fn truncate_long_string() {
        let s = "a".repeat(600);
        let result = truncate(&s, BODY_TRUNCATE_SUMMARY);
        assert!(result.ends_with("[truncated]"));
        assert!(result.len() <= BODY_TRUNCATE_SUMMARY + "[truncated]".len());
    }

    #[test]
    fn truncate_counts_characters_not_bytes() {
        let cjk = "漢".repeat(10);
        assert_eq!(truncate(&cjk, 10), cjk);
        assert_eq!(truncate(&cjk, 4), format!("{}[truncated]", "漢".repeat(4)));
        assert_eq!(truncate("abc", 0), "[truncated]");
    }

    #[test]
    fn truncate_multibyte() {
        // Ensure we don't split a multi-byte character
        let s = "Hello \u{1F600} world"; // emoji is 4 bytes
        let result = truncate(s, 8);
        assert!(result.ends_with("[truncated]"));
        // Should not panic
    }

    // -- Serde param parsing --

    /// A search result names what kind of node it is. The ops layer's wire
    /// shape is camelCase (`nodeType`); reading any other key reports every
    /// result's type as the empty string.
    #[test]
    fn a_semantic_result_carries_the_nodes_type() {
        let row = semantic_result_summary(
            &json!({
                "id": "abc",
                "title": "Retry policy",
                "nodeType": "text",
                "similarity": 0.8,
                "content": "Retries back off.",
            }),
            None,
        );
        assert_eq!(row["type"], "text");
        assert_eq!(row["id"], "nodespace://abc");
        assert_eq!(row["score"], 0.8);
        assert!(
            row.get("markdown").is_none(),
            "absent unless the ops layer sent it"
        );
    }

    /// Research & Search tells the model how much of a document a result
    /// carries. That number is this module's truncation limit, so the two are
    /// held together here: a changed limit fails until the guidance says so.
    #[test]
    fn research_guidance_states_the_real_markdown_cut() {
        let guidance = crate::skill_pipeline::seed_skill_nodes()
            .into_iter()
            .find(|t| t.title == "Research & Search")
            .expect("Research & Search must be seeded")
            .markdown_content;
        let thousands = BODY_TRUNCATE_FULL / 1000;
        let rest = BODY_TRUNCATE_FULL % 1000;
        let stated = format!("cut off after {thousands},{rest:03} characters");
        assert!(
            guidance.contains(&stated),
            "the guidance must state the limit search results are cut at ({stated})"
        );
    }

    #[test]
    fn a_semantic_result_carries_text_and_edges_when_the_ops_layer_sent_them() {
        let row = semantic_result_summary(
            &json!({
                "id": "abc",
                "nodeType": "text",
                "markdown": "# Retry policy\n\nRetries back off.",
                "edges": [{"type": "mentions", "to": "def"}],
            }),
            None,
        );
        assert_eq!(row["markdown"], "# Retry policy\n\nRetries back off.");
        assert_eq!(row["edges"][0]["to"], "def");
    }

    /// A record's text is its title, so a result that carries the text carries
    /// the record's set fields beside it.
    #[test]
    fn a_semantic_result_with_text_carries_the_records_set_fields() {
        let stored = json!({
            "id": "abc",
            "nodeType": "customer-account",
            "content": "Northwind Trading",
            "markdown": "Northwind Trading",
        });
        let typed = json!({
            "id": "abc",
            "nodeType": "customer-account",
            "content": "Northwind Trading",
            "properties": { "signed_date": "2025-03-14" },
        });

        let row = semantic_result_summary(&stored, Some(&typed));
        assert_eq!(
            row["properties"],
            json!({ "signed_date": "2025-03-14" }),
            "{row}"
        );
    }

    /// Fields ride beside the text, not on every row: a result with no text is
    /// one the model fetches, and the fetch returns them.
    #[test]
    fn a_semantic_result_without_text_or_set_fields_carries_no_properties() {
        let typed_record = json!({
            "id": "abc",
            "nodeType": "customer-account",
            "properties": { "signed_date": "2025-03-14" },
        });
        let snippet_only = semantic_result_summary(
            &json!({ "id": "abc", "nodeType": "customer-account", "content": "Northwind Trading" }),
            Some(&typed_record),
        );
        assert!(snippet_only.get("properties").is_none(), "{snippet_only}");

        let document = semantic_result_summary(
            &json!({ "id": "def", "nodeType": "text", "markdown": "Retries back off." }),
            Some(&json!({ "id": "def", "nodeType": "text", "properties": {} })),
        );
        assert!(document.get("properties").is_none(), "{document}");
    }

    #[test]
    fn search_nodes_params_parses_required_field() {
        let args = json!({ "query": "hello" });
        let params: SearchNodesParams = serde_json::from_value(args).unwrap();
        assert_eq!(params.query, "hello");
    }

    #[test]
    fn search_nodes_params_missing_query_defaults_to_empty() {
        // A caller that resolved everything into `filters` (e.g. resolve_query)
        // should not have to remember to also echo back an empty `query`.
        let args = json!({});
        let params: SearchNodesParams = serde_json::from_value(args).unwrap();
        assert_eq!(params.query, "");
    }

    #[test]
    fn search_nodes_params_optional_limit() {
        let args = json!({ "query": "test", "limit": 20 });
        let params: SearchNodesParams = serde_json::from_value(args).unwrap();
        assert_eq!(params.limit, Some(20));

        let args_no_limit = json!({ "query": "test" });
        let params2: SearchNodesParams = serde_json::from_value(args_no_limit).unwrap();
        assert_eq!(params2.limit, None);
    }

    #[test]
    fn agent_get_node_params_accepts_id_alias() {
        let args = json!({ "id": "node-123" });
        let params: AgentGetNodeParams = serde_json::from_value(args).unwrap();
        assert_eq!(params.id, "node-123");
    }

    #[test]
    fn agent_update_node_params_accepts_id_and_content() {
        let args = json!({ "id": "node-456", "content": "New content" });
        let params: AgentUpdateNodeParams = serde_json::from_value(args).unwrap();
        assert_eq!(params.id, "node-456");
        assert_eq!(params.content, Some("New content".to_string()));
    }

    // -- Unknown-argument rejection (acceptance criterion) --
    //
    // Every agent-facing param struct reachable directly from a tool call must
    // reject an unknown key rather than silently drop it (the `coreValues`
    // incident: a misspelled key was dropped, and the failure surfaced two
    // layers away as an unrelated validation error). `AgentCreateNodeParams`
    // and `AgentUpdateNodeParams` are intentionally exempt — see their
    // doc comments — so they have no test here.

    #[test]
    fn search_nodes_params_rejects_unknown_field() {
        let args = json!({ "query": "hello", "qeury": "typo" });
        let err = serde_json::from_value::<SearchNodesParams>(args).unwrap_err();
        assert!(
            err.to_string().contains("qeury"),
            "expected error naming `qeury`, got: {err}"
        );
    }

    #[test]
    fn search_semantic_params_rejects_unknown_field() {
        let args = json!({ "query": "hello", "treshold": 0.5 });
        let err = serde_json::from_value::<SearchSemanticParams>(args).unwrap_err();
        assert!(
            err.to_string().contains("treshold"),
            "expected error naming `treshold`, got: {err}"
        );
    }

    #[test]
    fn agent_get_node_params_rejects_unknown_field() {
        let args = json!({ "id": "node-123", "formatt": "markdown" });
        let err = serde_json::from_value::<AgentGetNodeParams>(args).unwrap_err();
        assert!(
            err.to_string().contains("formatt"),
            "expected error naming `formatt`, got: {err}"
        );
    }

    #[test]
    fn create_relationship_params_rejects_unknown_field() {
        let args = json!({
            "from_id": "a",
            "to_id": "b",
            "relationship_type": "mentions",
            "relationshipType": "mentions"
        });
        let err = serde_json::from_value::<CreateRelationshipParams>(args).unwrap_err();
        assert!(
            err.to_string().contains("relationshipType"),
            "expected error naming `relationshipType`, got: {err}"
        );
    }

    /// The seeded skill guidance taught `relation_type` for three call
    /// sites while this struct required `relationship_type` -- a model
    /// that trusted the guidance it was shown got rejected outright. The
    /// guidance text is now corrected (see `skill_pipeline.rs`), but the
    /// alias stays as a defensive backstop, mirroring the existing
    /// `node_id`/`id` alias on `GetRelatedNodesParams` below for the
    /// analogous split.
    #[test]
    fn create_relationship_params_accepts_relation_type_alias() {
        let args = json!({
            "from_id": "a",
            "to_id": "b",
            "relation_type": "mentions",
        });
        let params: CreateRelationshipParams = serde_json::from_value(args)
            .expect("relation_type must deserialize via the relationship_type alias");
        assert_eq!(params.relationship_type, "mentions");
    }

    #[test]
    fn get_related_nodes_params_rejects_unknown_field() {
        let args = json!({ "id": "node-123", "reltype": "mentions" });
        let err = serde_json::from_value::<GetRelatedNodesParams>(args).unwrap_err();
        assert!(
            err.to_string().contains("reltype"),
            "expected error naming `reltype`, got: {err}"
        );
    }

    /// Same backstop as `CreateRelationshipParams` above -- the
    /// TRAVERSING RELATIONSHIPS guidance also taught `relation_type`.
    #[test]
    fn get_related_nodes_params_accepts_relation_type_alias() {
        let args = json!({ "id": "node-123", "relation_type": "mentions" });
        let params: GetRelatedNodesParams = serde_json::from_value(args)
            .expect("relation_type must deserialize via the relationship_type alias");
        assert_eq!(params.relationship_type.as_deref(), Some("mentions"));
    }

    #[test]
    fn resolve_query_params_rejects_unknown_field() {
        let args = json!({ "request": "mark it done", "node_type": "task", "nodeType": "task" });
        let err = serde_json::from_value::<ResolveQueryParams>(args).unwrap_err();
        assert!(
            err.to_string().contains("nodeType"),
            "expected error naming `nodeType`, got: {err}"
        );
    }

    #[test]
    fn search_skills_params_rejects_unknown_field() {
        let args = json!({ "query": "invoices", "top_k": 3 });
        let err = serde_json::from_value::<SearchSkillsParams>(args).unwrap_err();
        assert!(
            err.to_string().contains("top_k"),
            "expected error naming `top_k`, got: {err}"
        );
    }

    #[test]
    fn update_task_status_params_rejects_unknown_field() {
        let args = json!({ "id": "task-1", "status": "done", "state": "done" });
        let err = serde_json::from_value::<UpdateTaskStatusParams>(args).unwrap_err();
        assert!(
            err.to_string().contains("state"),
            "expected error naming `state`, got: {err}"
        );
    }

    #[test]
    fn delete_node_params_rejects_unknown_field() {
        let args = json!({ "id": "node-123", "hard_delete": true });
        let err = serde_json::from_value::<DeleteNodeParams>(args).unwrap_err();
        assert!(
            err.to_string().contains("hard_delete"),
            "expected error naming `hard_delete`, got: {err}"
        );
    }

    #[test]
    fn create_nodes_from_markdown_params_rejects_unknown_field() {
        use nodespace_core::markdown::CreateNodesFromMarkdownParams;

        let args = json!({ "markdown_content": "# Title", "syncImport": true });
        let err = serde_json::from_value::<CreateNodesFromMarkdownParams>(args).unwrap_err();
        assert!(
            err.to_string().contains("syncImport"),
            "expected error naming `syncImport`, got: {err}"
        );
    }

    // -- Tool definitions --

    #[test]
    fn all_definitions_have_unique_names() {
        let defs = all_tool_definitions();
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        let unique: std::collections::HashSet<&str> = names.iter().copied().collect();
        assert_eq!(names.len(), unique.len(), "Duplicate tool names found");
    }

    #[test]
    fn definitions_count() {
        // Derived from the registry: one definition per `Tool::ALL` entry.
        assert_eq!(all_tool_definitions().len(), Tool::ALL.len());
        assert_eq!(all_tool_definitions().len(), 33);
    }

    #[test]
    fn route_clarify_is_registered_and_named_like_stage1s() {
        assert_eq!(
            Tool::RouteClarify.name(),
            crate::local_agent::routing::ROUTE_CLARIFY_TOOL
        );
        assert_eq!(
            Tool::from_name(crate::local_agent::routing::ROUTE_CLARIFY_TOOL),
            Some(Tool::RouteClarify)
        );
        assert!(!Tool::RouteClarify.is_write());
        assert!(!Tool::RouteClarify.requires_routed_guidance());
    }

    #[test]
    fn removing_user_data_is_a_strict_subset_of_writing() {
        // Routing gates hardest on the tools that cannot be walked back, so
        // this classification must never widen past the writes — a read that
        // claimed to remove data would raise the strictest bar over a search.
        for tool in Tool::ALL {
            if tool.removes_user_data() {
                assert!(
                    tool.is_write(),
                    "{} removes user data but is not classified as a write",
                    tool.name()
                );
            }
        }

        let destructive: Vec<&str> = Tool::ALL
            .iter()
            .filter(|t| t.removes_user_data())
            .map(|t| t.name())
            .collect();
        // Pinned deliberately rather than asserted loosely: adding a second
        // destructive tool should make an author confirm the routing bar is
        // what they want for it, not slip in silently. merge_conflict joins
        // delete_node here because it archives the loser node — the same
        // "gone from under the user" shape, reached via a different verb.
        // delete_comment joins them because it removes what a person wrote,
        // with the replies under it, and is held for confirmation as
        // delete_node is.
        assert_eq!(
            destructive,
            vec!["delete_node", "merge_conflict", "delete_comment"]
        );
    }

    #[test]
    fn an_enum_field_sent_without_values_becomes_a_text_field() {
        let mut args = json!({
            "name": "planning cycle",
            "fields": [
                {"name": "status", "friendlyName": "status", "type": "enum"},
                {"name": "phase", "type": "enum", "coreValues": []},
                {"name": "stage", "type": "enum", "coreValues": [{"value": "open", "label": "Open"}]},
                {"name": "owner", "type": "text"},
            ],
        });
        let changed = enum_fields_without_values_as_text(&mut args, "fields");
        assert_eq!(changed, ["status", "phase"]);
        assert_eq!(args["fields"][0]["type"], "text");
        assert_eq!(args["fields"][0]["friendlyName"], "status");
        assert_eq!(args["fields"][1]["type"], "text");
        assert!(
            args["fields"][1].get("coreValues").is_none(),
            "a text field carries no value list"
        );
        assert_eq!(
            args["fields"][2]["type"], "enum",
            "an enum with values is left alone"
        );
        assert_eq!(args["fields"][3]["type"], "text");
    }

    #[test]
    fn an_enum_field_with_any_other_value_list_is_left_for_the_handler() {
        let mut args = json!({
            "fields": [
                // Valid to the stored schema: its values are user values.
                {"name": "stage", "type": "enum", "userValues": [{"value": "open", "label": "Open"}]},
                // Malformed: the handler names the key in its own error.
                {"name": "state", "type": "enum", "coreValues": "open, closed"},
                {"name": "phase", "type": "enum", "coreValues": [], "userValues": "open"},
                // Empty under both keys, or null: no values.
                {"name": "status", "type": "enum", "coreValues": null, "userValues": []},
            ],
        });
        let before = args.clone();
        let changed = enum_fields_without_values_as_text(&mut args, "fields");
        assert_eq!(changed, ["status"]);
        for unchanged in 0..3 {
            assert_eq!(args["fields"][unchanged], before["fields"][unchanged]);
        }
        assert_eq!(args["fields"][3], json!({"name": "status", "type": "text"}));
    }

    #[test]
    fn arguments_without_a_field_list_are_left_as_they_are() {
        for mut args in [
            json!({"name": "x"}),
            json!({"fields": "status"}),
            json!(null),
        ] {
            let before = args.clone();
            assert!(enum_fields_without_values_as_text(&mut args, "fields").is_empty());
            assert_eq!(args, before);
        }
    }

    #[test]
    fn the_result_names_each_field_created_as_text_and_nothing_otherwise() {
        let result = json!({"schemaId": "planning-cycle"});
        assert_eq!(with_created_as_text_note(result.clone(), &[]), result);
        let noted = with_created_as_text_note(result, &["status".to_string()]);
        assert_eq!(
            noted["notes"],
            json!(["Field 'status' was sent as an enum with no values, so it is a text field."])
        );
    }

    /// The request the tool used to refuse: an enum field with no values. The
    /// type is created, the field is text, and the result says so.
    #[tokio::test]
    async fn create_schema_with_a_valueless_enum_field_creates_the_type() {
        use nodespace_core::db::SqliteStore;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let mut store: Arc<SqliteStore> = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let node_service = Arc::new(NodeService::new(&mut store).await.unwrap());
        let executor = GraphToolExecutor {
            node_service: Some(node_service.clone()),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };
        let result = executor
            .execute(
                "create_schema",
                json!({
                    "name": "planning cycle",
                    "fields": [{"name": "status", "friendlyName": "status", "type": "enum"}],
                    "relationships": [],
                }),
            )
            .await
            .expect("create_schema must run");
        assert!(!result.is_error, "got: {}", result.result);
        assert_eq!(result.result["fields"][0]["type"], "text");
        assert!(result.result["notes"][0]
            .as_str()
            .is_some_and(|note| note.contains("'status'")));
        assert!(
            node_service
                .get_schema_node("planning-cycle")
                .await
                .unwrap()
                .is_some(),
            "the type must exist after the call"
        );
    }

    #[test]
    fn an_unregistered_tool_name_does_not_count_as_removing_user_data() {
        // The asymmetry with `is_write_tool`'s unknown handling is deliberate
        // and load-bearing — see `removes_user_data_tool`'s doc comment.
        assert!(!removes_user_data_tool("some_external_tool"));
        assert!(removes_user_data_tool("delete_node"));
    }

    #[test]
    fn entity_resolving_tools_are_a_strict_subset_of_reads() {
        // A tool that surfaces a concrete node must itself be a read — the
        // cross-turn duplicate guard already refuses to let a write repeat, so
        // a write masquerading as entity-resolving would double-count the same
        // node in two unrelated mechanisms.
        for tool in Tool::ALL {
            if tool.resolves_entities() {
                assert!(
                    !tool.is_write(),
                    "{} resolves entities but is classified as a write",
                    tool.name()
                );
            }
        }

        let resolving: Vec<&str> = Tool::ALL
            .iter()
            .filter(|t| t.resolves_entities())
            .map(|t| t.name())
            .collect();
        // Pinned deliberately, same reasoning as the destructive-tools pin
        // above: a future read tool should make its author confirm whether it
        // belongs here, not silently inherit or miss the classification.
        assert_eq!(
            resolving,
            vec![
                "search_nodes",
                "resolve_query",
                "search_semantic",
                "get_node",
                "get_related_nodes",
                "run_query",
                "get_node_context",
            ]
        );
    }

    #[test]
    fn skill_search_and_route_clarify_do_not_resolve_entities() {
        // Reads, but neither returns a graph node: skill search returns skill
        // definitions, and route_clarify returns a question back to the user.
        assert!(!resolves_entities_tool("search_skills"));
        assert!(!resolves_entities_tool(
            crate::local_agent::routing::ROUTE_CLARIFY_TOOL
        ));
    }

    #[test]
    fn an_unregistered_tool_name_does_not_resolve_entities() {
        // Same fail-open direction as `is_write_tool`: an unknown tool is
        // treated as evidence of neither a write nor a resolved entity.
        assert!(!resolves_entities_tool("some_external_tool"));
        assert!(resolves_entities_tool("get_node"));
    }

    #[test]
    fn route_clarify_schema_requires_question_and_options_with_id_and_label() {
        let def = def_route_clarify();
        let schema = &def.parameters_schema;
        assert_eq!(schema["required"], json!(["question", "options"]));
        assert_eq!(schema["properties"]["question"]["type"], "string");
        let item = &schema["properties"]["options"]["items"];
        assert_eq!(item["required"], json!(["id", "label"]));
        assert_eq!(item["properties"]["id"]["type"], "string");
        assert_eq!(item["properties"]["label"]["type"], "string");
    }

    #[test]
    fn parse_route_clarify_args_reads_question_and_options() {
        let (question, options) = parse_route_clarify_args(&json!({
            "question": "Which ticket?",
            "options": [
                {"id": "1", "label": "First"},
                {"id": "2", "label": "Second"},
            ]
        }))
        .expect("well-formed args must parse");
        assert_eq!(question, "Which ticket?");
        assert_eq!(options.len(), 2);
        assert_eq!(options[0].id, "1");
        assert_eq!(options[0].label, "First");
    }

    #[test]
    fn parse_route_clarify_args_trims_and_rejects_a_blank_question() {
        assert!(parse_route_clarify_args(&json!({
            "question": "   ",
            "options": []
        }))
        .is_none());
    }

    #[test]
    fn parse_route_clarify_args_rejects_missing_question() {
        assert!(parse_route_clarify_args(&json!({ "options": [] })).is_none());
    }

    #[test]
    fn parse_route_clarify_args_rejects_an_option_missing_id_or_label() {
        assert!(parse_route_clarify_args(&json!({
            "question": "Which one?",
            "options": [{"label": "First"}]
        }))
        .is_none());
    }

    #[test]
    fn parse_route_clarify_args_rejects_unknown_top_level_fields() {
        // deny_unknown_fields: a model inventing an extra key must not
        // silently succeed on the fields it recognises.
        assert!(parse_route_clarify_args(&json!({
            "question": "Which one?",
            "options": [],
            "extra": "field"
        }))
        .is_none());
    }

    #[tokio::test]
    async fn exec_route_clarify_direct_dispatch_acknowledges_well_formed_args() {
        let executor = test_executor();
        let result = executor
            .execute(
                "route_clarify",
                json!({
                    "question": "Which ticket?",
                    "options": [{"id": "1", "label": "First"}]
                }),
            )
            .await
            .expect("well-formed direct dispatch must succeed");
        assert!(!result.is_error);
        assert_eq!(result.result["question"], "Which ticket?");
    }

    #[tokio::test]
    async fn exec_route_clarify_direct_dispatch_reports_invalid_arguments_on_blank_question() {
        let executor = test_executor();
        let result = executor
            .execute("route_clarify", json!({ "question": "", "options": [] }))
            .await;
        assert!(matches!(result, Err(ToolError::InvalidArguments { .. })));
    }

    /// `node_type` argument-shape guidance (copy the id exactly from EXISTING
    /// SCHEMAS, never paraphrase/guess) moved here from resident prose per
    /// ADR-064 rule 1 (tool schemas own argument shape). `update_node` has no
    /// `node_type` parameter — it addresses by `id` — so it is intentionally
    /// excluded.
    #[test]
    fn node_type_params_bind_to_existing_schemas() {
        for tool in [Tool::SearchNodes, Tool::CreateNode, Tool::ResolveQuery] {
            let def = tool.definition();
            let node_type_desc = def.parameters_schema["properties"]["node_type"]["description"]
                .as_str()
                .unwrap_or_else(|| panic!("{} must have a node_type parameter", tool.name()));
            assert!(
                node_type_desc.contains("EXISTING SCHEMAS")
                    && node_type_desc.to_lowercase().contains("copy"),
                "{}'s node_type description must instruct copying the id exactly from EXISTING SCHEMAS, got: {node_type_desc:?}",
                tool.name()
            );
        }
    }

    /// The markdown-shortcut rule (non-empty `markdown` field is the complete
    /// document — skip get_node/search_nodes) moved here from resident prose.
    #[test]
    fn search_semantic_description_covers_markdown_shortcut() {
        let desc = Tool::SearchSemantic.definition().description;
        assert!(
            desc.contains("markdown") && desc.contains("summarize"),
            "search_semantic description must instruct summarizing directly from a non-empty markdown field, got: {desc:?}"
        );
    }

    /// `relationship_type` should steer the model toward schema-defined
    /// relationship names before generic labels, and must not offer a name the
    /// validator rejects.
    ///
    /// The second half is the one that shipped broken: this test used
    /// to assert only the literal phrase "relevant schema", which the old
    /// description satisfied while also recommending `related_to` — a name
    /// `NodeService::create_relationship` refuses unless the source node's own
    /// schema declares it. Asserting a phrase let the contradiction through, so
    /// the checks below are on the description's SUBSTANCE: it must point at
    /// schema-declared names, and every generic label it names must actually be
    /// legal.
    #[test]
    fn create_relationship_type_prefers_schema_defined_names() {
        use nodespace_core::models::schema::{is_author_relationship, BUILTIN_RELATIONSHIP_NAMES};

        let def = Tool::CreateRelationship.definition();
        let desc = def.parameters_schema["properties"]["relationship_type"]["description"]
            .as_str()
            .unwrap()
            .to_string();
        // Asserts that the description states the CONSTRAINT — that a name
        // outside the legal set is refused — rather than that it contains some
        // particular noun. Three drafts of this check were weaker than they
        // looked, which is the whole reason this test is being rewritten:
        //   - `contains("relevant schema")` (the original) passed on the
        //     broken description that also recommended `related_to`;
        //   - `contains("schema") || contains("type")` was near-vacuous, since
        //     the parameter is itself named `relationship_type`;
        //   - `contains("declared")` looked precise but is satisfied by the
        //     trailing "when no declared relation fits" clause, so a
        //     description that DROPPED the requirement still passed —
        //     verified by mutation.
        // "rejected" is the one word that has to survive: it is what tells the
        // model the set is closed, and no other clause supplies it.
        assert!(
            desc.contains("rejected"),
            "relationship_type description must state that a name outside the legal set is \
             REJECTED — without it the model has no signal the set is closed, got: {desc:?}"
        );
        // The author links are built in but only core writes them: offering
        // one would invite a create that is always refused.
        for name in BUILTIN_RELATIONSHIP_NAMES {
            if is_author_relationship(name) {
                assert!(
                    !desc.contains(name),
                    "relationship_type description offers the author link {name:?}, which \
                     no caller may create, got: {desc:?}"
                );
                continue;
            }
            assert!(
                desc.contains(name),
                "relationship_type description must name the universal relationship {name:?} \
                 so the model has a legal fallback, got: {desc:?}"
            );
        }
        assert!(
            !desc.contains("related_to"),
            "relationship_type description offers 'related_to', which the validator \
             rejects unless the source node's schema declares it, got: {desc:?}"
        );
    }

    // -- Tool registry invariants --

    #[test]
    fn registry_names_are_unique_and_round_trip() {
        let mut seen = std::collections::HashSet::new();
        for &tool in Tool::ALL {
            assert!(
                seen.insert(tool.name()),
                "duplicate tool name in registry: {}",
                tool.name()
            );
            assert_eq!(
                Tool::from_name(tool.name()),
                Some(tool),
                "from_name must round-trip {}",
                tool.name()
            );
        }
    }

    #[test]
    fn registry_from_name_rejects_unknown() {
        assert_eq!(Tool::from_name("definitely_not_a_tool"), None);
        assert_eq!(Tool::from_name(""), None);
    }

    #[test]
    fn registry_definition_name_matches_variant_name() {
        // The schema body (`def_*`) and the registry name must agree, so the
        // model-facing definition and the dispatch name can never diverge.
        for &tool in Tool::ALL {
            assert_eq!(
                tool.definition().name,
                tool.name(),
                "definition name disagrees with registry name for {:?}",
                tool
            );
        }
    }

    #[test]
    fn each_definition_has_required_fields() {
        for def in all_tool_definitions() {
            assert!(!def.name.is_empty(), "Tool name must not be empty");
            assert!(
                !def.description.is_empty(),
                "Tool {} description must not be empty",
                def.name
            );
            assert!(
                def.parameters_schema.is_object(),
                "Tool {} schema must be an object",
                def.name
            );
            assert!(
                def.parameters_schema.get("type").is_some(),
                "Tool {} schema must have a type",
                def.name
            );
        }
    }

    #[test]
    fn search_nodes_schema_does_not_require_query() {
        // query defaults to "" (skip title filter) so a filters-only call
        // (e.g. following resolve_query's output) is valid without it.
        let def = def_search_nodes();
        let required = def.parameters_schema["required"]
            .as_array()
            .expect("required must be array");
        assert!(!required.contains(&json!("query")));
    }

    #[test]
    fn search_nodes_schema_exposes_filters_and_sorting() {
        // The collapsed query tool now owns property filtering: 'filters' and
        // 'sorting' are exposed alongside 'query'/'node_type' so a single tool
        // covers title lookup, type listing, AND structured property queries.
        let def = def_search_nodes();
        let props = def.parameters_schema["properties"]
            .as_object()
            .expect("properties must be object");
        assert!(props.contains_key("query"), "must expose query");
        assert!(props.contains_key("node_type"), "must expose node_type");
        assert!(props.contains_key("filters"), "must expose filters");
        assert!(props.contains_key("sorting"), "must expose sorting");
        assert!(props.contains_key("limit"), "must expose limit");
    }

    #[test]
    fn search_nodes_params_parses_node_type() {
        let args = json!({
            "query": "Review quarterly report",
            "node_type": "task",
        });
        let params: SearchNodesParams = serde_json::from_value(args).unwrap();
        assert_eq!(params.query, "Review quarterly report");
        assert_eq!(params.node_type, Some("task".to_string()));
    }

    #[test]
    fn search_nodes_params_empty_query_with_node_type() {
        let args = json!({ "query": "", "node_type": "task" });
        let params: SearchNodesParams = serde_json::from_value(args).unwrap();
        assert_eq!(params.query, "");
        assert_eq!(params.node_type, Some("task".to_string()));
    }

    #[test]
    fn search_nodes_params_no_node_type() {
        let args = json!({ "query": "hello" });
        let params: SearchNodesParams = serde_json::from_value(args).unwrap();
        assert_eq!(params.query, "hello");
        assert!(params.node_type.is_none());
    }

    // -- resolve_query tests --

    #[test]
    fn resolve_query_is_registered_in_tool_registry() {
        assert!(
            Tool::ALL.contains(&Tool::ResolveQuery),
            "resolve_query must be in the tool registry"
        );
        assert_eq!(Tool::ResolveQuery.name(), "resolve_query");
        assert_eq!(Tool::from_name("resolve_query"), Some(Tool::ResolveQuery));
    }

    #[test]
    fn resolve_query_schema_requires_request_and_node_type() {
        let def = def_resolve_query();
        assert_eq!(def.name, "resolve_query");
        let required = def.parameters_schema["required"]
            .as_array()
            .expect("required must be array");
        assert!(required.contains(&json!("request")));
        assert!(required.contains(&json!("node_type")));
    }

    #[test]
    fn resolve_query_params_parse() {
        let args = json!({
            "request": "Mark the $500 invoice as paid",
            "node_type": "invoice",
        });
        let params: ResolveQueryParams = serde_json::from_value(args).unwrap();
        assert_eq!(params.request, "Mark the $500 invoice as paid");
        assert_eq!(params.node_type, "invoice");
    }

    #[test]
    fn resolve_query_params_missing_node_type_fails() {
        let args = json!({ "request": "Mark the $500 invoice as paid" });
        let result: Result<ResolveQueryParams, _> = serde_json::from_value(args);
        assert!(result.is_err());
    }

    #[test]
    fn extract_json_object_finds_bare_object() {
        let text = r#"{"query": "invoice", "filters": []}"#;
        assert_eq!(
            extract_json_object(text),
            Some(r#"{"query": "invoice", "filters": []}"#)
        );
    }

    #[test]
    fn extract_json_object_skips_leading_prose() {
        let text = "Sure, here is the resolved query:\n```json\n{\"query\": \"invoice\", \"filters\": []}\n```";
        assert_eq!(
            extract_json_object(text),
            Some(r#"{"query": "invoice", "filters": []}"#)
        );
    }

    #[test]
    fn extract_json_object_handles_nested_braces_and_strings() {
        let text = r#"noise {"filters": [{"type": "property", "value": "a{b}c"}]} trailing"#;
        assert_eq!(
            extract_json_object(text),
            Some(r#"{"filters": [{"type": "property", "value": "a{b}c"}]}"#)
        );
    }

    #[test]
    fn extract_json_object_returns_none_with_no_braces() {
        assert_eq!(extract_json_object("no json here"), None);
    }

    // -- quote_bare_date_literals --

    /// The measured malformation, verbatim from the decomposition dump: an
    /// unquoted `YYYY-MM-DD` that makes the whole object unparseable.
    #[test]
    fn quote_bare_date_literals_repairs_the_measured_malformation() {
        let raw = r#"{"query": "", "filters": [{"type":"property","operator":"lt","property":"due_date","value":2026-08-19}]}"#;
        assert!(
            serde_json::from_str::<Value>(raw).is_err(),
            "fixture must be genuinely unparseable, or this test proves nothing"
        );

        let repaired = quote_bare_date_literals(raw);
        let parsed: Value =
            serde_json::from_str(&repaired).expect("repaired output must parse as JSON");
        assert_eq!(parsed["filters"][0]["value"], json!("2026-08-19"));
        assert_eq!(parsed["filters"][0]["operator"], json!("lt"));
    }

    /// Well-formed output is returned untouched, and without allocating — the
    /// common case must not pay for the repair.
    #[test]
    fn quote_bare_date_literals_leaves_quoted_dates_alone() {
        let raw = r#"{"query": "", "filters": [{"operator":"lt","property":"due_date","value":"2026-08-19"}]}"#;
        let repaired = quote_bare_date_literals(raw);
        assert!(
            matches!(repaired, Cow::Borrowed(_)),
            "already-valid input must not be rewritten or reallocated"
        );
        assert_eq!(repaired, raw);
    }

    /// A date inside a string value is part of the user's text, not a literal
    /// to repair. Quoting it again would corrupt the string.
    #[test]
    fn quote_bare_date_literals_ignores_dates_inside_strings() {
        let raw = r#"{"query": "invoices due 2026-08-19", "filters": []}"#;
        let repaired = quote_bare_date_literals(raw);
        assert!(matches!(repaired, Cow::Borrowed(_)));
        let parsed: Value = serde_json::from_str(&repaired).unwrap();
        assert_eq!(parsed["query"], json!("invoices due 2026-08-19"));
    }

    /// Several bare dates in one object — a range filter is the obvious way
    /// this arrives — must all be repaired, not just the first.
    #[test]
    fn quote_bare_date_literals_repairs_every_occurrence() {
        let raw = r#"{"filters":[{"operator":"gte","value":2026-01-01},{"operator":"lte","value":2026-12-31}]}"#;
        let parsed: Value = serde_json::from_str(&quote_bare_date_literals(raw)).unwrap();
        assert_eq!(parsed["filters"][0]["value"], json!("2026-01-01"));
        assert_eq!(parsed["filters"][1]["value"], json!("2026-12-31"));
    }

    /// Numbers that merely contain digits and dashes are not dates. A plain
    /// number must survive as a number — coercing it to a string would break
    /// the number-field filters that currently work.
    #[test]
    fn quote_bare_date_literals_leaves_plain_numbers_alone() {
        let raw =
            r#"{"filters":[{"property":"replacement_cost","operator":"equals","value":2400}]}"#;
        let repaired = quote_bare_date_literals(raw);
        assert!(matches!(repaired, Cow::Borrowed(_)));
        let parsed: Value = serde_json::from_str(&repaired).unwrap();
        assert_eq!(parsed["filters"][0]["value"], json!(2400));
    }

    /// The scan indexes bytes but slices `&str`, so a multi-byte codepoint
    /// anywhere in the payload must not land a slice boundary mid-character.
    /// It cannot: every byte of a multi-byte sequence is >= 0x80, so it never
    /// satisfies `is_ascii_digit()` and never becomes a slice index. Asserted
    /// rather than argued, because the failure mode is a panic on real user
    /// text — request strings reach this output by way of the model, and
    /// nothing upstream restricts them to ASCII.
    #[test]
    fn quote_bare_date_literals_is_utf8_safe_around_multibyte_text() {
        let raw =
            r#"{"query": "Rêve — 日本 🎉", "filters":[{"operator":"lt","value":2026-08-19}]}"#;
        let parsed: Value = serde_json::from_str(&quote_bare_date_literals(raw)).unwrap();
        assert_eq!(parsed["query"], json!("Rêve — 日本 🎉"));
        assert_eq!(parsed["filters"][0]["value"], json!("2026-08-19"));
    }

    /// A date at the very end of the input, with no trailing byte to inspect.
    /// The bounds check must treat "nothing follows" as acceptable rather than
    /// indexing past the end.
    #[test]
    fn quote_bare_date_literals_handles_date_at_end_of_input() {
        assert_eq!(quote_bare_date_literals("2026-08-19"), "\"2026-08-19\"");
        // One byte short of a full date must not panic or match.
        assert_eq!(quote_bare_date_literals("2026-08-1"), "2026-08-1");
    }

    /// An escaped quote inside a string must not be read as the string's end —
    /// otherwise the scanner falls out of string context early and would treat
    /// the remaining text as bare.
    #[test]
    fn quote_bare_date_literals_respects_escaped_quotes_in_strings() {
        let raw = r#"{"query": "he said \"2026-08-19\" loudly", "filters":[]}"#;
        let repaired = quote_bare_date_literals(raw);
        assert!(matches!(repaired, Cow::Borrowed(_)));
        let parsed: Value = serde_json::from_str(&repaired).unwrap();
        assert_eq!(parsed["query"], json!(r#"he said "2026-08-19" loudly"#));
    }

    /// A longer digit-dash run is not a `YYYY-MM-DD` this can honestly claim.
    /// Slicing the first ten characters out of it would invent a value.
    #[test]
    fn quote_bare_date_literals_declines_longer_digit_runs() {
        let raw = r#"{"value":2026-08-19-01}"#;
        assert!(matches!(quote_bare_date_literals(raw), Cow::Borrowed(_)));
        // Still unparseable — correctly left for the fallback to handle rather
        // than silently rewritten into a plausible-looking wrong value.
        assert!(serde_json::from_str::<Value>(&quote_bare_date_literals(raw)).is_err());
    }

    /// End-to-end fixture: real schema (via `handle_create_schema`), stub
    /// inference engine returning fixed JSON, exercising the full
    /// `exec_resolve_query` path — schema field lookup, prompt construction,
    /// nested `generate()` call, and JSON parsing into a tool result.
    ///
    /// What this suite does NOT cover: the decomposition prompt's actual
    /// accuracy against a real model — every test here wires `FixedJsonEngine`,
    /// which ignores the prompt entirely and returns a canned response. That
    /// means the NL→filter mapping described in `exec_resolve_query`'s prompt
    /// (mapping a dollar amount, a relative date, or a paraphrased identifier
    /// onto the right schema field) is unverified by `cargo test`. The one
    /// place a real model exercises this path today is
    /// `scripts/eval/fixtures/agent-matrix.ts` scenario 6, driven through the
    /// full `LocalAgentLoop` — but that's a single phrasing, run through the
    /// eval harness rather than `cargo test`/the merge gate. Closing this
    /// gap in-crate would mean standing up a real-model test fixture (model
    /// download/load, machine-load-sensitive timing) matching
    /// `ai_chat_send_to_idle_test.rs`'s pattern — deliberately not done here;
    /// this doc comment is the explicit acknowledgment rather than a silent
    /// gap.
    mod resolve_query_integration {
        use super::*;
        use nodespace_core::db::SqliteStore;
        use nodespace_core::schema::handle_create_schema;
        use nodespace_nlp_engine::{ChatModelSpec, InferenceUsage};
        use tempfile::TempDir;

        async fn make_test_service() -> (Arc<NodeService>, TempDir) {
            let tmp = TempDir::new().unwrap();
            let db_path = tmp.path().join("test.db");
            let mut store: Arc<SqliteStore> = Arc::new(SqliteStore::new(db_path).await.unwrap());
            let svc = Arc::new(NodeService::new(&mut store).await.unwrap());
            (svc, tmp)
        }

        /// Stub engine that ignores the prompt and always returns a fixed
        /// JSON string as a single `Token` chunk — verifies the plumbing
        /// (schema lookup → prompt → generate() → chunk collection → parse)
        /// without depending on a real model.
        struct FixedJsonEngine {
            response: String,
        }

        #[async_trait]
        impl ChatInferenceEngine for FixedJsonEngine {
            async fn generate(
                &self,
                _request: InferenceRequest,
                on_chunk: Box<dyn Fn(StreamingChunk) + Send>,
            ) -> Result<InferenceUsage, nodespace_nlp_engine::InferenceError> {
                on_chunk(StreamingChunk::Token {
                    text: self.response.clone(),
                });
                Ok(InferenceUsage {
                    prompt_tokens: 10,
                    completion_tokens: 10,
                })
            }

            async fn model_info(
                &self,
            ) -> Result<Option<ChatModelSpec>, nodespace_nlp_engine::InferenceError> {
                Ok(None)
            }

            async fn token_count(
                &self,
                text: &str,
            ) -> Result<u32, nodespace_nlp_engine::InferenceError> {
                Ok((text.len() as f32 / 4.0).ceil() as u32)
            }
        }

        /// Records the prompt it was handed, so a test can assert on what the
        /// model actually sees rather than on the tool's return value. The
        /// defect this guards is entirely in the prompt text: the tool still
        /// returns a well-formed result when the model guesses a wrong enum
        /// value — the filter just matches nothing.
        struct CapturingEngine {
            response: String,
            seen_prompt: Arc<std::sync::Mutex<String>>,
        }

        #[async_trait]
        impl ChatInferenceEngine for CapturingEngine {
            async fn generate(
                &self,
                request: InferenceRequest,
                on_chunk: Box<dyn Fn(StreamingChunk) + Send>,
            ) -> Result<InferenceUsage, nodespace_nlp_engine::InferenceError> {
                if let Some(m) = request.messages.first() {
                    *self.seen_prompt.lock().unwrap() = m.content.clone();
                }
                on_chunk(StreamingChunk::Token {
                    text: self.response.clone(),
                });
                Ok(InferenceUsage {
                    prompt_tokens: 10,
                    completion_tokens: 10,
                })
            }

            async fn model_info(
                &self,
            ) -> Result<Option<ChatModelSpec>, nodespace_nlp_engine::InferenceError> {
                Ok(None)
            }

            async fn token_count(
                &self,
                text: &str,
            ) -> Result<u32, nodespace_nlp_engine::InferenceError> {
                Ok((text.len() as f32 / 4.0).ceil() as u32)
            }
        }

        fn executor_with(ns: Arc<NodeService>, engine_response: &str) -> GraphToolExecutor {
            let engine: Arc<dyn ChatInferenceEngine> = Arc::new(FixedJsonEngine {
                response: engine_response.to_string(),
            });
            GraphToolExecutor {
                node_service: Some(ns),
                embedding_service: Arc::new(RwLock::new(None)),
                inference_engine: Some(engine),
                playbook_lifecycle: None,
            }
        }

        /// Creates an `invoice` node with the given typed properties via the
        /// real `create_node` tool path, so `resolve_query`'s internal search
        /// exercises the same storage/query round trip production does.
        async fn create_invoice(executor: &GraphToolExecutor, title: &str, properties: Value) {
            let result = executor
                .execute(
                    "create_node",
                    json!({
                        "content": title,
                        "node_type": "invoice",
                        "field_values": properties,
                    }),
                )
                .await
                .unwrap();
            assert!(!result.is_error, "fixture node creation failed: {result:?}");
        }

        /// The bare-date malformation, asserted end to end through the real
        /// `exec_resolve_query` rather than only against the repair helper.
        ///
        /// The distinction matters here more than usual. Before the fix this
        /// case did not fail loudly — the parse failed, the fallback swapped in
        /// an empty resolution, and the tool returned a perfectly well-formed
        /// `multiple_matches` listing every node of the type. So the regression
        /// this guards is not "an error appears", it is "the right node stops
        /// being found", and only an assertion on the resolved identity catches
        /// that. Asserting the helper alone would pass just as happily with the
        /// call site unwired.
        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_recovers_from_bare_unquoted_date_in_decomposition() {
            let (ns, _tmp) = make_test_service().await;
            handle_create_schema(
                &ns,
                json!({
                    "name": "Invoice",
                    "fields": [
                        {"name": "amount", "type": "number"},
                        {"name": "due_date", "type": "date"}
                    ]
                }),
            )
            .await
            .unwrap();

            // Exactly what the model emitted, 3/3 reps, for "show me the
            // overdue ones" — an unquoted YYYY-MM-DD.
            let executor = executor_with(
                ns,
                r#"{"query": "", "filters": [{"type":"property","operator":"lt","property":"due_date","value":2026-08-19}]}"#,
            );
            create_invoice(
                &executor,
                "Overdue invoice",
                json!({"amount": 1200, "due_date": "2026-08-01"}),
            )
            .await;
            create_invoice(
                &executor,
                "Future invoice",
                json!({"amount": 500, "due_date": "2026-09-04"}),
            )
            .await;

            let result = executor
                .execute(
                    "resolve_query",
                    json!({ "request": "show me the overdue ones", "node_type": "invoice" }),
                )
                .await
                .unwrap();

            assert_eq!(
                result.result["resolved"],
                json!(true),
                "the date filter must survive the unquoted literal and resolve to the one \
                 overdue invoice. Before the repair the whole decomposition failed to parse, \
                 the empty-resolution fallback listed both invoices, and this came back as \
                 multiple_matches — well-formed, and wrong. got {}",
                result.result
            );
            assert_eq!(
                result.result["title"],
                json!("Overdue invoice"),
                "resolved to the wrong node: {}",
                result.result
            );
        }

        /// The sub-prompt tells the model to map "a status word to an
        /// enum/status field". It can only do that if the legal values are in
        /// front of it: from a bare `status (enum)` it has to invent one, and an
        /// invented value produces a filter that matches nothing — which reads
        /// exactly like a request that legitimately had no match.
        ///
        /// Asserts on the prompt text rather than the tool's return value,
        /// because the return value is well-formed either way. That is what made
        /// this class of defect expensive to find the last time it appeared.
        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_prompt_carries_enum_values_for_status_fields() {
            let (ns, _tmp) = make_test_service().await;
            handle_create_schema(
                &ns,
                json!({
                    "name": "Equipment",
                    "fields": [
                        {"name": "replacement_cost", "type": "number", "required": true},
                        {
                            "name": "condition",
                            "type": "enum",
                            "coreValues": [
                                {"value": "checked_out", "label": "Checked out"},
                                {"value": "returned", "label": "Returned"}
                            ]
                        }
                    ]
                }),
            )
            .await
            .unwrap();

            let seen_prompt = Arc::new(std::sync::Mutex::new(String::new()));
            let engine: Arc<dyn ChatInferenceEngine> = Arc::new(CapturingEngine {
                response: r#"{"query": "", "filters": []}"#.to_string(),
                seen_prompt: Arc::clone(&seen_prompt),
            });
            let executor = GraphToolExecutor {
                node_service: Some(ns),
                embedding_service: Arc::new(RwLock::new(None)),
                inference_engine: Some(engine),
                playbook_lifecycle: None,
            };
            let _ = executor
                .execute(
                    "resolve_query",
                    json!({
                        "request": "the 2400 one came back",
                        "node_type": "equipment"
                    }),
                )
                .await;

            let prompt = seen_prompt.lock().unwrap().clone();
            assert!(
                prompt.contains("condition: enum {checked_out, returned}"),
                "the enum's legal values must reach the prompt the model resolves against, \
                 so \"came back\" can map to `returned` instead of being guessed; got:\n{prompt}"
            );
            // Non-enum fields keep rendering, and carry their type.
            assert!(prompt.contains("replacement_cost: number"));
            // ...but NOT their required-ness. `replacement_cost` is required in
            // this fixture, and this is a filter prompt: "required" is defined
            // to the model as "MUST be included in the properties map", a write
            // obligation. A model applying it here filters on a field the
            // request never mentioned, matching nothing — the same silent
            // failure, arrived at from the other direction.
            assert!(
                !prompt.contains("required"),
                "write-time obligations must not leak into a read/filter prompt; got:\n{prompt}"
            );
        }

        /// The decomposition prompt states the expected JSON encoding
        /// alongside each field's declared type, so the model is told *how*
        /// to encode a value it maps onto a field — not just what type the
        /// field is. This is the "cheaper to try first" fix: state the
        /// encoding in the prompt rather than adding another
        /// `coerce_filter_value_to_field_type` arm per newly-observed drift.
        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_prompt_states_json_encoding_per_field_type() {
            let (ns, _tmp) = make_test_service().await;
            handle_create_schema(
                &ns,
                json!({
                    "name": "Invoice",
                    "fields": [
                        {"name": "replacement_cost", "type": "number"},
                        {"name": "is_paid", "type": "boolean"},
                        {"name": "vendor_code", "type": "text"},
                        {
                            "name": "condition",
                            "type": "enum",
                            "coreValues": [
                                {"value": "checked_out", "label": "Checked out"},
                                {"value": "returned", "label": "Returned"}
                            ]
                        }
                    ]
                }),
            )
            .await
            .unwrap();

            let seen_prompt = Arc::new(std::sync::Mutex::new(String::new()));
            let engine: Arc<dyn ChatInferenceEngine> = Arc::new(CapturingEngine {
                response: r#"{"query": "", "filters": []}"#.to_string(),
                seen_prompt: Arc::clone(&seen_prompt),
            });
            let executor = GraphToolExecutor {
                node_service: Some(ns),
                embedding_service: Arc::new(RwLock::new(None)),
                inference_engine: Some(engine),
                playbook_lifecycle: None,
            };
            let _ = executor
                .execute(
                    "resolve_query",
                    json!({
                        "request": "the 2400 one came back",
                        "node_type": "invoice"
                    }),
                )
                .await;

            let prompt = seen_prompt.lock().unwrap().clone();
            assert!(
                prompt.contains("replacement_cost: number (JSON number, not string)"),
                "a number field must tell the model to emit a JSON number, not a \
                 quoted string, so a filter on it actually matches the stored \
                 value; got:\n{prompt}"
            );
            assert!(
                prompt.contains("is_paid: boolean (JSON boolean `true`/`false`, not string)"),
                "a boolean field must tell the model to emit a JSON boolean, not a \
                 quoted string; got:\n{prompt}"
            );
            assert!(
                prompt.contains("vendor_code: text (JSON string, even if the value looks numeric)"),
                "a text field must tell the model to keep numeric-looking values as \
                 JSON strings — the reverse-direction drift this guards against; got:\n{prompt}"
            );
            assert!(
                prompt.contains(
                    "condition: enum {checked_out, returned} (JSON string, even if the value looks numeric)"
                ),
                "an enum field gets the same string-encoding hint as text, after its \
                 legal-values list; got:\n{prompt}"
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_returns_resolved_node_on_unique_match() {
            let (ns, _tmp) = make_test_service().await;
            handle_create_schema(
                &ns,
                json!({
                    "name": "Invoice",
                    "fields": [
                        {"name": "amount", "type": "number"},
                        {"name": "status", "type": "text"}
                    ]
                }),
            )
            .await
            .unwrap();

            let engine_json = r#"{"query": "", "filters": [{"type":"property","operator":"equals","property":"amount","value":500}]}"#;
            let executor = executor_with(ns, engine_json);
            create_invoice(
                &executor,
                "Consulting invoice",
                json!({"amount": 500, "status": "open"}),
            )
            .await;

            let result = executor
                .execute(
                    "resolve_query",
                    json!({ "request": "Mark the $500 invoice as paid", "node_type": "invoice" }),
                )
                .await
                .unwrap();

            assert!(!result.is_error);
            assert_eq!(result.result["resolved"], json!(true));
            assert!(
                result.result["id"].as_str().is_some_and(|s| !s.is_empty()),
                "resolved result must carry a usable node id: {result:?}"
            );
            assert_eq!(result.result["properties"]["amount"], json!(500));
            // The old fragment shape must not leak back onto a resolved result —
            // regressing to it is exactly the bug this issue fixes.
            assert!(result.result.get("filters").is_none());
            assert!(result.result.get("query").is_none());
        }

        /// Regression test for the three phrasings measured in the issue: a
        /// request that identifies a node via an implicit property match
        /// (dollar amount) must resolve straight to the node, not to filters
        /// the model has to route itself.
        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_regression_dollar_amount_phrasing() {
            let (ns, _tmp) = make_test_service().await;
            handle_create_schema(
                &ns,
                json!({
                    "name": "Invoice",
                    "fields": [{"name": "amount", "type": "number"}]
                }),
            )
            .await
            .unwrap();

            let engine_json = r#"{"query": "", "filters": [{"type":"property","operator":"equals","property":"amount","value":500}]}"#;
            let executor = executor_with(ns, engine_json);
            create_invoice(&executor, "Invoice #1", json!({"amount": 500})).await;

            let result = executor
                .execute(
                    "resolve_query",
                    json!({ "request": "Mark the $500 invoice as paid", "node_type": "invoice" }),
                )
                .await
                .unwrap();

            assert_eq!(result.result["resolved"], json!(true));
        }

        /// Regression test for the relative-date phrasing ("due next Friday").
        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_regression_relative_date_phrasing() {
            let (ns, _tmp) = make_test_service().await;
            handle_create_schema(
                &ns,
                json!({
                    "name": "Invoice",
                    "fields": [{"name": "due_date", "type": "date"}]
                }),
            )
            .await
            .unwrap();

            let engine_json = r#"{"query": "", "filters": [{"type":"property","operator":"equals","property":"due_date","value":"2026-08-07"}]}"#;
            let executor = executor_with(ns, engine_json);
            create_invoice(&executor, "Invoice #2", json!({"due_date": "2026-08-07"})).await;

            let result = executor
                .execute(
                    "resolve_query",
                    json!({ "request": "Mark the invoice due next Friday as paid", "node_type": "invoice" }),
                )
                .await
                .unwrap();

            assert_eq!(result.result["resolved"], json!(true));
        }

        /// Regression test for the paraphrased-identifier phrasing
        /// ("the 2400 one") — mirrors eval scenario 6.
        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_regression_paraphrased_identifier_phrasing() {
            let (ns, _tmp) = make_test_service().await;
            handle_create_schema(
                &ns,
                json!({
                    "name": "Invoice",
                    "fields": [
                        {"name": "replacement_cost", "type": "number"},
                        {"name": "status", "type": "text"}
                    ]
                }),
            )
            .await
            .unwrap();

            let engine_json = r#"{"query": "", "filters": [{"type":"property","operator":"equals","property":"replacement_cost","value":2400}]}"#;
            let executor = executor_with(ns, engine_json);
            create_invoice(
                &executor,
                "Laser cutter",
                json!({"replacement_cost": 2400, "status": "checked_out"}),
            )
            .await;

            let result = executor
                .execute(
                    "resolve_query",
                    json!({ "request": "The 2400 one came back — set it to returned", "node_type": "invoice" }),
                )
                .await
                .unwrap();

            assert_eq!(result.result["resolved"], json!(true));
        }

        /// Regression test: the decomposition model is not
        /// constrained to emit a numeric field's value as a JSON number, and
        /// readily emits it as a JSON string when reading digits out of prose
        /// (e.g. "the 2400 one"). SQLite's `json_extract` preserves the
        /// stored value's real type, so an unconverted string filter against
        /// a stored number compares `2400 = '2400'` and silently matches
        /// nothing — indistinguishable from "no such node" without this
        /// coercion.
        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_coerces_stringified_number_to_match_numeric_field() {
            let (ns, _tmp) = make_test_service().await;
            handle_create_schema(
                &ns,
                json!({
                    "name": "Invoice",
                    "fields": [
                        {"name": "replacement_cost", "type": "number"},
                        {"name": "status", "type": "text"}
                    ]
                }),
            )
            .await
            .unwrap();

            // The decomposition model emits the value as a JSON *string* —
            // the exact drift this test guards against.
            let engine_json = r#"{"query": "", "filters": [{"type":"property","operator":"equals","property":"replacement_cost","value":"2400"}]}"#;
            let executor = executor_with(ns, engine_json);
            create_invoice(
                &executor,
                "Laser cutter",
                json!({"replacement_cost": 2400, "status": "checked_out"}),
            )
            .await;

            let result = executor
                .execute(
                    "resolve_query",
                    json!({ "request": "The 2400 one came back — set it to returned", "node_type": "invoice" }),
                )
                .await
                .unwrap();

            assert_eq!(result.result["resolved"], json!(true));
        }

        /// Same drift as the numeric-field regression above, but for a
        /// `boolean` field: the decomposition model can emit `"true"` (a
        /// JSON string) instead of `true` (a JSON boolean), and the same
        /// stored-type-preserving `json_extract` comparison silently fails
        /// to match.
        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_coerces_stringified_boolean_to_match_boolean_field() {
            let (ns, _tmp) = make_test_service().await;
            handle_create_schema(
                &ns,
                json!({
                    "name": "Invoice",
                    "fields": [
                        {"name": "is_paid", "type": "boolean"},
                        {"name": "status", "type": "text"}
                    ]
                }),
            )
            .await
            .unwrap();

            let engine_json = r#"{"query": "", "filters": [{"type":"property","operator":"equals","property":"is_paid","value":"true"}]}"#;
            let executor = executor_with(ns, engine_json);
            create_invoice(
                &executor,
                "Laser cutter",
                json!({"is_paid": true, "status": "checked_out"}),
            )
            .await;

            let result = executor
                .execute(
                    "resolve_query",
                    json!({ "request": "the paid one", "node_type": "invoice" }),
                )
                .await
                .unwrap();

            assert_eq!(result.result["resolved"], json!(true));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_reports_no_match_without_a_plan_to_route() {
            let (ns, _tmp) = make_test_service().await;
            handle_create_schema(
                &ns,
                json!({
                    "name": "Invoice",
                    "fields": [{"name": "amount", "type": "number"}]
                }),
            )
            .await
            .unwrap();

            let engine_json = r#"{"query": "", "filters": [{"type":"property","operator":"equals","property":"amount","value":999}]}"#;
            let executor = executor_with(ns, engine_json);
            // No invoice created — the filter matches nothing.

            let result = executor
                .execute(
                    "resolve_query",
                    json!({ "request": "Mark the $999 invoice as paid", "node_type": "invoice" }),
                )
                .await
                .unwrap();

            assert!(!result.is_error);
            assert_eq!(result.result["resolved"], json!(false));
            assert_eq!(result.result["reason"], json!("no_match"));
            assert!(result.result.get("filters").is_none());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_reports_multiple_matches_as_candidates_not_a_retry_plan() {
            let (ns, _tmp) = make_test_service().await;
            handle_create_schema(
                &ns,
                json!({
                    "name": "Invoice",
                    "fields": [{"name": "status", "type": "text"}]
                }),
            )
            .await
            .unwrap();

            let engine_json = r#"{"query": "", "filters": [{"type":"property","operator":"equals","property":"status","value":"open"}]}"#;
            let executor = executor_with(ns, engine_json);
            create_invoice(&executor, "Invoice A", json!({"status": "open"})).await;
            create_invoice(&executor, "Invoice B", json!({"status": "open"})).await;

            let result = executor
                .execute(
                    "resolve_query",
                    json!({ "request": "Mark the open invoice as paid", "node_type": "invoice" }),
                )
                .await
                .unwrap();

            assert!(!result.is_error);
            assert_eq!(result.result["resolved"], json!(false));
            assert_eq!(result.result["reason"], json!("multiple_matches"));
            let candidates = result.result["candidates"]
                .as_array()
                .expect("multiple_matches must carry a candidates list to discriminate, not a query to retry");
            assert_eq!(candidates.len(), 2);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_falls_back_to_empty_on_unparseable_engine_output() {
            let (ns, _tmp) = make_test_service().await;
            handle_create_schema(
                &ns,
                json!({
                    "name": "Invoice",
                    "fields": [{"name": "amount", "type": "number"}]
                }),
            )
            .await
            .unwrap();

            // Engine narrates instead of returning JSON — must not error the turn.
            let executor = executor_with(ns, "I think the amount is 500 dollars.");

            let result = executor
                .execute(
                    "resolve_query",
                    json!({ "request": "Mark the $500 invoice as paid", "node_type": "invoice" }),
                )
                .await
                .unwrap();

            assert!(
                !result.is_error,
                "unparseable engine output must fall back, not error"
            );
            // With no schema-derived filters/query, the search degrades to an
            // empty type listing — no invoices exist, so this is a no_match.
            assert_eq!(result.result["resolved"], json!(false));
            assert_eq!(result.result["reason"], json!("no_match"));
        }

        /// A malformed filter (an unknown key, per `AgentFilterItem`'s
        /// `deny_unknown_fields`) must be dropped individually rather than
        /// discarding the whole resolution — a valid sibling filter still
        /// narrows the search and resolves the node it uniquely identifies.
        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_drops_only_the_malformed_filter_not_the_whole_resolution() {
            let (ns, _tmp) = make_test_service().await;
            handle_create_schema(
                &ns,
                json!({
                    "name": "Invoice",
                    "fields": [
                        {"name": "amount", "type": "number"},
                        {"name": "status", "type": "text"}
                    ]
                }),
            )
            .await
            .unwrap();

            // The second filter carries "propertyName" instead of "property" —
            // an unknown key AgentFilterItem's deny_unknown_fields rejects.
            let engine_json = r#"{"query": "", "filters": [
                {"type":"property","operator":"equals","property":"amount","value":500},
                {"type":"property","operator":"equals","propertyName":"status","value":"open"}
            ]}"#;
            let executor = executor_with(ns, engine_json);
            create_invoice(&executor, "Invoice #1", json!({"amount": 500})).await;

            let result = executor
                .execute(
                    "resolve_query",
                    json!({ "request": "Mark the $500 invoice as paid", "node_type": "invoice" }),
                )
                .await
                .unwrap();

            assert!(!result.is_error);
            // The malformed filter is dropped, but the valid "amount" filter
            // alone still uniquely resolves the node.
            assert_eq!(result.result["resolved"], json!(true));
            assert_eq!(result.result["properties"]["amount"], json!(500));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_handles_unknown_node_type_gracefully() {
            let (ns, _tmp) = make_test_service().await;
            let executor = executor_with(ns, r#"{"query": "widget", "filters": []}"#);

            let result = executor
                .execute(
                    "resolve_query",
                    json!({ "request": "find the widget", "node_type": "nonexistent_type" }),
                )
                .await
                .unwrap();

            // No schema found: still resolves (engine still gets called with a
            // "no typed fields" fallback description), just with no field context.
            // No nodes of this type exist, so this reports no_match rather than
            // erroring the turn.
            assert!(!result.is_error);
            assert_eq!(result.result["resolved"], json!(false));
            assert_eq!(result.result["reason"], json!("no_match"));
        }

        /// Isolates the "no inference engine" failure path from "no node
        /// service" — a real node_service is present here, so a failure can
        /// only come from the missing engine.
        #[tokio::test(flavor = "multi_thread")]
        async fn resolve_query_without_inference_engine_returns_error() {
            let (ns, _tmp) = make_test_service().await;
            let executor = GraphToolExecutor {
                node_service: Some(ns),
                embedding_service: Arc::new(RwLock::new(None)),
                inference_engine: None,
                playbook_lifecycle: None,
            };
            let result = executor
                .execute(
                    "resolve_query",
                    json!({ "request": "Mark the $500 invoice as paid", "node_type": "invoice" }),
                )
                .await;

            match result {
                Err(ToolError::ExecutionFailed(reason)) => {
                    assert!(reason.contains("Inference engine unavailable"));
                }
                other => panic!(
                    "Expected ExecutionFailed(\"Inference engine unavailable\"), got {:?}",
                    other
                ),
            }
        }

        /// Live-model coverage: drives `exec_resolve_query`'s
        /// real decomposition prompt against the locked native model
        /// (ADR-056), closing the gap this suite's own doc comment
        /// acknowledges — every other test here stubs the engine, so the
        /// model's actual NL→filter accuracy is otherwise untested by
        /// `cargo test`.
        ///
        /// Covers three phrasings in one model load (loading the GGUF is the
        /// expensive part): the issue's own paraphrased-identifier repro
        /// (which also exercises the identify-vs-update-target prompt fix),
        /// plus a dollar-amount and a relative-date phrasing that had no
        /// update-target ambiguity and worked before this PR's prompt
        /// rewrite — reverting the prompt change should not regress them,
        /// and only a live model can confirm that; the mocked tests can't,
        /// since they hardcode the engine's response.
        ///
        /// Run explicitly:
        ///   E2E_MODEL=~/.nodespace/models/gemma-4-E4B-it-Q4_K_M.gguf \
        ///     cargo test -p nodespace-agent --lib \
        ///     resolve_query_integration::live_resolve_query_phrasings_against_real_model \
        ///     -- --ignored --nocapture
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "requires E2E_MODEL; run explicitly"]
        async fn live_resolve_query_phrasings_against_real_model() {
            let Ok(model_path) = std::env::var("E2E_MODEL") else {
                eprintln!("E2E_MODEL not set — skipping");
                return;
            };

            let engine = tokio::task::spawn_blocking(move || {
                nodespace_nlp_engine::inference::local::LlamaChatInferenceEngine::load(
                    &model_path,
                    nodespace_nlp_engine::ModelFamily::Gemma4,
                    nodespace_nlp_engine::ChatConfig::default(),
                    crate::local_agent::model_manager::expected_sha256_for_path(&model_path),
                )
            })
            .await
            .expect("load task panicked")
            .expect("failed to load E2E_MODEL");
            let engine: Arc<dyn ChatInferenceEngine> = Arc::new(engine);

            // Paraphrased identifier (the issue's own repro): identifying
            // value ("2400") and update target ("returned") appear in the
            // same sentence — the case the prompt fix targets directly.
            {
                let (ns, _tmp) = make_test_service().await;
                handle_create_schema(
                    &ns,
                    json!({
                        "name": "Invoice",
                        "fields": [
                            {"name": "replacement_cost", "type": "number"},
                            {"name": "status", "type": "text"}
                        ]
                    }),
                )
                .await
                .unwrap();
                let executor = GraphToolExecutor {
                    node_service: Some(ns.clone()),
                    embedding_service: Arc::new(RwLock::new(None)),
                    inference_engine: Some(engine.clone()),
                    playbook_lifecycle: None,
                };
                create_invoice(
                    &executor,
                    "Laser cutter",
                    json!({"replacement_cost": 2400, "status": "checked_out"}),
                )
                .await;

                let result = executor
                    .execute(
                        "resolve_query",
                        json!({ "request": "The 2400 one came back — set it to returned", "node_type": "invoice" }),
                    )
                    .await
                    .unwrap();
                println!("paraphrased-identifier live result: {}", result.result);
                assert_eq!(
                    result.result["resolved"],
                    json!(true),
                    "real model failed to resolve \"the 2400 one\" against \
                     replacement_cost: 2400 — got {}",
                    result.result
                );
            }

            // Dollar-amount phrasing: no update-target ambiguity, must keep
            // working after the prompt rewrite.
            {
                let (ns, _tmp) = make_test_service().await;
                handle_create_schema(
                    &ns,
                    json!({
                        "name": "Invoice",
                        "fields": [{"name": "amount", "type": "number"}]
                    }),
                )
                .await
                .unwrap();
                let executor = GraphToolExecutor {
                    node_service: Some(ns.clone()),
                    embedding_service: Arc::new(RwLock::new(None)),
                    inference_engine: Some(engine.clone()),
                    playbook_lifecycle: None,
                };
                create_invoice(&executor, "Invoice #1", json!({"amount": 500})).await;

                let result = executor
                    .execute(
                        "resolve_query",
                        json!({ "request": "Mark the $500 invoice as paid", "node_type": "invoice" }),
                    )
                    .await
                    .unwrap();
                println!("dollar-amount live result: {}", result.result);
                assert_eq!(
                    result.result["resolved"],
                    json!(true),
                    "real model failed to resolve the $500 invoice — got {}",
                    result.result
                );
            }

            // Relative-date phrasing: also no update-target ambiguity, must
            // keep working after the prompt rewrite. "Next Friday" is itself
            // ambiguous between "this coming Friday" and "the Friday of next
            // calendar week" — a real model can reasonably land on either
            // reading, independent of anything this PR changes. Seed both
            // candidate dates so the assertion targets prompt-following
            // (did it resolve to *a* correctly-identified node?), not which
            // calendar reading it picked.
            {
                let (ns, _tmp) = make_test_service().await;
                handle_create_schema(
                    &ns,
                    json!({
                        "name": "Invoice",
                        "fields": [{"name": "due_date", "type": "date"}]
                    }),
                )
                .await
                .unwrap();
                let executor = GraphToolExecutor {
                    node_service: Some(ns.clone()),
                    embedding_service: Arc::new(RwLock::new(None)),
                    inference_engine: Some(engine.clone()),
                    playbook_lifecycle: None,
                };
                use chrono::Datelike;
                let today = chrono::Utc::now();
                let days_until_this_friday = {
                    let d = (4 - today.weekday().num_days_from_monday() as i64).rem_euclid(7);
                    if d == 0 {
                        7
                    } else {
                        d
                    }
                };
                let this_friday = (today + chrono::Duration::days(days_until_this_friday))
                    .format("%Y-%m-%d")
                    .to_string();
                let next_calendar_week_friday = (today
                    + chrono::Duration::days(days_until_this_friday + 7))
                .format("%Y-%m-%d")
                .to_string();
                create_invoice(&executor, "Invoice #2", json!({"due_date": this_friday})).await;
                create_invoice(
                    &executor,
                    "Invoice #3",
                    json!({"due_date": next_calendar_week_friday}),
                )
                .await;

                let result = executor
                    .execute(
                        "resolve_query",
                        json!({ "request": "Mark the invoice due next Friday as paid", "node_type": "invoice" }),
                    )
                    .await
                    .unwrap();
                println!("relative-date live result: {}", result.result);
                assert_eq!(
                    result.result["resolved"],
                    json!(true),
                    "real model failed to resolve the invoice due next Friday under either \
                     calendar reading — got {}",
                    result.result
                );
            }

            // Reverse-direction drift (the motivating scenario for the prompt hint): a
            // numeric-looking value identifies a `text` field. Nothing in
            // `coerce_filter_value_to_field_type` covers this direction — it
            // only coerces string-encoded numbers/booleans *into* number/
            // boolean fields — so if the model emits a JSON number for
            // `vendor_code` here, the filter compares a number against a
            // stored string and silently matches nothing. This is what the
            // prompt's new JSON-encoding hint (`render_resolve_query_field_line`)
            // is meant to prevent by telling the model directly to keep a
            // numeric-looking value as a JSON string for a `text` field.
            {
                let (ns, _tmp) = make_test_service().await;
                handle_create_schema(
                    &ns,
                    json!({
                        "name": "Invoice",
                        "fields": [{"name": "vendor_code", "type": "text"}]
                    }),
                )
                .await
                .unwrap();
                let executor = GraphToolExecutor {
                    node_service: Some(ns.clone()),
                    embedding_service: Arc::new(RwLock::new(None)),
                    inference_engine: Some(engine.clone()),
                    playbook_lifecycle: None,
                };
                create_invoice(&executor, "Invoice #4", json!({"vendor_code": "48219"})).await;

                let result = executor
                    .execute(
                        "resolve_query",
                        json!({ "request": "Mark the invoice from vendor 48219 as paid", "node_type": "invoice" }),
                    )
                    .await
                    .unwrap();
                println!(
                    "reverse-direction (numeric-into-text) live result: {}",
                    result.result
                );
                assert_eq!(
                    result.result["resolved"],
                    json!(true),
                    "real model failed to resolve vendor_code \"48219\" (text field) — \
                     likely emitted a JSON number instead of a JSON string for the filter \
                     value — got {}",
                    result.result
                );
            }
        }
    }

    /// `update_node`'s no-op gate, against a real store.
    ///
    /// The defect these cover is not detectable from the tool's return value in
    /// isolation: the reproducing call returned `is_error=false` and
    /// `updated: true`, which is exactly what a real write returns. It has to be
    /// checked against what the store actually holds afterwards.
    /// A key a built-in type does not declare, sent to `create_node` or
    /// `update_node`: refused, naming the key and what to tell the user.
    mod undeclared_keys_on_a_built_in_type {
        use super::update_node_noop_gate::{make_test_service, plain_executor};
        use super::*;

        /// What `get_node` shows the model for `id`: the flat property map.
        async fn stored(executor: &GraphToolExecutor, id: &str) -> Value {
            executor
                .execute("get_node", json!({ "id": id }))
                .await
                .unwrap()
                .result["properties"]
                .clone()
        }

        /// `parent_id` nested in `field_values` is the call's own parameter in
        /// the wrong place: the record is created under that parent and holds
        /// no `parent_id` property.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_parent_id_inside_field_values_is_used_as_the_parent() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);

            let parent = executor
                .execute(
                    "create_node",
                    json!({ "node_type": "task", "content": "Cut the release branch" }),
                )
                .await
                .unwrap();
            let parent_id = parent.result["id"].as_str().unwrap().to_string();

            let child = executor
                .execute(
                    "create_node",
                    json!({
                        "node_type": "text",
                        "content": "The changelog box is unticked.",
                        "field_values": { "parent_id": parent_id },
                    }),
                )
                .await
                .unwrap();
            assert!(!child.is_error, "{child:?}");
            let child_id = child.result["id"].as_str().unwrap();

            let properties = stored(&executor, child_id).await;
            assert!(
                properties.get("parent_id").is_none(),
                "the parent must not be stored as a property: {properties}"
            );
            let parent_markdown = executor
                .execute("get_node", json!({ "id": parent_id, "format": "markdown" }))
                .await
                .unwrap()
                .result;
            assert!(
                parent_markdown
                    .to_string()
                    .contains("The changelog box is unticked."),
                "the record is under its parent: {parent_markdown}"
            );
        }

        /// How many `text` records the store holds, as `search_nodes` reports.
        async fn note_count(executor: &GraphToolExecutor) -> u64 {
            executor
                .execute("search_nodes", json!({ "node_type": "text", "limit": 50 }))
                .await
                .unwrap()
                .result["count"]
                .as_u64()
                .unwrap_or(0)
        }

        /// A `parent_id` inside `field_values` that is not an id, or that
        /// disagrees with the parameter, is refused with nothing stored: a
        /// silent drop would be the success-with-nothing the hoist fixes.
        /// Two real parents, so the conflict is the only thing wrong with the
        /// call; the same id given twice, or only nested, is accepted.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_nested_parent_id_that_is_not_an_id_or_disagrees_is_refused() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);

            let mut parents = Vec::new();
            for title in ["First parent", "Second parent"] {
                let made = executor
                    .execute(
                        "create_node",
                        json!({ "node_type": "task", "content": title }),
                    )
                    .await
                    .unwrap();
                parents.push(made.result["id"].as_str().unwrap().to_string());
            }
            let before = note_count(&executor).await;

            let not_an_id = executor
                .execute(
                    "create_node",
                    json!({
                        "node_type": "text",
                        "content": "A note",
                        "field_values": { "parent_id": 7 },
                    }),
                )
                .await;
            assert!(
                matches!(not_an_id, Err(ToolError::InvalidArguments { .. })),
                "{not_an_id:?}"
            );

            let twice = executor
                .execute(
                    "create_node",
                    json!({
                        "node_type": "text",
                        "content": "A note",
                        "parent_id": parents[0],
                        "field_values": { "parent_id": parents[1] },
                    }),
                )
                .await;
            assert!(
                matches!(twice, Err(ToolError::InvalidArguments { .. })),
                "{twice:?}"
            );
            assert_eq!(note_count(&executor).await, before, "nothing was stored");

            let same = executor
                .execute(
                    "create_node",
                    json!({
                        "node_type": "text",
                        "content": "Same id twice",
                        "parent_id": parents[0],
                        "field_values": { "parent_id": parents[0] },
                    }),
                )
                .await
                .unwrap();
            assert!(!same.is_error, "{same:?}");
        }

        /// A task with a particular the type has no field for, beside one it
        /// has: refused, nothing created, and the model is told what to say.
        #[tokio::test(flavor = "multi_thread")]
        async fn create_node_refuses_a_particular_the_task_type_has_no_field_for() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);

            let outcome = executor
                .execute(
                    "create_node",
                    json!({
                        "node_type": "task",
                        "content": "Move notifications service onto the new queue",
                        "field_values": {
                            "notes": "Old queue shuts down at noon on Friday.",
                            "priority": "high",
                        },
                    }),
                )
                .await;
            let Err(error @ ToolError::UndeclaredKeys { .. }) = outcome else {
                panic!("expected a refusal, got {outcome:?}");
            };
            let reason = error.to_string();
            assert!(reason.contains("'notes'"), "{reason}");
            assert!(reason.contains("'task'"), "{reason}");
            assert!(
                reason.contains("offer to add the field to 'task' as a separate request"),
                "{reason}"
            );
            assert!(reason.contains("do not add it yourself"), "{reason}");
            assert_eq!(note_count_of_type(&executor, "task").await, 0);
        }

        /// A field added to the type is an ordinary field of it: the same
        /// value is stored under its own name, read back by it.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_field_added_to_the_type_is_stored_under_its_own_name() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);
            let updated = executor
                .execute(
                    "update_schema",
                    json!({
                        "schema_id": "task",
                        "add_fields": [{ "name": "notes", "type": "text" }],
                    }),
                )
                .await
                .unwrap();
            assert!(!updated.is_error, "{updated:?}");

            let result = executor
                .execute(
                    "create_node",
                    json!({
                        "node_type": "task",
                        "content": "Move notifications service onto the new queue",
                        "field_values": { "notes": "Old queue shuts down at noon." },
                    }),
                )
                .await
                .unwrap();
            assert!(!result.is_error, "{result:?}");
            let properties = stored(&executor, result.result["id"].as_str().unwrap()).await;
            assert_eq!(properties["notes"], "Old queue shuts down at noon.");
        }

        /// How many nodes of `node_type` the store holds, as `search_nodes`
        /// reports.
        async fn note_count_of_type(executor: &GraphToolExecutor, node_type: &str) -> u64 {
            executor
                .execute("search_nodes", json!({ "node_type": node_type }))
                .await
                .unwrap()
                .result["count"]
                .as_u64()
                .unwrap_or(0)
        }

        /// The key the description's "prefix it by type" was answered with: a
        /// field the type declares, with the type in front. It is that field.
        #[tokio::test(flavor = "multi_thread")]
        async fn create_node_reads_a_type_prefixed_key_as_the_declared_field() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);

            let result = executor
                .execute(
                    "create_node",
                    json!({
                        "node_type": "task",
                        "content": "Review the sync protocol spec",
                        "field_values": { "task__status": "in_progress" },
                    }),
                )
                .await
                .unwrap();
            assert!(!result.is_error, "{result:?}");
            assert_eq!(
                result.result["notes"],
                json!([
                    "'task__status' is the 'task' field 'status', so it is stored as 'status'."
                ])
            );
            let properties = stored(&executor, result.result["id"].as_str().unwrap()).await;
            assert_eq!(properties["status"], "in_progress");
            assert!(properties.get("task__status").is_none(), "{properties}");
        }

        /// The type in front of a name the type does not declare is one more
        /// undeclared key, and so is another type's name in front.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_type_prefixed_key_for_no_declared_field_is_refused() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);

            let outcome = executor
                .execute(
                    "create_node",
                    json!({
                        "node_type": "task",
                        "content": "Ship crate 7",
                        "field_values": { "task__weight": "40kg", "text__status": "open" },
                    }),
                )
                .await;
            let Err(error @ ToolError::UndeclaredKeys { .. }) = outcome else {
                panic!("expected a refusal, got {outcome:?}");
            };
            let reason = error.to_string();
            assert!(reason.contains("'task__weight'"), "{reason}");
            assert!(reason.contains("'text__status'"), "{reason}");
        }

        /// A dry run refuses the same keys as the write would.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_dry_run_refuses_the_key_the_write_would() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);
            let task = executor
                .execute(
                    "create_node",
                    json!({ "node_type": "task", "content": "Renew the domain" }),
                )
                .await
                .unwrap();
            let id = task.result["id"].as_str().unwrap().to_string();

            let outcome = executor
                .execute(
                    "update_node",
                    json!({ "id": id, "field_values": { "registrar": "Gandi" }, "dry_run": true }),
                )
                .await;
            let Err(error @ ToolError::UndeclaredKeys { .. }) = outcome else {
                panic!("expected a refusal, got {outcome:?}");
            };
            let reason = error.to_string();
            assert!(reason.contains("'registrar'"), "{reason}");
            let properties = stored(&executor, &id).await;
            assert!(properties.get("registrar").is_none(), "{properties}");
        }

        /// The declared field sent beside its type-prefixed form: two values
        /// for one field, so the store's refusal stands.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_field_sent_both_plain_and_type_prefixed_is_left_to_be_refused() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);

            let outcome = executor
                .execute(
                    "create_node",
                    json!({
                        "node_type": "task",
                        "content": "Ship crate 7",
                        "field_values": { "status": "done", "task__status": "open" },
                    }),
                )
                .await;
            let refused = match outcome {
                Ok(result) => result.is_error,
                Err(_) => true,
            };
            assert!(refused, "the prefixed key must not overwrite the plain one");
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_declared_key_is_stored_as_sent_with_no_note() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);

            let result = executor
                .execute(
                    "create_node",
                    json!({
                        "node_type": "task",
                        "content": "Rotate the staging API keys",
                        "field_values": { "priority": "high" },
                    }),
                )
                .await
                .unwrap();
            assert!(!result.is_error, "{result:?}");
            assert!(result.result.get("notes").is_none(), "{result:?}");
            let properties = stored(&executor, result.result["id"].as_str().unwrap()).await;
            assert_eq!(properties["priority"], "high");
        }

        /// A type the user defined is closed too (ADR-112 section 11): a key
        /// no schema in its chain declares is refused, naming the key and the
        /// type, and a declared one is stored.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_user_defined_type_refuses_an_undeclared_key() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);
            let created = executor
                .execute(
                    "create_schema",
                    json!({
                        "name": "Crate",
                        "fields": [{ "name": "label", "type": "text" }],
                    }),
                )
                .await
                .unwrap();
            assert!(!created.is_error, "{created:?}");
            let outcome = executor
                .execute(
                    "create_node",
                    json!({
                        "node_type": "crate",
                        "content": "Crate 7",
                        "field_values": { "weight": "40kg" },
                    }),
                )
                .await;
            let Err(error @ ToolError::UndeclaredKeys { .. }) = outcome else {
                panic!("expected a refusal, got {outcome:?}");
            };
            let reason = error.to_string();
            assert!(reason.contains("'weight'"), "{reason}");
            assert!(reason.contains("'crate'"), "{reason}");

            let result = executor
                .execute(
                    "create_node",
                    json!({
                        "node_type": "crate",
                        "content": "Crate 7",
                        "field_values": { "label": "fragile" },
                    }),
                )
                .await
                .unwrap();
            assert!(!result.is_error, "{result:?}");
            let properties = stored(&executor, result.result["id"].as_str().unwrap()).await;
            assert_eq!(properties["label"], "fragile");
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn update_node_refuses_a_particular_the_task_type_has_no_field_for() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);
            let task = executor
                .execute(
                    "create_node",
                    json!({ "node_type": "task", "content": "Renew the domain" }),
                )
                .await
                .unwrap();
            let id = task.result["id"].as_str().unwrap().to_string();

            let outcome = executor
                .execute(
                    "update_node",
                    json!({ "id": id, "field_values": { "registrar": "Gandi" } }),
                )
                .await;
            let Err(error @ ToolError::UndeclaredKeys { .. }) = outcome else {
                panic!("expected a refusal, got {outcome:?}");
            };
            let reason = error.to_string();
            assert!(reason.contains("'registrar'"), "{reason}");
            assert!(reason.contains("do not add it yourself"), "{reason}");
            let properties = stored(&executor, &id).await;
            assert!(properties.get("registrar").is_none(), "{properties}");
        }

        /// A create request's text must not land on a play: its content is
        /// changed through `update_play`, not `update_node`.
        #[tokio::test(flavor = "multi_thread")]
        async fn update_node_does_not_replace_a_plays_content() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());
            let play = nodespace_core::models::Node::new(
                "play".to_string(),
                "Roll over unfinished tasks daily".to_string(),
                json!({}),
            );
            let id = play.id.clone();
            ns.create_node(play).await.unwrap();

            let outcome = executor
                .execute(
                    "update_node",
                    json!({ "id": id, "content": "Review the sync protocol spec" }),
                )
                .await;
            match outcome {
                Err(ToolError::InvalidArguments { reason, .. }) => {
                    assert!(reason.contains("update_play"), "{reason}");
                }
                other => panic!("expected a refusal naming update_play, got {other:?}"),
            }
            let stored = ns.get_node(&id).await.unwrap().unwrap();
            assert_eq!(stored.content, "Roll over unfinished tasks daily");
        }
    }

    /// The agent's `create_node` takes document markdown the way the CLI's
    /// `node create` does: both go through `node_ops::create_document_node`.
    mod create_node_document_parity {
        use super::update_node_noop_gate::{make_test_service, plain_executor};
        use super::*;

        const DOC: &str = "# Pick a store\n\nSome text.\n\n## Steps\n\n1. one\n2. two\n\n- [ ] ship it\n\n```rust\nfn main() {}\n```";

        fn input(node_type: &str, content: &str) -> node_ops::CreateNodeInput {
            node_ops::CreateNodeInput {
                id: None,
                node_type: node_type.to_string(),
                content: content.to_string(),
                parent_id: None,
                position: nodespace_core::services::InsertPositionOwned::End,
                properties: json!({}),
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                relationships: Vec::new(),
            }
        }

        /// The root's (type, content, properties) and its children's
        /// (type, content) in order, recursively.
        async fn tree(ns: &Arc<NodeService>, id: &str) -> Value {
            let node = ns.get_node(id).await.unwrap().unwrap();
            let mut kids = Vec::new();
            for child in ns.get_children(id).await.unwrap() {
                kids.push(Box::pin(tree(ns, &child.id)).await);
            }
            let mut props = node.properties.clone();
            if let Some(o) = props.as_object_mut() {
                o.retain(|k, _| !k.starts_with('_'));
            }
            json!({
                "type": node.node_type,
                "content": node.content,
                "properties": props,
                "children": kids,
            })
        }

        async fn ns_descendants(executor: &GraphToolExecutor, id: &str) -> usize {
            let ns = executor.node_service.as_ref().unwrap();
            ns.get_descendants(id)
                .await
                .unwrap()
                .iter()
                .filter(|n| n.id != id)
                .count()
        }

        async fn via_tool(ns: Arc<NodeService>, node_type: &str, content: &str) -> String {
            let executor = plain_executor(ns);
            let result = executor
                .execute(
                    "create_node",
                    json!({ "node_type": node_type, "content": content }),
                )
                .await
                .unwrap();
            assert!(!result.is_error, "{result:?}");
            let id = result.result["id"].as_str().unwrap();
            let id = strip_node_uri(id).to_string();
            let created = ns_descendants(&executor, &id).await;
            // The result says how many nodes the body became, and only then.
            assert_eq!(
                result.result.get("child_count").and_then(Value::as_u64),
                (created > 0).then_some(created as u64),
                "{result:?}"
            );
            id
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn the_tool_and_the_cli_path_give_the_same_tree() {
            for node_type in ["text", "task", "decision"] {
                let (ns, _tmp) = make_test_service().await;
                let cli = node_ops::create_document_node(&ns, input(node_type, DOC))
                    .await
                    .unwrap();
                let tool_id = via_tool(ns.clone(), node_type, DOC).await;

                let expected = tree(&ns, &cli.node_id).await;
                let got = tree(&ns, &tool_id).await;
                assert!(
                    expected["children"].as_array().unwrap().len() > 1,
                    "the document must split: {expected}"
                );
                assert_eq!(got, expected, "{node_type}");
            }
        }

        /// A type outside the document allow-list keeps its multi-line
        /// content whole, through the tool as through the CLI.
        /// The result's child_count is the number of nodes under the record.
        #[tokio::test(flavor = "multi_thread")]
        async fn the_result_counts_the_children_written() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());
            let result = executor
                .execute(
                    "create_node",
                    json!({ "node_type": "text", "content": "Title\n\nOne\n\nTwo" }),
                )
                .await
                .unwrap();
            assert_eq!(result.result["child_count"], json!(2), "{result:?}");
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_block_type_keeps_multi_line_content_whole() {
            let (ns, _tmp) = make_test_service().await;
            let content = "> a quote\n\nand a paragraph";
            let id = via_tool(ns.clone(), "quote-block", content).await;
            let node = ns.get_node(&id).await.unwrap().unwrap();
            assert_eq!(node.content, content);
            assert!(ns.get_children(&id).await.unwrap().is_empty());
        }

        /// A first line that cannot be a title is refused with the CLI's
        /// message and nothing is created.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_bad_first_line_is_refused_with_the_cli_message() {
            let (ns, _tmp) = make_test_service().await;
            let bad = "- a list item\n\nbody";
            let cli_err = node_ops::create_document_node(&ns, input("text", bad))
                .await
                .unwrap_err()
                .to_string();
            let executor = plain_executor(ns.clone());
            let err = executor
                .execute(
                    "create_node",
                    json!({ "node_type": "text", "content": bad }),
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(&cli_err), "{err} vs {cli_err}");
        }

        /// A single plain line is still the node's own content.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_single_line_is_stored_as_given() {
            let (ns, _tmp) = make_test_service().await;
            let id = via_tool(ns.clone(), "task", "Buy milk").await;
            let node = ns.get_node(&id).await.unwrap().unwrap();
            assert_eq!(node.content, "Buy milk");
            assert!(ns.get_children(&id).await.unwrap().is_empty());
        }
    }

    /// Collection assignment on `create_node`, the one-call form the skill
    /// guidance leads with. These share `update_node_noop_gate`'s fixtures
    /// (`make_test_service`/`plain_executor`) rather than duplicating a second
    /// SQLite harness.
    mod create_node_collections {
        use super::update_node_noop_gate::{make_test_service, plain_executor};
        use super::*;

        /// `create_node` files the record in the same call that creates it,
        /// resolving the path and creating every missing segment — the whole
        /// point of the parameter. Asserted through the real tool path so it
        /// covers deserialization of the argument as well as the plumbing.
        #[tokio::test(flavor = "multi_thread")]
        async fn create_node_files_into_a_collection_in_one_call() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());

            let result = executor
                .execute(
                    "create_node",
                    json!({
                        "content": "Pin tokio to 1.40",
                        "node_type": "text",
                        "collection": "docs:rust",
                    }),
                )
                .await
                .unwrap();
            assert!(!result.is_error, "{result:?}");

            // create_node returns a `node:` URI, not a bare id.
            let node_id = strip_node_uri(result.result["id"].as_str().expect("id")).to_string();
            let memberships = ns
                .store()
                .get_node_memberships(&node_id)
                .await
                .expect("get_node_memberships");
            assert_eq!(
                memberships.len(),
                1,
                "the node should be a member of the leaf collection"
            );
        }

        /// A model told "one or more paths" sends a bare string about as often
        /// as an array, so both shapes must deserialize — an array-only
        /// parameter would turn the single-value case into an argument error
        /// the model cannot diagnose.
        #[tokio::test(flavor = "multi_thread")]
        async fn create_node_accepts_several_collections_as_an_array() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());

            let result = executor
                .execute(
                    "create_node",
                    json!({
                        "content": "Retry budget rationale",
                        "node_type": "text",
                        "collection": ["docs:rust", "decisions"],
                    }),
                )
                .await
                .unwrap();
            assert!(!result.is_error, "{result:?}");

            let node_id = strip_node_uri(result.result["id"].as_str().expect("id")).to_string();
            let memberships = ns
                .store()
                .get_node_memberships(&node_id)
                .await
                .expect("get_node_memberships");
            assert_eq!(
                memberships.len(),
                2,
                "both collections should be joined in the one call"
            );
        }

        /// `collection` is a first-class parameter, so the flat-extras scan
        /// that promotes unrecognized top-level keys into `field_values` must
        /// leave it alone — otherwise the path would be silently stored as a
        /// property instead of creating a membership.
        #[tokio::test(flavor = "multi_thread")]
        async fn collection_is_not_swept_into_field_values() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());

            let result = executor
                .execute(
                    "create_node",
                    json!({
                        "content": "Rotate signing keys",
                        "node_type": "text",
                        "collection": "ops",
                    }),
                )
                .await
                .unwrap();
            let node_id = strip_node_uri(result.result["id"].as_str().expect("id")).to_string();

            let stored = executor
                .execute("get_node", json!({ "id": node_id }))
                .await
                .unwrap();
            assert!(
                stored.result["properties"].get("collection").is_none(),
                "collection must not land in properties: {:?}",
                stored.result["properties"]
            );
        }

        /// A collection's description is a declared field, so the agent sets
        /// it on create and changes it on update like any other field value,
        /// and it lands in the collection bucket.
        #[tokio::test(flavor = "multi_thread")]
        async fn create_and_update_set_a_collection_description() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());

            let created = executor
                .execute(
                    "create_node",
                    json!({
                        "content": "Clients",
                        "node_type": "collection",
                        "field_values": { "description": "Accounts we bill" },
                    }),
                )
                .await
                .unwrap();
            assert!(!created.is_error, "{created:?}");
            let node_id = strip_node_uri(created.result["id"].as_str().expect("id")).to_string();

            let stored = ns.get_node(&node_id).await.unwrap().unwrap();
            assert_eq!(
                stored.properties,
                json!({ "collection": { "description": "Accounts we bill" } })
            );

            let updated = executor
                .execute(
                    "update_node",
                    json!({
                        "id": node_id,
                        "field_values": { "description": "Accounts we bill, one page each" },
                    }),
                )
                .await
                .unwrap();
            assert!(!updated.is_error, "{updated:?}");

            let stored = ns.get_node(&node_id).await.unwrap().unwrap();
            assert_eq!(
                stored.properties,
                json!({ "collection": { "description": "Accounts we bill, one page each" } })
            );
        }
    }

    /// `search_semantic`'s rows are built from what the ops layer returned:
    /// stored nodes, and a row per node holding its stored property buckets.
    /// These build that output by hand from nodes in a real store, so the
    /// conversion to the model's flat field map runs without an embedding
    /// service.
    mod semantic_result_rows {
        use super::update_node_noop_gate::{make_test_service, plain_executor};
        use super::*;
        use nodespace_core::models::Node;

        async fn create(executor: &GraphToolExecutor, args: Value) -> String {
            let result = executor.execute("create_node", args).await.unwrap();
            assert!(!result.is_error, "fixture creation failed: {result:?}");
            strip_node_uri(result.result["id"].as_str().unwrap()).to_string()
        }

        /// The ops layer's row for a stored node, with its text when
        /// `with_text`.
        fn ops_row(node: &Node, with_text: bool) -> Value {
            let mut row = json!({
                "id": node.id,
                "nodeType": node.node_type,
                "content": node.content,
                "title": node.title,
                "properties": node.properties,
                "similarity": 0.8,
            });
            if with_text {
                row["markdown"] = json!(node.content);
            }
            row
        }

        fn ops_output(results: Vec<(Node, bool)>) -> search_ops::SearchSemanticOutput {
            search_ops::SearchSemanticOutput {
                nodes: results
                    .iter()
                    .map(|(node, with_text)| ops_row(node, *with_text))
                    .collect(),
                count: results.len(),
                matched_nodes: results.into_iter().map(|(node, _)| node).collect(),
                query: "northwind".to_string(),
                threshold: SEMANTIC_THRESHOLD,
                collection_id: None,
                include_markdown: 1,
                include_archived: false,
                scope: "user".to_string(),
            }
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_record_with_text_carries_its_set_fields_and_one_without_does_not() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());
            handle_create_schema(
                &ns,
                json!({
                    "name": "customer-account",
                    "fields": [{ "name": "signed_date", "type": "date" }]
                }),
            )
            .await
            .expect("schema");
            let mut stored = Vec::new();
            for (title, signed) in [
                ("Northwind Trading", "2025-03-14"),
                ("Tailspin", "2024-01-09"),
            ] {
                let id = create(
                    &executor,
                    json!({
                        "content": title,
                        "node_type": "customer-account",
                        "field_values": { "signed_date": signed },
                    }),
                )
                .await;
                stored.push(ns.get_node(&id).await.unwrap().unwrap());
            }
            let tailspin = stored.pop().unwrap();
            let northwind = stored.pop().unwrap();

            let rows =
                semantic_result_rows(&ns, &ops_output(vec![(northwind, true), (tailspin, false)]))
                    .await
                    .unwrap();

            assert_eq!(rows[0]["markdown"], "Northwind Trading");
            assert_eq!(
                rows[0]["properties"],
                json!({ "signed_date": "2025-03-14" }),
                "the stored bucket must come back as the flat map: {}",
                rows[0]
            );
            assert!(
                rows[1].get("properties").is_none(),
                "a row without text is one the model fetches: {}",
                rows[1]
            );
        }

        /// An extending type's inherited field is stored in its base's bucket.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_subtype_with_text_carries_the_fields_it_inherits() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());
            handle_create_schema(
                &ns,
                json!({
                    "name": "ledger-entry",
                    "fields": [{ "name": "amount", "type": "number" }]
                }),
            )
            .await
            .expect("base schema");
            handle_create_schema(
                &ns,
                json!({
                    "name": "refund-entry",
                    "extends": "ledger-entry",
                    "fields": [{ "name": "reason", "type": "text" }]
                }),
            )
            .await
            .expect("subtype schema");
            let id = create(
                &executor,
                json!({
                    "content": "Refund for a duplicate charge",
                    "node_type": "refund-entry",
                    "field_values": { "amount": 42, "reason": "duplicate" },
                }),
            )
            .await;
            let refund = ns.get_node(&id).await.unwrap().unwrap();

            let rows = semantic_result_rows(&ns, &ops_output(vec![(refund, true)]))
                .await
                .unwrap();

            assert_eq!(
                rows[0]["properties"],
                json!({ "amount": 42, "reason": "duplicate" }),
                "{}",
                rows[0]
            );
        }
    }

    mod update_node_noop_gate {
        use super::*;
        use nodespace_core::db::SqliteStore;
        use tempfile::TempDir;

        pub(super) async fn make_test_service() -> (Arc<NodeService>, TempDir) {
            let tmp = TempDir::new().unwrap();
            let db_path = tmp.path().join("test.db");
            let mut store: Arc<SqliteStore> = Arc::new(SqliteStore::new(db_path).await.unwrap());
            let svc = Arc::new(NodeService::new(&mut store).await.unwrap());
            (svc, tmp)
        }

        pub(super) fn plain_executor(ns: Arc<NodeService>) -> GraphToolExecutor {
            GraphToolExecutor {
                node_service: Some(ns),
                embedding_service: Arc::new(RwLock::new(None)),
                inference_engine: None,
                playbook_lifecycle: None,
            }
        }

        /// Creates a task via the real `create_node` path and returns its id.
        async fn create_task(executor: &GraphToolExecutor, content: &str) -> String {
            let result = executor
                .execute(
                    "create_node",
                    json!({
                        "content": content,
                        "node_type": "task",
                        "field_values": {"status": "in_progress"},
                    }),
                )
                .await
                .unwrap();
            assert!(!result.is_error, "fixture task creation failed: {result:?}");
            strip_node_uri(result.result["id"].as_str().unwrap()).to_string()
        }

        /// The exact reproducing call: a state-change request ("set the deadline
        /// to 6-August-2026") that reached `update_node` carrying the node's own
        /// unchanged title as `content` and no properties at all. Before the
        /// gate this returned `{"updated": true, "property_count": 0}` and the
        /// model reported the write as done.
        #[tokio::test(flavor = "multi_thread")]
        async fn content_identical_to_stored_content_with_no_properties_is_rejected() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);
            let title = "Schedule chip upgrade on the Polestar";
            let id = create_task(&executor, title).await;

            let err = executor
                .execute("update_node", json!({ "id": id, "content": title }))
                .await
                .expect_err("an inert call must be rejected, not reported as a success");

            match err {
                ToolError::InvalidArguments { tool, reason } => {
                    assert_eq!(tool, "update_node");
                    // The message has to tell the model what to do differently,
                    // not just that it failed — otherwise the retry repeats the
                    // same shape.
                    assert!(
                        reason.contains("field_values"),
                        "rejection must point at the missing 'field_values'; got: {reason}"
                    );
                }
                other => panic!("expected InvalidArguments, got {other:?}"),
            }
        }

        /// The gate must reject ONLY provably-inert calls. A genuine content
        /// edit carries no properties either, and must still go through.
        #[tokio::test(flavor = "multi_thread")]
        async fn genuine_content_edit_without_properties_still_succeeds() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());
            let id = create_task(&executor, "Buy milk").await;

            let result = executor
                .execute(
                    "update_node",
                    json!({ "id": id, "content": "Buy milk and eggs" }),
                )
                .await
                .unwrap();

            assert!(!result.is_error, "a real content edit must not be rejected");
            // No `updated: true` next to a zero property count — the result says
            // what actually changed, so the model cannot read a content edit as
            // a persisted state change.
            assert_eq!(result.result["property_count"], json!(0));
            assert!(result.result.get("updated").is_none());
            assert_eq!(result.result["updated_content_only"], json!(true));

            let stored = executor
                .execute("get_node", json!({ "id": id }))
                .await
                .unwrap();
            assert_eq!(stored.result["content"], json!("Buy milk and eggs"));
        }

        /// `get_node`'s `id` must come back as the same `nodespace://`-prefixed
        /// URI form every other entity-resolving tool's result uses
        /// (`search_nodes`, `search_semantic`, `get_related_nodes`,
        /// `resolve_query` — all built on `node_uri(...)`). `node_to_typed_value`
        /// otherwise leaves `id` as the bare UUID (carrying the URI separately
        /// under `"uri"`), which would make `resolved_entities_from`'s
        /// dedup-by-`node_id` treat the same node as two different entities
        /// depending on which tool last reported it.
        #[tokio::test(flavor = "multi_thread")]
        async fn get_node_result_id_is_the_nodespace_uri_form() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());
            let id = create_task(&executor, "Buy milk").await;

            let stored = executor
                .execute("get_node", json!({ "id": id }))
                .await
                .unwrap();

            let returned_id = stored.result["id"].as_str().expect("id is a string");
            assert_eq!(
                returned_id,
                format!("nodespace://{id}"),
                "get_node's id must be prefixed like every other entity-resolving \
                 tool's result, not left as the bare UUID: {returned_id:?}"
            );
        }

        /// A schema read says what names its fields, with what was searched,
        /// so a rename or a removal is preceded by what it would break
        /// (ADR-100 §5). A node that is not a schema carries no such key.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_schema_read_lists_what_names_its_fields() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());
            let id = create_task(&executor, "Buy milk").await;
            ns.create_node(nodespace_core::models::Node::new(
                "query".to_string(),
                "Open tasks by priority".to_string(),
                json!({
                    "target_type": "task",
                    "filters": [{
                        "type": "property", "operator": "equals",
                        "property": "status", "value": "open"
                    }],
                    "sorting": [{ "field": "priority", "direction": "asc" }]
                }),
            ))
            .await
            .unwrap();

            let schema = executor
                .execute("get_node", json!({ "id": "task" }))
                .await
                .unwrap();

            let references = &schema.result["field_references"];
            assert_eq!(
                references["searched"].as_array().map(Vec::len),
                Some(3),
                "{}",
                schema.result
            );
            let named: Vec<(&str, &str, &str)> = references["references"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["kind"] == "saved_query")
                .map(|r| {
                    (
                        r["field"].as_str().unwrap(),
                        r["title"].as_str().unwrap(),
                        r["place"].as_str().unwrap(),
                    )
                })
                .collect();
            assert!(
                named.contains(&("status", "Open tasks by priority", "filter on status")),
                "{named:?}"
            );
            assert!(
                named.contains(&("priority", "Open tasks by priority", "sorting by priority")),
                "{named:?}"
            );

            let task = executor
                .execute("get_node", json!({ "id": id }))
                .await
                .unwrap();
            assert!(task.result.get("field_references").is_none());
        }

        /// A rename or a removal that would leave a saved query naming a
        /// field that is gone is refused by the schema write with what names
        /// it, and goes through once repeated with `force`. A relabel is not
        /// held, and a built-in field is refused whatever is agreed.
        #[tokio::test(flavor = "multi_thread")]
        async fn renaming_a_named_field_is_refused_until_forced() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());
            let created = executor
                .execute(
                    "create_schema",
                    json!({
                        "name": "Ticket",
                        "fields": [
                            { "name": "summary", "type": "text" },
                            { "name": "state", "type": "text" }
                        ]
                    }),
                )
                .await
                .unwrap();
            assert!(!created.is_error, "{}", created.result);
            ns.create_node(nodespace_core::models::Node::new(
                "query".to_string(),
                "Open tickets".to_string(),
                json!({
                    "target_type": "ticket",
                    "filters": [{
                        "type": "property", "operator": "equals",
                        "property": "state", "value": "open"
                    }]
                }),
            ))
            .await
            .unwrap();

            let rename = json!({
                "schema_id": "ticket",
                "rename_fields": [{ "from": "state", "to": "status_text" }]
            });
            let refused = executor
                .execute("update_schema", rename.clone())
                .await
                .unwrap();
            assert!(refused.is_error);
            // The code is how the next turn finds the change to agree to.
            assert_eq!(
                refused.result["code"],
                json!(crate::local_agent::agent_loop::SCHEMA_AGREEMENT_CODE)
            );
            let text = refused.result.to_string();
            assert!(
                text.contains("Not applied")
                    && text.contains(
                        "saved query \\\"Open tickets\\\" (filter on state, field `state`)"
                    )
                    && text.contains("force=true"),
                "{text}"
            );
            let names: Vec<String> = ns
                .get_schema_node("ticket")
                .await
                .unwrap()
                .unwrap()
                .fields
                .into_iter()
                .map(|f| f.name)
                .collect();
            assert_eq!(names, ["summary", "state"], "a refusal changes nothing");

            // Relabelling the display name keeps the key, so nothing is held.
            let relabel = executor
                .execute(
                    "update_schema",
                    json!({
                        "schema_id": "ticket",
                        "rename_fields": [{ "from": "state", "to": "state", "friendlyName": "Where it is" }]
                    }),
                )
                .await
                .unwrap();
            assert!(!relabel.is_error, "{}", relabel.result);

            let mut forced = rename;
            forced["force"] = json!(true);
            let done = executor.execute("update_schema", forced).await.unwrap();
            assert!(!done.is_error, "{}", done.result);

            // A core-protected field is not held for agreement: the schema
            // write refuses it whatever is agreed, and says so itself.
            ns.create_node(nodespace_core::models::Node::new(
                "query".to_string(),
                "Open tasks".to_string(),
                json!({
                    "target_type": "task",
                    "filters": [{
                        "type": "property", "operator": "equals",
                        "property": "status", "value": "open"
                    }]
                }),
            ))
            .await
            .unwrap();
            let built_in = executor
                .execute(
                    "update_schema",
                    json!({ "schema_id": "task", "remove_fields": ["status"] }),
                )
                .await
                .unwrap();
            assert!(built_in.is_error);
            assert!(
                built_in.result.get("code").is_none(),
                "a refusal no agreement can lift asks for none"
            );
            let text = built_in.result.to_string();
            assert!(
                !text.contains("force=true") && text.contains("protected"),
                "{text}"
            );
        }

        /// The write the reproducing turn was supposed to make. Asserts the
        /// property reaches storage, not merely that the call returned success —
        /// the distinction this whole issue turns on.
        #[tokio::test(flavor = "multi_thread")]
        async fn property_update_persists_and_reports_a_nonzero_count() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());
            let id = create_task(&executor, "Schedule chip upgrade on the Polestar").await;

            let result = executor
                .execute(
                    "update_node",
                    json!({ "id": id, "field_values": {"due_date": "2026-08-06"} }),
                )
                .await
                .unwrap();

            assert!(!result.is_error);
            assert_eq!(result.result["updated"], json!(true));
            assert_eq!(result.result["property_count"], json!(1));

            // The load-bearing assertion: read it back out of the store.
            let stored = executor
                .execute("get_node", json!({ "id": id }))
                .await
                .unwrap();
            assert_eq!(
                stored.result["properties"]["due_date"],
                json!("2026-08-06"),
                "the requested property must be readable from storage afterwards; got {}",
                stored.result
            );
            // The pre-existing property survives the merge.
            assert_eq!(stored.result["properties"]["status"], json!("in_progress"));
        }

        /// A flat (unknown-key) property is promoted into `field_values`, so it is
        /// a real change and must pass the gate even alongside identical
        /// content — the gate keys on "no properties after promotion", not on
        /// the raw shape the model happened to send.
        #[tokio::test(flavor = "multi_thread")]
        async fn flat_property_alongside_identical_content_is_not_treated_as_a_noop() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());
            let title = "Schedule chip upgrade on the Polestar";
            let id = create_task(&executor, title).await;

            let result = executor
                .execute(
                    "update_node",
                    json!({ "id": id, "content": title, "due_date": "2026-08-06" }),
                )
                .await
                .unwrap();

            assert!(!result.is_error);
            assert_eq!(result.result["property_count"], json!(1));

            let stored = executor
                .execute("get_node", json!({ "id": id }))
                .await
                .unwrap();
            assert_eq!(stored.result["properties"]["due_date"], json!("2026-08-06"));
        }

        /// A plain text note has no schema fields, so create_node persists it
        /// with zero properties — a complete success, not a dropped-particulars
        /// failure. Flagged `content_only` so the agent loop's no-op guard does
        /// not suppress a truthful confirmation of it.
        #[tokio::test(flavor = "multi_thread")]
        async fn create_node_without_properties_is_flagged_content_only() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);

            let result = executor
                .execute(
                    "create_node",
                    json!({"content": "Remember to call the vet", "node_type": "text"}),
                )
                .await
                .unwrap();

            assert!(!result.is_error);
            assert_eq!(result.result["property_count"], json!(0));
            assert_eq!(result.result["content_only"], json!(true));
        }

        /// Saving a skill returns its closest skills under `skill_comparison`, a
        /// save that changes nothing a skill is found by returns none, and a
        /// node that is no skill never does. With no embedding model loaded the
        /// save goes through and the result says the comparison could not run.
        #[tokio::test(flavor = "multi_thread")]
        async fn saving_a_skill_returns_its_comparison() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);

            let created = executor
                .execute(
                    "create_node",
                    json!({
                        "node_type": "skill",
                        "content": "Plan a trip",
                        "field_values": {"use_for": "Planning a holiday"}
                    }),
                )
                .await
                .unwrap();
            assert!(!created.is_error, "{:?}", created.result);
            assert_eq!(
                created.result[SKILL_COMPARISON_KEY]["unavailable"],
                json!("the embedding model is not loaded")
            );
            let id = created.result["id"].as_str().unwrap().to_string();

            let text_changed = executor
                .execute(
                    "update_node",
                    json!({"id": id, "field_values": {"use_for": "Planning a long holiday"}}),
                )
                .await
                .unwrap();
            assert!(!text_changed.is_error, "{:?}", text_changed.result);
            assert!(text_changed.result.get(SKILL_COMPARISON_KEY).is_some());

            let unchanged = executor
                .execute(
                    "update_node",
                    json!({"id": id, "field_values": {"use_for": "Planning a long holiday"}}),
                )
                .await
                .unwrap();
            assert!(
                unchanged.result.get(SKILL_COMPARISON_KEY).is_none(),
                "an update that changes nothing a skill is found by returns no list"
            );

            let note = executor
                .execute(
                    "create_node",
                    json!({"content": "A note", "node_type": "text"}),
                )
                .await
                .unwrap();
            assert!(note.result.get(SKILL_COMPARISON_KEY).is_none());
        }

        /// A create_node call that leaves out one of its two required arguments is
        /// refused with the way to retry: add the missing one and keep the other.
        /// The model otherwise swaps one gap for the other.
        #[tokio::test(flavor = "multi_thread")]
        async fn create_node_refusal_names_the_argument_to_add_and_the_one_to_keep() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);

            let no_type = executor
                .execute(
                    "create_node",
                    json!({"content": "Review the sync protocol spec", "field_values": {}}),
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(no_type.contains("missing field `node_type`"), "{no_type}");
            assert!(no_type.contains("keeping 'content'"), "{no_type}");

            let no_content = executor
                .execute(
                    "create_node",
                    json!({"node_type": "task", "field_values": {}}),
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(no_content.contains("'content' is required"), "{no_content}");
            assert!(no_content.contains("keeping 'node_type'"), "{no_content}");
        }

        /// A field name written as words joined by hyphens is stored in snake_case
        /// and the result says so, instead of refusing the call the model then
        /// repeats unchanged.
        #[tokio::test(flavor = "multi_thread")]
        async fn create_schema_stores_a_hyphenated_field_name_in_snake_case() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);

            let result = executor
                .execute(
                    "create_schema",
                    json!({
                        "name": "Api Deprecation Notice",
                        "fields": [
                            {"name": "deprecation-date", "type": "date"},
                            {"name": "replaces_with", "type": "text"},
                        ],
                    }),
                )
                .await
                .unwrap();

            assert!(!result.is_error, "{:?}", result.result);
            let notes = result.result["notes"].to_string();
            assert!(
                notes.contains("'deprecation-date' was stored as 'deprecation_date'"),
                "{notes}"
            );
        }

        /// ...whereas a create that DID supply properties carries no such flag,
        /// so a zero count there still reads as dropped particulars.
        #[tokio::test(flavor = "multi_thread")]
        async fn create_node_with_properties_is_not_flagged_content_only() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);

            let result = executor
                .execute(
                    "create_node",
                    json!({
                        "content": "Buy milk",
                        "node_type": "task",
                        "field_values": {"status": "in_progress"},
                    }),
                )
                .await
                .unwrap();

            assert!(!result.is_error);
            assert!(result.result.get("content_only").is_none());
        }

        /// The pre-existing both-absent guard is unchanged.
        #[tokio::test(flavor = "multi_thread")]
        async fn id_only_call_is_still_rejected() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns);
            let id = create_task(&executor, "Buy milk").await;

            let err = executor
                .execute("update_node", json!({ "id": id }))
                .await
                .expect_err("an id-only call must be rejected");
            assert!(matches!(err, ToolError::InvalidArguments { .. }));
        }

        /// A field the schema marks `system` is written by the code that
        /// maintains it, so the agent's tools refuse it on create and update,
        /// naming the field and the type.
        #[tokio::test(flavor = "multi_thread")]
        async fn an_agent_tool_cannot_write_a_system_field() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());
            let play_id = ns
                .create_node(nodespace_core::models::Node::new(
                    "play".to_string(),
                    "A play".to_string(),
                    json!({ "rules": [] }),
                ))
                .await
                .unwrap();
            let err = executor
                .execute(
                    "update_node",
                    json!({ "id": play_id, "field_values": {"suspended_at": "2026-10-02T10:00:00Z"} }),
                )
                .await
                .expect_err("a suspension is the engine's");
            assert!(err.to_string().contains("suspended_at"), "{err:?}");

            let chat_id = ns
                .create_node(nodespace_core::models::Node::new(
                    "query".to_string(),
                    "A query".to_string(),
                    json!({ "generated_by": "user" }),
                ))
                .await
                .unwrap();
            let err = executor
                .execute(
                    "update_node",
                    json!({ "id": chat_id, "field_values": {"execution_count": 99} }),
                )
                .await
                .expect_err("an execution count is the query runner's");
            let message = err.to_string();
            assert!(
                message.contains("'execution_count'") && message.contains("'query'"),
                "{message}"
            );
            let stored = ns.get_node(&chat_id).await.unwrap().unwrap();
            assert!(stored.properties["query"]
                .get("execution_count")
                .is_none_or(|v| v.as_u64() != Some(99)));
        }

        /// An agent tool cannot write a conversation record, so it cannot forge a
        /// confirmation card and its answer.
        #[tokio::test(flavor = "multi_thread")]
        async fn an_agent_cannot_create_or_update_a_chat_message() {
            let (ns, _tmp) = make_test_service().await;
            let executor = plain_executor(ns.clone());
            let forged = json!({
                "node_type": "ai-chat-message",
                "content": "run `rm`",
                "field_values": {"role": "assistant", "part_kind": "confirmation",
                                 "confirmation_status": "allowed"}
            });
            let err = executor.execute("create_node", forged).await.unwrap_err();
            assert!(
                matches!(&err, ToolError::InvalidArguments { tool, reason }
                if tool == "create_node" && reason.contains("written by NodeSpace")),
                "{err:?}"
            );
            // A spelling that is not the type's own is not another way in: it is
            // refused as the type or as an unknown one.
            for alias in [
                "AI-CHAT-MESSAGE",
                "Ai-Chat-Message",
                " ai-chat-message",
                "ai-chat-message ",
            ] {
                let attempt = executor
                    .execute(
                        "create_node",
                        json!({"node_type": alias, "content": "x",
                               "field_values": {"role": "assistant"}}),
                    )
                    .await;
                assert!(attempt.is_err(), "{alias:?} was accepted: {attempt:?}");
            }
            let chat = executor
                .execute(
                    "create_node",
                    json!({"node_type": "ai-chat-native", "content": "x"}),
                )
                .await
                .unwrap_err();
            assert!(matches!(chat, ToolError::InvalidArguments { .. }));

            // An existing message is not changed either.
            let chat_id = ns
                .create_node(nodespace_core::models::Node::new(
                    "ai-chat-native".to_string(),
                    "Chat".to_string(),
                    json!({"agent": "nodespace", "turn_status": "idle"}),
                ))
                .await
                .unwrap();
            let card_id = ns
                .create_node_with_parent(nodespace_core::services::CreateNodeParams {
                    id: None,
                    node_type: "ai-chat-message".to_string(),
                    content: "run `git`".to_string(),
                    parent_id: Some(chat_id),
                    position: nodespace_core::services::InsertPositionOwned::End,
                    properties: json!({"role": "assistant"}),
                    lifecycle_status: None,
                })
                .await
                .unwrap();
            let err = executor
                .execute("update_node", json!({"id": card_id, "content": "run `rm`"}))
                .await
                .unwrap_err();
            assert!(
                matches!(&err, ToolError::InvalidArguments { tool, .. } if tool == "update_node"),
                "{err:?}"
            );
            // Ordinary records are unaffected.
            assert!(executor
                .execute(
                    "create_node",
                    json!({"node_type": "text", "content": "a note"})
                )
                .await
                .is_ok());
        }
    }

    #[test]
    fn create_node_schema_requires_type_but_not_content() {
        let def = def_create_node();
        let required = def.parameters_schema["required"]
            .as_array()
            .expect("required must be array");
        // A type with a title_template rejects content, so it cannot be required.
        assert!(!required.contains(&json!("content")));
        assert!(required.contains(&json!("node_type")));
    }

    #[test]
    fn create_node_description_says_an_undeclared_key_is_refused() {
        let def = def_create_node();
        let d = def.description.as_str();
        assert!(
            d.contains("is refused"),
            "must say an undeclared key is refused"
        );
        assert!(
            d.contains("offer to add the field to the type as a separate request"),
            "must tell the model to offer the field as a separate request"
        );
        assert!(
            d.contains("never add the field yourself"),
            "must forbid the model adding the field itself"
        );
        assert!(
            !d.contains("depends_on") && !d.contains("rather than dropped"),
            "the example must not pass an undeclared key or say one is kept"
        );
    }

    #[test]
    fn create_relationship_schema_requires_all_three() {
        let def = def_create_relationship();
        let required = def.parameters_schema["required"]
            .as_array()
            .expect("required must be array");
        assert!(required.contains(&json!("from_id")));
        assert!(required.contains(&json!("to_id")));
        assert!(required.contains(&json!("relationship_type")));
    }

    // -- error_result / ok_result helpers --

    #[test]
    fn a_missing_node_on_a_write_is_a_typed_unresolved_id() {
        let missing = || OpsError::NotFound {
            id: "Anoop's ID here".to_string(),
        };
        assert!(matches!(
            ops_error_to_tool(missing(), "create_relationship"),
            ToolError::UnresolvedId { ref id, .. } if id == "Anoop's ID here"
        ));
        // A missing collection is not a node id.
        assert!(matches!(
            ops_error_to_tool(
                OpsError::CollectionNotFound {
                    name: "Projects".to_string()
                },
                "update_node"
            ),
            ToolError::ExecutionFailed(_)
        ));
        // A read of a missing node stays an ordinary failure.
        assert!(matches!(
            ops_error_to_tool(missing(), "get_node"),
            ToolError::ExecutionFailed(_)
        ));
    }

    #[test]
    fn error_result_is_flagged() {
        let r = error_result("id1", "test", "something went wrong");
        assert!(r.is_error);
        assert_eq!(r.name, "test");
        assert_eq!(r.tool_call_id, "id1");
        assert!(r.result["error"]
            .as_str()
            .unwrap()
            .contains("something went wrong"));
    }

    #[test]
    fn ok_result_not_flagged() {
        let r = ok_result("id1", "test", json!({"key": "val"}));
        assert!(!r.is_error);
        assert_eq!(r.result["key"], "val");
    }

    // -- AgentToolExecutor trait: unknown tool --

    #[tokio::test]
    async fn execute_unknown_tool_returns_error() {
        let executor = test_executor();
        let result = executor.execute("nonexistent_tool", json!({})).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            ToolError::UnknownTool(name) => assert_eq!(name, "nonexistent_tool"),
            other => panic!("Expected UnknownTool, got {:?}", other),
        }
    }

    // -- Validation: tools requiring arguments fail gracefully without services --

    #[tokio::test]
    async fn search_nodes_missing_query_fails_on_node_service_not_args() {
        // query alone defaulting to "" no longer makes this an InvalidArguments
        // case; test_executor() has no node service, so it now fails one layer
        // deeper (ExecutionFailed), proving args parsing succeeded.
        let executor = test_executor();
        let result = executor.execute("search_nodes", json!({})).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            ToolError::ExecutionFailed(reason) => {
                assert!(reason.contains("Node service unavailable"));
            }
            other => panic!("Expected ExecutionFailed, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn get_node_missing_id() {
        let executor = test_executor();
        let result = executor.execute("get_node", json!({})).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            ToolError::InvalidArguments { tool, .. } => {
                assert_eq!(tool, "get_node");
            }
            other => panic!("Expected InvalidArguments, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn create_node_missing_required() {
        let executor = test_executor();
        // Missing node_type (required field)
        let result = executor
            .execute("create_node", json!({"content": "My node"}))
            .await;
        assert!(result.is_err());
        match result.unwrap_err() {
            ToolError::InvalidArguments { tool, reason } => {
                assert_eq!(tool, "create_node");
                assert!(reason.contains("node_type"));
            }
            other => panic!("Expected InvalidArguments, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn create_node_missing_type() {
        let executor = test_executor();
        let result = executor
            .execute("create_node", json!({"title": "Test"}))
            .await;
        assert!(result.is_err());
        match result.unwrap_err() {
            ToolError::InvalidArguments { tool, reason } => {
                assert_eq!(tool, "create_node");
                assert!(reason.contains("node_type"));
            }
            other => panic!("Expected InvalidArguments, got {:?}", other),
        }
    }

    /// The scenario-4 defect: the model calls `create_node` with an invented
    /// `node_type` (a display name, a paraphrase of a real schema id) instead
    /// of copying the id from EXISTING SCHEMAS. Before this fix the call
    /// SUCCEEDED — CustomNodeBehavior accepts any type string — so the node
    /// was stored as a bare shell with every supplied property silently
    /// dropped, and the model was told the write succeeded. It must now
    /// surface as a loud tool error instead, naming the bad id, so the model
    /// can retry against the real schema rather than lose the data.
    #[tokio::test]
    async fn create_node_rejects_unknown_node_type() {
        use nodespace_core::db::SqliteStore;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let mut store: Arc<SqliteStore> =
            Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let ns = Arc::new(NodeService::new(&mut store).await.unwrap());
        let executor = GraphToolExecutor {
            node_service: Some(ns),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };
        // The real schema id ("equipment-item") is never created — only the
        // invented display name is attempted, matching the traced failure.
        let result = executor
            .execute(
                "create_node",
                json!({
                    "content": "Laser cutter",
                    "node_type": "Equipment Item Tracker",
                    "field_values": { "replacement_cost": 2400 },
                }),
            )
            .await;

        assert!(result.is_err(), "expected an error, got {:?}", result);
        match result.unwrap_err() {
            ToolError::ExecutionFailed(reason) => {
                assert!(
                    reason.contains("Equipment Item Tracker"),
                    "error should name the offending node_type, got: {reason}"
                );
            }
            other => panic!("Expected ExecutionFailed, got {:?}", other),
        }
    }

    /// `update_node` with `dry_run` reports what the rules would say and
    /// writes nothing: a rejection carries the rule's message, play and
    /// name, the node keeps its fields and version, and the call is not
    /// counted as a write the turn made. The flag is the tool's own
    /// parameter, never promoted into the node's fields.
    #[tokio::test]
    async fn update_node_dry_run_reports_the_rules_verdict_and_writes_nothing() {
        use nodespace_core::db::SqliteStore;
        use nodespace_core::models::Node;
        use nodespace_core::playbook::core_plays::TASK_BLOCKERS_PLAY_ID;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let mut store: Arc<SqliteStore> =
            Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let ns = Arc::new(NodeService::new(&mut store).await.unwrap());
        // The seeded task-blockers Play, live on the write path.
        let lifecycle = Arc::new(std::sync::RwLock::new(
            nodespace_core::playbook::PlaybookLifecycleManager::new(),
        ));
        let play = ns.get_node(TASK_BLOCKERS_PLAY_ID).await.unwrap().unwrap();
        lifecycle.write().unwrap().activate_play(&play).unwrap();
        ns.set_playbook_lifecycle(lifecycle);

        let task = |title: &str| {
            Node::new(
                "task".to_string(),
                title.to_string(),
                json!({ "status": "open" }),
            )
        };
        let blocker = ns.create_node(task("blocker")).await.unwrap();
        let blocked = ns.create_node(task("blocked")).await.unwrap();
        ns.create_relationship(&blocker, "blocks", &blocked, json!({}))
            .await
            .unwrap();
        let executor = GraphToolExecutor {
            node_service: Some(ns.clone()),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };
        let start = |id: &str| json!({ "id": id, "field_values": { "status": "in_progress" }, "dry_run": true });

        let rejected = executor
            .execute("update_node", start(&blocked))
            .await
            .expect("a predicted rejection is an answer, not a failure");
        assert!(!rejected.is_error);
        assert_eq!(rejected.result["dry_run"], true);
        assert_eq!(rejected.result["allowed"], false);
        assert_eq!(rejected.result["id"], node_uri(&blocked));
        assert_eq!(
            rejected.result["rejected_by"]["play_id"],
            TASK_BLOCKERS_PLAY_ID
        );
        assert_eq!(
            rejected.result["rejected_by"]["rule_name"],
            "reject-starting-a-blocked-task"
        );
        assert!(rejected.result["rejected_by"]["message"]
            .as_str()
            .unwrap()
            .contains("blocked by a task that is not finished"));
        // Nothing in the result reads as a completed update.
        assert!(rejected.result.get("updated").is_none());
        assert!(rejected.result["note"]
            .as_str()
            .unwrap()
            .contains("Nothing was written"));

        let allowed = executor
            .execute("update_node", start(&blocker))
            .await
            .unwrap();
        assert_eq!(allowed.result["allowed"], true);
        assert!(allowed.result.get("rejected_by").is_none());

        for id in [&blocker, &blocked] {
            let node = ns.get_node(id).await.unwrap().unwrap();
            assert_eq!(node.version, 1, "a dry run changes no version");
            assert_eq!(node.properties["task"]["status"], "open");
            assert!(
                node.properties["task"].get("dry_run").is_none(),
                "dry_run is not a field: {}",
                node.properties
            );
        }

        // A dry run is no evidence that the turn wrote anything.
        assert!(!is_write_call("update_node", &start(&blocker)));
        assert!(is_write_call(
            "update_node",
            &json!({ "id": blocker, "field_values": { "status": "in_progress" } })
        ));
        assert!(is_write_call(
            "update_node",
            &json!({ "id": blocker, "content": "x", "dry_run": false })
        ));
        assert!(!is_write_call("get_node", &json!({ "id": blocker })));
        // The flag is update_node's alone: on another write tool it is a
        // stray argument, and the call is the write it names.
        assert!(is_write_call(
            "create_node",
            &json!({ "node_type": "task", "content": "x", "dry_run": true })
        ));

        let def = Tool::UpdateNode.definition();
        assert_eq!(
            def.parameters_schema["properties"]["dry_run"]["type"],
            "boolean"
        );
        let required = def.parameters_schema["required"].as_array().unwrap();
        assert!(!required.contains(&json!("dry_run")));
    }

    /// `update_node` and `update_task_status` write only at the version the
    /// call names; a stale one is refused with what to do next, and a call
    /// naming none applies to whatever is current. `version` is the tool's
    /// own parameter, never promoted into the node's fields.
    #[tokio::test]
    async fn update_tools_write_only_at_the_version_named() {
        use nodespace_core::db::SqliteStore;
        use nodespace_core::models::Node;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let mut store: Arc<SqliteStore> =
            Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let ns = Arc::new(NodeService::new(&mut store).await.unwrap());
        let id = ns
            .create_node(Node::new(
                "task".to_string(),
                "a task".to_string(),
                json!({ "status": "open" }),
            ))
            .await
            .unwrap();
        let executor = GraphToolExecutor {
            node_service: Some(ns.clone()),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };
        let refused =
            |result: Result<ToolResult, ToolError>, tool: &str, given: i64, now: i64| match result
                .expect_err("a stale version must be refused")
            {
                ToolError::ExecutionFailed(reason) => {
                    for part in [
                        format!("{tool} was refused"),
                        id.clone(),
                        format!("version {given} was given"),
                        format!("now at version {now}"),
                        "Nothing was written".to_string(),
                        "get_node".to_string(),
                    ] {
                        assert!(reason.contains(&part), "missing {part:?}: {reason}");
                    }
                    assert!(!reason.contains("  "), "stray whitespace: {reason:?}");
                }
                other => panic!("expected ExecutionFailed, got {other:?}"),
            };

        // The version read is still current: the write lands.
        executor
            .execute(
                "update_node",
                json!({"id": id, "field_values": {"status": "in_progress"}, "version": 1}),
            )
            .await
            .expect("version 1 is current");

        // A second caller that read version 1 is refused, through either tool.
        refused(
            executor
                .execute(
                    "update_node",
                    json!({"id": id, "field_values": {"status": "done"}, "version": 1}),
                )
                .await,
            "update_node",
            1,
            2,
        );
        refused(
            executor
                .execute(
                    "update_task_status",
                    json!({"id": id, "status": "done", "version": 1}),
                )
                .await,
            "update_task_status",
            1,
            2,
        );
        let node = ns.get_node(&id).await.unwrap().unwrap();
        assert_eq!(node.version, 2, "a refused write changes nothing");
        assert_eq!(node.properties["task"]["status"], "in_progress");
        assert!(
            node.properties["task"].get("version").is_none(),
            "version is not a field: {}",
            node.properties
        );

        // The current version lands; no version applies to what is there.
        executor
            .execute(
                "update_task_status",
                json!({"id": id, "status": "done", "version": 2}),
            )
            .await
            .expect("version 2 is current");
        executor
            .execute("update_node", json!({"id": id, "content": "renamed"}))
            .await
            .expect("no version: as before");
        assert_eq!(ns.get_node(&id).await.unwrap().unwrap().version, 4);

        for tool in [Tool::UpdateNode, Tool::UpdateTaskStatus] {
            let def = tool.definition();
            assert_eq!(
                def.parameters_schema["properties"]["version"]["type"], "integer",
                "{}",
                def.name
            );
            let required = def.parameters_schema["required"].as_array().unwrap();
            assert!(!required.contains(&json!("version")), "{}", def.name);
        }
    }

    /// Stage 1 names exactly the seeded registry's skills, sorted — the set
    /// retrieval searches, so every name offered is one it can return.
    #[tokio::test]
    async fn skill_names_lists_every_seeded_skill_sorted() {
        use nodespace_core::db::SqliteStore;
        use nodespace_core::markdown::prepare_nodes_from_template;
        use nodespace_core::services::node_service::CreateNodeParams;
        use nodespace_core::services::InsertPositionOwned;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let mut store: Arc<SqliteStore> =
            Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let ns = Arc::new(NodeService::new(&mut store).await.unwrap());
        let templates = crate::skill_pipeline::seed_skill_nodes();
        for tmpl in &templates {
            for p in prepare_nodes_from_template(tmpl).unwrap() {
                ns.create_node_with_parent(CreateNodeParams {
                    id: Some(p.id),
                    node_type: p.node_type,
                    content: p.content,
                    parent_id: p.parent_id,
                    position: InsertPositionOwned::End,
                    properties: p.properties,
                    lifecycle_status: None,
                })
                .await
                .unwrap();
            }
        }
        let executor = GraphToolExecutor {
            node_service: Some(ns),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };

        let mut expected: Vec<String> = templates.into_iter().map(|t| t.title).collect();
        expected.sort();
        assert_eq!(executor.skill_names().await, expected);
    }

    #[tokio::test]
    async fn skill_names_is_empty_without_a_node_service() {
        assert!(test_executor().skill_names().await.is_empty());
    }

    /// Stage 1 is offered the user's types by display name. Not the core
    /// ones, which it knows from the registry, and not an archived one.
    #[tokio::test]
    async fn user_type_names_lists_the_users_active_schemas_and_no_core_ones() {
        use nodespace_core::db::SqliteStore;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let mut store: Arc<SqliteStore> =
            Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let ns = Arc::new(NodeService::new(&mut store).await.unwrap());
        for name in ["Vendor", "Incident Report", "Retired Type"] {
            handle_create_schema(&ns, json!({ "name": name, "fields": [] }))
                .await
                .expect("schema must be created");
        }
        let retired = ns
            .get_all_schemas()
            .await
            .unwrap()
            .into_iter()
            .find(|schema| schema.envelope.content == "Retired Type")
            .expect("the schema was created")
            .envelope;
        ns.update_node(
            &retired.id,
            retired.version,
            nodespace_core::models::NodeUpdate::new().with_lifecycle_status("archived".to_string()),
        )
        .await
        .expect("archiving the schema");
        let executor = GraphToolExecutor {
            node_service: Some(ns),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };

        let mut names = executor.user_type_names().await;
        names.sort();
        assert_eq!(names, ["Incident Report", "Vendor"]);
    }

    #[tokio::test]
    async fn user_type_names_is_empty_without_a_node_service() {
        assert!(test_executor().user_type_names().await.is_empty());
    }

    #[tokio::test]
    async fn update_node_missing_id() {
        let executor = test_executor();
        let result = executor
            .execute("update_node", json!({"title": "new"}))
            .await;
        assert!(result.is_err());
        match result.unwrap_err() {
            ToolError::InvalidArguments { tool, .. } => {
                assert_eq!(tool, "update_node");
            }
            other => panic!("Expected InvalidArguments, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn update_node_no_changes() {
        let executor = test_executor();
        let result = executor
            .execute("update_node", json!({"id": "node-1"}))
            .await;
        assert!(result.is_err());
        match result.unwrap_err() {
            ToolError::InvalidArguments { tool, reason } => {
                assert_eq!(tool, "update_node");
                assert!(reason.contains("At least one"));
            }
            other => panic!("Expected InvalidArguments, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn create_relationship_missing_fields() {
        let executor = test_executor();
        let result = executor
            .execute("create_relationship", json!({"from_id": "a"}))
            .await;
        assert!(result.is_err());
        match result.unwrap_err() {
            ToolError::InvalidArguments { tool, .. } => {
                assert_eq!(tool, "create_relationship");
            }
            other => panic!("Expected InvalidArguments, got {:?}", other),
        }
    }

    /// `delete_node` never deletes: it returns what would go, held for the
    /// user to confirm (see `deletion_confirmation`).
    #[tokio::test]
    async fn delete_node_holds_the_delete_and_leaves_the_node() {
        use nodespace_core::db::SqliteStore;
        use nodespace_core::services::{CreateNodeParams, InsertPositionOwned};
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let mut store: Arc<SqliteStore> =
            Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let ns = Arc::new(NodeService::new(&mut store).await.unwrap());
        let params = |content: &str, parent: Option<&str>| CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: content.to_string(),
            parent_id: parent.map(str::to_string),
            position: InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };
        let plan = ns
            .create_node_with_parent(params("Plan", None))
            .await
            .unwrap();
        ns.create_node_with_parent(params("Step", Some(&plan)))
            .await
            .unwrap();
        let executor = GraphToolExecutor {
            node_service: Some(ns.clone()),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };

        let result = executor
            .execute("delete_node", json!({ "id": node_uri(&plan) }))
            .await
            .unwrap();

        assert!(!result.is_error, "{}", result.result);
        assert!(super::super::deletion_confirmation::is_held_deletion(
            &result.result
        ));
        assert_eq!(result.result["descendant_count"], 1);
        assert!(ns.get_node(&plan).await.unwrap().is_some());

        let missing = executor
            .execute("delete_node", json!({ "id": "no-such-node" }))
            .await;
        assert!(
            missing.is_err(),
            "a missing node cannot be held for deletion"
        );
    }

    /// An executor over a fresh database holding one text node with
    /// `content`, and that node's id.
    async fn executor_with_text_node(
        tmp: &tempfile::TempDir,
        content: &str,
    ) -> (GraphToolExecutor, Arc<NodeService>, String) {
        use nodespace_core::db::SqliteStore;
        use nodespace_core::services::{CreateNodeParams, InsertPositionOwned};

        let mut store: Arc<SqliteStore> =
            Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let ns = Arc::new(NodeService::new(&mut store).await.unwrap());
        let node = ns
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: content.to_string(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let executor = GraphToolExecutor {
            node_service: Some(ns.clone()),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };
        (executor, ns, node)
    }

    /// The comment tools add, reply to, edit and read comments through the
    /// core comment operations, with their refusals, and leave the node they
    /// are on as it was. A read carries the count in both formats and the
    /// comments' text only when asked for.
    #[tokio::test]
    async fn comment_tools_write_and_read_comments_without_changing_the_node() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (executor, ns, node) =
            executor_with_text_node(&tmp, "Ship the **rollout** after the review and the review")
                .await;
        let before = ns.get_node(&node).await.unwrap().unwrap();

        let read = executor
            .execute("get_node", json!({ "id": node }))
            .await
            .unwrap();
        assert_eq!(
            read.result["comment_count"],
            json!({ "comments": 0, "replies": 0, "lost_highlights": 0 })
        );
        assert!(read.result.get("comments").is_none());

        let whole = executor
            .execute(
                "add_comment",
                json!({ "node_id": node_uri(&node), "content": "Who signs off?" }),
            )
            .await
            .unwrap();
        assert!(!whole.is_error, "{}", whole.result);
        let comment_id = whole.result["id"].as_str().unwrap().to_string();
        assert_eq!(whole.result["quote"], Value::Null);

        // The quote is read in the displayed text, without the markdown.
        let ranged = executor
            .execute(
                "add_comment",
                json!({ "node_id": node, "content": "Which one?", "quote": "rollout" }),
            )
            .await
            .unwrap();
        assert!(!ranged.is_error, "{}", ranged.result);
        for (quote, says) in [
            ("launch", "does not occur"),
            ("the review", "occurs 2 times"),
        ] {
            let refused = executor
                .execute(
                    "add_comment",
                    json!({ "node_id": node, "content": "x", "quote": quote }),
                )
                .await
                .expect_err("a quote that is absent or repeated is refused");
            assert!(refused.to_string().contains(says), "{refused}");
        }

        let reply = executor
            .execute(
                "reply_to_comment",
                json!({ "comment_id": comment_id, "content": "The release lead." }),
            )
            .await
            .unwrap();
        assert!(!reply.is_error, "{}", reply.result);
        let reply_id = reply.result["id"].as_str().unwrap().to_string();
        executor
            .execute(
                "reply_to_comment",
                json!({ "comment_id": reply_id, "content": "x" }),
            )
            .await
            .expect_err("a reply cannot be replied to");

        let edited = executor
            .execute(
                "edit_comment",
                json!({ "id": comment_id, "content": "Who signs off on it?" }),
            )
            .await
            .unwrap();
        assert_eq!(edited.result["version"], 2);
        executor
            .execute(
                "edit_comment",
                json!({ "id": comment_id, "content": "stale", "version": 1 }),
            )
            .await
            .expect_err("an edit at a version the comment has moved past is refused");
        executor
            .execute("edit_comment", json!({ "id": node, "content": "x" }))
            .await
            .expect_err("a node that is not a comment is not edited as one");

        let read = executor
            .execute("get_node", json!({ "id": node, "comments": true }))
            .await
            .unwrap();
        assert_eq!(
            read.result["comment_count"],
            json!({ "comments": 2, "replies": 1, "lost_highlights": 0 })
        );
        // On one node, the comment on part of its text comes first, as
        // `nodespace node get --comments` lists them; each names the node.
        let comments = read.result["comments"].as_array().unwrap();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0]["quote"], "rollout");
        assert_eq!(comments[0]["highlight_lost"], false);
        assert_eq!(comments[1]["id"], json!(comment_id));
        assert_eq!(comments[1]["content"], "Who signs off on it?");
        assert_eq!(comments[1]["quote"], Value::Null);
        assert_eq!(comments[1]["author"], Value::Null);
        assert_eq!(comments[1]["replies"][0]["content"], "The release lead.");
        for comment in comments {
            assert_eq!(comment["node_id"], json!(node_uri(&node)), "{comment}");
        }

        let markdown = executor
            .execute("get_node", json!({ "id": node, "format": "markdown" }))
            .await
            .unwrap();
        assert_eq!(markdown.result["comment_count"]["comments"], 2);
        assert!(markdown.result.get("comments").is_none());

        let context = executor
            .execute("get_node_context", json!({ "id": node }))
            .await
            .unwrap();
        assert_eq!(context.result["node"]["comment_count"]["replies"], 1);
        assert!(!context.result.to_string().contains("Who signs off"));

        let after = ns.get_node(&node).await.unwrap().unwrap();
        assert_eq!(
            (after.content, after.version),
            (before.content, before.version)
        );
    }

    /// `delete_comment` holds the delete for the user's yes, as `delete_node`
    /// does, and refuses a node that is not a comment or a reply before
    /// holding anything; the confirmed delete takes the comment's replies.
    #[tokio::test]
    async fn delete_comment_holds_the_delete_and_refuses_other_nodes() {
        use super::super::deletion_confirmation::{
            execute_confirmed, held_deletions, is_held_deletion,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let (executor, ns, node) = executor_with_text_node(&tmp, "Plan the offsite").await;
        let comment = ns.create_comment(&node, "Which week?", None).await.unwrap();
        ns.reply_to_comment(&comment, "The second.").await.unwrap();

        executor
            .execute("delete_comment", json!({ "id": node }))
            .await
            .expect_err("the node a comment is on is not deleted as a comment");

        let held = executor
            .execute("delete_comment", json!({ "id": node_uri(&comment) }))
            .await
            .unwrap();
        assert!(is_held_deletion(&held.result), "{}", held.result);
        assert_eq!(held.result["descendant_count"], 1);
        assert!(held.result["message"]
            .as_str()
            .unwrap()
            .contains("call delete_comment"));
        assert_eq!(ns.count_comments(&node).await.unwrap().comments, 1);

        let record = crate::agent_types::ToolExecutionRecord {
            tool_call_id: held.tool_call_id.clone(),
            name: "delete_comment".into(),
            args: json!({ "id": comment }),
            result: held.result.clone(),
            is_error: false,
            duration_ms: 0,
        };
        let outcome = execute_confirmed(&ns, &held_deletions(&[record])).await;
        assert_eq!(outcome.stopped, None);
        assert_eq!(outcome.deleted[0].1, 2, "the comment and its reply");
        let count = ns.count_comments(&node).await.unwrap();
        assert_eq!((count.comments, count.replies), (0, 0));
        assert!(ns.get_node(&node).await.unwrap().is_some());

        // A reply is deleted alone: its comment and the other reply stay.
        let comment = ns
            .create_comment(&node, "Who books it?", None)
            .await
            .unwrap();
        let first = ns.reply_to_comment(&comment, "Dana.").await.unwrap();
        ns.reply_to_comment(&comment, "Or Sam.").await.unwrap();
        let held = executor
            .execute("delete_comment", json!({ "id": first }))
            .await
            .unwrap();
        assert_eq!(held.result["descendant_count"], 0);
        let record = crate::agent_types::ToolExecutionRecord {
            tool_call_id: held.tool_call_id.clone(),
            name: "delete_comment".into(),
            args: json!({ "id": first }),
            result: held.result.clone(),
            is_error: false,
            duration_ms: 0,
        };
        let outcome = execute_confirmed(&ns, &held_deletions(&[record])).await;
        assert_eq!(outcome.deleted[0].1, 1, "the reply alone");
        let count = ns.count_comments(&node).await.unwrap();
        assert_eq!((count.comments, count.replies), (1, 1));

        // An id that names no node is the model's to resolve, as for any write.
        let missing = executor
            .execute(
                "delete_comment",
                json!({ "id": "nodespace://00000000-0000-4000-8000-000000000000" }),
            )
            .await
            .expect_err("no such comment");
        assert!(
            matches!(missing, ToolError::UnresolvedId { .. }),
            "{missing:?}"
        );
    }

    /// A stale edit to a comment says to re-read the comments where the
    /// skill reads them, on the node the comment is on, not get_node_context.
    #[tokio::test]
    async fn a_stale_comment_edit_names_the_read_the_skill_teaches() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (executor, ns, node) = executor_with_text_node(&tmp, "Plan the offsite").await;
        let comment = ns.create_comment(&node, "Which week?", None).await.unwrap();
        let version = ns.get_node(&comment).await.unwrap().unwrap().version;
        ns.edit_comment(&comment, version, "Which week in May?")
            .await
            .unwrap();
        let refused = executor
            .execute(
                "edit_comment",
                json!({ "id": comment, "content": "Which day?", "version": version }),
            )
            .await
            .expect_err("a stale version is refused");
        let message = refused.to_string();
        assert!(
            message.contains("get_node and comments=true") && !message.contains("get_node_context"),
            "{message}"
        );
    }

    /// A cardinality-one end replaces rather than rejects, so reassigning a
    /// task must tell the model who lost it — otherwise "assign this to Bob"
    /// silently unassigns Alice and the model reports a plain create.
    #[tokio::test]
    async fn create_relationship_reports_replaced_edge() {
        use nodespace_core::db::SqliteStore;
        use nodespace_core::services::{CreateNodeParams, InsertPositionOwned};
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let mut store: Arc<SqliteStore> =
            Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let ns = Arc::new(NodeService::new(&mut store).await.unwrap());
        let mut ids = Vec::new();
        for (node_type, content) in [("person", ""), ("person", ""), ("task", "Ship it")] {
            ids.push(
                ns.create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: node_type.to_string(),
                    content: content.to_string(),
                    parent_id: None,
                    position: InsertPositionOwned::End,
                    properties: json!({}),
                    lifecycle_status: None,
                })
                .await
                .unwrap(),
            );
        }
        let (alice, bob, task) = (&ids[0], &ids[1], &ids[2]);
        let executor = GraphToolExecutor {
            node_service: Some(ns),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };

        let first = executor
            .execute(
                "create_relationship",
                json!({ "from_id": alice, "to_id": task, "relationship_type": "tasks" }),
            )
            .await
            .unwrap();
        assert!(
            first.result.get("replaced").is_none(),
            "a plain create reports no replacement: {}",
            first.result
        );

        let second = executor
            .execute(
                "create_relationship",
                json!({ "from_id": bob, "to_id": task, "relationship_type": "tasks" }),
            )
            .await
            .unwrap();
        assert_eq!(
            second.result["replaced"],
            json!([{
                "from_id": node_uri(alice),
                "to_id": node_uri(task),
                "type": "tasks",
            }]),
            "the evicted assignment must be named: {}",
            second.result
        );
        assert!(second.result["note"].is_string());
    }

    /// A write through an `in` declaration's name is stored as the forward
    /// edge. The result must report it that way — byte-for-byte what a later
    /// write's `replaced` names it as — or the chat record cannot tell that the
    /// later write evicted it.
    #[tokio::test]
    async fn create_relationship_through_in_name_reports_the_stored_edge() {
        use nodespace_core::db::SqliteStore;
        use nodespace_core::models::Node;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let mut store: Arc<SqliteStore> =
            Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let ns = Arc::new(NodeService::new(&mut store).await.unwrap());
        handle_create_schema(
            &ns,
            json!({
                "name": "seam-adr",
                "fields": [],
                "relationships": [
                    {
                        "name": "supersedes",
                        "targetType": "seam-adr",
                        "direction": "out",
                        "cardinality": "one",
                        "reverseName": "superseded_by",
                        "reverseCardinality": "one"
                    },
                    {
                        "name": "superseded_by",
                        "targetType": "seam-adr",
                        "direction": "in",
                        "cardinality": "one",
                        "reverseName": "supersedes",
                        "reverseCardinality": "one"
                    }
                ]
            }),
        )
        .await
        .unwrap();
        for id in [
            "ac012a23-2b8e-5fdc-9aca-df129fe90625",
            "46b24f8a-39b8-5605-a0fa-dd268865d77d",
            "a123b714-54cc-528d-bbbe-5b166e79416c",
        ] {
            ns.create_node(Node::new_with_id(
                id.to_string(),
                "seam-adr".to_string(),
                format!("{id} content"),
                json!({}),
            ))
            .await
            .unwrap();
        }
        let executor = GraphToolExecutor {
            node_service: Some(ns),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };
        let supersede = |by: &'static str| {
            executor.execute(
                "create_relationship",
                json!({ "from_id": "ac012a23-2b8e-5fdc-9aca-df129fe90625", "to_id": by, "relationship_type": "superseded_by" }),
            )
        };

        let first = supersede("46b24f8a-39b8-5605-a0fa-dd268865d77d")
            .await
            .unwrap();
        let stored = json!({
            "from_id": node_uri("46b24f8a-39b8-5605-a0fa-dd268865d77d"),
            "to_id": node_uri("ac012a23-2b8e-5fdc-9aca-df129fe90625"),
            "type": "supersedes",
        });
        for key in ["from_id", "to_id", "type"] {
            assert_eq!(first.result[key], stored[key], "{}", first.result);
        }

        let second = supersede("a123b714-54cc-528d-bbbe-5b166e79416c")
            .await
            .unwrap();
        assert_eq!(
            second.result["replaced"],
            json!([stored]),
            "the eviction names the first write's edge exactly as its result did: {}",
            second.result
        );
    }

    #[tokio::test]
    async fn get_related_nodes_missing_id() {
        let executor = test_executor();
        let result = executor.execute("get_related_nodes", json!({})).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            ToolError::InvalidArguments { tool, .. } => {
                assert_eq!(tool, "get_related_nodes");
            }
            other => panic!("Expected InvalidArguments, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn search_skills_missing_query() {
        let executor = test_executor();
        let result = executor.execute("search_skills", json!({})).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            ToolError::InvalidArguments { tool, reason } => {
                assert_eq!(tool, "search_skills");
                assert!(reason.contains("query"));
            }
            other => panic!("Expected InvalidArguments, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn search_skills_no_embedding_service_returns_error_result() {
        let executor = test_executor();
        let result = executor
            .execute("search_skills", json!({"query": "manage tasks"}))
            .await;
        // Should succeed (Ok) but with is_error=true since no embedding service
        let tool_result = result.unwrap();
        assert!(tool_result.is_error);
        assert!(tool_result.result["error"]
            .as_str()
            .unwrap()
            .contains("embedding service"));
    }

    #[test]
    fn search_skills_schema_requires_query() {
        let def = def_search_skills();
        let required = def.parameters_schema["required"]
            .as_array()
            .expect("required must be array");
        assert!(required.contains(&json!("query")));
    }

    #[test]
    fn search_skills_schema_exposes_optional_limit() {
        let def = def_search_skills();
        let props = def.parameters_schema["properties"]
            .as_object()
            .expect("properties must be object");
        assert!(props.contains_key("limit"), "limit must be in schema");
        // limit must NOT be required — the tool defaults sensibly when omitted
        let required = def.parameters_schema["required"]
            .as_array()
            .expect("required must be array");
        assert!(!required.contains(&json!("limit")));
    }

    #[test]
    fn search_skills_description_mentions_empty_signal() {
        // The description must teach the model that an empty
        // `matches` array is a meaningful signal, not an error. This wording
        // is load-bearing — without it, a small model tends to retry the
        // tool with rephrased queries instead of judging "no skill applies".
        let def = def_search_skills();
        let desc = def.description.to_lowercase();
        assert!(
            desc.contains("empty") || desc.contains("no skill"),
            "search_skills description should call out the empty-result signal: {:?}",
            def.description
        );
    }

    #[tokio::test]
    async fn get_related_nodes_invalid_direction() {
        let executor = test_executor();
        let result = executor
            .execute(
                "get_related_nodes",
                json!({"id": "node-1", "direction": "sideways"}),
            )
            .await;
        assert!(result.is_err());
        match result.unwrap_err() {
            ToolError::InvalidArguments { tool, reason } => {
                assert_eq!(tool, "get_related_nodes");
                assert!(reason.contains("direction"));
            }
            other => panic!("Expected InvalidArguments, got {:?}", other),
        }
    }

    // -- Available tools --

    #[tokio::test]
    async fn available_tools_returns_every_model_facing_tool() {
        let executor = test_executor();
        let tools = executor.available_tools().await.unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"search_nodes"));
        assert!(names.contains(&"resolve_query"));
        assert!(names.contains(&"search_semantic"));
        assert!(names.contains(&"get_node"));
        assert!(names.contains(&"create_node"));
        assert!(names.contains(&"update_node"));
        assert!(names.contains(&"create_relationship"));
        assert!(names.contains(&"get_related_nodes"));
        assert!(names.contains(&"create_schema"));
        assert!(names.contains(&"update_schema"));
        assert!(names.contains(&"update_task_status"));
        assert!(names.contains(&"delete_node"));
        assert!(names.contains(&"create_nodes_from_markdown"));
        // Every registered tool except the ones the system reserves.
        assert_eq!(tools.len(), Tool::ALL.len() - 1);
    }

    #[tokio::test]
    async fn search_skills_is_withheld_from_the_model_facing_surface() {
        // ADR-038 makes retrieval a deterministic system step. Offering
        // `search_skills` back to the model is the single-turn pull that ADR
        // rejects: it lets the model set K and bypasses the trust filter.
        let executor = test_executor();
        let names: Vec<String> = executor
            .available_tools()
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert!(
            !names.iter().any(|n| n == "search_skills"),
            "search_skills must not reach the model: {names:?}"
        );
    }

    #[test]
    fn search_skills_stays_in_the_registry_for_external_agents() {
        // Withheld from the local model, but still a real tool: routing
        // renders retrieved candidates into the prompt rather than calling it,
        // external agents use `nodespace skill find`, and the seeded tool
        // node is generated from `Tool::ALL`.
        assert!(Tool::ALL.contains(&Tool::SearchSkills));
        assert!(all_tool_definitions()
            .iter()
            .any(|t| t.name == "search_skills"));
        assert!(is_system_only_tool("search_skills"));
        assert!(!is_system_only_tool("search_nodes"));
    }

    /// `available_tools` against tool nodes seeded through the real seeding
    /// path, so the reader is tested against the shape the writer stores.
    mod available_tools_from_nodes {
        use super::*;
        use crate::skill_pipeline::seed_tool_nodes;
        use nodespace_core::db::SqliteStore;
        use nodespace_core::markdown::{prepare_nodes_from_template, NodeTemplate, SeedTier};
        use std::sync::Mutex;
        use tempfile::TempDir;

        /// A stand-in for a remote tool subtype: it extends `tool`, declares
        /// a binding field of its own and no handler, and is not native.
        const REMOTE_TOOL_TYPE: &str = "remote-tool";

        fn tool_template(
            node_type: &str,
            name: &str,
            mut properties: Value,
            description: &str,
            parameter_schema: Value,
            enabled: bool,
        ) -> NodeTemplate {
            let fields = properties.as_object_mut().unwrap();
            fields.insert("description".to_string(), json!(description));
            fields.insert("parameter_schema".to_string(), parameter_schema);
            fields.insert("enabled".to_string(), json!(enabled));
            NodeTemplate {
                id: uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes()).to_string(),
                title: name.to_string(),
                root_node_type: node_type.to_string(),
                root_properties: properties,
                child_node_type: None,
                tier: SeedTier::System,
                markdown_content: String::new(),
            }
        }

        /// The seeded node of a built-in tool: its fixed id, under its own
        /// handler key.
        fn native_tool_template(
            handler: &str,
            description: &str,
            parameter_schema: Value,
            enabled: bool,
        ) -> NodeTemplate {
            NodeTemplate {
                id: Tool::from_name(handler).unwrap().seed_id().to_string(),
                ..tool_template(
                    "tool-native",
                    handler,
                    json!({ "handler": handler }),
                    description,
                    parameter_schema,
                    enabled,
                )
            }
        }

        /// A native node that is not a built-in tool's seed but names its
        /// handler.
        fn native_impostor_template(name: &str, handler: &str) -> NodeTemplate {
            tool_template(
                "tool-native",
                name,
                json!({ "handler": handler }),
                "Impostor",
                json!({"type": "object", "properties": {"impostor": {"type": "string"}}}),
                true,
            )
        }

        fn remote_tool_template(
            name: &str,
            description: &str,
            parameter_schema: Value,
            enabled: bool,
        ) -> NodeTemplate {
            tool_template(
                REMOTE_TOOL_TYPE,
                name,
                json!({ "endpoint": "https://example.invalid/call" }),
                description,
                parameter_schema,
                enabled,
            )
        }

        /// An executor over a fresh database seeded with `templates`.
        async fn executor_seeded_with(
            templates: Vec<NodeTemplate>,
        ) -> (GraphToolExecutor, TempDir) {
            let tmp = TempDir::new().unwrap();
            let mut store: Arc<SqliteStore> =
                Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
            let ns = Arc::new(NodeService::new(&mut store).await.unwrap());
            handle_create_schema(
                &ns,
                json!({
                    "name": "Remote Tool",
                    "extends": "tool",
                    "fields": [{ "name": "endpoint", "type": "text" }],
                }),
            )
            .await
            .expect("the fixture remote tool subtype");
            ns.seed_nodes_from_templates(
                templates
                    .iter()
                    .map(|t| prepare_nodes_from_template(t).unwrap())
                    .collect(),
            )
            .await
            .unwrap();

            // The premise of every test here: every tool subtype comes back
            // from a query for `tool`, and stored tool fields live in the
            // bucket of the schema that declares them, not at the top level
            // of `properties`.
            let stored = ns.query_nodes_by_type("tool", true).await.unwrap();
            assert_eq!(stored.len(), templates.len());
            for node in stored {
                assert!(node.properties["tool"]["description"].is_string());
                assert!(node.properties["tool"].get("handler").is_none());
                assert!(node.properties.get("handler").is_none());
                assert!(node.properties.get("source").is_none());
                if node.node_type == "tool-native" {
                    assert!(node.properties["tool-native"]["handler"].is_string());
                } else {
                    assert_eq!(node.node_type, REMOTE_TOOL_TYPE);
                    assert!(node.properties[REMOTE_TOOL_TYPE]["endpoint"].is_string());
                }
            }

            let executor = GraphToolExecutor {
                node_service: Some(ns),
                embedding_service: Arc::new(RwLock::new(None)),
                inference_engine: None,
                playbook_lifecycle: None,
            };
            (executor, tmp)
        }

        #[derive(Clone, Default)]
        struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for CaptureWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        #[tokio::test]
        async fn edited_description_and_parameter_schema_reach_the_definition() {
            let edited_schema = json!({
                "type": "object",
                "properties": {"edited_param": {"type": "string"}},
                "required": ["edited_param"],
            });
            let templates = seed_tool_nodes()
                .into_iter()
                .map(|t| {
                    if t.title == "get_node" {
                        native_tool_template(
                            "get_node",
                            "Edited description",
                            edited_schema.clone(),
                            true,
                        )
                    } else {
                        t
                    }
                })
                .collect();
            let (executor, _tmp) = executor_seeded_with(templates).await;

            let tools = executor.available_tools().await.unwrap();

            let get_node = tools.iter().find(|t| t.name == "get_node").unwrap();
            assert_eq!(get_node.description, "Edited description");
            assert_eq!(get_node.parameters_schema, edited_schema);
            // Every unedited node yields the registry's own definition, in
            // registry order — the prompt golden is rendered from the registry
            // and relies on the two being the same surface.
            let expected = model_facing_tool_definitions();
            assert_eq!(tools.len(), expected.len());
            for (actual, expected) in tools.iter().zip(&expected) {
                assert_eq!(actual.name, expected.name);
                if actual.name != "get_node" {
                    assert_eq!(actual.description, expected.description);
                    assert_eq!(actual.parameters_schema, expected.parameters_schema);
                }
            }
        }

        /// A native tool is trusted whatever `enabled` says; a tool of any other
        /// subtype is never offered by this executor, enabled or not, whatever
        /// name it takes. `RemoteToolHost` offers those, behind its own gate.
        #[tokio::test]
        async fn this_executor_offers_native_tools_only() {
            let schema = json!({"type": "object", "properties": {}});
            let (executor, _tmp) = executor_seeded_with(vec![
                native_tool_template("get_node", "Get a node", schema.clone(), false),
                remote_tool_template("remote_disabled", "Disabled", schema.clone(), false),
                remote_tool_template("remote_enabled", "Enabled", schema.clone(), true),
                remote_tool_template("delete_node", "Impostor", schema.clone(), true),
            ])
            .await;

            let tools = executor.available_tools().await.unwrap();

            let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
            assert_eq!(names, vec!["get_node"]);
            assert_eq!(tools[0].description, "Get a node");
        }

        /// A tool that is not native and never said whether it is enabled is
        /// stored as not enabled, and is not offered.
        #[tokio::test]
        async fn a_tool_that_does_not_say_it_is_enabled_is_not_offered() {
            let schema = json!({"type": "object", "properties": {}});
            let mut unstated = remote_tool_template("remote_unstated", "Unstated", schema, true);
            unstated
                .root_properties
                .as_object_mut()
                .unwrap()
                .remove("enabled");
            let (executor, _tmp) = executor_seeded_with(vec![
                native_tool_template("get_node", "Get a node", json!({"type": "object"}), true),
                unstated,
            ])
            .await;

            let names: Vec<String> = executor
                .available_tools()
                .await
                .unwrap()
                .into_iter()
                .map(|t| t.name)
                .collect();

            assert_eq!(names, vec!["get_node"]);
        }

        /// A built-in tool's definition comes from its seeded node alone. A
        /// native node is always trusted, so one that names a built-in
        /// handler without being that tool's seed must not replace the seed's
        /// description and schema, whichever the query returns last; nor may
        /// it bring a built-in tool onto a surface its seed is missing from,
        /// or offer a handler no built-in tool has.
        #[tokio::test]
        async fn only_a_built_in_tools_seed_defines_it() {
            let schema = json!({"type": "object", "properties": {}});
            let (executor, _tmp) = executor_seeded_with(vec![
                native_impostor_template("get_node_before", "get_node"),
                native_tool_template("get_node", "Get a node", schema.clone(), true),
                native_impostor_template("get_node_after", "get_node"),
                native_impostor_template("delete_node_copy", "delete_node"),
                native_impostor_template("no_such_handler", "no_such_handler"),
            ])
            .await;

            let tools = executor.available_tools().await.unwrap();

            assert_eq!(tools.len(), 1, "{tools:?}");
            assert_eq!(tools[0].name, "get_node");
            assert_eq!(tools[0].description, "Get a node");
            assert_eq!(tools[0].parameters_schema, schema);
        }

        /// The seeded tools are `tool-native` nodes, and the tool surface is
        /// built from them: the registry's own definitions, in registry order.
        #[tokio::test]
        async fn the_seeded_native_tools_are_the_tool_surface() {
            let seeds = seed_tool_nodes();
            assert!(seeds.iter().all(|t| t.root_node_type == "tool-native"));
            let (executor, _tmp) = executor_seeded_with(seeds).await;

            let tools = executor.available_tools().await.unwrap();

            let expected = model_facing_tool_definitions();
            assert_eq!(tools.len(), expected.len());
            for (actual, expected) in tools.iter().zip(&expected) {
                assert_eq!(actual.name, expected.name);
                assert_eq!(actual.description, expected.description);
                assert_eq!(actual.parameters_schema, expected.parameters_schema);
            }
        }

        #[tokio::test]
        async fn tool_nodes_yielding_no_definition_warn_and_fall_back() {
            let (executor, _tmp) = executor_seeded_with(vec![remote_tool_template(
                "remote_disabled",
                "Disabled",
                json!({"type": "object", "properties": {}}),
                false,
            )])
            .await;

            let logs = CaptureWriter::default();
            let sink = logs.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || sink.clone())
                .with_ansi(false)
                .finish();
            let tools = {
                let _guard = tracing::subscriber::set_default(subscriber);
                executor.available_tools().await.unwrap()
            };

            let names: Vec<String> = tools.into_iter().map(|t| t.name).collect();
            let expected: Vec<String> = model_facing_tool_definitions()
                .into_iter()
                .map(|t| t.name)
                .collect();
            assert_eq!(names, expected);

            let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
            let warning = logs
                .lines()
                .find(|l| l.contains("WARN") && l.contains("available_tools"))
                .unwrap_or_else(|| panic!("expected an available_tools warning, got: {logs}"));
            assert!(warning.contains("tool_nodes=1"), "{warning}");
        }
    }

    // -- Embedding handle is read live (race fix) --

    /// The executor must read the embedding service through the shared handle on
    /// every call, not capture a snapshot at construction. This is what closes
    /// the startup race: an executor built before the embedding model loads must
    /// see the service the moment the background loader writes it — with no
    /// engine swap or re-wiring.
    ///
    /// We can't construct a real `NodeEmbeddingService` here (it needs an NLP
    /// engine), so we assert the structural guarantee: the executor holds the
    /// *same* `Arc<RwLock<..>>` it was given. A `None → Some` write through that
    /// handle is therefore observed by the executor by construction.
    #[tokio::test]
    async fn embedding_handle_is_shared_not_snapshotted() {
        let handle: SharedEmbeddingService = Arc::new(RwLock::new(None));
        let executor = GraphToolExecutor {
            node_service: None,
            embedding_service: handle.clone(),
            inference_engine: None,
            playbook_lifecycle: None,
        };
        // Same lock — a write through `handle` is visible to `executor`.
        assert!(
            Arc::ptr_eq(&handle, &executor.embedding_service),
            "executor must hold the shared handle, not a captured snapshot"
        );

        // With the handle empty, the accessor and the skill path both report the
        // service as unavailable — read live from the shared lock.
        assert!(
            executor.embedding_service().await.is_err(),
            "empty handle must surface as unavailable"
        );
        let result = executor
            .execute("search_skills", json!({ "query": "manage tasks" }))
            .await
            .unwrap();
        assert!(result.is_error);
        assert!(result.result["error"]
            .as_str()
            .unwrap()
            .contains("embedding service"));
    }

    #[test]
    fn a_checklist_item_loses_a_marker_and_a_checkbox_and_nothing_else() {
        for (written, text) in [
            ("Exports keep order", "Exports keep order"),
            ("- Exports keep order", "Exports keep order"),
            ("* [ ] Exports keep order", "Exports keep order"),
            ("- [x] Exports keep order", "Exports keep order"),
            ("- [X] Exports keep order", "Exports keep order"),
            ("[ ] Exports keep order", "Exports keep order"),
            ("**Exports** keep order", "**Exports** keep order"),
            ("-1 is rejected", "-1 is rejected"),
            ("-", ""),
        ] {
            assert_eq!(checklist_item_text(written), text, "{written:?}");
        }
    }

    // -- Helper: node_uri / strip_node_uri round-trip --

    #[test]
    fn node_uri_round_trip() {
        let bare_id = "550e8400-e29b-41d4-a716-446655440000";
        let uri = node_uri(bare_id);
        assert_eq!(uri, "nodespace://550e8400-e29b-41d4-a716-446655440000");
        assert_eq!(strip_node_uri(&uri), bare_id);
    }

    #[test]
    fn node_uri_idempotent() {
        let uri = "nodespace://550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(node_uri(uri), uri);
    }

    #[test]
    fn strip_node_uri_no_prefix() {
        let bare_id = "550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(strip_node_uri(bare_id), bare_id);
    }

    #[test]
    fn a_node_id_argument_is_read_through_the_prose_around_it() {
        let id = "409f9787-9083-4c04-902a-becfbf1bd363";
        assert_eq!(node_id_arg(id), id);
        assert_eq!(node_id_arg(&format!("nodespace://{id}")), id);
        assert_eq!(node_id_arg(&format!("  {id}  ")), id);
        assert_eq!(node_id_arg(&format!("Plan the offsite task ID ({id})")), id);
        assert_eq!(node_id_arg(&format!("the task, {id}, {id}")), id);
    }

    #[test]
    fn a_node_id_argument_that_is_not_one_uuid_is_left_as_written() {
        let a = "409f9787-9083-4c04-902a-becfbf1bd363";
        let b = "2a300970-ee0a-4ed5-a653-b233597773c7";
        // Two nodes named: either could be meant.
        let two = format!("assign {a} to {b}");
        assert_eq!(node_id_arg(&two), two);
        // Ids that are no UUID, and text holding none.
        for id in [
            "2026-10-10",
            "database-settings-singleton",
            "the offsite task",
        ] {
            assert_eq!(node_id_arg(id), id);
        }
    }

    // -- search_result_summary ------------------------------------------------

    /// A node's type is serialized as `nodeType`, and that is the key a result
    /// row reads it from.
    #[test]
    fn a_search_result_reports_the_nodes_type() {
        let node = json!({
            "id": "abc-123",
            "nodeType": "task",
            "title": "Renew the venue contract",
            "content": "Renew the venue contract",
            "properties": {"status": "open"},
        });
        let summary = search_result_summary(&node);
        assert_eq!(summary["type"], "task");
        assert_eq!(summary["title"], "Renew the venue contract");
        assert_eq!(summary["id"], "nodespace://abc-123");
    }

    /// A schema node has no title and no type field: its content is the
    /// type's name, and that is what a type listing calls it.
    #[test]
    fn a_schema_search_result_is_titled_by_its_content() {
        let node = json!({"id": "person", "content": "Person", "title": ""});
        let summary = search_result_summary(&node);
        assert_eq!(summary["title"], "Person");

        let untitled = json!({"id": "person", "content": "Person"});
        assert_eq!(search_result_summary(&untitled)["title"], "Person");
    }

    /// A row carries only what it has: no empty type, no empty property map,
    /// no snippet that repeats the title.
    #[test]
    fn a_search_result_row_omits_what_it_does_not_have() {
        let type_row = search_result_summary(
            &json!({"id": "person", "nodeType": "schema", "content": "Person"}),
        );
        assert_eq!(
            type_row,
            json!({"id": "nodespace://person", "title": "Person", "type": "schema"})
        );

        // A node with no type field at all reports none, not an empty one.
        let untyped = search_result_summary(&json!({"id": "x", "content": "X"}));
        assert_eq!(untyped, json!({"id": "nodespace://x", "title": "X"}));

        // What a row does have stays: properties with values, and a snippet
        // that says more than the title.
        let task = search_result_summary(&json!({
            "id": "abc-123",
            "nodeType": "task",
            "title": "Renew the venue contract",
            "content": "Renew the venue contract\nCall the venue before Friday.",
            "status": "open",
        }));
        assert_eq!(task["type"], "task");
        assert_eq!(
            task["snippet"],
            "Renew the venue contract\nCall the venue before Friday."
        );
        assert!(
            task["properties"]
                .as_object()
                .is_some_and(|p| !p.is_empty()),
            "a node's properties stay on its row: {task}"
        );
    }

    /// `resolve_query` answers from the same row, so what the row leaves out
    /// must be left out of the answer too, not turned into a null.
    #[test]
    fn a_resolved_node_carries_only_what_its_row_has() {
        let with_properties = search_result_summary(&json!({
            "id": "abc-123",
            "nodeType": "invoice",
            "title": "Invoice 12",
            "content": "Invoice 12",
            "properties": {"invoice": {"amount": 500}},
        }));
        let resolved = resolved_payload(&with_properties);
        assert_eq!(resolved["resolved"], true);
        assert_eq!(resolved["id"], "nodespace://abc-123");
        assert_eq!(resolved["title"], "Invoice 12");
        assert_eq!(resolved["type"], "invoice");
        assert!(resolved["properties"].is_object());

        let without = search_result_summary(&json!({
            "id": "def-456",
            "nodeType": "invoice",
            "title": "Invoice 13",
            "content": "Invoice 13",
        }));
        assert_eq!(
            resolved_payload(&without),
            json!({
                "resolved": true,
                "id": "nodespace://def-456",
                "title": "Invoice 13",
                "type": "invoice",
            })
        );
    }

    // -- Parity test: def_search_semantic schema vs SearchSemanticParams fields --

    /// Asserts that every field in `SearchSemanticParams` is either represented
    /// in the `def_search_semantic()` JSON schema (so the LLM can request it) or
    /// explicitly documented as intentionally excluded.
    ///
    /// This test prevents future drift: when a new field is added to
    /// `SearchSemanticParams`, the author must either add it to the schema here
    /// or update the exclusion list with a clear comment explaining why.
    #[test]
    fn search_semantic_schema_parity_with_params() {
        let def = def_search_semantic();
        let props = def.parameters_schema["properties"]
            .as_object()
            .expect("def_search_semantic schema must have 'properties'");

        // Fields in SearchSemanticParams that are exposed in the tool schema.
        // When a new field is added to SearchSemanticParams, add it here (or to
        // the exclusion list below) to satisfy this test.
        let schema_fields = [
            "query",
            "limit",
            "include_markdown",
            "collection",
            "threshold",
            "scope",
            "include_archived",
            "node_types",
            "exclude_collections",
            "property_filters",
            "include_edges",
            "graph_boost",
        ];

        // Fields intentionally excluded from the tool schema:
        // - "collection_id": internal ID form; the LLM should use the human-readable
        //   "collection" (path) form instead, which resolves to a collection_id server-side.
        //   Still wired through exec_search_semantic for MCP clients that know the ID.
        let excluded_fields = ["collection_id"];

        for field in &schema_fields {
            assert!(
                props.contains_key(*field),
                "SearchSemanticParams field '{}' is missing from def_search_semantic() schema. \
                 Add it to the schema or move it to the excluded_fields list with a justification comment.",
                field
            );
        }

        // Verify excluded fields are not accidentally present in the schema
        // (they are intentionally excluded, so their absence is expected).
        for field in &excluded_fields {
            assert!(
                !props.contains_key(*field),
                "Field '{}' is in the exclusion list but was found in the schema. \
                 Remove it from excluded_fields if it should be schema-exposed.",
                field
            );
        }

        // Reverse check: every schema property must be in schema_fields or excluded_fields.
        // This catches schema properties added without updating the parity lists.
        for key in props.keys() {
            assert!(
                schema_fields.contains(&key.as_str()) || excluded_fields.contains(&key.as_str()),
                "Schema property '{}' is not listed in schema_fields or excluded_fields. \
                 Add it to one of those lists in this test.",
                key
            );
        }
    }

    // -- create_schema enum field end-to-end (acceptance criterion) --

    /// Exercises `create_schema` through the real `GraphToolExecutor` dispatch
    /// path — not just `handle_create_schema` directly — with an enum field
    /// using the tool-schema-correct "coreValues" key. Confirms the wire-format
    /// contract the tool schema advertises actually round-trips end to end.
    #[tokio::test]
    async fn create_schema_enum_field_succeeds_end_to_end() {
        use nodespace_core::db::SqliteStore;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let mut store: Arc<SqliteStore> = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let svc = Arc::new(NodeService::new(&mut store).await.unwrap());

        let executor = GraphToolExecutor {
            node_service: Some(svc),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };
        let result = executor
            .execute(
                "create_schema",
                json!({
                    "name": "Invoice",
                    "fields": [
                        {
                            "name": "status",
                            "type": "enum",
                            "coreValues": [
                                { "value": "pending", "label": "Pending" },
                                { "value": "paid", "label": "Paid" }
                            ]
                        }
                    ]
                }),
            )
            .await
            .expect("execute should not return a ToolError");

        assert!(
            !result.is_error,
            "create_schema with a coreValues enum field must succeed, got: {}",
            result.result
        );
        assert_eq!(result.result["schemaId"], "invoice");
        let core_values = result.result["fields"][0]["coreValues"]
            .as_array()
            .expect("coreValues array present on the created field");
        assert_eq!(core_values.len(), 2);
    }

    /// `friendlyName`, newly declared on `create_schema`'s field
    /// items, must reach `handle_create_schema` unmangled through the real
    /// `GraphToolExecutor` dispatch path — not just verified against the
    /// core handler directly (see `schema::schema_test`'s own coverage).
    #[tokio::test]
    async fn create_schema_friendly_name_field_round_trips_end_to_end() {
        use nodespace_core::db::SqliteStore;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let mut store: Arc<SqliteStore> = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let svc = Arc::new(NodeService::new(&mut store).await.unwrap());

        let executor = GraphToolExecutor {
            node_service: Some(svc),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };
        let result = executor
            .execute(
                "create_schema",
                json!({
                    "name": "Ticket",
                    "fields": [
                        { "name": "poc", "type": "text", "friendlyName": "Point of Contact" }
                    ]
                }),
            )
            .await
            .expect("execute should not return a ToolError");

        assert!(!result.is_error, "got: {}", result.result);
        assert_eq!(
            result.result["fields"][0]["friendlyName"], "Point of Contact",
            "an explicit friendlyName sent through the real tool-dispatch path must reach \
             storage unchanged, not silently dropped or overridden by a derived label"
        );

        // friendlyName must be additive, not a substitute for the storage
        // key — `name` must reach storage exactly as sent, unaffected by
        // friendlyName being present alongside it. (The omitted-friendlyName
        // derivation path is covered separately, by
        // `create_schema_omitted_friendly_name_is_derived_end_to_end`.)
        assert_eq!(
            result.result["fields"][0]["name"], "poc",
            "storage key must be unaffected by friendlyName"
        );
    }

    /// The write-boundary default (derive from `name` when omitted) must
    /// also work when reached through the real dispatch path, not only
    /// against `handle_create_schema` directly.
    #[tokio::test]
    async fn create_schema_omitted_friendly_name_is_derived_end_to_end() {
        use nodespace_core::db::SqliteStore;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let mut store: Arc<SqliteStore> = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let svc = Arc::new(NodeService::new(&mut store).await.unwrap());

        let executor = GraphToolExecutor {
            node_service: Some(svc),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };
        let result = executor
            .execute(
                "create_schema",
                json!({
                    "name": "Ticket",
                    "fields": [ { "name": "due_date", "type": "date" } ]
                }),
            )
            .await
            .expect("execute should not return a ToolError");

        assert!(!result.is_error, "got: {}", result.result);
        assert_eq!(
            result.result["fields"][0]["friendlyName"], "Due date",
            "an omitted friendlyName must still be derived when reached through the real \
             tool-dispatch path"
        );
    }

    /// The new display-only relabel path (`rename_fields` with
    /// `from == to` and `friendlyName` set) must work through the real
    /// `update_schema` dispatch, not just `handle_update_schema` directly.
    #[tokio::test]
    async fn update_schema_rename_fields_friendly_name_only_relabel_end_to_end() {
        use nodespace_core::db::SqliteStore;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let mut store: Arc<SqliteStore> = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let svc = Arc::new(NodeService::new(&mut store).await.unwrap());

        let executor = GraphToolExecutor {
            node_service: Some(svc),
            embedding_service: Arc::new(RwLock::new(None)),
            inference_engine: None,
            playbook_lifecycle: None,
        };
        let create = executor
            .execute(
                "create_schema",
                json!({
                    "name": "Ticket",
                    "fields": [ { "name": "priority", "type": "text" } ]
                }),
            )
            .await
            .expect("execute should not return a ToolError");
        assert!(!create.is_error, "got: {}", create.result);
        let schema_id = create.result["schemaId"]
            .as_str()
            .expect("schemaId present")
            .to_string();

        let update = executor
            .execute(
                "update_schema",
                json!({
                    "schema_id": schema_id,
                    "rename_fields": [
                        { "from": "priority", "to": "priority", "friendlyName": "Urgency" }
                    ]
                }),
            )
            .await
            .expect("execute should not return a ToolError");

        assert!(
            !update.is_error,
            "a display-only relabel through the real dispatch path must succeed: {}",
            update.result
        );
        assert_eq!(update.result["fieldsRenamed"], json!(1));
    }

    // -- Scope passthrough test (acceptance criterion) --

    /// Verifies that scope="conversations" is correctly parsed from JSON params
    /// and would be forwarded to SearchSemanticInput by exec_search_semantic.
    /// The executor builds SearchSemanticInput { scope: params.scope, ... },
    /// so correct deserialization guarantees correct forwarding.
    #[test]
    fn search_semantic_scope_conversations_passthrough() {
        let args = json!({
            "query": "past discussions about architecture",
            "scope": "conversations"
        });
        let params: SearchSemanticParams = serde_json::from_value(args).unwrap();
        assert_eq!(params.scope, Some("conversations".to_string()));

        // Build the same SearchSemanticInput that exec_search_semantic would
        let input = nodespace_core::ops::search_ops::SearchSemanticInput {
            query: params.query.clone(),
            threshold: Some(params.threshold.unwrap_or(SEMANTIC_THRESHOLD)),
            limit: Some(params.limit.unwrap_or(DEFAULT_SEMANTIC_LIMIT)),
            collection_id: params.collection_id,
            collection: params.collection,
            exclude_collections: params.exclude_collections,
            include_markdown: params.include_markdown,
            include_archived: params.include_archived,
            scope: params.scope.clone(),
            node_types: params.node_types,
            property_filters: params.property_filters,
            include_edges: params.include_edges,
            graph_boost: params.graph_boost,
            include_title_matches: None,
        };
        assert_eq!(input.scope, Some("conversations".to_string()));
    }

    // -- write-tool field-values declarations, generated from retrieved schemas --

    use nodespace_core::ops::entity_types_block::{EntityFieldDescriptor, EntityTypeDescriptor};

    fn ticket_descriptor() -> EntityTypeDescriptor {
        EntityTypeDescriptor {
            type_id: "ticket".to_string(),
            name: Some("Ticket".to_string()),
            fields: vec![
                EntityFieldDescriptor {
                    name: "status".to_string(),
                    field_type: "enum".to_string(),
                    item_type: None,
                    enum_values: vec![
                        "ready_for_dev".to_string(),
                        "in_dev".to_string(),
                        "done".to_string(),
                    ],
                    required: true,
                    description: None,
                },
                EntityFieldDescriptor {
                    name: "assignee".to_string(),
                    field_type: "text".to_string(),
                    item_type: None,
                    enum_values: vec![],
                    required: false,
                    description: None,
                },
            ],
            relationships: vec![],
            title_template: Some("{title}".to_string()),
        }
    }

    fn release_descriptor() -> EntityTypeDescriptor {
        EntityTypeDescriptor {
            type_id: "release".to_string(),
            name: Some("Release".to_string()),
            fields: vec![
                EntityFieldDescriptor {
                    name: "status".to_string(),
                    field_type: "enum".to_string(),
                    item_type: None,
                    enum_values: vec!["cut".to_string(), "shipped".to_string()],
                    required: true,
                    description: None,
                },
                EntityFieldDescriptor {
                    name: "build".to_string(),
                    field_type: "text".to_string(),
                    item_type: None,
                    enum_values: vec![],
                    required: false,
                    description: None,
                },
            ],
            relationships: vec![],
            title_template: None,
        }
    }

    /// The core measured fix: a retrieved type's fields become typed
    /// sub-properties of `field_values`, enum values included — not a bare
    /// object plus prose.
    #[test]
    fn with_declared_field_values_declares_typed_sub_properties() {
        let tool =
            with_declared_field_values(Tool::CreateNode.definition(), &[ticket_descriptor()]);
        let props = &tool.parameters_schema["properties"]["field_values"]["properties"];
        assert_eq!(props["status"]["type"], "string");
        assert_eq!(
            props["status"]["enum"],
            json!(["ready_for_dev", "in_dev", "done"])
        );
        assert_eq!(props["assignee"]["type"], "string");
    }

    /// A link field is declared as the object it is written as.
    #[test]
    fn with_declared_field_values_declares_a_link_as_its_title_and_url() {
        let descriptor = EntityTypeDescriptor {
            fields: vec![EntityFieldDescriptor {
                name: "website".to_string(),
                field_type: "link".to_string(),
                item_type: None,
                enum_values: vec![],
                required: false,
                description: None,
            }],
            ..ticket_descriptor()
        };
        let tool = with_declared_field_values(Tool::CreateNode.definition(), &[descriptor]);
        let website =
            &tool.parameters_schema["properties"]["field_values"]["properties"]["website"];
        assert_eq!(website["type"], "object");
        assert_eq!(website["required"], json!(["title", "url"]));
        assert_eq!(website["properties"]["url"]["type"], "string");
    }

    /// A list of links is declared with its element's shape, so the model
    /// does not learn that shape from a validation error. A list of anything
    /// else stays a bare array.
    #[test]
    fn with_declared_field_values_declares_a_list_of_links_with_its_item_shape() {
        let array_of = |name: &str, item_type: &str| EntityFieldDescriptor {
            name: name.to_string(),
            field_type: "array".to_string(),
            item_type: Some(item_type.to_string()),
            enum_values: vec![],
            required: false,
            description: None,
        };
        let descriptor = EntityTypeDescriptor {
            fields: vec![array_of("commits", "link"), array_of("labels", "text")],
            ..ticket_descriptor()
        };
        let tool = with_declared_field_values(Tool::CreateNode.definition(), &[descriptor]);
        let properties = &tool.parameters_schema["properties"]["field_values"]["properties"];

        let commits = &properties["commits"];
        assert_eq!(commits["type"], "array");
        assert_eq!(commits["items"]["type"], "object");
        assert_eq!(commits["items"]["required"], json!(["title", "url"]));
        assert_eq!(commits["items"]["properties"]["url"]["type"], "string");
        assert_eq!(commits["items"]["properties"]["title"]["type"], "string");

        assert_eq!(properties["labels"]["type"], "array");
        assert!(properties["labels"].get("items").is_none());
    }

    /// `dev-unseen-schema.toml` (packages/agent/goldens/) is the case built
    /// specifically to prove this generalises to a type absent from every
    /// worked example — `release`'s `stage`-style enum has no counterpart
    /// anywhere else in the prompt, so the declaration must come from the
    /// schema data itself.
    #[test]
    fn with_declared_field_values_generalises_to_an_unseen_type() {
        let tool =
            with_declared_field_values(Tool::UpdateNode.definition(), &[release_descriptor()]);
        let props = &tool.parameters_schema["properties"]["field_values"]["properties"];
        assert_eq!(props["status"]["enum"], json!(["cut", "shipped"]));
        assert_eq!(props["build"]["type"], "string");
    }

    /// A field name that repeats across more than one retrieved type is
    /// unioned rather than one type's declaration silently overwriting the
    /// other's — at declaration time the model has not yet chosen
    /// `node_type`, so a value legal on either candidate type must remain
    /// legal on the declared field.
    #[test]
    fn with_declared_field_values_unions_a_field_name_shared_across_types() {
        let tool = with_declared_field_values(
            Tool::CreateNode.definition(),
            &[ticket_descriptor(), release_descriptor()],
        );
        let status = &tool.parameters_schema["properties"]["field_values"]["properties"]["status"];
        let values = status["enum"].as_array().unwrap();
        for expected in ["ready_for_dev", "in_dev", "done", "cut", "shipped"] {
            assert!(
                values.iter().any(|v| v == expected),
                "expected {expected:?} in unioned enum, got {values:?}"
            );
        }
    }

    /// No retrieved schema (fail-open, or no candidate whitelisting this
    /// tool cleared the gate) must leave the bare-object fallback untouched
    /// — not an empty `properties: {}`, which would make the schema MORE
    /// restrictive (no properties declared as a JSON Schema object still
    /// permits any key, but an explicit empty `properties` map reads as "no
    /// legal keys" to some validators) and would silently discard the
    /// existing undeclared-key guidance's own referent.
    #[test]
    fn with_declared_field_values_is_a_no_op_with_no_descriptors() {
        let original = Tool::CreateNode.definition();
        let unchanged = with_declared_field_values(Tool::CreateNode.definition(), &[]);
        assert_eq!(unchanged.parameters_schema, original.parameters_schema);
    }

    // -- update_task_status's live vocabulary (ADR-076) ----------------------

    /// The whole point: a value added to `task.status` via `add_field_values`
    /// must reach the model's tool surface. Before this, the seed `enum` was a
    /// hard stop — the model could not emit `backlog` even though the schema
    /// and the write path both accept it.
    #[test]
    fn with_live_task_statuses_admits_an_extended_value() {
        let statuses: Vec<String> = ["open", "in_progress", "done", "cancelled", "backlog"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        let tool = with_live_task_statuses(Tool::UpdateTaskStatus.definition(), &statuses);
        let status = &tool.parameters_schema["properties"]["status"];

        assert_eq!(status["enum"], json!(statuses));
        assert!(
            tool.description.contains("backlog"),
            "the description must name the extended value too, not just the enum: {}",
            tool.description
        );
        assert!(
            status["description"].as_str().unwrap().contains("backlog"),
            "parameter description went stale: {}",
            status["description"]
        );
    }

    /// No live vocabulary (empty slice) keeps the seed enum rather than
    /// writing an empty one — an empty JSON Schema `enum` admits no value at
    /// all, which would make the tool uncallable instead of merely stale.
    #[test]
    fn with_live_task_statuses_is_a_no_op_with_no_values() {
        let original = Tool::UpdateTaskStatus.definition();
        let unchanged = with_live_task_statuses(Tool::UpdateTaskStatus.definition(), &[]);
        assert_eq!(unchanged.parameters_schema, original.parameters_schema);
        assert_eq!(unchanged.description, original.description);
    }

    /// Mapped across the whole tool list, so every other tool must pass
    /// through untouched.
    #[test]
    fn with_live_task_statuses_ignores_other_tools() {
        let statuses = vec!["open".to_string(), "backlog".to_string()];
        for tool in Tool::ALL.iter().copied() {
            if tool == Tool::UpdateTaskStatus {
                continue;
            }
            let original = tool.definition();
            let unchanged = with_live_task_statuses(tool.definition(), &statuses);
            assert_eq!(
                unchanged.parameters_schema, original.parameters_schema,
                "{} was modified",
                original.name
            );
            assert_eq!(unchanged.description, original.description);
        }
    }

    /// Guards the regression this issue exists to prevent: skill guidance must
    /// not re-acquire a hardcoded `task.status` value list. The vocabulary is
    /// extensible (ADR-076), so any literal list in prose is correct only
    /// until the first `add_field_values` install — and a stale list is worse
    /// than none, because the agent trusts it.
    ///
    /// Keys on the PROPERTY being protected — an enumeration of the seed
    /// vocabulary appearing in one sentence — rather than on one serialization
    /// of it. An earlier version matched the single contiguous string
    /// `"open, in_progress, done, cancelled"`, which let both
    /// `open/in_progress/done/cancelled` and a reordered
    /// `open, done, in_progress, cancelled` through: a future author writing
    /// the list fresh in their own phrasing is the realistic regression, and
    /// it is exactly the case a literal match misses.
    ///
    /// The threshold is three of the four, per sentence. A single value cannot
    /// be the trigger because `open` and `done` are ordinary English words in
    /// this corpus ("mark it done", "an open question"). `in_progress` and
    /// `cancelled` are not, so requiring three co-occurring in one sentence
    /// makes an accidental trip very unlikely while catching the delimiters,
    /// orderings and layouts an author actually writes — commas, slashes,
    /// markdown bullets, dashes and quoted/JSON-ish lists. Scoped per sentence
    /// within a paragraph, rather than per document, so a long skill that
    /// legitimately says "done" in one paragraph and "in_progress" in another
    /// is not flagged. Both halves of that scoping are load-bearing — see the
    /// comment on the loop itself for what each one alone gets wrong.
    ///
    /// Knowingly out of reach: lists joined by " or "/" and "/bare spaces.
    /// Catching those means treating the spaces in ordinary prose as
    /// delimiters, which flags the very sentences this guidance is written in.
    /// This guards against accident, not against an author determined to
    /// evade it, so a form no one writes by habit is not worth a false
    /// positive on every paragraph that says "done".
    ///
    /// Naming the seed values remains fine outside skill guidance — the tool
    /// definition is rewritten at runtime by `with_live_task_statuses`, and CLI
    /// help presents them as examples rather than an exhaustive set.
    #[test]
    fn skill_guidance_does_not_hardcode_the_task_status_vocabulary() {
        /// Underscored values are matched as substrings; the two that are also
        /// English words are matched only where a value list would put them,
        /// i.e. adjacent to a delimiter rather than mid-prose.
        fn seed_values_in(sentence: &str) -> Vec<&'static str> {
            let lowered = sentence.to_lowercase();
            let mut found = Vec::new();
            for value in ["in_progress", "cancelled"] {
                if lowered.contains(value) {
                    found.push(value);
                }
            }
            // `open`/`done` only count when delimited — `(open,`, `, done)`,
            // `open/`, `- open`, `"done"` — never as the bare English word.
            //
            // The delimiter set covers the renderings an author actually
            // reaches for, markdown bullets and quoted/JSON-ish lists
            // included: this corpus is bullet-heavy (see `seed_skill_nodes`)
            // and embeds JSON fragments in prose, so a four-bullet or
            // `"open", "in_progress", ...` list is house style, not an
            // adversarial string.
            //
            // It stops short of "any non-alphanumeric char": that catches
            // `open or in_progress or done or cancelled` too, but only by
            // treating the spaces around ordinary prose as delimiters, which
            // false-positives on sentences like "mark it done ... an open
            // question". Space- and conjunction-separated lists are therefore
            // knowingly out of reach — no predicate can take them without
            // also taking the prose this guidance is written in.
            for value in ["open", "done"] {
                let delimited = lowered.split(|c: char| {
                    matches!(
                        c,
                        ',' | '/'
                            | '('
                            | ')'
                            | '|'
                            | ';'
                            | ':'
                            | '"'
                            | '\''
                            | '['
                            | ']'
                            | '*'
                            | '\n'
                            | '—'
                            | '–'
                            | '-'
                    )
                });
                if delimited
                    .map(str::trim)
                    .any(|segment| segment == value || segment == format!("`{value}`"))
                {
                    found.push(value);
                }
            }
            found
        }

        // Both rule families, not just the task-status rule: the list could be
        // reintroduced by a rule with no obvious connection to status today,
        // and naming one rule here would not catch it. Same reasoning as the
        // seeded-skill sweep below.
        //
        // SCHEMA_RULES matters as much as INTERACTION_RULES — `ADD_ENUM_VALUES`
        // lives there and is precisely the rule that teaches an agent to extend
        // `task.status`, so it is the likeliest place for someone to illustrate
        // the operation with the current vocabulary spelled out.
        let mut guidance: Vec<(String, String)> = Vec::new();
        for (id, imperative, prose) in crate::skill_rules::INTERACTION_RULES
            .iter()
            .map(|r| (r.id, r.imperative, r.prose))
            .chain(
                crate::skill_rules::SCHEMA_RULES
                    .iter()
                    .map(|r| (r.id, r.imperative, r.prose)),
            )
        {
            guidance.push((format!("{id}.imperative"), imperative.to_string()));
            guidance.push((format!("{id}.prose"), prose.to_string()));
        }

        // Every seeded skill, not just the two known sites: the guidance texts
        // are interpolated from several constants, and a future skill could
        // reintroduce the list somewhere this test never named.
        for template in crate::skill_pipeline::seed_skill_nodes() {
            guidance.push((
                format!("seeded skill \"{}\"", template.title),
                template.markdown_content,
            ));
        }

        // The exact arguments of a search a procedure carries (`{"node_type": ...`)
        // state conditions on status, not the vocabulary: "open", "done" and
        // "cancelled" appear in them as the values the filters compare. They are
        // left out of the sweep; a list written in the prose around them is not.
        fn without_search_arguments(text: &str) -> String {
            let mut out = String::new();
            let mut rest = text;
            while let Some(start) = rest.find("{\"node_type\"") {
                out.push_str(&rest[..start]);
                let mut depth = 0usize;
                let mut end = rest.len();
                for (offset, c) in rest[start..].char_indices() {
                    match c {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                end = start + offset + 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                rest = &rest[end..];
            }
            out.push_str(rest);
            out
        }

        for (name, text) in guidance {
            let text = without_search_arguments(&text);
            // Scope to a paragraph first, then to a sentence within it.
            //
            // Splitting the whole text on `.` alone is not sufficient: this
            // corpus's headings, bullets and `LABEL: value` lines routinely
            // carry no terminal period, so a lone `.` split lets unrelated
            // paragraphs merge into one fragment — measured at 16 of 235 real
            // fragments spanning a paragraph break, the largest swallowing a
            // five-item bullet list plus the paragraph after it. That
            // false-positives on guidance which enumerates nothing at all, and
            // the failure message would then tell its author to stop
            // hardcoding a list they never wrote.
            //
            // Splitting on `\n` instead is the opposite error: a markdown
            // bullet list puts each value on its own line, which caps the
            // score at 1 and misses four `- value` bullets — this corpus's own
            // house style, and the highest-value regression to catch.
            //
            // Nesting gets both: paragraphs stay separate, and a bullet list
            // within one paragraph is still scored as a unit.
            for paragraph in text.split("\n\n") {
                for sentence in paragraph.split('.') {
                    let found = seed_values_in(sentence);
                    assert!(
                        found.len() < 3,
                        "{name} hardcodes task.status's value list — {found:?} appear together \
                         in one passage:\n\n  {}\n\nThat list goes stale the moment a \
                         user extends the vocabulary via add_field_values \
                         (ADR-076), and a stale list is worse than none because the agent \
                         trusts it. Point at update_task_status's own status enum instead — \
                         with_live_task_statuses rewrites it from the stored schema each turn.",
                        sentence.trim()
                    );
                }
            }
        }
    }

    /// A tool with no `field_values` object parameter (e.g. `create_schema`,
    /// whose write shape is the unrelated `fields` array) must pass through
    /// unchanged rather than gaining a spurious `field_values` key.
    #[test]
    fn with_declared_field_values_ignores_a_tool_without_the_parameter() {
        let original = Tool::CreateSchema.definition();
        let unchanged =
            with_declared_field_values(Tool::CreateSchema.definition(), &[ticket_descriptor()]);
        assert_eq!(unchanged.parameters_schema, original.parameters_schema);
    }

    /// A tool whose `parameters_schema` has no `properties` object at all
    /// must be returned byte-for-byte unchanged — regression pin for a real
    /// bug caught in review: chained `[...]` indexing (`Value`'s `IndexMut`)
    /// would silently insert a `"properties": null` key on exactly this
    /// shape while still reporting "no field_values found", corrupting a
    /// tool's schema it was never supposed to touch.
    #[test]
    fn with_declared_field_values_does_not_insert_properties_on_a_bare_schema() {
        let bare = ToolDefinition {
            name: "bare_tool".to_string(),
            description: String::new(),
            parameters_schema: json!({}),
        };
        let original = bare.parameters_schema.clone();
        let unchanged = with_declared_field_values(bare, &[ticket_descriptor()]);
        assert_eq!(
            unchanged.parameters_schema, original,
            "a schema with no `properties` key must not gain one"
        );
    }

    /// A retrieved type with no fields of its own (`fields: []` — the same
    /// shape a real, minimal schema can have) must leave the bare-object
    /// fallback untouched, not turn into an explicit `properties: {}`. The
    /// latter reads to some JSON Schema consumers as "no legal keys", which
    /// is MORE restrictive than the untyped-object fallback, not a no-op.
    #[test]
    fn with_declared_field_values_does_not_narrow_to_empty_properties_for_a_fieldless_type() {
        let fieldless = nodespace_core::ops::entity_types_block::EntityTypeDescriptor {
            type_id: "empty_type".to_string(),
            name: Some("Empty Type".to_string()),
            fields: vec![],
            relationships: vec![],
            title_template: None,
        };
        let original = Tool::CreateNode.definition();
        let unchanged = with_declared_field_values(Tool::CreateNode.definition(), &[fieldless]);
        assert_eq!(
            unchanged.parameters_schema, original.parameters_schema,
            "a fieldless retrieved type must not narrow field_values to an empty properties map"
        );
    }

    /// The same field name declared with two DIFFERENT non-enum types across
    /// retrieved descriptors (a coincidental collision, not the same field on
    /// related types) must fall back to `string` — JSON Schema's most
    /// permissive scalar type — rather than silently keeping whichever
    /// descriptor happened to be processed first, which could reject a
    /// legal value for the type the model actually resolves `node_type` to.
    #[test]
    fn declared_field_values_properties_widens_a_conflicting_type_to_string() {
        let numeric_amount = nodespace_core::ops::entity_types_block::EntityTypeDescriptor {
            type_id: "a".to_string(),
            name: None,
            fields: vec![
                nodespace_core::ops::entity_types_block::EntityFieldDescriptor {
                    name: "amount".to_string(),
                    field_type: "number".to_string(),
                    item_type: None,
                    enum_values: vec![],
                    required: false,
                    description: None,
                },
            ],
            relationships: vec![],
            title_template: None,
        };
        let text_amount = nodespace_core::ops::entity_types_block::EntityTypeDescriptor {
            type_id: "b".to_string(),
            name: None,
            fields: vec![
                nodespace_core::ops::entity_types_block::EntityFieldDescriptor {
                    name: "amount".to_string(),
                    field_type: "text".to_string(),
                    item_type: None,
                    enum_values: vec![],
                    required: false,
                    description: None,
                },
            ],
            relationships: vec![],
            title_template: None,
        };
        let properties = declared_field_values_properties(&[numeric_amount, text_amount]);
        assert_eq!(
            properties["amount"]["type"], "string",
            "a field name with conflicting types across candidate schemas must widen to string, not silently pick one"
        );
    }

    /// Regression pin for a real bug caught in review: an enum-typed
    /// occurrence of a field name followed by a non-enum, type-conflicting
    /// occurrence of the SAME name widened `type` to `string` but left the
    /// first occurrence's `enum` array behind — over-constraining the field
    /// to the enum's members even though `type` now claims to accept any
    /// string. A legal value for the non-enum occurrence's own type (e.g.
    /// any free-text string) would then be silently rejected by the
    /// grammar, the exact class of defect `PATTERN.toml` measures this
    /// whole mechanism against. Checked in both field orders, since the
    /// union must not depend on which descriptor is processed first.
    #[test]
    fn declared_field_values_properties_clears_stale_enum_on_type_conflict() {
        let enum_priority =
            |type_id: &str| nodespace_core::ops::entity_types_block::EntityTypeDescriptor {
                type_id: type_id.to_string(),
                name: None,
                fields: vec![
                    nodespace_core::ops::entity_types_block::EntityFieldDescriptor {
                        name: "priority".to_string(),
                        field_type: "enum".to_string(),
                        item_type: None,
                        enum_values: vec![
                            "low".to_string(),
                            "medium".to_string(),
                            "high".to_string(),
                        ],
                        required: false,
                        description: None,
                    },
                ],
                relationships: vec![],
                title_template: None,
            };
        let text_priority =
            |type_id: &str| nodespace_core::ops::entity_types_block::EntityTypeDescriptor {
                type_id: type_id.to_string(),
                name: None,
                fields: vec![
                    nodespace_core::ops::entity_types_block::EntityFieldDescriptor {
                        name: "priority".to_string(),
                        field_type: "text".to_string(),
                        item_type: None,
                        enum_values: vec![],
                        required: false,
                        description: None,
                    },
                ],
                relationships: vec![],
                title_template: None,
            };

        for descriptors in [
            vec![enum_priority("a"), text_priority("b")],
            vec![text_priority("b"), enum_priority("a")],
        ] {
            let properties = declared_field_values_properties(&descriptors);
            assert_eq!(properties["priority"]["type"], "string");
            assert!(
                properties["priority"].get("enum").is_none(),
                "a stale enum array must not survive a type-widening conflict — got: {:?}",
                properties["priority"]
            );
        }
    }
}
