//! Session end for a terminal chat: marks the session's `ai-chat-pty` node
//! ended and, when capture is enabled, saves what the session left behind.
//!
//! A terminal chat's node exists before its session launches (ADR-088,
//! ADR-034): it is created up front and its id is passed through
//! `LaunchSession`. At session end that node is **backfilled**; a new node is
//! never minted.
//!
//! [`finalize_capture`] is called by the agent session handler after the PTY
//! process exits. It always records the session's own state (`session_status`,
//! `session_id`, `exit_code`, `last_active`): a chat left `active` would read
//! as a session still running. Capture is the opt-in part, and is about the
//! session's content: with `capture.enabled = true` at the `full` level the
//! node also gets the transcript.
//!
//! What capture can record is deliberately limited: NodeSpace only sees the
//! terminal's raw output stream, which has no recoverable turn structure, so
//! a terminal chat has no messages and no summary. It has instead what the
//! session produced and the title its agent gave the terminal
//! (<nodespace://d8b11ca0-f792-4a2f-b76a-7c277840a583>):
//!
//! - the nodes the session wrote are listed on `wrote` edges from the chat,
//!   each saying whether the session created or changed the node. The list
//!   comes from the session's write journal ([`crate::services::session_journal`]),
//!   which holds ids and versions and is not part of capture;
//! - the chat is renamed to the terminal title, unless the session set none or
//!   the chat was renamed while the session ran.
//!
//! The transcript is the raw scrollback. It may hold secrets and cannot be
//! scrubbed, so it is `local_only`.
//!
//! `session_id` is the id the harness gave its own conversation, the one its
//! resume flag takes (ADR-061 §6), not the PTY session's: that one names a
//! process that no longer exists.
//!
//! The call is fire-and-forget from the session lifecycle perspective: any
//! error is logged but does not surface to the user or block teardown.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use nodespace_agent::pty::{ExitStatus, SessionCapture};
use nodespace_core::models::{AiChatSessionStatus, CoreNodeType, NodeUpdate};
use nodespace_core::services::{NodeService as CoreNodeService, NodeServiceError};
use serde_json::json;
use uuid::Uuid;

use nodespace_types::{
    CaptureContent, DatabaseSettingsFields, AI_CHAT_PTY_WROTE_ACTION, AI_CHAT_PTY_WROTE_CHANGED,
    AI_CHAT_PTY_WROTE_CREATED, AI_CHAT_WROTE,
};

use super::session_journal::{journal_path, read_writes};

/// What capture reads from the session's database when a session starts
/// (ADR-095): whether a finished session is saved and how much of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureConfig {
    pub enabled: bool,
    pub content: CaptureContent,
}

impl From<&DatabaseSettingsFields> for CaptureConfig {
    fn from(settings: &DatabaseSettingsFields) -> Self {
        Self {
            enabled: settings.capture_enabled,
            content: settings.capture_content,
        }
    }
}

/// How many times the write is attempted when another writer changes the node
/// between the read of its version and the write.
const MAX_WRITE_ATTEMPTS: usize = 5;

/// Where a session's write journal is kept, and which database's nodes the
/// chat lists from it.
#[derive(Debug, Clone)]
pub struct SessionJournal {
    /// The directory of the journals (`<state dir>/journals`).
    pub dir: PathBuf,
    /// The id of the chat's database, as the CLI wrote it into each entry
    /// (empty when the daemon routes no database ids).
    pub database: String,
}

/// Parameters describing a completed PTY session.
pub struct CompletedSession {
    /// The PTY session's id. It identifies the session in logs; it is not
    /// stored, since the process it named is gone.
    pub id: Uuid,
    /// ID of the `ai-chat-pty` node this session is a view onto. The node is
    /// created up front (before launch). `None` for a session launched
    /// without a node (from the CLI), in which case nothing is written.
    pub node_id: Option<String>,
    pub ended_at: DateTime<Utc>,
    pub exit_status: ExitStatus,
    /// The id the harness gave its own conversation, which its resume flag
    /// takes, as its plugin reported it. `None` for a harness with no plugin,
    /// or one that exited before its plugin reported. It also names the
    /// session's write journal.
    pub harness_session_id: Option<String>,
    /// The chat's name when the session launched. The chat is renamed to the
    /// terminal's title only while it still has this name.
    pub name_at_launch: Option<String>,
    /// Where the session's write journal is read from. `None` when the state
    /// directory cannot be resolved: no list is recorded.
    pub journal: Option<SessionJournal>,
}

