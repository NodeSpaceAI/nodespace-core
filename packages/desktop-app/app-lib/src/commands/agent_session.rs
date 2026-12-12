//! Tauri command proxies for `AgentSessionService` gRPC RPCs.
//!
//! Each command wraps one RPC. `stream_output` opens the `StreamOutput`
//! server-streaming response and forwards chunks to the caller's
//! `tauri::ipc::Channel`: raw PTY bytes travel on the channel's binary (`Raw`)
//! path without JSON byte-array encoding, and control frames (`dropped` and
//! `closed`) travel on the same ordered channel so the panel observes every
//! byte, loss marker, and end-of-stream signal in sequence.
//!
//! ## Streaming task lifecycle
//!
//! Each active output stream gets an entry (`stream_id` + `session_id` +
//! `CancellationToken`) in `StreamingTaskRegistry`. Unmounting a terminal panel
//! cancels its own stream via `stop_stream_output`, while `terminate_session`
//! cancels every stream attached to that session. A reader task removes its own
//! entry when it exits for any other reason, so no entry outlives its reader.
//!
//! ## Client-side timeouts
//!
//! The shared lazy channel has no client-side timeout, so a wedged h2
//! connection (healthy daemon, stuck transport) would hang a unary call until
//! the app's channel probe rebuilds it. Every unary session command is bounded
//! ([`PTY_RPC_TIMEOUT`], or [`TERMINATE_RPC_TIMEOUT`] for `terminate_session`)
//! so a wedge surfaces as an error instead of a frozen terminal. A timeout does
//! not prove the channel is wedged — the daemon can also be legitimately slow
//! (see the constants) — so it is reported, never used to force a reconnect.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{Stream, StreamExt};
use nodespace_proto::nodespace::OutputChunk;
use nodespace_proto::{
    CheckAvailabilityRequest, LaunchSessionRequest, ListSessionsRequest, ResizeRequest,
    TerminateSessionRequest, WriteInputRequest,
};
use serde::{Deserialize, Serialize};
use tauri::ipc::{Channel, InvokeResponseBody, IpcResponse};
use tauri::State;
use tokio_util::sync::CancellationToken;
use tonic::Request;
use uuid::Uuid;

use crate::commands::nodes::CommandError;
use crate::services::GrpcClient;

// ---------------------------------------------------------------------------
// Streaming task registry — tracks cancellation tokens by stream ID
// ---------------------------------------------------------------------------

struct StreamEntry {
    session_id: String,
    token: CancellationToken,
}

/// Tauri managed state that tracks background `StreamOutput` reader tasks by
/// stream ID (and the session ID each belongs to). Allows `stop_stream_output`
/// to stop one panel's reader on unmount and `terminate_session` to stop every
/// reader for a terminated session promptly rather than waiting for the gRPC
/// stream to drain.
#[derive(Default, Clone)]
pub struct StreamingTaskRegistry {
    entries: Arc<Mutex<HashMap<String, StreamEntry>>>,
}

impl StreamingTaskRegistry {
    pub fn insert(&self, stream_id: &str, session_id: &str, token: CancellationToken) {
        if let Ok(mut map) = self.entries.lock() {
            map.insert(
                stream_id.to_string(),
                StreamEntry {
                    session_id: session_id.to_string(),
                    token,
                },
            );
        }
    }

    /// Drop one stream's entry without cancelling it — for a reader task that
    /// has already exited on its own.
    pub fn remove(&self, stream_id: &str) {
        if let Ok(mut map) = self.entries.lock() {
            map.remove(stream_id);
        }
    }

    /// Cancel and remove a single output stream (e.g. when a terminal panel
    /// unmounts while the underlying PTY session continues running).
    pub fn cancel_stream(&self, stream_id: &str) {
        if let Ok(mut map) = self.entries.lock() {
            if let Some(entry) = map.remove(stream_id) {
                entry.token.cancel();
            }
        }
    }

