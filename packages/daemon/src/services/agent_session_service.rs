//! tonic `AgentSessionService` implementation backed by `PtySessionManager`.
//!
//! Each RPC adapts a proto request into the corresponding `PtySessionManager`
//! call and converts results back into proto messages. `StreamOutput` is the
//! only server-streaming RPC: it subscribes to the session's broadcast channel
//! and forwards [`OutputChunk`](crate::nodespace::OutputChunk) messages until
//! the session closes or the client disconnects.
//!
//! The handler owns `Arc` handles to the shared engine state so it stays cheap
//! to construct and clone, and so multiple concurrent RPCs see the same set of
//! sessions.

use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;

use chrono::Utc;
use nodespace_agent::agent_types::AgentType;
use nodespace_agent::pty::{PtySession, PtySessionManager, SessionLaunch, LAUNCHED_FOR_ENV_VAR};
use nodespace_core::models::{CoreNodeType, Node, NodeUpdate};
use nodespace_core::services::NodeService as CoreNodeService;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::nodespace::{
    agent_session_service_server::AgentSessionService, AgentAvailability, CheckAvailabilityRequest,
    CheckAvailabilityResponse, LaunchSessionRequest, LaunchSessionResponse, ListSessionsRequest,
    ListSessionsResponse, OutputChunk, ReportHarnessSessionRequest, ReportHarnessSessionResponse,
    ResizeRequest, ResizeResponse, SessionInfo, StreamOutputRequest, TerminateSessionRequest,
    TerminateSessionResponse, WriteInputRequest, WriteInputResponse,
};
use crate::nodespace::{
    AcpAgentAvailability, AcpPermissionOption, AcpPermissionRequest, AcpSessionAck, AcpSessionRef,
    AcpSessionState, AnswerAcpPermissionRequest, CheckAcpAgentsRequest, CheckAcpAgentsResponse,
    SendAcpPromptRequest, StartAcpSessionRequest, StartAcpSessionResponse,
};
use crate::services::acp_sessions::{AcpSessions, AcpStart, LiveState};
use crate::services::capture_service::{
    clear_session_writes, finalize_capture, CompletedSession, SessionJournal,
};

/// Where an ACP chat's session runs and what it works on.
struct AcpPlace {
    /// The software project its context names.
    project: Option<String>,
    /// The project's checkout, `None` for the chat's private folder.
    folder: Option<PathBuf>,
    /// The task it works on: the start's, else the chat's stored one.
    task: Option<Node>,
}

/// gRPC adapter that owns shared handles to the PTY engine.
#[derive(Clone)]
pub struct AgentSessionHandler {
    manager: Arc<PtySessionManager>,
    node_service: Arc<CoreNodeService>,
    /// Cancelled when the daemon stops serving. Open `StreamOutput` streams end
    /// on it: the PTY session set outlives the server's drain, and the drain
    /// waits for every open stream.
    serving_ended: CancellationToken,
    /// The running ACP sessions, shared by every database's handler.
    acp: Arc<AcpSessions>,
}

impl AgentSessionHandler {
    pub fn new(manager: Arc<PtySessionManager>, node_service: Arc<CoreNodeService>) -> Self {
        Self {
            manager,
            node_service,
            serving_ended: CancellationToken::new(),
            acp: Arc::new(AcpSessions::for_daemon()),
        }
    }

    /// Serves `acp`, the daemon's one set of ACP sessions.
    pub fn with_acp_sessions(mut self, acp: Arc<AcpSessions>) -> Self {
        self.acp = acp;
        self
    }

    /// Ends this handler's output streams when `serving_ended` is cancelled.
    pub fn with_serving_ended(mut self, serving_ended: CancellationToken) -> Self {
        self.serving_ended = serving_ended;
        self
    }

    /// Resolve which database this request targets (ADR-053) and return that
    /// database's handler. The routing contract lives in
    /// [`crate::db_routing::routed_database_services`]: a header selects a
    /// registered database, header-less requests hit the default, and with no
    /// routing middleware installed a header-less request falls back to `self`
    /// while a header-carrying one is rejected.
    ///
    /// Only [`launch_session`](Self::launch_session) routes: the `PtySessionManager`
    /// is process-global (the same `Arc` backs every database), so PTY
    /// operations (stream/write/resize/terminate/list) act on the shared session
    /// set regardless of database. Launch is the sole handler that reads the
    /// per-database node service (for the project's folder and for capture),
    /// so it follows the targeted database.
    async fn route<T>(&self, request: &Request<T>) -> Result<AgentSessionHandler, Status> {
        crate::db_routing::route_or_self(self, request, |s| &s.agent_session).await
    }

    /// The software project a task is linked to: its own, else its direct
    /// parent's. The task's own link wins, so one parent can hold sub-issues
    /// for different repositories. A plain project does not count. `None`
    /// when neither route reaches a software project.
    async fn task_software_project(&self, task: &Node) -> Result<Option<String>, Status> {
        let read_failed = |e: &dyn std::fmt::Display| {
            Status::internal(format!("reading {} failed: {e}", task.id))
        };
        if let Some(project) = self.linked_software_project(&task.id).await? {
            return Ok(Some(project));
        }
        match self
            .node_service
            .get_parent(&task.id)
            .await
            .map_err(|e| read_failed(&e))?
        {
            Some(parent) => self.linked_software_project(&parent.id).await,
            None => Ok(None),
        }
    }

    /// The software project whose `tasks` link reaches `task_id`, if any.
    async fn linked_software_project(&self, task_id: &str) -> Result<Option<String>, Status> {
        let read_failed = |e: &dyn std::fmt::Display| {
            Status::internal(format!("reading the project of {task_id} failed: {e}"))
        };
        let projects = self
            .node_service
            .get_related_nodes(task_id, "tasks", "in")
            .await
            .map_err(|e| read_failed(&e))?;
        for project in projects {
            if self
                .node_service
                .type_is_a(&project.node_type, CoreNodeType::SoftwareProject)
                .await
                .map_err(|e| read_failed(&e))?
            {
                return Ok(Some(project.id));
            }
        }
        Ok(None)
    }

    /// Where an ACP chat's session runs: the project its context names, which
    /// is the chat's ([`Self::acp_chat_project`]) else the task's software
    /// project, and the folder by the terminal chat's rules, `None` for the
    /// chat's private folder. The task is the one the start names, else the
    /// chat's stored `task` link ([`Self::acp_chat_task`]). A project or task
    /// the start names is stored on the chat once its folder is known to be
    /// usable.
    async fn acp_launch_place(
        &self,
        chat_id: &str,
        named: Option<&str>,
        given_folder: Option<&str>,
        named_task: Option<Node>,
        resume: bool,
    ) -> Result<AcpPlace, Status> {
        let project = self.acp_chat_project(chat_id, named, resume).await?;
        let task = self.acp_chat_task(chat_id, named_task, resume).await?;
        let folder = self
            .launch_folder(project.as_deref(), given_folder, task.as_ref())
            .await?;
        if let Some(named) = named {
            self.store_acp_chat_project(chat_id, named).await?;
        }
        if let Some(task) = task.as_ref() {
            self.store_acp_chat_task(chat_id, task).await?;
        }
        let project = match (project, task.as_ref()) {
            (Some(project), _) => Some(project),
            (None, Some(task)) => self.task_software_project(task).await?,
            (None, None) => None,
        };
        Ok(AcpPlace {
            project,
            folder,
            task,
        })
    }

