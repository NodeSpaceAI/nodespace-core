//! Shared types, traits, and interface contracts for agent subsystems.
//!
//! This module defines the foundational type definitions, trait interfaces,
//! and message formats that all agent-related subsystems code against. It
//! produces no runtime behavior -- only type definitions, trait declarations,
//! and module scaffolding.
//!
//! The inference-engine interface and its request and response types are
//! `nodespace-nlp-engine`'s, and are imported from there.
//!
//! Tauri event channel constants live in the desktop-app crate (they depend
//! on Tauri, which is not a dependency of this crate).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use nodespace_core::models::AiChatTurnOutcome;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use thiserror::Error;

use nodespace_nlp_engine::{ChatMessage, InferenceUsage, ModelError, ModelInfo, ToolDefinition};

// ---------------------------------------------------------------------------
// Error types
// ---------------------------------------------------------------------------

/// Errors returned by [`AgentToolExecutor`] methods.
#[derive(Debug, Error)]
pub enum ToolError {
    /// The requested tool name is not registered.
    #[error("unknown tool: {0}")]
    UnknownTool(String),

    /// The tool received invalid arguments.
    #[error("invalid arguments for tool {tool}: {reason}")]
    InvalidArguments {
        /// Name of the tool.
        tool: String,
        /// Explanation of what was wrong.
        reason: String,
    },

    /// A write named keys the type does not declare (ADR-112 section 11). Its own
    /// class so the agent loop can tell the user which value was refused and offer
    /// the field, instead of reading a malformed call.
    #[error("undeclared keys for tool {tool}: {}", undeclared_keys_message(.keys, .node_type))]
    UndeclaredKeys {
        /// Name of the tool.
        tool: String,
        /// The type the write was for.
        node_type: String,
        /// The keys no schema in its chain declares.
        keys: Vec<String>,
    },

    /// A write named an id that resolves to no node: a placeholder, a name in
    /// place of an id, or an id that no longer exists. Typed so the agent loop
    /// can refuse the call and ask the user, rather than read an error string.
    #[error("{tool} failed: no node has the id \"{id}\"")]
    UnresolvedId {
        /// Name of the tool.
        tool: String,
        /// The id that did not resolve, as the call gave it.
        id: String,
    },

    /// The tool execution itself failed.
    #[error("tool execution failed: {0}")]
    ExecutionFailed(String),

    /// Catch-all for unexpected errors.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// What a refused write says to the model: which keys, which type, and what to do.
/// The leading sentence is the shape [`parse_undeclared_keys`] reads back.
fn undeclared_keys_message(keys: &[String], node_type: &str) -> String {
    let list = keys
        .iter()
        .map(|key| format!("'{key}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let (verb, noun) = if keys.len() == 1 {
        ("is", "a field")
    } else {
        ("are", "fields")
    };
    format!(
        "{list} {verb} not {noun} of the type '{node_type}', so nothing was stored. A node takes \
         only the fields its type declares. Tell the user which value was refused and offer to \
         add the field to '{node_type}' as a separate request; adding it changes every \
         '{node_type}' node, so do not add it yourself and do not leave the value out without \
         saying so."
    )
}

/// How many refused keys a notice names; the rest are counted.
pub const REFUSED_KEYS_SHOWN: usize = 5;

/// The keys and the type of a write refused for keys its type does not declare, as
/// far as they can be repeated to a user: they come from the model's call, so only
/// a key of letters, digits and `_` and a type of those and `-` is named, and what
/// is not is counted in `unnamed` and left unsaid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndeclaredRefusal {
    /// The type the write was for, when it can be named.
    pub node_type: Option<String>,
    /// The keys that can be named, in order, at most [`REFUSED_KEYS_SHOWN`].
    pub keys: Vec<String>,
    /// How many keys are not named: not plain, or past the cap.
    pub unnamed: usize,
}

/// A name that is repeated to a user as it is: letters, digits, `_` and `-` (a front
/// matter key such as `due-date`), at most 64 bytes. The store echoes keys by the
/// same rule, so a key it did not echo cannot reappear here.
fn plain_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn plain_type(s: &str) -> bool {
    plain_key(s)
}

impl UndeclaredRefusal {
    /// A refusal from the structured error: the keys and the type as the tool
    /// reported them.
    pub fn from_parts(node_type: &str, keys: &[String]) -> Self {
        let named: Vec<String> = keys.iter().filter(|k| plain_key(k)).cloned().collect();
        let unnamed = keys.len() - named.len().min(keys.len());
        let shown: Vec<String> = named.iter().take(REFUSED_KEYS_SHOWN).cloned().collect();
        // A refusal that names no key is still a refused write: it carried a value.
        let unnamed = (unnamed + named.len() - shown.len()).max(usize::from(keys.is_empty()));
        Self {
            node_type: plain_type(node_type).then(|| node_type.to_string()),
            unnamed,
            keys: shown,
        }
    }
}

/// A refusal read from the store's own text, for a write whose error reaches only as
/// text (a user-defined type, a bulk or trusted write): the sentence
/// `'k' is not a field of the type 'T': no schema in its chain declares it`.
///
/// The sentence is accepted only where the store puts it: at the start of the text,
/// or after the exact prefixes a tool error carries, in this order and each at most
/// once: `tool execution failed: `, `<tool> failed: `, `Invalid update: `. A
/// sentence after any other text (`unknown node_type 'a: 'k' is not a field ...`) is
/// not a refusal, so text a caller chose cannot name the type or a key. The sentence
/// is matched whole, quoted keys and fixed words, and the store does not echo a key
/// of other characters. `None` when no such sentence is there.
pub fn parse_undeclared_keys(text: &str) -> Option<UndeclaredRefusal> {
    let mut rest = text;
    if let Some(after) = rest.strip_prefix("tool execution failed: ") {
        rest = after;
    }
    if let Some((tool, after)) = rest.split_once(" failed: ") {
        if !tool.is_empty()
            && tool
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            rest = after;
        }
    }
    if let Some(after) = rest.strip_prefix("Invalid update: ") {
        rest = after;
    }
    refusal_sentence(rest)
}

