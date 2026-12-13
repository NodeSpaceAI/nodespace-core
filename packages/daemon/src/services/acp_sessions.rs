//! ACP sessions: one agent driven over the Agent Client Protocol per
//! `ai-chat-acp` node, owned by the daemon.
//!
//! [`AcpSessions`] holds the running sessions, keyed by their chat's node id.
//! Each session has a writer task that reads the engine's events in order and
//! stores them under the chat as `ai-chat-message` children, one per part of
//! the agent's turn: reply text and thinking (redacted, then written when the
//! part ends and at an interval for a long part), tool calls (created when
//! they start and updated in place; never their raw input or output), the
//! plan (replaced whole), and system messages for what the person should see:
//! a stop reason other than a normal end, a permission answered, a failed
//! turn. What exists only while the session runs (the pending permission
//! request, whether a turn is running, the context usage) is a
//! [`LiveState`] on a watch channel, which the app streams.
//!
//! A session's agent runs in a home made for it ([`AgentHome`]), holding
//! links to the agent's login files and nothing else; the links are removed
//! when the session ends. When the session ends the chat is set `ended`; a
//! chat found `active` with no running session when a database opens is set
//! `ended` too ([`recover_ended`]).

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use nodespace_agent::acp::context::{system_prompt, ListedSkill, SessionScope};
use nodespace_agent::acp::{
    AcpAgentDescriptor, AcpError, AcpEvent, AcpLimits, AcpSession, AcpUpdate, AgentHome, EndReason,
    McpServer, Opened, PermissionChoice, PermissionOptionKind, PermissionRequest,
    PermissionResolution, Redactor, SessionSetup, StopReason, SystemPromptAppend, ToolKind,
    ToolStatus,
};
use nodespace_core::models::{AiChatAcpNode, CoreNodeType, NodeUpdate};
use nodespace_core::services::{
    CreateNodeParams, InsertPositionOwned, NodeService, NodeServiceError,
};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::time::Instant;
use tonic::Status;

use crate::services::capture_service::write_at_current_version;

/// How often a long text part is written while it is still streaming: a crash
/// loses at most this much of it.
const TEXT_FLUSH_INTERVAL: Duration = Duration::from_secs(2);
/// Attempts at an in-place update that meets another writer's version.
const UPDATE_ATTEMPTS: usize = 5;

/// What exists only while a session runs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveState {
    pub running: bool,
    pub turn_running: bool,
    pub pending_permission: Option<PermissionRequest>,
    /// Tokens in the context window, and its size.
    pub usage: Option<(u64, u64)>,
    /// A problem the session reports, in words for the person.
    pub error: Option<String>,
}

/// A running session.
struct Running {
    session: Mutex<Option<AcpSession>>,
    state: watch::Sender<LiveState>,
    /// Notes to the writer that come from the person, not the agent.
    notes: mpsc::UnboundedSender<Note>,
    /// An end asked for while the session was still opening: `start` ends the
    /// session as soon as it has opened.
    end_requested: AtomicBool,
}

enum Note {
    /// A permission request was answered with this option.
    Answered { request: u64, option: String },
}

/// What a session is started with, beyond its chat.
pub struct AcpStart {
    pub node_id: String,
    pub resume: bool,
    pub working_dir: PathBuf,
    /// The launch variables a `nodespace` command inside reads (database,
    /// socket, launched-for), given to the `nodespace mcp` server.
    pub launch_env: Vec<(String, String)>,
    pub scope: SessionScope,
    /// The agent search path, as terminal sessions use it.
    pub search_path: OsString,
}

/// What a started session reports.
#[derive(Debug, Clone)]
pub struct AcpStarted {
    pub session_id: String,
    pub working_dir: PathBuf,
    pub resumed: bool,
}

/// The running ACP sessions, process-wide: a node id is unique across
/// databases.
pub struct AcpSessions {
    running: Mutex<HashMap<String, Arc<Running>>>,
    /// Where each chat's agent home is kept.
    homes: PathBuf,
    /// The person's home, where the agents' login files are.
    person_home: Option<PathBuf>,
    /// The agents a chat may name.
    agents: Vec<AcpAgentDescriptor>,
    limits: AcpLimits,
}

impl AcpSessions {
    /// The session set, with each chat's agent home kept under `homes`.
    /// Building one touches no home: a database opening builds a handler,
    /// and with it a set, while the daemon's own set runs sessions.
    pub fn new(homes: PathBuf, person_home: Option<PathBuf>) -> Self {
        Self {
            running: Mutex::new(HashMap::new()),
            homes,
            person_home,
            agents: nodespace_agent::acp::acp_agents(),
            limits: AcpLimits::default(),
        }
    }

    /// Removes the login links sessions left in the homes when their daemon
    /// stopped. The daemon's `main` runs it once, after its single-instance
    /// lock and before any session.
    pub fn remove_leftover_logins(&self) {
        let login: Vec<String> = self
            .agents
            .iter()
            .flat_map(|agent| agent.login.iter().cloned())
            .collect();
        AgentHome::remove_leftover_logins(&self.homes, &login);
    }

    /// The set the daemon runs with: homes beside its other state, logins in
    /// the user's home.
    pub fn for_daemon() -> Self {
        let homes = crate::nodespace_dir()
            .map(|dir| dir.join("acp-homes"))
            .unwrap_or_else(|_| std::env::temp_dir().join("nodespace-acp-homes"));
        // The platform's home: Windows sets no `HOME`.
        Self::new(homes, dirs::home_dir())
    }

    /// The person's home, where the agents' login files are.
    pub fn person_home(&self) -> Option<PathBuf> {
        self.person_home.clone()
    }

    /// Serves `agents` in place of the shipped ones: another agent is
    /// another descriptor.
    pub fn with_agents(mut self, agents: Vec<AcpAgentDescriptor>) -> Self {
        self.agents = agents;
        self
    }

    pub fn with_limits(mut self, limits: AcpLimits) -> Self {
        self.limits = limits;
        self
    }

    /// The agents a chat may name.
    pub fn agents(&self) -> &[AcpAgentDescriptor] {
        &self.agents
    }

    pub async fn is_running(&self, node_id: &str) -> bool {
        self.running.lock().await.contains_key(node_id)
    }

    async fn get(&self, node_id: &str) -> Result<Arc<Running>, Status> {
        self.running
            .lock()
            .await
            .get(node_id)
            .cloned()
            .ok_or_else(|| {
                Status::not_found(format!("no session is running for the chat {node_id}"))
            })
    }