    /// The task an ACP chat's session works on: the one the start names, else
    /// the chat's stored `task` link. A resume works on the task the session
    /// worked on, so it refuses a task other than the stored one, and any task
    /// for a chat that has none.
    async fn acp_chat_task(
        &self,
        chat_id: &str,
        named: Option<Node>,
        resume: bool,
    ) -> Result<Option<Node>, Status> {
        let stored = self
            .node_service
            .get_related_nodes(chat_id, nodespace_types::AI_CHAT_ACP_TASK, "out")
            .await
            .map_err(|e| Status::internal(format!("reading the task of {chat_id} failed: {e}")))?
            .into_iter()
            .next();
        match (named, stored) {
            (Some(named), Some(stored)) if resume && named.id != stored.id => {
                Err(Status::failed_precondition(format!(
                    "the chat's session worked on task {}: a resume works on it, so start a new session to use {}",
                    stored.id, named.id
                )))
            }
            (Some(named), None) if resume => Err(Status::failed_precondition(format!(
                "the chat's session had no task: a resume has none, so start a new session to use task {}",
                named.id
            ))),
            (Some(named), _) => Ok(Some(named)),
            (None, stored) => Ok(stored),
        }
    }

    /// Store `task` as the chat's `task` link, replacing any other, so every
    /// later start of the chat works on it.
    async fn store_acp_chat_task(&self, chat_id: &str, task: &Node) -> Result<(), Status> {
        self.node_service
            .create_relationship(
                chat_id,
                nodespace_types::AI_CHAT_ACP_TASK,
                &task.id,
                serde_json::json!({}),
            )
            .await
            .map(|_| ())
            .map_err(|e| {
                Status::internal(format!("storing the task of chat {chat_id} failed: {e}"))
            })
    }

    /// The project an ACP chat's session runs in: the one the start names,
    /// else the chat's stored `project` link. A resume runs where the session
    /// ran, so it refuses a project other than the stored one, and any
    /// project for a chat that has none.
    async fn acp_chat_project(
        &self,
        chat_id: &str,
        named: Option<&str>,
        resume: bool,
    ) -> Result<Option<String>, Status> {
        let stored = self
            .node_service
            .get_related_nodes(chat_id, nodespace_types::AI_CHAT_ACP_PROJECT, "out")
            .await
            .map_err(|e| Status::internal(format!("reading the project of {chat_id} failed: {e}")))?
            .into_iter()
            .next()
            .map(|project| project.id);
        match (named, stored) {
            (Some(named), Some(stored)) if resume && named != stored => {
                Err(Status::failed_precondition(format!(
                    "the chat's session ran in project {stored}: a resume runs there, so start a new session to use {named}"
                )))
            }
            (Some(named), None) if resume => Err(Status::failed_precondition(format!(
                "the chat's session ran in its private folder: a resume runs there, so start a new session to use project {named}"
            ))),
            (Some(named), _) => Ok(Some(named.to_string())),
            (None, stored) => Ok(stored),
        }
    }

    /// Store `project_id` as the chat's `project` link, replacing any other,
    /// so every later start of the chat runs in it.
    async fn store_acp_chat_project(&self, chat_id: &str, project_id: &str) -> Result<(), Status> {
        self.node_service
            .create_relationship(
                chat_id,
                nodespace_types::AI_CHAT_ACP_PROJECT,
                project_id,
                serde_json::json!({}),
            )
            .await
            .map(|_| ())
            .map_err(|e| {
                Status::internal(format!("storing the project of chat {chat_id} failed: {e}"))
            })
    }

    /// The folder a launch runs in. A named project decides it. With only a
    /// task, the folder is that of the task's software project (its own, else
    /// its parent's); a plain task with none runs in the session's private
    /// folder, and an issue with none is refused, naming the missing link.
    async fn launch_folder(
        &self,
        project_id: Option<&str>,
        given_folder: Option<&str>,
        task: Option<&Node>,
    ) -> Result<Option<PathBuf>, Status> {
        if let Some(project_id) = project_id {
            return self
                .project_folder(project_id, given_folder)
                .await
                .map(Some);
        }
        let Some(task) = task else {
            if given_folder.is_some() {
                return Err(Status::invalid_argument(
                    "a project folder was named without a project or a task",
                ));
            }
            return Ok(None);
        };
        if let Some(project_id) = self.task_software_project(task).await? {
            return self
                .project_folder(&project_id, given_folder)
                .await
                .map(Some);
        }
        if given_folder.is_some() {
            return Err(Status::invalid_argument(
                "a project folder was named, but the task is linked to no software project (its own or its parent's): name the project with --project",
            ));
        }
        let is_issue = self
            .node_service
            .type_is_a(&task.node_type, CoreNodeType::Issue)
            .await
            .map_err(|e| Status::internal(format!("reading {} failed: {e}", task.id)))?;
        if is_issue {
            return Err(Status::failed_precondition(format!(
                "issue '{}' is not linked to a software project, and neither is its parent task: \
                 link the issue (or its parent task) to a software project (the link syncs to your \
                 other devices), or name one with --project",
                task.content
            )));
        }
        Ok(None)
    }

    /// The folder a session launched for `project_id` runs in: the software
    /// project's `checkout_path`, its folder on this machine (ADR-093 §8).
    /// Only a software project has one (ADR-098): a plain project is refused.
    ///
    /// `given` is the folder the launch names, for a project that has none
    /// yet or whose folder is being changed. It is checked and then stored on
    /// the project, so the next launch needs no folder named.
    async fn project_folder(
        &self,
        project_id: &str,
        given: Option<&str>,
    ) -> Result<PathBuf, Status> {
        let project = self
            .node_service
            .get_node(project_id)
            .await
            .map_err(|e| Status::internal(format!("reading project {project_id} failed: {e}")))?
            .ok_or_else(|| Status::not_found(format!("project not found: {project_id}")))?;
        let is_software_project = self
            .node_service
            .type_is_a(&project.node_type, CoreNodeType::SoftwareProject)
            .await
            .map_err(|e| Status::internal(format!("reading project {project_id} failed: {e}")))?;
        if !is_software_project {
            return Err(Status::invalid_argument(format!(
                "{project_id} is {}, not a software project: only a software project has a folder a session runs in",
                nodespace_core::utils::with_indefinite_article(&project.node_type)
            )));
        }

        let stored = project
            .properties
            .get(CoreNodeType::SoftwareProject.as_str())
            .and_then(|bucket| bucket.get("checkout_path"))
            .and_then(|value| value.as_str())
            .filter(|path| !path.is_empty());

        let Some(given) = given else {
            let stored = stored.ok_or_else(|| {
                Status::failed_precondition(format!(
                    "project '{}' ({project_id}) has no folder on this machine: launch once with `--project {project_id} --folder <path>` to name its checkout folder, and it is remembered on this machine",
                    project.content
                ))
            })?;
            // The stored value can be written by any update of the project,
            // so it gets the checks a named folder gets.
            return checked_folder(stored).map_err(|problem| {
                Status::failed_precondition(format!(
                    "the folder of project '{}' ({project_id}) cannot be used: {problem}. Name its checkout folder again with `--project {project_id} --folder <path>`",
                    project.content
                ))
            });
        };

        let folder = checked_folder(given).map_err(Status::invalid_argument)?;
        if stored != Some(given) {
            // The generic update, which stores the field in the bucket of
            // the schema that declares it for any type that extends
            // `software-project`.
            self.node_service
                .update_node(
                    project_id,
                    project.version,
                    NodeUpdate::default()
                        .with_properties(serde_json::json!({ "checkout_path": given })),
                )
                .await
                .map_err(|e| match e {
                    // The project changed between the read and the write.
                    nodespace_core::services::NodeServiceError::VersionConflict { .. } => {
                        Status::aborted(format!(
                            "project {project_id} changed while its folder was being stored: launch again"
                        ))
                    }
                    other => Status::internal(format!(
                        "storing the folder of project {project_id} failed: {other}"
                    )),
                })?;
        }
        Ok(folder)
    }
}