fn refusal_sentence(s: &str) -> Option<UndeclaredRefusal> {
    let mut rest = s;
    let mut keys: Vec<String> = Vec::new();
    loop {
        let inner = rest.strip_prefix('\'')?;
        let (key, after) = inner.split_once('\'')?;
        keys.push(key.to_string());
        match after.strip_prefix(", ") {
            Some(more) => rest = more,
            None => {
                rest = after;
                break;
            }
        }
    }
    let rest = rest
        .strip_prefix(" is not a field of the type '")
        .or_else(|| rest.strip_prefix(" are not fields of the type '"))?;
    let (node_type, after) = rest.split_once('\'')?;
    after
        .starts_with(": no schema in its chain declares it")
        .then_some(())?;
    Some(UndeclaredRefusal::from_parts(node_type, &keys))
}

// ---------------------------------------------------------------------------
// Enums
// ---------------------------------------------------------------------------

/// External agent CLI catalogued for PTY spawning (ADR-032).
///
/// The serde form is the agent's id everywhere one is written or typed: the
/// launch request, a chat node's `agent` field, the CLI and the skill
/// installer all use it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentType {
    ClaudeCode,
    Codex,
    Antigravity,
    Pi,
    #[serde(rename = "opencode")]
    OpenCode,
}

impl AgentType {
    /// Every catalogued agent, in catalog order.
    pub const ALL: [Self; 5] = [
        Self::ClaudeCode,
        Self::Codex,
        Self::Antigravity,
        Self::Pi,
        Self::OpenCode,
    ];

    /// The agent's id: its serde form.
    pub const fn id(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::Pi => "pi",
            Self::OpenCode => "opencode",
        }
    }

    /// The agent an id names, or `None` for an id no agent has.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|agent| agent.id() == id)
    }
}

/// Current status of the local agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LocalAgentStatus {
    /// Agent is idle, waiting for user input.
    Idle,
    /// Agent is processing a request (pre-generation).
    Thinking,
    /// Agent is executing a tool.
    ToolExecution {
        /// Name of the tool currently being executed.
        tool_name: String,
    },
    /// Agent is streaming a response to the user.
    Streaming,
    /// Agent encountered an error.
    Error {
        /// Human-readable error description.
        message: String,
    },
}

// ---------------------------------------------------------------------------
// Structs -- Tools
// ---------------------------------------------------------------------------

/// Result of a single tool invocation, returned to the model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    /// ID of the tool call this result corresponds to.
    pub tool_call_id: String,
    /// Name of the tool that was executed.
    pub name: String,
    /// The output produced by the tool.
    pub result: serde_json::Value,
    /// Whether the tool execution itself failed.
    pub is_error: bool,
}