    /// Starts (or reopens) the session of the chat `start.node_id`, with the
    /// agent its `agent` field names.
    pub async fn start(
        self: &Arc<Self>,
        node_service: &Arc<NodeService>,
        start: AcpStart,
    ) -> Result<AcpStarted, Status> {
        let node = node_service
            .get_node(&start.node_id)
            .await
            .map_err(|e| Status::internal(format!("reading the chat failed: {e}")))?
            .ok_or_else(|| Status::not_found(format!("node not found: {}", start.node_id)))?;
        let chat = AiChatAcpNode::from_node(node).map_err(|_| {
            Status::invalid_argument(format!("{} is not an ACP chat", start.node_id))
        })?;
        let agent = self
            .agents
            .iter()
            .find(|agent| agent.id == chat.base.agent)
            .cloned()
            .ok_or_else(|| {
                Status::invalid_argument(format!(
                    "the chat's agent `{}` does not speak ACP here",
                    chat.base.agent
                ))
            })?;
        let resume = match (start.resume, &chat.session_id) {
            (true, Some(id)) => Some(id.clone()),
            (true, None) => {
                return Err(Status::failed_precondition(
                    "the chat holds no session to reopen: start a new one",
                ))
            }
            (false, _) => None,
        };
        let person_home = self
            .person_home
            .clone()
            .ok_or_else(|| Status::internal("the user's home is not known"))?;
        let search_path = start.search_path.clone();
        let availability = agent.availability(&search_path, &person_home);
        if let Some(why) = agent.not_ready(&availability) {
            return Err(Status::failed_precondition(why));
        }
        let program = availability.program.expect("a ready agent has its program");

        // Claimed before anything starts, so two starts for one chat cannot
        // both run.
        let (state, _) = watch::channel(LiveState {
            running: true,
            ..LiveState::default()
        });
        let (notes_tx, notes_rx) = mpsc::unbounded_channel();
        let running = Arc::new(Running {
            session: Mutex::new(None),
            state,
            notes: notes_tx,
            end_requested: AtomicBool::new(false),
        });
        {
            let mut sessions = self.running.lock().await;
            if sessions.contains_key(&start.node_id) {
                return Err(Status::failed_precondition(
                    "a session is already running for this chat",
                ));
            }
            sessions.insert(start.node_id.clone(), Arc::clone(&running));
        }
        let opened = self
            .open(node_service, &start, &agent, &program, &person_home, resume)
            .await;
        let (session, events, home, mcp_listed) = match opened {
            Ok(opened) => opened,
            Err(e) => {
                self.running.lock().await.remove(&start.node_id);
                return Err(e);
            }
        };
        let info = session.info().clone();
        let writer = Writer {
            node_service: Arc::clone(node_service),
            chat_id: start.node_id.clone(),
            agent: agent.clone(),
            redactor: session.redactor(),
            state: running.state.clone(),
            open_text: None,
            tools: HashMap::new(),
            plan: None,
            pending: HashMap::new(),
        };
        let replaced = !start.resume && chat.session_id.is_some();
        *running.session.lock().await = Some(session);
        let sessions = Arc::clone(self);
        let node_id = start.node_id.clone();
        let started = writer
            .record_start(
                &info.session_id,
                replaced,
                info.opened,
                info.system_prompt_taken,
                mcp_listed,
            )
            .await;
        if let Err(e) = started {
            tracing::warn!(chat = %node_id, error = %e, "the ACP session's start could not be recorded");
        }
        tokio::spawn(async move {
            writer.run(events, notes_rx).await;
            home.release();
            sessions.running.lock().await.remove(&node_id);
        });
        // `end` sets the flag before it looks for the session, and the session
        // is stored before this check, so one of the two sees the other.
        if running.end_requested.load(Ordering::SeqCst) {
            self.end(&start.node_id).await?;
        }
        Ok(AcpStarted {
            session_id: info.session_id,
            working_dir: start.working_dir,
            resumed: info.opened != Opened::New,
        })
    }

    /// The home, the context and the engine: everything before the writer.
    async fn open(
        &self,
        node_service: &Arc<NodeService>,
        start: &AcpStart,
        agent: &AcpAgentDescriptor,
        program: &Path,
        person_home: &Path,
        resume: Option<String>,
    ) -> Result<(AcpSession, mpsc::Receiver<AcpEvent>, AgentHome, bool), Status> {
        // Off the executor: it touches the file system and, for a keychain
        // login, runs `/usr/bin/security`.
        let (homes, key, person) = (
            self.homes.clone(),
            start.node_id.clone(),
            person_home.to_path_buf(),
        );
        let (login, keychain_login) = (agent.login.clone(), agent.keychain_login);
        let home = tokio::task::spawn_blocking(move || {
            AgentHome::prepare(&homes, &key, &person, &login, keychain_login)
        })
        .await
        .map_err(|e| Status::internal(format!("preparing the agent's home panicked: {e}")))?
        .map_err(|e| Status::internal(e.to_string()))?;
        let mcp = nodespace_mcp(&start.search_path, &start.launch_env);
        let mcp_listed = mcp.is_some();
        let setup = SessionSetup {
            mcp_servers: mcp.into_iter().collect(),
            system_prompt: match &agent.system_prompt_meta {
                Some(meta_path) => Some(SystemPromptAppend {
                    text: context_text(node_service, &start.scope).await,
                    meta_path: meta_path.clone(),
                }),
                None => None,
            },
            resume,
        };
        let launch = agent.launch(program, start.working_dir.clone(), &home);
        let path = start.search_path.clone();
        let daemon_env = move |name: &str| {
            if name == "PATH" {
                Some(path.to_string_lossy().into_owned())
            } else {
                std::env::var(name).ok()
            }
        };
        let secrets = Arc::new(crate::team_keychain::credential_store());
        let (session, events) =
            AcpSession::start(&launch, &setup, &secrets, daemon_env, self.limits)
                .await
                .map_err(|e| start_refusal(agent, e))?;
        Ok((session, events, home, mcp_listed))
    }

    /// Sends the person's message, already stored under the chat, as a prompt.
    pub async fn prompt(&self, node_id: &str, text: &str) -> Result<(), Status> {
        let running = self.get(node_id).await?;
        let guard = running.session.lock().await;
        let session = guard
            .as_ref()
            .ok_or_else(|| Status::failed_precondition("the session is ending"))?;
        // Raised before the prompt goes out: the writer lowers it when the
        // turn ends, which can be before `prompt` returns.
        let was_running = running.state.borrow().turn_running;
        running.state.send_modify(|state| {
            state.turn_running = true;
            state.error = None;
        });
        if let Err(e) = session.prompt(text).await {
            running
                .state
                .send_modify(|state| state.turn_running = was_running);
            return Err(engine_refusal(e));
        }
        Ok(())
    }

    pub async fn cancel(&self, node_id: &str) -> Result<(), Status> {
        let running = self.get(node_id).await?;
        let guard = running.session.lock().await;
        match guard.as_ref() {
            Some(session) => session.cancel().await.map_err(engine_refusal),
            None => Ok(()),
        }
    }

    /// Answers a permission request with a once-only option, or as cancelled.
    pub async fn answer(
        &self,
        node_id: &str,
        request: u64,
        option: Option<String>,
    ) -> Result<(), Status> {
        let running = self.get(node_id).await?;
        let pending = running.state.borrow().pending_permission.clone();
        let choice = match &option {
            None => PermissionChoice::Cancel,
            Some(option_id) => {
                let offered = pending
                    .as_ref()
                    .filter(|p| p.request == request)
                    .and_then(|p| p.options.iter().find(|o| &o.option_id == option_id));
                if offered.is_none() {
                    return Err(Status::invalid_argument(
                        "that is not one of the offered choices",
                    ));
                }
                PermissionChoice::Select(option_id.clone())
            }
        };
        let guard = running.session.lock().await;
        let session = guard
            .as_ref()
            .ok_or_else(|| Status::failed_precondition("the session is ending"))?;
        session
            .answer_permission(request, choice)
            .await
            .map_err(engine_refusal)?;
        if let Some(option) = option {
            let _ = running.notes.send(Note::Answered { request, option });
        }
        Ok(())
    }

    /// Ends the session and waits (a bounded time) for its agent to stop.
    pub async fn end(&self, node_id: &str) -> Result<(), Status> {
        let running = self.get(node_id).await?;
        running.end_requested.store(true, Ordering::SeqCst);
        let session = running.session.lock().await.take();
        if let Some(session) = session {
            session.close().await;
        }
        Ok(())
    }