/// Record the end of a session on its existing `ai-chat-pty` node.
///
/// Returns `Ok(Some(node_id))` if the node was written, `Ok(None)` if no
/// `node_id` was associated with the session, or `Err` on an ops failure.
/// Callers should log errors and continue — a failed write must not affect
/// session teardown.
///
/// The caller is responsible for reading `CaptureConfig` from the session's
/// database once at session-launch time and passing the snapshot in here, so
/// this function doesn't re-read the settings on every session end.
///
/// Only a terminal chat is written: `LaunchSession` takes any node id, and a
/// node of another type is refused here rather than left to its schema, which
/// for a user-defined type would accept the session fields.
///
/// The write goes through the normal validated update, at the node's current
/// version: the fields are checked against the closed `ai-chat-pty` schema
/// like any other write. A viewer may edit the same node while the session
/// ends (a rename, say), so a version conflict is an ordinary race and is
/// retried against the fresh version rather than dropping the write.
///
/// The session's end is recorded first, so the session never reads as running
/// while the rest is done. The rename and the list of what the session wrote
/// follow, and a failure of either is logged and costs the session's end
/// nothing.
pub async fn finalize_capture(
    session: &CompletedSession,
    capture: &SessionCapture,
    node_service: &Arc<CoreNodeService>,
    config: &CaptureConfig,
) -> anyhow::Result<Option<String>> {
    let Some(node_id) = session.node_id.as_deref() else {
        tracing::warn!(
            session_id = %session.id,
            "session end: no node_id associated with session, nothing to write"
        );
        return Ok(None);
    };

    let properties = build_session_end_properties(session, capture, config);
    write_at_current_version(node_service, node_id, properties, || async {
        Ok(Some(terminal_chat(node_service, node_id).await?.version))
    })
    .await?;

    tracing::info!(
        session_id = %session.id,
        node_id = %node_id,
        captured = config.enabled,
        "session end: wrote ai-chat-pty node"
    );

    if let Err(error) = rename_to_terminal_title(session, capture, node_service, node_id).await {
        tracing::warn!(
            session_id = %session.id,
            node_id = %node_id,
            error = %error,
            "session end: failed to rename the chat to the terminal's title (non-fatal)"
        );
    }
    if let Err(error) = record_session_writes(session, node_service, node_id).await {
        tracing::warn!(
            session_id = %session.id,
            node_id = %node_id,
            error = %error,
            "session end: failed to list what the session wrote (non-fatal)"
        );
    }
    Ok(Some(node_id.to_string()))
}

/// The name a terminal title gives a chat: the title without the status glyph
/// or symbols an agent puts before it, and without surrounding whitespace.
/// `None` when nothing is left.
fn name_from_title(title: &str) -> Option<String> {
    let name = title
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .trim_end();
    (!name.is_empty()).then(|| name.to_string())
}

/// Rename the chat to the title its agent gave the terminal.
///
/// The chat is left alone when the session set no title, when the title is
/// empty once cleaned, or when the chat's name is no longer the one it had at
/// launch: a name someone typed while the session ran is theirs.
async fn rename_to_terminal_title(
    session: &CompletedSession,
    capture: &SessionCapture,
    node_service: &Arc<CoreNodeService>,
    node_id: &str,
) -> anyhow::Result<()> {
    let Some(name) = capture.title().and_then(name_from_title) else {
        return Ok(());
    };
    let Some(name_at_launch) = session.name_at_launch.as_deref() else {
        return Ok(());
    };
    let renamed = write_update_at_current_version(
        node_service,
        node_id,
        NodeUpdate::new().with_content(name),
        || async {
            let node = terminal_chat(node_service, node_id).await?;
            Ok((node.content == name_at_launch).then_some(node.version))
        },
    )
    .await?;
    if !renamed {
        tracing::debug!(
            session_id = %session.id,
            node_id = %node_id,
            "session end: the chat was renamed while the session ran, its name is kept"
        );
    }
    Ok(())
}

/// Record a `wrote` edge from the chat to each node of its database the
/// session wrote, from the session's write journal, and remove the journal.
///
/// A node the session wrote and that no longer exists is left out, and so is
/// the chat itself. A session with no reported conversation id has no journal
/// to read, and a journal that cannot be read records nothing: neither is an
/// error, since the list is a convenience on top of the session's end.
async fn record_session_writes(
    session: &CompletedSession,
    node_service: &Arc<CoreNodeService>,
    chat_id: &str,
) -> anyhow::Result<()> {
    let (Some(journal), Some(conversation)) =
        (&session.journal, session.harness_session_id.as_deref())
    else {
        return Ok(());
    };
    let Some(path) = journal_path(&journal.dir, conversation) else {
        return Ok(());
    };
    let writes = read_writes(&path, &journal.database);
    // Read once: whatever it held is now the chat's list, or was unreadable.
    if let Err(error) = std::fs::remove_file(&path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::debug!(path = %path.display(), %error, "session end: could not remove the write journal");
        }
    }
    let writes = match writes {
        Ok(writes) => writes,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "session end: the write journal cannot be read, no list recorded");
            return Ok(());
        }
    };

    for write in writes.iter().filter(|write| write.node_id != chat_id) {
        if node_service.get_node(&write.node_id).await?.is_none() {
            continue;
        }
        let action = if write.created {
            AI_CHAT_PTY_WROTE_CREATED
        } else {
            AI_CHAT_PTY_WROTE_CHANGED
        };
        node_service
            .create_relationship(
                chat_id,
                AI_CHAT_WROTE,
                &write.node_id,
                json!({ AI_CHAT_PTY_WROTE_ACTION: action }),
            )
            .await?;
    }
    Ok(())
}

/// Remove the list of what the chat's previous session wrote: a new session on
/// the chat starts a new list. Does nothing for a node that is not a terminal
/// chat. Errors are returned for the caller to log; a launch does not fail
/// for them.
pub async fn clear_session_writes(
    node_service: &Arc<CoreNodeService>,
    chat_id: &str,
) -> anyhow::Result<()> {
    let Some(node) = node_service.get_node(chat_id).await? else {
        return Ok(());
    };
    if !node_service
        .type_is_a(&node.node_type, CoreNodeType::AiChatPty)
        .await?
    {
        return Ok(());
    }
    for written in node_service
        .get_related_nodes(chat_id, AI_CHAT_WROTE, "out")
        .await?
    {
        node_service
            .delete_relationship(chat_id, AI_CHAT_WROTE, &written.id)
            .await?;
    }
    Ok(())
}