/// Complete record of a tool execution for session history / debugging.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolExecutionRecord {
    /// ID of the tool call.
    pub tool_call_id: String,
    /// Name of the tool.
    pub name: String,
    /// Arguments passed to the tool.
    pub args: serde_json::Value,
    /// Output produced by the tool.
    pub result: serde_json::Value,
    /// Whether the tool execution failed.
    pub is_error: bool,
    /// Wall-clock duration of execution in milliseconds.
    pub duration_ms: u64,
}

// ---------------------------------------------------------------------------
// Structs -- Model Management
// ---------------------------------------------------------------------------

/// Event payload emitted during model download progress.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadEvent {
    /// Identifier of the model being downloaded.
    pub model_id: String,
    /// Bytes downloaded so far.
    pub bytes_downloaded: u64,
    /// Total bytes to download.
    pub bytes_total: u64,
    /// Current download speed in bytes per second.
    pub speed_bps: u64,
}

// ---------------------------------------------------------------------------
// Structs -- Agent Session
// ---------------------------------------------------------------------------

/// State of a local agent conversation session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSession {
    /// Unique session identifier.
    pub id: String,
    /// Identifier of the model used for this session, if any.
    pub model_id: Option<String>,
    /// Ordered list of messages in this session.
    pub messages: Vec<ChatMessage>,
    /// Current status of the local agent.
    pub status: LocalAgentStatus,
    /// When the session was created.
    pub created_at: DateTime<Utc>,
    /// Record of tool executions during this session.
    pub tool_executions: Vec<ToolExecutionRecord>,
    /// Cached dynamic context string (workspace schemas, collections, playbooks).
    /// Built once per session on first turn, then reused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_context: Option<String>,
    /// Full system prompt override (bypasses PromptAssembler / fallback).
    /// Integration tests inject a pre-built prompt without a live database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_override: Option<String>,

    /// Writes completed in *earlier* turns of this conversation.
    ///
    /// The session is rebuilt from persisted messages on every turn, so this is
    /// the only channel by which a turn can know what previous turns already
    /// wrote. The tool-execution path consults it to refuse a repeat
    /// deterministically, rather than relying on the model to honour a prompt
    /// note saying the work is done.
    ///
    /// Empty for sessions with no prior writes, and for callers that do not
    /// persist history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_writes: Vec<PriorWrite>,

    /// The schema changes the previous turn's `update_schema` refused for the
    /// user's agreement, each as its arguments without `force` (see
    /// `schema_change_identity`). A call with `force` runs with it only when
    /// it repeats one of these; any other `force` is dropped, so the tool
    /// names what the change breaks before anything is written.
    ///
    /// Kept by the caller between turns, because the session is rebuilt every
    /// turn. Empty for a caller that keeps none, which only makes every
    /// change with dependents ask again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agreements_asked: Vec<serde_json::Value>,

    /// Whether Stage-2 candidate-block injection is disabled for this
    /// session's model.
    ///
    /// Set by the caller (`LocalAgentService`) from a cached routing-probe
    /// verdict (see `local_agent::routing_probe`) when the session's model is
    /// loaded — the loop itself never probes. The routing-reliability matrix
    /// (`tests/it/live_openai_compat_routing.rs`) found this a per-model
    /// property: injecting the candidate block suppresses tool-calling
    /// outright on some served models, independent of the block's content.
    /// `false` for every session whose model was never probed (the native
    /// path, and any served model before its first load completes), which
    /// preserves today's behavior for everything this was not measured on.
    #[serde(default)]
    pub routing_disabled: bool,

    /// Existing nodes the entity-resolution tier matched against this turn's
    /// message — the structured form of the prompt's `MENTIONED ENTITIES`
    /// block.
    ///
    /// The prompt tells the model these exist; this lets the tool-execution
    /// path enforce it. Measured on the locked model, a `create_node` for an
    /// entity rendered in that block went ahead and duplicated it under every
    /// instruction channel tried, so the collision is refused structurally
    /// rather than left to the model's judgment.
    ///
    /// Empty when resolution found nothing, did not run, or the caller builds
    /// no workspace context.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentioned_entities: Vec<MentionedEntity>,

    /// How each earlier turn of this conversation ended, oldest first.
    ///
    /// The record ADR-038's "at most one clarification per intent" contract
    /// is enforced from: `messages` carries only each turn's text, which
    /// cannot tell a prose question from an answer. The loop appends to it as
    /// each turn ends; a caller that rebuilds the session from persisted
    /// history seeds it from the outcomes persisted with those messages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_turns: Vec<PriorTurn>,

    /// The skills this session's chat pins (ADR-090 §5), each marked
    /// `pinned`. Every routed turn offers them to Stage 2 beside the
    /// candidates retrieval returns. Set by the caller that rebuilds the
    /// session from its chat; empty for a chat that pins no skill.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_skills: Vec<SkillCandidate>,

    /// The other nodes this session's chat pins: what the conversation is
    /// about (ADR-090 §4). Stage 1 is told of them beside the pinned skills,
    /// so a request that names nothing is read as one about them. Empty for
    /// a chat that pins no such node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_subjects: Vec<PinnedSubject>,

    /// The options of the message the chat was opened with (ADR-090 §3),
    /// while they are the ones on offer. A message that is one of them in a
    /// chat that pins a skill is routed without asking Stage 1 (ADR-090 §5).
    /// Empty on a turn that answers a later message's own options, and in a
    /// chat the user opened.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offered_options: Vec<String>,

    /// Every `nodespace://` id a tool result or system record has produced in
    /// this session: the only ids a reply may link.
    ///
    /// Written where such content enters the session: from the history a
    /// session is created with, and by [`AgentSession::push_tool_result`] and
    /// [`AgentSession::push_system_record`], which are how a tool or system
    /// message is appended. It does not depend on `messages`, so history
    /// summarization, which replaces messages with the model's own text,
    /// leaves it whole. What the user typed, the model said, a tool call
    /// passed as an argument or the conversation summary mentions never
    /// enters it.
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub grounded_node_uris: HashSet<String>,
}