/// A project's folder as a path a session can run in: absolute, and an
/// existing directory on this machine. The error says which it is not.
fn checked_folder(folder: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(folder);
    if !path.is_absolute() {
        return Err(format!(
            "a project's folder is an absolute path, got: {folder}"
        ));
    }
    if !path.is_dir() {
        return Err(format!("not a directory on this machine: {folder}"));
    }
    Ok(path)
}

#[tonic::async_trait]
impl AgentSessionService for AgentSessionHandler {
    async fn launch_session(
        &self,
        request: Request<LaunchSessionRequest>,
    ) -> Result<Response<LaunchSessionResponse>, Status> {
        let this = self.route(&request).await?;
        let database_id = crate::db_routing::routed_database_id(&request).await?;
        let req = request.into_inner();

        let agent_type = parse_agent_type(&req.agent_type).map_err(Status::invalid_argument)?;

        // Defense-in-depth: reject the launch if the agent is not ready.
        // The UI calls CheckAgentAvailability before showing the Launch button,
        // but the RPC guard ensures the daemon never spawns a doomed process
        // even if the UI check is skipped or stale.
        //
        // Building the search path spawns /usr/libexec/path_helper via
        // std::process::Command on macOS — a blocking call that must not run
        // on a Tokio executor thread.
        let manager = this.manager.clone();
        // The path the agent is found ready on is the one it is launched
        // with: built once, used for both.
        let (availability, search_path) = tokio::task::spawn_blocking(move || {
            let (agents, path) = manager.detect_agents_with_path();
            (
                agents.into_iter().find(|a| a.agent_type == agent_type),
                path,
            )
        })
        .await
        .map_err(|e| Status::internal(format!("agent detection task panicked: {e}")))?;
        if let Some(av) = availability {
            if !av.binary_found || !av.auth_found {
                let reason = match (av.binary_found, av.auth_found) {
                    (false, false) => format!(
                        "agent '{}' is not ready: binary '{}' not found and auth not configured",
                        req.agent_type, av.binary
                    ),
                    (false, _) => format!(
                        "agent '{}' is not ready: binary '{}' not found on PATH{}",
                        req.agent_type,
                        av.binary,
                        av.install_hint
                            .map(|h| format!(" — {h}"))
                            .unwrap_or_default()
                    ),
                    (_, false) => format!(
                        "agent '{}' is not ready: auth credential not configured",
                        req.agent_type
                    ),
                    _ => unreachable!(),
                };
                return Err(Status::failed_precondition(reason));
            }
        }

        // Everything the launch names is checked before the project's folder
        // is stored: a refused launch changes nothing.
        // A folder names the project's checkout: the named project's, or the
        // one the task resolves to. `launch_folder` refuses one with neither.
        let task = match req.task_id.as_deref() {
            Some(task_id) => Some(
                this.node_service
                    .get_node(task_id)
                    .await
                    .map_err(|e| Status::internal(format!("reading {task_id} failed: {e}")))?
                    .ok_or_else(|| Status::not_found(format!("node not found: {task_id}")))?,
            ),
            None => None,
        };
        let working_dir = this
            .launch_folder(
                req.project_id.as_deref(),
                req.project_folder.as_deref(),
                task.as_ref(),
            )
            .await?;
        // Beside the daemon's other state, so it follows NODESPACE_HOME.
        let session_folders = crate::nodespace_dir()
            .map_err(|e| Status::internal(format!("resolving the NodeSpace home failed: {e}")))?
            .join("agent-sessions");

        let launch = SessionLaunch {
            agent_type,
            initial_prompt: req.prompt,
            session_folders: Some(session_folders),
            env: session_environment(
                database_id.clone(),
                this.manager.daemon_socket(),
                req.task_id.as_deref().or(req.node_id.as_deref()),
            ),
            node_id: req.node_id,
            working_dir,
        };
        // The name the chat has now: the session's terminal title renames it
        // at the end only if nobody has renamed it by then.
        let name_at_launch = match launch.node_id.as_deref() {
            Some(node_id) => this
                .node_service
                .get_node(node_id)
                .await
                .ok()
                .flatten()
                .map(|node| node.content),
            None => None,
        };
        let id = this
            .manager
            .launch(launch, search_path)
            .await
            .map_err(|e| Status::internal(format!("launch session failed: {e}")))?;

        // A new session on a chat starts a new list of what it wrote.
        if let Some(chat_id) = this.manager.get(&id).await.and_then(|s| s.node_id.clone()) {
            if let Err(error) = clear_session_writes(&this.node_service, &chat_id).await {
                tracing::warn!(
                    node_id = %chat_id,
                    error = %error,
                    "launch: failed to remove the chat's previous list of written nodes (non-fatal)"
                );
            }
        }

        // Pin the session via one lookup so (a) `started_at` comes from the
        // authoritative PtySession value (matching what ListSessions reports)
        // and (b) the optional initial resize cannot race the auto-prune
        // watcher into a spurious NotFound for a session we just created.
        // `unwrap_or` fallback covers the vanishingly unlikely case where the
        // spawned child has already exited and the auto-prune watcher has
        // already removed the entry.
        let session = this.manager.get(&id).await;
        let created_at = session
            .as_ref()
            .map(|s| s.started_at.timestamp())
            .unwrap_or_else(current_unix_secs);
        let working_dir = session
            .as_ref()
            .map(|s| s.working_dir.to_string_lossy().into_owned())
            .unwrap_or_default();

        // Apply requested dimensions when the caller passed non-zero values.
        // Zero on either axis means "keep the engine default" (80x24);
        // ResizeTerminal, in contrast, rejects zero outright — see its proto
        // comment.
        //
        // If the auto-prune race removed the entry between launch() and get()
        // above, the resize is silently skipped — the response is still Ok
        // because the launch itself succeeded; the next RPC against this id
        // will naturally return NotFound. Log at warn so the dropped resize is
        // visible in server-side traces.
        if req.cols != 0 && req.rows != 0 {
            match session {
                Some(session) => resize_session(&session, req.cols, req.rows).await?,
                None => tracing::warn!(
                    session_id = %id,
                    cols = req.cols,
                    rows = req.rows,
                    "LaunchSession: session auto-pruned before initial resize could apply"
                ),
            }
        }

        // Spawn a task that waits for the session to exit, then marks the
        // session's `ai-chat-pty` node ended and, if capture is enabled, saves
        // what the session left behind. This runs after the launch response is
        // returned — it does not block session start.
        //
        // The node already exists (created up front, ADR-088); the session
        // carries its id, so that node is written rather than a new one minted.
        //
        // The capture setting is read once here, from the session's database at
        // launch time, so finalize_capture doesn't re-read it on every session
        // end. Sessions started before the handler initializes are not covered
        // (no manager.get hit).
        if let Some(ref session) = this.manager.get(&id).await {
            let session = session.clone();
            let node_service = this.node_service.clone();
            let journal =
                crate::services::session_journal::journals_dir().map(|dir| SessionJournal {
                    dir,
                    database: database_id.clone().unwrap_or_default(),
                });

            tokio::spawn(async move {
                let save_transcript = match node_service.database_settings().await {
                    Ok((settings, _)) => settings.capture_enabled,
                    Err(e) => {
                        tracing::warn!(error = %e, "capture: failed to read the database's settings, saving no session content");
                        false
                    }
                };

                // Wait for the child process to exit.
                let mut exit_rx = session.subscribe_exit();
                let exit_status = loop {
                    if let Some(status) = *exit_rx.borrow() {
                        break status;
                    }
                    if exit_rx.changed().await.is_err() {
                        // Sender dropped — session already gone.
                        return;
                    }
                };

                let capture = session.snapshot_capture().await;
                let completed = CompletedSession {
                    id: session.id,
                    node_id: session.node_id.clone(),
                    ended_at: Utc::now(),
                    exit_status,
                    harness_session_id: session.harness_session_id(),
                    name_at_launch,
                    journal,
                };
                drop(session);

                if let Err(e) =
                    finalize_capture(&completed, &capture, &node_service, save_transcript).await
                {
                    tracing::warn!(
                        session_id = %completed.id,
                        error = %e,
                        "failed to record the session's end on its node (non-fatal)"
                    );
                }
            });
        }

        Ok(Response::new(LaunchSessionResponse {
            session_id: id.to_string(),
            created_at,
            working_dir,
        }))
    }