    /// Cancel and remove every output stream attached to `session_id` (e.g.
    /// when `terminate_session` ends the PTY session).
    pub fn cancel_session(&self, session_id: &str) {
        if let Ok(mut map) = self.entries.lock() {
            let matching: Vec<String> = map
                .iter()
                .filter(|(_, entry)| entry.session_id == session_id)
                .map(|(id, _)| id.clone())
                .collect();
            for stream_id in matching {
                if let Some(entry) = map.remove(&stream_id) {
                    entry.token.cancel();
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Frontend-facing types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchSessionResult {
    pub session_id: String,
    pub created_at: i64,
    /// The directory the session runs in.
    pub working_dir: String,
}

/// One frame sent over a terminal panel's [`Channel`].
///
/// Ordinary output bytes travel as [`InvokeResponseBody::Raw`] so Tauri hands
/// the webview an `ArrayBuffer` without JSON-encoding every byte. Control
/// frames (`Dropped` and `Closed`) travel on the same channel as small JSON
/// objects so Tauri preserves ordering across bytes and signals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyOutputFrame {
    /// Raw bytes read from the PTY (`dropped_chunks == 0`).
    Data(Vec<u8>),
    /// Daemon loss marker: `dropped_chunks` chunks were discarded because this
    /// stream fell behind a burst.
    Dropped { dropped_chunks: u64 },
    /// End-of-stream sentinel sent once the gRPC stream ends or is cancelled.
    Closed,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum PtyControlEvent {
    #[serde(rename_all = "camelCase")]
    Dropped {
        dropped_chunks: u64,
    },
    Closed,
}

impl IpcResponse for PtyOutputFrame {
    fn body(self) -> tauri::Result<InvokeResponseBody> {
        match self {
            Self::Data(bytes) => Ok(InvokeResponseBody::Raw(bytes)),
            Self::Dropped { dropped_chunks } => Ok(InvokeResponseBody::Json(
                serde_json::to_string(&PtyControlEvent::Dropped { dropped_chunks })?,
            )),
            Self::Closed => Ok(InvokeResponseBody::Json(serde_json::to_string(
                &PtyControlEvent::Closed,
            )?)),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PtySessionInfo {
    pub session_id: String,
    pub agent_type: String,
    pub started_at: i64,
    /// The `ai-chat-pty` node the session was launched for, if any. The
    /// node's viewer finds its running session by it.
    pub node_id: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSessionsResult {
    pub sessions: Vec<PtySessionInfo>,
    pub count: u32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminateSessionResult {
    pub session_id: String,
    pub was_running: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAvailabilityInfo {
    pub agent_type: String,
    pub binary: String,
    pub binary_found: bool,
    pub auth_found: bool,
    pub binary_path: Option<String>,
    pub install_hint: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckAvailabilityResult {
    pub agents: Vec<AgentAvailabilityInfo>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchSessionInput {
    pub agent_type: String,
    pub prompt: Option<String>,
    pub cols: u32,
    pub rows: u32,
    /// ID of the `ai-chat-pty` node this PTY session is a view onto. Capture
    /// backfills this node at session end. See ADR-088.
    pub node_id: Option<String>,
    /// ID of the project the session is launched for: it runs in that
    /// project's folder on this machine (ADR-093 §8).
    pub project_id: Option<String>,
    /// The project's folder on this machine, when it is being set or changed.
    pub project_folder: Option<String>,
    /// ID of the task the session is launched to work on.
    pub task_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Helper
// ---------------------------------------------------------------------------

/// Bound on the unary PTY RPCs other than `TerminateSession`. These are fast
/// on a healthy daemon, with one exception: `WriteInput` blocks on the PTY
/// write, so an agent that stops reading its stdin (e.g. a large paste into a
/// busy agent) can exceed it without any channel fault.
const PTY_RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// Bound on `TerminateSession`. The daemon SIGHUPs the agent and waits,
/// unbounded, for it to exit — a CLI that shuts down gracefully can take a few
/// seconds, so this is looser than [`PTY_RPC_TIMEOUT`].
const TERMINATE_RPC_TIMEOUT: Duration = Duration::from_secs(15);

/// Await a unary RPC under `timeout`, mapping an elapsed deadline to
/// `DeadlineExceeded` so it flows through [`status_to_command_error`] like any
/// other gRPC failure.
async fn with_timeout<T>(
    timeout: Duration,
    rpc: &str,
    call: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> Result<T, CommandError> {
    match tokio::time::timeout(timeout, call).await {
        Ok(result) => result
            .map(tonic::Response::into_inner)
            .map_err(status_to_command_error),
        Err(_elapsed) => Err(status_to_command_error(tonic::Status::deadline_exceeded(
            format!("{rpc} timed out"),
        ))),
    }
}

fn status_to_command_error(status: tonic::Status) -> CommandError {
    // Before the FAILED_PRECONDITION arm below: a request to a refused
    // database is REQUIRES_EXTENSION, not an agent that is not ready.
    if let Some(refused) = super::nodes::requires_extension_error(&status) {
        return refused;
    }
    let code = match status.code() {
        tonic::Code::NotFound => "SESSION_NOT_FOUND",
        tonic::Code::InvalidArgument => "INVALID_ARGUMENT",
        tonic::Code::FailedPrecondition => "AGENT_NOT_READY",
        _ => "GRPC_ERROR",
    }
    .to_string();
    CommandError {
        message: status.message().to_string(),
        code,
        details: Some(format!("{:?}", status.code())),
        conflict_data: None,
        requires_extension: None,
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Launch a PTY agent session in the daemon.
///
/// The terminal panel attaches to the session's output stream separately via
/// [`stream_output`], which works identically for fresh launches and panels
/// re-attaching to an already-running session.
#[tauri::command]
pub async fn launch_session(
    client: State<'_, GrpcClient>,
    input: LaunchSessionInput,
) -> Result<LaunchSessionResult, CommandError> {
    let mut c = client.agent_session_client().await;

    let resp = c
        .launch_session(Request::new(LaunchSessionRequest {
            agent_type: input.agent_type,
            prompt: input.prompt,
            cols: input.cols,
            rows: input.rows,
            node_id: input.node_id,
            project_id: input.project_id,
            project_folder: input.project_folder,
            task_id: input.task_id,
        }))
        .await
        .map_err(status_to_command_error)?;

    let inner = resp.into_inner();
    Ok(LaunchSessionResult {
        session_id: inner.session_id,
        created_at: inner.created_at,
        working_dir: inner.working_dir,
    })
}

/// Open a `StreamOutput` subscription for `session_id` and forward its raw
/// bytes, dropped-chunk notices, and closed signal over `on_output`.
///
/// Returns a `stream_id` the caller passes to [`stop_stream_output`] when the
/// terminal panel unmounts while the session keeps running.
#[tauri::command]
pub async fn stream_output(
    client: State<'_, GrpcClient>,
    registry: State<'_, StreamingTaskRegistry>,
    session_id: String,
    on_output: Channel<PtyOutputFrame>,
) -> Result<String, CommandError> {
    let mut stream_client = client.agent_session_client().await;
    let stream = with_timeout(
        PTY_RPC_TIMEOUT,
        "StreamOutput",
        stream_client.stream_output(Request::new(nodespace_proto::StreamOutputRequest {
            session_id: session_id.clone(),
        })),
    )
    .await?;

    let stream_id = Uuid::new_v4().to_string();
    let cancel_token = CancellationToken::new();
    registry.insert(&stream_id, &session_id, cancel_token.clone());

    let registry_for_task = registry.inner().clone();
    let stream_id_for_task = stream_id.clone();
    let session_id_for_task = session_id;
    tauri::async_runtime::spawn(async move {
        forward_output_stream(stream, &on_output, &session_id_for_task, cancel_token).await;
        // Whichever way the reader exits — cancelled, stream ended, or channel
        // send failed — its entry must not outlive it.
        registry_for_task.remove(&stream_id_for_task);
    });

    Ok(stream_id)
}

/// Cancel a single panel's background `StreamOutput` reader task without
/// terminating the underlying PTY session.
#[tauri::command]
pub fn stop_stream_output(registry: State<'_, StreamingTaskRegistry>, stream_id: String) {
    registry.cancel_stream(&stream_id);
}

/// Forward every chunk from `stream` to `on_output` as raw bytes (or a dropped
/// marker) until the stream ends, `cancel_token` fires, or sending fails, then
/// send [`PtyOutputFrame::Closed`] on the same channel.
async fn forward_output_stream<S>(
    mut stream: S,
    on_output: &Channel<PtyOutputFrame>,
    session_id: &str,
    cancel_token: CancellationToken,
) where
    S: Stream<Item = Result<OutputChunk, tonic::Status>> + Unpin,
{
    loop {
        tokio::select! {
            // Stop the loop when stop_stream_output or terminate_session cancels the token.
            _ = cancel_token.cancelled() => {
                tracing::debug!(session_id = %session_id, "StreamOutput reader cancelled");
                break;
            }
            chunk_result = stream.next() => {
                match chunk_result {
                    Some(Ok(chunk)) => {
                        if chunk.dropped_chunks > 0 {
                            if let Err(e) = on_output.send(PtyOutputFrame::Dropped {
                                dropped_chunks: chunk.dropped_chunks,
                            }) {
                                tracing::warn!(
                                    session_id = %session_id,
                                    error = %e,
                                    "Failed to send dropped-chunks marker on PTY output channel"
                                );
                                break;
                            }
                        }
                        if !chunk.data.is_empty() {
                            if let Err(e) = on_output.send(PtyOutputFrame::Data(chunk.data)) {
                                tracing::warn!(
                                    session_id = %session_id,
                                    error = %e,
                                    "Failed to send raw bytes on PTY output channel"
                                );
                                break;
                            }
                        }
                    }
                    Some(Err(e)) => {
                        tracing::debug!(
                            session_id = %session_id,
                            error = %e,
                            "StreamOutput ended"
                        );
                        break;
                    }
                    None => break,
                }
            }
        }
    }

    // Send a sentinel on the same ordered channel so the panel knows the stream
    // is done after every preceding output frame.
    let _ = on_output.send(PtyOutputFrame::Closed);
}

/// Write raw bytes (keystrokes) to a PTY session's stdin.
#[tauri::command]
pub async fn write_input(
    client: State<'_, GrpcClient>,
    session_id: String,
    data: Vec<u8>,
) -> Result<i64, CommandError> {
    let mut c = client.agent_session_client().await;
    let resp = with_timeout(
        PTY_RPC_TIMEOUT,
        "WriteInput",
        c.write_input(Request::new(WriteInputRequest { session_id, data })),
    )
    .await?;
    Ok(resp.bytes_written)
}

/// Notify the PTY session of a terminal resize.
#[tauri::command]
pub async fn resize_terminal(
    client: State<'_, GrpcClient>,
    session_id: String,
    cols: u32,
    rows: u32,
) -> Result<(), CommandError> {
    let mut c = client.agent_session_client().await;
    with_timeout(
        PTY_RPC_TIMEOUT,
        "ResizeTerminal",
        c.resize_terminal(Request::new(ResizeRequest {
            session_id,
            cols,
            rows,
        })),
    )
    .await?;
    Ok(())
}

/// Terminate a PTY session and clean up its resources.
///
/// Once the daemon confirms the `TerminateSession` RPC, cancels the background
/// `StreamOutput` reader task so it exits immediately rather than waiting for
/// the next message from a now-dead stream. When the RPC fails or times out the
/// reader is left running instead: if the request never reached the daemon the
/// session is still alive and still needs its reader, and if it did, the
/// session is shutting down and the reader ends on its own when the stream
/// closes.
#[tauri::command]
pub async fn terminate_session(
    client: State<'_, GrpcClient>,
    registry: State<'_, StreamingTaskRegistry>,
    session_id: String,
) -> Result<TerminateSessionResult, CommandError> {
    let mut c = client.agent_session_client().await;
    let inner = with_timeout(
        TERMINATE_RPC_TIMEOUT,
        "TerminateSession",
        c.terminate_session(Request::new(TerminateSessionRequest {
            session_id: session_id.clone(),
        })),
    )
    .await?;
    registry.cancel_session(&session_id);
    Ok(TerminateSessionResult {
        session_id: inner.session_id,
        was_running: inner.was_running,
    })
}

/// List all active PTY sessions.
#[tauri::command]
pub async fn list_sessions(
    client: State<'_, GrpcClient>,
) -> Result<ListSessionsResult, CommandError> {
    let mut c = client.agent_session_client().await;
    let inner = with_timeout(
        PTY_RPC_TIMEOUT,
        "ListSessions",
        c.list_sessions(Request::new(ListSessionsRequest {})),
    )
    .await?;
    let sessions = inner
        .sessions
        .into_iter()
        .map(|s| PtySessionInfo {
            session_id: s.session_id,
            agent_type: s.agent_type,
            started_at: s.started_at,
            node_id: s.node_id,
        })
        .collect();
    Ok(ListSessionsResult {
        sessions,
        count: inner.count,
    })
}

/// Check which PTY agents have their binary and auth credentials configured.
#[tauri::command]
pub async fn check_agent_availability(
    client: State<'_, GrpcClient>,
) -> Result<CheckAvailabilityResult, CommandError> {
    let mut c = client.agent_session_client().await;
    let inner = with_timeout(
        PTY_RPC_TIMEOUT,
        "CheckAgentAvailability",
        c.check_agent_availability(Request::new(CheckAvailabilityRequest {})),
    )
    .await?;
    let agents = inner
        .agents
        .into_iter()
        .map(|a| AgentAvailabilityInfo {
            agent_type: a.agent_type,
            binary: a.binary,
            binary_found: a.binary_found,
            auth_found: a.auth_found,
            binary_path: a.binary_path,
            install_hint: a.install_hint,
        })
        .collect();
    Ok(CheckAvailabilityResult { agents })
}

// ---------------------------------------------------------------------------
// ACP sessions
// ---------------------------------------------------------------------------

/// Bound on `StartAcpSession`: the daemon starts the agent and waits for its
/// handshake, which its own startup limit (60 seconds) bounds.
const ACP_START_TIMEOUT: Duration = Duration::from_secs(75);

/// Bound on `EndAcpSession`: the daemon waits up to ten seconds for the agent
/// to stop.
const ACP_END_TIMEOUT: Duration = Duration::from_secs(20);

/// Bound on the other unary ACP calls, which hand a command to the session
/// and return.
const ACP_RPC_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartAcpSessionInput {
    /// The `ai-chat-acp` node the session is for.
    pub node_id: String,
    /// Reopen the session the node's `session_id` names; false starts a new one.
    pub resume: bool,
    /// The software project the session runs in; stored as the chat's
    /// project, which a start that names none uses.
    pub project_id: Option<String>,
    pub task_id: Option<String>,
    /// The project's folder on this machine, when it is being set or changed.
    pub project_folder: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartAcpSessionResult {
    pub session_id: String,
    pub working_dir: String,
    pub resumed: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AcpPermissionOptionFrame {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

/// A pending permission request. `request_id` is the daemon's `u64` as a
/// decimal string, so it survives a JavaScript number.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AcpPermissionRequestFrame {
    pub request_id: String,
    pub tool_call_id: String,
    pub tool_title: String,
    pub tool_kind: String,
    pub options: Vec<AcpPermissionOptionFrame>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AcpUsageFrame {
    pub used: u64,
    pub size: u64,
}

/// One snapshot of a session's live state, as the daemon streams it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AcpSessionStateFrame {
    pub running: bool,
    pub turn_running: bool,
    pub pending_permission: Option<AcpPermissionRequestFrame>,
    pub usage: Option<AcpUsageFrame>,
    pub error: Option<String>,
}

impl From<nodespace_proto::nodespace::AcpSessionState> for AcpSessionStateFrame {
    fn from(state: nodespace_proto::nodespace::AcpSessionState) -> Self {
        Self {
            running: state.running,
            turn_running: state.turn_running,
            pending_permission: state.pending_permission.map(|p| AcpPermissionRequestFrame {
                request_id: p.request_id.to_string(),
                tool_call_id: p.tool_call_id,
                tool_title: p.tool_title,
                tool_kind: p.tool_kind,
                options: p
                    .options
                    .into_iter()
                    .map(|o| AcpPermissionOptionFrame {
                        option_id: o.option_id,
                        name: o.name,
                        kind: o.kind,
                    })
                    .collect(),
            }),
            usage: match (state.usage_used, state.usage_size) {
                (Some(used), Some(size)) => Some(AcpUsageFrame { used, size }),
                _ => None,
            },
            error: state.error,
        }
    }
}

/// A frame on a session's state channel: a snapshot, or the end of the stream.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AcpStateFrame {
    State { state: AcpSessionStateFrame },
    Closed,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpAgentAvailabilityInfo {
    pub agent: String,
    pub name: String,
    pub program_found: bool,
    pub login_found: bool,
    pub not_ready: Option<String>,
}

/// Start (or reopen) the ACP session of an `ai-chat-acp` node.
#[tauri::command]
pub async fn start_acp_session(
    client: State<'_, GrpcClient>,
    input: StartAcpSessionInput,
) -> Result<StartAcpSessionResult, CommandError> {
    let mut c = client.agent_session_client().await;
    let inner = with_timeout(
        ACP_START_TIMEOUT,
        "StartAcpSession",
        c.start_acp_session(Request::new(
            nodespace_proto::nodespace::StartAcpSessionRequest {
                node_id: input.node_id,
                resume: input.resume,
                project_id: input.project_id,
                task_id: input.task_id,
                project_folder: input.project_folder,
            },
        )),
    )
    .await?;
    Ok(StartAcpSessionResult {
        session_id: inner.session_id,
        working_dir: inner.working_dir,
        resumed: inner.resumed,
    })
}

/// Send the person's message, already stored under the chat, as a prompt.
#[tauri::command]
pub async fn send_acp_prompt(
    client: State<'_, GrpcClient>,
    node_id: String,
    text: String,
) -> Result<(), CommandError> {
    let mut c = client.agent_session_client().await;
    with_timeout(
        ACP_RPC_TIMEOUT,
        "SendAcpPrompt",
        c.send_acp_prompt(Request::new(
            nodespace_proto::nodespace::SendAcpPromptRequest { node_id, text },
        )),
    )
    .await?;
    Ok(())
}

/// Cancel the running turn of a chat's session.
#[tauri::command]
pub async fn cancel_acp_turn(
    client: State<'_, GrpcClient>,
    node_id: String,
) -> Result<(), CommandError> {
    let mut c = client.agent_session_client().await;
    with_timeout(
        ACP_RPC_TIMEOUT,
        "CancelAcpTurn",
        c.cancel_acp_turn(Request::new(nodespace_proto::nodespace::AcpSessionRef {
            node_id,
        })),
    )
    .await?;
    Ok(())
}

/// Answer a permission request with a once-only option, or as cancelled when
/// `option_id` is absent.
#[tauri::command]
pub async fn answer_acp_permission(
    client: State<'_, GrpcClient>,
    node_id: String,
    request_id: String,
    option_id: Option<String>,
) -> Result<(), CommandError> {
    let request_id = parse_request_id(&request_id)?;
    let mut c = client.agent_session_client().await;
    with_timeout(
        ACP_RPC_TIMEOUT,
        "AnswerAcpPermission",
        c.answer_acp_permission(Request::new(
            nodespace_proto::nodespace::AnswerAcpPermissionRequest {
                node_id,
                request_id,
                option_id,
            },
        )),
    )
    .await?;
    Ok(())
}

fn parse_request_id(raw: &str) -> Result<u64, CommandError> {
    raw.parse::<u64>().map_err(|_| CommandError {
        message: format!("not a permission request id: {raw}"),
        code: "INVALID_ARGUMENT".to_string(),
        details: None,
        conflict_data: None,
        requires_extension: None,
    })
}

/// End a chat's session. Its state streams end on their own once the daemon
/// reports it stopped.
#[tauri::command]
pub async fn end_acp_session(
    client: State<'_, GrpcClient>,
    node_id: String,
) -> Result<(), CommandError> {
    let mut c = client.agent_session_client().await;
    with_timeout(
        ACP_END_TIMEOUT,
        "EndAcpSession",
        c.end_acp_session(Request::new(nodespace_proto::nodespace::AcpSessionRef {
            node_id,
        })),
    )
    .await?;
    Ok(())
}

/// Open a `StreamAcpSession` subscription for the chat `node_id` and forward
/// each state snapshot over `on_state`, then [`AcpStateFrame::Closed`].
///
/// Returns a `stream_id` the caller passes to [`stop_acp_state_stream`] when
/// the viewer unmounts while the session keeps running.
#[tauri::command]
pub async fn stream_acp_session(
    client: State<'_, GrpcClient>,
    registry: State<'_, StreamingTaskRegistry>,
    node_id: String,
    on_state: Channel<AcpStateFrame>,
) -> Result<String, CommandError> {
    let mut stream_client = client.agent_session_client().await;
    let stream = with_timeout(
        ACP_RPC_TIMEOUT,
        "StreamAcpSession",
        stream_client.stream_acp_session(Request::new(nodespace_proto::nodespace::AcpSessionRef {
            node_id: node_id.clone(),
        })),
    )
    .await?;

    let stream_id = Uuid::new_v4().to_string();
    let cancel_token = CancellationToken::new();
    registry.insert(&stream_id, &node_id, cancel_token.clone());

    let registry_for_task = registry.inner().clone();
    let stream_id_for_task = stream_id.clone();
    tauri::async_runtime::spawn(async move {
        forward_acp_states(
            stream,
            |frame| on_state.send(frame).is_ok(),
            &node_id,
            cancel_token,
        )
        .await;
        registry_for_task.remove(&stream_id_for_task);
    });

    Ok(stream_id)
}

/// Stop one viewer's state stream without ending the session.
#[tauri::command]
pub fn stop_acp_state_stream(registry: State<'_, StreamingTaskRegistry>, stream_id: String) {
    registry.cancel_stream(&stream_id);
}

/// Forward every state from `stream` through `send` until the stream ends,
/// `cancel_token` fires or a send fails, then send [`AcpStateFrame::Closed`].
async fn forward_acp_states<S>(
    mut stream: S,
    send: impl Fn(AcpStateFrame) -> bool,
    node_id: &str,
    cancel_token: CancellationToken,
) where
    S: Stream<Item = Result<nodespace_proto::nodespace::AcpSessionState, tonic::Status>> + Unpin,
{
    loop {
        tokio::select! {
            _ = cancel_token.cancelled() => break,
            next = stream.next() => match next {
                Some(Ok(state)) => {
                    if !send(AcpStateFrame::State { state: state.into() }) {
                        break;
                    }
                }
                Some(Err(e)) => {
                    tracing::debug!(node_id = %node_id, error = %e, "StreamAcpSession ended");
                    break;
                }
                None => break,
            }
        }
    }
    let _ = send(AcpStateFrame::Closed);
}

/// Which ACP agents can be started on this machine.
#[tauri::command]
pub async fn check_acp_agents(
    client: State<'_, GrpcClient>,
) -> Result<Vec<AcpAgentAvailabilityInfo>, CommandError> {
    let mut c = client.agent_session_client().await;
    let inner = with_timeout(
        PTY_RPC_TIMEOUT,
        "CheckAcpAgents",
        c.check_acp_agents(Request::new(
            nodespace_proto::nodespace::CheckAcpAgentsRequest {},
        )),
    )
    .await?;
    Ok(inner
        .agents
        .into_iter()
        .map(|a| AcpAgentAvailabilityInfo {
            agent: a.agent,
            name: a.name,
            program_found: a.program_found,
            login_found: a.login_found,
            not_ready: a.not_ready,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_carries_the_request_id_as_text_and_usage_only_when_whole() {
        let state = nodespace_proto::nodespace::AcpSessionState {
            running: true,
            turn_running: true,
            pending_permission: Some(nodespace_proto::nodespace::AcpPermissionRequest {
                request_id: u64::MAX,
                tool_call_id: "t1".into(),
                tool_title: "Run ls".into(),
                tool_kind: "execute".into(),
                options: vec![nodespace_proto::nodespace::AcpPermissionOption {
                    option_id: "once".into(),
                    name: "Allow once".into(),
                    kind: "allow_once".into(),
                }],
            }),
            usage_used: Some(3),
            usage_size: None,
            error: None,
        };
        let frame = AcpSessionStateFrame::from(state);
        let pending = frame.pending_permission.unwrap();
        assert_eq!(pending.request_id, u64::MAX.to_string());
        assert_eq!(parse_request_id(&pending.request_id).unwrap(), u64::MAX);
        assert!(frame.usage.is_none());
        assert!(parse_request_id("-1").is_err());
        let json = serde_json::to_value(AcpStateFrame::Closed).unwrap();
        assert_eq!(json, serde_json::json!({"kind": "closed"}));
    }

    #[tokio::test]
    async fn the_state_stream_forwards_each_state_then_closes() {
        let states = vec![
            Ok(nodespace_proto::nodespace::AcpSessionState {
                running: true,
                ..Default::default()
            }),
            Ok(nodespace_proto::nodespace::AcpSessionState::default()),
        ];
        let sent = std::sync::Mutex::new(Vec::new());
        forward_acp_states(
            futures::stream::iter(states),
            |frame| {
                sent.lock()
                    .unwrap()
                    .push(serde_json::to_value(frame).unwrap());
                true
            },
            "n1",
            CancellationToken::new(),
        )
        .await;
        let sent = sent.into_inner().unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0]["state"]["running"], true);
        assert_eq!(sent[1]["state"]["running"], false);
        assert_eq!(sent[2], serde_json::json!({"kind": "closed"}));
    }

    /// A request routed to a refused database reports the refusal, not an
    /// agent that is not ready, although both are FAILED_PRECONDITION.
    #[test]
    fn a_refusal_is_not_reported_as_an_agent_not_ready() {
        let status = nodespace_proto::requires_extension::status(&["sync".to_string()]);
        let err = status_to_command_error(status);
        assert_eq!(err.code, "REQUIRES_EXTENSION");
        assert!(err.requires_extension.is_some());
        assert_eq!(
            status_to_command_error(tonic::Status::failed_precondition("not ready")).code,
            "AGENT_NOT_READY"
        );
    }

    #[test]
    fn registry_remove_drops_the_entry_without_cancelling() {
        let registry = StreamingTaskRegistry::default();
        let token = CancellationToken::new();
        registry.insert("stream-1", "s1", token.clone());

        registry.remove("stream-1");

        assert!(registry.entries.lock().unwrap().is_empty());
        assert!(!token.is_cancelled());
    }

    #[test]
    fn registry_cancel_stream_cancels_only_the_named_stream() {
        let registry = StreamingTaskRegistry::default();
        let token1 = CancellationToken::new();
        let token2 = CancellationToken::new();
        registry.insert("stream-1", "s1", token1.clone());
        registry.insert("stream-2", "s1", token2.clone());

        registry.cancel_stream("stream-1");

        assert!(token1.is_cancelled());
        assert!(!token2.is_cancelled());
        assert_eq!(registry.entries.lock().unwrap().len(), 1);
    }

    #[test]
    fn registry_cancel_session_cancels_every_stream_for_that_session_only() {
        let registry = StreamingTaskRegistry::default();
        let token1 = CancellationToken::new();
        let token2 = CancellationToken::new();
        let other = CancellationToken::new();
        registry.insert("stream-1", "s1", token1.clone());
        registry.insert("stream-2", "s1", token2.clone());
        registry.insert("stream-3", "s2", other.clone());

        registry.cancel_session("s1");

        assert!(token1.is_cancelled());
        assert!(token2.is_cancelled());
        assert!(!other.is_cancelled());
        assert_eq!(registry.entries.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn forward_output_stream_sends_raw_bytes_dropped_markers_and_closed_over_channel() {
        let received = Arc::new(Mutex::new(Vec::<InvokeResponseBody>::new()));
        let sink = received.clone();
        let channel = Channel::new(move |body| {
            sink.lock().unwrap().push(body);
            Ok(())
        });

        let ansi_bytes = b"\x1b[38;2;255;128;0mtruecolor\x1b[0m".to_vec();
        let chunks = vec![
            Ok(OutputChunk {
                data: ansi_bytes.clone(),
                timestamp_ms: 1,
                dropped_chunks: 0,
            }),
            Ok(OutputChunk {
                data: Vec::new(),
                timestamp_ms: 2,
                dropped_chunks: 14,
            }),
            Ok(OutputChunk {
                data: b"after".to_vec(),
                timestamp_ms: 3,
                dropped_chunks: 0,
            }),
        ];

        forward_output_stream(
            futures::stream::iter(chunks),
            &channel,
            "s1",
            CancellationToken::new(),
        )
        .await;

        let frames = received.lock().unwrap();
        assert_eq!(frames.len(), 4);

        match &frames[0] {
            InvokeResponseBody::Raw(bytes) => assert_eq!(bytes, &ansi_bytes),
            InvokeResponseBody::Json(json) => {
                panic!("expected raw bytes for output chunk, got JSON: {json}")
            }
        }

        match &frames[1] {
            InvokeResponseBody::Json(json) => {
                let value: serde_json::Value = serde_json::from_str(json).unwrap();
                assert_eq!(
                    value,
                    serde_json::json!({ "kind": "dropped", "droppedChunks": 14 })
                );
            }
            InvokeResponseBody::Raw(bytes) => {
                panic!("expected JSON dropped marker, got raw bytes: {bytes:?}")
            }
        }

        match &frames[2] {
            InvokeResponseBody::Raw(bytes) => assert_eq!(bytes, b"after"),
            InvokeResponseBody::Json(json) => {
                panic!("expected raw bytes for trailing chunk, got JSON: {json}")
            }
        }

        match &frames[3] {
            InvokeResponseBody::Json(json) => {
                let value: serde_json::Value = serde_json::from_str(json).unwrap();
                assert_eq!(value, serde_json::json!({ "kind": "closed" }));
            }
            InvokeResponseBody::Raw(bytes) => {
                panic!("expected JSON closed sentinel, got raw bytes: {bytes:?}")
            }
        }
    }

    #[tokio::test]
    async fn forward_output_stream_sends_closed_when_cancelled() {
        let received = Arc::new(Mutex::new(Vec::<InvokeResponseBody>::new()));
        let sink = received.clone();
        let channel = Channel::new(move |body| {
            sink.lock().unwrap().push(body);
            Ok(())
        });

        let token = CancellationToken::new();
        token.cancel();

        forward_output_stream(
            futures::stream::pending::<Result<OutputChunk, tonic::Status>>(),
            &channel,
            "s1",
            token,
        )
        .await;

        let frames = received.lock().unwrap();
        assert_eq!(frames.len(), 1);
        match &frames[0] {
            InvokeResponseBody::Json(json) => {
                let value: serde_json::Value = serde_json::from_str(json).unwrap();
                assert_eq!(value, serde_json::json!({ "kind": "closed" }));
            }
            InvokeResponseBody::Raw(bytes) => {
                panic!("expected JSON closed sentinel, got raw bytes: {bytes:?}")
            }
        }
    }

    #[tokio::test]
    async fn with_timeout_maps_a_hung_call_to_deadline_exceeded() {
        let hung = std::future::pending::<Result<tonic::Response<()>, tonic::Status>>();
        let err = with_timeout(Duration::from_millis(10), "WriteInput", hung)
            .await
            .unwrap_err();
        assert_eq!(err.code, "GRPC_ERROR");
        assert_eq!(err.details.as_deref(), Some("DeadlineExceeded"));
        assert_eq!(err.message, "WriteInput timed out");
    }

    #[tokio::test]
    async fn with_timeout_passes_through_responses_and_statuses() {
        let ok = async { Ok(tonic::Response::new(7_i64)) };
        assert_eq!(
            with_timeout(PTY_RPC_TIMEOUT, "WriteInput", ok)
                .await
                .unwrap(),
            7
        );

        let not_found =
            async { Err::<tonic::Response<()>, _>(tonic::Status::not_found("no session")) };
        let err = with_timeout(PTY_RPC_TIMEOUT, "WriteInput", not_found)
            .await
            .unwrap_err();
        assert_eq!(err.code, "SESSION_NOT_FOUND");
    }
}