/// A node a chat pins that is not a skill, as Stage 1 is told of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedSubject {
    /// The node's name, when it has one.
    pub title: Option<String>,
    /// The node's type.
    pub node_type: String,
}

/// An earlier turn as the clarification contract sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorTurn {
    /// How the turn ended.
    pub outcome: AiChatTurnOutcome,
    /// The reply the user saw — for a clarification, the question asked.
    pub response: String,
}

/// An existing node named in the current message, as the entity-resolution
/// tier resolved it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionedEntity {
    /// Bare node id, as `MENTIONED ENTITIES` renders it.
    pub id: String,
    /// The node's stored title.
    pub title: String,
    /// The node's type id.
    pub node_type: String,
}

/// A write completed in an earlier turn, as the duplicate guard sees it.
///
/// `tool` plus `canonical_args` is the write's identity; `node_id` and `summary`
/// exist so a refusal can name what already exists rather than reporting a bare
/// "duplicate", which the model could not relay usefully to the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorWrite {
    /// Tool that performed the write.
    pub tool: String,
    /// The call's arguments, canonicalised — see `canonical_args`.
    pub canonical_args: String,
    /// Node the write produced, when the tool reported one.
    pub node_id: Option<String>,
    /// Short label for the written node, when available.
    pub summary: Option<String>,
}

/// Structured question/options from `route_clarify` (ADR-038), preserved
/// alongside the flattened `response` text so the frontend can render
/// clickable options instead of parsing markdown bullets back out of prose.
///
/// `response` on [`AgentTurnResult`] still carries `format_clarification`'s
/// flattened text for the internal LLM-facing history and any plain-text
/// reader of `response`. This struct is the additional structured channel the
/// UI needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClarifyPrompt {
    /// The specific question put to the user.
    pub question: String,
    /// Concrete options to offer, when the model supplied any.
    pub options: Vec<String>,
    /// Deletes a yes to this question would run. Non-empty only when the
    /// question is a delete confirmation — see
    /// `local_agent::deletion_confirmation`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_deletions: Vec<crate::local_agent::deletion_confirmation::PendingDeletion>,
}