    async fn report_harness_session(
        &self,
        request: Request<ReportHarnessSessionRequest>,
    ) -> Result<Response<ReportHarnessSessionResponse>, Status> {
        let req = request.into_inner();
        let id = parse_session_id(&req.session_id).map_err(Status::invalid_argument)?;
        let harness_session_id = req.harness_session_id.trim();
        if harness_session_id.is_empty() {
            return Err(Status::invalid_argument("harness_session_id is empty"));
        }
        let session = self
            .manager
            .get(&id)
            .await
            .ok_or_else(|| Status::not_found(format!("session not found: {id}")))?;

        session.report_harness_session_id(harness_session_id.to_string());

        Ok(Response::new(ReportHarnessSessionResponse {
            node_id: session.node_id.clone(),
        }))
    }

    async fn start_acp_session(
        &self,
        request: Request<StartAcpSessionRequest>,
    ) -> Result<Response<StartAcpSessionResponse>, Status> {
        let this = self.route(&request).await?;
        let database_id = crate::db_routing::routed_database_id(&request).await?;
        let req = request.into_inner();
        let task = match req.task_id.as_deref() {
            Some(task_id) => Some(
                this.node_service
                    .get_node(task_id)
                    .await
                    .map_err(|e| Status::internal(format!("reading {task_id} failed: {e}")))?
                    .ok_or_else(|| Status::not_found(format!("node not found: {task_id}")))?,
            ),
            None => None,
        };
        let AcpPlace {
            project: project_id,
            folder: project_folder,
            task,
        } = this
            .acp_launch_place(
                &req.node_id,
                req.project_id.as_deref(),
                req.project_folder.as_deref(),
                task,
                req.resume,
            )
            .await?;
        // The terminal chat's rules: the project's checkout, else a private
        // folder, here one per chat so a reopened session runs where it ran.
        let working_dir = match project_folder {
            Some(folder) => folder,
            None => {
                let folder = crate::nodespace_dir()
                    .map_err(|e| {
                        Status::internal(format!("resolving the NodeSpace home failed: {e}"))
                    })?
                    .join("agent-sessions")
                    .join(acp_folder_name(&req.node_id).map_err(Status::invalid_argument)?);
                std::fs::create_dir_all(&folder).map_err(|e| {
                    Status::internal(format!("the session folder could not be made: {e}"))
                })?;
                folder
            }
        };
        let title_of = |id: &str| {
            let node_service = this.node_service.clone();
            let id = id.to_string();
            async move {
                node_service
                    .get_node(&id)
                    .await
                    .ok()
                    .flatten()
                    .map(|n| (id, n.content))
            }
        };
        let scope = nodespace_agent::acp::context::SessionScope {
            project: match &project_id {
                Some(id) => title_of(id).await,
                None => None,
            },
            task: task.as_ref().map(|t| (t.id.clone(), t.content.clone())),
        };
        let manager = this.manager.clone();
        let search_path = tokio::task::spawn_blocking(move || manager.agent_search_path())
            .await
            .map_err(|e| Status::internal(format!("agent detection task panicked: {e}")))?;
        let started = this
            .acp
            .start(
                &this.node_service,
                AcpStart {
                    node_id: req.node_id.clone(),
                    resume: req.resume,
                    working_dir,
                    launch_env: session_environment(
                        database_id,
                        this.manager.daemon_socket(),
                        task.as_ref()
                            .map(|t| t.id.as_str())
                            .or(Some(req.node_id.as_str())),
                    ),
                    scope,
                    search_path,
                },
            )
            .await?;
        Ok(Response::new(StartAcpSessionResponse {
            session_id: started.session_id,
            working_dir: started.working_dir.to_string_lossy().into_owned(),
            resumed: started.resumed,
        }))
    }

    async fn send_acp_prompt(
        &self,
        request: Request<SendAcpPromptRequest>,
    ) -> Result<Response<AcpSessionAck>, Status> {
        let req = request.into_inner();
        self.acp.prompt(&req.node_id, &req.text).await?;
        Ok(Response::new(AcpSessionAck {}))
    }

    async fn cancel_acp_turn(
        &self,
        request: Request<AcpSessionRef>,
    ) -> Result<Response<AcpSessionAck>, Status> {
        self.acp.cancel(&request.into_inner().node_id).await?;
        Ok(Response::new(AcpSessionAck {}))
    }

    async fn answer_acp_permission(
        &self,
        request: Request<AnswerAcpPermissionRequest>,
    ) -> Result<Response<AcpSessionAck>, Status> {
        let req = request.into_inner();
        self.acp
            .answer(&req.node_id, req.request_id, req.option_id)
            .await?;
        Ok(Response::new(AcpSessionAck {}))
    }

    async fn end_acp_session(
        &self,
        request: Request<AcpSessionRef>,
    ) -> Result<Response<AcpSessionAck>, Status> {
        self.acp.end(&request.into_inner().node_id).await?;
        Ok(Response::new(AcpSessionAck {}))
    }

    type StreamAcpSessionStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<AcpSessionState, Status>> + Send + 'static>>;