    /// The live state of the chat's session: a receiver that sees every
    /// change, or `None` when no session runs.
    pub async fn watch(&self, node_id: &str) -> Option<watch::Receiver<LiveState>> {
        self.running
            .lock()
            .await
            .get(node_id)
            .map(|running| running.state.subscribe())
    }
}

/// The `nodespace mcp` server for the session: the `nodespace` command found
/// on the search path, pinned to its full path, with the launch variables.
fn nodespace_mcp(search_path: &OsString, launch_env: &[(String, String)]) -> Option<McpServer> {
    let command = nodespace_agent::pty::detection::resolve_binary("nodespace", search_path)
        .and_then(|path| path.canonicalize().ok())?;
    Some(McpServer {
        name: "nodespace".into(),
        command: command.to_string_lossy().into_owned(),
        args: vec!["mcp".into()],
        env: launch_env.to_vec(),
    })
}

/// The system prompt append, with the skill list as the graph holds it now.
async fn context_text(node_service: &NodeService, scope: &SessionScope) -> String {
    use nodespace_core::ops::skill_ops;
    let listing = match skill_ops::list_skill_guidance(node_service).await {
        Ok(listing) => match &scope.project {
            Some((project, _)) => skill_ops::list_within_scope(node_service, listing, project)
                .await
                .map_err(|e| e.to_string()),
            None => Ok(listing),
        },
        Err(e) => Err(e.to_string()),
    };
    match listing {
        Ok(listing) => {
            let skills: Vec<ListedSkill> = listing
                .skills
                .into_iter()
                .map(|skill| ListedSkill {
                    id: skill.id,
                    name: skill.name,
                    use_for: skill.use_for,
                })
                .collect();
            system_prompt(scope, Ok(&skills))
        }
        Err(cause) => system_prompt(scope, Err(&cause)),
    }
}

fn start_refusal(agent: &AcpAgentDescriptor, error: AcpError) -> Status {
    match error {
        AcpError::AuthRequired(_) => Status::failed_precondition(format!(
            "{} is not logged in: run `{}` in a terminal first",
            agent.name, agent.login_command
        )),
        AcpError::NotResumable => Status::failed_precondition(format!(
            "{} cannot reopen its session: start a new one",
            agent.name
        )),
        AcpError::Refused("session/resume" | "session/load", code, message) => {
            Status::failed_precondition(format!(
                "{} could not reopen its session ({code}): {message}. Start a new one.",
                agent.name
            ))
        }
        AcpError::Launch(_) | AcpError::Timeout(..) | AcpError::AgentExited => {
            Status::failed_precondition(format!("{} did not start: {error}", agent.name))
        }
        other => Status::failed_precondition(format!("{} did not start: {other}", agent.name)),
    }
}

fn engine_refusal(error: AcpError) -> Status {
    match error {
        AcpError::UnknownPermission | AcpError::InvalidOption | AcpError::PromptTooLarge => {
            Status::invalid_argument(error.to_string())
        }
        other => Status::failed_precondition(other.to_string()),
    }
}

/// Sets every `ai-chat-acp` chat found `active` with no running session to
/// `ended`: no agent outlives the daemon that started it.
pub async fn recover_ended(node_service: Arc<NodeService>, sessions: Arc<AcpSessions>) {
    let nodes = match node_service
        .query_nodes_by_type(CoreNodeType::AiChatAcp.as_str(), true)
        .await
    {
        Ok(nodes) => nodes,
        Err(e) => {
            tracing::warn!(error = %e, "ACP chats could not be read to end stale sessions");
            return;
        }
    };
    for node in nodes {
        let id = node.id.clone();
        let Ok(chat) = AiChatAcpNode::from_node(node) else {
            continue;
        };
        if chat.session_status != nodespace_core::models::AiChatSessionStatus::Active
            || sessions.is_running(&id).await
        {
            continue;
        }
        if let Err(e) = write_ended(&node_service, &id).await {
            tracing::warn!(chat = %id, error = %e, "a stale ACP session could not be set ended");
        }
    }
}

async fn write_ended(node_service: &Arc<NodeService>, chat_id: &str) -> anyhow::Result<bool> {
    let properties = json!({
        "session_status": "ended",
        "last_active": Utc::now().to_rfc3339(),
    });
    write_at_current_version(node_service, chat_id, properties, || async {
        Ok(node_service.get_node(chat_id).await?.map(|n| n.version))
    })
    .await
}

// ---------------------------------------------------------------------------
// the writer
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextKind {
    Text,
    Thought,
}

struct OpenText {
    kind: TextKind,
    message_id: Option<String>,
    text: String,
    node_id: Option<String>,
    /// How much of `text` is stored.
    stored: usize,
    last_write: Instant,
}

struct ToolCallRecord {
    node_id: String,
    title: String,
    status: ToolStatus,
}

struct Writer {
    node_service: Arc<NodeService>,
    chat_id: String,
    agent: AcpAgentDescriptor,
    redactor: Redactor,
    state: watch::Sender<LiveState>,
    open_text: Option<OpenText>,
    tools: HashMap<String, ToolCallRecord>,
    /// The turn's plan message.
    plan: Option<String>,
    /// Requests waiting for the person, to name the choice once answered.
    pending: HashMap<u64, PermissionRequest>,
}

fn tool_kind(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Delete => "delete",
        ToolKind::Move => "move",
        ToolKind::Search => "search",
        ToolKind::Execute => "execute",
        ToolKind::Think => "think",
        ToolKind::Fetch => "fetch",
        ToolKind::SwitchMode => "switch_mode",
        ToolKind::Other => "other",
    }
}

fn tool_status(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Pending => "pending",
        ToolStatus::InProgress => "in_progress",
        ToolStatus::Completed => "completed",
        ToolStatus::Failed => "failed",
    }
}

/// The system message for a turn that stopped for a reason other than its end.
fn stop_notice(reason: &StopReason) -> Option<String> {
    Some(match reason {
        StopReason::EndTurn => return None,
        StopReason::MaxTokens => "The turn stopped: the agent reached its token limit.".into(),
        StopReason::MaxTurnRequests => {
            "The turn stopped: the agent reached its limit of requests in one turn.".into()
        }
        StopReason::Refusal => "The turn stopped: the agent refused to continue.".into(),
        StopReason::Cancelled => "The turn was cancelled.".into(),
        StopReason::Other(other) => format!("The turn stopped: {other}."),
    })
}