/// Result of a complete agent turn (one round of generation + tool execution).
///
/// Captures the final assistant response text, any tool calls that were made
/// and executed, and token usage for the turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentTurnResult {
    /// The final text response produced by the agent (after all tool calls).
    pub response: String,
    /// The model's internal reasoning (chain-of-thought) accumulated across all
    /// ReAct iterations of this turn. `None` when the model produced none.
    pub reasoning: Option<String>,
    /// Tool calls that were made and executed during this turn.
    pub tool_calls_made: Vec<ToolExecutionRecord>,
    /// Token usage statistics for this turn.
    pub usage: InferenceUsage,
    /// `Some` when this turn's response is a `route_clarify` question rather
    /// than an ordinary reply — carries the structured question/options
    /// `response` flattens into text, so the frontend can render them
    /// distinctly. `None` for every other turn, including ordinary
    /// zero-tool-call replies that merely phrase themselves as a question
    /// (see the scope note on `agent_loop::run_turn`).
    #[serde(default)]
    pub clarify: Option<ClarifyPrompt>,
}

impl AgentTurnResult {
    /// How this turn ended, derived from what it did rather than what it said.
    ///
    /// Acting means changing the graph: a turn is `Acted` only when a write
    /// succeeded. A turn that only read is `Replied`, because reading and then
    /// replying looks the same whether the reply showed what was found or
    /// asked about it (a search that found two matches, then asked which in
    /// prose). Counting reads as acting let a search close the intent before
    /// every prose question, so no question was ever on record.
    ///
    /// A composed clarifying question wins over anything the turn did on the
    /// way to it. A delete confirmation carries a question too, but it is the
    /// delete resolving its target, not a clarification: it counts as acting.
    pub fn outcome(&self) -> AiChatTurnOutcome {
        match &self.clarify {
            Some(c) if c.pending_deletions.is_empty() => AiChatTurnOutcome::Clarified,
            Some(_) => AiChatTurnOutcome::Acted,
            None if self.tool_calls_made.iter().any(|r| {
                !r.is_error && crate::local_agent::tools::is_write_call(&r.name, &r.args)
            }) =>
            {
                AiChatTurnOutcome::Acted
            }
            None => AiChatTurnOutcome::Replied,
        }
    }
}

// ---------------------------------------------------------------------------
// Traits
// ---------------------------------------------------------------------------

/// Manager for the local model catalog: download, verify, load, and unload.
#[async_trait]
pub trait ModelManager: Send + Sync {
    /// List all known models in the catalog.
    async fn list(&self) -> Result<Vec<ModelInfo>, ModelError>;

    /// Begin downloading a model by its identifier.
    async fn download(&self, model_id: &str) -> Result<(), ModelError>;

    /// Cancel an in-progress download.
    async fn cancel_download(&self, model_id: &str) -> Result<(), ModelError>;

    /// Delete a downloaded model from disk.
    async fn delete(&self, model_id: &str) -> Result<(), ModelError>;

    /// Load a downloaded model into memory for inference.
    async fn load(&self, model_id: &str) -> Result<(), ModelError>;

    /// Unload the currently loaded model, freeing resources.
    async fn unload(&self) -> Result<(), ModelError>;

    /// Return the identifier of the currently loaded model, if any.
    async fn loaded_model(&self) -> Result<Option<String>, ModelError>;

    /// Return the identifier of the recommended default model.
    async fn recommended_model(&self) -> Result<String, ModelError>;
}

/// A skill candidate returned by the deterministic retrieval step.
///
/// Produced by [`AgentToolExecutor::retrieve_skills`], not by a model tool
/// call. ADR-038 keeps retrieval out of the model's hands so the system can
/// bound the candidate count and apply the trust filter; this struct is what
/// crosses that boundary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillCandidate {
    /// Node id of the matched skill.
    pub id: String,
    /// Skill name (the node's content).
    pub name: String,
    /// The skill's `use_for` property — the index key retrieval matched on.
    pub use_for: String,
    /// Raw retrieval score. The mechanical half of the Stage-2 gate; the
    /// model's judgment is the other, independently-sourced half.
    pub score: f32,
    /// Tools this skill is permitted to fire. Also the source of the skill's
    /// blast radius — see [`SkillCandidate::is_mutating`].
    pub tools: Vec<String>,
    /// The skill's full instruction subtree, rendered to markdown.
    pub instructions: String,
    /// Schema metadata scoped to this skill, as returned by retrieval.
    pub schema_metadata: serde_json::Value,
    /// Whether `schema_metadata` is the skill's linked schemas and their
    /// subtypes, rather than retrieval's fallback for a skill that links to
    /// none. Only a linked set can hold a turn to its types — see
    /// `routing::offered_types`.
    pub schemas_linked: bool,
    /// The lane retrieval ranked the skill in (ADR-038). A procedure never
    /// leads a turn, so it never decides which candidate may offer a tool that
    /// removes user data.
    pub role: nodespace_core::models::SkillRole,
    /// Whether the chat pins this skill (ADR-090 §5). A pinned skill is a
    /// candidate on every routed turn of its chat, whatever retrieval scored
    /// it: the pin, not the score, is what makes it eligible.
    pub pinned: bool,
}