    async fn stream_acp_session(
        &self,
        request: Request<AcpSessionRef>,
    ) -> Result<Response<Self::StreamAcpSessionStream>, Status> {
        let node_id = request.into_inner().node_id;
        let Some(mut rx) = self.acp.watch(&node_id).await else {
            let ended = acp_state(&LiveState::default());
            return Ok(Response::new(Box::pin(tokio_stream::once(Ok(ended)))));
        };
        let serving_ended = self.serving_ended.clone();
        let stream = async_stream::stream! {
            loop {
                let state = rx.borrow_and_update().clone();
                let running = state.running;
                yield Ok(acp_state(&state));
                if !running {
                    break;
                }
                tokio::select! {
                    changed = rx.changed() => if changed.is_err() {
                        yield Ok(acp_state(&LiveState::default()));
                        break;
                    },
                    _ = serving_ended.cancelled() => break,
                }
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    async fn check_acp_agents(
        &self,
        _request: Request<CheckAcpAgentsRequest>,
    ) -> Result<Response<CheckAcpAgentsResponse>, Status> {
        let manager = self.manager.clone();
        let search_path = tokio::task::spawn_blocking(move || manager.agent_search_path())
            .await
            .map_err(|e| Status::internal(format!("agent detection task panicked: {e}")))?;
        let home = self.acp.person_home().unwrap_or_default();
        let agents = self
            .acp
            .agents()
            .iter()
            .cloned()
            .map(|agent| {
                let availability = agent.availability(&search_path, &home);
                AcpAgentAvailability {
                    not_ready: agent.not_ready(&availability),
                    agent: agent.id,
                    name: agent.name,
                    program_found: availability.program.is_some(),
                    login_found: availability.login_found,
                }
            })
            .collect();
        Ok(Response::new(CheckAcpAgentsResponse { agents }))
    }

    type StreamOutputStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<OutputChunk, Status>> + Send + 'static>>;

    async fn stream_output(
        &self,
        request: Request<StreamOutputRequest>,
    ) -> Result<Response<Self::StreamOutputStream>, Status> {
        let id =
            parse_session_id(&request.into_inner().session_id).map_err(Status::invalid_argument)?;
        let session = self
            .manager
            .get(&id)
            .await
            .ok_or_else(|| Status::not_found(format!("session not found: {id}")))?;

        let mut rx = session.subscribe_output();

        let serving_ended = self.serving_ended.clone();
        let stream = async_stream::stream! {
            loop {
                let received = tokio::select! {
                    received = rx.recv() => received,
                    _ = serving_ended.cancelled() => break,
                };
                match received {
                    Ok(chunk) => {
                        let timestamp_ms = chunk.timestamp.timestamp_millis();
                        yield Ok(OutputChunk {
                            data: chunk.data,
                            timestamp_ms,
                            dropped_chunks: 0,
                        });
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        // Client (or this handler) fell behind the broadcast
                        // buffer. Keep draining rather than tearing the
                        // stream down — losing a render frame is preferable
                        // to losing the whole session view — but tell the
                        // client about the gap with a loss-marker chunk so it
                        // can show that output was truncated.
                        debug_assert!(skipped > 0, "RecvError::Lagged with zero skipped chunks");
                        tracing::warn!(
                            session_id = %id,
                            skipped,
                            "StreamOutput subscriber lagged; some chunks dropped"
                        );
                        yield Ok(OutputChunk {
                            data: Vec::new(),
                            timestamp_ms: Utc::now().timestamp_millis(),
                            dropped_chunks: skipped,
                        });
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        };

        Ok(Response::new(Box::pin(stream)))
    }

    async fn write_input(
        &self,
        request: Request<WriteInputRequest>,
    ) -> Result<Response<WriteInputResponse>, Status> {
        let req = request.into_inner();
        let id = parse_session_id(&req.session_id).map_err(Status::invalid_argument)?;
        let session = self
            .manager
            .get(&id)
            .await
            .ok_or_else(|| Status::not_found(format!("session not found: {id}")))?;

        let len = req.data.len();
        session
            .write_input(&req.data)
            .await
            .map_err(|e| Status::internal(format!("write_input failed: {e}")))?;

        // PtySession::write_input writes the entire buffer atomically and
        // flushes, so on success bytes_written always equals the input length.
        // The proto field is int64 (widened from int32 during review)
        // so a 64-bit `usize` cannot truncate — fits the full `data.len()`
        // range on every realistic platform.
        Ok(Response::new(WriteInputResponse {
            bytes_written: len as i64,
        }))
    }

    async fn resize_terminal(
        &self,
        request: Request<ResizeRequest>,
    ) -> Result<Response<ResizeResponse>, Status> {
        let req = request.into_inner();
        let id = parse_session_id(&req.session_id).map_err(Status::invalid_argument)?;

        // Unlike LaunchSession, ResizeTerminal has no "0 means default"
        // semantic. Reject zero at the API boundary so the underlying
        // portable_pty call never sees PtySize { rows: 0, cols: 0, .. }
        // (which is platform-dependent and reliably surprising).
        if req.cols == 0 || req.rows == 0 {
            return Err(Status::invalid_argument(format!(
                "ResizeTerminal requires non-zero dimensions; got cols={}, rows={}",
                req.cols, req.rows
            )));
        }

        let session = self
            .manager
            .get(&id)
            .await
            .ok_or_else(|| Status::not_found(format!("session not found: {id}")))?;
        resize_session(&session, req.cols, req.rows).await?;
        Ok(Response::new(ResizeResponse {}))
    }

    async fn terminate_session(
        &self,
        request: Request<TerminateSessionRequest>,
    ) -> Result<Response<TerminateSessionResponse>, Status> {
        let req = request.into_inner();
        let id = parse_session_id(&req.session_id).map_err(Status::invalid_argument)?;

        let was_running = self
            .manager
            .terminate(&id)
            .await
            .map_err(|e| Status::internal(format!("terminate failed: {e}")))?;

        Ok(Response::new(TerminateSessionResponse {
            session_id: id.to_string(),
            was_running,
        }))
    }

    async fn list_sessions(
        &self,
        _request: Request<ListSessionsRequest>,
    ) -> Result<Response<ListSessionsResponse>, Status> {
        let metas = self.manager.list().await;
        let sessions: Vec<SessionInfo> = metas
            .into_iter()
            .map(|m| SessionInfo {
                session_id: m.id.to_string(),
                agent_type: agent_type_to_string(m.agent_type),
                started_at: m.started_at.timestamp(),
                node_id: m.node_id,
            })
            .collect();

        // Saturating cast: the manager's HashMap is `usize`-keyed, but `u32`
        // (~4.2B) is well above any realistic session count for a single
        // daemon. Saturating instead of wrapping keeps the count monotonic
        // for clients that compare snapshots.
        let count = u32::try_from(sessions.len()).unwrap_or(u32::MAX);
        Ok(Response::new(ListSessionsResponse { sessions, count }))
    }

    async fn check_agent_availability(
        &self,
        _request: Request<CheckAvailabilityRequest>,
    ) -> Result<Response<CheckAvailabilityResponse>, Status> {
        // Building the search path spawns /usr/libexec/path_helper via
        // std::process::Command on macOS — a blocking call that must not run
        // on a Tokio executor thread.
        let manager = self.manager.clone();
        let results = tokio::task::spawn_blocking(move || manager.detect_agents())
            .await
            .map_err(|e| Status::internal(format!("agent detection task panicked: {e}")))?;
        let agents: Vec<AgentAvailability> = results
            .into_iter()
            .map(|av| AgentAvailability {
                agent_type: agent_type_to_string(av.agent_type),
                binary: av.binary.to_string(),
                binary_found: av.binary_found,
                auth_found: av.auth_found,
                binary_path: av.binary_path.map(|p| p.to_string_lossy().into_owned()),
                install_hint: av.install_hint.map(str::to_string),
            })
            .collect();
        Ok(Response::new(CheckAvailabilityResponse { agents }))
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------
//
// The parsers below return `Result<T, String>` rather than `Result<T, Status>`
// so the small-Ok variants don't trip `clippy::result_large_err` (tonic::Status
// is ~176 bytes and dwarfs `Uuid` / `AgentType`). Call sites map the string
// into the appropriate gRPC status code in one line, keeping the parser logic
// status-agnostic and trivially unit-testable.

fn parse_session_id(raw: &str) -> Result<Uuid, String> {
    Uuid::from_str(raw).map_err(|e| format!("invalid session_id '{raw}': {e}"))
}

/// Convert the proto's `agent_type` string into the [`AgentType`] it names.
/// The only accepted form is the agent's id ([`AgentType::id`]).
fn parse_agent_type(raw: &str) -> Result<AgentType, String> {
    AgentType::from_id(raw).ok_or_else(|| {
        format!(
            "unknown agent_type '{raw}'; expected one of: {}",
            AgentType::ALL.map(AgentType::id).join(", ")
        )
    })
}

fn agent_type_to_string(agent_type: AgentType) -> String {
    agent_type.id().to_string()
}

/// What NodeSpace sets in a launched session's environment, on top of the
/// allowlist the PTY engine forwards: the database the session was launched
/// from and the socket of the daemon that launched it, so a `nodespace`
/// command inside reaches both, and what the session was launched for.
///
/// A value that is not known is left out, never set empty: the CLI reads an
/// absent variable as "the default".
pub(crate) fn session_environment(
    database_id: Option<String>,
    daemon_socket: Option<&std::path::Path>,
    launched_for: Option<&str>,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    if let Some(database_id) = database_id {
        env.push((nodespace_proto::DATABASE_ENV_VAR.to_string(), database_id));
    }
    if let Some(socket) = daemon_socket {
        env.push((
            nodespace_proto::socket::SOCKET_ENV_VAR.to_string(),
            socket.to_string_lossy().into_owned(),
        ));
    }
    if let Some(launched_for) = launched_for {
        env.push((LAUNCHED_FOR_ENV_VAR.to_string(), launched_for.to_string()));
    }
    env
}

/// The private folder of the ACP chat `node_id`: its id, which must be a
/// plain name.
fn acp_folder_name(node_id: &str) -> Result<String, String> {
    let plain = !node_id.is_empty()
        && node_id.len() <= 64
        && node_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if plain {
        Ok(format!("acp-{node_id}"))
    } else {
        Err(format!("not a node id: {node_id}"))
    }
}

/// A session's live state as the stream sends it.
fn acp_state(state: &LiveState) -> AcpSessionState {
    use nodespace_agent::acp::{PermissionOptionKind, ToolKind};
    let kind = |kind: ToolKind| {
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
        .to_string()
    };
    AcpSessionState {
        running: state.running,
        turn_running: state.turn_running,
        pending_permission: state
            .pending_permission
            .as_ref()
            .map(|p| AcpPermissionRequest {
                request_id: p.request,
                tool_call_id: p.tool_call_id.clone(),
                tool_title: p.title.clone(),
                tool_kind: kind(p.kind),
                options: p
                    .options
                    .iter()
                    .map(|o| AcpPermissionOption {
                        option_id: o.option_id.clone(),
                        name: o.name.clone(),
                        kind: match o.kind {
                            PermissionOptionKind::AllowOnce => "allow_once",
                            PermissionOptionKind::RejectOnce => "reject_once",
                        }
                        .to_string(),
                    })
                    .collect(),
            }),
        usage_used: state.usage.map(|(used, _)| used),
        usage_size: state.usage.map(|(_, size)| size),
        error: state.error.clone(),
    }
}

/// Apply a resize to an already-located [`PtySession`].
///
/// Takes an `&Arc<PtySession>` rather than a session id so callers that
/// already hold the session (e.g. `launch_session` after its initial
/// lookup) don't take the manager's lock a second time. The `Arc` also
/// guarantees the underlying session can't be auto-pruned between this
/// call and the actual resize — eliminating a small race that would
/// otherwise return `NotFound` for a session we just created.
async fn resize_session(session: &Arc<PtySession>, cols: u32, rows: u32) -> Result<(), Status> {
    let cols = u16::try_from(cols)
        .map_err(|_| Status::invalid_argument(format!("cols {cols} exceeds u16 range")))?;
    let rows = u16::try_from(rows)
        .map_err(|_| Status::invalid_argument(format!("rows {rows} exceeds u16 range")))?;

    session
        .resize(cols, rows)
        .await
        .map_err(|e| Status::internal(format!("resize failed: {e}")))
}

fn current_unix_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_agent_type_accepts_kebab_case() {
        assert_eq!(
            parse_agent_type("claude-code").unwrap(),
            AgentType::ClaudeCode
        );
        assert_eq!(parse_agent_type("codex").unwrap(), AgentType::Codex);
        assert_eq!(
            parse_agent_type("antigravity").unwrap(),
            AgentType::Antigravity
        );
        assert_eq!(parse_agent_type("pi").unwrap(), AgentType::Pi);
        assert_eq!(parse_agent_type("opencode").unwrap(), AgentType::OpenCode);
    }

    #[test]
    fn parse_agent_type_rejects_snake_case() {
        // Snake-case is the proto-comment form from the original spec
        // but was dropped in review per the no-backward-
        // compat directive. Pin the rejection so a future refactor can't
        // silently restore the dual-accept path.
        for snake in ["claude_code", "antigravity_cli", "open_code"] {
            assert!(
                parse_agent_type(snake).is_err(),
                "snake_case agent_type '{snake}' must be rejected"
            );
        }
    }

    #[test]
    fn parse_agent_type_rejects_unknown() {
        let err = parse_agent_type("not-a-real-agent").unwrap_err();
        assert!(
            err.contains("not-a-real-agent"),
            "error should echo offending input: {err}"
        );
    }

    #[test]
    fn agent_type_round_trips_through_string() {
        for t in [
            AgentType::ClaudeCode,
            AgentType::Codex,
            AgentType::Antigravity,
            AgentType::Pi,
            AgentType::OpenCode,
        ] {
            let s = agent_type_to_string(t);
            assert_eq!(parse_agent_type(&s).unwrap(), t);
        }
    }

    #[test]
    fn parse_session_id_rejects_garbage() {
        let err = parse_session_id("not-a-uuid").unwrap_err();
        assert!(
            err.contains("not-a-uuid"),
            "error should echo offending input: {err}"
        );
    }

    // -- the folder a launch for a task runs in --------------------------------

    use nodespace_core::SqliteStore;
    use serde_json::json;
    use tempfile::TempDir;

    struct Fixture {
        handler: AgentSessionHandler,
        manager: Arc<PtySessionManager>,
        service: Arc<CoreNodeService>,
        _tmp: TempDir,
    }

    impl Fixture {
        async fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            let mut store = Arc::new(SqliteStore::new(tmp.path().join("db")).await.unwrap());
            let service = Arc::new(CoreNodeService::new(&mut store).await.unwrap());
            let manager = Arc::new(PtySessionManager::new());
            let handler = AgentSessionHandler::new(manager.clone(), service.clone());
            Self {
                handler,
                manager,
                service,
                _tmp: tmp,
            }
        }

        async fn node(
            &self,
            node_type: &str,
            content: &str,
            properties: serde_json::Value,
        ) -> Node {
            let id = self
                .service
                .create_node(Node::new(
                    node_type.to_string(),
                    content.to_string(),
                    properties,
                ))
                .await
                .unwrap();
            self.service.get_node(&id).await.unwrap().unwrap()
        }

        async fn link(&self, source: &Node, name: &str, target: &Node) {
            self.service
                .create_relationship(&source.id, name, &target.id, json!({}))
                .await
                .unwrap();
        }

        /// A software project whose checkout folder is a new directory, and
        /// that folder.
        async fn software_project(&self, name: &str) -> (Node, PathBuf) {
            let folder = self._tmp.path().join(name);
            std::fs::create_dir(&folder).unwrap();
            let project = self
                .node(
                    "software-project",
                    name,
                    json!({ "checkout_path": folder.to_string_lossy() }),
                )
                .await;
            (project, folder)
        }

        /// A software project with no folder on this machine.
        async fn software_project_without_folder(&self, name: &str) -> Node {
            self.node("software-project", name, json!({})).await
        }

        /// Make a `codex` binary that waits, the only agent a launch can use
        /// here, and the only place the manager looks for one. The session's
        /// `PATH` is that folder alone, so `sleep` is named by its full path.
        #[cfg(unix)]
        fn ready_agent(&self) {
            use std::os::unix::fs::PermissionsExt;
            let bin = self._tmp.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            let codex = bin.join("codex");
            std::fs::write(&codex, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
            std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
            self.manager.set_agent_search_path(bin.into_os_string());
        }

        async fn launch(
            &self,
            project: Option<&Node>,
            folder: Option<&str>,
            task: Option<&Node>,
        ) -> Result<LaunchSessionResponse, Status> {
            self.handler
                .launch_session(Request::new(LaunchSessionRequest {
                    agent_type: "codex".to_string(),
                    project_id: project.map(|p| p.id.clone()),
                    project_folder: folder.map(str::to_string),
                    task_id: task.map(|t| t.id.clone()),
                    ..Default::default()
                }))
                .await
                .map(Response::into_inner)
        }

        async fn folder_for(&self, task: &Node) -> Result<Option<PathBuf>, Status> {
            self.handler.launch_folder(None, None, Some(task)).await
        }
    }

    #[tokio::test]
    async fn a_task_launch_runs_in_its_own_software_project() {
        let f = Fixture::new().await;
        let (project, folder) = f.software_project("repo-a").await;
        let issue = f.node("issue", "Fix it", json!({})).await;
        f.link(&project, "tasks", &issue).await;
        assert_eq!(f.folder_for(&issue).await.unwrap(), Some(folder));
    }

    #[tokio::test]
    async fn a_task_launch_falls_back_to_its_parents_software_project() {
        let f = Fixture::new().await;
        let (project, folder) = f.software_project("repo-a").await;
        let parent = f.node("task", "Parent", json!({})).await;
        f.link(&project, "tasks", &parent).await;
        let issue = f.node("issue", "Fix it", json!({})).await;
        f.link(&parent, "has_child", &issue).await;
        assert_eq!(f.folder_for(&issue).await.unwrap(), Some(folder));
    }

    #[tokio::test]
    async fn the_tasks_own_project_wins_over_its_parents() {
        let f = Fixture::new().await;
        let (parent_project, _) = f.software_project("repo-parent").await;
        let (own_project, own_folder) = f.software_project("repo-own").await;
        let parent = f.node("task", "Parent", json!({})).await;
        f.link(&parent_project, "tasks", &parent).await;
        let issue = f.node("issue", "Fix it", json!({})).await;
        f.link(&parent, "has_child", &issue).await;
        f.link(&own_project, "tasks", &issue).await;
        assert_eq!(f.folder_for(&issue).await.unwrap(), Some(own_folder));
    }

    #[tokio::test]
    async fn a_named_project_still_decides_the_folder() {
        let f = Fixture::new().await;
        let (task_project, _) = f.software_project("repo-task").await;
        let (named, named_folder) = f.software_project("repo-named").await;
        let issue = f.node("issue", "Fix it", json!({})).await;
        f.link(&task_project, "tasks", &issue).await;
        let folder = f
            .handler
            .launch_folder(Some(&named.id), None, Some(&issue))
            .await
            .unwrap();
        assert_eq!(folder, Some(named_folder));
    }

    #[tokio::test]
    async fn an_issue_with_no_software_project_is_refused_naming_the_link() {
        let f = Fixture::new().await;
        let plain = f.node("project", "A plain project", json!({})).await;
        let parent = f.node("task", "Parent", json!({})).await;
        let issue = f.node("issue", "Fix it", json!({})).await;
        f.link(&parent, "has_child", &issue).await;

        let refused = f.folder_for(&issue).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert!(
            refused
                .message()
                .contains("not linked to a software project"),
            "{}",
            refused.message()
        );

        // A plain project does not satisfy it, on either route.
        f.link(&plain, "tasks", &issue).await;
        f.link(&plain, "tasks", &parent).await;
        let refused = f.folder_for(&issue).await.unwrap_err();
        assert!(
            refused
                .message()
                .contains("not linked to a software project"),
            "{}",
            refused.message()
        );
    }

    #[tokio::test]
    async fn a_plain_task_with_no_software_project_launches_in_the_private_folder() {
        let f = Fixture::new().await;
        let task = f.node("task", "Chore", json!({})).await;
        assert_eq!(f.folder_for(&task).await.unwrap(), None);
        // Nothing named at all is unchanged too.
        assert_eq!(
            f.handler.launch_folder(None, None, None).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_task_launch_whose_project_has_no_folder_says_how_to_name_it() {
        let f = Fixture::new().await;
        let project = f.software_project_without_folder("repo-a").await;
        let issue = f.node("issue", "Fix it", json!({})).await;
        f.link(&project, "tasks", &issue).await;

        let refused = f.folder_for(&issue).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        let expected = format!("--project {} --folder", project.id);
        assert!(
            refused.message().contains(&expected),
            "{}",
            refused.message()
        );
    }

    // -- the project an ACP chat's session runs in ----------------------------

    impl Fixture {
        async fn acp_chat(&self) -> Node {
            self.node("ai-chat-acp", "Chat", json!({ "agent": "opencode" }))
                .await
        }

        async fn acp_place(
            &self,
            chat: &Node,
            named: Option<&Node>,
            resume: bool,
        ) -> Result<(Option<String>, Option<PathBuf>), Status> {
            self.acp_place_for(chat, named, None, resume).await
        }

        async fn acp_place_for(
            &self,
            chat: &Node,
            named: Option<&Node>,
            task: Option<&Node>,
            resume: bool,
        ) -> Result<(Option<String>, Option<PathBuf>), Status> {
            let place = self.acp_full_place(chat, named, task, resume).await?;
            Ok((place.project, place.folder))
        }

        async fn acp_full_place(
            &self,
            chat: &Node,
            named: Option<&Node>,
            task: Option<&Node>,
            resume: bool,
        ) -> Result<AcpPlace, Status> {
            self.handler
                .acp_launch_place(
                    &chat.id,
                    named.map(|p| p.id.as_str()),
                    None,
                    task.cloned(),
                    resume,
                )
                .await
        }

        /// The id of the task the chat's session works on, as a start naming
        /// none finds it.
        async fn acp_task_of(&self, chat: &Node, resume: bool) -> Option<String> {
            self.acp_full_place(chat, None, None, resume)
                .await
                .unwrap()
                .task
                .map(|t| t.id)
        }
    }

    #[tokio::test]
    async fn an_acp_chat_started_for_a_project_runs_there_and_keeps_it() {
        let f = Fixture::new().await;
        let (project, folder) = f.software_project("repo-a").await;
        let chat = f.acp_chat().await;

        let first = f.acp_place(&chat, Some(&project), false).await.unwrap();
        assert_eq!(first, (Some(project.id.clone()), Some(folder.clone())));

        // A resume and a new session that name no project run in the chat's
        // stored one.
        for resume in [true, false] {
            let again = f.acp_place(&chat, None, resume).await.unwrap();
            assert_eq!(again, (Some(project.id.clone()), Some(folder.clone())));
        }
    }

    #[tokio::test]
    async fn an_acp_resume_refuses_a_project_other_than_the_chats() {
        let f = Fixture::new().await;
        let (project, _) = f.software_project("repo-a").await;
        let (other, other_folder) = f.software_project("repo-b").await;
        let chat = f.acp_chat().await;
        f.acp_place(&chat, Some(&project), false).await.unwrap();

        let refused = f.acp_place(&chat, Some(&other), true).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert!(
            refused.message().contains(&project.id),
            "{}",
            refused.message()
        );

        // A new session may move the chat: the new project replaces the old.
        let moved = f.acp_place(&chat, Some(&other), false).await.unwrap();
        assert_eq!(moved, (Some(other.id.clone()), Some(other_folder.clone())));
        let resumed = f.acp_place(&chat, None, true).await.unwrap();
        assert_eq!(resumed, (Some(other.id.clone()), Some(other_folder)));
    }

    #[tokio::test]
    async fn an_acp_chat_started_for_a_task_names_the_tasks_project_and_keeps_none() {
        let f = Fixture::new().await;
        let (project, folder) = f.software_project("repo-a").await;
        let issue = f.node("issue", "Fix it", json!({})).await;
        f.link(&project, "tasks", &issue).await;
        let chat = f.acp_chat().await;

        let place = f
            .acp_place_for(&chat, None, Some(&issue), false)
            .await
            .unwrap();
        assert_eq!(place, (Some(project.id.clone()), Some(folder)));
        // The task's project is not stored as the chat's: the later session
        // finds it through the stored task.
        assert_eq!(f.acp_task_of(&chat, false).await, Some(issue.id.clone()));
        let again = f.acp_full_place(&chat, None, None, false).await.unwrap();
        assert_eq!(again.project.as_deref(), Some(project.id.as_str()));
        assert!(f
            .handler
            .acp_chat_project(&chat.id, None, false)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn an_acp_chat_keeps_its_task_for_a_resume_and_a_new_session() {
        let f = Fixture::new().await;
        let (project, folder) = f.software_project("repo-a").await;
        let issue = f.node("issue", "Fix it", json!({})).await;
        f.link(&project, "tasks", &issue).await;
        let chat = f.acp_chat().await;
        assert_eq!(f.acp_task_of(&chat, false).await, None);
        f.acp_place_for(&chat, None, Some(&issue), false)
            .await
            .unwrap();

        for resume in [true, false] {
            assert_eq!(f.acp_task_of(&chat, resume).await, Some(issue.id.clone()));
            // With no chat project the task's software project's checkout.
            let place = f.acp_full_place(&chat, None, None, resume).await.unwrap();
            assert_eq!(place.folder, Some(folder.clone()));
        }
    }

    #[tokio::test]
    async fn a_chat_project_decides_the_folder_over_the_tasks_project() {
        let f = Fixture::new().await;
        let (task_project, _) = f.software_project("repo-a").await;
        let (chat_project, chat_folder) = f.software_project("repo-b").await;
        let issue = f.node("issue", "Fix it", json!({})).await;
        f.link(&task_project, "tasks", &issue).await;
        let chat = f.acp_chat().await;

        let place = f
            .acp_full_place(&chat, Some(&chat_project), Some(&issue), false)
            .await
            .unwrap();
        assert_eq!(place.project.as_deref(), Some(chat_project.id.as_str()));
        assert_eq!(place.folder, Some(chat_folder));
        assert_eq!(place.task.map(|t| t.id), Some(issue.id));
    }

    #[tokio::test]
    async fn an_acp_resume_refuses_a_task_other_than_the_chats() {
        let f = Fixture::new().await;
        let (project, _) = f.software_project("repo-a").await;
        let issue = f.node("issue", "Fix it", json!({})).await;
        let other = f.node("issue", "Fix that", json!({})).await;
        f.link(&project, "tasks", &issue).await;
        f.link(&project, "tasks", &other).await;
        let chat = f.acp_chat().await;

        // A resume of a chat with no task refuses one, and stores nothing.
        let refused = f
            .acp_place_for(&chat, None, Some(&issue), true)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert_eq!(f.acp_task_of(&chat, true).await, None);

        f.acp_place_for(&chat, None, Some(&issue), false)
            .await
            .unwrap();
        let refused = f
            .acp_place_for(&chat, None, Some(&other), true)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert!(
            refused.message().contains(&issue.id),
            "{}",
            refused.message()
        );

        // A new session may move the chat to another task.
        f.acp_place_for(&chat, None, Some(&other), false)
            .await
            .unwrap();
        assert_eq!(f.acp_task_of(&chat, true).await, Some(other.id));
    }

    #[tokio::test]
    async fn an_acp_resume_of_a_chat_with_no_project_refuses_one() {
        let f = Fixture::new().await;
        let (project, _) = f.software_project("repo-a").await;
        let chat = f.acp_chat().await;

        let refused = f.acp_place(&chat, Some(&project), true).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        // Nothing was stored: the chat still runs in its private folder.
        assert_eq!(f.acp_place(&chat, None, true).await.unwrap(), (None, None));
    }

    #[tokio::test]
    async fn an_acp_chat_with_no_project_runs_in_its_private_folder() {
        let f = Fixture::new().await;
        let chat = f.acp_chat().await;
        assert_eq!(f.acp_place(&chat, None, false).await.unwrap(), (None, None));
        assert_eq!(f.acp_place(&chat, None, true).await.unwrap(), (None, None));
    }

    #[tokio::test]
    async fn a_task_launch_whose_folder_is_gone_is_refused_naming_the_project() {
        let f = Fixture::new().await;
        let (project, folder) = f.software_project("repo-a").await;
        let issue = f.node("issue", "Fix it", json!({})).await;
        f.link(&project, "tasks", &issue).await;
        std::fs::remove_dir(&folder).unwrap();

        let refused = f.folder_for(&issue).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert!(
            refused.message().contains("cannot be used")
                && refused.message().contains(&format!("({})", project.id)),
            "{}",
            refused.message()
        );
    }

    #[tokio::test]
    async fn a_folder_with_a_task_names_the_checkout_of_the_project_the_task_resolves() {
        let f = Fixture::new().await;
        let project = f.software_project_without_folder("repo-a").await;
        let parent = f.node("task", "Parent", json!({})).await;
        f.link(&project, "tasks", &parent).await;
        let issue = f.node("issue", "Fix it", json!({})).await;
        f.link(&parent, "has_child", &issue).await;
        let folder = f._tmp.path().join("checkout");
        std::fs::create_dir(&folder).unwrap();
        let given = folder.to_string_lossy().into_owned();

        let used = f
            .handler
            .launch_folder(None, Some(&given), Some(&issue))
            .await
            .unwrap();
        assert_eq!(used, Some(folder));
        let stored = f.service.get_node(&project.id).await.unwrap().unwrap();
        assert_eq!(
            stored.properties["software-project"]["checkout_path"],
            json!(given)
        );
    }

    #[tokio::test]
    async fn a_folder_with_no_project_to_belong_to_is_refused() {
        let f = Fixture::new().await;
        let given = f._tmp.path().to_string_lossy().into_owned();
        let plain = f.node("task", "Chore", json!({})).await;
        let issue = f.node("issue", "Fix it", json!({})).await;
        for task in [None, Some(&plain), Some(&issue)] {
            let refused = f
                .handler
                .launch_folder(None, Some(&given), task)
                .await
                .unwrap_err();
            assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{task:?}");
        }
    }

    /// The whole RPC, with an agent that is ready: a launch with only a task
    /// runs in the folder of the task's software project.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_session_for_a_task_runs_in_its_software_project_folder() {
        let f = Fixture::new().await;
        f.ready_agent();
        let (project, folder) = f.software_project("repo-a").await;
        let issue = f.node("issue", "Fix it", json!({})).await;
        f.link(&project, "tasks", &issue).await;

        let launched = within(
            "LaunchSession to return",
            f.launch(None, None, Some(&issue)),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::canonicalize(&launched.working_dir).unwrap(),
            std::fs::canonicalize(&folder).unwrap()
        );
        within(
            "TerminateSession to see the agent exit",
            f.handler
                .terminate_session(Request::new(TerminateSessionRequest {
                    session_id: launched.session_id,
                })),
        )
        .await
        .unwrap();
    }

    /// Await `wait` for at most 30 seconds, failing with what it was for.
    async fn within<T>(what: &str, wait: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(30), wait)
            .await
            .unwrap_or_else(|_| panic!("timed out after 30s waiting for {what}"))
    }

    /// The whole RPC refuses an issue with no software project, and a folder
    /// that names no project, before any session starts.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_session_refuses_an_unlinked_issue_and_a_folder_without_a_project() {
        let f = Fixture::new().await;
        f.ready_agent();
        let issue = f.node("issue", "Fix it", json!({})).await;

        let refused = f.launch(None, None, Some(&issue)).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert!(
            refused
                .message()
                .contains("link the issue (or its parent task) to a software project"),
            "{}",
            refused.message()
        );

        let given = f._tmp.path().to_string_lossy().into_owned();
        let refused = f.launch(None, Some(&given), None).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        assert!(f.manager.list().await.is_empty());
    }
}