impl Writer {
    async fn run(
        mut self,
        mut events: mpsc::Receiver<AcpEvent>,
        mut notes: mpsc::UnboundedReceiver<Note>,
    ) {
        let mut ticker = tokio::time::interval(TEXT_FLUSH_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                note = notes.recv() => {
                    if let Some(Note::Answered { request, option }) = note {
                        self.on_answered(request, &option).await;
                    }
                }
                event = events.recv() => {
                    let Some(event) = event else {
                        self.on_end(&EndReason::Closed).await;
                        return;
                    };
                    let ended = matches!(event, AcpEvent::SessionEnded(_));
                    if let Err(e) = self.on_event(event).await {
                        tracing::warn!(chat = %self.chat_id, error = %e, "an ACP session update could not be stored");
                    }
                    if ended {
                        return;
                    }
                }
                _ = ticker.tick() => {
                    if let Err(e) = self.flush_text(false).await {
                        tracing::warn!(chat = %self.chat_id, error = %e, "streaming ACP text could not be stored");
                    }
                }
            }
        }
    }

    /// The session's own state, and what the person should know about how
    /// it opened.
    async fn record_start(
        &self,
        session_id: &str,
        replaced: bool,
        opened: Opened,
        system_prompt_taken: bool,
        mcp_listed: bool,
    ) -> anyhow::Result<()> {
        let chat_id = self.chat_id.clone();
        let ns = Arc::clone(&self.node_service);
        write_at_current_version(
            &self.node_service,
            &self.chat_id,
            json!({
                "session_status": "active",
                "session_id": session_id,
                "last_active": Utc::now().to_rfc3339(),
            }),
            || async { Ok(ns.get_node(&chat_id).await?.map(|n| n.version)) },
        )
        .await?;
        if replaced {
            self.notice(
                "A new session was started: the agent does not remember the conversation above.",
            )
            .await?;
        }
        if opened == Opened::New || replaced {
            let name = &self.agent.name;
            if !system_prompt_taken {
                self.notice(&format!(
                    "{name} takes no system prompt from NodeSpace: the orientation and the skill list reach it only through the `nodespace mcp` server."
                ))
                .await?;
            }
            if !mcp_listed {
                self.notice(
                    "The `nodespace mcp` server is not listed for this session: the `nodespace` command was not found.",
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn on_event(&mut self, event: AcpEvent) -> anyhow::Result<()> {
        match event {
            AcpEvent::Update(update) => self.on_update(update).await,
            AcpEvent::PermissionRequest(request) => {
                self.flush_text(true).await?;
                self.pending.insert(request.request, request.clone());
                let shown = PermissionRequest {
                    options: request
                        .options
                        .into_iter()
                        .filter(|o| {
                            matches!(
                                o.kind,
                                PermissionOptionKind::AllowOnce | PermissionOptionKind::RejectOnce
                            )
                        })
                        .collect(),
                    ..request
                };
                self.state
                    .send_modify(|state| state.pending_permission = Some(shown));
                Ok(())
            }
            AcpEvent::PermissionResolved {
                request,
                resolution,
            } => {
                self.state.send_modify(|state| {
                    if state
                        .pending_permission
                        .as_ref()
                        .is_some_and(|p| p.request == request)
                    {
                        state.pending_permission = None;
                    }
                });
                let asked = self.pending.get(&request).cloned();
                if resolution == PermissionResolution::Answered {
                    // Named by `on_answered`, from the person's choice.
                    return Ok(());
                }
                self.pending.remove(&request);
                let title = asked
                    .map(|a| self.redactor.redact(&a.title))
                    .unwrap_or_default();
                let text = match resolution {
                    PermissionResolution::TimedOut => format!(
                        "No answer came in time to the request to run {title}: it was answered as cancelled."
                    ),
                    _ => format!("The request to run {title} was cancelled."),
                };
                self.notice(&text).await
            }
            AcpEvent::TurnEnded { stop_reason } => {
                self.end_turn().await?;
                if stop_reason == StopReason::Cancelled {
                    self.cancel_open_tools().await?;
                }
                if let Some(text) = stop_notice(&stop_reason) {
                    self.notice(&text).await?;
                }
                Ok(())
            }
            AcpEvent::TurnFailed {
                message,
                auth_required,
                ..
            } => {
                self.end_turn().await?;
                let text = if auth_required {
                    format!(
                        "{} is not logged in: run `{}` in a terminal, then send the message again.",
                        self.agent.name, self.agent.login_command
                    )
                } else {
                    format!(
                        "The agent could not answer: {}",
                        self.redactor.redact(&message)
                    )
                };
                self.state
                    .send_modify(|state| state.error = Some(text.clone()));
                self.notice(&text).await
            }
            AcpEvent::SessionEnded(reason) => {
                self.on_end(&reason).await;
                Ok(())
            }
        }
    }

    async fn on_update(&mut self, update: AcpUpdate) -> anyhow::Result<()> {
        match update {
            AcpUpdate::AgentText { text, message_id } => {
                self.add_text(TextKind::Text, text, message_id).await
            }
            AcpUpdate::AgentThought { text, message_id } => {
                self.add_text(TextKind::Thought, text, message_id).await
            }
            AcpUpdate::ToolCall {
                tool_call_id,
                title,
                kind,
                status,
            } => {
                self.flush_text(true).await?;
                let status = status.unwrap_or(ToolStatus::Pending);
                let title = self.redactor.redact(&title);
                if self.tools.contains_key(&tool_call_id) {
                    return self
                        .update_tool(&tool_call_id, Some(title), Some(kind), Some(status))
                        .await;
                }
                let node_id = self
                    .create(
                        "assistant",
                        &title,
                        json!({
                            "part_kind": "tool_call",
                            "tool_call_id": tool_call_id,
                            "tool_title": title,
                            "tool_kind": tool_kind(kind),
                            "tool_status": tool_status(status),
                        }),
                    )
                    .await?;
                self.tools.insert(
                    tool_call_id,
                    ToolCallRecord {
                        node_id,
                        title,
                        status,
                    },
                );
                Ok(())
            }
            AcpUpdate::ToolCallUpdate {
                tool_call_id,
                title,
                kind,
                status,
            } => {
                self.flush_text(true).await?;
                let title = title.map(|t| self.redactor.redact(&t));
                if self.tools.contains_key(&tool_call_id) {
                    self.update_tool(&tool_call_id, title, kind, status).await
                } else {
                    // An update for a call that was never announced starts it.
                    Box::pin(self.on_update(AcpUpdate::ToolCall {
                        tool_call_id,
                        title: title.unwrap_or_default(),
                        kind: kind.unwrap_or(ToolKind::Other),
                        status,
                    }))
                    .await
                }
            }
            AcpUpdate::Plan { markdown } => {
                self.flush_text(true).await?;
                let markdown = self.redactor.redact(&markdown);
                match self.plan.clone() {
                    Some(plan) => self.update(&plan, Some(&markdown), json!({})).await,
                    None => {
                        let id = self
                            .create("assistant", &markdown, json!({"part_kind": "plan"}))
                            .await?;
                        self.plan = Some(id);
                        Ok(())
                    }
                }
            }
            AcpUpdate::Usage { used, size } => {
                self.state
                    .send_modify(|state| state.usage = Some((used, size)));
                Ok(())
            }
            AcpUpdate::Commands { .. }
            | AcpUpdate::Mode { .. }
            | AcpUpdate::SessionTitle { .. } => Ok(()),
        }
    }

    async fn add_text(
        &mut self,
        kind: TextKind,
        text: String,
        message_id: Option<String>,
    ) -> anyhow::Result<()> {
        let same = self
            .open_text
            .as_ref()
            .is_some_and(|open| open.kind == kind && open.message_id == message_id);
        if !same {
            self.flush_text(true).await?;
            self.open_text = Some(OpenText {
                kind,
                message_id,
                text: String::new(),
                node_id: None,
                stored: 0,
                last_write: Instant::now(),
            });
        }
        if let Some(open) = &mut self.open_text {
            open.text.push_str(&text);
        }
        Ok(())
    }

    /// Writes the open text part: always when `close`, else once it has
    /// grown since its last write and that write is an interval old. A
    /// closed part is not reopened.
    async fn flush_text(&mut self, close: bool) -> anyhow::Result<()> {
        let Some(open) = &self.open_text else {
            return Ok(());
        };
        let due = open.text.len() > open.stored
            && (close || open.last_write.elapsed() >= TEXT_FLUSH_INTERVAL);
        if due && !open.text.trim().is_empty() {
            // The whole part is redacted each time: a credential split across
            // two chunks is whole only here.
            let text = self.redactor.redact(&open.text);
            let (kind, node_id) = (open.kind, open.node_id.clone());
            let written = match node_id {
                Some(id) => self.update(&id, Some(&text), json!({})).await.map(|()| id),
                None => {
                    let part_kind = match kind {
                        TextKind::Text => "text",
                        TextKind::Thought => "thought",
                    };
                    self.create("assistant", &text, json!({"part_kind": part_kind}))
                        .await
                }
            };
            let id = written?;
            if let Some(open) = &mut self.open_text {
                open.node_id = Some(id);
                open.stored = open.text.len();
                open.last_write = Instant::now();
            }
        }
        if close {
            self.open_text = None;
        }
        Ok(())
    }

    async fn end_turn(&mut self) -> anyhow::Result<()> {
        self.flush_text(true).await?;
        self.plan = None;
        self.state.send_modify(|state| {
            state.turn_running = false;
            state.pending_permission = None;
        });
        Ok(())
    }

    /// Tool calls still pending or running when the turn was cancelled.
    async fn cancel_open_tools(&mut self) -> anyhow::Result<()> {
        let open: Vec<String> = self
            .tools
            .iter()
            .filter(|(_, t)| matches!(t.status, ToolStatus::Pending | ToolStatus::InProgress))
            .map(|(_, t)| t.node_id.clone())
            .collect();
        for node_id in open {
            self.update(&node_id, None, json!({"tool_status": "cancelled"}))
                .await?;
        }
        self.tools.clear();
        Ok(())
    }

    async fn on_answered(&mut self, request: u64, option: &str) {
        let Some(asked) = self.pending.remove(&request) else {
            return;
        };
        let Some(chosen) = asked.options.iter().find(|o| o.option_id == option) else {
            return;
        };
        let verb = match chosen.kind {
            PermissionOptionKind::AllowOnce => "Allowed once",
            PermissionOptionKind::RejectOnce => "Rejected once",
        };
        let text = format!("{verb}: {}", self.redactor.redact(&asked.title));
        if let Err(e) = async {
            self.flush_text(true).await?;
            self.notice(&text).await
        }
        .await
        {
            tracing::warn!(chat = %self.chat_id, error = %e, "a permission answer could not be stored");
        }
    }

    async fn on_end(&mut self, reason: &EndReason) {
        let error = match reason {
            EndReason::Closed => None,
            EndReason::AgentExited => Some("The agent exited.".to_string()),
            EndReason::Fault(why) => {
                Some(format!("The session ended: {}", self.redactor.redact(why)))
            }
        };
        let result = async {
            self.flush_text(true).await?;
            self.cancel_open_tools().await?;
            if let Some(text) = &error {
                self.notice(text).await?;
            }
            write_ended(&self.node_service, &self.chat_id).await?;
            anyhow::Ok(())
        }
        .await;
        if let Err(e) = result {
            tracing::warn!(chat = %self.chat_id, error = %e, "the end of an ACP session could not be recorded");
        }
        self.state.send_modify(|state| {
            state.running = false;
            state.turn_running = false;
            state.pending_permission = None;
            state.error = error;
        });
    }

    /// A system message.
    async fn notice(&self, text: &str) -> anyhow::Result<()> {
        self.create("system", text, json!({})).await.map(|_| ())
    }

    async fn create(
        &self,
        role: &str,
        content: &str,
        mut properties: Value,
    ) -> anyhow::Result<String> {
        properties["role"] = json!(role);
        properties["timestamp"] = json!(Utc::now().to_rfc3339());
        let params = CreateNodeParams {
            id: None,
            node_type: CoreNodeType::AiChatMessage.as_str().to_string(),
            content: content.to_string(),
            parent_id: Some(self.chat_id.clone()),
            position: InsertPositionOwned::End,
            properties,
            lifecycle_status: None,
        };
        // The part fields and `timestamp` are system fields: the ACP writer
        // is their one writer.
        Ok(self
            .node_service
            .maintaining_system_fields(self.node_service.create_node_with_parent(params))
            .await?)
    }

    /// An in-place update of a message, retried when another writer moved
    /// its version first.
    async fn update(
        &self,
        node_id: &str,
        content: Option<&str>,
        properties: Value,
    ) -> anyhow::Result<()> {
        for attempt in 0..UPDATE_ATTEMPTS {
            let Some(node) = self.node_service.get_node(node_id).await? else {
                return Ok(());
            };
            let mut update = NodeUpdate::new();
            if let Some(content) = content {
                update = update.with_content(content.to_string());
            }
            if properties.as_object().is_some_and(|p| !p.is_empty()) {
                update = update.with_properties(properties.clone());
            }
            match self
                .node_service
                .maintaining_system_fields(self.node_service.update_node(
                    node_id,
                    node.version,
                    update,
                ))
                .await
            {
                Ok(_) => return Ok(()),
                Err(NodeServiceError::VersionConflict { .. }) if attempt + 1 < UPDATE_ATTEMPTS => {}
                Err(e) => return Err(e.into()),
            }
        }
        anyhow::bail!("the message {node_id} kept changing under the update")
    }

    async fn update_tool(
        &mut self,
        tool_call_id: &str,
        title: Option<String>,
        kind: Option<ToolKind>,
        status: Option<ToolStatus>,
    ) -> anyhow::Result<()> {
        let Some(record) = self.tools.get(tool_call_id) else {
            return Ok(());
        };
        let node_id = record.node_id.clone();
        let mut properties = json!({});
        if let Some(title) = &title {
            properties["tool_title"] = json!(title);
        }
        if let Some(kind) = kind {
            properties["tool_kind"] = json!(tool_kind(kind));
        }
        if let Some(status) = status {
            properties["tool_status"] = json!(tool_status(status));
        }
        self.update(&node_id, title.as_deref(), properties).await?;
        if let Some(record) = self.tools.get_mut(tool_call_id) {
            if let Some(title) = title {
                record.title = title;
            }
            if let Some(status) = status {
                record.status = status;
            }
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    //! The session set against a scripted fake agent (a Python program that
    //! speaks the protocol), through the same path the shipped agents take:
    //! a descriptor, a home, the engine, the writer. No real agent or model.

    use super::*;
    use nodespace_core::models::{AiChatMessageNode, Node};

    const FAKE: &str = r#"
import sys, json, os, time
mode = sys.argv[1]
def out(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
def reply(i, r): out({"jsonrpc": "2.0", "id": i, "result": r})
def upd(u): out({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": SID, "update": u}})
def chunk(t, kind="agent_message_chunk"): upd({"sessionUpdate": kind, "content": {"type": "text", "text": t}})
def perm(i):
    out({"jsonrpc": "2.0", "id": i, "method": "session/request_permission", "params": {
        "sessionId": SID, "toolCall": {"toolCallId": "tc1", "title": "Run ls", "kind": "execute"},
        "options": [
            {"optionId": "always", "name": "Always", "kind": "allow_always"},
            {"optionId": "once", "name": "Allow once", "kind": "allow_once"},
            {"optionId": "no", "name": "Deny", "kind": "reject_once"},
            {"optionId": "never", "name": "Never", "kind": "reject_always"}]}})
with open(os.environ["FAKE_LOG"], "a") as f: f.write(json.dumps({"home": os.environ.get("HOME"), "cwd": os.getcwd()}) + "\n")
SID = None
prompt_id = None
for line in sys.stdin:
    m = json.loads(line)
    with open(os.environ["FAKE_LOG"], "a") as f: f.write(json.dumps({"recv": m.get("method")}) + "\n")
    method, i = m.get("method"), m.get("id")
    if method == "initialize":
        reply(i, {"protocolVersion": 1, "agentCapabilities": {"sessionCapabilities": {"resume": {}}}})
    elif method == "session/new":
        if mode == "slow": time.sleep(1)
        SID = "sess-%d" % int(time.time() * 1000000)
        # Like a real agent, it keeps its sessions in its home.
        store = os.path.join(os.environ["HOME"], ".fake-sessions")
        os.makedirs(store, exist_ok=True); open(os.path.join(store, SID), "w").close()
        reply(i, {"sessionId": SID})
    elif method == "session/resume":
        SID = m["params"]["sessionId"]
        if os.path.exists(os.path.join(os.environ["HOME"], ".fake-sessions", SID)):
            reply(i, {})
        else:
            out({"jsonrpc": "2.0", "id": i, "error": {"code": -32603, "message": "Internal error: no such session"}})
    elif method == "session/prompt":
        prompt_id = i
        if mode == "ok":
            chunk("Hel"); chunk("lo")
            chunk("thinking", "agent_thought_chunk")
            upd({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Read a file", "kind": "read", "status": "pending", "rawInput": {"path": "/secret/raw-input"}})
            upd({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed", "rawOutput": "RAW-OUTPUT"})
            upd({"sessionUpdate": "plan", "entries": [{"content": "a", "priority": "high", "status": "pending"}]})
            upd({"sessionUpdate": "plan", "entries": [{"content": "a", "priority": "high", "status": "completed"}]})
            upd({"sessionUpdate": "usage_update", "used": 3, "size": 9})
            chunk("Done")
            reply(i, {"stopReason": "end_turn"})
        elif mode == "secret":
            tok = os.environ["ACP_TOKEN"]
            chunk("token " + tok[:6]); chunk(tok[6:] + " end")
            reply(i, {"stopReason": "end_turn"})
        elif mode == "perm":
            perm(100)
            sys.stdin.readline()
            chunk("after"); reply(i, {"stopReason": "end_turn"})
        elif mode == "hold":
            upd({"sessionUpdate": "tool_call", "toolCallId": "t9", "title": "Long", "kind": "execute", "status": "in_progress"})
        elif mode == "instant":
            reply(i, {"stopReason": "end_turn"})
        elif mode == "maxtokens":
            chunk("partial"); reply(i, {"stopReason": "max_tokens"})
    elif method == "session/cancel":
        reply(prompt_id, {"stopReason": "cancelled"})
"#;

    struct Fixture {
        dir: tempfile::TempDir,
        ns: Arc<NodeService>,
        sessions: Arc<AcpSessions>,
        script: PathBuf,
    }

    const TOKEN: &str = "TOKENVALUE-1234567890";

    fn descriptor(script: &Path, mode: &str, log: &Path) -> AcpAgentDescriptor {
        AcpAgentDescriptor {
            id: "opencode".into(),
            name: "Fake".into(),
            binary: "python3".into(),
            args: vec![script.display().to_string(), mode.into()],
            env: vec![
                ("FAKE_LOG".into(), log.display().to_string()),
                ("ACP_TOKEN".into(), TOKEN.into()),
            ],
            login: vec![".fake/login.json".into()],
            keychain_login: false,
            login_command: "fake login".into(),
            system_prompt_meta: None,
        }
    }

    async fn fixture(mode: &str) -> Fixture {
        fixture_with(mode, true, AcpLimits::default()).await
    }

    async fn fixture_with(mode: &str, logged_in: bool, limits: AcpLimits) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Arc::new(
            nodespace_core::db::SqliteStore::new(dir.path().join("t.db"))
                .await
                .unwrap(),
        );
        let ns = Arc::new(NodeService::new(&mut db).await.unwrap());
        let script = dir.path().join("fake.py");
        std::fs::write(&script, FAKE).unwrap();
        let person = dir.path().join("person");
        std::fs::create_dir_all(person.join(".fake")).unwrap();
        if logged_in {
            std::fs::write(person.join(".fake/login.json"), "{}").unwrap();
        }
        let sessions = Arc::new(
            AcpSessions::new(dir.path().join("homes"), Some(person))
                .with_agents(vec![descriptor(&script, mode, &dir.path().join("log"))])
                .with_limits(limits),
        );
        Fixture {
            dir,
            ns,
            sessions,
            script,
        }
    }

    impl Fixture {
        async fn chat(&self) -> String {
            self.ns
                .create_node(Node::new(
                    "ai-chat-acp".into(),
                    "Chat".into(),
                    json!({"agent": "opencode"}),
                ))
                .await
                .unwrap()
        }

        fn start_args(&self, chat: &str, resume: bool) -> AcpStart {
            let folder = self.dir.path().join("project");
            std::fs::create_dir_all(&folder).unwrap();
            AcpStart {
                node_id: chat.into(),
                resume,
                working_dir: folder.canonicalize().unwrap(),
                launch_env: vec![],
                scope: SessionScope::default(),
                search_path: std::env::var_os("PATH").unwrap_or_default(),
            }
        }

        async fn start(&self, chat: &str, resume: bool) -> Result<AcpStarted, Status> {
            self.sessions
                .start(&self.ns, self.start_args(chat, resume))
                .await
        }

        async fn chat_node(&self, chat: &str) -> AiChatAcpNode {
            AiChatAcpNode::from_node(self.ns.get_node(chat).await.unwrap().unwrap()).unwrap()
        }

        async fn messages(&self, chat: &str) -> Vec<AiChatMessageNode> {
            self.ns
                .get_children(chat)
                .await
                .unwrap()
                .into_iter()
                .filter_map(|n| AiChatMessageNode::from_node(n).ok())
                .collect()
        }

        /// Waits until the live state satisfies `done`.
        async fn until(&self, chat: &str, done: impl Fn(&LiveState) -> bool) -> LiveState {
            let mut rx = self.sessions.watch(chat).await.expect("a running session");
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    let state = rx.borrow_and_update().clone();
                    if done(&state) {
                        return state;
                    }
                    if rx.changed().await.is_err() {
                        return LiveState::default();
                    }
                }
            })
            .await
            .expect("the state within 15 seconds")
        }

        /// Waits until the session is gone from the set.
        async fn until_gone(&self, chat: &str) {
            for _ in 0..300 {
                if !self.sessions.is_running(chat).await {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("the session did not end");
        }

        fn log(&self) -> Vec<Value> {
            std::fs::read_to_string(self.dir.path().join("log"))
                .unwrap_or_default()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }

        /// A user message as the app stores it before the prompt.
        async fn user_says(&self, chat: &str, text: &str) {
            self.ns
                .maintaining_system_fields(self.ns.create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "ai-chat-message".into(),
                    content: text.into(),
                    parent_id: Some(chat.into()),
                    position: InsertPositionOwned::End,
                    properties: json!({"role": "user"}),
                    lifecycle_status: None,
                }))
                .await
                .unwrap();
            self.sessions.prompt(chat, text).await.unwrap();
        }
    }

    fn turn_done(state: &LiveState) -> bool {
        !state.turn_running
    }

    #[tokio::test]
    async fn a_turn_is_stored_one_message_per_part_in_order_with_no_raw_tool_data() {
        let f = fixture("ok").await;
        let chat = f.chat().await;
        let started = f.start(&chat, false).await.unwrap();
        let node = f.chat_node(&chat).await;
        assert_eq!(
            node.session_id.as_deref(),
            Some(started.session_id.as_str())
        );
        assert_eq!(
            node.session_status,
            nodespace_core::models::AiChatSessionStatus::Active
        );
        f.user_says(&chat, "hi").await;
        let state = f.until(&chat, turn_done).await;
        assert_eq!(state.usage, Some((3, 9)));

        let messages = f.messages(&chat).await;
        let parts: Vec<(String, Option<String>, String)> = messages
            .iter()
            .map(|m| {
                (
                    m.role.as_str().to_string(),
                    m.part_kind.map(|k| k.as_str().to_string()),
                    m.envelope.content.clone(),
                )
            })
            .collect();
        let kinds: Vec<Option<&str>> = parts.iter().map(|(_, k, _)| k.as_deref()).collect();
        // The fake takes no system prompt, so the first message says so.
        assert_eq!(
            kinds,
            [
                None,
                None,
                Some("text"),
                Some("thought"),
                Some("tool_call"),
                Some("plan"),
                Some("text")
            ],
            "{parts:?}"
        );
        assert!(messages[0]
            .envelope
            .content
            .contains("takes no system prompt"));
        assert_eq!(messages[1].envelope.content, "hi");
        assert_eq!(messages[2].envelope.content, "Hello");
        assert_eq!(messages[0].role.as_str(), "system");
        assert_eq!(messages[3].envelope.content, "thinking");
        let tool = &messages[4];
        assert_eq!(tool.tool_title.as_deref(), Some("Read a file"));
        assert_eq!(tool.tool_status.map(|s| s.as_str()), Some("completed"));
        assert_eq!(tool.tool_call_id.as_deref(), Some("t1"));
        assert!(
            messages[5].envelope.content.contains("[x] a"),
            "the plan is replaced whole: {}",
            messages[5].envelope.content
        );
        assert_eq!(messages[6].envelope.content, "Done");
        for message in &messages {
            let stored = serde_json::to_string(&self::raw(&f, &message.envelope.id).await).unwrap();
            assert!(
                !stored.contains("raw-input") && !stored.contains("RAW-OUTPUT"),
                "{stored}"
            );
        }

        // It ran in the project folder, in a home of its own.
        let boot = &f.log()[0];
        assert_eq!(
            boot["cwd"].as_str().unwrap(),
            f.dir
                .path()
                .join("project")
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
        );
        let home = PathBuf::from(boot["home"].as_str().unwrap());
        assert!(home.starts_with(f.dir.path().join("homes")));
        assert!(std::fs::symlink_metadata(home.join(".fake/login.json"))
            .unwrap()
            .file_type()
            .is_symlink());

        f.sessions.end(&chat).await.unwrap();
        f.until_gone(&chat).await;
        assert!(
            std::fs::symlink_metadata(home.join(".fake/login.json")).is_err(),
            "the login link is removed when the session ends"
        );
        assert_eq!(home, f.dir.path().join("homes").join(&chat));
        assert!(
            home.exists(),
            "the chat keeps its home for the next session"
        );
        assert!(f.dir.path().join("person/.fake/login.json").exists());
        assert_eq!(
            f.chat_node(&chat).await.session_status,
            nodespace_core::models::AiChatSessionStatus::Ended
        );
    }

    async fn raw(f: &Fixture, id: &str) -> Node {
        f.ns.get_node(id).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn text_is_redacted_whole_before_it_is_stored() {
        let f = fixture("secret").await;
        let chat = f.chat().await;
        f.start(&chat, false).await.unwrap();
        f.user_says(&chat, "show me").await;
        f.until(&chat, turn_done).await;
        let reply = f.messages(&chat).await.pop().unwrap();
        assert!(
            !reply.envelope.content.contains(TOKEN),
            "{}",
            reply.envelope.content
        );
        assert!(
            reply.envelope.content.starts_with("token ")
                && reply.envelope.content.ends_with(" end"),
            "{}",
            reply.envelope.content
        );
        f.sessions.end(&chat).await.unwrap();
    }

    #[tokio::test]
    async fn a_permission_request_offers_only_once_choices_and_its_answer_is_recorded() {
        let f = fixture("perm").await;
        let chat = f.chat().await;
        f.start(&chat, false).await.unwrap();
        f.user_says(&chat, "list files").await;
        let state = f.until(&chat, |s| s.pending_permission.is_some()).await;
        let asked = state.pending_permission.unwrap();
        let offered: Vec<&str> = asked.options.iter().map(|o| o.option_id.as_str()).collect();
        assert_eq!(offered, ["once", "no"]);
        assert!(
            f.sessions
                .answer(&chat, asked.request, Some("always".into()))
                .await
                .is_err(),
            "an always choice is refused"
        );
        f.sessions
            .answer(&chat, asked.request, Some("once".into()))
            .await
            .unwrap();
        f.until(&chat, turn_done).await;
        let contents: Vec<String> = f
            .messages(&chat)
            .await
            .into_iter()
            .map(|m| m.envelope.content)
            .collect();
        let at = contents
            .iter()
            .position(|c| c == "Allowed once: Run ls")
            .unwrap_or_else(|| panic!("{contents:?}"));
        assert_eq!(contents[at + 1], "after");
        f.sessions.end(&chat).await.unwrap();
    }

    #[tokio::test]
    async fn an_unanswered_permission_times_out_as_cancelled_and_says_so() {
        let limits = AcpLimits {
            permission: Duration::from_millis(300),
            ..AcpLimits::default()
        };
        let f = fixture_with("perm", true, limits).await;
        let chat = f.chat().await;
        f.start(&chat, false).await.unwrap();
        f.user_says(&chat, "list files").await;
        f.until(&chat, turn_done).await;
        let contents: Vec<String> = f
            .messages(&chat)
            .await
            .into_iter()
            .map(|m| m.envelope.content)
            .collect();
        assert!(
            contents
                .iter()
                .any(|c| c.contains("No answer came in time")),
            "{contents:?}"
        );
        f.sessions.end(&chat).await.unwrap();
    }

    #[tokio::test]
    async fn a_cancel_stops_the_turn_marks_open_tool_calls_and_says_so() {
        let f = fixture("hold").await;
        let chat = f.chat().await;
        f.start(&chat, false).await.unwrap();
        f.user_says(&chat, "go").await;
        f.until(&chat, |s| s.turn_running).await;
        // The tool call is stored before the cancel arrives.
        for _ in 0..100 {
            if f.messages(&chat)
                .await
                .iter()
                .any(|m| m.tool_call_id.is_some())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        f.sessions.cancel(&chat).await.unwrap();
        f.until(&chat, turn_done).await;
        let messages = f.messages(&chat).await;
        let tool = messages.iter().find(|m| m.tool_call_id.is_some()).unwrap();
        assert_eq!(tool.tool_status.map(|s| s.as_str()), Some("cancelled"));
        assert_eq!(
            messages.last().unwrap().envelope.content,
            "The turn was cancelled."
        );
        f.sessions.end(&chat).await.unwrap();
    }

    #[tokio::test]
    async fn another_stop_reason_is_a_system_message() {
        let f = fixture("maxtokens").await;
        let chat = f.chat().await;
        f.start(&chat, false).await.unwrap();
        f.user_says(&chat, "go").await;
        f.until(&chat, turn_done).await;
        let last = f.messages(&chat).await.pop().unwrap();
        assert_eq!(last.role.as_str(), "system");
        assert!(
            last.envelope.content.contains("token limit"),
            "{}",
            last.envelope.content
        );
        f.sessions.end(&chat).await.unwrap();
    }

    #[tokio::test]
    async fn a_resume_reopens_by_session_id_and_writes_no_duplicates() {
        let f = fixture("ok").await;
        let chat = f.chat().await;
        let first = f.start(&chat, false).await.unwrap();
        f.user_says(&chat, "hi").await;
        f.until(&chat, turn_done).await;
        f.sessions.end(&chat).await.unwrap();
        f.until_gone(&chat).await;
        let before = f.messages(&chat).await.len();

        let again = f.start(&chat, true).await.unwrap();
        assert!(again.resumed);
        assert_eq!(again.session_id, first.session_id);
        assert_eq!(
            f.messages(&chat).await.len(),
            before,
            "a resume writes nothing"
        );
        let methods: Vec<String> = f
            .log()
            .iter()
            .filter_map(|l| l["recv"].as_str().map(str::to_string))
            .collect();
        assert!(
            methods.contains(&"session/resume".to_string()),
            "{methods:?}"
        );
        f.sessions.end(&chat).await.unwrap();
    }

    #[tokio::test]
    async fn another_session_set_leaves_a_running_sessions_login_link() {
        let f = fixture("hold").await;
        let chat = f.chat().await;
        f.start(&chat, false).await.unwrap();
        let link = f
            .dir
            .path()
            .join("homes")
            .join(&chat)
            .join(".fake/login.json");
        assert!(std::fs::symlink_metadata(&link).is_ok());
        // A database opening builds a handler, and so a session set, while
        // this session runs.
        let _other = AcpSessions::new(
            f.dir.path().join("homes"),
            Some(f.dir.path().join("person")),
        )
        .with_agents(vec![descriptor(
            &f.script,
            "hold",
            &f.dir.path().join("log"),
        )]);
        assert!(
            std::fs::symlink_metadata(&link).is_ok(),
            "a running session keeps its login link"
        );
        f.sessions.end(&chat).await.unwrap();
    }

    #[tokio::test]
    async fn the_startup_cleanup_removes_links_a_stopped_daemon_left() {
        let f = fixture("ok").await;
        let left = f.dir.path().join("homes/old-chat/.fake");
        std::fs::create_dir_all(&left).unwrap();
        std::os::unix::fs::symlink(
            f.dir.path().join("person/.fake/login.json"),
            left.join("login.json"),
        )
        .unwrap();
        f.sessions.remove_leftover_logins();
        assert!(std::fs::symlink_metadata(left.join("login.json")).is_err());
        assert!(f.dir.path().join("homes/old-chat").exists());
        assert!(f.dir.path().join("person/.fake/login.json").exists());
    }

    #[tokio::test]
    async fn a_turn_that_ends_at_once_does_not_leave_the_turn_running() {
        let f = fixture("instant").await;
        let chat = f.chat().await;
        f.start(&chat, false).await.unwrap();
        for _ in 0..40 {
            f.sessions.prompt(&chat, "hi").await.unwrap();
            f.until(&chat, turn_done).await;
            tokio::time::sleep(Duration::from_millis(2)).await;
            assert!(
                !f.sessions.watch(&chat).await.unwrap().borrow().turn_running,
                "the turn ended, so no turn runs"
            );
        }
        f.sessions.end(&chat).await.unwrap();
    }

    #[tokio::test]
    async fn a_session_the_agent_no_longer_has_is_reported_as_not_reopened() {
        let f = fixture("ok").await;
        let chat = f.chat().await;
        f.start(&chat, false).await.unwrap();
        f.sessions.end(&chat).await.unwrap();
        f.until_gone(&chat).await;
        std::fs::remove_dir_all(
            f.dir
                .path()
                .join("homes")
                .join(&chat)
                .join(".fake-sessions"),
        )
        .unwrap();
        let refused = f.start(&chat, true).await.unwrap_err();
        assert!(
            refused
                .message()
                .contains("could not reopen its session (-32603)"),
            "{}",
            refused.message()
        );
        assert!(!f.sessions.is_running(&chat).await);
    }

    #[tokio::test]
    async fn a_new_session_on_a_used_chat_replaces_its_id_and_marks_the_start() {
        let f = fixture("ok").await;
        let chat = f.chat().await;
        let first = f.start(&chat, false).await.unwrap();
        f.sessions.end(&chat).await.unwrap();
        f.until_gone(&chat).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        let second = f.start(&chat, false).await.unwrap();
        assert_ne!(second.session_id, first.session_id);
        assert_eq!(f.chat_node(&chat).await.session_id, Some(second.session_id));
        let contents: Vec<String> = f
            .messages(&chat)
            .await
            .into_iter()
            .map(|m| m.envelope.content)
            .collect();
        assert!(
            contents
                .iter()
                .any(|c| c.starts_with("A new session was started")),
            "{contents:?}"
        );
        f.sessions.end(&chat).await.unwrap();
    }

    #[tokio::test]
    async fn an_end_requested_while_the_session_opens_ends_it_once_open() {
        let f = Arc::new(fixture("slow").await);
        let chat = f.chat().await;
        let starting = {
            let (f, chat) = (Arc::clone(&f), chat.clone());
            tokio::spawn(async move { f.start(&chat, false).await })
        };
        // The chat is claimed while the agent has not answered `session/new`.
        for _ in 0..300 {
            if f.sessions.is_running(&chat).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(f.sessions.is_running(&chat).await);
        f.sessions.end(&chat).await.unwrap();
        starting.await.unwrap().unwrap();
        f.until_gone(&chat).await;
        for _ in 0..300 {
            if f.chat_node(&chat).await.session_status
                == nodespace_core::models::AiChatSessionStatus::Ended
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the chat was not set ended");
    }

    #[tokio::test]
    async fn a_second_start_for_a_running_chat_is_refused() {
        let f = fixture("ok").await;
        let chat = f.chat().await;
        f.start(&chat, false).await.unwrap();
        let again = f.start(&chat, false).await.unwrap_err();
        assert_eq!(again.code(), tonic::Code::FailedPrecondition);
        f.sessions.end(&chat).await.unwrap();
    }

    #[tokio::test]
    async fn an_agent_that_is_not_logged_in_is_not_started_and_says_how() {
        let f = fixture_with("ok", false, AcpLimits::default()).await;
        let chat = f.chat().await;
        let refused = f.start(&chat, false).await.unwrap_err();
        assert!(
            refused.message().contains("not logged in"),
            "{}",
            refused.message()
        );
        assert!(refused.message().contains("fake login"));
        assert!(f.log().is_empty(), "nothing ran");
        assert!(!f.sessions.is_running(&chat).await);
    }

    #[tokio::test]
    async fn a_chat_left_active_with_no_session_is_set_ended() {
        let f = fixture("ok").await;
        let chat = f.chat().await;
        assert_eq!(
            f.chat_node(&chat).await.session_status,
            nodespace_core::models::AiChatSessionStatus::Active
        );
        recover_ended(Arc::clone(&f.ns), Arc::clone(&f.sessions)).await;
        assert_eq!(
            f.chat_node(&chat).await.session_status,
            nodespace_core::models::AiChatSessionStatus::Ended
        );
        let _ = &f.script;
    }
}