/// Outcome of the deterministic retrieval step.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkillRetrieval {
    /// Candidates, highest score first, already truncated to the bounded K.
    pub candidates: Vec<SkillCandidate>,
}

/// Executor for agent tools (function calling).
///
/// Each tool is identified by name and accepts/returns JSON values.
#[async_trait]
pub trait AgentToolExecutor: Send + Sync {
    /// Return definitions of all currently available tools.
    async fn available_tools(&self) -> Result<Vec<ToolDefinition>, ToolError>;

    /// Execute a tool by name with the given JSON arguments.
    async fn execute(&self, name: &str, args: serde_json::Value) -> Result<ToolResult, ToolError>;

    /// Whether skill retrieval is wired up and worth spending a routing turn on.
    ///
    /// Stage 1 costs a full model generation, so the loop asks first: with no
    /// retrieval behind it there are no candidates to judge and the query it
    /// produces goes nowhere. Executors that do not implement
    /// [`AgentToolExecutor::retrieve_skills`] inherit `false` here and keep the
    /// single-turn behaviour, which is also what keeps routing out of the way
    /// of test doubles that never opted into it.
    async fn routing_available(&self) -> bool {
        false
    }

    /// Run semantic retrieval over the skill registry as a **deterministic
    /// system step**, returning at most `limit` candidates.
    ///
    /// This is deliberately not a model-facing tool. ADR-038 rejects the
    /// single-turn pull (the model calling retrieval itself) because it
    /// "removes the system's ability to bound K and enforce the trust
    /// boundary" — both of which happen here instead.
    ///
    /// The default returns no candidates, which the agent loop treats as the
    /// documented degraded path: with nothing retrieved there is nothing for
    /// Stage-2 to judge, so the turn proceeds on the general tool surface
    /// rather than failing. Test doubles that do not exercise routing inherit
    /// this and need no implementation.
    async fn retrieve_skills(
        &self,
        _query: &str,
        _limit: usize,
    ) -> Result<SkillRetrieval, ToolError> {
        Ok(SkillRetrieval::default())
    }

    /// Names of every skill in the registry, for Stage 1 to know which
    /// capabilities exist.
    ///
    /// Names only: Stage 1 decides whether a request can be described, not
    /// which skill serves it — retrieval still does that. The default is empty,
    /// which leaves the Stage-1 prompt without the line.
    async fn skill_names(&self) -> Vec<String> {
        Vec::new()
    }

    /// Names of the types the user has defined, for Stage 1 to recognise one
    /// a request names.
    ///
    /// Every one, not a retrieved few: Stage 1 lists only the types the
    /// message names, so which of them it may list has to be the same
    /// question asked of all of them. The default is empty, which leaves
    /// Stage 1 with the built-in types alone.
    async fn user_type_names(&self) -> Vec<String> {
        Vec::new()
    }

    /// The type of the node `id` names, or `None` when there is no such node.
    ///
    /// Asked at dispatch on a turn held to an offered set of types
    /// (`routing::offered_types`), for a tool that names the node it changes
    /// and no type. A read that fails is an error, not `None`: the caller
    /// lets a call on a missing node through to the tool's own error, and
    /// must not do the same for a node whose type it could not check. The
    /// default knows no node, which holds no call.
    async fn node_type(&self, _id: &str) -> Result<Option<String>, ToolError> {
        Ok(None)
    }

    /// `task.status`'s currently-declared values (`core_values` +
    /// `user_values`), used to keep `update_task_status`'s parameter `enum`
    /// in step with a vocabulary ADR-076 lets a user extend at
    /// any time.
    ///
    /// The default returns `None`, meaning "no live vocabulary available" —
    /// the tool definition then keeps the static `enum` from
    /// `def_update_task_status`. That is the correct degraded behaviour
    /// rather than an empty list, which as a JSON Schema `enum` would admit
    /// no value at all and make the tool uncallable. Test doubles inherit it
    /// and need no implementation.
    async fn task_status_values(&self) -> Option<Vec<String>> {
        None
    }
}