/// The terminal chat as stored now, whose version the validated update
/// expects. A node that is not a terminal chat (or of a type extending one)
/// is refused.
async fn terminal_chat(
    node_service: &Arc<CoreNodeService>,
    node_id: &str,
) -> anyhow::Result<nodespace_core::models::Node> {
    let node = node_service
        .get_node(node_id)
        .await
        .map_err(|e| anyhow::anyhow!("session end: failed to read ai-chat-pty node: {e}"))?
        .ok_or_else(|| anyhow::anyhow!("session end: ai-chat-pty node {node_id} not found"))?;
    let is_terminal_chat = node_service
        .type_is_a(&node.node_type, CoreNodeType::AiChatPty)
        .await
        .map_err(|e| anyhow::anyhow!("session end: failed to resolve the node's type: {e}"))?;
    if !is_terminal_chat {
        return Err(anyhow::anyhow!(
            "session end: node {node_id} is a '{}', not a terminal chat",
            node.node_type
        ));
    }
    Ok(node)
}

/// Write `properties` through the validated update at the version
/// `read_version` reports, re-reading and retrying when another writer got
/// there first. Any other refusal fails the same way every attempt, so it is
/// returned at once.
///
/// `read_version` is asked before every attempt, and decides whether the
/// write is still wanted: `None` means the node no longer calls for it, and
/// nothing is written. Returns whether the write happened.
///
/// It is a parameter so a test can hand back a version that has already been
/// overtaken, which is the race this loop exists for.
pub(crate) async fn write_at_current_version<F, Fut>(
    node_service: &Arc<CoreNodeService>,
    node_id: &str,
    properties: serde_json::Value,
    read_version: F,
) -> anyhow::Result<bool>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<Option<i64>>>,
{
    write_update_at_current_version(
        node_service,
        node_id,
        NodeUpdate::new().with_properties(properties),
        read_version,
    )
    .await
}

/// [`write_at_current_version`] for any update, not only one of properties.
async fn write_update_at_current_version<F, Fut>(
    node_service: &Arc<CoreNodeService>,
    node_id: &str,
    update: NodeUpdate,
    mut read_version: F,
) -> anyhow::Result<bool>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<Option<i64>>>,
{
    for attempt in 0..MAX_WRITE_ATTEMPTS {
        let Some(version) = read_version().await? else {
            return Ok(false);
        };
        let update = update.clone();
        // Session end records `last_active`, `exit_code`, `session_id`,
        // `summary` and `transcript`: system fields this service alone writes.
        match node_service
            .maintaining_system_fields(node_service.update_node(node_id, version, update))
            .await
        {
            Ok(_) => return Ok(true),
            Err(NodeServiceError::VersionConflict { .. }) if attempt + 1 < MAX_WRITE_ATTEMPTS => {
                tracing::debug!(
                    node_id,
                    attempt,
                    "version conflict writing session end, retrying"
                );
            }
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "session end: failed to write ai-chat-pty node: {e}"
                ))
            }
        }
    }
    Err(anyhow::anyhow!(
        "session end: failed to write ai-chat-pty node {node_id} after {MAX_WRITE_ATTEMPTS} attempts"
    ))
}

/// Build the properties a finished session writes to its terminal chat.
///
/// Every key is a field the chat's schema chain declares, under its bare
/// name: `session_status`, `session_id`, `transcript` and `exit_code` are
/// `ai-chat-pty`'s, and `summary` and `last_active` the `ai-chat` base's. The
/// update pipeline places each in its declaring schema's bucket.
///
/// A node can host one session after another, and every field here describes
/// the session that just ended. So each is written every time, as this
/// session's value or as a null that clears the previous session's: the node
/// never shows one session's id, summary or transcript against another's
/// exit code.
///
/// - The session's own state is always recorded: `ended`, its exit code, and
///   the harness's id for the conversation, when the harness left one.
/// - The transcript, the raw scrollback, is kept only when capture is enabled
///   at the `full` level.
/// - The summary is always cleared here: a terminal chat has none, and a
///   session that left one would show it against another's exit code.
///
/// When the session started and ended are the node's own `created_at` and
/// `last_active`, and who ran it is the node's `agent`, set when the session
/// launched; none of them is written again under a second name.
///
/// Extracted so tests can verify property construction without a NodeService.
fn build_session_end_properties(
    session: &CompletedSession,
    capture: &SessionCapture,
    config: &CaptureConfig,
) -> serde_json::Value {
    let saves_transcript = config.enabled && config.content == CaptureContent::Full;
    json!({
        "session_status": AiChatSessionStatus::Ended,
        "last_active": session.ended_at.to_rfc3339(),
        "exit_code": session.exit_status.code,
        "session_id": session.harness_session_id,
        "summary": serde_json::Value::Null,
        "transcript": saves_transcript.then(|| capture.transcript()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use nodespace_agent::pty::OutputChunk;
    use nodespace_core::models::AiChatPtyNode;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The id a harness gave its conversation, as opposed to the PTY
    /// session's (`Uuid::nil()` in these tests).
    const HARNESS_SESSION_ID: &str = "0c5a8c1e-7d0b-4b5e-9f3a-2f1d6f0f8a01";

    /// The name `create_chat` gives a chat, and so the one it has at launch.
    const LAUNCH_NAME: &str = "Terminal session";

    fn make_session() -> CompletedSession {
        let ts = Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap();
        CompletedSession {
            id: Uuid::nil(),
            node_id: Some("ai-chat-node-1".to_string()),
            ended_at: ts,
            exit_status: ExitStatus {
                code: 0,
                success: true,
            },
            harness_session_id: Some(HARNESS_SESSION_ID.to_string()),
            name_at_launch: Some(LAUNCH_NAME.to_string()),
            journal: None,
        }
    }

    fn make_capture_with(text: &str) -> SessionCapture {
        let mut c = SessionCapture::new();
        c.push(OutputChunk {
            data: text.as_bytes().to_vec(),
            timestamp: Utc::now(),
        });
        c
    }

    fn capturing(content: CaptureContent) -> CaptureConfig {
        CaptureConfig {
            enabled: true,
            content,
        }
    }

    fn not_capturing() -> CaptureConfig {
        CaptureConfig {
            enabled: false,
            content: CaptureContent::Full,
        }
    }

    fn keys(properties: &serde_json::Value) -> Vec<&str> {
        let mut keys: Vec<&str> = properties
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }

    async fn test_node_service(tmp: &tempfile::TempDir) -> Arc<CoreNodeService> {
        let mut store = Arc::new(
            nodespace_core::db::SqliteStore::new(tmp.path().join("capture.db"))
                .await
                .unwrap(),
        );
        Arc::new(CoreNodeService::new(&mut store).await.unwrap())
    }

    async fn create_chat(
        node_service: &Arc<CoreNodeService>,
        node_type: &str,
        agent: &str,
    ) -> String {
        node_service
            .create_node(nodespace_core::models::Node::new(
                node_type.to_string(),
                LAUNCH_NAME.to_string(),
                json!({ "agent": agent }),
            ))
            .await
            .unwrap()
    }

    async fn chat(node_service: &Arc<CoreNodeService>, node_id: &str) -> AiChatPtyNode {
        AiChatPtyNode::from_node(node_service.get_node(node_id).await.unwrap().unwrap()).unwrap()
    }

    /// A session on `node_id` with a journal in `dir` for database `db-1`.
    fn journaled_session(node_id: &str, dir: &tempfile::TempDir) -> CompletedSession {
        let mut session = make_session();
        session.node_id = Some(node_id.to_string());
        session.journal = Some(SessionJournal {
            dir: dir.path().to_path_buf(),
            database: "db-1".to_string(),
        });
        session
    }

    /// The journal the CLI would have kept for the session, one line per write.
    fn write_journal(dir: &tempfile::TempDir, entries: &[(&str, &str, i64)]) {
        let lines: Vec<String> = entries
            .iter()
            .map(|(node_id, database, version)| {
                json!({ "node_id": node_id, "database": database, "version": version }).to_string()
            })
            .collect();
        std::fs::write(
            journal_path(dir.path(), HARNESS_SESSION_ID).unwrap(),
            lines.join("\n"),
        )
        .unwrap();
    }

    async fn text_node(node_service: &Arc<CoreNodeService>, content: &str) -> String {
        node_service
            .create_node(nodespace_core::models::Node::new(
                "text".to_string(),
                content.to_string(),
                json!({}),
            ))
            .await
            .unwrap()
    }

    /// What the chat lists, as `(node id, action)` sorted by node id.
    async fn listed(node_service: &Arc<CoreNodeService>, chat_id: &str) -> Vec<(String, String)> {
        let mut listed: Vec<(String, String)> = node_service
            .get_related_nodes_with_edges(chat_id, AI_CHAT_WROTE, "out")
            .await
            .unwrap()
            .into_iter()
            .map(|(node, edge)| {
                let action = edge["action"].as_str().unwrap().to_string();
                (node.id, action)
            })
            .collect();
        listed.sort();
        listed
    }

    /// The whole write, with capture off and at each content level: bare
    /// names only, and nothing that duplicates the node's own timestamps or
    /// agent.
    #[test]
    fn a_finished_session_writes_exactly_the_declared_bare_names() {
        let session = make_session();
        let capture = make_capture_with("hello world");
        let build =
            |config: &CaptureConfig| build_session_end_properties(&session, &capture, config);

        let off = build(&not_capturing());
        let metadata = build(&capturing(CaptureContent::MetadataOnly));
        let summary = build(&capturing(CaptureContent::Summary));
        let full = build(&capturing(CaptureContent::Full));

        for properties in [&off, &metadata, &summary, &full] {
            // Every field that describes a session is written every time.
            assert_eq!(
                keys(properties),
                [
                    "exit_code",
                    "last_active",
                    "session_id",
                    "session_status",
                    "summary",
                    "transcript"
                ]
            );
            // A terminal chat has no summary: the write only clears one.
            assert_eq!(properties["summary"], serde_json::Value::Null);
        }

        // Only the full level keeps the transcript. Capture off withholds the
        // content, and so do the metadata and summary levels.
        assert_eq!(full["transcript"], "hello world");
        for properties in [&off, &metadata, &summary] {
            assert_eq!(properties["transcript"], serde_json::Value::Null);
        }
        assert_eq!(full["exit_code"], 0);
        // The harness's id for the conversation, not the PTY session's.
        assert_eq!(full["session_id"], HARNESS_SESSION_ID);
        assert_ne!(full["session_id"], session.id.to_string());

        for properties in [&off, &metadata, &summary, &full] {
            // A finished session is `ended`. `archived` is governance's word.
            assert_eq!(properties["session_status"], "ended");
            for key in keys(properties) {
                assert!(!key.contains(':'), "'{key}' is prefixed");
            }
            for retired in ["started_at", "ended_at", "agent_type", "agent"] {
                assert!(properties.get(retired).is_none(), "'{retired}' is written");
            }
        }
    }

    /// Every key the write carries is declared by the `ai-chat-pty` schema
    /// chain, so the closed buckets accept it.
    #[test]
    fn every_key_is_declared_by_the_terminal_chats_schema_chain() {
        let props = build_session_end_properties(
            &make_session(),
            &make_capture_with("hello world"),
            &capturing(CaptureContent::Full),
        );
        let chain: Vec<&str> = CoreNodeType::AiChatPty
            .chain()
            .into_iter()
            .map(CoreNodeType::as_str)
            .collect();
        let declared: Vec<String> = nodespace_core::models::core_schemas::get_core_schemas()
            .into_iter()
            .filter(|s| chain.contains(&s.envelope.id.as_str()))
            .flat_map(|s| s.fields)
            .map(|f| f.name)
            .collect();
        for key in keys(&props) {
            assert!(
                declared.iter().any(|d| d == key),
                "'{key}' is not declared by {chain:?}"
            );
        }
    }

    /// The backfill lands on a real terminal chat through the validated
    /// update: the path a finished terminal session takes.
    #[tokio::test]
    async fn finalize_capture_backfills_a_real_terminal_chat() {
        let tmp = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;
        let node_id = create_chat(&node_service, "ai-chat-pty", "claude-code").await;
        let created = node_service.get_node(&node_id).await.unwrap().unwrap();

        let mut session = make_session();
        session.node_id = Some(node_id.clone());
        let capture = make_capture_with("hello world");

        let backfilled = finalize_capture(
            &session,
            &capture,
            &node_service,
            &capturing(CaptureContent::Full),
        )
        .await
        .expect("the backfill must be accepted");
        assert_eq!(backfilled.as_deref(), Some(node_id.as_str()));

        let node = node_service.get_node(&node_id).await.unwrap().unwrap();
        assert!(
            node.version > created.version,
            "the validated update advances the version"
        );
        // Each field sits in the bucket of the schema that declares it.
        assert_eq!(
            node.properties["ai-chat-pty"],
            json!({
                "session_status": "ended",
                "session_id": HARNESS_SESSION_ID,
                "transcript": "hello world",
                "exit_code": 0
            })
        );
        assert_eq!(
            node.properties["ai-chat"],
            json!({
                "agent": "claude-code",
                "summary": null,
                "last_active": session.ended_at.to_rfc3339()
            })
        );

        let chat = AiChatPtyNode::from_node(node).unwrap();
        assert_eq!(chat.session_status, AiChatSessionStatus::Ended);
        assert_eq!(chat.base.agent, "claude-code", "set at launch, and kept");
        assert_eq!(chat.base.summary, None);
        assert_eq!(chat.session_id.as_deref(), Some(HARNESS_SESSION_ID));
        assert_eq!(chat.exit_code, Some(0));
    }

    /// The field the harness's session id is stored in never leaves the
    /// machine: the id names state on it.
    #[test]
    fn the_session_id_field_is_machine_bound() {
        let session_id_field = nodespace_core::models::core_schemas::get_core_schemas()
            .into_iter()
            .find(|schema| schema.envelope.id == CoreNodeType::AiChatPty.as_str())
            .and_then(|schema| schema.fields.into_iter().find(|f| f.name == "session_id"))
            .expect("ai-chat-pty declares session_id");
        assert!(session_id_field.local_only);
    }

    /// A harness that recorded no conversation leaves no id, and clears the
    /// one a previous session on the same node left: that id would resume
    /// the wrong conversation.
    #[tokio::test]
    async fn a_session_without_a_harness_id_clears_the_previous_one() {
        let tmp = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;
        let node_id = create_chat(&node_service, "ai-chat-pty", "claude-code").await;
        let finalize = |session: CompletedSession| {
            let node_service = node_service.clone();
            async move {
                finalize_capture(
                    &session,
                    &SessionCapture::new(),
                    &node_service,
                    &not_capturing(),
                )
                .await
                .unwrap();
            }
        };

        let mut first = make_session();
        first.node_id = Some(node_id.clone());
        finalize(first).await;
        let node = node_service.get_node(&node_id).await.unwrap().unwrap();
        assert_eq!(
            node.properties["ai-chat-pty"]["session_id"],
            HARNESS_SESSION_ID
        );

        let mut second = make_session();
        second.node_id = Some(node_id.clone());
        second.harness_session_id = None;
        finalize(second).await;
        let node = node_service.get_node(&node_id).await.unwrap().unwrap();
        let typed = nodespace_core::models::node_to_typed_value(node.clone()).unwrap();
        assert!(typed.get("sessionId").is_none(), "{typed}");
        assert_eq!(AiChatPtyNode::from_node(node).unwrap().session_id, None);
    }

    /// With capture off, the session still ends on its node: only the
    /// session's content is withheld.
    #[tokio::test]
    async fn a_session_ends_on_its_node_even_when_capture_is_off() {
        let tmp = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;
        let node_id = create_chat(&node_service, "ai-chat-pty", "codex").await;

        let mut session = make_session();
        session.node_id = Some(node_id.clone());
        session.exit_status = ExitStatus {
            code: 130,
            success: false,
        };

        let written = finalize_capture(
            &session,
            &make_capture_with("secret output"),
            &node_service,
            &not_capturing(),
        )
        .await
        .unwrap();
        assert_eq!(written.as_deref(), Some(node_id.as_str()));

        let node = node_service.get_node(&node_id).await.unwrap().unwrap();
        assert_eq!(
            node.properties["ai-chat-pty"],
            json!({
                "session_status": "ended",
                "session_id": HARNESS_SESSION_ID,
                "transcript": null,
                "exit_code": 130
            })
        );
        let chat = AiChatPtyNode::from_node(node).unwrap();
        assert_eq!(chat.session_status, AiChatSessionStatus::Ended);
        assert_eq!(chat.transcript, None);
        assert_eq!(chat.base.summary, None);
    }

    /// A node hosts one session after another. A session that saves no
    /// content leaves none on the node: not its own, and not what the session
    /// before it saved, which would read as this session's. A terminal chat
    /// has no summary, so one an earlier build left is cleared too.
    #[tokio::test]
    async fn a_session_that_saves_no_content_clears_the_previous_sessions() {
        let tmp = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;

        for config in [
            not_capturing(),
            capturing(CaptureContent::MetadataOnly),
            capturing(CaptureContent::Summary),
        ] {
            let node_id = create_chat(&node_service, "ai-chat-pty", "claude-code").await;
            let mut session = make_session();
            session.node_id = Some(node_id.clone());

            finalize_capture(
                &session,
                &make_capture_with("first session"),
                &node_service,
                &capturing(CaptureContent::Full),
            )
            .await
            .unwrap();
            let version = node_service
                .get_node(&node_id)
                .await
                .unwrap()
                .unwrap()
                .version;
            // What an earlier build's summary pass left behind.
            node_service
                .maintaining_system_fields(node_service.update_node(
                    &node_id,
                    version,
                    NodeUpdate::new().with_properties(json!({ "summary": "An old summary." })),
                ))
                .await
                .unwrap();
            let first = chat(&node_service, &node_id).await;
            assert_eq!(first.transcript.as_deref(), Some("first session"));
            assert_eq!(first.base.summary.as_deref(), Some("An old summary."));

            finalize_capture(
                &session,
                &make_capture_with("second session"),
                &node_service,
                &config,
            )
            .await
            .unwrap();
            let second = chat(&node_service, &node_id).await;
            assert_eq!(second.transcript, None, "{config:?}");
            assert_eq!(second.base.summary, None, "{config:?}");
        }
    }

    /// Only a terminal chat is written. A native chat is refused, and so is a
    /// node of a user-defined type, whose open schema would otherwise take
    /// the session fields; each is left as it was.
    #[tokio::test]
    async fn finalize_capture_refuses_a_node_that_is_not_a_terminal_chat() {
        let tmp = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;
        nodespace_core::schema::handle_create_schema(
            &node_service,
            json!({ "name": "Invoice", "fields": [] }),
        )
        .await
        .expect("a user-defined type");
        let invoice = node_service
            .create_node(nodespace_core::models::Node::new(
                "invoice".to_string(),
                "INV-1".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let native = create_chat(&node_service, "ai-chat-native", "nodespace").await;

        for (node_id, node_type) in [(native, "ai-chat-native"), (invoice, "invoice")] {
            let before = node_service.get_node(&node_id).await.unwrap().unwrap();

            let mut session = make_session();
            session.node_id = Some(node_id.clone());

            let error = finalize_capture(
                &session,
                &SessionCapture::new(),
                &node_service,
                &not_capturing(),
            )
            .await
            .expect_err("only a terminal chat is written");
            assert!(
                error
                    .to_string()
                    .contains(&format!("is a '{node_type}', not a terminal chat")),
                "{error}"
            );

            let after = node_service.get_node(&node_id).await.unwrap().unwrap();
            assert_eq!(after.version, before.version, "{node_type}");
            assert_eq!(after.properties, before.properties, "{node_type}");
        }
    }

    /// A type extending `ai-chat-pty` is a terminal chat, and its session ends
    /// on it like any other.
    #[tokio::test]
    async fn a_type_extending_the_terminal_chat_is_written() {
        let tmp = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;
        nodespace_core::schema::handle_create_schema(
            &node_service,
            json!({ "name": "Pairing Session", "extends": "ai-chat-pty", "fields": [] }),
        )
        .await
        .expect("a subtype of the terminal chat");
        let node_id = create_chat(&node_service, "pairing-session", "codex").await;

        let mut session = make_session();
        session.node_id = Some(node_id.clone());
        finalize_capture(
            &session,
            &SessionCapture::new(),
            &node_service,
            &not_capturing(),
        )
        .await
        .expect("a subtype of the terminal chat is a terminal chat");

        let node = node_service.get_node(&node_id).await.unwrap().unwrap();
        assert_eq!(node.properties["ai-chat-pty"]["session_status"], "ended");
    }

    /// A viewer renames the chat between the read of its version and the
    /// write. The write is retried at the fresh version: the session still
    /// ends on the node, and the rename survives.
    #[tokio::test]
    async fn a_version_conflict_is_retried_and_the_other_write_survives() {
        let tmp = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;
        let node_id = create_chat(&node_service, "ai-chat-pty", "codex").await;

        let stale = node_service
            .get_node(&node_id)
            .await
            .unwrap()
            .unwrap()
            .version;
        node_service
            .update_node(
                &node_id,
                stale,
                NodeUpdate::new().with_content("Renamed meanwhile".to_string()),
            )
            .await
            .unwrap();

        let mut session = make_session();
        session.node_id = Some(node_id.clone());
        let properties =
            build_session_end_properties(&session, &SessionCapture::new(), &not_capturing());

        // The first read hands back the version the rename has overtaken.
        let reads = AtomicUsize::new(0);
        write_at_current_version(&node_service, &node_id, properties, || {
            let first = reads.fetch_add(1, Ordering::SeqCst) == 0;
            let node_service = node_service.clone();
            let node_id = node_id.clone();
            async move {
                if first {
                    Ok(Some(stale))
                } else {
                    Ok(Some(terminal_chat(&node_service, &node_id).await?.version))
                }
            }
        })
        .await
        .expect("the conflict is retried");
        assert_eq!(
            reads.load(Ordering::SeqCst),
            2,
            "one conflict, then one write at the fresh version"
        );

        let node = node_service.get_node(&node_id).await.unwrap().unwrap();
        assert_eq!(node.content, "Renamed meanwhile");
        assert_eq!(node.properties["ai-chat-pty"]["session_status"], "ended");
    }

    #[tokio::test]
    async fn nothing_is_written_for_a_session_without_a_node() {
        let tmp = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;

        let mut session = make_session();
        session.node_id = None;
        let result = finalize_capture(
            &session,
            &SessionCapture::new(),
            &node_service,
            &capturing(CaptureContent::Full),
        )
        .await
        .unwrap();
        assert_eq!(result, None);
    }

    /// The name is the title without the status glyph or symbols before it.
    #[test]
    fn a_title_names_the_chat_without_leading_symbols_or_whitespace() {
        assert_eq!(
            name_from_title("\u{2733} Fix the parser"),
            Some("Fix the parser".to_string())
        );
        assert_eq!(
            name_from_title("  \u{280b} \u{2014} Fix the parser \t"),
            Some("Fix the parser".to_string())
        );
        assert_eq!(
            name_from_title("Claude Code"),
            Some("Claude Code".to_string())
        );
        assert_eq!(name_from_title("\u{2733}  "), None);
        assert_eq!(name_from_title(""), None);
    }

    fn capture_titled(title: &str) -> SessionCapture {
        make_capture_with(&format!("\x1b]0;{title}\x07some output"))
    }

    /// At the session's end the chat is renamed to the trimmed title.
    #[tokio::test]
    async fn the_chat_is_renamed_to_the_terminal_title_when_the_session_ends() {
        let tmp = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;
        let node_id = create_chat(&node_service, "ai-chat-pty", "claude-code").await;
        let mut session = make_session();
        session.node_id = Some(node_id.clone());

        finalize_capture(
            &session,
            &capture_titled("\u{2733} Fix the parser "),
            &node_service,
            &not_capturing(),
        )
        .await
        .unwrap();

        let node = node_service.get_node(&node_id).await.unwrap().unwrap();
        assert_eq!(node.content, "Fix the parser");
        assert_eq!(node.properties["ai-chat-pty"]["session_status"], "ended");
    }

    /// A session that set no title, an empty one, or one of only symbols
    /// leaves the name as it was.
    #[tokio::test]
    async fn a_session_that_set_no_usable_title_leaves_the_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;

        for capture in [
            make_capture_with("no title at all"),
            capture_titled(""),
            capture_titled("   "),
            capture_titled("\u{2733}"),
        ] {
            let node_id = create_chat(&node_service, "ai-chat-pty", "claude-code").await;
            let mut session = make_session();
            session.node_id = Some(node_id.clone());

            finalize_capture(&session, &capture, &node_service, &not_capturing())
                .await
                .unwrap();

            let node = node_service.get_node(&node_id).await.unwrap().unwrap();
            assert_eq!(node.content, LAUNCH_NAME);
            assert_eq!(node.properties["ai-chat-pty"]["session_status"], "ended");
        }
    }

    /// A chat renamed while its session ran keeps the new name, and a chat
    /// whose launch name is unknown is not renamed at all.
    #[tokio::test]
    async fn a_chat_renamed_while_its_session_ran_keeps_the_new_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;
        let node_id = create_chat(&node_service, "ai-chat-pty", "claude-code").await;
        let version = node_service
            .get_node(&node_id)
            .await
            .unwrap()
            .unwrap()
            .version;
        node_service
            .update_node(
                &node_id,
                version,
                NodeUpdate::new().with_content("My own name".to_string()),
            )
            .await
            .unwrap();
        let mut session = make_session();
        session.node_id = Some(node_id.clone());

        finalize_capture(
            &session,
            &capture_titled("Fix the parser"),
            &node_service,
            &not_capturing(),
        )
        .await
        .unwrap();

        let node = node_service.get_node(&node_id).await.unwrap().unwrap();
        assert_eq!(node.content, "My own name");
        assert_eq!(node.properties["ai-chat-pty"]["session_status"], "ended");

        let other = create_chat(&node_service, "ai-chat-pty", "claude-code").await;
        let mut unknown = make_session();
        unknown.node_id = Some(other.clone());
        unknown.name_at_launch = None;
        finalize_capture(
            &unknown,
            &capture_titled("Fix the parser"),
            &node_service,
            &not_capturing(),
        )
        .await
        .unwrap();
        assert_eq!(
            node_service
                .get_node(&other)
                .await
                .unwrap()
                .unwrap()
                .content,
            LAUNCH_NAME
        );
    }

    /// The chat lists each node of its database the session wrote, once, as
    /// created when the session wrote its first version and as changed
    /// otherwise, and the journal is removed once read.
    #[tokio::test]
    async fn the_chat_lists_what_its_session_created_and_changed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let journals = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;
        let node_id = create_chat(&node_service, "ai-chat-pty", "claude-code").await;
        let made = text_node(&node_service, "Made by the session").await;
        let edited = text_node(&node_service, "Edited by the session").await;
        let elsewhere = text_node(&node_service, "In another database").await;
        // A node written several times: created, then changed twice. Another
        // changed twice. One that belongs to another database.
        write_journal(
            &journals,
            &[
                (&made, "db-1", 1),
                (&edited, "db-1", 5),
                (&made, "db-1", 2),
                (&edited, "db-1", 6),
                (&made, "db-1", 3),
                (&elsewhere, "db-2", 1),
            ],
        );

        finalize_capture(
            &journaled_session(&node_id, &journals),
            &SessionCapture::new(),
            &node_service,
            &not_capturing(),
        )
        .await
        .unwrap();

        let mut expected = vec![
            (made.clone(), "created".to_string()),
            (edited.clone(), "changed".to_string()),
        ];
        expected.sort();
        assert_eq!(listed(&node_service, &node_id).await, expected);
        assert!(
            !journal_path(journals.path(), HARNESS_SESSION_ID)
                .unwrap()
                .exists(),
            "the daemon removes the journal after reading it"
        );
        // The list is not a reference from the node: its own view has no
        // mention of the chat.
        assert_eq!(
            node_service.get_mentioned_by(&made).await.unwrap(),
            [] as [String; 0]
        );
        assert_eq!(
            chat(&node_service, &node_id).await.session_status,
            AiChatSessionStatus::Ended
        );
    }

    /// A node the session created and then deleted is not listed, nor is the
    /// chat itself if the session wrote it.
    #[tokio::test]
    async fn a_node_the_session_deleted_and_the_chat_itself_are_not_listed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let journals = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;
        let node_id = create_chat(&node_service, "ai-chat-pty", "claude-code").await;
        let kept = text_node(&node_service, "Kept").await;
        let doomed = text_node(&node_service, "Created then deleted").await;
        let version = node_service
            .get_node(&doomed)
            .await
            .unwrap()
            .unwrap()
            .version;
        node_service.delete_node(&doomed, version).await.unwrap();
        write_journal(
            &journals,
            &[
                (&doomed, "db-1", 1),
                (&kept, "db-1", 1),
                (&node_id, "db-1", 2),
                ("not-a-node-at-all", "db-1", 1),
            ],
        );

        finalize_capture(
            &journaled_session(&node_id, &journals),
            &SessionCapture::new(),
            &node_service,
            &not_capturing(),
        )
        .await
        .unwrap();

        assert_eq!(
            listed(&node_service, &node_id).await,
            [(kept, "created".to_string())]
        );
    }

    /// A session with no reported conversation id, no journal, or a journal
    /// that cannot be read records no list, and still records its end.
    #[tokio::test]
    async fn a_session_without_a_readable_journal_records_no_list_and_still_ends() {
        let tmp = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;
        let written = text_node(&node_service, "Written").await;

        for case in ["no conversation id", "no journal", "unreadable journal"] {
            let journals = tempfile::TempDir::new().unwrap();
            let node_id = create_chat(&node_service, "ai-chat-pty", "claude-code").await;
            let mut session = journaled_session(&node_id, &journals);
            match case {
                "no conversation id" => {
                    write_journal(&journals, &[(&written, "db-1", 1)]);
                    session.harness_session_id = None;
                }
                "no journal" => {}
                _ => {
                    // A directory where the file would be.
                    std::fs::create_dir(journal_path(journals.path(), HARNESS_SESSION_ID).unwrap())
                        .unwrap();
                }
            }

            let result = finalize_capture(
                &session,
                &SessionCapture::new(),
                &node_service,
                &not_capturing(),
            )
            .await;

            assert_eq!(result.unwrap().as_deref(), Some(node_id.as_str()), "{case}");
            assert_eq!(listed(&node_service, &node_id).await, [], "{case}");
            assert_eq!(
                chat(&node_service, &node_id).await.session_status,
                AiChatSessionStatus::Ended,
                "{case}"
            );
        }
    }

    /// A new session on the chat starts a new list: launching removes the
    /// previous one, and only on a terminal chat.
    #[tokio::test]
    async fn launching_a_session_on_a_chat_removes_its_previous_list() {
        let tmp = tempfile::TempDir::new().unwrap();
        let journals = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(&tmp).await;
        let node_id = create_chat(&node_service, "ai-chat-pty", "claude-code").await;
        let earlier = text_node(&node_service, "Written by the first session").await;
        write_journal(&journals, &[(&earlier, "db-1", 1)]);
        finalize_capture(
            &journaled_session(&node_id, &journals),
            &SessionCapture::new(),
            &node_service,
            &not_capturing(),
        )
        .await
        .unwrap();
        assert_eq!(listed(&node_service, &node_id).await.len(), 1);

        clear_session_writes(&node_service, &node_id).await.unwrap();

        assert_eq!(listed(&node_service, &node_id).await, []);
        assert!(
            node_service.get_node(&earlier).await.unwrap().is_some(),
            "only the list goes, not the nodes it names"
        );
        // Nothing to clear, and a node that is not a terminal chat, are fine.
        clear_session_writes(&node_service, &node_id).await.unwrap();
        clear_session_writes(&node_service, &earlier).await.unwrap();
        clear_session_writes(&node_service, "no-such-node")
            .await
            .unwrap();
    }
}
