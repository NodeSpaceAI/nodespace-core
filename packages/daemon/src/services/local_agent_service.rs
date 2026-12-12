//! tonic `LocalAgentService` implementation — node-as-message-queue architecture.
//!
//! The daemon watches for `NodeUpdated`/`NodeCreated` events on
//! `ai-chat-native` nodes. When the last of a chat's `messages` has
//! `role: 'user'` and its `turn_status` is `processing`, it triggers an
//! inference turn in-process.
//!
//! Streaming tokens are broadcast to any connected `SubscribeTokenStream` client
//! (the Tauri process), which translates them to Tauri events for the frontend.
//!
//! Session IPC (StartSession, SendMessage, EndSession) is removed. The node
//! is the sole source of truth for conversation state.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use nodespace_agent::agent_types::{
    AgentToolExecutor, ClarifyPrompt, LocalAgentStatus, MentionedEntity, ModelManager,
    PinnedSubject, PriorTurn, PriorWrite, ToolExecutionRecord,
};
use nodespace_agent::local_agent::agent_loop::{
    canonical_args, canonical_args_identity, schema_agreements_asked, LocalAgentService,
};
use nodespace_agent::local_agent::cli_runner::CliRunner;
use nodespace_agent::local_agent::deletion_confirmation::{
    self, landed_write, ConfirmationReply, PendingDeletion,
};
use nodespace_agent::local_agent::mcp_runner::McpRunner;
use nodespace_agent::local_agent::model_manager::GgufModelManager;
use nodespace_agent::local_agent::remote_tools::{CallConfirmer, RemoteToolHost};
use nodespace_agent::local_agent::rest_runner::RestRunner;
use nodespace_agent::local_agent::tool_approval::{self, ApprovalError};
use nodespace_agent::local_agent::tools::{
    is_cross_turn_guarded_tool, resolves_entities_tool, GraphToolExecutor, SharedEmbeddingService,
};
use nodespace_core::models::{
    AiChatMessageRole, AiChatNativeNode, AiChatTurnOutcome, AiChatTurnStatus, CoreNodeType,
    NodeFilter, NodeUpdate,
};
use nodespace_core::services::{NodeEmbeddingService, NodeService, NodeServiceError};
use nodespace_nlp_engine::{
    ChatInferenceEngine, ChatMessage, ChatModelSpec, InferenceError, InferenceUsage, ModelStatus,
    Role, StreamingChunk,
};
use nodespace_types::{DatabaseSettingsNodeUpdate, DATABASE_SETTINGS_NODE_ID};

use crate::services::ai_chat_title;
use crate::services::bound_chat::{self, BoundChatError, ChatModel};
use crate::services::chat_card::ChatCardUi;
use crate::services::chat_idle_gate::ChatIdleGate;
use crate::services::chat_messages::{
    self, clip_summary, flatten_label, write_target, CompletedWrite, NewMessage, ResolvedEntity,
    StoredMessage,
};
use crate::services::chat_pins;
use crate::services::remote_confirmation::{
    Answer, AnswerGate, AnswerResult, ConfirmationUi, DaemonCallConfirmer, PendingConfirmations,
    SpawnedProcessGate, DEFAULT_CONFIRMATION_TIMEOUT,
};
use tokio::sync::{broadcast, Mutex, RwLock};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};

use crate::nodespace::{
    local_agent_service_server::LocalAgentService as GrpcLocalAgentService, AgentChunk,
    AnswerConfirmationRequest, AnswerConfirmationResponse, ApproveToolRequest, ApproveToolResponse,
    CancelModelDownloadRequest, CancelModelDownloadResponse, CancelTurnRequest, CancelTurnResponse,
    DeleteModelRequest, DeleteModelResponse, DescribeToolApprovalRequest,
    DescribeToolApprovalResponse, DownloadModelRequest, EnsureModelReadyRequest,
    GetLocalStatusRequest, GetSystemRamRequest, GetSystemRamResponse, ListModelsRequest,
    ListModelsResponse, LoadModelRequest, LoadModelResponse, LocalAgentStatusResponse, ModelEntry,
    ModelLoadProgressEvent, OpenBoundChatRequest, OpenBoundChatResponse, RecommendedModelRequest,
    RecommendedModelResponse, SubscribeTokenStreamRequest, UnloadModelRequest, UnloadModelResponse,
};

// ---------------------------------------------------------------------------
// Stub inference engine
// ---------------------------------------------------------------------------

struct NoOpInferenceEngine;

#[async_trait]
impl ChatInferenceEngine for NoOpInferenceEngine {
    async fn generate(
        &self,
        _request: nodespace_nlp_engine::InferenceRequest,
        _on_chunk: Box<dyn Fn(StreamingChunk) + Send>,
    ) -> Result<InferenceUsage, InferenceError> {
        Err(InferenceError::NoModelLoaded)
    }

    async fn model_info(
        &self,
    ) -> Result<Option<nodespace_nlp_engine::ChatModelSpec>, InferenceError> {
        Ok(None)
    }

    async fn token_count(&self, text: &str) -> Result<u32, InferenceError> {
        Ok((text.len() as f32 / 4.0).ceil() as u32)
    }
}

// ---------------------------------------------------------------------------
// LocalAgentServiceImpl
// ---------------------------------------------------------------------------

type AgentService = Arc<LocalAgentService<dyn ChatInferenceEngine, dyn AgentToolExecutor>>;

/// Cancellation tokens keyed by node_id for in-progress turns.
type TurnTokens = Arc<Mutex<HashMap<String, CancellationToken>>>;

/// How long the engine-swap geometry snapshot may take before it is abandoned.
/// Generous for a local read; the bound exists only so a remote engine that
/// stalls cannot hold up the model load that awaits it.
const MODEL_SPEC_SNAPSHOT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Bound on the routing-reliability probe run during an OpenAI-compat model
/// load (see `nodespace_agent::local_agent::routing_probe`).
///
/// The request itself intentionally carries no `max_tokens` cap — it mirrors
/// production's real Stage-2 tool-calling request, which is uncapped for the
/// same reason (a truncated tool-call argument is invalid JSON). A tool call,
/// when the model makes one, fires within the first handful of tokens, so a
/// normal probe resolves in seconds; this timeout exists only to bound the
/// pathological case (a model that answers in prose at length instead of
/// calling a tool) rather than to change what gets measured. On timeout the
/// probe is treated as an engine error — unmeasured, not a suppression
/// verdict — so model loading is never blocked past this bound.
const ROUTING_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// How long an errored or timed-out routing probe is remembered for the
/// `(base_url, served_model)` it ran against. Within this window a model load
/// for the same pair skips the probe and leaves routing enabled, so a model
/// that cannot answer the probe does not stall every message send behind a
/// fresh probe. Bounded so a transient failure (server still warming up) is
/// measured again later.
const ROUTING_PROBE_FAILURE_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// What a failed probe is remembered against: the provider config, endpoint,
/// served model and API key. Editing any of them (a corrected key, a different
/// model) makes the next load probe afresh.
type RoutingProbeFailureKey = (String, String, String, String);

type RoutingProbeFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, InferenceError>> + Send>>;

/// The routing probe and the clock that ages its negative cache, held as data
/// so tests can drive a failing or hanging probe and advance time without a
/// network or real waiting.
struct RoutingProbeHooks {
    probe: Box<dyn Fn(Arc<dyn ChatInferenceEngine>) -> RoutingProbeFuture + Send + Sync>,
    now: Box<dyn Fn() -> std::time::Instant + Send + Sync>,
    probe_timeout: std::time::Duration,
    failure_ttl: std::time::Duration,
}

impl RoutingProbeHooks {
    fn production() -> Self {
        Self {
            probe: Box::new(|engine| {
                Box::pin(async move {
                    nodespace_agent::local_agent::routing_probe::probe_routing_ok(engine.as_ref())
                        .await
                })
            }),
            now: Box::new(std::time::Instant::now),
            probe_timeout: ROUTING_PROBE_TIMEOUT,
            failure_ttl: ROUTING_PROBE_FAILURE_TTL,
        }
    }
}

/// TTL for the OpenAI-compat discovery cache (see
/// `LocalAgentServiceInner::openai_compat_discovery_cache`).
///
/// Short by design: long enough that the model selector's three call sites
/// (`model-store`, `agent-store`, `ai-chat-model-selector`) mounting in quick
/// succession share one discovery round instead of each paying
/// `DISCOVERY_TIMEOUT`, short enough that a model becoming available (e.g.
/// `ollama pull`) shows up without restarting the app. A user who wants it
/// sooner has the explicit "Refresh remote models" button, which sets
/// `ListModelsRequest::force_refresh` to bypass this TTL entirely.
///
/// No event-driven invalidation: the cache's only writer — Settings' provider
/// add/edit/delete — already calls `refreshRemoteModels` with
/// `force_refresh: true` on the frontend right after saving, which gets the
/// same "list reflects a config change immediately" behavior with none of the
/// cross-service wiring. Deferred as YAGNI, not ruled out — revisit if a second
/// provider writer appears that can't reach for the same frontend hook.
const OPENAI_COMPAT_DISCOVERY_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// Attempts for an ai-chat read-modify-write before giving up. These writes
/// race the frontend's own writes to the same node on every turn, so a
/// conflict is expected; the retry re-reads the winning version and reapplies.
const MAX_WRITE_ATTEMPTS: usize = 5;

/// How long the chat model must stay idle before background title generation
/// runs.
///
/// A conversation is a burst of turns with short gaps between them. Firing a
/// title job into the first gap would satisfy "only when idle" on a
/// technicality while still stealing the model mid-conversation, so the titler
/// waits for the user to actually stop rather than merely pause.
const TITLE_QUIET_PERIOD: std::time::Duration = std::time::Duration::from_secs(5);

/// gRPC error message for local-GGUF-model-management calls made on a daemon
/// whose model manager failed to open at construction (see
/// `SharedLocalAgent::new`). Chat turns and OpenAI-compatible models are
/// unaffected — only local GGUF model management (list/download/delete/load/
/// unload/cancel/recommended) is degraded.
const MODEL_MANAGER_UNAVAILABLE: &str =
    "local GGUF model manager is unavailable (see daemon logs for the initialization error); \
     chat turns and OpenAI-compatible models are unaffected";

/// Process-global local-inference state (ADR-053: one daemon, many databases).
///
/// The loaded chat model is a machine resource, not a per-database one: it is
/// gigabytes of weights on one GPU/CPU, and the desktop app exposes a single
/// model selector for the whole daemon. Building one engine per open database
/// would load N copies of the same file and re-pay a multi-second load on every
/// database switch, so the engine — and the model catalog, discovery cache, and
/// "which model is active" bookkeeping that describes it — lives here, once,
/// behind an `Arc` handed to every database's [`LocalAgentServiceImpl`] through
/// [`crate::SharedContext`].
///
/// What stays per-database is everything bound to one graph: the tool executor
/// and prompt assembler (they read that database's nodes), the in-flight turn
/// map, the token broadcast, and the ai-chat event watcher. Those live on
/// [`LocalAgentServiceInner`] and are reached by routing a request to the right
/// database's service set.
pub struct SharedLocalAgent {
    /// The chat engine every database runs its turns through. Swapped by a
    /// model load; a turn already running keeps the engine it started with,
    /// since it holds its own `Arc`.
    engine: RwLock<Arc<dyn ChatInferenceEngine>>,
    /// `None` when the model manager failed to open at construction (e.g. no
    /// resolvable home directory, an unwritable/occupied models directory) — a recoverable
    /// environmental condition, not a programming error. The daemon still
    /// starts; local GGUF model management (list/download/delete/load/unload/
    /// cancel/recommended) reports `UNAVAILABLE` instead, while everything
    /// else (ai-chat turns, OpenAI-compatible models, status) is unaffected.
    /// See [`SharedLocalAgent::new`] and [`SharedLocalAgent::model_manager`].
    model_manager: Option<Arc<GgufModelManager>>,
    active_model_id: Mutex<Option<String>>,
    /// Whether Stage-2 candidate injection is disabled for the currently
    /// active model, from a cached routing-probe verdict (see
    /// `nodespace_agent::local_agent::routing_probe`).
    ///
    /// `false` unless an OpenAI-compat model load's probe found suppression.
    /// The native/GGUF path is never probed here — ADR-056 already measures
    /// the locked native model clean, so probing it on every load would pay a
    /// generation for a question already answered.
    active_model_routing_disabled: Mutex<bool>,
    /// The `(base_url, served_model)` pair `active_model_routing_disabled`
    /// was actually measured against, or `None` before any OpenAI-compat load.
    ///
    /// `model_id` alone (what `replace_engine_if_changed`'s `active_model_id`
    /// tracks) is not a reliable cache key here: a single-model server config
    /// with no `/models` discovery resolves to the bare `openai-compat:<uuid>`
    /// model id regardless of what the config's `model` field is set to, so
    /// editing that field in Settings changes the served model without
    /// changing `model_id` or tripping `replace_engine_if_changed`'s "already
    /// loaded" short-circuit. Keying on the pair that was actually probed
    /// (not the opaque id used for engine-swap dedup) means an in-place model
    /// edit is detected even when the engine-swap path sees no change.
    active_model_routing_key: Mutex<Option<(String, String)>>,
    /// The `(base_url, served_model)` pair whose routing probe errored or timed
    /// out, and when. Kept apart from `active_model_routing_key` so an
    /// unmeasured model is never mistaken for a probed one; it only suppresses
    /// re-running the probe until [`RoutingProbeHooks::failure_ttl`] elapses.
    routing_probe_failure: Mutex<Option<(RoutingProbeFailureKey, std::time::Instant)>>,
    /// Held for the whole of a routing probe run, so loads that reach the
    /// probe together queue behind the first instead of each firing one. A
    /// waiter re-reads the verdict or failure the leader recorded.
    routing_probe_flight: Mutex<()>,
    /// Held while a load installs its engine and updates the catalog's loaded
    /// state, so an OpenAI-compatible swap (replace the engine, then unload
    /// the catalog's local model) and a GGUF install (mark loaded, then
    /// replace the engine) cannot interleave and leave the engine on a model
    /// the catalog reports as unloaded. Never held across a weight load.
    model_swap: Mutex<()>,
    routing_probe_hooks: std::sync::RwLock<Arc<RoutingProbeHooks>>,
    /// The loaded model's geometry, captured at engine-swap time.
    ///
    /// Read by `get_status` instead of calling `model_spec()`, which reaches a
    /// `std::sync::Mutex` that the native engine holds for the *entire*
    /// duration of a generation. Querying it live would make a status RPC
    /// block a tokio worker for the length of a turn (60-180s). The geometry
    /// only changes on engine swap, and `replace_engine` is the single choke
    /// point for that, so a value cached there is always current.
    loaded_model_spec: Mutex<Option<ChatModelSpec>>,
    /// Bound on the engine-swap geometry snapshot. A field rather than a
    /// constant so tests can drive the timeout path without paying it in
    /// wall-clock time.
    model_spec_snapshot_timeout: std::time::Duration,
    /// Tracks live chat turns so background work can wait for the model to go
    /// idle. Lives here, on the process-global handle, because the engine it
    /// guards is process-global: a per-database counter would let one
    /// database's background job run straight into another's live turn.
    idle_gate: ChatIdleGate,
    /// How the person at the screen confirms an approval or a credential
    /// change: installed once at startup by the daemon
    /// ([`Self::install_user_presence`]). Until then, and wherever it is never
    /// installed (tests, an embedding host), nothing can be confirmed, so
    /// those changes are refused.
    user_presence: std::sync::OnceLock<Arc<crate::user_presence::UserPresence>>,
    /// The approval key this daemon made when it started (kept only in this
    /// process's memory, shared by every database), or why it has none:
    /// installed once at startup ([`Self::install_approval_key`]). Never
    /// installed (tests, an embedding host) means no key: nothing is approved
    /// or offered.
    approval_key: std::sync::OnceLock<ApprovalKeySlot>,
}

/// The daemon's approval key, or why it has none (the message an approval
/// gets).
pub type ApprovalKeySlot = Result<Arc<nodespace_core::secrets::ApprovalKey>, String>;

impl SharedLocalAgent {
    /// Build the process-global inference state. Called once, from
    /// [`crate::build_shared_services`].
    pub fn new() -> Arc<Self> {
        // A failed model-manager init is a recoverable environmental condition
        // (no resolvable home directory, an unwritable/occupied models
        // directory), not a programming error: degrade the local-GGUF RPCs to
        // `UNAVAILABLE` the same way a missing NLP model disables only the
        // embedding wiring, rather than failing daemon startup outright.
        let model_manager = match Self::open_model_manager() {
            Ok(m) => Some(Arc::new(m)),
            Err(e) => {
                tracing::error!(
                    error = %e,
                    "GgufModelManager initialization failed — local GGUF model management \
                     disabled (chat turns and OpenAI-compatible models are unaffected)"
                );
                None
            }
        };
        Self::from_model_manager(model_manager, MODEL_SPEC_SNAPSHOT_TIMEOUT)
    }

    /// The GGUF model manager over [`crate::models_dir`], the one resolution the
    /// embedding model shares.
    fn open_model_manager() -> Result<GgufModelManager, String> {
        let dir = crate::models_dir().map_err(|e| format!("{e:#}"))?;
        GgufModelManager::with_dir(dir).map_err(|e| e.to_string())
    }

    /// Shared construction path for [`Self::new`] and for tests, which use it to
    /// cover the degraded shape a failed [`Self::open_model_manager`] produces
    /// (`model_manager: None`) without breaking the home directory or the real
    /// models directory, and to shorten `model_spec_snapshot_timeout` so the
    /// stalled-`model_info` path is exercised without paying the production
    /// bound in wall-clock time.
    fn from_model_manager(
        model_manager: Option<Arc<GgufModelManager>>,
        model_spec_snapshot_timeout: std::time::Duration,
    ) -> Arc<Self> {
        let noop: Arc<dyn ChatInferenceEngine> = Arc::new(NoOpInferenceEngine);
        Arc::new(Self {
            engine: RwLock::new(noop),
            model_manager,
            active_model_id: Mutex::new(None),
            active_model_routing_disabled: Mutex::new(false),
            active_model_routing_key: Mutex::new(None),
            routing_probe_failure: Mutex::new(None),
            routing_probe_flight: Mutex::new(()),
            model_swap: Mutex::new(()),
            routing_probe_hooks: std::sync::RwLock::new(Arc::new(RoutingProbeHooks::production())),
            loaded_model_spec: Mutex::new(None),
            model_spec_snapshot_timeout,
            idle_gate: ChatIdleGate::new(),
            user_presence: std::sync::OnceLock::new(),
            approval_key: std::sync::OnceLock::new(),
        })
    }

    /// Installs the daemon's approval key (or why it has none). Once only,
    /// before any database is opened: a second call, or one after the first
    /// use, is refused and returns `false`.
    pub fn install_approval_key(&self, key: ApprovalKeySlot) -> bool {
        self.approval_key.set(key).is_ok()
    }

    /// The daemon's approval key, or why it has none.
    pub fn approval_key(&self) -> ApprovalKeySlot {
        self.approval_key
            .get_or_init(|| {
                Err("this daemon holds no approval key (nodespace_daemon::install_approval_services was not called at startup)".to_string())
            })
            .clone()
    }

    /// Installs the way the person at the screen is asked. Once only, before
    /// any database is opened: a second call, or one after the first use, is
    /// refused and returns `false`.
    pub fn install_user_presence(&self, presence: Arc<crate::user_presence::UserPresence>) -> bool {
        self.user_presence.set(presence).is_ok()
    }

    /// The way the person at the screen is asked: the installed one, or one
    /// that refuses every confirmation.
    pub fn user_presence(&self) -> Arc<crate::user_presence::UserPresence> {
        Arc::clone(
            self.user_presence
                .get_or_init(|| Arc::new(crate::user_presence::UserPresence::not_installed())),
        )
    }

    #[cfg(test)]
    fn set_routing_probe_hooks(&self, hooks: RoutingProbeHooks) {
        *self
            .routing_probe_hooks
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Arc::new(hooks);
    }

    fn routing_probe_hooks(&self) -> Arc<RoutingProbeHooks> {
        self.routing_probe_hooks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Whether the probe for `key` errored or timed out within the failure TTL.
    async fn routing_probe_recently_failed(&self, key: &RoutingProbeFailureKey) -> bool {
        let hooks = self.routing_probe_hooks();
        match &*self.routing_probe_failure.lock().await {
            Some((failed_key, at)) if failed_key == key => {
                (hooks.now)().saturating_duration_since(*at) < hooks.failure_ttl
            }
            _ => false,
        }
    }

    /// The process-global chat-model idle gate. Live turns register against it
    /// for as long as they run; background work waits on it.
    pub(crate) fn idle_gate(&self) -> &ChatIdleGate {
        &self.idle_gate
    }

    /// The engine a turn starting now should run against.
    async fn engine(&self) -> Arc<dyn ChatInferenceEngine> {
        self.engine.read().await.clone()
    }

    /// The loaded engine, when its model runs on this machine.
    ///
    /// `None` when no model is loaded, and when the loaded model is an
    /// OpenAI-compatible endpoint: a request to one leaves the machine. This
    /// is the engine for background work whose input must stay here (a
    /// terminal session's output, ADR-061 §7).
    ///
    /// The engine answers for itself. Deciding from `active_model_id` would
    /// read two locks that a model swap writes one after the other, and could
    /// pair the old model's id with the new model's engine.
    pub(crate) async fn local_engine(&self) -> Option<Arc<dyn ChatInferenceEngine>> {
        let engine = self.engine().await;
        engine.runs_on_this_machine().then_some(engine)
    }

    /// The GGUF model manager, or `None` when it failed to open at
    /// construction (see the field's doc comment). Every gRPC handler that
    /// manages local GGUF models (list/download/delete/load/unload/cancel/
    /// recommended) routes through this instead of unwrapping the field
    /// directly, pairing it with `MODEL_MANAGER_UNAVAILABLE` via
    /// `.ok_or_else(...)?` so a failed init degrades those RPCs one at a time
    /// rather than being able to panic anywhere the field is read.
    ///
    /// Returns `Option`, not a `Result<_, Status>`, so this helper's own
    /// return type does not trip `clippy::result_large_err` — `Status` is
    /// ~176 bytes, and unlike the gRPC handlers themselves (whose `Ok` side,
    /// `Response<T>`, is comparably large), the natural `Ok` side here is a
    /// single pointer.
    fn model_manager(&self) -> Option<&Arc<GgufModelManager>> {
        self.model_manager.as_ref()
    }

    /// Publish `engine` as the daemon's loaded model. Every open database picks
    /// it up on its next turn, which reads this slot when it wires the engine to
    /// that database's tools.
    async fn set_engine(&self, engine: Arc<dyn ChatInferenceEngine>) {
        // Snapshot the model geometry here, the one place an engine can change.
        // Safe to query now: a swap happens between turns, so the engine mutex
        // this reaches is uncontended, unlike the same call from `get_status`.
        //
        // Bounded because this is not always a local read: a remote engine
        // answers `model_info` with an HTTP round-trip on a client with no
        // default timeout, so an endpoint that accepts the connection and then
        // stalls would hang the model-load RPC that awaits this. Losing the
        // geometry only costs a degraded status report; blocking the swap
        // would cost the load itself.
        let spec = match tokio::time::timeout(self.model_spec_snapshot_timeout, engine.model_info())
            .await
        {
            Ok(Ok(spec)) => spec,
            Ok(Err(e)) => {
                tracing::warn!(
                    error = %e,
                    "model_info failed during engine swap; status will report no model loaded"
                );
                None
            }
            Err(_) => {
                tracing::warn!(
                    timeout = ?self.model_spec_snapshot_timeout,
                    "model_info timed out during engine swap; status will report no model loaded"
                );
                None
            }
        };

        *self.engine.write().await = engine;
        // The engine lock is released before taking `loaded_model_spec`: no
        // site holds two of these locks at once, which is what keeps the
        // ordering acyclic.
        *self.loaded_model_spec.lock().await = spec;
    }

    /// Swap in `engine` unless `model_id` is already the active model. Returns
    /// whether a swap happened.
    async fn set_engine_if_changed(
        &self,
        model_id: &str,
        engine: Arc<dyn ChatInferenceEngine>,
    ) -> bool {
        {
            let active = self.active_model_id.lock().await;
            if active.as_deref() == Some(model_id) {
                return false;
            }
        }
        self.set_engine(engine).await;
        *self.active_model_id.lock().await = Some(model_id.to_string());
        true
    }

    /// Drop back to the no-op engine, clearing every fact that described the
    /// model that was loaded.
    pub async fn reset_to_noop_engine(&self) {
        self.set_engine(Arc::new(NoOpInferenceEngine)).await;
        // `set_engine` already re-snapshots the geometry (the no-op engine
        // reports none), but the rest of the description is cleared here — and
        // `loaded_model_spec` with it, so this reads as one complete reset
        // rather than depending on what the no-op engine happens to answer.
        *self.active_model_id.lock().await = None;
        *self.active_model_routing_disabled.lock().await = false;
        *self.active_model_routing_key.lock().await = None;
        *self.routing_probe_failure.lock().await = None;
        *self.loaded_model_spec.lock().await = None;
        tracing::debug!("SharedLocalAgent: inference engine reset to NoOp");
    }
}

/// The per-database half of the local agent: everything bound to one graph.
/// The engine and model catalog it runs against live on the process-global
/// [`SharedLocalAgent`].
struct LocalAgentServiceInner {
    /// Process-global inference state — the loaded engine and model catalog.
    shared: Arc<SharedLocalAgent>,
    node_service: Arc<NodeService>,
    embedding_service: SharedEmbeddingService,
    /// Short-TTL cache over `discover_openai_compat_models`'s result (see
    /// `OPENAI_COMPAT_DISCOVERY_CACHE_TTL`). `None` until the first discovery
    /// round completes. Bypassed (but still refreshed) when a `ListModels`
    /// call sets `force_refresh`. Per database, because each database
    /// configures its own providers (ADR-095).
    openai_compat_discovery_cache:
        Mutex<Option<(std::time::Instant, Vec<nodespace_nlp_engine::ModelInfo>)>>,
    /// Broadcast channel for streaming tokens → all SubscribeTokenStream clients.
    token_tx: broadcast::Sender<AgentChunk>,
    /// Cancellation tokens keyed by node_id.
    turn_tokens: TurnTokens,
    /// Remote-tool confirmation questions waiting for an answer (see
    /// `remote_confirmation`).
    confirmations: PendingConfirmations,
    /// Who may answer one: not the daemon or a program it started.
    answer_gate: Arc<dyn AnswerGate>,
    /// Which programs may answer or approve, by code signature.
    peer_signature: Arc<dyn crate::peer_signature::PeerSignatureCheck>,
    /// Writes and updates the chat card a confirmation is shown on.
    chat_cards: Arc<ChatCardUi>,
    /// This device's credential store, for the runners' credentials.
    secrets: Arc<nodespace_core::secrets::SecretStore>,
    /// The daemon's approval key, or why it has none.
    approval_key: ApprovalKeySlot,
    /// Asks the person at the screen before an approval is written (the
    /// daemon's one instance, shared with the credential service).
    presence: Arc<crate::user_presence::UserPresence>,
    /// Cancels this database's background event watcher, and gates new turns,
    /// once the database is closed (ADR-053: per-database compute scoping).
    /// Shared across the cheap `Arc` clones tonic hands to request handlers, so
    /// a single `shutdown()` stops the watcher spawned from any clone.
    shutdown_token: CancellationToken,
    /// This database's Play engine lifecycle manager, for the local agent's
    /// `get_workflow_state` tool — the same handle
    /// `NodeServiceImpl::with_playbook_lifecycle` receives, from the same
    /// `PlaybookEngine` instance. `None` only where this service is
    /// constructed without a playbook engine (tests).
    playbook_lifecycle:
        Option<Arc<std::sync::RwLock<nodespace_core::playbook::PlaybookLifecycleManager>>>,
    /// The schema changes each chat's last turn refused for the user's
    /// agreement, keyed by chat node id (see `schema_agreements_asked`). The
    /// next turn takes them, so a refusal can be agreed to by the user's next
    /// message only. Held in memory: a restart forgets them, and the change is
    /// refused again and its dependents named again before anything is
    /// written. A stored record would need a declaration that databases
    /// already created do not take up
    /// ([decision](nodespace://d0788465-f973-43ea-9324-95b8481c76b1)).
    agreements_asked: Mutex<HashMap<String, Vec<serde_json::Value>>>,
}

/// What the system dialog says about the tool `shown` describes.
fn dialog_of(shown: &tool_approval::ApprovalPreview) -> crate::user_presence::ApprovalDialog<'_> {
    crate::user_presence::ApprovalDialog {
        code: &shown.code,
        name: &shown.name,
        credentials: &shown.credentials,
        verb: &shown.dialog.verb,
        head: &shown.dialog.head,
        rest: &shown.dialog.rest,
        content_pinned: !shown.program.is_empty(),
        replaceable: shown.program_replaceable,
        starts_from_path: &shown.program_starts_from_path,
    }
}

/// An approval refusal as a status: what to do about it is in the message.
fn approval_status(error: ApprovalError) -> Status {
    match error {
        ApprovalError::NotFound => Status::not_found(error.to_string()),
        ApprovalError::Changed | ApprovalError::Conflict | ApprovalError::NotInEffect => {
            Status::aborted(error.to_string())
        }
        ApprovalError::Read(_) | ApprovalError::Write(_) => Status::unavailable(error.to_string()),
        _ => Status::failed_precondition(error.to_string()),
    }
}

/// tonic-compatible handle. `Clone` (cheap Arc clone) so tonic can hand
/// copies to concurrent request handlers.
#[derive(Clone)]
pub struct LocalAgentServiceImpl {
    inner: Arc<LocalAgentServiceInner>,
}

/// What started a turn. Only a turn started by a message the user wrote has a
/// confirmer: it is the only kind with someone there to answer. "A message the
/// user wrote" means a trailing user message on a native chat: anything that can
/// write that node (the CLI, MCP, a sync peer, a script) starts a turn with the
/// confirmer installed, so the real gate is a human's click through the app plus
/// the peer gate on the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnOrigin {
    UserMessage,
    /// Found stuck in `processing` at startup and run again.
    Recovered,
}

impl TurnOrigin {
    pub(crate) fn is_interactive(self) -> bool {
        matches!(self, TurnOrigin::UserMessage)
    }
}

/// Ends a turn's unanswered questions when the turn is over, on every path
/// including a dropped future: the entries leave the table and any card still
/// pending is marked cancelled.
struct TurnQuestions {
    service: LocalAgentServiceImpl,
    chat_node_id: String,
    turn_id: String,
}

impl Drop for TurnQuestions {
    fn drop(&mut self) {
        self.service
            .inner
            .confirmations
            .clear_turn(&self.chat_node_id, &self.turn_id);
        let service = self.service.clone();
        let chat = self.chat_node_id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                service.inner.chat_cards.cancel_pending_in(&chat).await;
            });
        }
    }
}

impl LocalAgentServiceImpl {
    /// Build the local-agent service for one database, running against the
    /// process-global engine in `shared`.
    pub fn new(
        shared: Arc<SharedLocalAgent>,
        node_service: Arc<NodeService>,
        embedding_service: SharedEmbeddingService,
    ) -> Self {
        // Channel capacity: enough headroom for burst token output (~256 tokens per broadcast).
        let (token_tx, _) = broadcast::channel(512);
        let node_service_for_cards = node_service.clone();
        let presence = shared.user_presence();
        let approval_key = shared.approval_key();

        Self {
            inner: Arc::new(LocalAgentServiceInner {
                shared,
                node_service,
                embedding_service,
                openai_compat_discovery_cache: Mutex::new(None),
                token_tx,
                turn_tokens: Arc::new(Mutex::new(HashMap::new())),
                agreements_asked: Mutex::new(HashMap::new()),
                confirmations: PendingConfirmations::default(),
                answer_gate: Arc::new(SpawnedProcessGate::for_this_process()),
                peer_signature: crate::peer_signature::for_this_process(),
                chat_cards: Arc::new(ChatCardUi::new(node_service_for_cards)),
                secrets: Arc::new(crate::team_keychain::credential_store()),
                presence,
                approval_key,
                shutdown_token: CancellationToken::new(),
                playbook_lifecycle: None,
            }),
        }
    }

    /// Same as [`Self::new`], additionally wiring this database's Play engine
    /// lifecycle manager for the local agent's `get_workflow_state` tool. A
    /// separate constructor rather than a post-hoc builder method: `inner` is
    /// already behind the `Arc` this type shares with tonic by the time `new`
    /// returns, so there is no cheap in-place mutation point after construction.
    pub fn new_with_playbook_lifecycle(
        shared: Arc<SharedLocalAgent>,
        node_service: Arc<NodeService>,
        embedding_service: SharedEmbeddingService,
        playbook_lifecycle: Arc<
            std::sync::RwLock<nodespace_core::playbook::PlaybookLifecycleManager>,
        >,
    ) -> Self {
        let (token_tx, _) = broadcast::channel(512);
        let node_service_for_cards = node_service.clone();
        let presence = shared.user_presence();
        let approval_key = shared.approval_key();

        Self {
            inner: Arc::new(LocalAgentServiceInner {
                shared,
                node_service,
                embedding_service,
                openai_compat_discovery_cache: Mutex::new(None),
                token_tx,
                turn_tokens: Arc::new(Mutex::new(HashMap::new())),
                agreements_asked: Mutex::new(HashMap::new()),
                confirmations: PendingConfirmations::default(),
                answer_gate: Arc::new(SpawnedProcessGate::for_this_process()),
                peer_signature: crate::peer_signature::for_this_process(),
                chat_cards: Arc::new(ChatCardUi::new(node_service_for_cards)),
                secrets: Arc::new(crate::team_keychain::credential_store()),
                presence,
                approval_key,
                shutdown_token: CancellationToken::new(),
                playbook_lifecycle: Some(playbook_lifecycle),
            }),
        }
    }

    /// Tear down this database's local-agent compute (ADR-053: per-database
    /// compute scoping). Called from [`crate::DatabaseServices::shutdown`] on
    /// every path that retires a service set — deliberate close, idle eviction,
    /// daemon shutdown, and a lost open race.
    ///
    /// Stops the event watcher, refuses any further turns, and cancels the ones
    /// already running. Cancelling matters as much as stopping the watcher: a
    /// turn is a separately spawned task holding its own clones of this
    /// database's handles, so it would otherwise keep generating (and writing)
    /// against a database the manager no longer considers open — and leave the
    /// chat node in `processing`, which the next open's recovery scan would pick
    /// up and run a *second* time. Cancelled turns instead settle the node back
    /// to `idle`, so there is nothing for recovery to re-run.
    ///
    /// Idempotent and cheap — cancelling an already-cancelled token is a no-op.
    pub async fn shutdown(&self) {
        self.inner.shutdown_token.cancel();
        for token in self.inner.turn_tokens.lock().await.values() {
            token.cancel();
        }
    }

    /// Whether this database has an ai-chat turn in flight. Read by the idle
    /// reaper, which must not evict a database mid-turn.
    pub async fn has_active_turns(&self) -> bool {
        !self.inner.turn_tokens.lock().await.is_empty()
    }

    /// The confirmer for one turn, or `None` when the turn is not interactive
    /// (recovered after a restart, scheduled, headless: nobody is there to
    /// answer, and an unanswerable question must not be a way to offer a tool).
    /// With `None`, a tool whose calls need confirmation is not offered.
    pub(crate) fn confirmer_for_turn(
        &self,
        chat_node_id: &str,
        turn_id: &str,
        turn_cancel: CancellationToken,
        interactive: bool,
    ) -> Option<Arc<dyn nodespace_agent::local_agent::remote_tools::CallConfirmer>> {
        if !interactive {
            return None;
        }
        let ui: Arc<dyn ConfirmationUi> = self.inner.chat_cards.clone();
        Some(Arc::new(DaemonCallConfirmer::new(
            self.inner.confirmations.clone(),
            ui,
            chat_node_id.to_string(),
            turn_id.to_string(),
            turn_cancel,
            self.inner.shutdown_token.clone(),
            DEFAULT_CONFIRMATION_TIMEOUT,
        )))
    }

    /// Approves the tool if it still produces `digest`, once the person at
    /// the screen has confirmed it. The caller has already judged the peer.
    ///
    /// In this order: the tool is read again and must still produce the digest
    /// that was shown (a changed tool is refused before anyone is asked); the
    /// person confirms in the system dialog, which names the tool, its code and
    /// its target; the approval is written with the version read before the
    /// dialog, so an edit made while it was open is a conflict; and the tool is
    /// read back through the offering gate.
    pub(crate) async fn approve_tool_checked(
        &self,
        node_id: &str,
        digest: &str,
    ) -> Result<(), Status> {
        // No key (not macOS, or not a signed release): nothing can be approved,
        // so nobody is asked.
        let key = self
            .inner
            .approval_key
            .as_ref()
            .map_err(|why| Status::failed_precondition(why.clone()))?;
        let reviewed = tool_approval::review(&self.inner.node_service, key, node_id, digest)
            .await
            .map_err(approval_status)?;
        let shown = reviewed.preview();
        let reason = crate::user_presence::approval_reason(&dialog_of(shown));
        self.inner
            .presence
            .confirm(reason)
            .await
            .map_err(|refusal| {
                tracing::info!(node_id, ?refusal, "a tool approval was not confirmed");
                refusal.status()
            })?;
        tool_approval::write(&self.inner.node_service, key, reviewed)
            .await
            .map_err(approval_status)
    }

    /// The answer entry point behind `AnswerConfirmation`. `peer_pid` is the
    /// connection's process id when the transport reports one.
    #[allow(clippy::result_large_err)]
    pub(crate) fn check_answer_peer(&self, peer_pid: Option<u32>) -> Result<(), Status> {
        if self.inner.answer_gate.may_answer(peer_pid) {
            return Ok(());
        }
        tracing::warn!(
            ?peer_pid,
            "a confirmation answer from this peer was refused"
        );
        Err(Status::permission_denied(
            "this client may not answer a confirmation",
        ))
    }

    #[allow(clippy::result_large_err)]
    pub(crate) fn answer_confirmation_from(
        &self,
        peer_pid: Option<u32>,
        answer: &Answer,
    ) -> Result<bool, Status> {
        if !self.inner.answer_gate.may_answer(peer_pid) {
            tracing::warn!(
                ?peer_pid,
                "a confirmation answer from this peer was refused"
            );
            return Err(Status::permission_denied(
                "this client may not answer a confirmation",
            ));
        }
        Ok(self.inner.confirmations.answer(answer) == AnswerResult::Accepted)
    }

    /// Claim `node_id` for a turn, returning the cancellation token to run it
    /// under — or `None` when a turn is already in flight for that node, or this
    /// database has been shut down.
    ///
    /// The check-and-insert is atomic so `NodeCreated`/`NodeUpdated` arriving in
    /// close succession, or the recovery scan racing a live event, cannot both
    /// start the same turn.
    pub(crate) async fn begin_turn(&self, node_id: &str) -> Option<CancellationToken> {
        if self.inner.shutdown_token.is_cancelled() {
            return None;
        }
        let mut tokens = self.inner.turn_tokens.lock().await;
        if tokens.contains_key(node_id) {
            return None;
        }
        let cancel = CancellationToken::new();
        tokens.insert(node_id.to_string(), cancel.clone());
        Some(cancel)
    }

    /// Release the claim [`Self::begin_turn`] took, once the turn has settled.
    pub(crate) async fn end_turn(&self, node_id: &str) {
        self.inner.turn_tokens.lock().await.remove(node_id);
    }

    /// This database's agent service for a turn starting now: the daemon's
    /// currently-loaded engine wired to *this* database's tools and prompt
    /// assembler.
    ///
    /// Built per turn rather than cached. Construction is a handful of `Arc`
    /// moves and two empty maps, and the sessions it holds are created and
    /// ended within the turn, so a cache would buy nothing — while keeping a
    /// stale one alive would pin the previously-loaded model's weights in a
    /// database that simply hasn't been chatted with since the swap.
    /// The host a turn's tools go through. Remote tools (tool-mcp, tool-rest,
    /// tool-cli) are offered and run only through it, checked under the
    /// daemon's approval key (none: nothing is offered). The `tool-cli`,
    /// `tool-rest` and `tool-mcp` runners are installed. A tool whose calls
    /// need confirmation (every `tool-cli` and `tool-mcp` call and every
    /// `tool-rest` call but a `GET` with no credential) is offered only when
    /// the turn has a confirmer, which is an interactive turn's (see
    /// `confirmer_for_turn`).
    fn remote_tool_host(
        &self,
        graph_tools: Arc<dyn AgentToolExecutor>,
        confirmer: Option<Arc<dyn CallConfirmer>>,
    ) -> RemoteToolHost {
        let secrets = Arc::clone(&self.inner.secrets);
        let mut host = RemoteToolHost::new(
            graph_tools,
            self.inner.node_service.clone(),
            self.inner.approval_key.as_ref().ok().cloned(),
        )
        .with_runner(Arc::new(CliRunner::new(Arc::clone(&secrets))))
        .with_runner(Arc::new(RestRunner::new(Arc::clone(&secrets))))
        .with_runner(Arc::new(McpRunner::new(secrets)));
        // A confirmer only on an interactive turn: with none, a tool whose calls
        // need confirmation is not offered at all.
        if let Some(confirmer) = confirmer {
            host = host.with_confirmer(confirmer);
        }
        host
    }

    async fn get_service(&self, confirmer: Option<Arc<dyn CallConfirmer>>) -> AgentService {
        let engine = self.inner.shared.engine().await;
        // Hand the executor the *shared* embedding handle, not a snapshot. The
        // executor reads the current value per call, so search_semantic and
        // skill retrieval work as soon as the embedding model finishes loading
        // in the background — no engine swap required, and no construction
        // site can wire a stale or `None` service.
        //
        // `inference_engine` is different: it's not a shared handle updated in
        // place, just the plain engine this executor should use for
        // `resolve_query`'s nested decomposition call. The whole service is
        // rebuilt per turn, so there is no separate "wire once, update later"
        // path to support for it.
        let graph_tools: Arc<dyn AgentToolExecutor> = Arc::new(GraphToolExecutor {
            node_service: Some(self.inner.node_service.clone()),
            embedding_service: self.inner.embedding_service.clone(),
            inference_engine: Some(engine.clone()),
            playbook_lifecycle: self.inner.playbook_lifecycle.clone(),
        });
        let executor: Arc<dyn AgentToolExecutor> =
            Arc::new(self.remote_tool_host(graph_tools, confirmer));

        let prompt_assembler = Some(Arc::new(
            nodespace_agent::prompt_assembler::PromptAssembler::new(
                self.inner.node_service.clone(),
            ),
        ));

        Arc::new(LocalAgentService::new_with_assembler(
            engine,
            executor,
            prompt_assembler,
        ))
    }

    /// Resolve which database this request targets (ADR-053) and return that
    /// database's local-agent service. The routing contract lives in
    /// [`crate::db_routing::routed_database_services`]: a header selects a
    /// registered database, header-less requests hit the default, and with no
    /// routing middleware installed a header-less request falls back to `self`
    /// while a header-carrying one is rejected.
    ///
    /// Handlers that read or write per-database state route: the turn RPCs
    /// (`SubscribeTokenStream`, `CancelTurn`, `GetStatus`) and the model RPCs
    /// that resolve OpenAI-compatible providers from the database's settings
    /// node (`ListModels`, `EnsureModelReady`, `LoadModel`). The remaining
    /// model management (download/delete/unload/cancel/recommended/RAM) acts
    /// only on the process-global [`SharedLocalAgent`], so it reaches the same
    /// engine and catalog regardless of which database a caller names.
    async fn route<T>(&self, request: &Request<T>) -> Result<LocalAgentServiceImpl, Status> {
        crate::db_routing::route_or_self(self, request, |s| &s.local_agent).await
    }

    /// The process-global GGUF model manager. See
    /// [`SharedLocalAgent::model_manager`] for why this is an `Option` and how
    /// handlers pair it with `MODEL_MANAGER_UNAVAILABLE`.
    fn model_manager(&self) -> Option<&Arc<GgufModelManager>> {
        self.inner.shared.model_manager()
    }

    /// Swap the daemon's loaded engine. Every open database's next turn runs
    /// against it.
    async fn replace_engine(&self, engine: Arc<dyn ChatInferenceEngine>) {
        self.inner.shared.set_engine(engine).await;
    }

    async fn replace_engine_if_changed(
        &self,
        model_id: &str,
        engine: Arc<dyn ChatInferenceEngine>,
    ) -> bool {
        self.inner
            .shared
            .set_engine_if_changed(model_id, engine)
            .await
    }

    // ---------------------------------------------------------------------------
    // Event watcher — subscribes to NodeService and reacts to ai-chat changes
    // ---------------------------------------------------------------------------

    /// Spawn a background task that subscribes to the NodeService event bus and
    /// handles ai-chat node changes. Call once from the daemon startup after
    /// `LocalAgentServiceImpl::new`.
    ///
    /// Also scans for nodes stuck in `status: 'processing'` at startup (daemon
    /// restart recovery) and retries those turns.
    pub fn start_event_watcher(&self) {
        let this = self.clone();
        tokio::spawn(async move {
            // Subscribe before the recovery scan so a processing write that
            // commits while the scan runs is still delivered to this receiver;
            // `begin_turn` dedupes a turn the scan and the event both pick up.
            let mut rx = this.inner.node_service.subscribe_to_events();

            // Recovery pass: find any ai-chat nodes stuck in processing.
            this.recover_stuck_turns().await;

            loop {
                let event = tokio::select! {
                    // Stop promptly when the owning database is closed (ADR-053),
                    // even if no further events arrive on the bus.
                    _ = this.inner.shutdown_token.cancelled() => {
                        tracing::info!(
                            "LocalAgentService event watcher: database closed, stopping"
                        );
                        break;
                    }
                    event = rx.recv() => event,
                };

                match event {
                    Ok(envelope) => {
                        let (node_id, node_type) = match &envelope.event {
                            nodespace_core::db::events::DomainEvent::NodeCreated {
                                node_id,
                                node_type,
                            } => (node_id.clone(), node_type.clone()),
                            nodespace_core::db::events::DomainEvent::NodeUpdated {
                                node_id,
                                node_type,
                                ..
                            } => (node_id.clone(), node_type.clone()),
                            _ => continue,
                        };

                        // Only a native chat takes inference turns; a terminal
                        // chat's harness runs its own. A turn is asked for by
                        // the chat's `processing` status, written after the
                        // user's message is stored: the status write is the
                        // one trigger, so the message it answers is never in
                        // doubt.
                        if !CoreNodeType::AiChatNative.is_exactly(&node_type) {
                            continue;
                        }

                        let this2 = this.clone();
                        tokio::spawn(async move {
                            this2.maybe_handle_ai_chat_node(&node_id).await;
                        });
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "LocalAgentService event watcher lagged; some ai-chat events dropped"
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        tracing::info!("LocalAgentService event watcher: channel closed, stopping");
                        break;
                    }
                }
            }
        });
    }

    /// Check the node and start an inference turn if appropriate.
    async fn maybe_handle_ai_chat_node(&self, node_id: &str) {
        let node = match self.inner.node_service.get_node(node_id).await {
            Ok(Some(n)) => n,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(node_id, error = %e, "failed to fetch ai-chat node");
                return;
            }
        };

        let ai_chat = match AiChatNativeNode::from_node(node) {
            Ok(c) => c,
            Err(_) => return,
        };

        // Only trigger when the frontend has set `turn_status: processing`,
        // signalling it wants an inference turn.
        if ai_chat.turn_status != AiChatTurnStatus::Processing {
            return;
        }

        // Claim the chat before looking at its messages: while a turn runs,
        // the chat is `processing` and its latest message stops being the
        // user's the moment the reply is stored.
        let Some(cancel) = self.begin_turn(node_id).await else {
            return;
        };

        // A turn answers the user's latest message, which the client stores
        // before asking. With no such message there is nothing to answer, and
        // a chat left `processing` would lock its composer for good.
        if !self.last_message_is_from_user(node_id).await {
            tracing::warn!(
                node_id,
                "ai-chat asked for a turn with no user message to answer; resetting to idle"
            );
            if let Err(e) = self
                .write_ai_chat_turn_status(node_id, AiChatTurnStatus::Idle)
                .await
            {
                tracing::warn!(node_id, error = %e, "failed to reset ai-chat status to idle");
            }
            self.end_turn(node_id).await;
            return;
        }

        tracing::info!(node_id, "ai-chat turn triggered");
        // A turn started by a message the user wrote is interactive.
        self.run_ai_chat_turn(node_id.to_string(), cancel, TurnOrigin::UserMessage)
            .await;
    }

    /// Whether the chat's latest message is the user's: the half of a turn
    /// request that lives on the conversation.
    async fn last_message_is_from_user(&self, chat_id: &str) -> bool {
        match chat_messages::last_message_role(&self.inner.node_service, chat_id).await {
            Ok(role) => role == Some(AiChatMessageRole::User),
            Err(e) => {
                tracing::warn!(chat_id, error = %e, "failed to read ai-chat messages");
                false
            }
        }
    }

    /// Execute a full inference turn for the given ai-chat node.
    /// `cancel` is already stored in `turn_tokens` by the caller.
    /// The caller is responsible for having already set status: processing
    /// before triggering this turn — writing it again here would re-emit a
    /// nodeUpdated event and cause a re-entry loop.
    async fn run_ai_chat_turn(
        &self,
        node_id: String,
        cancel: CancellationToken,
        origin: TurnOrigin,
    ) {
        // Mark the chat model busy for as long as this turn runs, so background
        // work (title generation) defers to it. Process-global rather than
        // per-database: the engine is shared across databases, so a per-database
        // signal would let one database's background job run into another's live
        // turn. Held as an RAII guard, so every early return below — and a panic
        // or cancellation — releases it rather than wedging the gate busy.
        let active_turn = self.inner.shared.idle_gate().begin_turn();

        // The schema changes the last turn refused for agreement are taken,
        // not read, before anything can end this turn: they answer to this
        // message alone, whatever it turns out to answer.
        let agreements_asked = self
            .inner
            .agreements_asked
            .lock()
            .await
            .remove(&node_id)
            .unwrap_or_default();

        // One read of the conversation serves both of the things this turn
        // needs from it: the rendered inference history, and the record of
        // what earlier turns wrote (which seeds the duplicate guard below).
        let messages = load_chat_messages(&self.inner.node_service, &node_id).await;

        // A yes or no to a delete confirmation is answered here, without the
        // model: only the user's unqualified yes deletes, and it deletes the
        // ids they were shown. See `deletion_confirmation`.
        //
        // Whatever the user said, the held deletes end with their message: a
        // yes or no answers them, and anything else lets them lapse. Their
        // edges are removed either way, so a later message can never reach
        // them.
        if let Some(asked) = held_deletion_message(&messages) {
            let (asked_id, targets) = asked;
            let answer = pending_deletion_answer(&messages);
            if let Some(answer) = answer {
                self.answer_deletion_confirmation(&node_id, &targets, answer)
                    .await;
            }
            chat_messages::clear_pending_deletions(&self.inner.node_service, &asked_id, &targets)
                .await;
            if answer.is_some() {
                self.end_turn(&node_id).await;
                return;
            }
        }

        let prior_writes = prior_writes_from_history(&messages);
        let prior_turns = prior_turns_from_history(&messages);
        let offered_options = opening_options_on_offer(&messages);
        let opening_text = application_opening_text(&messages);
        let history = node_history_from_messages(messages);
        if history.is_empty() {
            tracing::warn!(node_id, "ai-chat history empty — skipping turn");
            if let Err(e) = self
                .write_ai_chat_turn_status(&node_id, AiChatTurnStatus::Idle)
                .await
            {
                tracing::warn!(node_id, error = %e, "failed to reset ai-chat status to idle");
            }
            self.end_turn(&node_id).await;
            return;
        }

        // Separate the user message (last) from the prior history.
        let user_message = match history.last() {
            Some(m) if m.role == Role::User => m.content.clone(),
            _ => {
                tracing::warn!(node_id, "ai-chat last message is not from user — skipping");
                if let Err(e) = self
                    .write_ai_chat_turn_status(&node_id, AiChatTurnStatus::Idle)
                    .await
                {
                    tracing::warn!(node_id, error = %e, "failed to reset ai-chat status to idle");
                }
                self.end_turn(&node_id).await;
                return;
            }
        };
        let mut prior_history: Vec<ChatMessage> = history[..history.len() - 1].to_vec();

        // What the chat pins (ADR-090 §4). The nodes it is about are stated
        // last, next to the message they are read against, on every turn:
        // unlike what a turn looked up, they do not age out of the
        // conversation. (Within one long turn the record can still be folded
        // into a history summary with everything else; the next turn states
        // it again.) Its skills go to routing, below.
        let pins = chat_pins::load_chat_pins(&self.inner.node_service, &node_id).await;
        prior_history.extend(chat_pins::pinned_nodes_message(&pins.nodes));

        // What a turn asks the user, it asks on a card in this chat; the
        // questions it leaves unanswered are dropped, and their cards ended,
        // however the turn ends.
        let turn_id = uuid::Uuid::new_v4().to_string();
        let confirmer =
            self.confirmer_for_turn(&node_id, &turn_id, cancel.clone(), origin.is_interactive());
        let _turn_questions = TurnQuestions {
            service: self.clone(),
            chat_node_id: node_id.clone(),
            turn_id: turn_id.clone(),
        };
        let service = self.get_service(confirmer).await;

        // Refresh workspace context before creating the session.
        //
        // Schema retrieval embeds the blended query, NOT `user_message` alone —
        // passing the bare message here is the regression this call site exists
        // to avoid, and it fails silently (retrieval just gets worse). See
        // `schema_retrieval_query`.
        let emb = self.inner.embedding_service.read().await.clone();
        let retrieval_query = schema_retrieval_query(&prior_history, &user_message);
        // The entity tier gets the CURRENT MESSAGE, not the blend. Blending
        // helps an embedding resolve a pronoun to its antecedent; it only
        // starves a lexical name lookup, whose token budget the prior turns
        // would consume before reaching the name.
        let ctx = build_workspace_context(
            &self.inner.node_service,
            emb,
            Some(&retrieval_query),
            Some(&user_message),
        )
        .await;

        // Create an ephemeral session seeded with prior history.
        let session_id = service.create_session(None, prior_history).await;

        if let Ok((ctx_str, mentioned_entities)) = ctx {
            service.set_session_context(&session_id, ctx_str).await;
            // What the prompt lists as already existing, handed to the
            // tool-execution path so a create that duplicates it is refused
            // rather than left to the model to notice.
            if !mentioned_entities.is_empty() {
                service
                    .set_session_mentioned_entities(&session_id, mentioned_entities)
                    .await;
            }
        }

        // Carry the currently active model's cached routing-probe verdict
        // onto this session (see `load_model_and_collect_events`'s OpenAI-compat
        // branch, where the probe runs and this flag is set).
        if *self.inner.shared.active_model_routing_disabled.lock().await {
            service
                .set_session_routing_disabled(&session_id, true)
                .await;
        }

        // A pinned skill is a Stage-2 candidate on every routed turn of this
        // chat, beside what retrieval finds, and Stage 1 is told what the
        // chat pins (ADR-090 §5).
        if !pins.skills.is_empty() {
            let subjects = pins
                .nodes
                .iter()
                .map(|node| PinnedSubject {
                    title: node.title.clone(),
                    node_type: node.node_type.clone(),
                })
                .collect();
            service
                .set_session_pins(&session_id, pins.skills, subjects)
                .await;
        }
        if !offered_options.is_empty() {
            service
                .set_session_offered_options(&session_id, offered_options)
                .await;
        }
        // The ids the application wrote into the opening message are real: a
        // reply may link the node the chat is about.
        if !opening_text.is_empty() {
            service
                .ground_session_opening_message(&session_id, &opening_text)
                .await;
        }

        // Seed the deterministic duplicate guard with what earlier turns wrote
        // (read above, alongside the history). The prompt note built from the
        // same record tells the model the work is done; this makes the
        // tool-execution path enforce it regardless of whether the model heeds
        // that note.
        if !prior_writes.is_empty() {
            service
                .set_session_prior_writes(&session_id, prior_writes)
                .await;
        }
        if !agreements_asked.is_empty() {
            service
                .set_session_agreements_asked(&session_id, agreements_asked)
                .await;
        }

        // How earlier turns ended, for the one-clarification-per-intent
        // contract. The rebuilt history carries only their text.
        if !prior_turns.is_empty() {
            service
                .set_session_prior_turns(&session_id, prior_turns)
                .await;
        }

        let token_tx = self.inner.token_tx.clone();
        let node_id2 = node_id.clone();

        let send_fut = service.send_message(
            &session_id,
            &user_message,
            move |_status: LocalAgentStatus| {},
            move |chunk: StreamingChunk| {
                // `Done` is conveyed via the turn result, not a wire chunk.
                // `Reasoning` is intentionally not streamed live (it is captured
                // and surfaced via the persisted message; see issue design):
                // skip it here so the live answer stream stays clean.
                if !matches!(
                    chunk,
                    StreamingChunk::Done { .. } | StreamingChunk::Reasoning { .. }
                ) {
                    let mut proto = streaming_chunk_to_proto(chunk);
                    proto.node_id = Some(node_id2.clone());
                    // Ignore send errors — no subscribers connected is fine.
                    let _ = token_tx.send(proto);
                }
            },
        );

        // Race inference against the cancellation token.
        // `needs_idle_reset`: append_assistant_message sets status: idle on success,
        // so only cancelled/failed paths need an explicit reset.
        let needs_idle_reset;

        // Captured only on the `Err` arm below so the post-select match can
        // tell "inference failed" apart from "cancelled" — both collapse to
        // `turn_result: None`, but only the former is a failure that must be
        // surfaced on the node (a cancellation is an intentional user action,
        // not an error worth a visible message).
        let mut turn_error: Option<InferenceError> = None;

        let turn_result = tokio::select! {
            result = send_fut => {
                match result {
                    Ok(r) => Some(r),
                    Err(e) => {
                        tracing::warn!(node_id, error = %e, "inference turn failed");
                        let _ = self.inner.token_tx.send(AgentChunk {
                            chunk_type: "error".to_string(),
                            error_message: Some(e.to_string()),
                            node_id: Some(node_id.clone()),
                            ..Default::default()
                        });
                        turn_error = Some(e);
                        None
                    }
                }
            },
            () = cancel.cancelled() => {
                tracing::info!(node_id, "ai-chat turn cancelled");
                let _ = self.inner.token_tx.send(AgentChunk {
                    chunk_type: "cancelled".to_string(),
                    node_id: Some(node_id.clone()),
                    ..Default::default()
                });
                None
            }
        };

        // End the ephemeral session.
        service.end_session(&session_id).await;

        match turn_result {
            Some(mut result) => {
                // Emit done chunk to subscribers.
                let _ = self.inner.token_tx.send(AgentChunk {
                    chunk_type: "done".to_string(),
                    prompt_tokens: Some(result.usage.prompt_tokens as i32),
                    completion_tokens: Some(result.usage.completion_tokens as i32),
                    node_id: Some(node_id.clone()),
                    ..Default::default()
                });

                let completed_writes = completed_writes_from(&result.tool_calls_made);

                let asked = schema_agreements_asked(&result.tool_calls_made);
                if !asked.is_empty() {
                    self.inner
                        .agreements_asked
                        .lock()
                        .await
                        .insert(node_id.clone(), asked);
                }

                // A turn that creates two or more schemas but never links any of
                // them together is a silent, valid outcome (see
                // `unlinked_pair_note`) — surface it to the user rather than let
                // it pass unremarked.
                if let Some(note) =
                    unlinked_pair_note(&self.inner.node_service, &completed_writes).await
                {
                    result.response.push_str(&note);
                }

                // Append assistant message; also atomically sets status: idle.
                // `AgentTurnResult` is the authoritative current-turn output: every
                // return path (normal, no-tools-final, synthesized fallback, empty)
                // sets `response`/`reasoning` for *this* turn. Using it directly avoids
                // a session-history scan that, on the fallback branches (which do not
                // push an assistant message), could surface a *previous* turn's
                // content/reasoning instead.
                match self
                    .append_assistant_message(
                        &node_id,
                        &result.response,
                        AssistantRecord {
                            reasoning: result.reasoning.as_deref(),
                            completed_writes,
                            resolved_entities: resolved_entities_from(&result.tool_calls_made),
                            clarify: result.clarify.as_ref(),
                            outcome: Some(result.outcome()),
                        },
                    )
                    .await
                {
                    Ok(()) => needs_idle_reset = false,
                    Err(failure) => {
                        tracing::warn!(node_id, error = %failure, "failed to append assistant message");
                        needs_idle_reset = match failure {
                            // The reply is stored with its record or not at
                            // all, so nothing of it remains: say so in the
                            // chat rather than leave the message unanswered.
                            AppendFailure::NotStored(_) => {
                                self.post_unsaved_reply_notice(&node_id).await
                            }
                            // The reply is stored; only the idle status is
                            // missing. Nothing to add to the chat.
                            AppendFailure::StatusNotWritten(_) => true,
                        };
                    }
                }
            }
            None => {
                match turn_error {
                    Some(e) => {
                        // A turn whose inference call failed (context window
                        // exceeded, engine error, ...) must fail *visibly* —
                        // ADR-062's "refuse loudly, don't clamp silently"
                        // principle, applied here at the per-turn level, not
                        // just at model load. Recording nothing and quietly
                        // resetting to "idle" is indistinguishable, to any
                        // caller polling this node (or the frontend, which
                        // only renders `user`/`assistant` messages), from a
                        // turn that is still running — the exact opaque
                        // failure ADR-062 says is worse than an actionable
                        // one. Appending an assistant-role message reuses the
                        // one existing "turn produced visible output"
                        // convention (`assistant_count` polling,
                        // frontend rendering) rather than inventing a second,
                        // differently-handled channel for errors.
                        // This text becomes a normal `role: "assistant"` history
                        // entry, so a later turn's model call sees it like any
                        // other prior reply (`node_history_from_messages`,
                        // `terse_assistant_facts` — the latter returns `None`
                        // here since `completed_writes` is empty, so it cannot
                        // trip the cross-turn duplicate-write guard). Accepted
                        // rather than filtered out or specially tagged: the two
                        // existing safety nets already cover it — unbounded
                        // history growth is bounded by `maybe_summarize_history`
                        // the same as any other turn, and a model that sees its
                        // own stated failure is exactly the context it needs to
                        // avoid repeating the same failing action blindly. It
                        // carries no outcome: no turn produced it, so the
                        // clarification contract skips it
                        // (`prior_turns_from_history`).
                        let error_text = format!("This turn failed and could not complete: {e}");
                        match self
                            .append_assistant_message(
                                &node_id,
                                &error_text,
                                AssistantRecord::default(),
                            )
                            .await
                        {
                            Ok(()) => needs_idle_reset = false,
                            Err(append_err) => {
                                tracing::warn!(
                                    node_id,
                                    error = %append_err,
                                    "failed to append error message after inference failure"
                                );
                                needs_idle_reset = true;
                            }
                        }
                    }
                    None => {
                        // Cancelled — an intentional user action, not a
                        // failure; no visible message, matching the
                        // `"cancelled"` chunk already sent above.
                        needs_idle_reset = true;
                    }
                }
            }
        }

        if needs_idle_reset {
            if let Err(e) = self
                .write_ai_chat_turn_status(&node_id, AiChatTurnStatus::Idle)
                .await
            {
                tracing::warn!(node_id, error = %e, "failed to reset ai-chat status to idle");
            }
        }

        self.end_turn(&node_id).await;
        tracing::info!(node_id, "ai-chat turn complete");

        // Release the idle gate before considering titling, so the titler sees
        // an idle model rather than waiting on this very turn.
        drop(active_turn);

        self.maybe_generate_title(&node_id).await;
    }

    /// Reply to a yes or no on a delete confirmation, deleting on a yes.
    async fn answer_deletion_confirmation(
        &self,
        node_id: &str,
        targets: &[PendingDeletion],
        answer: DeletionAnswer,
    ) {
        let text = match answer {
            DeletionAnswer::Confirmed => {
                let outcome =
                    deletion_confirmation::execute_confirmed(&self.inner.node_service, targets)
                        .await;
                tracing::info!(
                    node_id,
                    deleted = outcome.deleted.len(),
                    already_gone = outcome.already_gone.len(),
                    stopped = ?outcome.stopped,
                    "confirmed agent delete ran"
                );
                deletion_confirmation::confirmed_deletion_text(&outcome)
            }
            DeletionAnswer::Declined => deletion_confirmation::DECLINED_TEXT.to_string(),
        };

        let _ = self.inner.token_tx.send(AgentChunk {
            chunk_type: "done".to_string(),
            prompt_tokens: Some(0),
            completion_tokens: Some(0),
            node_id: Some(node_id.to_string()),
            ..Default::default()
        });

        if let Err(failure) = self
            .append_assistant_message(
                node_id,
                &text,
                // A deleted node leaves nothing for a `wrote` edge to point
                // at, so the reply's text is the record of the delete.
                AssistantRecord {
                    outcome: Some(AiChatTurnOutcome::Acted),
                    ..Default::default()
                },
            )
            .await
        {
            tracing::warn!(node_id, error = %failure, "failed to append delete confirmation reply");
            let needs_idle_reset = match failure {
                AppendFailure::NotStored(_) => self.post_unsaved_reply_notice(node_id).await,
                AppendFailure::StatusNotWritten(_) => true,
            };
            if needs_idle_reset {
                if let Err(e) = self
                    .write_ai_chat_turn_status(node_id, AiChatTurnStatus::Idle)
                    .await
                {
                    tracing::warn!(node_id, error = %e, "failed to reset ai-chat status to idle");
                }
            }
        }
    }

    /// Say in the chat that a turn's reply could not be stored, which also
    /// marks the turn finished. Returns whether the chat still needs its
    /// status reset (the notice itself could not be stored either).
    ///
    /// The turn's own writes have already run and the notice carries no
    /// `wrote` edges, so it says so: neither the user nor the next turn
    /// should repeat them. The cause stays in the log.
    async fn post_unsaved_reply_notice(&self, node_id: &str) -> bool {
        self.append_assistant_message(node_id, UNSAVED_REPLY_NOTICE, AssistantRecord::default())
            .await
            .is_err()
    }

    /// Title this chat in the background if it still needs one.
    ///
    /// Called only from the tail of [`Self::run_ai_chat_turn`], which is the
    /// daemon-driven native turn path the AI-Chat UI drives. That placement is
    /// the scope guard: a terminal chat (`ai-chat-pty`) holds no messages and
    /// never runs this path (see `capture_service`), so an external agent's
    /// conversation is not titled here — it carries a `summary` instead.
    ///
    /// Spawned rather than awaited: a turn is finished once its reply is
    /// stored, and titling must not hold the turn's task open or delay the
    /// next one.
    async fn maybe_generate_title(&self, node_id: &str) {
        // Cheap pre-check on the common path — most turns are on chats that
        // are already titled, and that costs one read rather than a spawn.
        let Ok(Some(node)) = self.inner.node_service.get_node(node_id).await else {
            return;
        };
        let Ok(chat) = AiChatNativeNode::from_node(node) else {
            return;
        };
        if !ai_chat_title::is_untitled(&chat.envelope.content) {
            return;
        }

        let node_service = self.inner.node_service.clone();
        let shared = self.inner.shared.clone();
        let shutdown = self.inner.shutdown_token.clone();
        let node_id = node_id.to_string();

        tokio::spawn(async move {
            // Wait for the model to be genuinely quiet, not merely between two
            // of the user's messages.
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = shared.idle_gate().wait_for_idle_stable(TITLE_QUIET_PERIOD) => {}
            }

            // Re-read after the wait: the conversation moved on while we
            // waited, and the user may have titled it themselves.
            let Ok(Some(node)) = node_service.get_node(&node_id).await else {
                return;
            };
            let Ok(chat) = AiChatNativeNode::from_node(node) else {
                return;
            };
            let Ok(messages) = chat_messages::load_messages(&node_service, &node_id).await else {
                return;
            };
            if !ai_chat_title::needs_title(&chat, &messages) {
                return;
            }

            let engine = shared.engine().await;
            let Some(title) = ai_chat_title::generate_title(&engine, &chat, &messages).await else {
                return;
            };

            match ai_chat_title::write_title_if_still_untitled(&node_service, &node_id, &title)
                .await
            {
                Ok(true) => tracing::info!(node_id, %title, "generated ai-chat title"),
                Ok(false) => {}
                Err(e) => tracing::warn!(node_id, error = %e, "failed to write ai-chat title"),
            }
        });
    }

    /// Scan for ai-chat nodes stuck in `status: 'processing'` at daemon startup
    /// and retry their turns (handles daemon restart mid-turn).
    async fn recover_stuck_turns(&self) {
        // No question survives a restart: every card this daemon wrote that is
        // still pending, in any chat, cannot be answered any more.
        self.inner.chat_cards.cancel_all_local_pending().await;
        // Recovery is about a turn left running, not about a list: a chat
        // archived mid-turn is recovered like any other. Only a native chat
        // takes turns.
        let filter = NodeFilter::new()
            .with_node_type(
                nodespace_core::models::CoreNodeType::AiChatNative
                    .as_str()
                    .to_string(),
            )
            .with_include_archived(true);

        let nodes = match self.inner.node_service.query_nodes(filter).await {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(error = %e, "recovery scan failed");
                return;
            }
        };

        for node in nodes {
            let node_id = node.id.clone();
            let ai_chat = match AiChatNativeNode::from_node(node) {
                Ok(c) => c,
                Err(_) => continue,
            };
            if ai_chat.turn_status != AiChatTurnStatus::Processing {
                continue;
            }
            // Verify last message is from user before retrying.
            let is_trailing_user = self.last_message_is_from_user(&node_id).await;

            if is_trailing_user {
                tracing::info!(node_id = %node_id, "recovering stuck ai-chat turn");
                let Some(cancel) = self.begin_turn(&node_id).await else {
                    continue;
                };
                let this = self.clone();
                tokio::spawn(async move {
                    // Recovered after a restart: no one is known to be there to answer.
                    this.run_ai_chat_turn(node_id, cancel, TurnOrigin::Recovered)
                        .await;
                });
            } else {
                // Stuck in processing but no trailing user message — reset to idle.
                // This is the recovery sweep for already-stuck nodes, so a silent
                // failure here means recovery quietly did not happen and the node
                // stays stuck across restarts with nothing in the log to find it by.
                if let Err(e) = self
                    .write_ai_chat_turn_status(&node_id, AiChatTurnStatus::Idle)
                    .await
                {
                    tracing::warn!(
                        node_id,
                        error = %e,
                        "failed to reset stuck ai-chat node to idle during recovery"
                    );
                }
            }
        }
    }

    // ---------------------------------------------------------------------------
    // Node write helpers
    // ---------------------------------------------------------------------------

    /// Write the chat's `turn_status`.
    ///
    /// A patch of that one field: the update merges it into the stored
    /// properties, so nothing else on the node is rewritten.
    ///
    /// Retries on version conflict: the frontend writes to the same node
    /// (setting `processing`, choosing a model), so a conflict here
    /// is an ordinary race, not a fault. Giving up early would drop the
    /// turn's terminal status write and strand the node in `processing`
    /// forever.
    async fn write_ai_chat_turn_status(
        &self,
        node_id: &str,
        turn_status: AiChatTurnStatus,
    ) -> Result<(), String> {
        for attempt in 0..MAX_WRITE_ATTEMPTS {
            let node = self
                .inner
                .node_service
                .get_node(node_id)
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("node {node_id} not found"))?;

            let update = NodeUpdate::new()
                .with_properties(serde_json::json!({ "turn_status": turn_status }));
            match self
                .inner
                .node_service
                .update_node(node_id, node.version, update)
                .await
            {
                Ok(_) => return Ok(()),
                // Only a lost race is retryable. A deterministic fault (invalid
                // update, database error) fails the same way every attempt, so
                // retrying it just burns the budget in a tight loop and buries
                // the real cause behind a generic exhaustion message.
                Err(NodeServiceError::VersionConflict { .. })
                    if attempt + 1 < MAX_WRITE_ATTEMPTS =>
                {
                    tracing::debug!(
                        node_id,
                        attempt,
                        "version conflict writing ai-chat turn_status, retrying"
                    );
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Err(format!(
            "failed to write ai-chat turn_status for {node_id} after {MAX_WRITE_ATTEMPTS} attempts"
        ))
    }

    /// Append an assistant message to the chat, then mark the turn finished.
    ///
    /// The message is one node, created as the chat's last child, with the
    /// edges recording what the turn did (see [`chat_messages`]). The agent
    /// session is rebuilt from the stored conversation on every turn, so the
    /// `wrote` edges are the only durable evidence that the turn's writes
    /// happened; without them the next turn can re-execute an instruction it
    /// already satisfied.
    ///
    /// The status write comes last: `idle` is what lets the next message in,
    /// and by then the reply and its edges are stored.
    async fn append_assistant_message(
        &self,
        node_id: &str,
        content: &str,
        record: AssistantRecord<'_>,
    ) -> Result<(), AppendFailure> {
        let AssistantRecord {
            reasoning,
            completed_writes,
            resolved_entities,
            clarify,
            outcome,
        } = record;
        chat_messages::append_message(
            &self.inner.node_service,
            node_id,
            NewMessage {
                role: AiChatMessageRole::Assistant,
                content,
                reasoning,
                outcome,
                options: clarify.map(|c| c.options.as_slice()).unwrap_or_default(),
                completed_writes: &completed_writes,
                resolved_entities: &resolved_entities,
                pending_deletions: clarify
                    .map(|c| c.pending_deletions.as_slice())
                    .unwrap_or_default(),
            },
        )
        .await
        .map_err(|e| AppendFailure::NotStored(e.to_string()))?;

        self.write_ai_chat_turn_status(node_id, AiChatTurnStatus::Idle)
            .await
            .map_err(AppendFailure::StatusNotWritten)
    }
}

/// Why [`LocalAgentServiceImpl::append_assistant_message`] failed: the two
/// leave the chat in different states.
#[derive(Debug)]
enum AppendFailure {
    /// The reply, with its record, was not stored.
    NotStored(String),
    /// The reply is stored; the chat's idle status was not written.
    StatusNotWritten(String),
}

impl std::fmt::Display for AppendFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotStored(e) => write!(f, "reply not stored: {e}"),
            Self::StatusNotWritten(e) => write!(f, "reply stored, status not written: {e}"),
        }
    }
}

/// What the chat shows when a turn's reply could not be stored.
const UNSAVED_REPLY_NOTICE: &str = "This turn's reply could not be saved. Changes it made may \
     already have been applied, so check before repeating them.";

// ---------------------------------------------------------------------------
// gRPC trait implementation
// ---------------------------------------------------------------------------

#[tonic::async_trait]
impl GrpcLocalAgentService for LocalAgentServiceImpl {
    type SubscribeTokenStreamStream = ReceiverStream<Result<AgentChunk, Status>>;

    async fn subscribe_token_stream(
        &self,
        request: Request<SubscribeTokenStreamRequest>,
    ) -> Result<Response<Self::SubscribeTokenStreamStream>, Status> {
        let this = self.route(&request).await?;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<AgentChunk, Status>>(128);
        let mut broadcast_rx = this.inner.token_tx.subscribe();

        tokio::spawn(async move {
            loop {
                match broadcast_rx.recv().await {
                    Ok(chunk) => {
                        if tx.send(Ok(chunk)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(n, "SubscribeTokenStream subscriber lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            tracing::debug!("SubscribeTokenStream: client disconnected");
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn cancel_turn(
        &self,
        request: Request<CancelTurnRequest>,
    ) -> Result<Response<CancelTurnResponse>, Status> {
        let this = self.route(&request).await?;
        let node_id = request.into_inner().node_id;
        let tokens = this.inner.turn_tokens.lock().await;
        if let Some(token) = tokens.get(&node_id) {
            token.cancel();
            tracing::info!(node_id, "ai-chat turn cancelled");
        }
        Ok(Response::new(CancelTurnResponse {}))
    }

    async fn describe_tool_approval(
        &self,
        request: Request<DescribeToolApprovalRequest>,
    ) -> Result<Response<DescribeToolApprovalResponse>, Status> {
        let this = self.route(&request).await?;
        let node_id = request.into_inner().node_id;
        let preview = tool_approval::preview(
            &this.inner.node_service,
            this.inner.approval_key.as_deref().ok(),
            &node_id,
        )
        .await
        .map_err(approval_status)?;
        Ok(Response::new(DescribeToolApprovalResponse {
            node_id: preview.node_id,
            name: preview.name,
            description: preview.description,
            kind: preview.kind.bucket().to_string(),
            binding_json: preview.binding_json,
            parameter_schema_json: preview.parameter_schema_json,
            credentials: preview.credentials,
            target: preview.target,
            program: preview.program,
            program_warning: preview.program_warning,
            code: preview.code,
            digest: preview.digest,
            approved: preview.approved,
        }))
    }

    async fn approve_tool(
        &self,
        request: Request<ApproveToolRequest>,
    ) -> Result<Response<ApproveToolResponse>, Status> {
        // Judged before the request is routed or read, like an answer to a
        // confirmation: a program the daemon started for a tool must not approve
        // a tool.
        if !crate::services::remote_confirmation::peer_allowed(
            &*self.inner.answer_gate,
            &request,
            "approve a tool",
        ) || !crate::services::remote_confirmation::peer_signed_for(
            &*self.inner.peer_signature,
            &request,
            crate::peer_signature::Scope::ApproveTool,
        ) {
            return Err(Status::permission_denied(
                "this client may not approve a tool",
            ));
        }
        let this = self.route(&request).await?;
        let req = request.into_inner();
        this.approve_tool_checked(&req.node_id, &req.digest).await?;
        Ok(Response::new(ApproveToolResponse {}))
    }

    async fn answer_confirmation(
        &self,
        request: Request<AnswerConfirmationRequest>,
    ) -> Result<Response<AnswerConfirmationResponse>, Status> {
        // The peer is judged BEFORE the request is routed or read, so a refused
        // peer sees the same answer whatever database header it sent. The pid is
        // the kernel's for the socket; a transport with none (a Windows named
        // pipe) gives `None`, which the gate refuses.
        let peer_pid = crate::services::remote_confirmation::peer_pid(&request);
        self.check_answer_peer(peer_pid)?;
        if !crate::services::remote_confirmation::peer_signed_for(
            &*self.inner.peer_signature,
            &request,
            crate::peer_signature::Scope::AnswerConfirmation,
        ) {
            return Err(Status::permission_denied(
                "this client may not answer a confirmation",
            ));
        }
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let accepted = this.answer_confirmation_from(
            peer_pid,
            &Answer {
                request_id: req.request_id,
                chat_node_id: req.node_id,
                digest: req.digest,
                allow: req.allow,
            },
        )?;
        Ok(Response::new(AnswerConfirmationResponse { accepted }))
    }

    async fn open_bound_chat(
        &self,
        request: Request<OpenBoundChatRequest>,
    ) -> Result<Response<OpenBoundChatResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let model = ChatModel {
            provider: req.provider,
            model: req.model,
        };
        let chat_id = bound_chat::open_bound_chat(&this.inner.node_service, &req.node_id, model)
            .await
            .map_err(|error| match error {
                BoundChatError::NodeNotFound(_) => Status::not_found(error.to_string()),
                BoundChatError::NotSupported { .. } => Status::invalid_argument(error.to_string()),
                BoundChatError::Service(_) => Status::internal(error.to_string()),
            })?;
        Ok(Response::new(OpenBoundChatResponse { chat_id }))
    }

    async fn get_status(
        &self,
        request: Request<GetLocalStatusRequest>,
    ) -> Result<Response<LocalAgentStatusResponse>, Status> {
        // Routed: idle-vs-streaming is a fact about the targeted database's
        // turns. The model identity and window below come from the
        // process-global engine and read the same from any database.
        let this = self.route(&request).await?;
        // Scoped so the turn map is not held across the reads below: they are
        // process-global state this database's turns never touch, and holding
        // its map meanwhile would block that database starting or finishing a
        // turn for the length of a status poll.
        let status = {
            let tokens = this.inner.turn_tokens.lock().await;
            if tokens.is_empty() {
                LocalAgentStatus::Idle
            } else {
                LocalAgentStatus::Streaming
            }
        };
        let status_json = serde_json::to_string(&status)
            .map_err(|e| Status::internal(format!("Failed to serialize status: {e}")))?;

        // Report the loaded model's real geometry alongside the activity status,
        // from the snapshot taken at engine-swap time. Deliberately NOT queried
        // live: `model_spec()` reaches a `std::sync::Mutex` held for the whole
        // of a generation, so a live call would block a tokio worker for the
        // length of a turn — the exact hang a status poller would trip over.
        let spec = self.inner.shared.loaded_model_spec.lock().await.clone();
        // Report the catalog id the model was loaded BY, not the resolved GGUF
        // path the engine reports. Callers compare this against the id they
        // asked for ("gemma-4-e4b-q4km"), which no path substring matches.
        let active_model_id = self.inner.shared.active_model_id.lock().await.clone();
        // The id and the window degrade independently. A snapshot that failed
        // or timed out costs the window, not the identity: `active_model_id` is
        // set by the same swap and is still authoritative, so a loaded model
        // keeps reporting itself with `granted_n_ctx == 0` (window unknown)
        // rather than vanishing into "nothing loaded".
        let (model_id, granted_n_ctx) = match spec {
            Some(spec) => (
                active_model_id.unwrap_or(spec.model_id),
                spec.context_window,
            ),
            None => (active_model_id.unwrap_or_default(), 0),
        };

        Ok(Response::new(LocalAgentStatusResponse {
            status_json,
            model_id,
            granted_n_ctx,
        }))
    }

    type EnsureModelReadyStream = ReceiverStream<Result<ModelLoadProgressEvent, Status>>;

    async fn ensure_model_ready(
        &self,
        request: Request<EnsureModelReadyRequest>,
    ) -> Result<Response<Self::EnsureModelReadyStream>, Status> {
        let this = self.route(&request).await?;
        let model_id = request.into_inner().model_id;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<ModelLoadProgressEvent, Status>>(16);

        // Cloned so the load runs in its own task and streams events to `tx`
        // as each phase happens, rather than the caller awaiting the whole
        // load before anything is sent (which is what made a slow phase like
        // integrity verification read as a frozen "preparing model" — no
        // event arrived until it was already over).
        let tx_for_panic = tx.clone();
        let model_id_for_panic = model_id.clone();
        let join_handle = tokio::spawn(async move {
            this.load_model_and_collect_events(&model_id, Some(&tx))
                .await;
        });
        tokio::spawn(async move {
            // A detached task's panic does not propagate to this stream —
            // unlike the caller `.await`-ing the load directly (the
            // pre-refactor shape), a panic here would otherwise just drop
            // `tx` and close the stream with no terminal event. The Tauri
            // command on the other end treats a closed stream with no
            // "ready"/"error" event as a *successful* (inert) call, so a
            // silent close would misreport a crash as success. Surface it
            // as an explicit "error" event instead.
            if let Err(join_err) = join_handle.await {
                let _ = tx_for_panic
                    .send(Ok(ModelLoadProgressEvent {
                        event_type: "error".to_string(),
                        model_id: model_id_for_panic,
                        error_message: Some(format!("Model load task failed: {join_err}")),
                        ..Default::default()
                    }))
                    .await;
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn list_models(
        &self,
        request: Request<ListModelsRequest>,
    ) -> Result<Response<ListModelsResponse>, Status> {
        let this = self.route(&request).await?;
        let force_refresh = request.into_inner().force_refresh;

        // A missing local model manager contributes no GGUF catalog rows rather
        // than failing the whole listing — the OpenAI-compatible catalog below
        // is independent of it and must still be usable.
        let mut models = match self.model_manager() {
            Some(manager) => manager
                .list()
                .await
                .map_err(|e| Status::internal(format!("Failed to list models: {e}")))?,
            None => Vec::new(),
        };

        models.extend(this.discover_openai_compat_models(force_refresh).await);

        let entries = models
            .into_iter()
            .map(|m| {
                let status_json = serde_json::to_string(&m.status).unwrap_or_default();
                let backend = m.backend.as_wire_str().to_string();
                ModelEntry {
                    id: m.id,
                    name: m.name,
                    backend,
                    status_json,
                    size_bytes: m.size_bytes as i64,
                    quantization: m.quantization,
                    min_memory_gb: m.min_memory_gb as u32,
                }
            })
            .collect();

        Ok(Response::new(ListModelsResponse { models: entries }))
    }

    type DownloadModelStream = ReceiverStream<Result<ModelLoadProgressEvent, Status>>;

    async fn download_model(
        &self,
        request: Request<DownloadModelRequest>,
    ) -> Result<Response<Self::DownloadModelStream>, Status> {
        let model_id = request.into_inner().model_id;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<ModelLoadProgressEvent, Status>>(16);

        let model_id_clone = model_id.clone();
        let manager = self
            .model_manager()
            .ok_or_else(|| Status::unavailable(MODEL_MANAGER_UNAVAILABLE))?
            .clone();

        manager
            .set_progress_callback(
                &model_id,
                download_progress_forwarder(&model_id, tx.clone()),
            )
            .await;

        tokio::spawn(async move {
            match manager.download(&model_id_clone).await {
                Ok(()) => {
                    let _ = tx
                        .send(Ok(ModelLoadProgressEvent {
                            event_type: "ready".to_string(),
                            model_id: model_id_clone.clone(),
                            ..Default::default()
                        }))
                        .await;
                }
                Err(e) => {
                    let _ = tx
                        .send(Ok(ModelLoadProgressEvent {
                            event_type: "error".to_string(),
                            model_id: model_id_clone.clone(),
                            error_message: Some(e.to_string()),
                            ..Default::default()
                        }))
                        .await;
                }
            }
            drop(tx);

            // Each progress callback holds a `Sender` clone, so the stream
            // above only closes (and the Tauri command awaiting it only
            // returns) once those clones are also dropped. Without this, a
            // completed download's channel is kept open indefinitely by its
            // own now-unused callback, hanging the frontend's await forever.
            // Cleared by model_id, not wholesale, so a concurrent download of
            // a different model is unaffected.
            manager.clear_progress_callback(&model_id_clone).await;
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn delete_model(
        &self,
        request: Request<DeleteModelRequest>,
    ) -> Result<Response<DeleteModelResponse>, Status> {
        let model_id = request.into_inner().model_id;

        // Independent of the model manager's own loaded-guard below: that
        // guard only compares against its own catalog bookkeeping
        // (`loaded_model_id`), which can lag the actual engine on
        // `SharedLocalAgent` -- the engine only swaps lazily, on next
        // inference use. `active_model_id` names whichever model that real
        // engine was last swapped in for, so checking it here catches a
        // still-resident engine even if some future path moves the catalog's
        // own bookkeeping off this model_id without swapping the engine too.
        //
        // Check-then-act, not atomic with the delete below: a concurrent
        // `load_model` for this same id could re-activate it in the gap.
        // Accepted rather than closed with a lock spanning both calls --
        // `GgufModelManager::delete`'s own catalog guard has the identical
        // shape, and closing only this one instance would still leave a
        // caller racing `load_model` against `delete_model` with no true
        // fix; that needs its own design, not a narrower patch here.
        if self.inner.shared.active_model_id.lock().await.as_deref() == Some(model_id.as_str()) {
            return Err(Status::failed_precondition(format!(
                "cannot delete model '{model_id}' while it is the active inference engine"
            )));
        }

        // `model_manager()` is re-checked here (not reused from the guard
        // above, which reads only `active_model_id` and never touches the
        // manager) so `delete` still runs through its own catalog guard --
        // the two guards are independent checks against independent state,
        // not a single check split in two.
        self.model_manager()
            .ok_or_else(|| Status::unavailable(MODEL_MANAGER_UNAVAILABLE))?
            .delete(&model_id)
            .await
            .map_err(|e| Status::internal(format!("Failed to delete model: {e}")))?;
        Ok(Response::new(DeleteModelResponse {}))
    }

    async fn load_model(
        &self,
        request: Request<LoadModelRequest>,
    ) -> Result<Response<LoadModelResponse>, Status> {
        let this = self.route(&request).await?;
        let model_id = request.into_inner().model_id;
        // Checked up front so a missing model manager reports the specific
        // `MODEL_MANAGER_UNAVAILABLE` status, matching every other model-
        // management RPC, rather than falling through into
        // `load_model_and_collect_events`'s own (differently-worded) internal
        // check and error event.
        self.model_manager()
            .ok_or_else(|| Status::unavailable(MODEL_MANAGER_UNAVAILABLE))?;
        // Drive the same eager load-and-swap path `EnsureModelReady` streams
        // (`load_model_and_collect_events` with no live sender just awaits the
        // whole load and returns its events). `GgufModelManager::load()` alone
        // only flips catalog bookkeeping -- the actual `SharedLocalAgent`
        // engine would otherwise only swap lazily, on the next inference use.
        // That gap let `load_model(B)` mark B as loaded in the catalog while
        // the resident engine was still A's, so a following `delete_model(A)`
        // read the catalog's loaded-guard as clear and deleted a file the
        // engine still referenced. Loading the real engine synchronously here,
        // before the catalog is marked loaded, closes that window.
        let events = this.load_model_and_collect_events(&model_id, None).await;
        match events.last() {
            Some(event) if event.event_type == "error" => Err(Status::internal(format!(
                "Failed to load model: {}",
                event
                    .error_message
                    .clone()
                    .unwrap_or_else(|| "unknown error".to_string())
            ))),
            Some(event) if event.event_type == "ready" => Ok(Response::new(LoadModelResponse {})),
            _ => Err(Status::internal(
                "Failed to load model: no terminal event produced",
            )),
        }
    }

    async fn unload_model(
        &self,
        _request: Request<UnloadModelRequest>,
    ) -> Result<Response<UnloadModelResponse>, Status> {
        let manager = self
            .model_manager()
            .ok_or_else(|| Status::unavailable(MODEL_MANAGER_UNAVAILABLE))?;
        // The catalog unload and the engine reset are one step: an install
        // landing between them would leave the new engine reset to a no-op.
        let _swap = self.inner.shared.model_swap.lock().await;
        manager
            .unload()
            .await
            .map_err(|e| Status::internal(format!("Failed to unload model: {e}")))?;
        // model_manager().unload() above only flips catalog bookkeeping
        // (loaded_model_id / status). It has no reference to the actual
        // engine, which lives separately on `shared` -- without this, the
        // multi-GB engine stays resident and keeps serving turns even
        // though the catalog now reports the model as unloaded.
        self.inner.shared.reset_to_noop_engine().await;
        Ok(Response::new(UnloadModelResponse {}))
    }

    async fn cancel_model_download(
        &self,
        request: Request<CancelModelDownloadRequest>,
    ) -> Result<Response<CancelModelDownloadResponse>, Status> {
        let model_id = request.into_inner().model_id;
        self.model_manager()
            .ok_or_else(|| Status::unavailable(MODEL_MANAGER_UNAVAILABLE))?
            .cancel_download(&model_id)
            .await
            .map_err(|e| Status::internal(format!("Failed to cancel download: {e}")))?;
        Ok(Response::new(CancelModelDownloadResponse {}))
    }

    async fn recommended_model(
        &self,
        _request: Request<RecommendedModelRequest>,
    ) -> Result<Response<RecommendedModelResponse>, Status> {
        let model_id = self
            .model_manager()
            .ok_or_else(|| Status::unavailable(MODEL_MANAGER_UNAVAILABLE))?
            .recommended_model()
            .await
            .map_err(|e| Status::internal(format!("Failed to get recommended model: {e}")))?;
        Ok(Response::new(RecommendedModelResponse { model_id }))
    }

    async fn get_system_ram(
        &self,
        _request: Request<GetSystemRamRequest>,
    ) -> Result<Response<GetSystemRamResponse>, Status> {
        let ram_bytes = nodespace_agent::local_agent::model_manager::detect_system_ram();
        Ok(Response::new(GetSystemRamResponse { ram_bytes }))
    }
}

impl LocalAgentServiceImpl {
    /// Query every configured OpenAI-compatible endpoint for the models it
    /// serves, as catalog rows — through a short-TTL cache
    /// (`OPENAI_COMPAT_DISCOVERY_CACHE_TTL`) so repeated `ListModels` calls
    /// (three frontend call sites hit it on mount) don't each re-pay the
    /// endpoint round trip.
    ///
    /// `force_refresh` bypasses a fresh cache hit — set by the explicit
    /// "Refresh remote models" action in Settings — but a stale or absent
    /// cache is always queried live regardless of this flag.
    ///
    /// Endpoints are queried concurrently: they are independent network calls,
    /// and the model selector awaits this whole listing before it can render.
    /// An endpoint that is unreachable or misconfigured contributes nothing
    /// rather than failing the catalog — a user with one dead provider must
    /// still see the models from every other one.
    ///
    /// No single-flight de-duplication on a concurrent cache miss: the lock is
    /// released before the network round trip (so a slow discovery round never
    /// blocks a concurrent cache *hit*), which means two callers racing a cold
    /// cache each run their own discovery round rather than one waiting on the
    /// other's in-flight result. Accepted, not overlooked — it only costs an
    /// extra fan-out on the very first mount; every call after either round
    /// completes is a cache hit.
    async fn discover_openai_compat_models(
        &self,
        force_refresh: bool,
    ) -> Vec<nodespace_nlp_engine::ModelInfo> {
        {
            let cache = self.inner.openai_compat_discovery_cache.lock().await;
            if let Some((fetched_at, models)) = cache.as_ref() {
                if !force_refresh && fetched_at.elapsed() < OPENAI_COMPAT_DISCOVERY_CACHE_TTL {
                    return models.clone();
                }
            }
        }

        let discovered = self.discover_openai_compat_models_uncached().await;

        let mut cache = self.inner.openai_compat_discovery_cache.lock().await;
        *cache = Some((std::time::Instant::now(), discovered.clone()));
        discovered
    }

    /// The actual discovery round `discover_openai_compat_models` caches.
    async fn discover_openai_compat_models_uncached(&self) -> Vec<nodespace_nlp_engine::ModelInfo> {
        use nodespace_nlp_engine::inference::openai_compat_discovery::{
            discover_models_or_empty, discovered_model_info,
        };

        let configs = match self.inner.node_service.database_settings().await {
            Ok((settings, _)) => settings.providers,
            Err(e) => {
                tracing::warn!(error = %e, "failed to read OpenAI-compat configs for discovery");
                return Vec::new();
            }
        };

        let mut lookups = tokio::task::JoinSet::new();
        for config in configs {
            lookups.spawn(async move {
                let models = discover_models_or_empty(&config.base_url, &config.api_key).await;
                models
                    .into_iter()
                    .map(|model| discovered_model_info(&config.id, &config.name, &model))
                    .collect::<Vec<_>>()
            });
        }

        let mut discovered = Vec::new();
        while let Some(result) = lookups.join_next().await {
            match result {
                Ok(rows) => discovered.extend(rows),
                Err(e) => tracing::warn!(error = %e, "OpenAI-compat discovery task failed"),
            }
        }
        discovered
    }

    /// Load a model, both collecting every emitted event (for callers that
    /// want the full sequence, e.g. tests) and — when `live_tx` is provided —
    /// sending each event on it as soon as it happens. With `live_tx`, a model
    /// download also forwards its byte progress on it (via `download`'s
    /// `set_progress_callback`), and the caller sees the "verifying" /
    /// "loading" / "ready" phase transitions in real time instead of only
    /// after the whole load finishes, which is what made "preparing model" read as a hang when
    /// integrity verification took minutes (see `EnsureModelReady`'s use
    /// below).
    async fn load_model_and_collect_events(
        &self,
        model_id: &str,
        live_tx: Option<&tokio::sync::mpsc::Sender<Result<ModelLoadProgressEvent, Status>>>,
    ) -> Vec<ModelLoadProgressEvent> {
        use nodespace_nlp_engine::chat::ChatConfig;
        use nodespace_nlp_engine::inference::local::LlamaChatInferenceEngine;
        use nodespace_nlp_engine::inference::openai_compat::{
            is_openai_compat, parse_openai_compat_id, OpenAiCompatInferenceEngine,
        };

        let mut events = Vec::new();
        macro_rules! emit {
            ($event:expr) => {{
                let event = $event;
                if let Some(tx) = live_tx {
                    let _ = tx.send(Ok(event.clone())).await;
                }
                events.push(event);
            }};
        }

        // OpenAI-compat configs are user-defined (stored in the database's settings
        // node), not part
        // of the model catalog `list()` returns — resolve and branch on them first
        // so they never fall through to the "Unknown model" / GGUF path below.
        if is_openai_compat(model_id) {
            // A discovered model carries its own identifier after the config
            // UUID; without one, fall back to the config's pinned `model`.
            let (config_id, discovered_model) = parse_openai_compat_id(model_id);

            emit!(ModelLoadProgressEvent {
                event_type: "loading".to_string(),
                model_id: model_id.to_string(),
                message: Some("Connecting to OpenAI-compatible endpoint...".to_string()),
                ..Default::default()
            });

            let config = match self.inner.node_service.database_settings().await {
                Ok((settings, _)) => settings.provider(config_id).cloned(),
                Err(e) => {
                    emit!(ModelLoadProgressEvent {
                        event_type: "error".to_string(),
                        model_id: model_id.to_string(),
                        error_message: Some(format!(
                            "Failed to read OpenAI-compatible provider config: {e}"
                        )),
                        ..Default::default()
                    });
                    return events;
                }
            };
            let config = match config {
                Some(c) => c,
                None => {
                    emit!(ModelLoadProgressEvent {
                        event_type: "error".to_string(),
                        model_id: model_id.to_string(),
                        error_message: Some(format!(
                            "No OpenAI-compatible provider config found for '{config_id}'. Check Settings > Integrations."
                        )),
                        ..Default::default()
                    });
                    return events;
                }
            };

            // `model` is the wire-protocol identifier (e.g. "gpt-4o" or
            // "llama3.1:8b"); `name` is only a cosmetic UI label and must never
            // be sent as the request's "model" field — real OpenAI-API and
            // multi-model servers reject or misroute an arbitrary display
            // string. A model discovered via /models wins over the config's
            // pinned value, since it names one of several models the same
            // endpoint serves.
            let model = match discovered_model {
                Some(m) => m.to_string(),
                None if !config.model.is_empty() => config.model.clone(),
                // Only for configs created before the field existed;
                // single-model local servers generally ignore it.
                None => "default".to_string(),
            };
            let engine = Arc::new(OpenAiCompatInferenceEngine::new(
                config.base_url.clone(),
                config.api_key.clone(),
                model.clone(),
            ));
            let swap_guard = self.inner.shared.model_swap.lock().await;
            let swapped = self
                .replace_engine_if_changed(model_id, engine.clone())
                .await;
            // The engine just swapped out may have been the GGUF model the
            // catalog still marks Loaded. Clear that bookkeeping so the
            // catalog does not list a model as resident that no longer is,
            // and so a later Unload cannot reset the remote engine now in use.
            if swapped {
                if let Some(manager) = self.model_manager() {
                    if let Err(e) = manager.unload().await {
                        tracing::warn!(error = %e, "could not clear the local model's loaded state");
                    }
                }
            }
            drop(swap_guard);

            // Routing-reliability probe (Option C): the matrix in
            // `tests/it/live_openai_compat_routing.rs` found Stage-2 candidate
            // injection suppresses tool-calling on some served models,
            // independent of the block's content, and that this is a
            // per-model property rather than a native-vs-served split. Run
            // once per (base_url, model) and cache the verdict on the config
            // rather than paying a generation on every ambiguous turn.
            //
            // Keyed on the resolved `(base_url, model)` pair, NOT on `swapped`.
            // A single-model server config with no `/models` discovery
            // resolves to the same `model_id` regardless of the config's
            // `model` field, so editing that field in Settings can change the
            // served model without `replace_engine_if_changed` seeing a
            // change — `swapped` would then wrongly read as "still the model
            // last probed."
            let this_key = (config.base_url.clone(), model.clone());
            let failure_key: RoutingProbeFailureKey = (
                config_id.to_string(),
                config.base_url.clone(),
                model.clone(),
                config.api_key.clone(),
            );
            let cached_key_matches =
                *self.inner.shared.active_model_routing_key.lock().await == Some(this_key.clone());
            // `None` here means "the probe did not run / could not complete
            // this load" — distinct from a `Some(false)` verdict. Only a
            // `Some` result updates `active_model_routing_key`, so an errored
            // probe is retried on the very next load rather than being
            // mistaken later for an already-probed model.
            let verdict: Option<bool> = if !swapped && cached_key_matches {
                // Same engine AND the same (base_url, model) already probed
                // this load — the cached verdict on `self.inner` still
                // describes this model; no need to touch disk or re-probe.
                let disabled = *self.inner.shared.active_model_routing_disabled.lock().await;
                Some(!disabled)
            } else if let Some(cached) = config.routing_ok.get(&model).copied() {
                // Keyed by the served model, not the config as a whole — one
                // config can discover several models (see the field's doc
                // comment on `OpenAiCompatConfig::routing_ok`), each with its
                // own independent verdict.
                Some(cached)
            } else if self
                .inner
                .shared
                .routing_probe_recently_failed(&failure_key)
                .await
            {
                // The probe already errored or timed out for this exact pair
                // moments ago; re-running it would stall this load for the
                // same bound again. Routing stays enabled, as after the
                // original failure.
                None
            } else {
                // Singleflight: concurrent loads that all found no verdict and
                // no recent failure run one probe between them. The leader
                // records its outcome before releasing, and each waiter
                // re-reads it once it holds the lock.
                let _flight = self.inner.shared.routing_probe_flight.lock().await;
                if *self.inner.shared.active_model_routing_key.lock().await
                    == Some(this_key.clone())
                {
                    let disabled = *self.inner.shared.active_model_routing_disabled.lock().await;
                    Some(!disabled)
                } else if self
                    .inner
                    .shared
                    .routing_probe_recently_failed(&failure_key)
                    .await
                {
                    None
                } else {
                    let hooks = self.inner.shared.routing_probe_hooks();
                    let probe_result = match tokio::time::timeout(
                        hooks.probe_timeout,
                        (hooks.probe)(engine.clone()),
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => Err(nodespace_nlp_engine::InferenceError::Engine(format!(
                            "routing probe exceeded {:?}",
                            hooks.probe_timeout
                        ))),
                    };
                    match probe_result {
                        Ok(routing_ok) => {
                            if !routing_ok {
                                tracing::warn!(
                                    model_id,
                                    base_url = %config.base_url,
                                    served_model = %model,
                                    "Routing probe: Stage-2 candidate injection suppresses \
                                     tool-calling on this served model. Disabling injection for \
                                     this model; routing falls back to the full tool surface."
                                );
                            }
                            if let Err(e) = record_routing_probe_verdict(
                                &self.inner.node_service,
                                config_id,
                                &config.base_url,
                                &model,
                                routing_ok,
                            )
                            .await
                            {
                                tracing::warn!(
                                    error = %e,
                                    model_id,
                                    "failed to persist routing probe verdict; will re-probe next load"
                                );
                            }
                            *self.inner.shared.routing_probe_failure.lock().await = None;
                            // Visible to waiters before the flight lock drops.
                            *self.inner.shared.active_model_routing_disabled.lock().await =
                                !routing_ok;
                            *self.inner.shared.active_model_routing_key.lock().await =
                                Some(this_key.clone());
                            Some(routing_ok)
                        }
                        Err(e) => {
                            // An unmeasured model is not the same as a suppressed
                            // one — do not cache a guess, and do not disable
                            // routing on an engine error that says nothing about
                            // whether injection is safe.
                            tracing::warn!(
                                error = %e,
                                model_id,
                                "routing probe failed to complete; leaving routing enabled for this \
                                 load"
                            );
                            let failed_at = (self.inner.shared.routing_probe_hooks().now)();
                            *self.inner.shared.routing_probe_failure.lock().await =
                                Some((failure_key.clone(), failed_at));
                            None
                        }
                    }
                }
            };
            let routing_disabled = !verdict.unwrap_or(true);
            *self.inner.shared.active_model_routing_disabled.lock().await = routing_disabled;
            *self.inner.shared.active_model_routing_key.lock().await =
                verdict.map(|_| this_key.clone());

            emit!(ModelLoadProgressEvent {
                event_type: "ready".to_string(),
                model_id: model_id.to_string(),
                message: Some(format!("{} ready", config.name)),
                engine_swapped: Some(swapped),
                ..Default::default()
            });

            return events;
        }

        let manager = match self.model_manager() {
            Some(m) => m,
            None => {
                emit!(ModelLoadProgressEvent {
                    event_type: "error".to_string(),
                    model_id: model_id.to_string(),
                    error_message: Some(MODEL_MANAGER_UNAVAILABLE.to_string()),
                    ..Default::default()
                });
                return events;
            }
        };

        let models = match manager.list().await {
            Ok(m) => m,
            Err(e) => {
                emit!(ModelLoadProgressEvent {
                    event_type: "error".to_string(),
                    model_id: model_id.to_string(),
                    error_message: Some(e.to_string()),
                    ..Default::default()
                });
                return events;
            }
        };

        let model = match models.iter().find(|m| m.id == model_id) {
            Some(m) => m,
            None => {
                emit!(ModelLoadProgressEvent {
                    event_type: "error".to_string(),
                    model_id: model_id.to_string(),
                    error_message: Some(format!("Unknown model: {model_id}")),
                    ..Default::default()
                });
                return events;
            }
        };

        {
            let active = self.inner.shared.active_model_id.lock().await;
            if active.as_deref() == Some(model_id) {
                emit!(ModelLoadProgressEvent {
                    event_type: "ready".to_string(),
                    model_id: model_id.to_string(),
                    message: Some(format!("{model_id} already loaded")),
                    engine_swapped: Some(false),
                    ..Default::default()
                });
                return events;
            }
        }

        match &model.status {
            ModelStatus::Loaded | ModelStatus::Ready => {}
            ModelStatus::NotDownloaded | ModelStatus::Error { .. } => {
                emit!(ModelLoadProgressEvent {
                    event_type: "downloading".to_string(),
                    model_id: model_id.to_string(),
                    message: Some(format!("Downloading {model_id}...")),
                    ..Default::default()
                });

                // Byte progress reaches the caller only through a callback
                // registered for this model id. The callback holds a sender
                // clone, so it is cleared again once the download returns.
                if let Some(tx) = live_tx {
                    manager
                        .set_progress_callback(
                            model_id,
                            download_progress_forwarder(model_id, tx.clone()),
                        )
                        .await;
                }
                let downloaded = manager.download(model_id).await;
                if live_tx.is_some() {
                    manager.clear_progress_callback(model_id).await;
                }
                if let Err(e) = downloaded {
                    emit!(ModelLoadProgressEvent {
                        event_type: "error".to_string(),
                        model_id: model_id.to_string(),
                        error_message: Some(format!("Download failed: {e}")),
                        ..Default::default()
                    });
                    return events;
                }
            }
            ModelStatus::Downloading { .. } | ModelStatus::Verifying => {
                emit!(ModelLoadProgressEvent {
                    event_type: "error".to_string(),
                    model_id: model_id.to_string(),
                    error_message: Some(format!(
                        "Model '{model_id}' is currently being downloaded"
                    )),
                    ..Default::default()
                });
                return events;
            }
        }

        let model_path = match manager.model_path(model_id) {
            Ok(p) => p,
            Err(e) => {
                emit!(ModelLoadProgressEvent {
                    event_type: "error".to_string(),
                    model_id: model_id.to_string(),
                    error_message: Some(format!("Failed to resolve model path: {e}")),
                    ..Default::default()
                });
                return events;
            }
        };

        // Only announce a distinct "verifying" phase when a real hash is
        // about to run (cache miss) — this is the case that used to read as
        // a frozen "preparing model" for minutes. A cache hit resolves
        // near-instantly inside `ChatEngine::load_model` below, so it is
        // folded into "loading" rather than flashing a phase the user has no
        // real time to see.
        if let Some(expected_sha256) = &model.sha256 {
            if !nodespace_nlp_engine::config::is_verification_cached(&model_path, expected_sha256) {
                emit!(ModelLoadProgressEvent {
                    event_type: "verifying".to_string(),
                    model_id: model_id.to_string(),
                    message: Some(format!("Verifying {model_id} integrity...")),
                    ..Default::default()
                });
            }
        }

        emit!(ModelLoadProgressEvent {
            event_type: "loading".to_string(),
            model_id: model_id.to_string(),
            message: Some(format!("Loading {model_id}...")),
            ..Default::default()
        });

        let (family, chat_config) = match manager.model_spec_for(model_id) {
            Ok(spec) => {
                let config = ChatConfig {
                    n_ctx: spec.context_window,
                    default_temperature: spec.default_temperature,
                    type_k: spec.type_k,
                    type_v: spec.type_v,
                    ..ChatConfig::default()
                };
                (spec.family, config)
            }
            Err(e) => {
                emit!(ModelLoadProgressEvent {
                    event_type: "error".to_string(),
                    model_id: model_id.to_string(),
                    error_message: Some(format!("Failed to look up model spec: {e}")),
                    ..Default::default()
                });
                return events;
            }
        };

        let model_path_str = model_path.to_string_lossy().to_string();
        let engine_result = tokio::task::spawn_blocking(move || {
            LlamaChatInferenceEngine::load(
                &model_path_str,
                family,
                chat_config,
                nodespace_agent::local_agent::model_manager::expected_sha256_for_path(
                    &model_path_str,
                ),
            )
        })
        .await;

        let engine = match engine_result {
            Ok(Ok(e)) => e,
            Ok(Err(e)) => {
                emit!(ModelLoadProgressEvent {
                    event_type: "error".to_string(),
                    model_id: model_id.to_string(),
                    error_message: Some(format!("Failed to load inference engine: {e}")),
                    ..Default::default()
                });
                return events;
            }
            Err(e) => {
                emit!(ModelLoadProgressEvent {
                    event_type: "error".to_string(),
                    model_id: model_id.to_string(),
                    error_message: Some(format!("Task join error: {e}")),
                    ..Default::default()
                });
                return events;
            }
        };

        let swap_guard = self.inner.shared.model_swap.lock().await;
        if let Err(e) = manager.load(model_id).await {
            // Emitting awaits the live sender, so never do it under the lock.
            drop(swap_guard);
            emit!(ModelLoadProgressEvent {
                event_type: "error".to_string(),
                model_id: model_id.to_string(),
                error_message: Some(format!("Failed to mark model as loaded: {e}")),
                ..Default::default()
            });
            return events;
        }

        self.replace_engine(Arc::new(engine)).await;
        *self.inner.shared.active_model_id.lock().await = Some(model_id.to_string());
        // Native/GGUF path: never probed here (see the field's doc comment),
        // and a previous session's OpenAI-compat probe verdict must not leak
        // onto this model.
        *self.inner.shared.active_model_routing_disabled.lock().await = false;
        *self.inner.shared.active_model_routing_key.lock().await = None;
        *self.inner.shared.routing_probe_failure.lock().await = None;
        drop(swap_guard);

        emit!(ModelLoadProgressEvent {
            event_type: "ready".to_string(),
            model_id: model_id.to_string(),
            message: Some(format!("{model_id} ready")),
            engine_swapped: Some(true),
            ..Default::default()
        });

        events
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn streaming_chunk_to_proto(chunk: StreamingChunk) -> AgentChunk {
    match chunk {
        StreamingChunk::Token { text } => AgentChunk {
            chunk_type: "token".to_string(),
            token_text: Some(text),
            ..Default::default()
        },
        // Reasoning is not streamed live (filtered out before this function in the
        // send callback); it reaches the UI via the persisted message. This arm
        // exists only for exhaustiveness and tags the chunk so any future live
        // consumer can distinguish/ignore it rather than render it as the answer.
        StreamingChunk::Reasoning { text } => AgentChunk {
            chunk_type: "reasoning".to_string(),
            token_text: Some(text),
            ..Default::default()
        },
        StreamingChunk::ToolCallStart { id, name, .. } => AgentChunk {
            chunk_type: "tool_call_start".to_string(),
            tool_call_id: Some(id),
            tool_name: Some(name),
            ..Default::default()
        },
        StreamingChunk::ToolCallArgs { id, args_json } => AgentChunk {
            chunk_type: "tool_call_args".to_string(),
            tool_call_id: Some(id),
            tool_args_json: Some(args_json),
            ..Default::default()
        },
        StreamingChunk::Done { usage } => AgentChunk {
            chunk_type: "done".to_string(),
            prompt_tokens: Some(usage.prompt_tokens as i32),
            completion_tokens: Some(usage.completion_tokens as i32),
            ..Default::default()
        },
        StreamingChunk::Error { message } => AgentChunk {
            chunk_type: "error".to_string(),
            error_message: Some(message),
            ..Default::default()
        },
    }
}

/// Which argument identifies the thing a write acted on, per tool.
///
/// An explicit mapping rather than a probe across likely key names: the write
/// tools do not share one argument shape, and a probe silently degrades to a
/// bare tool name for the ones it does not happen to cover. That is worst
/// exactly where the evidence matters most — `create_nodes_from_markdown`
/// imports a whole subtree, so a repeat duplicates all of it.
///
/// Returning `None` here means "this tool changes graph state but is not
/// described by a single argument"; `create_relationship` is rendered from the
/// edge its result reports instead (see `completed_writes_from`).
fn write_summary_arg(tool: &str) -> Option<&'static [&'static str]> {
    match tool {
        "create_node" | "update_node" | "update_task_status" | "delete_node" => {
            Some(&["content", "title", "id", "node_id"])
        }
        // `create_schema` is keyed on the display name it declares; `update_schema`
        // identifies its target by `schema_id` and has no top-level `name` (the
        // only `name` keys sit nested inside `add_fields[]`, out of reach here).
        "create_schema" => Some(&["name"]),
        "update_schema" => Some(&["schema_id"]),
        "create_nodes_from_markdown" => Some(&["markdown"]),
        // The question is what a repeat would put down a second time.
        "request_input" => Some(&["question", "content", "title"]),
        // The title is what a repeat would create a second copy of.
        "create_task" => Some(&["title", "content", "name"]),
        // The text is what a repeat would add a second time.
        "add_comment" | "reply_to_comment" | "edit_comment" => Some(&["content"]),
        "delete_comment" => Some(&["id", "comment_id"]),
        // The loser is the node a repeat would re-attack (already archived by
        // the first call), so it is the more informative evidence — but
        // `survivor_id` is also accepted since either argument identifies the
        // same merge attempt.
        "merge_conflict" => Some(&["loser_id", "survivor_id"]),
        // `create_relationship` has no single describing argument; the call site
        // renders the edge its result reports instead.
        _ => None,
    }
}

/// Pull the successful graph writes out of a turn's tool executions.
///
/// Failed calls are excluded: a write that errored did not happen, and recording
/// it would tell the next turn not to retry work that never landed.
pub fn completed_writes_from(executions: &[ToolExecutionRecord]) -> Vec<CompletedWrite> {
    executions
        .iter()
        .filter(|r| landed_write(r))
        .map(|r| {
            // Every write tool that reports an affected node does so under `id`
            // (as a `nodespace://` URI — the same form the model uses to refer to
            // nodes elsewhere, so the evidence matches what it already reads).
            // Relationship writes report no node id at all. Schema writes report
            // no `id` either, but `create_schema`/`update_schema` return the
            // schema's own identifier — the same string a later `create_node`
            // call must copy into `node_type` — so it is captured here under
            // the same field rather than left blank; a terse fact built from
            // this record needs that id to reference the schema by the name a
            // later turn will actually use.
            //
            // The key is `schemaId`, not `schema_id`: `CreateSchemaOutput` and
            // `SchemaUpdateOutput` both carry
            // `#[serde(rename_all = "camelCase")]`, so camelCase is what
            // reaches the wire. The snake_case spelling this used to look for
            // matched nothing, silently degrading every schema write's history
            // to the id-less phrasing of `terse_write_fact`.
            //
            // Only the camelCase spelling is accepted. `result` is populated
            // exclusively by `exec_create_schema`/`exec_update_schema`, which
            // serialize those structs, so a snake_case key has no producer —
            // tolerating one would encode a false claim about the wire format.
            let node_id = r
                .result
                .get("id")
                .or_else(|| r.result.get("schemaId"))
                .and_then(|v| v.as_str())
                .map(str::to_string);

            // A label makes the evidence self-describing, so the model can match
            // it against the instruction still in history.
            let summary = match write_summary_arg(&r.name) {
                Some(keys) => keys
                    .iter()
                    .find_map(|k| r.args.get(*k))
                    .and_then(|v| v.as_str())
                    .map(clip_summary),
                // A relationship has no single describing argument; render the
                // edge itself, which is what identifies it. Rendered from the
                // result, not the arguments: the result reports the edge as
                // stored — a write through an `in` declaration's name comes
                // back on the forward name, endpoints swapped — which is how a
                // later write's `replaced` names it when evicting it.
                None if r.name == "create_relationship" => Some(edge_label(&r.result)),
                None => None,
            };

            // A cardinality-one end is honored by evicting the prior edge. The
            // call's arguments do not describe that side effect, and the reply
            // that named it is replaced by terse facts in later-turn history,
            // so the result's `replaced` list is recorded here or lost.
            let replaced = r
                .result
                .get("replaced")
                .and_then(|v| v.as_array())
                .map(|edges| edges.iter().map(edge_label).collect())
                .unwrap_or_default();

            // Identity for the cross-turn duplicate guard. Canonicalised through
            // the same function the per-turn detector uses, so the two agree on
            // what "the same call" means, then reduced to a storable identity —
            // verbatim when small, a digest when not. The execution path derives
            // the incoming call's identity the same way; that shared derivation
            // is what keeps the two comparable.
            let canonical_args = canonical_args_identity(&canonical_args(&r.args.to_string()));

            CompletedWrite {
                tool: r.name.clone(),
                node_id,
                summary,
                replaced,
                canonical_args,
                target: write_target(&r.name, &r.result),
            }
        })
        .collect()
}

/// How the user answered a delete confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeletionAnswer {
    Confirmed,
    Declined,
}

/// The delete confirmation the user's latest message follows: its message id
/// and the deletes it holds. `None` when the message before the user's holds
/// none.
///
/// The held deletes ride on the confirmation message, so only the message
/// right after it can answer them.
fn held_deletion_message(messages: &[StoredMessage]) -> Option<(String, Vec<PendingDeletion>)> {
    let [.., asked, reply] = messages else {
        return None;
    };
    if reply.role != AiChatMessageRole::User
        || asked.role != AiChatMessageRole::Assistant
        || asked.pending_deletions.is_empty()
    {
        return None;
    }
    Some((asked.id.clone(), asked.pending_deletions.clone()))
}

/// How the user's latest message answers the delete confirmation before it.
///
/// `None` unless that message directly follows a delete confirmation and is an
/// unqualified yes or no. Anything else is an ordinary turn and the held
/// deletes lapse.
fn pending_deletion_answer(messages: &[StoredMessage]) -> Option<DeletionAnswer> {
    let [.., asked, reply] = messages else {
        return None;
    };
    if reply.role != AiChatMessageRole::User
        || asked.role != AiChatMessageRole::Assistant
        || asked.pending_deletions.is_empty()
    {
        return None;
    }
    match deletion_confirmation::classify_reply(&reply.content) {
        ConfirmationReply::Confirm => Some(DeletionAnswer::Confirmed),
        ConfirmationReply::Decline => Some(DeletionAnswer::Declined),
        ConfirmationReply::Other => None,
    }
}

/// Render an edge as `"from -[type]-> to"` from a `create_relationship`
/// result or one of its `replaced` entries. Both report the edge as stored,
/// with `nodespace://` ids, so one edge always renders as one label.
///
/// Never clipped: the endpoints are ids a later turn copies to restore or
/// refer to the edge, and a clipped id is a wrong id. Two `nodespace://` UUIDs
/// alone take most of `SUMMARY_MAX_CHARS`.
fn edge_label(edge: &serde_json::Value) -> String {
    let field = |k: &str| edge.get(k).and_then(|v| v.as_str()).unwrap_or("?");
    flatten_label(&format!(
        "{} -[{}]-> {}",
        field("from_id"),
        field("type"),
        field("to_id")
    ))
}

/// When a turn creates two or more schemas and at least one of them ends up
/// with no relationship to any of the others, returns a short note to append
/// to the turn's response text so the gap is visible to the user rather than
/// passing silently.
///
/// This closes a state the second-`create_schema` guard leaves reachable: it
/// refuses a repeat call only for a type the user never named, which is what
/// lets a legitimately-requested linked pair land as two sequential calls —
/// but nothing requires the second call to actually declare the relationship
/// back to the first. `targetType: None` is deliberately unvalidated
/// (`validate_relationship_targets` in `nodespace-core`'s schema
/// module) because a relationship-free schema is legitimate on its own, so
/// one or more unlinked types is a silent, valid outcome.
///
/// This does not try to infer whether the user actually asked for a *linked*
/// pair — that signal lives in the user's phrasing, not in the tool calls,
/// and guessing wrong risks flagging two types that were always meant to be
/// independent. Instead it surfaces the weaker, unambiguous fact (one or more
/// of this turn's new types has zero edges to any of the others) as an
/// informational note, leaving it to the user or a follow-up turn to decide
/// whether a relationship belongs.
///
/// A schema counts as linked to the set the moment ANY relationship connects
/// it to another schema created this turn, checked in both directions:
/// either it declares an outbound relationship into the set, or another
/// member of the set declares one into it (a relationship is stored once, on
/// the declaring side, so the target's own `relationships` list never carries
/// it back). With three or more schemas created in one turn, this is a
/// per-schema check, not a single existential test over the whole batch —
/// two of the three being linked to each other does not excuse the third
/// being an orphan.
///
/// Schemas are re-fetched from storage rather than read off the tool calls'
/// own output so that a relationship added via a same-turn `update_schema`
/// call (not just one declared at `create_schema` time) still counts as
/// linked. Returns `None` when fewer than two schemas were created or when
/// every one of them has at least one link into the set. A schema that fails
/// to re-load is logged and excluded from consideration (stays silent on
/// that schema specifically, rather than risk a false claim about a state no
/// longer confirmable) — the note still fires over whichever schemas did
/// load, if warranted.
async fn unlinked_pair_note(
    node_service: &Arc<NodeService>,
    completed_writes: &[CompletedWrite],
) -> Option<String> {
    let created_ids: Vec<&str> = completed_writes
        .iter()
        .filter(|w| w.tool == "create_schema")
        .filter_map(|w| w.node_id.as_deref())
        .collect();
    if created_ids.len() < 2 {
        return None;
    }
    let created_id_set: HashSet<&str> = created_ids.iter().copied().collect();

    let mut schemas = Vec::with_capacity(created_ids.len());
    for id in &created_ids {
        match node_service.get_schema_node(id).await {
            Ok(Some(schema)) => schemas.push(schema),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(
                    schema_id = %id,
                    error = %e,
                    "unlinked_pair_note: failed to re-fetch a schema created this turn \
                     — excluding it from the unlinked-pair check"
                );
            }
        }
    }
    if schemas.len() < 2 {
        return None;
    }

    // A schema is linked the moment either end declares the edge: mark BOTH
    // the declaring schema and its target, since the target's own
    // `relationships` list never carries the edge back (it's stored once).
    let mut linked: HashSet<&str> = HashSet::new();
    for s in &schemas {
        for r in &s.relationships {
            if let Some(t) = r.target_type.as_deref() {
                if t != s.envelope.id && created_id_set.contains(t) {
                    linked.insert(s.envelope.id.as_str());
                    linked.insert(t);
                }
            }
        }
    }

    let orphans: Vec<&str> = schemas
        .iter()
        .map(|s| s.envelope.id.as_str())
        .filter(|id| !linked.contains(id))
        .collect();
    if orphans.is_empty() {
        return None;
    }

    let all_list = schemas
        .iter()
        .map(|s| s.envelope.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if orphans.len() == schemas.len() {
        Some(format!(
            "\n\nNote: this turn created {} new types ({all_list}) and none of them \
             declares a relationship to any of the others. If they were meant to be \
             linked, ask me to add the relationship.",
            schemas.len(),
        ))
    } else {
        let orphan_list = orphans.join(", ");
        let be = if orphans.len() == 1 {
            "isn't"
        } else {
            "aren't"
        };
        Some(format!(
            "\n\nNote: this turn created {} new types ({all_list}), but {orphan_list} \
             {be} linked to any of the others. If that wasn't intentional, ask me to add \
             the relationship.",
            schemas.len(),
        ))
    }
}

/// Maximum distinct entities carried forward from one turn's reads.
///
/// A read-only turn can surface many nodes (a broad `search_nodes` call); only
/// the ones most likely to be the subject of a follow-up ("that", "it") are
/// worth the context cost of remembering. Capped by count, not by time — this
/// mirrors the per-turn recompute-from-history model the rest of the ephemeral
/// session already uses, rather than introducing a TTL concept nothing else
/// here has.
const MAX_RESOLVED_ENTITIES: usize = 20;

/// Pull the graph entities a turn's read-only tool calls surfaced.
///
/// The read-side counterpart to `completed_writes_from`. Reads never get a
/// structured record today — only the assistant's prose reply survives once
/// the ephemeral session ends — so a turn that reports "one task node" leaves
/// nothing for a follow-up ("update that") to resolve against. This derives
/// that record from the same tool-execution results `completed_writes_from`
/// already reads, filtered to tools whose results describe concrete nodes
/// (`Tool::resolves_entities`) instead of tools that write.
///
/// Failed calls are excluded, same as writes: a lookup that errored surfaced
/// nothing. Deduplicated by node id (last occurrence wins, so a later, more
/// specific mention of the same node overrides an earlier one) and capped to
/// `MAX_RESOLVED_ENTITIES` distinct entities, most-recent-first.
pub fn resolved_entities_from(executions: &[ToolExecutionRecord]) -> Vec<ResolvedEntity> {
    // Every entity-resolving tool's per-node JSON uses the same `id`/`title`
    // key names (see `run_node_query`, `exec_get_node`, `exec_get_related_nodes`
    // in `nodespace-agent`), and `id` itself is uniform too: `exec_get_node`
    // normalises its result's `id` through the same `node_uri(...)` helper
    // every list/query tool's summary already uses, so every entity-resolving
    // tool's `id` is the `nodespace://`-prefixed URI form here. This function
    // still treats the node id as opaque — it just captures whatever string
    // the tool reported — but relies on that upstream normalisation for
    // dedup-by-node_id to actually collapse the same node across tools.
    let node_type_of = |v: &serde_json::Value| -> Option<String> {
        v.get("nodeType")
            .or_else(|| v.get("type"))
            .and_then(|t| t.as_str())
            .map(str::to_string)
    };
    let entity_from_node = |v: &serde_json::Value, tool: &str| -> Option<ResolvedEntity> {
        let node_id = v.get("id").and_then(|id| id.as_str())?.to_string();
        let title = v.get("title").and_then(|t| t.as_str()).map(clip_summary);
        let node_type = node_type_of(v);
        Some(ResolvedEntity {
            node_id,
            title,
            node_type,
            tool: tool.to_string(),
        })
    };

    let mut entities: Vec<ResolvedEntity> = Vec::new();
    for r in executions
        .iter()
        .filter(|r| !r.is_error && resolves_entities_tool(&r.name))
    {
        // `get_node` returns a single node object at the top level.
        // `search_nodes`/`get_related_nodes` nest a list under `"nodes"`,
        // `search_semantic` under `"results"`, and `resolve_query` returns
        // either a single resolved node (`"resolved": true`, fields at top
        // level) or a `"candidates"` list when ambiguous.
        if let Some(candidates) = r
            .result
            .get("nodes")
            .or_else(|| r.result.get("results"))
            .or_else(|| r.result.get("candidates"))
            .and_then(|v| v.as_array())
        {
            entities.extend(
                candidates
                    .iter()
                    .filter_map(|candidate| entity_from_node(candidate, &r.name)),
            );
        } else if let Some(entity) = entity_from_node(&r.result, &r.name) {
            entities.push(entity);
        }
    }

    // Dedup by node id, keeping the last (most recent) occurrence, then cap
    // to the most recent MAX_RESOLVED_ENTITIES distinct entities.
    let mut seen = std::collections::HashSet::new();
    let mut deduped: Vec<ResolvedEntity> = Vec::new();
    for entity in entities.into_iter().rev() {
        if seen.insert(entity.node_id.clone()) {
            deduped.push(entity);
        }
    }
    deduped.truncate(MAX_RESOLVED_ENTITIES);
    deduped
}

/// What an assistant message persists beyond its text. Each field is empty for
/// a message that carries none of it.
#[derive(Default)]
struct AssistantRecord<'a> {
    /// The model's captured chain-of-thought.
    reasoning: Option<&'a str>,
    /// Graph writes the turn performed.
    completed_writes: Vec<CompletedWrite>,
    /// Graph entities the turn's reads surfaced.
    resolved_entities: Vec<ResolvedEntity>,
    /// The composed question, when the turn asked one.
    clarify: Option<&'a ClarifyPrompt>,
    /// How the turn ended. `None` for text no agent turn produced.
    outcome: Option<AiChatTurnOutcome>,
}

/// Rebuild the clarification contract's view of earlier turns from persisted
/// messages: each assistant message's outcome, with the text the user saw.
///
/// An assistant message with no outcome — a failed turn's error notice — is
/// left out rather than guessed at. It neither asked the user anything nor
/// resolved what they asked, so the intent around it is unchanged.
///
/// So is an assistant message that comes before the user's first: the message
/// the system opens a chat with (ADR-090 §3). A turn answers a request, and
/// no request had been made. It offers choices, and is stored `clarified` so
/// they render, but it is not a request's one clarification: the agent may
/// still ask about what the user picks.
fn prior_turns_from_history(messages: &[StoredMessage]) -> Vec<PriorTurn> {
    messages
        .iter()
        .skip_while(|m| m.role != AiChatMessageRole::User)
        .filter(|m| m.role == AiChatMessageRole::Assistant)
        .filter_map(|m| {
            m.outcome.map(|outcome| PriorTurn {
                outcome,
                response: m.content.clone(),
            })
        })
        .collect()
}

/// The options of the message a chat was opened with (ADR-090 §3), while
/// the user's latest message can be picking one of them.
///
/// [`prior_turns_from_history`] leaves the opening message out, because it
/// answered no request. A message of the user's can still be one of the
/// choices it offered, and those are the chat's own for as long as it runs
/// (ADR-090 §5): measured on the built-in model, "Change a condition" sent
/// after "Explain this play" was put to Stage 1, led by Graph Editing, and
/// answered with a question about which play was meant.
///
/// Only the opening message's, and not while the assistant's last message
/// offered options of its own. Those belong to whichever skill asked, on
/// whatever topic the chat had moved to, and a reply to one is routed as the
/// answer to a clarification is.
fn opening_options_on_offer(messages: &[StoredMessage]) -> Vec<String> {
    let [opening, later @ ..] = messages else {
        return Vec::new();
    };
    let answered = later
        .last()
        .is_some_and(|m| m.role == AiChatMessageRole::User);
    let asked_since = later
        .iter()
        .rev()
        .find(|m| m.role == AiChatMessageRole::Assistant)
        .is_some_and(|m| !m.options.is_empty());
    if opening.role == AiChatMessageRole::Assistant && answered && !asked_since {
        opening.options.clone()
    } else {
        Vec::new()
    }
}

/// The text of the message or messages the application opened the chat with:
/// the assistant messages that come before the user's first. A model reply
/// answers a user message, so none can precede it, and what precedes it is
/// written by the application (ADR-090 §3), the same rule
/// [`prior_turns_from_history`] leaves it out by. Anything after the user's
/// first message, assistant or not, is not read: it is the model's.
fn application_opening_text(messages: &[StoredMessage]) -> String {
    messages
        .iter()
        .take_while(|m| m.role != AiChatMessageRole::User)
        .filter(|m| m.role == AiChatMessageRole::Assistant)
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Rebuild the duplicate-guard's view of earlier turns from persisted messages.
///
/// Filtering to the guarded tools here keeps the set small, since the
/// execution-path check applies the same restriction anyway.
///
/// A `create_relationship` whose edge a later write evicted is dropped: the
/// edge no longer exists, so recreating it — "assign it to Alice", "actually
/// Bob", "put it back on Alice" — is not a repeat, and refusing it would claim
/// a write still stands that does not. Walked newest-first so a write is only
/// ever cancelled by an eviction that came after it.
fn prior_writes_from_history(messages: &[StoredMessage]) -> Vec<PriorWrite> {
    let mut evicted_later = std::collections::HashSet::new();
    let mut writes = Vec::new();
    for w in messages
        .iter()
        .flat_map(|m| m.completed_writes.iter())
        .rev()
    {
        // Checked before this write's own evictions are added: a write never
        // cancels itself, only an earlier one.
        let evicted = w.tool == "create_relationship"
            && w.summary
                .as_ref()
                .is_some_and(|s| evicted_later.contains(s));
        evicted_later.extend(w.replaced.iter().cloned());
        if !evicted && is_cross_turn_guarded_tool(&w.tool) {
            writes.push(PriorWrite {
                tool: w.tool.clone(),
                canonical_args: w.canonical_args.clone(),
                node_id: w.node_id.clone(),
                summary: w.summary.clone(),
            });
        }
    }
    writes.reverse();
    writes
}

/// Render persisted writes as a system-role note for the rebuilt history.
///
/// The assistant's prose ("I have added X") is an unverifiable claim; a model
/// weighing it against the user's still-present instruction may re-execute. This
/// restores the missing half of the record — concrete proof, stated as
/// fact-of-record rather than as the model's own narration.
///
/// `Role::System`, deliberately, not `Role::Tool`. A tool-role message is
/// rendered with a `tool_call_id` and must be preceded by the assistant
/// tool-call turn it answers (see `chat_message_to_oai_value` in
/// `nlp-engine/src/chat/mod.rs`). Those tool calls are not persisted, so a
/// tool-role message here would be an orphan tool result — the shape the
/// summarization back-off in `agent_loop.rs` exists specifically to avoid,
/// and which can abort a turn with llama.cpp `ffi error -3`.
fn completed_writes_message(writes: &[CompletedWrite]) -> Option<ChatMessage> {
    if writes.is_empty() {
        return None;
    }
    let mut lines = String::from(
        "Record of graph writes already completed in the previous turn. \
         These are done — do not repeat them:\n",
    );
    for w in writes {
        lines.push_str(&format!("- {}", w.tool));
        if let Some(ref s) = w.summary {
            lines.push_str(&format!(" \"{s}\""));
        }
        if let Some(ref id) = w.node_id {
            lines.push_str(&format!(" -> {id}"));
        }
        if let Some(r) = replaced_clause(&w.replaced) {
            lines.push_str(&format!(" ({r})"));
        }
        lines.push('\n');
    }
    Some(ChatMessage::text(
        Role::System,
        lines.trim_end().to_string(),
    ))
}

/// Render persisted resolved entities as a system-role note for the rebuilt
/// history.
///
/// The read-side counterpart to `completed_writes_message`: a turn's prose
/// reply ("one task node") carries no node id, so a follow-up ("update that")
/// has nothing concrete to resolve against. This restates the same reads as a
/// fact-of-record the model can match a pronoun/ellipsis reference against,
/// the same way `completed_writes_message` lets it match "that" for a write.
///
/// `Role::System` for the same reason `completed_writes_message` uses it, not
/// `Role::Tool`: no tool-call turn precedes it in persisted history, so a
/// tool-role message here would be an orphan result.
fn resolved_entities_message(entities: &[ResolvedEntity]) -> Option<ChatMessage> {
    if entities.is_empty() {
        return None;
    }
    let mut lines = String::from(
        "Record of graph entities looked up in the previous turn. If the \
         user's next message refers to one by pronoun or description \
         (\"that\", \"it\", \"the task\"), use the matching id below:\n",
    );
    for e in entities {
        lines.push_str(&format!("- {}", e.node_id));
        if let Some(ref t) = e.title {
            lines.push_str(&format!(" \"{t}\""));
        }
        if let Some(ref nt) = e.node_type {
            lines.push_str(&format!(" ({nt})"));
        }
        lines.push('\n');
    }
    Some(ChatMessage::text(
        Role::System,
        lines.trim_end().to_string(),
    ))
}

/// Store the routing probe's verdict for one served model on the provider
/// config it was measured against, in the database's settings node
/// (ADR-095).
///
/// The verdict describes `base_url`, so it is stored only when the provider
/// still has that endpoint: a config edited while the probe ran keeps no
/// verdict for an endpoint it no longer names. A lost race with a settings
/// write reads the winning version and tries again.
async fn record_routing_probe_verdict(
    node_service: &Arc<NodeService>,
    config_id: &str,
    base_url: &str,
    served_model: &str,
    routing_ok: bool,
) -> Result<(), NodeServiceError> {
    for attempt in 0..MAX_WRITE_ATTEMPTS {
        let (settings, version) = node_service.database_settings().await?;
        let mut providers = settings.providers;
        let Some(provider) = providers
            .iter_mut()
            .find(|p| p.id == config_id && p.base_url == base_url)
        else {
            return Ok(());
        };
        provider
            .routing_ok
            .insert(served_model.to_string(), routing_ok);
        let update = DatabaseSettingsNodeUpdate {
            providers: Some(Some(providers)),
            ..Default::default()
        };
        match node_service
            .update_database_settings_node(DATABASE_SETTINGS_NODE_ID, version, update)
            .await
        {
            Ok(_) => return Ok(()),
            Err(NodeServiceError::VersionConflict { .. }) if attempt + 1 < MAX_WRITE_ATTEMPTS => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!("the last attempt returns its own result")
}

/// Load a chat's stored conversation.
///
/// The single read a turn makes of its own conversation. Both things a turn
/// needs from it — the rendered history and the completed-write record —
/// derive from these messages, so loading once and deriving twice avoids a
/// redundant read per turn. A failure is logged here, once, and yields no
/// messages.
async fn load_chat_messages(node_service: &Arc<NodeService>, node_id: &str) -> Vec<StoredMessage> {
    match chat_messages::load_messages(node_service, node_id).await {
        Ok(messages) => messages,
        Err(e) => {
            tracing::error!(node_id, error = %e, "failed to load ai-chat messages for history");
            vec![]
        }
    }
}

/// Render a single completed write as a short "Fact: ..." statement, pulling
/// the field/property detail out of its canonicalised call arguments.
///
/// This is the terse-history replacement for an assistant turn's own prose.
/// Confirmed on the golden scenario-6 sequence
/// (`packages/agent/tests/it/golden_scenario6_sequence.rs`): history rendered as
/// short declarative facts ("Fact: a schema with id 'X' was created, with
/// fields Y (type) and Z (type).") keeps later turns emitting well-formed
/// tool calls; the model's own narrative reply to the same turn (paragraphs,
/// numbered lists, a question back to the user) reproducibly does not, at
/// matched token count — style is the measured driver, not raw size.
/// `canonical_args` already carries
/// everything a fact needs — the schema's field list, an instance's property
/// values — so this reads the structured write record rather than the
/// model's own account of it, which is both cheaper and cannot drift from
/// what was actually written.
///
/// Returns `None` for a write this function does not yet know how to phrase
/// as a fact (e.g. `create_relationship`, `create_nodes_from_markdown`); the
/// caller falls back to `w.summary` for those so no write goes unrecorded.
fn terse_write_fact(w: &CompletedWrite) -> Option<String> {
    // `canonical_args` is either the canonical call JSON verbatim or a
    // `sha256:`-prefixed digest of it (see `canonical_args_identity`) when the
    // call was too large to store — the digest form starts with that prefix
    // rather than `{`, so parsing it as JSON and getting nothing back is the
    // correct, silent fallback to the plain summary line below.
    let args: serde_json::Value = serde_json::from_str(&w.canonical_args).ok()?;

    match w.tool.as_str() {
        "create_schema" => {
            let name = w.summary.as_deref().unwrap_or("an entity type");
            let id = w.node_id.as_deref();
            let fields = args.get("fields").and_then(|v| v.as_array());
            let field_list = fields.map(|fs| {
                fs.iter()
                    .filter_map(|f| {
                        let fname = f.get("name")?.as_str()?;
                        let ftype = f.get("type").and_then(|v| v.as_str()).unwrap_or("text");
                        Some(format!("{fname} ({ftype})"))
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            });
            let subject = match id {
                Some(id) => format!("a schema with id '{id}' ('{name}')"),
                None => format!("a schema named '{name}'"),
            };
            Some(match field_list {
                Some(fl) if !fl.is_empty() => {
                    format!("Fact: {subject} was created, with fields {fl}.")
                }
                _ => format!("Fact: {subject} was created."),
            })
        }
        "update_schema" => {
            let id = w.node_id.as_deref().or(w.summary.as_deref())?;
            Some(format!("Fact: the schema '{id}' was updated."))
        }
        "create_node" => {
            let node_type = args.get("node_type").and_then(|v| v.as_str());
            let props = args
                .get("field_values")
                .and_then(|v| v.as_object())
                .filter(|o| !o.is_empty());
            let prop_list = props.map(|o| {
                o.iter()
                    .map(|(k, v)| format!("{k} {}", terse_value(v)))
                    .collect::<Vec<_>>()
                    .join(", ")
            });
            let title = w.summary.as_deref();
            let mut fact = String::from("Fact: ");
            match (node_type, title) {
                (Some(t), Some(title)) => fact.push_str(&format!(
                    "{} node was created with title '{title}'",
                    nodespace_core::utils::with_indefinite_article(t)
                )),
                (Some(t), None) => fact.push_str(&format!(
                    "{} node was created",
                    nodespace_core::utils::with_indefinite_article(t)
                )),
                (None, Some(title)) => {
                    fact.push_str(&format!("a node titled '{title}' was created"))
                }
                (None, None) => fact.push_str("a node was created"),
            }
            if let Some(pl) = prop_list.filter(|s| !s.is_empty()) {
                fact.push_str(&format!(" and properties {pl}"));
            }
            if let Some(id) = w.node_id.as_deref() {
                fact.push_str(&format!(" (id {id})"));
            }
            fact.push('.');
            Some(fact)
        }
        "request_input" => {
            let id = w.node_id.as_deref()?;
            let named = |keys: &[&str]| {
                keys.iter()
                    .find_map(|key| args.get(*key).and_then(|v| v.as_str()))
            };
            Some(
                match named(&[
                    "waiting_on",
                    "waiting_on_id",
                    "owner",
                    "owner_id",
                    "person_id",
                ]) {
                    Some(person) => format!(
                        "Fact: task {id} was marked needs_input waiting on {person} with the \
                         question written under its Needs input heading."
                    ),
                    None => format!(
                        "Fact: task {id} was marked needs_input with the question written under \
                         its Needs input heading."
                    ),
                },
            )
        }
        "create_task" => {
            let id = w.node_id.as_deref()?;
            Some(format!(
                "Fact: task {id} was created with its brief and checklist."
            ))
        }
        "update_node" => {
            let id = w.node_id.as_deref()?;
            let props = args
                .get("field_values")
                .and_then(|v| v.as_object())
                .filter(|o| !o.is_empty());
            let prop_list = props.map(|o| {
                o.iter()
                    .map(|(k, v)| format!("{k} {}", terse_value(v)))
                    .collect::<Vec<_>>()
                    .join(", ")
            });
            Some(match prop_list.filter(|s| !s.is_empty()) {
                Some(pl) => format!("Fact: node {id} was updated with {pl}."),
                None => format!("Fact: node {id} was updated."),
            })
        }
        "update_task_status" => {
            let id = w.node_id.as_deref()?;
            let status = args.get("status").and_then(|v| v.as_str());
            Some(match status {
                Some(s) => format!("Fact: task {id} status was set to {s}."),
                None => format!("Fact: task {id} status was updated."),
            })
        }
        "delete_node" => {
            let id = w.node_id.as_deref()?;
            Some(format!("Fact: node {id} was deleted."))
        }
        // A comment's id is what a later reply, edit or delete names, and the
        // node it is on is what the user calls it by.
        "add_comment" => {
            let id = w.node_id.as_deref()?;
            Some(match args.get("node_id").and_then(|v| v.as_str()) {
                Some(on) => format!("Fact: comment {id} was added on node {on}."),
                None => format!("Fact: comment {id} was added."),
            })
        }
        "reply_to_comment" => {
            let id = w.node_id.as_deref()?;
            Some(match args.get("comment_id").and_then(|v| v.as_str()) {
                Some(comment) => format!("Fact: reply {id} was added to comment {comment}."),
                None => format!("Fact: reply {id} was added."),
            })
        }
        "edit_comment" => {
            let id = w.node_id.as_deref()?;
            Some(format!("Fact: comment {id} was edited."))
        }
        // `create_relationship` is rendered by the fallback in
        // `terse_assistant_facts`, which is also where its `replaced` edges
        // are named. A dedicated arm here must render them too, or a later
        // turn loses the evicted holder again.
        _ => None,
    }
}

/// Render a JSON scalar/short value the way a terse fact states it — bare for
/// strings and numbers, without the quoting/braces that would make the fact
/// read like a data dump rather than a sentence.
fn terse_value(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

/// `replaced "a -[t]-> b", "c -[t]-> d"` for a write that evicted edges, so a
/// later turn can name — and restore — the previous holder. `None` when the
/// write evicted nothing.
fn replaced_clause(replaced: &[String]) -> Option<String> {
    if replaced.is_empty() {
        return None;
    }
    let edges = replaced
        .iter()
        .map(|e| format!("\"{e}\""))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!("replaced {edges}"))
}

/// Render an assistant turn's completed writes as terse factual statements,
/// one line per write, falling back to the tool name and summary for any
/// write `terse_write_fact` does not have a phrasing for.
///
/// `None` when the turn made no writes (a read-only or conversational turn) —
/// callers fall back to the turn's own reply text in that case, since there is
/// no structured record to render instead.
fn terse_assistant_facts(writes: &[CompletedWrite]) -> Option<String> {
    if writes.is_empty() {
        return None;
    }
    let lines: Vec<String> = writes
        .iter()
        .map(|w| {
            terse_write_fact(w).unwrap_or_else(|| {
                let detail = w
                    .summary
                    .as_deref()
                    .map(|s| format!("\"{s}\""))
                    .into_iter()
                    .chain(replaced_clause(&w.replaced))
                    .collect::<Vec<_>>();
                if detail.is_empty() {
                    format!("Fact: {} completed.", w.tool)
                } else {
                    format!("Fact: {} completed ({}).", w.tool, detail.join("; "))
                }
            })
        })
        .collect();
    Some(lines.join(" "))
}

/// Render persisted messages as the inference history for this turn.
///
/// Separate from `prior_writes_from_history` because `ChatMessage` has no room
/// for the per-message write record — the very erasure that let the original
/// duplicate through. Both read the same loaded messages.
///
/// A prior ASSISTANT turn's own reply text is narrative prose by construction
/// — the model's account of what it did, written for a person to read in the
/// moment. Confirmed on the golden scenario-6 sequence: feeding that prose
/// back in as history reproducibly degrades later tool-calling behavior at a
/// fraction of the size where the existing token-budget summarizer
/// (`maybe_summarize_history`, `agent_loop.rs`) ever triggers — the failure is
/// driven by style (narrative vs. terse-factual), not by raw token count. So
/// an assistant turn that completed graph writes is rendered here as terse
/// "Fact: ..." statements derived from those writes' own structured record
/// (`terse_assistant_facts`) instead of its verbatim reply. A turn with no
/// writes (a read-only answer, a clarifying question) carries no such record
/// to render, so its own text is kept — dropping it there would erase real
/// conversational content with nothing to replace it. User turns are never
/// touched: they are the user's own words, not the model's narration, and the
/// dilution effect this guards against was only ever measured against
/// assistant-authored prose.
///
/// A clarifying question is kept verbatim even when its turn also completed
/// writes. The question is not narration: it is what the user's next message
/// answers, and the agent recognises a confirmation turn by finding it in
/// history. Replacing it with write facts would re-ask the same question on
/// the answer — the writes themselves still follow as the completed-writes
/// record below.
pub fn node_history_from_messages(messages: Vec<StoredMessage>) -> Vec<ChatMessage> {
    messages
        .into_iter()
        .flat_map(|m| {
            let role = match m.role {
                AiChatMessageRole::User => Role::User,
                AiChatMessageRole::Assistant => Role::Assistant,
                AiChatMessageRole::System => return Vec::new(),
            };
            let content = if role == Role::Assistant && !m.asks() {
                terse_assistant_facts(&m.completed_writes).unwrap_or(m.content)
            } else {
                m.content
            };
            let mut msg = ChatMessage::text(role, content);
            // Round-trip any persisted reasoning so reloaded history retains it.
            msg.reasoning = m.reasoning;
            // Follow the assistant turn with the record of what it actually wrote
            // and/or looked up, so the next turn can tell a completed instruction
            // from a pending one, and can resolve a pronoun back to a node id.
            let mut out = vec![msg];
            out.extend(completed_writes_message(&m.completed_writes));
            out.extend(resolved_entities_message(&m.resolved_entities));
            out
        })
        .collect()
}

/// Build the embedding query that schema retrieval runs for this turn.
///
/// Blends the preceding conversational turns with the current message, so a
/// follow-up that names its subject only by pronoun or ellipsis still matches
/// the schema the earlier turn introduced.
///
/// Only user/assistant turns are blended. `node_history_from_messages` also
/// interleaves the synthetic `completed_writes` records, which are fixed
/// boilerplate ("Record of graph writes already completed…") carrying no
/// discriminating vocabulary — embedding them would dilute the query.
fn schema_retrieval_query(prior_history: &[ChatMessage], user_message: &str) -> String {
    let prior_turns: Vec<&str> = prior_history
        .iter()
        .filter(|m| matches!(m.role, Role::User | Role::Assistant))
        .map(|m| m.content.as_str())
        .collect();
    nodespace_core::ops::context_ops::build_retrieval_query(&prior_turns, user_message)
}

/// Build the turn's workspace context: the rendered prompt block, plus the
/// entities it lists under `MENTIONED ENTITIES` in structured form for the
/// duplicate-create guard.
///
/// Both come from the same `WorkspaceContext`, so the guard refuses against
/// exactly the resolution the model was shown.
async fn build_workspace_context(
    node_service: &Arc<NodeService>,
    embedding_service: Option<Arc<NodeEmbeddingService>>,
    query: Option<&str>,
    entity_query: Option<&str>,
) -> Result<(String, Vec<MentionedEntity>), ()> {
    let mut context = nodespace_core::ops::context_ops::build_workspace_context(
        node_service,
        embedding_service.as_ref(),
        query,
        entity_query,
    )
    .await
    .map_err(|_| ())?;

    // Inject schemas created in the last 5 minutes that may not yet be indexed
    // in the embedding store (30s debounce). This ensures the model sees custom
    // types it just created when composing the next turn in the same session.
    //
    // Budgeted against `semantic_schema_count`, NOT `relevant_schemas.len()`.
    // `relevant_schemas` also receives entries from `append_schemas_named_in_query`
    // (a separate, unbounded lexical backstop inside `build_workspace_context`)
    // before this injector ever runs. Budgeting off the post-append length let
    // that backstop silently zero out `remaining_slots` on any turn naming
    // several schemas by name, starving this injector even though it had never
    // consumed a "slot" of its own — found in a post-merge audit.
    const MAX_SCHEMAS: usize = 5;
    if let Ok(all_schemas) = node_service.get_all_schemas().await {
        let cutoff = chrono::Utc::now() - chrono::Duration::minutes(5);
        let existing_ids: std::collections::HashSet<String> = context
            .relevant_schemas
            .iter()
            .map(|s| s.type_id.clone())
            .collect();
        let remaining_slots = MAX_SCHEMAS.saturating_sub(context.semantic_schema_count);
        let mut injected = 0;
        for schema in &all_schemas {
            if injected >= remaining_slots {
                break;
            }
            if schema.is_core {
                continue; // skip built-in types
            }
            if existing_ids.contains(&schema.envelope.id) {
                continue; // already present from semantic search
            }
            if schema.envelope.created_at >= cutoff {
                tracing::debug!(
                    schema_id = %schema.envelope.id,
                    "workspace_context: injecting recently-created schema (debounce bypass)"
                );
                context.relevant_schemas.push(
                    nodespace_core::ops::entity_types_block::EntityTypeDescriptor::from_corpus(
                        schema,
                        &all_schemas,
                    ),
                );
                injected += 1;
            }
        }
    }

    let mentioned_entities = match &context.resolved_entities {
        nodespace_core::ops::context_ops::EntityResolution::Resolved { entities, .. } => entities
            .iter()
            .map(|e| MentionedEntity {
                id: e.id.clone(),
                title: e.title.clone(),
                node_type: e.node_type.clone(),
            })
            .collect(),
        _ => Vec::new(),
    };
    Ok((context.format_for_prompt(4000), mentioned_entities))
}

/// A download-progress callback that forwards each byte count as a
/// `downloading` event on `tx`. Uses `try_send` so a slow consumer never
/// stalls the download.
fn download_progress_forwarder(
    model_id: &str,
    tx: tokio::sync::mpsc::Sender<Result<ModelLoadProgressEvent, Status>>,
) -> Box<dyn Fn(nodespace_agent::agent_types::DownloadEvent) + Send + Sync> {
    let model_id = model_id.to_string();
    Box::new(move |evt| {
        let event = ModelLoadProgressEvent {
            event_type: "downloading".to_string(),
            model_id: model_id.clone(),
            bytes_downloaded: Some(evt.bytes_downloaded as i64),
            bytes_total: Some(evt.bytes_total as i64),
            ..Default::default()
        };
        let _ = tx.try_send(Ok(event));
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::chat_messages::SUMMARY_MAX_CHARS;
    use nodespace_agent::local_agent::agent_loop::CANONICAL_ARGS_MAX_CHARS;
    use nodespace_agent::local_agent::tools::is_write_tool;
    use nodespace_core::models::Node;
    use nodespace_core::schema::handle_create_schema;
    use nodespace_core::{NodeService as CoreNodeService, SqliteStore};

    /// A completed `create_schema` write must capture the new type's id.
    ///
    /// `completed_writes_from` reads the affected node's id from the tool
    /// RESULT, falling back to the schema's own identifier for schema writes
    /// (which report no `id`). That fallback has to spell the key the way the
    /// result actually serializes it: `CreateSchemaOutput` carries
    /// `#[serde(rename_all = "camelCase")]`, so the wire key is `schemaId`,
    /// and a lookup for `schema_id` silently matches nothing.
    ///
    /// The consequence is not cosmetic, and it lands on exactly the chains the
    /// matrix scores. With no id captured, `terse_write_fact` renders the
    /// weaker of its two phrasings — "a schema named 'Architecture Decision'
    /// was created" instead of "a schema with id 'architecture_decision' ...".
    /// The id is the string a later `create_node` must copy into `node_type`,
    /// so dropping it removes from history the one token the next turn needs,
    /// and leaves the model to guess the normalized spelling from the display
    /// name. Every multi-turn chain that creates a type and then records an
    /// instance against it depends on this.
    ///
    /// Asserts against the real serialization rather than a hand-written key,
    /// so a future rename of the output struct's serde policy re-breaks this
    /// test rather than silently re-breaking history.
    #[test]
    fn completed_create_schema_write_captures_the_schema_id() {
        let output = nodespace_core::schema::CreateSchemaOutput {
            schema_id: "architecture_decision".to_string(),
            is_core: false,
            version: 1,
            description: String::new(),
            fields: Vec::new(),
            extends: None,
            relationships: Vec::new(),
            warnings: None,
        };
        let result = serde_json::to_value(&output).expect("output serializes");

        // Guard the premise: this test is only meaningful if the result really
        // does carry the id under a key other than `id`.
        assert!(
            result.get("id").is_none(),
            "premise broken: create_schema now reports a top-level `id`, so the \
             schema-id fallback this test covers is no longer the path taken"
        );

        let writes = completed_writes_from(&[ToolExecutionRecord {
            tool_call_id: "c1".to_string(),
            name: "create_schema".to_string(),
            args: serde_json::json!({"name": "Architecture Decision"}),
            result,
            is_error: false,
            duration_ms: 0,
        }]);

        assert_eq!(writes.len(), 1, "the create_schema write must be recorded");
        assert_eq!(
            writes[0].node_id.as_deref(),
            Some("architecture_decision"),
            "the schema's own id must be captured from the tool result — without \
             it the terse fact rendered into the next turn's history omits the \
             identifier a later create_node has to copy into node_type"
        );
    }

    /// Load and render a chat node's history, the way a turn does.
    ///
    /// A turn splits these steps so one read can also feed the duplicate guard;
    /// tests that only care about the rendered history compose them back.
    async fn load_node_history(node_service: &Arc<NodeService>, node_id: &str) -> Vec<ChatMessage> {
        node_history_from_messages(load_chat_messages(node_service, node_id).await)
    }

    /// Build a `LocalAgentServiceImpl` backed by a temp-dir SqliteStore, over
    /// its own process-global inference state. Returns the `TempDir` so it
    /// outlives the test body.
    async fn test_service() -> (LocalAgentServiceImpl, Arc<NodeService>, tempfile::TempDir) {
        let (svc, node_service, _shared, tempdir) =
            test_service_with(true, MODEL_SPEC_SNAPSHOT_TIMEOUT).await;
        (svc, node_service, tempdir)
    }

    /// Like `test_service`, but with the GGUF model manager forced absent —
    /// the shape `SharedLocalAgent::new` produces when the model manager fails
    /// to open (unwritable models directory, no resolvable home). Regression coverage
    /// for that failure staying a degradation of the local-GGUF RPCs rather
    /// than the panic it used to be, which — because it ran on every
    /// per-database open under ADR-053, not just once at startup — would
    /// otherwise take down the whole daemon process and every other open
    /// database with it.
    async fn test_service_without_model_manager(
    ) -> (LocalAgentServiceImpl, Arc<NodeService>, tempfile::TempDir) {
        let (svc, node_service, _shared, tempdir) =
            test_service_with(false, MODEL_SPEC_SNAPSHOT_TIMEOUT).await;
        (svc, node_service, tempdir)
    }

    /// The construction all the `test_service*` helpers share. `model_manager`
    /// selects between a real `GgufModelManager` and the degraded `None` shape;
    /// `spec_timeout` bounds the engine-swap geometry snapshot, so a test can
    /// drive the stalled-`model_info` path without paying the production bound
    /// in wall-clock time. Also hands back the `SharedLocalAgent` for tests that
    /// need to reach the process-global engine or model state directly.
    async fn test_service_with(
        model_manager: bool,
        spec_timeout: std::time::Duration,
    ) -> (
        LocalAgentServiceImpl,
        Arc<NodeService>,
        Arc<SharedLocalAgent>,
        tempfile::TempDir,
    ) {
        let tempdir = tempfile::TempDir::new().expect("tempdir");
        let node_service = test_node_service(tempdir.path().join("daemon-db")).await;
        let shared = if model_manager {
            SharedLocalAgent::from_model_manager(
                SharedLocalAgent::open_model_manager().ok().map(Arc::new),
                spec_timeout,
            )
        } else {
            SharedLocalAgent::from_model_manager(None, spec_timeout)
        };
        let embedding: SharedEmbeddingService = Arc::new(RwLock::new(None));
        let svc = LocalAgentServiceImpl::new(shared.clone(), node_service.clone(), embedding);
        (svc, node_service, shared, tempdir)
    }

    /// A `NodeService` over a fresh SqliteStore at `path`.
    async fn test_node_service(path: std::path::PathBuf) -> Arc<NodeService> {
        let mut store = Arc::new(SqliteStore::new(path).await.expect("SqliteStore"));
        Arc::new(CoreNodeService::new(&mut store).await.expect("NodeService"))
    }

    async fn create_ai_chat_node(node_service: &Arc<NodeService>) -> String {
        let node = Node::new(
            "ai-chat-native".to_string(),
            "Test chat".to_string(),
            serde_json::json!({ "agent": "nodespace" }),
        );
        node_service
            .create_node(node)
            .await
            .expect("create ai-chat")
    }

    /// Create a non-core schema node, freshly persisted — so `created_at` is
    /// "now" and it is eligible for the recency injector's 5-minute window.
    async fn create_schema_node(node_service: &Arc<NodeService>, display_name: &str) -> String {
        let node = Node::new(
            "schema".to_string(),
            display_name.to_string(),
            serde_json::json!({ "isCore": false, "fields": [] }),
        );
        node_service.create_node(node).await.expect("create schema")
    }

    /// An `CompletedWrite` shaped the way `unlinked_pair_note` reads it
    /// — only `tool` and `node_id` factor into its detection.
    fn schema_create_write(schema_id: &str) -> CompletedWrite {
        CompletedWrite {
            target: None,
            tool: "create_schema".to_string(),
            node_id: Some(schema_id.to_string()),
            summary: None,
            replaced: Vec::new(),
            canonical_args: "{}".to_string(),
        }
    }

    /// Two schemas created in the same turn, neither declaring a relationship
    /// to the other, is exactly the gap `unlinked_pair_note` exists to catch:
    /// the guard that refuses a second `create_schema` in a turn only refuses
    /// types the user never named, which lets a legitimately-requested linked
    /// pair land as two sequential calls — but nothing requires either call
    /// to actually declare the relationship back to the other. `targetType:
    /// None` stays a legitimate, unvalidated choice on its own
    /// (`validate_relationship_targets`), so this has to be caught
    /// here, not in the tool layer.
    #[tokio::test]
    async fn unlinked_pair_note_flags_two_schemas_created_without_a_relationship() {
        let (_svc, node_service, _tempdir) = test_service().await;

        let customer = handle_create_schema(
            &node_service,
            serde_json::json!({
                "name": "Customer",
                "fields": [{ "name": "first_name", "type": "text" }]
            }),
        )
        .await
        .expect("create Customer");
        let invoice = handle_create_schema(
            &node_service,
            serde_json::json!({
                "name": "Invoice",
                "fields": [{ "name": "amount", "type": "number" }]
            }),
        )
        .await
        .expect("create Invoice");

        let writes = vec![
            schema_create_write(customer["schemaId"].as_str().unwrap()),
            schema_create_write(invoice["schemaId"].as_str().unwrap()),
        ];

        let note = unlinked_pair_note(&node_service, &writes)
            .await
            .expect("two unlinked schemas created in one turn must be flagged");
        assert!(
            note.contains("customer"),
            "note should name Customer: {note}"
        );
        assert!(note.contains("invoice"), "note should name Invoice: {note}");
    }

    /// Same two-schema turn, but the second call declares the relationship
    /// back to the first — the sequencing `CREATING_TWO_LINKED_TYPES`
    /// recommends. The pair IS linked, so no note.
    #[tokio::test]
    async fn unlinked_pair_note_is_silent_when_the_pair_is_linked() {
        let (_svc, node_service, _tempdir) = test_service().await;

        let customer = handle_create_schema(
            &node_service,
            serde_json::json!({
                "name": "Customer",
                "fields": [{ "name": "first_name", "type": "text" }]
            }),
        )
        .await
        .expect("create Customer");
        let invoice = handle_create_schema(
            &node_service,
            serde_json::json!({
                "name": "Invoice",
                "fields": [{ "name": "amount", "type": "number" }],
                "relationships": [{
                    "name": "billed_to",
                    "targetType": "customer",
                    "direction": "out",
                    "cardinality": "one",
                    "reverseName": "invoices",
                    "reverseCardinality": "many"
                }]
            }),
        )
        .await
        .expect("create Invoice");

        let writes = vec![
            schema_create_write(customer["schemaId"].as_str().unwrap()),
            schema_create_write(invoice["schemaId"].as_str().unwrap()),
        ];

        assert!(
            unlinked_pair_note(&node_service, &writes).await.is_none(),
            "a linked pair must not be flagged"
        );
    }

    /// A single schema created this turn is never flagged — there is nothing
    /// yet to link it to, and a relationship-free schema is legitimate on its
    /// own.
    #[tokio::test]
    async fn unlinked_pair_note_is_silent_for_a_single_schema() {
        let (_svc, node_service, _tempdir) = test_service().await;

        let customer = handle_create_schema(
            &node_service,
            serde_json::json!({
                "name": "Customer",
                "fields": [{ "name": "first_name", "type": "text" }]
            }),
        )
        .await
        .expect("create Customer");

        let writes = vec![schema_create_write(customer["schemaId"].as_str().unwrap())];

        assert!(unlinked_pair_note(&node_service, &writes).await.is_none());
    }

    /// Three schemas created in one turn, only two of which link to each
    /// other: the third is still an orphan and must still be flagged. A
    /// single existential check over the whole batch ("does *any* link exist
    /// among the created schemas?") would wrongly go silent here just because
    /// the first pair happens to be linked — this is a per-schema check, not
    /// a batch-wide one.
    #[tokio::test]
    async fn unlinked_pair_note_flags_the_orphan_when_only_some_of_three_are_linked() {
        let (_svc, node_service, _tempdir) = test_service().await;

        let customer = handle_create_schema(
            &node_service,
            serde_json::json!({
                "name": "Customer",
                "fields": [{ "name": "first_name", "type": "text" }]
            }),
        )
        .await
        .expect("create Customer");
        let invoice = handle_create_schema(
            &node_service,
            serde_json::json!({
                "name": "Invoice",
                "fields": [{ "name": "amount", "type": "number" }],
                "relationships": [{
                    "name": "billed_to",
                    "targetType": "customer",
                    "direction": "out",
                    "cardinality": "one",
                    "reverseName": "invoices",
                    "reverseCardinality": "many"
                }]
            }),
        )
        .await
        .expect("create Invoice");
        let venue = handle_create_schema(
            &node_service,
            serde_json::json!({
                "name": "Venue",
                "fields": [{ "name": "address", "type": "text" }]
            }),
        )
        .await
        .expect("create Venue");

        let writes = vec![
            schema_create_write(customer["schemaId"].as_str().unwrap()),
            schema_create_write(invoice["schemaId"].as_str().unwrap()),
            schema_create_write(venue["schemaId"].as_str().unwrap()),
        ];

        let note = unlinked_pair_note(&node_service, &writes)
            .await
            .expect("the orphaned third schema must still be flagged");
        assert!(
            note.contains("venue"),
            "note should name the orphan Venue: {note}"
        );
        assert!(
            !note.contains("none of them"),
            "customer and invoice ARE linked to each other — the note must not claim \
             nothing is linked: {note}"
        );
    }

    /// End-to-end regression for the starvation bug fixed by
    /// `semantic_schema_count`: an unbounded lexical name-match can no longer
    /// exhaust the recency injector's budget before the injector runs.
    ///
    /// No embedding service is configured, so semantic retrieval always
    /// returns zero hits — every entry in `relevant_schemas` after this call
    /// comes from either the lexical backstop or the recency injector, which
    /// isolates their interaction from semantic search noise. Five schemas
    /// are created and named outright in the query (enough to exhaust
    /// `MAX_SCHEMAS = 5` through the lexical backstop alone); a sixth,
    /// unnamed schema is also freshly created and therefore recency-eligible.
    /// Before the fix, `remaining_slots` was computed from the post-append
    /// `relevant_schemas.len()` — already 5 by the time the injector ran — so
    /// the sixth schema was silently dropped even though semantic search
    /// itself found nothing and never "used" a slot of its own.
    #[tokio::test]
    async fn lexical_backstop_does_not_starve_the_recency_injector() {
        let (_svc, node_service, _tempdir) = test_service().await;

        let named = [
            "Invoice",
            "Venue",
            "Customer",
            "Release Plan",
            "Incident Report",
        ];
        for display_name in named {
            create_schema_node(&node_service, display_name).await;
        }
        create_schema_node(&node_service, "Feature Writeup").await;

        let query = "book the venue, log the customer, raise an invoice, add a \
                     release plan, and file an incident report";
        let (rendered, _) = build_workspace_context(&node_service, None, Some(query), Some(query))
            .await
            .expect("workspace context");

        for named_type in named {
            assert!(
                rendered.contains(named_type),
                "expected the lexically-named schema '{named_type}' in the rendered \
                 context:\n{rendered}"
            );
        }
        assert!(
            rendered.contains("Feature Writeup"),
            "the recently-created, unnamed schema was starved by the lexical \
             backstop's unrelated schemas exhausting a budget it never drew \
             from:\n{rendered}"
        );
    }

    /// Send a user message the way a client does: the message node, then the
    /// chat's `processing` status (mirrors `scripts/aichat.ts`).
    async fn send_user_message(node_service: &Arc<NodeService>, chat_id: &str, user_text: &str) {
        chat_messages::append_message(
            node_service,
            chat_id,
            NewMessage::text(AiChatMessageRole::User, user_text),
        )
        .await
        .expect("append user message");
        let version = node_service
            .get_node(chat_id)
            .await
            .expect("get node")
            .expect("node exists")
            .version;
        node_service
            .update_node(
                chat_id,
                version,
                NodeUpdate::new()
                    .with_properties(serde_json::json!({ "turn_status": "processing" })),
            )
            .await
            .expect("set processing");
    }

    /// Create an ai-chat node already sitting in `turn_status: "processing"`
    /// with a trailing user message: a turn request awaiting the daemon.
    async fn create_processing_node_with_user_message(
        node_service: &Arc<NodeService>,
        user_text: &str,
    ) -> String {
        let node_id = create_ai_chat_node(node_service).await;
        send_user_message(node_service, &node_id, user_text).await;
        node_id
    }

    /// A chat as the tests read it: the node, and its conversation.
    struct TestChat {
        node: AiChatNativeNode,
        messages: Vec<StoredMessage>,
    }

    impl std::ops::Deref for TestChat {
        type Target = AiChatNativeNode;

        fn deref(&self) -> &AiChatNativeNode {
            &self.node
        }
    }

    async fn get_ai_chat(node_service: &Arc<NodeService>, node_id: &str) -> TestChat {
        let node = node_service
            .get_node(node_id)
            .await
            .expect("get node")
            .expect("node exists");
        TestChat {
            node: AiChatNativeNode::from_node(node).expect("from_node"),
            messages: chat_messages::load_messages(node_service, node_id)
                .await
                .expect("load messages"),
        }
    }

    // -- Stub inference engine -------------------------------------------

    /// Canned engine returning a fixed text reply with no tool calls — mirrors
    /// `agent_loop.rs`'s `MockEngine::single_text` pattern, one level up at the
    /// daemon-service seam. Counts constructions/generations so tests can
    /// assert engine-reuse ("second message reuses the loaded engine").
    struct StubEngine {
        reply: String,
        generate_count: std::sync::atomic::AtomicUsize,
    }

    impl StubEngine {
        fn new(reply: &str) -> Self {
            Self {
                reply: reply.to_string(),
                generate_count: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl ChatInferenceEngine for StubEngine {
        async fn generate(
            &self,
            _request: nodespace_nlp_engine::InferenceRequest,
            on_chunk: Box<dyn Fn(StreamingChunk) + Send>,
        ) -> Result<InferenceUsage, InferenceError> {
            self.generate_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            on_chunk(StreamingChunk::Token {
                text: self.reply.clone(),
            });
            on_chunk(StreamingChunk::Done {
                usage: InferenceUsage {
                    prompt_tokens: 10,
                    completion_tokens: 5,
                },
            });
            Ok(InferenceUsage {
                prompt_tokens: 10,
                completion_tokens: 5,
            })
        }

        async fn model_info(
            &self,
        ) -> Result<Option<nodespace_nlp_engine::ChatModelSpec>, InferenceError> {
            Ok(None)
        }

        async fn token_count(&self, text: &str) -> Result<u32, InferenceError> {
            Ok((text.len() as f32 / 4.0).ceil() as u32)
        }
    }

    /// [`StubEngine`] as a model loaded on this machine. A plain `StubEngine`
    /// does not say where it runs, and so counts as elsewhere.
    struct OnThisMachine(StubEngine);

    #[async_trait]
    impl ChatInferenceEngine for OnThisMachine {
        async fn generate(
            &self,
            request: nodespace_nlp_engine::InferenceRequest,
            on_chunk: Box<dyn Fn(StreamingChunk) + Send>,
        ) -> Result<InferenceUsage, InferenceError> {
            self.0.generate(request, on_chunk).await
        }

        async fn model_info(
            &self,
        ) -> Result<Option<nodespace_nlp_engine::ChatModelSpec>, InferenceError> {
            self.0.model_info().await
        }

        async fn token_count(&self, text: &str) -> Result<u32, InferenceError> {
            self.0.token_count(text).await
        }

        fn runs_on_this_machine(&self) -> bool {
            true
        }
    }

    /// The engine handed to work that must stay on this machine is the
    /// loaded model only when that model runs here. The engine itself is
    /// asked: a model id that reads as local does not make a remote engine
    /// local, which is the state a model swap passes through.
    #[tokio::test]
    async fn local_engine_is_the_loaded_model_only_when_it_runs_on_this_machine() {
        let shared = SharedLocalAgent::from_model_manager(None, MODEL_SPEC_SNAPSHOT_TIMEOUT);
        assert!(shared.local_engine().await.is_none(), "no model loaded");

        shared
            .set_engine_if_changed(
                "gemma-4-e4b",
                Arc::new(OnThisMachine(StubEngine::new("local"))),
            )
            .await;
        assert!(
            shared.local_engine().await.is_some(),
            "a model on this machine"
        );

        shared
            .set_engine_if_changed("openai-compat:abc-123", Arc::new(StubEngine::new("remote")))
            .await;
        assert!(shared.local_engine().await.is_none(), "a remote endpoint");

        // Mid-swap: the remote engine is in the slot while the id still names
        // the local model.
        shared.set_engine(Arc::new(StubEngine::new("remote"))).await;
        *shared.active_model_id.lock().await = Some("gemma-4-e4b".to_string());
        assert!(
            shared.local_engine().await.is_none(),
            "a remote engine under a local model's id"
        );

        shared.reset_to_noop_engine().await;
        assert!(shared.local_engine().await.is_none(), "unloaded");
    }

    /// A terminal session is summarized by the model on this machine, and by
    /// nothing else: with a remote endpoint loaded its output is never sent,
    /// and the session gets no summary.
    #[tokio::test(start_paused = true)]
    async fn a_terminal_session_is_summarized_only_by_a_model_on_this_machine() {
        use crate::services::capture_service::SessionSummarizer;
        use crate::services::terminal_summary::LocalModelSummarizer;

        let shared = SharedLocalAgent::from_model_manager(None, MODEL_SPEC_SNAPSHOT_TIMEOUT);
        let summarizer = LocalModelSummarizer::new(shared.clone());
        let output = "Edited parser.rs\nAll 42 tests pass";

        assert_eq!(summarizer.summarize(output).await, None, "no model loaded");

        let local = Arc::new(OnThisMachine(StubEngine::new(
            "Fixed the parser and its tests.",
        )));
        shared
            .set_engine_if_changed("gemma-4-e4b", local.clone())
            .await;
        assert_eq!(
            summarizer.summarize(output).await.as_deref(),
            Some("Fixed the parser and its tests.")
        );
        assert_eq!(
            local
                .0
                .generate_count
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );

        let remote = Arc::new(StubEngine::new("A summary from somewhere else."));
        shared
            .set_engine_if_changed("openai-compat:abc-123", remote.clone())
            .await;
        assert_eq!(
            summarizer.summarize(output).await,
            None,
            "a remote endpoint"
        );
        assert_eq!(
            remote
                .generate_count
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the session's output is not sent to it"
        );
    }

    /// An engine that deletes `target` whenever `delete_node` is on offer and
    /// has not been called yet, then claims it did — the model a held delete
    /// exists to protect against.
    struct DeletingEngine {
        target: String,
    }

    #[async_trait]
    impl ChatInferenceEngine for DeletingEngine {
        async fn generate(
            &self,
            request: nodespace_nlp_engine::InferenceRequest,
            on_chunk: Box<dyn Fn(StreamingChunk) + Send>,
        ) -> Result<InferenceUsage, InferenceError> {
            let offered = request
                .tools
                .iter()
                .flatten()
                .any(|t| t.name == "delete_node");
            let called = request
                .messages
                .iter()
                .any(|m| m.role == Role::Tool && m.name.as_deref() == Some("delete_node"));
            if offered && !called {
                on_chunk(StreamingChunk::ToolCallStart {
                    id: "tc_delete".to_string(),
                    name: "delete_node".to_string(),
                    provider_extra: None,
                });
                on_chunk(StreamingChunk::ToolCallArgs {
                    id: "tc_delete".to_string(),
                    args_json: serde_json::json!({ "id": self.target }).to_string(),
                });
            } else {
                on_chunk(StreamingChunk::Token {
                    text: "I deleted it.".to_string(),
                });
            }
            let usage = InferenceUsage {
                prompt_tokens: 10,
                completion_tokens: 5,
            };
            on_chunk(StreamingChunk::Done { usage });
            Ok(usage)
        }

        async fn model_info(
            &self,
        ) -> Result<Option<nodespace_nlp_engine::ChatModelSpec>, InferenceError> {
            Ok(None)
        }

        async fn token_count(&self, text: &str) -> Result<u32, InferenceError> {
            Ok((text.len() as f32 / 4.0).ceil() as u32)
        }
    }

    /// An engine whose `generate` blocks until the test releases it, so a
    /// turn can be cancelled mid-flight deterministically.
    struct BlockingEngine {
        release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    impl BlockingEngine {
        fn new(release: tokio::sync::oneshot::Receiver<()>) -> Self {
            Self {
                release: tokio::sync::Mutex::new(Some(release)),
            }
        }
    }

    #[async_trait]
    impl ChatInferenceEngine for BlockingEngine {
        async fn generate(
            &self,
            _request: nodespace_nlp_engine::InferenceRequest,
            _on_chunk: Box<dyn Fn(StreamingChunk) + Send>,
        ) -> Result<InferenceUsage, InferenceError> {
            let rx = self.release.lock().await.take();
            if let Some(rx) = rx {
                let _ = rx.await;
            }
            Err(InferenceError::Engine("should not complete".into()))
        }

        async fn model_info(
            &self,
        ) -> Result<Option<nodespace_nlp_engine::ChatModelSpec>, InferenceError> {
            Ok(None)
        }

        async fn token_count(&self, _text: &str) -> Result<u32, InferenceError> {
            Ok(0)
        }
    }

    /// Engine reporting a fixed geometry, so status assertions have real
    /// values to check rather than the `None` the other stubs return.
    struct SpecEngine {
        model_id: String,
        context_window: u32,
    }

    #[async_trait]
    impl ChatInferenceEngine for SpecEngine {
        async fn generate(
            &self,
            _request: nodespace_nlp_engine::InferenceRequest,
            _on_chunk: Box<dyn Fn(StreamingChunk) + Send>,
        ) -> Result<InferenceUsage, InferenceError> {
            Err(InferenceError::Engine("not used".into()))
        }

        async fn model_info(&self) -> Result<Option<ChatModelSpec>, InferenceError> {
            Ok(Some(ChatModelSpec {
                model_id: self.model_id.clone(),
                family: nodespace_nlp_engine::ModelFamily::Gemma4,
                context_window: self.context_window,
                default_temperature: 0.7,
                type_k: None,
                type_v: None,
            }))
        }

        async fn token_count(&self, _text: &str) -> Result<u32, InferenceError> {
            Ok(0)
        }
    }

    /// Engine that models the native `LlamaChatEngine` locking discipline: a
    /// `std::sync::Mutex` held for the *whole* of a generation, which
    /// `model_info` must also take. This is the shape that makes a live
    /// `model_spec()` call from `get_status` block for the length of a turn.
    struct MutexHeldDuringGenerationEngine {
        /// Stands in for `LlamaChatEngine`'s state mutex.
        state: Arc<std::sync::Mutex<()>>,
        /// Signals that `generate` has taken the lock.
        started: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        /// Released by the test to let `generate` finish.
        release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    #[async_trait]
    impl ChatInferenceEngine for MutexHeldDuringGenerationEngine {
        async fn generate(
            &self,
            _request: nodespace_nlp_engine::InferenceRequest,
            _on_chunk: Box<dyn Fn(StreamingChunk) + Send>,
        ) -> Result<InferenceUsage, InferenceError> {
            let started = self.started.lock().await.take();
            let release = self.release.lock().await.take();
            let state = self.state.clone();
            // Take the lock on a blocking thread and hold it for the whole
            // "generation", as the native engine's `generate_blocking` does.
            // A `std::sync::MutexGuard` cannot be held across an await point,
            // which is exactly why the real lock lives off the async path.
            tokio::task::spawn_blocking(move || {
                let _guard = state.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(tx) = started {
                    let _ = tx.send(());
                }
                if let Some(rx) = release {
                    let _ = rx.blocking_recv();
                }
            })
            .await
            .expect("generation thread joins");
            Err(InferenceError::Engine("should not complete".into()))
        }

        async fn model_info(&self) -> Result<Option<ChatModelSpec>, InferenceError> {
            let _guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            Ok(Some(ChatModelSpec {
                model_id: "held-model".to_string(),
                family: nodespace_nlp_engine::ModelFamily::Gemma4,
                context_window: 8192,
                default_temperature: 0.7,
                type_k: None,
                type_v: None,
            }))
        }

        async fn token_count(&self, _text: &str) -> Result<u32, InferenceError> {
            Ok(0)
        }
    }

    // -- get_status model geometry -----------------------------------------

    #[tokio::test]
    async fn get_status_reports_geometry_from_swapped_engine() {
        let (svc, _node_service, _tempdir) = test_service().await;
        svc.replace_engine_if_changed(
            "gemma-4-e4b-q4km",
            Arc::new(SpecEngine {
                model_id: "/models/resolved-path.gguf".to_string(),
                context_window: 16384,
            }),
        )
        .await;

        let status = svc
            .get_status(Request::new(GetLocalStatusRequest { session_id: None }))
            .await
            .expect("get_status")
            .into_inner();

        // The catalog id the model was loaded BY, not the engine's GGUF path.
        assert_eq!(status.model_id, "gemma-4-e4b-q4km");
        assert_eq!(status.granted_n_ctx, 16384);
    }

    #[tokio::test]
    async fn get_status_reports_no_model_after_reset() {
        let (svc, _node_service, _tempdir) = test_service().await;
        svc.replace_engine_if_changed(
            "gemma-4-e4b-q4km",
            Arc::new(SpecEngine {
                model_id: "/models/resolved-path.gguf".to_string(),
                context_window: 16384,
            }),
        )
        .await;
        svc.inner.shared.reset_to_noop_engine().await;

        let status = svc
            .get_status(Request::new(GetLocalStatusRequest { session_id: None }))
            .await
            .expect("get_status")
            .into_inner();

        // The cached geometry must be cleared on reset, not left stale.
        assert_eq!(status.model_id, "");
        assert_eq!(status.granted_n_ctx, 0);
    }

    /// `unload_model` used to only flip the model manager's own catalog
    /// bookkeeping (`loaded_model_id`/status), never touching the actual
    /// engine held on `SharedLocalAgent` -- so a multi-GB engine stayed
    /// resident (and `get_status` kept reporting its geometry) even after
    /// the RPC reported success. Regression guard: after `unload_model`,
    /// both halves of the state must agree that nothing is loaded.
    #[tokio::test]
    async fn unload_model_releases_the_engine_not_just_catalog_bookkeeping() {
        let tempdir = tempfile::TempDir::new().expect("tempdir");
        let models_dir = tempdir.path().join("models");

        // `with_dir` snapshots each catalog entry's status once at
        // construction time by checking whether its file already exists —
        // so discover a real entry's id/filename from a throwaway instance
        // first, write the fake file, then construct the instance actually
        // used by the test so its initial scan sees it as `Ready`.
        let discovery = GgufModelManager::with_dir(models_dir.clone()).expect("model manager");
        let entry = discovery
            .list()
            .await
            .expect("list")
            .into_iter()
            .next()
            .expect("catalog has at least one entry");
        let filename = entry
            .filename
            .clone()
            .expect("catalog entry has a filename");
        std::fs::write(models_dir.join(&filename), b"fake gguf").expect("write fake model file");

        let mgr = Arc::new(GgufModelManager::with_dir(models_dir.clone()).expect("model manager"));
        mgr.load(&entry.id).await.expect("load");
        let shared =
            SharedLocalAgent::from_model_manager(Some(mgr.clone()), MODEL_SPEC_SNAPSHOT_TIMEOUT);
        let node_service = test_node_service(tempdir.path().join("daemon-db")).await;
        let embedding: SharedEmbeddingService = Arc::new(RwLock::new(None));
        let svc = LocalAgentServiceImpl::new(shared, node_service, embedding);

        // Simulate the real engine actually being swapped in, as happens on
        // first inference use -- this is the piece `unload_model` must
        // release, not just the model manager's own bookkeeping.
        svc.replace_engine_if_changed(
            &entry.id,
            Arc::new(SpecEngine {
                model_id: "/fake/resolved.gguf".to_string(),
                context_window: 4096,
            }),
        )
        .await;

        svc.unload_model(Request::new(UnloadModelRequest {}))
            .await
            .expect("unload_model");

        assert_eq!(
            mgr.loaded_model().await.expect("loaded_model"),
            None,
            "catalog bookkeeping must be cleared"
        );

        let status = svc
            .get_status(Request::new(GetLocalStatusRequest { session_id: None }))
            .await
            .expect("get_status")
            .into_inner();
        assert_eq!(
            status.model_id, "",
            "the actual engine must be released too, not just the catalog -- \
             a stale model_id here means the multi-GB engine is still resident"
        );
        assert_eq!(status.granted_n_ctx, 0);
    }

    /// `GgufModelManager::load()` clears the *previous* model's catalog entry
    /// internally (to mark the new one loaded), but that alone never touches
    /// the actual engine on `SharedLocalAgent` -- the engine only swaps
    /// lazily, on next inference use. So a catalog switch to B without an
    /// intervening `unload_model` could leave the catalog's own loaded-guard
    /// checking B while the resident engine was still A's, letting
    /// `delete_model(A)` slip through and delete a file the engine still
    /// referenced. `delete_model`'s RPC handler now also checks
    /// `SharedLocalAgent::active_model_id` -- the real engine identity --
    /// independent of the catalog's own bookkeeping, so this holds even if
    /// something other than `load_model`'s own (now eager-swapping) RPC path
    /// moves the catalog off A without the engine following. Regression
    /// guard: once A's engine is genuinely resident (simulating actual
    /// inference use) and the catalog has moved on to B (simulating a
    /// completed model switch), `delete_model(A)` must still be rejected.
    #[tokio::test]
    async fn delete_model_guard_survives_a_load_switch_without_intervening_unload() {
        let tempdir = tempfile::TempDir::new().expect("tempdir");
        let models_dir = tempdir.path().join("models");

        let discovery = GgufModelManager::with_dir(models_dir.clone()).expect("model manager");
        let mut entries = discovery.list().await.expect("list").into_iter();
        let model_a = entries.next().expect("catalog has at least two entries");
        let model_b = entries.next().expect("catalog has at least two entries");
        for entry in [&model_a, &model_b] {
            let filename = entry
                .filename
                .clone()
                .expect("catalog entry has a filename");
            std::fs::write(models_dir.join(&filename), b"fake gguf")
                .expect("write fake model file");
        }

        let mgr = Arc::new(GgufModelManager::with_dir(models_dir.clone()).expect("model manager"));
        mgr.load(&model_a.id).await.expect("load A");
        let shared =
            SharedLocalAgent::from_model_manager(Some(mgr.clone()), MODEL_SPEC_SNAPSHOT_TIMEOUT);
        let node_service = test_node_service(tempdir.path().join("daemon-db")).await;
        let embedding: SharedEmbeddingService = Arc::new(RwLock::new(None));
        let svc = LocalAgentServiceImpl::new(shared, node_service, embedding);

        // A has actually been used for inference: the real engine is genuinely
        // A's, matching `replace_engine_if_changed`'s lazy on-first-use swap.
        svc.replace_engine_if_changed(
            &model_a.id,
            Arc::new(SpecEngine {
                model_id: "/fake/a-resolved.gguf".to_string(),
                context_window: 4096,
            }),
        )
        .await;

        // Model switch to B without an intervening `unload_model` call: only
        // the catalog moves on, exactly as `GgufModelManager::load()` does
        // internally. The resident engine is untouched -- still A's.
        mgr.load(&model_b.id).await.expect("load B");
        assert_eq!(
            mgr.loaded_model().await.expect("loaded_model"),
            Some(model_b.id.clone()),
            "catalog must report B as loaded after the switch"
        );

        let delete_result = svc
            .delete_model(Request::new(DeleteModelRequest {
                model_id: model_a.id.clone(),
            }))
            .await;

        assert!(
            delete_result.is_err(),
            "delete_model(A) must be rejected while A's engine is still resident, \
             even though the catalog's loaded_model_id now says B"
        );

        let filename = model_a.filename.expect("catalog entry has a filename");
        assert!(
            models_dir.join(&filename).exists(),
            "A's GGUF file must not be deleted while its engine is still resident"
        );
    }

    /// `load_model`'s RPC handler used to call only
    /// `GgufModelManager::load()` -- catalog bookkeeping alone, with no real
    /// engine ever built or swapped in. It now drives the same
    /// load-and-swap path `EnsureModelReady` streams, so a failure building
    /// the real engine (an unreadable/invalid GGUF file, here) must fail the
    /// RPC and must not mark the catalog loaded or touch the resident
    /// engine -- the eager swap only takes effect once the real engine
    /// actually exists, closing the window the catalog-only path left open.
    #[tokio::test]
    async fn load_model_rpc_does_not_mark_loaded_when_the_real_engine_fails_to_build() {
        let tempdir = tempfile::TempDir::new().expect("tempdir");
        let models_dir = tempdir.path().join("models");

        let discovery = GgufModelManager::with_dir(models_dir.clone()).expect("model manager");
        let entry = discovery
            .list()
            .await
            .expect("list")
            .into_iter()
            .next()
            .expect("catalog has at least one entry");
        let filename = entry
            .filename
            .clone()
            .expect("catalog entry has a filename");
        // Not a real GGUF file -- LlamaChatInferenceEngine::load must reject it.
        std::fs::write(models_dir.join(&filename), b"not a real gguf file")
            .expect("write fake model file");

        let mgr = Arc::new(GgufModelManager::with_dir(models_dir.clone()).expect("model manager"));
        let shared =
            SharedLocalAgent::from_model_manager(Some(mgr.clone()), MODEL_SPEC_SNAPSHOT_TIMEOUT);
        let node_service = test_node_service(tempdir.path().join("daemon-db")).await;
        let embedding: SharedEmbeddingService = Arc::new(RwLock::new(None));
        let svc = LocalAgentServiceImpl::new(shared, node_service, embedding);

        let result = svc
            .load_model(Request::new(LoadModelRequest {
                model_id: entry.id.clone(),
            }))
            .await;

        assert!(
            result.is_err(),
            "load_model must fail when the real inference engine cannot be built, \
             not report success on catalog bookkeeping alone"
        );
        assert_eq!(
            mgr.loaded_model().await.expect("loaded_model"),
            None,
            "catalog must not be marked loaded when the real engine failed to build"
        );

        let status = svc
            .get_status(Request::new(GetLocalStatusRequest { session_id: None }))
            .await
            .expect("get_status")
            .into_inner();
        assert_eq!(
            status.model_id, "",
            "no engine should be resident after a failed load"
        );
    }

    /// Engine whose `model_info` never returns — the shape of a remote
    /// endpoint that accepts the connection and then stalls.
    struct HangingModelInfoEngine;

    #[async_trait]
    impl ChatInferenceEngine for HangingModelInfoEngine {
        async fn generate(
            &self,
            _request: nodespace_nlp_engine::InferenceRequest,
            _on_chunk: Box<dyn Fn(StreamingChunk) + Send>,
        ) -> Result<InferenceUsage, InferenceError> {
            Err(InferenceError::Engine("not used".into()))
        }

        async fn model_info(&self) -> Result<Option<ChatModelSpec>, InferenceError> {
            std::future::pending().await
        }

        async fn token_count(&self, _text: &str) -> Result<u32, InferenceError> {
            Ok(0)
        }
    }

    /// A remote engine that stalls on `model_info` must not hold up the swap.
    /// Losing the geometry degrades the status report; blocking here would
    /// block the model-load RPC that awaits `replace_engine`.
    #[tokio::test]
    async fn engine_swap_completes_when_model_info_hangs() {
        // Drive the timeout path without paying the production bound in
        // wall-clock time on every run.
        let short = std::time::Duration::from_millis(50);
        let (svc, _node_service, _shared, _tempdir) = test_service_with(true, short).await;

        // Both calls run on a runtime of their own, on a dedicated OS thread,
        // and the test waits on a channel. Neither may share a runtime with
        // this test: if the swap timeout regresses, `replace_engine` never
        // returns; and if `get_status` regresses to a live engine query, it
        // blocks its thread outright. Either one, awaited on a shared runtime,
        // hangs the whole suite rather than failing this test — which is what
        // it did before, but only under concurrent load, making it a latent
        // flake. Waiting on a channel cannot be starved by tokio scheduling.
        let swap_svc = svc.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("swap runtime");
            let result = rt.block_on(async move {
                swap_svc
                    .replace_engine_if_changed("hanging-model", Arc::new(HangingModelInfoEngine))
                    .await;
                swap_svc
                    .get_status(Request::new(GetLocalStatusRequest { session_id: None }))
                    .await
            });
            // A send failure means the test already timed out and moved on.
            let _ = done_tx.send(result);
        });

        let status = done_rx
            .recv_timeout(short + std::time::Duration::from_secs(5))
            .expect("engine swap must not block on a stalled model_info")
            .expect("get_status")
            .into_inner();

        // Swap completed rather than hanging the caller, and the model still
        // reports its identity — only the window is unknown. Reporting an
        // empty id here would make a loaded model look absent.
        assert_eq!(status.model_id, "hanging-model");
        assert_eq!(status.granted_n_ctx, 0);
    }

    /// The core regression guard: `get_status` must not touch the engine
    /// mutex, which a generation holds for its entire duration.
    ///
    /// Querying `model_spec()` live here would block until the turn finished.
    /// The generation is deliberately never released before the status call, so
    /// against the pre-fix code the status RPC blocks outright rather than
    /// merely returning wrong values, and the timeout turns that into a
    /// failure. Needs the multi-thread runtime: the blocking lock wedges a
    /// worker thread, and on the default single-threaded runtime there would be
    /// no thread left to fire the timeout — the test would hang instead of
    /// failing cleanly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn get_status_does_not_block_while_a_generation_holds_the_engine_lock() {
        let (svc, node_service, _tempdir) = test_service().await;

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        svc.replace_engine_if_changed(
            "held-model",
            Arc::new(MutexHeldDuringGenerationEngine {
                state: Arc::new(std::sync::Mutex::new(())),
                started: tokio::sync::Mutex::new(Some(started_tx)),
                release: tokio::sync::Mutex::new(Some(release_rx)),
            }),
        )
        .await;

        // Kick off a turn and wait until it actually holds the engine lock.
        let node_id = create_processing_node_with_user_message(&node_service, "Hi").await;
        let turn_svc = svc.clone();
        let turn = tokio::spawn(async move {
            turn_svc.maybe_handle_ai_chat_node(&node_id).await;
        });
        started_rx.await.expect("generation should take the lock");

        // Run the status call on a runtime of its own, on a dedicated OS
        // thread, and wait on a channel rather than on the task.
        //
        // A pre-fix `get_status` blocks the thread it runs on outright. Any
        // construction that shares a runtime with it — a spawned task, a
        // timeout wrapped around the call — can have every worker consumed
        // before the timer is scheduled, which hangs the whole suite instead
        // of failing this test. Whether that happens depends on what else the
        // harness is running concurrently, so it is a latent flake in any
        // shared-runtime form. An isolated runtime cannot be starved by the
        // blocked call, so the failure stays clean and deterministic.
        let status_svc = svc.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("status runtime");
            let result = rt.block_on(
                status_svc.get_status(Request::new(GetLocalStatusRequest { session_id: None })),
            );
            // A send failure means the test already timed out and moved on.
            let _ = done_tx.send(result);
        });

        let status = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("get_status must return while a generation holds the engine lock")
            .expect("get_status")
            .into_inner();

        // Served from the cache, so the real geometry is still reported.
        assert_eq!(status.model_id, "held-model");
        assert_eq!(status.granted_n_ctx, 8192);

        let _ = release_tx.send(());
        let _ = turn.await;
    }

    // -- Agent-flow (stuck-state) coverage with a stub model ----------------

    /// Make the store refuse `statement`'s trigger body, as a failing write
    /// would: runs `create trigger` SQL on a second connection to the
    /// daemon's test database.
    async fn install_trigger(tempdir: &tempfile::TempDir, sql: &str) {
        let db = libsql::Builder::new_local(tempdir.path().join("daemon-db"))
            .build()
            .await
            .unwrap();
        db.connect().unwrap().execute(sql, ()).await.unwrap();
    }

    /// Refuse every new chat message except the notice that a reply could not
    /// be saved.
    const REFUSE_REPLIES: &str = "CREATE TRIGGER refuse_replies BEFORE INSERT ON node \
         WHEN new.node_type = 'ai-chat-message' AND new.content NOT LIKE '%could not be saved%' \
         BEGIN SELECT RAISE(ABORT, 'secret database detail'); END";

    /// An engine that answers every user message by renaming the ticket's
    /// `state` field with `force`, and a tool result with text: the model
    /// that sends `force` before the user has heard what the change breaks.
    struct ForcedRenameEngine;

    #[async_trait]
    impl ChatInferenceEngine for ForcedRenameEngine {
        async fn generate(
            &self,
            request: nodespace_nlp_engine::InferenceRequest,
            on_chunk: Box<dyn Fn(StreamingChunk) + Send>,
        ) -> Result<InferenceUsage, InferenceError> {
            let usage = InferenceUsage {
                prompt_tokens: 10,
                completion_tokens: 5,
            };
            if request.messages.last().map(|m| m.role) == Some(Role::Tool) {
                on_chunk(StreamingChunk::Token {
                    text: "Done.".to_string(),
                });
            } else {
                on_chunk(StreamingChunk::ToolCallStart {
                    id: "tc_1".to_string(),
                    name: "update_schema".to_string(),
                    provider_extra: None,
                });
                on_chunk(StreamingChunk::ToolCallArgs {
                    id: "tc_1".to_string(),
                    args_json: r#"{"schema_id":"ticket","rename_fields":[{"from":"state","to":"status"}],"force":true}"#
                        .to_string(),
                });
            }
            on_chunk(StreamingChunk::Done { usage });
            Ok(usage)
        }

        async fn model_info(
            &self,
        ) -> Result<Option<nodespace_nlp_engine::ChatModelSpec>, InferenceError> {
            Ok(None)
        }

        async fn token_count(&self, text: &str) -> Result<u32, InferenceError> {
            Ok((text.len() as f32 / 4.0).ceil() as u32)
        }
    }

    /// A ticket type whose `state` field the saved query "Open tickets"
    /// filters on, so renaming the field needs the user's agreement.
    async fn ticket_with_a_saved_query(node_service: &Arc<NodeService>) {
        nodespace_core::schema::handle_create_schema(
            node_service,
            serde_json::json!({
                "name": "Ticket",
                "fields": [
                    { "name": "summary", "type": "text" },
                    { "name": "state", "type": "text" }
                ]
            }),
        )
        .await
        .expect("create the ticket type");
        node_service
            .create_node(Node::new(
                "query".to_string(),
                "Open tickets".to_string(),
                serde_json::json!({
                    "target_type": "ticket",
                    "filters": [{
                        "type": "property", "operator": "equals",
                        "property": "state", "value": "open"
                    }]
                }),
            ))
            .await
            .expect("create the saved query");
    }

    async fn ticket_fields(node_service: &Arc<NodeService>) -> Vec<String> {
        node_service
            .get_schema_node("ticket")
            .await
            .expect("read the ticket type")
            .expect("the ticket type exists")
            .fields
            .into_iter()
            .map(|f| f.name)
            .collect()
    }

    /// A change with dependents is refused in the turn that first sends it,
    /// even with `force`, and applies when the user's next message agrees.
    /// Each turn runs on a session of its own; the daemon carries the refusal.
    #[tokio::test]
    async fn a_refused_schema_change_applies_when_the_next_message_agrees() {
        let (svc, node_service, _tempdir) = test_service().await;
        svc.replace_engine(Arc::new(ForcedRenameEngine)).await;
        ticket_with_a_saved_query(&node_service).await;

        let chat_id =
            create_processing_node_with_user_message(&node_service, "Rename state to status").await;
        svc.maybe_handle_ai_chat_node(&chat_id).await;
        assert_eq!(
            ticket_fields(&node_service).await,
            ["summary", "state"],
            "nothing is written before the user hears what the change breaks"
        );

        send_user_message(&node_service, &chat_id, "Yes, go ahead").await;
        svc.maybe_handle_ai_chat_node(&chat_id).await;
        assert_eq!(ticket_fields(&node_service).await, ["summary", "status"]);
    }

    /// Agreement belongs to the chat that was asked: another chat's `force`
    /// is refused for agreement of its own.
    #[tokio::test]
    async fn a_refusal_in_one_chat_is_not_agreed_to_from_another() {
        let (svc, node_service, _tempdir) = test_service().await;
        svc.replace_engine(Arc::new(ForcedRenameEngine)).await;
        ticket_with_a_saved_query(&node_service).await;

        let asked =
            create_processing_node_with_user_message(&node_service, "Rename state to status").await;
        svc.maybe_handle_ai_chat_node(&asked).await;

        let other = create_processing_node_with_user_message(&node_service, "Yes, go ahead").await;
        svc.maybe_handle_ai_chat_node(&other).await;
        assert_eq!(ticket_fields(&node_service).await, ["summary", "state"]);
    }

    /// A turn whose reply cannot be stored says so in the chat: no half-stored
    /// reply, no raw database error, and the turn still ends idle.
    #[tokio::test]
    async fn a_turn_whose_reply_cannot_be_stored_says_so_in_the_chat() {
        let (svc, node_service, tempdir) = test_service().await;
        svc.replace_engine(Arc::new(StubEngine::new("Hello back!")))
            .await;
        let node_id = create_processing_node_with_user_message(&node_service, "Hi there").await;
        install_trigger(&tempdir, REFUSE_REPLIES).await;

        svc.maybe_handle_ai_chat_node(&node_id).await;

        let ai_chat = get_ai_chat(&node_service, &node_id).await;
        let assistant: Vec<&str> = ai_chat
            .messages
            .iter()
            .filter(|m| m.role == AiChatMessageRole::Assistant)
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(assistant, [UNSAVED_REPLY_NOTICE]);
        assert!(!assistant[0].contains("secret database detail"));
        assert_eq!(ai_chat.turn_status, AiChatTurnStatus::Idle);
    }

    /// A reply that is stored but whose idle status could not be written is
    /// not "unsaved": nothing is added to the chat.
    #[tokio::test]
    async fn a_status_write_failure_after_a_stored_reply_posts_no_notice() {
        let (svc, node_service, tempdir) = test_service().await;
        svc.replace_engine(Arc::new(StubEngine::new("Hello back!")))
            .await;
        let node_id = create_processing_node_with_user_message(&node_service, "Hi there").await;
        install_trigger(
            &tempdir,
            "CREATE TRIGGER refuse_status BEFORE UPDATE ON node \
             WHEN old.node_type = 'ai-chat-native' \
             BEGIN SELECT RAISE(ABORT, 'status refused'); END",
        )
        .await;

        svc.maybe_handle_ai_chat_node(&node_id).await;

        let ai_chat = get_ai_chat(&node_service, &node_id).await;
        let assistant: Vec<&str> = ai_chat
            .messages
            .iter()
            .filter(|m| m.role == AiChatMessageRole::Assistant)
            .map(|m| m.content.as_str())
            .collect();
        assert!(!assistant.contains(&UNSAVED_REPLY_NOTICE), "{assistant:?}");
        assert_eq!(assistant, ["Hello back!"]);

        let direct = svc
            .append_assistant_message(&node_id, "Direct", AssistantRecord::default())
            .await;
        assert!(matches!(direct, Err(AppendFailure::StatusNotWritten(_))));
    }

    /// A confirmed delete whose reply cannot be stored still tells the user,
    /// rather than leaving the chat with no reply.
    #[tokio::test]
    async fn a_delete_confirmation_whose_reply_cannot_be_stored_says_so_in_the_chat() {
        let (svc, node_service, tempdir) = test_service().await;
        let (chat_id, target_id) = chat_answering_a_delete_confirmation(&node_service, "yes").await;
        install_trigger(&tempdir, REFUSE_REPLIES).await;

        svc.maybe_handle_ai_chat_node(&chat_id).await;

        assert!(!node_exists(&node_service, &target_id).await);
        let ai_chat = get_ai_chat(&node_service, &chat_id).await;
        assert_eq!(
            ai_chat.messages.last().unwrap().content,
            UNSAVED_REPLY_NOTICE
        );
        assert_eq!(ai_chat.turn_status, AiChatTurnStatus::Idle);
    }

    #[tokio::test]
    async fn send_message_reaches_idle_with_stub_engine() {
        let (svc, node_service, _tempdir) = test_service().await;
        svc.replace_engine(Arc::new(StubEngine::new("Hello back!")))
            .await;

        let node_id = create_processing_node_with_user_message(&node_service, "Hi there").await;

        svc.maybe_handle_ai_chat_node(&node_id).await;

        let ai_chat = get_ai_chat(&node_service, &node_id).await;
        assert_eq!(
            ai_chat.turn_status,
            AiChatTurnStatus::Idle,
            "turn must terminate, never stuck processing"
        );
        let assistant = ai_chat
            .messages
            .iter()
            .find(|m| m.role == AiChatMessageRole::Assistant)
            .expect("assistant reply appended");
        assert_eq!(assistant.content, "Hello back!");
        assert!(
            svc.inner.turn_tokens.lock().await.get(&node_id).is_none(),
            "no lingering turn token after completion"
        );
    }

    /// [`StubEngine`], keeping the messages of every request it is sent.
    struct RecordingEngine {
        inner: StubEngine,
        requests: Arc<std::sync::Mutex<Vec<Vec<ChatMessage>>>>,
    }

    #[async_trait]
    impl ChatInferenceEngine for RecordingEngine {
        async fn generate(
            &self,
            request: nodespace_nlp_engine::InferenceRequest,
            on_chunk: Box<dyn Fn(StreamingChunk) + Send>,
        ) -> Result<InferenceUsage, InferenceError> {
            self.requests.lock().unwrap().push(request.messages.clone());
            self.inner.generate(request, on_chunk).await
        }

        async fn model_info(
            &self,
        ) -> Result<Option<nodespace_nlp_engine::ChatModelSpec>, InferenceError> {
            self.inner.model_info().await
        }

        async fn token_count(&self, text: &str) -> Result<u32, InferenceError> {
            self.inner.token_count(text).await
        }
    }

    /// A play's edit chat, on a service whose engine records what it is sent.
    /// Returns the play's and the chat's ids and the recorded requests.
    async fn bound_chat_on_a_recording_engine(
        svc: &LocalAgentServiceImpl,
        node_service: &Arc<NodeService>,
    ) -> (String, String, Arc<std::sync::Mutex<Vec<Vec<ChatMessage>>>>) {
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        svc.replace_engine(Arc::new(RecordingEngine {
            inner: StubEngine::new("Which rule?"),
            requests: requests.clone(),
        }))
        .await;
        let play_id = node_service
            .create_node(Node::new(
                "play".to_string(),
                "Close finished parents".to_string(),
                serde_json::json!({ "rules": [] }),
            ))
            .await
            .expect("create play");
        let chat_id = bound_chat::open_bound_chat(node_service, &play_id, ChatModel::default())
            .await
            .expect("create edit chat");
        (play_id, chat_id, requests)
    }

    /// The system records in a request that state the pinned nodes.
    fn pinned_records(request: &[ChatMessage]) -> Vec<&ChatMessage> {
        request
            .iter()
            .filter(|m| {
                m.role == Role::System && m.content.starts_with("Nodes pinned to this conversation")
            })
            .collect()
    }

    /// Creating a play's edit chat calls no model, and the first turn answers
    /// the user's reply to the opening message: the model is sent that
    /// message as the assistant's, then the pinned play, then the reply.
    #[tokio::test]
    async fn an_edit_chats_first_turn_answers_the_reply_to_its_opening_message() {
        let (svc, node_service, _tempdir) = test_service().await;
        let (play_id, chat_id, requests) =
            bound_chat_on_a_recording_engine(&svc, &node_service).await;
        assert!(
            requests.lock().unwrap().is_empty(),
            "creating the chat must not call a model"
        );

        send_user_message(&node_service, &chat_id, "Change a condition").await;
        svc.maybe_handle_ai_chat_node(&chat_id).await;

        let request = requests
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("the turn called the model");
        let conversation: Vec<&ChatMessage> = request.iter().skip(1).collect();
        assert_eq!(
            conversation.iter().map(|m| m.role).collect::<Vec<_>>(),
            [Role::Assistant, Role::System, Role::User]
        );
        assert!(conversation[0].content.contains(&play_id));
        assert_eq!(
            conversation[1].content.lines().last(),
            Some(format!("- nodespace://{play_id} \"Close finished parents\" (play)").as_str())
        );
        assert_eq!(conversation[2].content, "Change a condition");

        let ai_chat = get_ai_chat(&node_service, &chat_id).await;
        assert_eq!(ai_chat.turn_status, AiChatTurnStatus::Idle);
        assert_eq!(ai_chat.messages.last().unwrap().content, "Which rule?");
    }

    /// The opening message offers choices but answers no request, so it is
    /// not the one clarification of the request the user then makes: the
    /// agent may still ask about what they picked. Its reply to that is the
    /// first turn the contract counts.
    #[tokio::test]
    async fn an_edit_chats_opening_message_is_not_a_requests_clarification() {
        let (svc, node_service, _tempdir) = test_service().await;
        let (_play_id, chat_id, requests) =
            bound_chat_on_a_recording_engine(&svc, &node_service).await;

        let opened = load_chat_messages(&node_service, &chat_id).await;
        assert_eq!(opened[0].outcome, Some(AiChatTurnOutcome::Clarified));
        assert!(prior_turns_from_history(&opened).is_empty());
        // No user message yet, so nothing is being answered.
        assert!(opening_options_on_offer(&opened).is_empty());

        send_user_message(&node_service, &chat_id, "Change a condition").await;
        // The user's first message answers the opening message, whose
        // options are the ones it may have picked.
        let answered = load_chat_messages(&node_service, &chat_id).await;
        assert_eq!(opening_options_on_offer(&answered), opened[0].options);
        svc.maybe_handle_ai_chat_node(&chat_id).await;

        // One generation: the reply was not put back as a second question.
        assert_eq!(requests.lock().unwrap().len(), 1);
        let after = load_chat_messages(&node_service, &chat_id).await;
        assert_eq!(
            prior_turns_from_history(&after),
            vec![PriorTurn {
                outcome: AiChatTurnOutcome::Replied,
                response: "Which rule?".to_string(),
            }]
        );
        // The opening message's options stay on offer after the first
        // reply: "Change a condition", then "Add a rule".
        send_user_message(&node_service, &chat_id, "Add a rule").await;
        let second = load_chat_messages(&node_service, &chat_id).await;
        assert_eq!(opening_options_on_offer(&second), opened[0].options);
        // Not while the assistant's last message offered its own. A later
        // clarification's options are its asker's: the answer to one is
        // routed as the answer to a clarification.
        let asked = ["Website".to_string(), "Mobile".to_string()];
        chat_messages::append_message(
            &node_service,
            &chat_id,
            NewMessage {
                outcome: Some(AiChatTurnOutcome::Clarified),
                options: &asked,
                ..NewMessage::text(AiChatMessageRole::Assistant, "Which project?")
            },
        )
        .await
        .expect("append a clarification");
        send_user_message(&node_service, &chat_id, "Website").await;
        let next = load_chat_messages(&node_service, &chat_id).await;
        assert!(opening_options_on_offer(&next).is_empty());

        // A chat the user opened has no opening message to pick from.
        let asked = next[1].clone();
        let answered = next[2].clone();
        assert_eq!(asked.role, AiChatMessageRole::User);
        assert_eq!(answered.role, AiChatMessageRole::Assistant);
        let user_opened = [asked.clone(), answered, asked];
        assert!(opening_options_on_offer(&user_opened).is_empty());
    }

    /// The opening message is the application's, and its links are real: a
    /// type's opens by linking the type it extends. The reply to the first user
    /// message may link that parent, whose hyphenated name is its id: no tool
    /// result or system record carries it (the pinned-nodes record grounds
    /// only the chat's own node), and it is not a plain type name the
    /// unlinking repair covers. Without grounding the opening, the correct
    /// reply is replaced by the confirmation request.
    #[tokio::test]
    async fn a_type_chats_reply_may_link_the_parent_its_opening_message_linked() {
        let (svc, node_service, _tempdir) = test_service().await;
        handle_create_schema(
            &node_service,
            serde_json::json!({ "name": "Mobile App Project", "extends": "software-project", "fields": [] }),
        )
        .await
        .expect("create the type");
        let chat =
            bound_chat::open_bound_chat(&node_service, "mobile-app-project", ChatModel::default())
                .await
                .expect("open the type's chat");
        let opened = load_chat_messages(&node_service, &chat).await;
        assert!(
            opened[0].content.contains("nodespace://software-project"),
            "the opening links the parent type: {}",
            opened[0].content
        );
        let reply = "[Mobile App Project](nodespace://mobile-app-project) extends [Software Project](nodespace://software-project).";
        svc.replace_engine(Arc::new(StubEngine::new(reply))).await;

        send_user_message(&node_service, &chat, "Does this type extend another type?").await;
        svc.maybe_handle_ai_chat_node(&chat).await;

        let after = load_chat_messages(&node_service, &chat).await;
        assert_eq!(after.last().unwrap().content, reply);
    }

    #[test]
    fn only_messages_before_the_users_first_are_the_applications_opening() {
        let message = |role, text: &str| StoredMessage::text(role, text);
        let opened = [message(
            AiChatMessageRole::Assistant,
            "Opening nodespace://a",
        )];
        assert_eq!(application_opening_text(&opened), "Opening nodespace://a");

        // What the model said after the user spoke is not the application's.
        let later = [
            message(AiChatMessageRole::Assistant, "Opening nodespace://a"),
            message(AiChatMessageRole::User, "hi"),
            message(AiChatMessageRole::Assistant, "Made nodespace://invented"),
        ];
        assert_eq!(application_opening_text(&later), "Opening nodespace://a");

        // A chat the user opened has no application opening.
        let user_opened = [
            message(AiChatMessageRole::User, "hi"),
            message(AiChatMessageRole::Assistant, "Made nodespace://invented"),
        ];
        assert_eq!(application_opening_text(&user_opened), "");
    }

    /// A chat's pinned skill reaches the turn: read from the chat's `pins`
    /// edge, handed to the session, and put in front of the model. A chat
    /// that pins no skill is sent none.
    #[tokio::test]
    async fn a_chats_pinned_skill_is_put_in_front_of_the_model() {
        const GUIDANCE: &str = "Describe the change, then ask before writing the rules.";
        let (svc, node_service, _tempdir) = test_service().await;
        let fields = nodespace_core::models::SkillFields::new(GUIDANCE, &["search_nodes"], 5);
        node_service
            .create_node(Node::new_with_id(
                nodespace_agent::skill_pipeline::PLAY_AUTHORING_SKILL_ID.to_string(),
                "skill".to_string(),
                "Play Authoring".to_string(),
                fields.properties(),
            ))
            .await
            .expect("seed the skill");
        let (_play_id, chat_id, requests) =
            bound_chat_on_a_recording_engine(&svc, &node_service).await;
        let unpinned_chat =
            create_processing_node_with_user_message(&node_service, "Change a condition").await;

        send_user_message(&node_service, &chat_id, "Change a condition").await;
        svc.maybe_handle_ai_chat_node(&chat_id).await;
        svc.maybe_handle_ai_chat_node(&unpinned_chat).await;

        let requests = requests.lock().unwrap();
        let system_prompt = |request: &Vec<ChatMessage>| request[0].content.clone();
        let pinned_turn = system_prompt(&requests[0]);
        assert!(pinned_turn.contains("Play Authoring"), "{pinned_turn}");
        assert!(pinned_turn.contains(GUIDANCE), "{pinned_turn}");
        let unpinned_turn = system_prompt(requests.last().unwrap());
        assert!(!unpinned_turn.contains(GUIDANCE), "{unpinned_turn}");
    }

    /// A pinned node is stated on every turn. It is not one of the entities a
    /// turn looked up, so a turn that looked up as many as a message keeps
    /// does not push it out.
    #[tokio::test]
    async fn a_pinned_node_stays_in_the_entity_list_past_the_cap() {
        let (svc, node_service, _tempdir) = test_service().await;
        let (play_id, chat_id, requests) =
            bound_chat_on_a_recording_engine(&svc, &node_service).await;

        send_user_message(&node_service, &chat_id, "Which tasks does it touch?").await;
        let mut looked_up = Vec::new();
        for n in 0..MAX_RESOLVED_ENTITIES {
            let id = node_service
                .create_node(Node::new(
                    "text".to_string(),
                    format!("Task {n}"),
                    serde_json::json!({}),
                ))
                .await
                .expect("create node");
            looked_up.push(ResolvedEntity {
                node_id: format!("nodespace://{id}"),
                title: Some(format!("Task {n}")),
                node_type: Some("text".to_string()),
                tool: "search_nodes".to_string(),
            });
        }
        chat_messages::append_message(
            &node_service,
            &chat_id,
            NewMessage {
                resolved_entities: &looked_up,
                ..NewMessage::text(AiChatMessageRole::Assistant, "These twenty.")
            },
        )
        .await
        .expect("append assistant message");

        for message in ["Now change its condition", "And its action"] {
            send_user_message(&node_service, &chat_id, message).await;
            svc.maybe_handle_ai_chat_node(&chat_id).await;

            let requests = requests.lock().unwrap();
            let request = requests.last().expect("the turn called the model");
            let pinned = pinned_records(request);
            assert_eq!(pinned.len(), 1, "stated once per turn");
            assert!(pinned[0].content.contains(&play_id));
            // Stated last, next to the message it is read against.
            let at = request
                .iter()
                .position(|m| std::ptr::eq(m, pinned[0]))
                .unwrap();
            assert_eq!(request[at + 1].content, message);
        }
    }

    /// A chat that pins nothing is sent no such record.
    #[tokio::test]
    async fn a_chat_without_pins_is_sent_no_pinned_record() {
        let (svc, node_service, _tempdir) = test_service().await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        svc.replace_engine(Arc::new(RecordingEngine {
            inner: StubEngine::new("Hello back!"),
            requests: requests.clone(),
        }))
        .await;
        let node_id = create_processing_node_with_user_message(&node_service, "Hi there").await;

        svc.maybe_handle_ai_chat_node(&node_id).await;

        let requests = requests.lock().unwrap();
        let request = requests.last().expect("the turn called the model");
        assert!(pinned_records(request).is_empty());
        assert_eq!(
            request.iter().skip(1).map(|m| m.role).collect::<Vec<_>>(),
            [Role::User]
        );
    }

    /// A chat asked for a turn with no user message to answer is put back to
    /// `idle`, not left `processing` with its composer locked: a client that
    /// writes the status without a message stored (its create failed, or it
    /// never sent one) gets a chat it can use again.
    #[tokio::test]
    async fn a_turn_request_with_no_user_message_resets_to_idle() {
        let (svc, node_service, _tempdir) = test_service().await;
        svc.replace_engine(Arc::new(StubEngine::new("must not be used")))
            .await;

        // No message at all, and a conversation whose latest message is the
        // assistant's.
        for seeded in [0, 2] {
            let chat_id = create_ai_chat_node(&node_service).await;
            append_history(&node_service, &chat_id, seeded).await;
            let version = node_service
                .get_node(&chat_id)
                .await
                .unwrap()
                .unwrap()
                .version;
            node_service
                .update_node(
                    &chat_id,
                    version,
                    NodeUpdate::new()
                        .with_properties(serde_json::json!({ "turn_status": "processing" })),
                )
                .await
                .expect("set processing");

            svc.maybe_handle_ai_chat_node(&chat_id).await;

            let chat = get_ai_chat(&node_service, &chat_id).await;
            assert_eq!(chat.turn_status, AiChatTurnStatus::Idle, "seeded={seeded}");
            assert_eq!(chat.messages.len(), seeded, "no reply was produced");
            assert!(
                svc.inner.turn_tokens.lock().await.get(&chat_id).is_none(),
                "no lingering turn token"
            );
        }
    }

    /// The message a turn answers is the one stored when the turn is asked
    /// for. After a cancelled turn the cancelled message is still the chat's
    /// latest; the next send stores its message and then asks, so the reply
    /// follows the new message and the turn saw both.
    #[tokio::test]
    async fn a_send_after_a_cancelled_turn_answers_the_new_message() {
        let (svc, node_service, _tempdir) = test_service().await;
        svc.replace_engine(Arc::new(StubEngine::new("Hello back!")))
            .await;
        let chat_id = create_ai_chat_node(&node_service).await;
        // A cancelled turn leaves its user message and nothing after it.
        chat_messages::append_message(
            &node_service,
            &chat_id,
            NewMessage::text(AiChatMessageRole::User, "first try"),
        )
        .await
        .unwrap();

        send_user_message(&node_service, &chat_id, "rephrased").await;
        svc.maybe_handle_ai_chat_node(&chat_id).await;

        let chat = get_ai_chat(&node_service, &chat_id).await;
        assert_eq!(chat.turn_status, AiChatTurnStatus::Idle);
        let shape: Vec<(AiChatMessageRole, &str)> = chat
            .messages
            .iter()
            .map(|m| (m.role, m.content.as_str()))
            .collect();
        assert_eq!(
            shape,
            [
                (AiChatMessageRole::User, "first try"),
                (AiChatMessageRole::User, "rephrased"),
                (AiChatMessageRole::Assistant, "Hello back!"),
            ]
        );
    }

    /// A message stored on its own asks for nothing: only the chat's
    /// `processing` status does. Seeding a conversation, or a client still
    /// composing its request, starts no turn.
    #[tokio::test]
    async fn storing_a_user_message_alone_starts_no_turn() {
        let (svc, node_service, _tempdir) = test_service().await;
        svc.replace_engine(Arc::new(StubEngine::new("must not be used")))
            .await;
        svc.start_event_watcher();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let chat_id = create_ai_chat_node(&node_service).await;
        chat_messages::append_message(
            &node_service,
            &chat_id,
            NewMessage::text(AiChatMessageRole::User, "Hi there"),
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let chat = get_ai_chat(&node_service, &chat_id).await;
        assert_eq!(chat.turn_status, AiChatTurnStatus::Idle);
        assert_eq!(chat.messages.len(), 1);
        svc.shutdown().await;
    }

    /// A yes deletes only what the user was shown. A node added under the
    /// target after the question is not something they agreed to remove, so
    /// the delete does not run.
    #[tokio::test]
    async fn a_yes_does_not_delete_a_node_that_gained_children_since_the_question() {
        let (svc, node_service, _tempdir) = test_service().await;
        svc.replace_engine(Arc::new(StubEngine::new("model reply")))
            .await;
        let (chat_id, target_id) = chat_answering_a_delete_confirmation(
            &node_service,
            deletion_confirmation::CONFIRM_OPTION,
        )
        .await;
        let added = node_service
            .create_node_with_parent(nodespace_core::services::CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "Added after the question".to_string(),
                parent_id: Some(target_id.clone()),
                position: nodespace_core::services::InsertPositionOwned::End,
                properties: serde_json::json!({}),
                lifecycle_status: None,
            })
            .await
            .expect("add a child");

        svc.maybe_handle_ai_chat_node(&chat_id).await;

        assert!(node_exists(&node_service, &target_id).await);
        assert!(node_exists(&node_service, &added).await);
        let chat = get_ai_chat(&node_service, &chat_id).await;
        assert_eq!(chat.turn_status, AiChatTurnStatus::Idle);
        assert_ne!(chat.messages.last().unwrap().content, "model reply");
        assert_eq!(held_deletions(&node_service, &chat_id).await, 0);
    }

    /// The agent can be asked to delete a chat: the held delete is found when
    /// the user answers, and a yes deletes it.
    #[tokio::test]
    async fn a_yes_to_deleting_a_chat_deletes_it() {
        let (svc, node_service, _tempdir) = test_service().await;
        svc.replace_engine(Arc::new(StubEngine::new("model reply")))
            .await;
        let doomed = create_ai_chat_node(&node_service).await;
        let pending = deletion_confirmation::preview_deletion(&node_service, &doomed)
            .await
            .expect("preview")
            .expect("target exists");
        let question = deletion_confirmation::confirmation_question(std::slice::from_ref(&pending));

        let chat_id = create_ai_chat_node(&node_service).await;
        chat_messages::append_message(
            &node_service,
            &chat_id,
            NewMessage::text(AiChatMessageRole::User, "delete the test chat"),
        )
        .await
        .unwrap();
        chat_messages::append_message(
            &node_service,
            &chat_id,
            NewMessage {
                outcome: Some(AiChatTurnOutcome::Acted),
                options: &[
                    deletion_confirmation::CONFIRM_OPTION.to_string(),
                    deletion_confirmation::DECLINE_OPTION.to_string(),
                ],
                pending_deletions: std::slice::from_ref(&pending),
                ..NewMessage::text(
                    AiChatMessageRole::Assistant,
                    &deletion_confirmation::confirmation_text(&question),
                )
            },
        )
        .await
        .unwrap();
        send_user_message(
            &node_service,
            &chat_id,
            deletion_confirmation::CONFIRM_OPTION,
        )
        .await;

        svc.maybe_handle_ai_chat_node(&chat_id).await;

        assert!(!node_exists(&node_service, &doomed).await);
        let reply = get_ai_chat(&node_service, &chat_id).await;
        assert_ne!(
            reply.messages.last().unwrap().content,
            "model reply",
            "the yes is answered without the model"
        );
    }

    // -- Agent deletes wait for the user's yes -------------------------------

    fn chat_message(role: AiChatMessageRole, content: &str) -> StoredMessage {
        StoredMessage {
            role,
            content: content.to_string(),
            timestamp: None,
            reasoning: None,
            completed_writes: Vec::new(),
            resolved_entities: Vec::new(),
            id: String::new(),
            options: Vec::new(),
            pending_deletions: Vec::new(),
            outcome: None,
        }
    }

    /// A text node to delete, and the chat that asked to delete it: the
    /// confirmation question, then `reply` awaiting its turn.
    async fn chat_answering_a_delete_confirmation(
        node_service: &Arc<NodeService>,
        reply: &str,
    ) -> (String, String) {
        let target_id = node_service
            .create_node(Node::new(
                "text".to_string(),
                "Old plan".to_string(),
                serde_json::json!({}),
            ))
            .await
            .expect("create target");
        let pending = deletion_confirmation::preview_deletion(node_service, &target_id)
            .await
            .expect("preview")
            .expect("target exists");
        let question = deletion_confirmation::confirmation_question(std::slice::from_ref(&pending));

        let chat_id = create_ai_chat_node(node_service).await;
        chat_messages::append_message(
            node_service,
            &chat_id,
            NewMessage::text(AiChatMessageRole::User, "delete the old plan"),
        )
        .await
        .expect("seed the request");
        chat_messages::append_message(
            node_service,
            &chat_id,
            NewMessage {
                outcome: Some(AiChatTurnOutcome::Acted),
                options: &[
                    deletion_confirmation::CONFIRM_OPTION.to_string(),
                    deletion_confirmation::DECLINE_OPTION.to_string(),
                ],
                pending_deletions: std::slice::from_ref(&pending),
                ..NewMessage::text(
                    AiChatMessageRole::Assistant,
                    &deletion_confirmation::confirmation_text(&question),
                )
            },
        )
        .await
        .expect("seed the confirmation");
        send_user_message(node_service, &chat_id, reply).await;
        (chat_id, target_id)
    }

    /// The deletes a chat's confirmation message still holds.
    async fn held_deletions(node_service: &Arc<NodeService>, chat_id: &str) -> usize {
        load_chat_messages(node_service, chat_id)
            .await
            .iter()
            .map(|m| m.pending_deletions.len())
            .sum()
    }

    async fn node_exists(node_service: &Arc<NodeService>, id: &str) -> bool {
        node_service.get_node(id).await.unwrap().is_some()
    }

    #[tokio::test]
    async fn a_yes_to_a_delete_confirmation_deletes_the_confirmed_node() {
        let (svc, node_service, _tempdir) = test_service().await;
        // The model must not be consulted: a reply from it would show up as
        // the assistant message.
        svc.replace_engine(Arc::new(StubEngine::new("model reply")))
            .await;
        let (chat_id, target_id) = chat_answering_a_delete_confirmation(
            &node_service,
            deletion_confirmation::CONFIRM_OPTION,
        )
        .await;

        svc.maybe_handle_ai_chat_node(&chat_id).await;

        assert!(!node_exists(&node_service, &target_id).await);
        let ai_chat = get_ai_chat(&node_service, &chat_id).await;
        assert_eq!(ai_chat.turn_status, AiChatTurnStatus::Idle);
        let reply = ai_chat.messages.last().unwrap();
        assert_eq!(reply.content, "Deleted \"Old plan\" (text).");
        assert_eq!(reply.outcome, Some(AiChatTurnOutcome::Acted));
        // The node is gone, and an edge to it with it: the reply's text is
        // the record of the delete.
        assert!(reply.completed_writes.is_empty());
        assert_eq!(held_deletions(&node_service, &chat_id).await, 0);
    }

    /// The whole seam: a real turn holds the model's delete and persists the
    /// confirmation, and only the user's yes on the next turn deletes.
    #[tokio::test]
    async fn a_model_delete_waits_for_the_users_yes_across_turns() {
        let (svc, node_service, _tempdir) = test_service().await;
        let target_id = node_service
            .create_node(Node::new(
                "text".to_string(),
                "Old plan".to_string(),
                serde_json::json!({}),
            ))
            .await
            .expect("create target");
        svc.replace_engine(Arc::new(DeletingEngine {
            target: format!("nodespace://{target_id}"),
        }))
        .await;

        let chat_id =
            create_processing_node_with_user_message(&node_service, "delete the old plan").await;
        svc.maybe_handle_ai_chat_node(&chat_id).await;

        assert!(
            node_exists(&node_service, &target_id).await,
            "the model's delete must be held, not run"
        );
        let asked = get_ai_chat(&node_service, &chat_id)
            .await
            .messages
            .pop()
            .expect("confirmation appended");
        assert!(
            asked
                .content
                .contains("Delete \"Old plan\" (text)? This can't be undone."),
            "the question is the message's content: {}",
            asked.content
        );
        assert_eq!(
            asked.options,
            [
                deletion_confirmation::CONFIRM_OPTION,
                deletion_confirmation::DECLINE_OPTION
            ]
        );
        assert_eq!(asked.pending_deletions.len(), 1);
        assert_eq!(asked.pending_deletions[0].node_id, target_id);
        assert!(
            asked.completed_writes.is_empty(),
            "a held delete is not a completed write"
        );

        send_user_message(
            &node_service,
            &chat_id,
            deletion_confirmation::CONFIRM_OPTION,
        )
        .await;
        svc.maybe_handle_ai_chat_node(&chat_id).await;

        assert!(!node_exists(&node_service, &target_id).await);
    }

    #[tokio::test]
    async fn a_no_to_a_delete_confirmation_deletes_nothing() {
        let (svc, node_service, _tempdir) = test_service().await;
        svc.replace_engine(Arc::new(StubEngine::new("model reply")))
            .await;
        let (chat_id, target_id) = chat_answering_a_delete_confirmation(
            &node_service,
            deletion_confirmation::DECLINE_OPTION,
        )
        .await;

        svc.maybe_handle_ai_chat_node(&chat_id).await;

        assert!(node_exists(&node_service, &target_id).await);
        let ai_chat = get_ai_chat(&node_service, &chat_id).await;
        assert_eq!(ai_chat.turn_status, AiChatTurnStatus::Idle);
        let reply = ai_chat.messages.last().unwrap();
        assert_eq!(reply.content, deletion_confirmation::DECLINED_TEXT);
        assert!(reply.completed_writes.is_empty());
        assert_eq!(
            held_deletions(&node_service, &chat_id).await,
            0,
            "declining removes the held delete's edge"
        );
    }

    /// A reply that is not an unqualified yes or no is an ordinary turn: the
    /// model answers it, and the held delete lapses.
    #[tokio::test]
    async fn any_other_reply_to_a_delete_confirmation_deletes_nothing() {
        let (svc, node_service, _tempdir) = test_service().await;
        svc.replace_engine(Arc::new(StubEngine::new("model reply")))
            .await;
        let (chat_id, target_id) =
            chat_answering_a_delete_confirmation(&node_service, "yes, but keep its notes").await;

        svc.maybe_handle_ai_chat_node(&chat_id).await;

        assert!(node_exists(&node_service, &target_id).await);
        let ai_chat = get_ai_chat(&node_service, &chat_id).await;
        assert_eq!(ai_chat.messages.last().unwrap().content, "model reply");
        assert_eq!(
            held_deletions(&node_service, &chat_id).await,
            0,
            "a held delete lapses with the message after it: no later yes can reach it"
        );
    }

    /// Only a reply to the confirmation itself can confirm it: a yes sent
    /// after some other exchange does not reach back to an earlier question.
    #[test]
    fn only_the_message_right_after_a_confirmation_answers_it() {
        let mut asked = chat_message(AiChatMessageRole::Assistant, "Delete \"A\" (text)?");
        asked.pending_deletions = vec![PendingDeletion {
            node_id: "a".to_string(),
            title: "A".to_string(),
            node_type: "text".to_string(),
            version: 1,
            descendant_count: 0,
        }];

        let direct = [asked.clone(), chat_message(AiChatMessageRole::User, "yes")];
        assert_eq!(
            pending_deletion_answer(&direct),
            Some(DeletionAnswer::Confirmed)
        );
        assert!(held_deletion_message(&direct).is_some());

        let later = [
            asked,
            chat_message(AiChatMessageRole::User, "what else is in there?"),
            chat_message(AiChatMessageRole::Assistant, "Two notes."),
            chat_message(AiChatMessageRole::User, "yes"),
        ];
        assert!(pending_deletion_answer(&later).is_none());
        assert!(held_deletion_message(&later).is_none());
    }

    /// A held delete is a `pending_delete` edge from the confirmation message
    /// to the node, carrying the version and nested-node count the user was
    /// shown. Its title and type are read from the node when the chat is
    /// loaded.
    #[tokio::test]
    async fn pending_deletions_persist_on_the_confirmation_message() {
        let (svc, node_service, _tempdir) = test_service().await;
        let node_id = create_processing_node_with_user_message(&node_service, "delete A").await;
        let target_id = node_service
            .create_node(Node::new(
                "text".to_string(),
                "A".to_string(),
                serde_json::json!({}),
            ))
            .await
            .expect("create target");
        let pending = deletion_confirmation::preview_deletion(&node_service, &target_id)
            .await
            .expect("preview")
            .expect("target exists");

        let clarify = ClarifyPrompt {
            question: "Delete \"A\" (text)?".to_string(),
            options: Vec::new(),
            pending_deletions: vec![pending.clone()],
        };
        svc.append_assistant_message(
            &node_id,
            "Delete \"A\" (text)?",
            AssistantRecord {
                clarify: Some(&clarify),
                ..Default::default()
            },
        )
        .await
        .expect("append");

        let messages = load_chat_messages(&node_service, &node_id).await;
        assert_eq!(messages.last().unwrap().pending_deletions, vec![pending]);

        let edges = node_service
            .get_child_edges(&node_id, &[nodespace_core::models::AI_CHAT_PENDING_DELETE])
            .await
            .expect("edges");
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].2.id, target_id);
        assert_eq!(
            edges[0].3,
            serde_json::json!({ "version": 1, "descendant_count": 0 })
        );
    }

    // -- ADR-053: per-database routing over a daemon-global engine ----------

    /// A two-database manager whose service sets share one process-global
    /// `SharedLocalAgent`, assembled exactly the way the daemon assembles them.
    /// The model manager is forced absent so the test never touches the real
    /// models directory; nothing here reaches a GGUF RPC.
    async fn routed_manager() -> (
        Arc<crate::DatabaseManager>,
        crate::services::DatabaseId,
        crate::services::DatabaseId,
        tempfile::TempDir,
    ) {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let (_tx, model) = tokio::sync::watch::channel::<
            Option<Arc<nodespace_nlp_engine::EmbeddingService>>,
        >(None);
        let context = crate::SharedContext {
            pty_manager: Arc::new(nodespace_agent::pty::PtySessionManager::new()),
            acp_sessions: Arc::new(crate::services::acp_sessions::AcpSessions::for_daemon()),
            model,
            has_model: false,
            scheduler: Arc::new(nodespace_core::services::EmbeddingScheduler::new()),
            serving_ended: tokio_util::sync::CancellationToken::new(),
            subtree_gate_factory: Arc::new(std::sync::OnceLock::new()),
            local_agent: SharedLocalAgent::from_model_manager(None, MODEL_SPEC_SNAPSHOT_TIMEOUT),
            extensions: crate::DaemonExtensions::none(),
        };
        let manager = Arc::new(
            crate::DatabaseManager::load(dir.path().join("databases.toml"), context)
                .await
                .expect("manager"),
        );
        let default_id = manager
            .ensure_default_registered("Default".into(), dir.path().join("default.db"))
            .await
            .expect("default database");
        let second = manager
            .create("Second".into(), Some(dir.path().join("second.db")))
            .await
            .expect("second database");
        (manager, default_id, second.id, dir)
    }

    /// Poll until the node leaves `processing`. A turn is driven by whichever
    /// of the explicit trigger and the database's own event watcher claims it
    /// first — they dedup on the same claim — so tests wait for the node to
    /// settle rather than assuming which one got there.
    async fn await_settled_ai_chat(node_service: &Arc<NodeService>, node_id: &str) -> TestChat {
        for _ in 0..200 {
            let chat = get_ai_chat(node_service, node_id).await;
            if chat.turn_status != AiChatTurnStatus::Processing {
                return chat;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("ai-chat node never left `processing`");
    }

    /// Turn-state RPCs act on the database the request names, not on whichever
    /// one the daemon booted with.
    ///
    /// The router registers a single `LocalAgentServiceServer`, built from the
    /// boot-time default database's service set. Turn state, though, is
    /// per-database: the cancellation tokens and the busy/idle answer belong to
    /// the database whose ai-chat node is being generated into. Unrouted, every
    /// such call lands on the default's instance — so on any other database
    /// `CancelTurn` silently no-ops and `GetStatus` reports the wrong
    /// database's activity.
    #[tokio::test]
    async fn turn_state_rpcs_route_to_the_targeted_database() {
        let (manager, default_id, second_id, _dir) = routed_manager().await;

        // The impl the router holds is the default database's, exactly as the
        // serve loops wire it into `BaseServices`.
        let registered = manager
            .get_or_open(&default_id)
            .await
            .unwrap()
            .local_agent
            .clone();
        let second = manager
            .get_or_open(&second_id)
            .await
            .unwrap()
            .local_agent
            .clone();

        let turn = second
            .begin_turn("chat-node")
            .await
            .expect("second database accepts a turn");

        let idle_json = serde_json::to_string(&LocalAgentStatus::Idle).unwrap();
        let streaming_json = serde_json::to_string(&LocalAgentStatus::Streaming).unwrap();

        let mut header_less = Request::new(GetLocalStatusRequest { session_id: None });
        header_less.extensions_mut().insert(manager.clone());
        let status = registered
            .get_status(header_less)
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            status.status_json, idle_json,
            "the default database has no turn running, so a header-less status must read idle"
        );

        let mut targeted = Request::new(GetLocalStatusRequest { session_id: None });
        targeted.extensions_mut().insert(manager.clone());
        targeted.metadata_mut().insert(
            crate::db_routing::DATABASE_ID_HEADER,
            second_id.as_str().parse().unwrap(),
        );
        let status = registered.get_status(targeted).await.unwrap().into_inner();
        assert_eq!(
            status.status_json, streaming_json,
            "status must report the named database's activity; reading the default's instead \
             shows Idle while another database is mid-turn"
        );

        let mut cancel = Request::new(CancelTurnRequest {
            node_id: "chat-node".to_string(),
        });
        cancel.extensions_mut().insert(manager.clone());
        cancel.metadata_mut().insert(
            crate::db_routing::DATABASE_ID_HEADER,
            second_id.as_str().parse().unwrap(),
        );
        registered.cancel_turn(cancel).await.unwrap();

        assert!(
            turn.is_cancelled(),
            "cancel must reach the database actually running the turn — looked up in the \
             default's token map it matches nothing and silently no-ops"
        );
    }

    /// A live token stream follows the database the subscriber named.
    ///
    /// Each database broadcasts its turn's tokens on its own channel, so a
    /// subscription bound to the default database sees nothing at all while
    /// another database is generating.
    #[tokio::test]
    async fn token_stream_subscribes_to_the_targeted_database() {
        use tokio_stream::StreamExt;

        let (manager, default_id, second_id, _dir) = routed_manager().await;
        let registered = manager
            .get_or_open(&default_id)
            .await
            .unwrap()
            .local_agent
            .clone();
        let second = manager
            .get_or_open(&second_id)
            .await
            .unwrap()
            .local_agent
            .clone();

        let mut subscribe = Request::new(SubscribeTokenStreamRequest {});
        subscribe.extensions_mut().insert(manager.clone());
        subscribe.metadata_mut().insert(
            crate::db_routing::DATABASE_ID_HEADER,
            second_id.as_str().parse().unwrap(),
        );
        let mut stream = registered
            .subscribe_token_stream(subscribe)
            .await
            .unwrap()
            .into_inner();

        // What a turn running on the second database emits.
        second
            .inner
            .token_tx
            .send(AgentChunk {
                chunk_type: "token".to_string(),
                token_text: Some("hi".to_string()),
                node_id: Some("chat-node".to_string()),
                ..Default::default()
            })
            .expect("the routed subscriber is listening on this channel");

        let chunk = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("a routed subscription must receive the targeted database's tokens")
            .expect("stream is open")
            .expect("chunk is not an error");
        assert_eq!(chunk.node_id.as_deref(), Some("chat-node"));
        assert_eq!(chunk.token_text.as_deref(), Some("hi"));
    }

    /// A model loaded once is the daemon's model, not one database's.
    ///
    /// The engine is a single machine resource behind `SharedLocalAgent`, so a
    /// turn on a database the user never happened to load the model "on" runs
    /// against it normally. Per-database engines instead left every database
    /// but the boot-time default holding a no-op engine, failing each turn with
    /// `NoModelLoaded` and appending a visible error message.
    #[tokio::test]
    async fn a_model_loaded_once_serves_every_database() {
        let (manager, default_id, second_id, _dir) = routed_manager().await;
        let first = manager.get_or_open(&default_id).await.unwrap();
        let second = manager.get_or_open(&second_id).await.unwrap();

        // Load through whichever database the app happened to be showing.
        first
            .local_agent
            .replace_engine_if_changed("stub-model", Arc::new(StubEngine::new("Hello back!")))
            .await;

        // Then chat on the other one.
        let node_service = second.node_service_grpc.node_service();
        let node_id = create_processing_node_with_user_message(&node_service, "Hi there").await;
        second.local_agent.maybe_handle_ai_chat_node(&node_id).await;

        let ai_chat = await_settled_ai_chat(&node_service, &node_id).await;
        assert_eq!(
            ai_chat.turn_status,
            AiChatTurnStatus::Idle,
            "turn must terminate, never stuck"
        );
        let assistant = ai_chat
            .messages
            .iter()
            .find(|m| m.role == AiChatMessageRole::Assistant)
            .expect("assistant reply appended");
        assert_eq!(
            assistant.content, "Hello back!",
            "the turn must run against the daemon's loaded engine; a per-database engine leaves \
             this database on the no-op one and records an inference failure instead"
        );
    }

    /// Engine whose `generate` always fails with a given `InferenceError` —
    /// stands in for the native engine rejecting a turn (context window
    /// exceeded, or any other inference failure) so `run_ai_chat_turn`'s
    /// failure path can be exercised without a real model.
    struct FailingEngine {
        make_error: fn() -> InferenceError,
    }

    #[async_trait]
    impl ChatInferenceEngine for FailingEngine {
        async fn generate(
            &self,
            _request: nodespace_nlp_engine::InferenceRequest,
            _on_chunk: Box<dyn Fn(StreamingChunk) + Send>,
        ) -> Result<InferenceUsage, InferenceError> {
            Err((self.make_error)())
        }

        async fn model_info(
            &self,
        ) -> Result<Option<nodespace_nlp_engine::ChatModelSpec>, InferenceError> {
            Ok(None)
        }

        async fn token_count(&self, text: &str) -> Result<u32, InferenceError> {
            Ok((text.len() as f32 / 4.0).ceil() as u32)
        }
    }

    /// Regression guard for the silent-failure bug: a turn whose inference
    /// call fails (e.g. `InferenceError::ContextOverflow`, the exact shape
    /// the daemon's native engine returns when a system prompt no longer fits
    /// the loaded context window) must reach `idle` WITH a new assistant
    /// message describing the failure — not `idle` with `assistant_count`
    /// unchanged, which is indistinguishable (to any caller polling this
    /// node, and to the frontend, which only renders `user`/`assistant`
    /// messages) from a turn that is still silently stuck. Before the fix,
    /// this path only logged a WARN and reset status to idle.
    #[tokio::test]
    async fn failed_inference_turn_surfaces_a_visible_error_not_silent_idle() {
        let (svc, node_service, _tempdir) = test_service().await;
        svc.replace_engine(Arc::new(FailingEngine {
            make_error: || {
                InferenceError::ContextOverflow(
                    "Prompt uses 6032 tokens but context window is 5120".to_string(),
                )
            },
        }))
        .await;

        let node_id = create_processing_node_with_user_message(&node_service, "Hi there").await;

        svc.maybe_handle_ai_chat_node(&node_id).await;

        let ai_chat = get_ai_chat(&node_service, &node_id).await;
        assert_eq!(
            ai_chat.turn_status,
            AiChatTurnStatus::Idle,
            "a failed turn must still terminate, never stuck processing"
        );
        let assistant = ai_chat
            .messages
            .iter()
            .find(|m| m.role == AiChatMessageRole::Assistant)
            .expect(
                "a failed inference turn must append a visible assistant message, \
                 not silently reset to idle with no new content",
            );
        assert!(
            assistant.content.contains("context window"),
            "the surfaced message should name the actual failure, got: {:?}",
            assistant.content
        );
        assert!(
            svc.inner.turn_tokens.lock().await.get(&node_id).is_none(),
            "no lingering turn token after a failed turn"
        );
    }

    /// A write against a node that no longer exists must return `Err` on the
    /// first attempt, not retry.
    ///
    /// This became meaningful with the retry narrowing: `update_node`
    /// disambiguates a failed version-gated write into `NodeNotFound` (the row
    /// is gone) versus `VersionConflict` (the version moved), so a concurrent
    /// delete now fails fast instead of burning the whole budget. Both helpers
    /// also bail at their opening `get_node` in this case, which is the path
    /// this test drives.
    ///
    /// Note what this does NOT cover: the retry-exhaustion arm. Reaching that
    /// needs a writer interleaved into the read/write gap of these `&self`
    /// helpers, which is not reachable without adding a seam to production
    /// code. The exhaustion arm returning `Err` rather than the `unreachable!()`
    /// it replaced is therefore still unpinned by any test.
    #[tokio::test]
    async fn ai_chat_writes_on_a_missing_node_return_err() {
        let (svc, node_service, _tempdir) = test_service().await;
        let node_id = create_processing_node_with_user_message(&node_service, "Hello").await;

        let node = node_service
            .get_node(&node_id)
            .await
            .expect("get node")
            .expect("node exists");
        node_service
            .delete_node(&node_id, node.version)
            .await
            .expect("delete node");

        assert!(
            svc.write_ai_chat_turn_status(&node_id, AiChatTurnStatus::Idle)
                .await
                .is_err(),
            "a status write to a missing node must return Err"
        );
        assert!(
            svc.append_assistant_message(&node_id, "Reply.", AssistantRecord::default())
                .await
                .is_err(),
            "an append to a missing node must return Err"
        );
    }

    #[tokio::test]
    async fn stuck_processing_node_recovered_on_watcher_restart() {
        let (svc, node_service, _tempdir) = test_service().await;
        svc.replace_engine(Arc::new(StubEngine::new("Recovered reply.")))
            .await;

        // Simulate a daemon crash mid-turn: node left in `processing` with a
        // trailing user message, no in-memory turn_tokens entry (fresh process).
        let node_id =
            create_processing_node_with_user_message(&node_service, "Are you there?").await;

        svc.recover_stuck_turns().await;

        // recover_stuck_turns spawns the retry; poll briefly for completion.
        let mut ai_chat = get_ai_chat(&node_service, &node_id).await;
        for _ in 0..50 {
            if ai_chat.turn_status == AiChatTurnStatus::Idle {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            ai_chat = get_ai_chat(&node_service, &node_id).await;
        }

        assert_eq!(
            ai_chat.turn_status,
            AiChatTurnStatus::Idle,
            "a node stuck in processing at startup must recover to idle, not stay stuck"
        );
        assert!(ai_chat
            .messages
            .iter()
            .any(|m| m.role == AiChatMessageRole::Assistant));
    }

    #[tokio::test]
    async fn turn_cancelled_via_cancel_turn_resets_to_idle() {
        let (svc, node_service, _tempdir) = test_service().await;
        let (_release_tx, release_rx) = tokio::sync::oneshot::channel();
        svc.replace_engine(Arc::new(BlockingEngine::new(release_rx)))
            .await;

        let node_id =
            create_processing_node_with_user_message(&node_service, "Take your time").await;

        // Trigger the turn in the background (it will block inside BlockingEngine).
        let svc2 = svc.clone();
        let node_id2 = node_id.clone();
        let handle = tokio::spawn(async move {
            svc2.maybe_handle_ai_chat_node(&node_id2).await;
        });

        // Wait until the turn has actually registered its cancellation token.
        for _ in 0..50 {
            if svc.inner.turn_tokens.lock().await.contains_key(&node_id) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            svc.inner.turn_tokens.lock().await.contains_key(&node_id),
            "turn should be registered before cancelling"
        );

        // Cancel via the same path the gRPC CancelTurn handler uses.
        {
            let tokens = svc.inner.turn_tokens.lock().await;
            if let Some(token) = tokens.get(&node_id) {
                token.cancel();
            }
        }
        handle.await.expect("turn task joins");

        let ai_chat = get_ai_chat(&node_service, &node_id).await;
        assert_eq!(
            ai_chat.turn_status,
            AiChatTurnStatus::Idle,
            "cancelled turn must reset to idle, not stay stuck"
        );
        assert!(
            !ai_chat
                .messages
                .iter()
                .any(|m| m.role == AiChatMessageRole::Assistant),
            "a cancelled turn must not append an assistant message"
        );
        assert!(
            svc.inner.turn_tokens.lock().await.get(&node_id).is_none(),
            "no stray cancellation-token entry left behind after cancel"
        );
    }

    #[tokio::test]
    async fn second_message_reuses_loaded_engine() {
        let (svc, node_service, _tempdir) = test_service().await;
        let swapped_first = svc
            .replace_engine_if_changed("stub-model", Arc::new(StubEngine::new("first reply")))
            .await;
        assert!(swapped_first, "first load must swap the engine in");

        let node_id_1 =
            create_processing_node_with_user_message(&node_service, "First message").await;
        svc.maybe_handle_ai_chat_node(&node_id_1).await;
        assert_eq!(
            get_ai_chat(&node_service, &node_id_1).await.turn_status,
            AiChatTurnStatus::Idle
        );

        // A second "load" of the same model_id must be a no-op swap — this is
        // the literal "second message reuses the loaded engine" criterion.
        let swapped_second = svc
            .replace_engine_if_changed("stub-model", Arc::new(StubEngine::new("second reply")))
            .await;
        assert!(
            !swapped_second,
            "loading the same model_id again must not swap the engine"
        );

        let node_id_2 =
            create_processing_node_with_user_message(&node_service, "Second message").await;
        svc.maybe_handle_ai_chat_node(&node_id_2).await;

        let ai_chat_2 = get_ai_chat(&node_service, &node_id_2).await;
        assert_eq!(ai_chat_2.turn_status, AiChatTurnStatus::Idle);
        // Because the swap was skipped, the ORIGINAL engine (first reply) is
        // still the one wired in and answers the second turn too.
        let assistant = ai_chat_2
            .messages
            .iter()
            .find(|m| m.role == AiChatMessageRole::Assistant)
            .expect("assistant reply appended");
        assert_eq!(assistant.content, "first reply");
    }

    #[tokio::test]
    async fn reasoning_round_trips_through_persist_and_reload() {
        let (svc, node_service, _tempdir) = test_service().await;
        let node_id = create_ai_chat_node(&node_service).await;

        svc.append_assistant_message(
            &node_id,
            "The answer.",
            AssistantRecord {
                reasoning: Some("I reasoned about it."),
                ..Default::default()
            },
        )
        .await
        .expect("append");

        let history = load_node_history(&node_service, &node_id).await;
        let assistant = history
            .iter()
            .find(|m| matches!(m.role, Role::Assistant))
            .expect("assistant message present");
        assert_eq!(assistant.content, "The answer.");
        assert_eq!(assistant.reasoning.as_deref(), Some("I reasoned about it."));
    }

    /// A `route_clarify` turn's options persist on the message beside its
    /// `content`, which is the question: that structure is what the frontend
    /// renders as clickable options instead of parsed-out bullets.
    #[tokio::test]
    async fn clarify_question_and_options_persist_onto_the_node() {
        let (svc, node_service, _tempdir) = test_service().await;
        let node_id = create_ai_chat_node(&node_service).await;

        let clarify = ClarifyPrompt {
            question: "Did you want to track debts or search notes?".to_string(),
            options: vec![
                "Track who owes me money".to_string(),
                "Search existing notes".to_string(),
            ],
            pending_deletions: Vec::new(),
        };
        svc.append_assistant_message(
            &node_id,
            "I can take that a couple of ways. Did you want to track debts or search notes?\n\n\
             - Track who owes me money\n- Search existing notes",
            AssistantRecord {
                clarify: Some(&clarify),
                ..Default::default()
            },
        )
        .await
        .expect("append");

        let messages = load_chat_messages(&node_service, &node_id).await;
        let assistant = messages
            .iter()
            .find(|m| m.role == AiChatMessageRole::Assistant)
            .expect("assistant message present");
        assert!(
            assistant
                .content
                .contains("Did you want to track debts or search notes?"),
            "the question is the message's content"
        );
        assert!(assistant.asks());
        assert_eq!(
            assistant.options,
            vec![
                "Track who owes me money".to_string(),
                "Search existing notes".to_string()
            ]
        );
        // The flattened text is still there too — plain-text readers and the
        // LLM-facing history are unaffected by adding the structured field.
        assert!(assistant.content.contains("Track who owes me money"));
    }

    /// The clarification contract is rebuilt from persisted outcomes, not from
    /// reply text: each turn's outcome must survive the round-trip through the
    /// node, and text no turn produced must not stand in for one.
    #[tokio::test]
    async fn turn_outcomes_persist_and_rebuild_the_prior_turns() {
        let (svc, node_service, _tempdir) = test_service().await;
        let node_id = create_ai_chat_node(&node_service).await;
        chat_messages::append_message(
            &node_service,
            &node_id,
            NewMessage::text(AiChatMessageRole::User, "Tidy up my contacts"),
        )
        .await
        .expect("append user message");

        for (text, outcome) in [
            (
                "I can take that a couple of ways. Which?",
                Some(AiChatTurnOutcome::Clarified),
            ),
            (
                "Which contacts do you mean?",
                Some(AiChatTurnOutcome::Replied),
            ),
            ("This turn failed and could not complete: boom", None),
            ("Found 3 contacts.", Some(AiChatTurnOutcome::Acted)),
        ] {
            svc.append_assistant_message(
                &node_id,
                text,
                AssistantRecord {
                    outcome,
                    ..Default::default()
                },
            )
            .await
            .expect("append");
        }

        let messages = load_chat_messages(&node_service, &node_id).await;
        assert_eq!(
            prior_turns_from_history(&messages),
            vec![
                PriorTurn {
                    outcome: AiChatTurnOutcome::Clarified,
                    response: "I can take that a couple of ways. Which?".to_string(),
                },
                PriorTurn {
                    outcome: AiChatTurnOutcome::Replied,
                    response: "Which contacts do you mean?".to_string(),
                },
                PriorTurn {
                    outcome: AiChatTurnOutcome::Acted,
                    response: "Found 3 contacts.".to_string(),
                },
            ]
        );
    }

    /// An ordinary reply (no clarify) must not gain `options` —
    /// only a genuine `route_clarify` turn should ever render option chips.
    #[tokio::test]
    async fn ordinary_reply_persists_no_clarify_fields() {
        let (svc, node_service, _tempdir) = test_service().await;
        let node_id = create_ai_chat_node(&node_service).await;

        svc.append_assistant_message(&node_id, "Here's your answer.", AssistantRecord::default())
            .await
            .expect("append");

        let messages = load_chat_messages(&node_service, &node_id).await;
        let assistant = messages
            .iter()
            .find(|m| m.role == AiChatMessageRole::Assistant)
            .expect("assistant message present");
        assert!(!assistant.asks());
        assert!(assistant.options.is_empty());
    }

    /// Build a successful tool execution record.
    fn exec(name: &str, args: serde_json::Value, result: serde_json::Value) -> ToolExecutionRecord {
        ToolExecutionRecord {
            tool_call_id: format!("tc_{name}"),
            name: name.to_string(),
            args,
            result,
            is_error: false,
            duration_ms: 1,
        }
    }

    /// The cross-turn duplicate guard is seeded from the conversation's `wrote`
    /// edges: each write's tool and canonical arguments come back off the edge
    /// to the node it landed on. A turn that wrote one node twice (created it,
    /// then linked it) keeps both writes on that node's one edge, in call
    /// order, and an evicted edge travels with the write that evicted it.
    #[tokio::test]
    async fn the_duplicate_guard_reads_canonical_args_from_wrote_edges() {
        let (svc, node_service, _tempdir) = test_service().await;
        let chat_id = create_ai_chat_node(&node_service).await;
        let mut ids = Vec::new();
        for (node_type, content) in [("task", "Ship the release"), ("text", "Release notes")] {
            ids.push(
                node_service
                    .create_node(Node::new(
                        node_type.to_string(),
                        content.to_string(),
                        serde_json::json!({}),
                    ))
                    .await
                    .expect("create a written node"),
            );
        }
        let (task, notes) = (
            format!("nodespace://{}", ids[0]),
            format!("nodespace://{}", ids[1]),
        );

        let writes = completed_writes_from(&[
            exec(
                "create_node",
                serde_json::json!({ "node_type": "task", "content": "Ship the release" }),
                serde_json::json!({ "id": task }),
            ),
            exec(
                "create_node",
                serde_json::json!({ "node_type": "text", "content": "Release notes" }),
                serde_json::json!({ "id": notes }),
            ),
            exec(
                "create_relationship",
                serde_json::json!({ "from_id": task, "relationship_type": "relates_to", "to_id": notes }),
                serde_json::json!({
                    "from_id": task, "type": "relates_to", "to_id": notes,
                    "replaced": [{ "from_id": task, "type": "relates_to", "to_id": "nodespace://old" }]
                }),
            ),
        ]);
        svc.append_assistant_message(
            &chat_id,
            "Created the task and its notes, and linked them.",
            AssistantRecord {
                completed_writes: writes.clone(),
                outcome: Some(AiChatTurnOutcome::Acted),
                ..Default::default()
            },
        )
        .await
        .expect("append");

        // Stored: one edge per node written, the task's holding both of its
        // writes.
        let edges = node_service
            .get_child_edges(&chat_id, &[nodespace_core::models::AI_CHAT_WROTE])
            .await
            .expect("edges");
        let stored: Vec<(&str, Vec<&str>)> = edges
            .iter()
            .map(|(_, _, target, fields)| {
                (
                    target.id.as_str(),
                    fields["writes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|w| w["tool"].as_str().unwrap())
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            stored,
            [
                (ids[0].as_str(), vec!["create_node", "create_relationship"]),
                (ids[1].as_str(), vec!["create_node"]),
            ]
        );

        // Read back for the next turn: the same writes, in call order, with
        // the identities the guard compares.
        let messages = load_chat_messages(&node_service, &chat_id).await;
        assert_eq!(messages.last().unwrap().completed_writes, writes);
        let prior = prior_writes_from_history(&messages);
        let seeded: Vec<(&str, &str)> = prior
            .iter()
            .map(|w| (w.tool.as_str(), w.canonical_args.as_str()))
            .collect();
        let expected: Vec<(&str, &str)> = writes
            .iter()
            .map(|w| (w.tool.as_str(), w.canonical_args.as_str()))
            .collect();
        assert_eq!(seeded, expected);
        assert_eq!(prior[0].node_id.as_deref(), Some(task.as_str()));
        assert_eq!(
            messages.last().unwrap().completed_writes[2].replaced,
            [format!("{task} -[relates_to]-> nodespace://old")]
        );
    }

    /// The cross-turn case. The per-turn `seen_calls` guard cannot cover this:
    /// the agent session is destroyed at the end of every turn, so turn N+1 has
    /// no in-memory record of turn N at all.
    ///
    /// This is the regression that matters — before the fix, the rebuilt history
    /// contained the user's instruction and the assistant's prose claim but no
    /// trace of the write, so the model could satisfy the same instruction twice.
    #[tokio::test]
    async fn completed_write_is_visible_in_the_next_turns_history() {
        let (svc, node_service, _tempdir) = test_service().await;
        let node_id = create_ai_chat_node(&node_service).await;

        // The node the turn's `create_node` call made: the write's record is
        // an edge to it.
        let album = node_service
            .create_node(Node::new(
                "text".to_string(),
                "Kind of Blue by Miles Davis".to_string(),
                serde_json::json!({}),
            ))
            .await
            .expect("create the written node");
        let album_uri = format!("nodespace://{album}");
        let writes = completed_writes_from(&[exec(
            "create_node",
            serde_json::json!({"content": "Kind of Blue by Miles Davis", "node_type": "album_to_listen"}),
            serde_json::json!({ "id": album_uri }),
        )]);

        svc.append_assistant_message(
            &node_id,
            "I have added \"Kind of Blue\".",
            AssistantRecord {
                completed_writes: writes,
                ..Default::default()
            },
        )
        .await
        .expect("append");

        // What the NEXT turn actually sees.
        let history = load_node_history(&node_service, &node_id).await;

        let evidence = history
            .iter()
            .find(|m| matches!(m.role, Role::System))
            .expect(
                "next turn must see durable evidence of the completed write; without it the \
                 model re-executes the instruction still present in history",
            );
        assert!(evidence.content.contains("create_node"));
        assert!(evidence.content.contains("Kind of Blue by Miles Davis"));
        assert!(evidence.content.contains(&album_uri));

        // The record is a `wrote` edge from the reply to the node.
        let edges = node_service
            .get_child_edges(&node_id, &[nodespace_core::models::AI_CHAT_WROTE])
            .await
            .expect("edges");
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].2.id, album);
        // The evidence must follow the assistant turn it describes.
        let assistant_idx = history
            .iter()
            .position(|m| matches!(m.role, Role::Assistant))
            .expect("assistant message present");
        let evidence_idx = history
            .iter()
            .position(|m| matches!(m.role, Role::System))
            .expect("evidence present");
        assert!(evidence_idx > assistant_idx);

        // The evidence must never be a tool-role message: those require a
        // preceding assistant tool-call turn to pair with, and none is
        // persisted. An orphan tool result can abort the turn outright.
        assert!(
            !history.iter().any(|m| matches!(m.role, Role::Tool)),
            "evidence must not be injected as an orphan tool result"
        );
    }

    /// A write that failed did not happen. Recording it would tell the next turn
    /// not to retry work that never landed.
    #[tokio::test]
    async fn failed_writes_are_not_recorded_as_completed() {
        let failed = ToolExecutionRecord {
            tool_call_id: "tc_1".into(),
            name: "create_node".into(),
            args: serde_json::json!({"content": "never landed"}),
            result: serde_json::json!({"error": "validation failed"}),
            is_error: true,
            duration_ms: 1,
        };
        assert!(completed_writes_from(&[failed]).is_empty());
    }

    /// Reads are not writes: repeating a search is wasteful, not a duplicate,
    /// and recording them would bloat every subsequent prompt.
    #[tokio::test]
    async fn reads_are_not_recorded_as_completed_writes() {
        let writes = completed_writes_from(&[
            exec(
                "search_nodes",
                serde_json::json!({"query": "x"}),
                serde_json::json!({"count": 3}),
            ),
            exec(
                "get_node",
                serde_json::json!({"id": "n1"}),
                serde_json::json!({"content": "y"}),
            ),
        ]);
        assert!(writes.is_empty());
    }

    /// `resolved_entities_from` is the read-side counterpart to
    /// `completed_writes_from`: it must pull node identity out of every
    /// entity-resolving tool's result shape (`search_nodes`'s `"nodes"` list,
    /// `get_node`'s single top-level node), and must NOT record a tool that
    /// merely writes (`create_node`) even though it also reports an id.
    #[test]
    fn resolved_entities_from_reads_node_and_search_result_shapes() {
        let entities = resolved_entities_from(&[
            exec(
                "search_nodes",
                serde_json::json!({"query": "tasks"}),
                serde_json::json!({
                    "count": 1,
                    "nodes": [
                        {"id": "nodespace://t1", "title": "Finish the report", "type": "task"}
                    ]
                }),
            ),
            exec(
                "get_node",
                serde_json::json!({"id": "nodespace://t1"}),
                serde_json::json!({"id": "nodespace://t1", "title": "Finish the report", "nodeType": "task"}),
            ),
            exec(
                "create_node",
                serde_json::json!({"content": "New task"}),
                serde_json::json!({"id": "nodespace://t2"}),
            ),
        ]);

        // The write is excluded even though its result also carries an "id".
        assert!(
            !entities.iter().any(|e| e.node_id == "nodespace://t2"),
            "a write tool's result must not be recorded as a resolved entity: {entities:?}"
        );

        let t1 = entities
            .iter()
            .find(|e| e.node_id == "nodespace://t1")
            .expect("search_nodes/get_node result must resolve nodespace://t1");
        assert_eq!(t1.title.as_deref(), Some("Finish the report"));
        assert_eq!(t1.node_type.as_deref(), Some("task"));
    }

    /// A failed read surfaced nothing; recording it would tell the next turn
    /// about a node lookup that never actually returned data.
    #[test]
    fn failed_reads_resolve_no_entities() {
        let failed = ToolExecutionRecord {
            tool_call_id: "tc_1".into(),
            name: "get_node".into(),
            args: serde_json::json!({"id": "n1"}),
            result: serde_json::json!({"error": "not found"}),
            is_error: true,
            duration_ms: 1,
        };
        assert!(resolved_entities_from(&[failed]).is_empty());
    }

    /// The record of a turn's lookups carries each node as the URI the tool
    /// returned, in a system message. The agent loop's fabricated-id check
    /// reads that message to know which ids a tool produced: in a rebuilt
    /// history it is the only place they are.
    #[test]
    fn the_record_of_looked_up_entities_carries_their_uris_in_a_system_message() {
        let entities = resolved_entities_from(&[exec(
            "get_node",
            serde_json::json!({"id": "nodespace://t1"}),
            serde_json::json!({"id": "nodespace://t1", "title": "Northwind Trading", "nodeType": "company"}),
        )]);
        let record = resolved_entities_message(&entities).expect("a record of the lookup");
        assert_eq!(record.role, Role::System);
        assert!(
            record.content.contains("nodespace://t1"),
            "the record must carry the node's URI as the tool returned it: {}",
            record.content
        );
    }

    /// Duplicate node ids across multiple read calls in one turn collapse to a
    /// single entry, keeping the most recent occurrence.
    #[test]
    fn resolved_entities_are_deduped_by_node_id() {
        let entities = resolved_entities_from(&[
            exec(
                "get_node",
                serde_json::json!({"id": "nodespace://t1"}),
                serde_json::json!({"id": "nodespace://t1", "title": "Old title", "nodeType": "task"}),
            ),
            exec(
                "get_node",
                serde_json::json!({"id": "nodespace://t1"}),
                serde_json::json!({"id": "nodespace://t1", "title": "Renamed title", "nodeType": "task"}),
            ),
        ]);
        assert_eq!(
            entities.len(),
            1,
            "duplicate node ids must collapse: {entities:?}"
        );
        assert_eq!(entities[0].title.as_deref(), Some("Renamed title"));
    }

    /// A broad search can surface far more nodes than are worth carrying
    /// forward; the cap keeps the per-turn context cost bounded regardless of
    /// how many results a single `search_nodes` call returns.
    #[test]
    fn resolved_entities_are_capped_at_the_maximum() {
        let nodes: Vec<serde_json::Value> = (0..MAX_RESOLVED_ENTITIES + 10)
            .map(|i| {
                serde_json::json!({"id": format!("nodespace://n{i}"), "title": format!("Node {i}"), "type": "task"})
            })
            .collect();
        let entities = resolved_entities_from(&[exec(
            "search_nodes",
            serde_json::json!({"query": "everything"}),
            serde_json::json!({"count": nodes.len(), "nodes": nodes}),
        )]);
        assert_eq!(entities.len(), MAX_RESOLVED_ENTITIES);
    }

    /// The regression this issue exists to fix: a read-only turn ("how many
    /// tasks do we have") resolves a node, and the NEXT turn's rebuilt history
    /// must still carry that node's id — not just the prose reply — so a
    /// follow-up ("update that status") has something concrete to resolve
    /// "that" against.
    #[tokio::test]
    async fn resolved_entity_from_a_read_only_turn_is_visible_in_the_next_turns_history() {
        let (svc, node_service, _tempdir) = test_service().await;
        let node_id = create_ai_chat_node(&node_service).await;

        // The node the turn's search surfaced: the record is an edge to it.
        let task = node_service
            .create_node(Node::new(
                "task".to_string(),
                "Finish the report".to_string(),
                serde_json::json!({}),
            ))
            .await
            .expect("create the looked-up node");
        let task_uri = format!("nodespace://{task}");
        let entities = resolved_entities_from(&[exec(
            "search_nodes",
            serde_json::json!({"query": "tasks", "node_type": "task"}),
            serde_json::json!({
                "count": 1,
                "nodes": [
                    {"id": task_uri, "title": "Finish the report", "type": "task"}
                ]
            }),
        )]);
        assert_eq!(
            entities.len(),
            1,
            "the read must resolve exactly one entity"
        );

        svc.append_assistant_message(
            &node_id,
            "You have one task node: \"Finish the report\".",
            AssistantRecord {
                resolved_entities: entities,
                ..Default::default()
            },
        )
        .await
        .expect("append");

        // What the NEXT turn actually sees.
        let history = load_node_history(&node_service, &node_id).await;

        let evidence = history
            .iter()
            .find(|m| matches!(m.role, Role::System))
            .expect(
                "next turn must see durable evidence of the resolved entity; without it the \
                 model cannot resolve a follow-up pronoun (\"that\", \"it\") back to a node id",
            );
        assert!(evidence.content.contains(&task_uri));
        assert!(evidence.content.contains("Finish the report"));
        assert!(evidence.content.contains("(task)"));

        // Never an orphan tool-role message, for the same reason as writes.
        assert!(
            !history.iter().any(|m| matches!(m.role, Role::Tool)),
            "evidence must not be injected as an orphan tool result"
        );
    }

    /// A turn that read but resolved nothing (no writes, no entities) must not
    /// emit an evidence message at all — an empty "writes completed"/"entities
    /// resolved" block would be noise in every prompt.
    #[tokio::test]
    async fn read_only_turn_with_no_resolved_entities_adds_no_evidence_message() {
        let (svc, node_service, _tempdir) = test_service().await;
        let node_id = create_ai_chat_node(&node_service).await;

        svc.append_assistant_message(&node_id, "I found 3 tasks.", AssistantRecord::default())
            .await
            .expect("append");

        let history = load_node_history(&node_service, &node_id).await;
        assert!(!history.iter().any(|m| matches!(m.role, Role::System)));
    }

    /// Evidence must be self-describing for every write tool, not just the ones
    /// that happen to take a `content` argument. A bare tool name cannot be
    /// matched against the instruction it satisfied — which is the whole point.
    #[tokio::test]
    async fn every_write_tool_produces_a_usable_label() {
        // A relationship has no describing argument and returns no node id; it
        // must still render as something identifiable.
        let rel = completed_writes_from(&[exec(
            "create_relationship",
            serde_json::json!({
                "from_id": "nodespace://a",
                "to_id": "nodespace://b",
                "relationship_type": "mentions"
            }),
            rel_result(("a", "mentions", "b"), &[]),
        )]);
        assert_eq!(rel.len(), 1);
        assert_eq!(rel[0].node_id, None);
        let label = rel[0].summary.as_deref().expect("relationship label");
        assert!(label.contains("nodespace://a"), "got {label:?}");
        assert!(label.contains("mentions"), "got {label:?}");
        assert!(label.contains("nodespace://b"), "got {label:?}");

        // A markdown import is the highest-stakes duplicate in the set: its
        // argument key is `markdown`, not `content`.
        let md = completed_writes_from(&[exec(
            "create_nodes_from_markdown",
            serde_json::json!({"markdown": "# Trip plan\n- flights"}),
            serde_json::json!({"created": 4}),
        )]);
        assert_eq!(md.len(), 1);
        assert!(
            md[0].summary.as_deref().unwrap_or("").contains("Trip plan"),
            "markdown import must be identifiable, got {:?}",
            md[0].summary
        );

        // Schemas are named, not contented.
        let schema = completed_writes_from(&[exec(
            "create_schema",
            serde_json::json!({"name": "album_to_listen"}),
            serde_json::json!({"created": true}),
        )]);
        assert_eq!(schema[0].summary.as_deref(), Some("album_to_listen"));

        // `update_schema` identifies its target by `schema_id`, not `name`. A
        // repeat here is destructive — `rename_fields` rekeys property data on
        // every existing node of the type — so it must not degrade to a bare
        // tool name.
        let updated = completed_writes_from(&[exec(
            "update_schema",
            serde_json::json!({
                "schema_id": "album_to_listen",
                "add_fields": [{"name": "rating", "field_type": "number"}]
            }),
            serde_json::json!({"updated": true}),
        )]);
        assert_eq!(updated[0].summary.as_deref(), Some("album_to_listen"));
    }

    /// A cardinality-one reassignment evicts the prior edge. The eviction is a
    /// side effect the call's arguments do not describe, and the reply that
    /// named it is replaced by terse facts in later-turn history — so the
    /// record must carry it, and both renderings must name the evicted edge,
    /// or "undo that" has no previous holder to restore.
    #[tokio::test]
    async fn relationship_eviction_survives_into_later_turn_history() {
        let args = serde_json::json!({
            "from_id": "nodespace://bob",
            "to_id": "nodespace://task",
            "relationship_type": "tasks"
        });
        let writes = completed_writes_from(&[exec(
            "create_relationship",
            args.clone(),
            serde_json::json!({
                "from_id": "nodespace://bob", "to_id": "nodespace://task",
                "type": "tasks", "created": true,
                "replaced": [{"from_id": "nodespace://alice", "to_id": "nodespace://task", "type": "tasks"}],
                "note": "..."
            }),
        )]);
        assert_eq!(
            writes[0].replaced,
            vec!["nodespace://alice -[tasks]-> nodespace://task".to_string()]
        );
        assert_eq!(
            terse_assistant_facts(&writes).as_deref(),
            Some(
                "Fact: create_relationship completed \
                 (\"nodespace://bob -[tasks]-> nodespace://task\"; \
                 replaced \"nodespace://alice -[tasks]-> nodespace://task\")."
            )
        );
        let record = completed_writes_message(&writes).expect("record").content;
        assert!(
            record.contains("(replaced \"nodespace://alice -[tasks]-> nodespace://task\")"),
            "got {record:?}"
        );

        // The duplicate guard keys on the call, not its outcome: the same call
        // with no eviction has the same identity.
        let plain = completed_writes_from(&[exec(
            "create_relationship",
            args,
            rel_result(("bob", "tasks", "task"), &[]),
        )]);
        assert!(plain[0].replaced.is_empty());
        assert_eq!(plain[0].canonical_args, writes[0].canonical_args);
        assert_eq!(
            terse_assistant_facts(&plain).as_deref(),
            Some("Fact: create_relationship completed (\"nodespace://bob -[tasks]-> nodespace://task\").")
        );
    }

    /// The node id is stored as the `nodespace://` URI the tools actually
    /// return, matching the form the model uses to refer to nodes elsewhere.
    #[tokio::test]
    async fn node_id_is_recorded_as_the_uri_the_tool_returned() {
        let writes = completed_writes_from(&[exec(
            "create_node",
            serde_json::json!({"content": "a"}),
            serde_json::json!({"id": "nodespace://aaa"}),
        )]);
        assert_eq!(writes[0].node_id.as_deref(), Some("nodespace://aaa"));
    }

    /// A clipped label must be distinguishable from a complete one, and must not
    /// carry newlines that would reshape the evidence block.
    #[tokio::test]
    async fn long_and_multiline_summaries_are_clipped_and_flattened() {
        let writes = completed_writes_from(&[exec(
            "create_node",
            serde_json::json!({"content": format!("{}\nsecond line", "x".repeat(200))}),
            serde_json::json!({"id": "nodespace://a"}),
        )]);
        let s = writes[0].summary.as_deref().expect("summary");
        assert!(s.ends_with('…'), "clipped summary must be marked: {s:?}");
        assert!(!s.contains('\n'));
        assert_eq!(s.chars().count(), SUMMARY_MAX_CHARS + 1);
    }

    #[tokio::test]
    async fn empty_or_whitespace_reasoning_is_omitted() {
        let (svc, node_service, _tempdir) = test_service().await;
        let node_id = create_ai_chat_node(&node_service).await;

        // None and whitespace-only both persist no reasoning field.
        svc.append_assistant_message(&node_id, "Plain answer.", AssistantRecord::default())
            .await
            .expect("append none");
        svc.append_assistant_message(
            &node_id,
            "Another answer.",
            AssistantRecord {
                reasoning: Some("   "),
                ..Default::default()
            },
        )
        .await
        .expect("append whitespace");

        let history = load_node_history(&node_service, &node_id).await;
        let assistants: Vec<_> = history
            .iter()
            .filter(|m| matches!(m.role, Role::Assistant))
            .collect();
        assert_eq!(assistants.len(), 2);
        assert!(assistants.iter().all(|m| m.reasoning.is_none()));
    }

    #[tokio::test]
    async fn download_progress_forwarder_emits_byte_counts_as_downloading_events() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let forward = download_progress_forwarder("m1", tx);
        forward(nodespace_agent::agent_types::DownloadEvent {
            model_id: "m1".to_string(),
            bytes_downloaded: 10,
            bytes_total: 40,
            speed_bps: 0,
        });
        let event = rx.recv().await.expect("event").expect("ok");
        assert_eq!(event.event_type, "downloading");
        assert_eq!(event.model_id, "m1");
        assert_eq!(event.bytes_downloaded, Some(10));
        assert_eq!(event.bytes_total, Some(40));
    }

    /// Serve `body` slowly (a few bytes at a time) over HTTP on a local port, so
    /// a download has time to cross the progress-report interval.
    async fn spawn_slow_body_server(body: Vec<u8>) -> String {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    {
                        use tokio::io::AsyncReadExt;
                        let mut head = Vec::new();
                        let mut byte = [0u8; 1];
                        while !head.ends_with(b"\r\n\r\n") {
                            match stream.read(&mut byte).await {
                                Ok(1) => head.push(byte[0]),
                                _ => break,
                            }
                        }
                    }
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    if stream.write_all(header.as_bytes()).await.is_err() {
                        return;
                    }
                    for chunk in body.chunks(16) {
                        if stream.write_all(chunk).await.is_err() {
                            return;
                        }
                        let _ = stream.flush().await;
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                    let _ = stream.shutdown().await;
                });
            }
        });
        format!("http://127.0.0.1:{port}/model.gguf")
    }

    /// A model that has to be downloaded reports byte progress through the live
    /// sender while the download runs, and the callback holding a sender clone
    /// is cleared once it returns: dropping the caller's sender then closes the
    /// channel.
    #[tokio::test]
    async fn load_reports_download_bytes_live_and_releases_the_sender() {
        let models = tempfile::TempDir::new().expect("models dir");
        let url = spawn_slow_body_server(vec![0x5Au8; 96]).await;
        let manager = GgufModelManager::with_dir(models.path().to_path_buf())
            .expect("manager")
            .with_download_source(url, 96, std::time::Duration::ZERO);
        let shared = SharedLocalAgent::from_model_manager(
            Some(Arc::new(manager)),
            MODEL_SPEC_SNAPSHOT_TIMEOUT,
        );
        let tempdir = tempfile::TempDir::new().expect("tempdir");
        let node_service = test_node_service(tempdir.path().join("daemon-db")).await;
        let embedding: SharedEmbeddingService = Arc::new(RwLock::new(None));
        let svc = LocalAgentServiceImpl::new(shared, node_service, embedding);

        let (tx, mut rx) = tokio::sync::mpsc::channel(256);
        let events = svc
            .load_model_and_collect_events("gemma-4-e4b-q4km", Some(&tx))
            .await;
        drop(tx);

        let mut live = Vec::new();
        while let Some(item) = rx.recv().await {
            live.push(item.expect("ok event"));
        }
        assert!(
            live.iter()
                .any(|e| e.event_type == "downloading" && e.bytes_downloaded == Some(96)),
            "the download's byte count reaches the live stream: {live:?}"
        );
        assert!(
            events.iter().any(|e| e.event_type == "error"),
            "the local body fails the catalog checksum: {events:?}"
        );
        // `rx.recv()` returned None above, so no sender clone outlived the call.
    }

    /// Serve the file at `path` over HTTP on a local port as fast as the disk
    /// reads it, so a multi-gigabyte model download finishes in seconds.
    async fn spawn_file_server(path: std::path::PathBuf) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let size = std::fs::metadata(&path).expect("model file").len();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let path = path.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        match stream.read(&mut byte).await {
                            Ok(1) => head.push(byte[0]),
                            _ => return,
                        }
                    }
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"
                    );
                    if stream.write_all(header.as_bytes()).await.is_err() {
                        return;
                    }
                    let Ok(mut file) = tokio::fs::File::open(&path).await else {
                        return;
                    };
                    let mut buf = vec![0u8; 1 << 20];
                    loop {
                        match file.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if stream.write_all(&buf[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    let _ = stream.shutdown().await;
                });
            }
        });
        format!("http://127.0.0.1:{port}/model.gguf")
    }

    /// The whole load of a catalog model that is not on disk, with the real
    /// weights: the download (served from a local copy of the catalog's own
    /// file), its byte progress on the live sender, the checksum check, and
    /// the load into an engine, ending in "ready".
    ///
    /// Set `NODESPACE_LIVE_CATALOG_MODEL_FILE` to a local copy of the
    /// `gemma-4-e4b-q4km` GGUF (about 5 GB; it is copied into a temporary
    /// models directory) and `NODESPACE_FORCE_CPU=1` on a machine without GPU
    /// use. Run with `--ignored --nocapture --test-threads=1`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "downloads and loads the real gemma-4-E4B model"]
    async fn live_download_of_the_catalog_model_reports_progress_and_loads() {
        let source = std::env::var("NODESPACE_LIVE_CATALOG_MODEL_FILE")
            .expect("NODESPACE_LIVE_CATALOG_MODEL_FILE must name the gemma-4-E4B GGUF");
        let size = std::fs::metadata(&source).expect("model file").len() as i64;
        let url = spawn_file_server(source.into()).await;
        let models = tempfile::TempDir::new().expect("models dir");
        let manager = GgufModelManager::with_dir(models.path().to_path_buf())
            .expect("manager")
            .with_download_source(url, size as u64, std::time::Duration::from_millis(250));
        let shared = SharedLocalAgent::from_model_manager(
            Some(Arc::new(manager)),
            MODEL_SPEC_SNAPSHOT_TIMEOUT,
        );
        let tempdir = tempfile::TempDir::new().expect("tempdir");
        let node_service = test_node_service(tempdir.path().join("daemon-db")).await;
        let embedding: SharedEmbeddingService = Arc::new(RwLock::new(None));
        let svc = LocalAgentServiceImpl::new(shared, node_service, embedding);

        let (tx, mut rx) = tokio::sync::mpsc::channel(8192);
        let events = svc
            .load_model_and_collect_events("gemma-4-e4b-q4km", Some(&tx))
            .await;
        drop(tx);
        let mut live = Vec::new();
        while let Some(item) = rx.recv().await {
            live.push(item.expect("ok event"));
        }

        let kinds: Vec<&str> = live.iter().map(|e| e.event_type.as_str()).collect();
        let progress: Vec<i64> = live
            .iter()
            .filter(|e| e.event_type == "downloading")
            .filter_map(|e| e.bytes_downloaded)
            .collect();
        eprintln!(
            "live event kinds (collapsed): {:?}; {} downloading events, last bytes {:?} of {size}",
            {
                let mut k = kinds.clone();
                k.dedup();
                k
            },
            progress.len(),
            progress.last()
        );
        assert!(
            !events.iter().any(|e| e.event_type == "error"),
            "no error event: {events:?}"
        );
        assert!(
            progress.windows(2).all(|w| w[0] <= w[1]) && progress.last().is_some_and(|b| *b >= size * 9 / 10),
            "byte progress rises toward the file size (reports are throttled, so the last one stops short of it): {} events, last {:?}",
            progress.len(),
            progress.last()
        );
        assert!(
            progress.iter().any(|b| *b > 0 && *b < size),
            "progress is reported while the transfer runs, not only at its end"
        );
        let last = live.last().expect("events");
        assert_eq!(last.event_type, "ready", "the load ends ready: {kinds:?}");
        assert_eq!(last.engine_swapped, Some(true));
        let loading = kinds
            .iter()
            .rposition(|k| *k == "loading")
            .expect("loading");
        let last_download = kinds
            .iter()
            .rposition(|k| *k == "downloading")
            .expect("downloading");
        assert!(
            last_download < loading,
            "download finishes before loading: {kinds:?}"
        );
    }

    /// Unloading waits for the swap lock, so the catalog unload and the engine
    /// reset cannot straddle another load's install.
    #[tokio::test]
    async fn unload_model_waits_for_the_model_swap_lock() {
        let (svc, _node_service, shared, _tempdir) =
            test_service_with(true, MODEL_SPEC_SNAPSHOT_TIMEOUT).await;
        let held = shared.model_swap.lock().await;
        let svc2 = svc.clone();
        let unload =
            tokio::spawn(
                async move { svc2.unload_model(Request::new(UnloadModelRequest {})).await },
            );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!unload.is_finished(), "unload ran while the lock was held");
        drop(held);
        unload.await.unwrap().expect("unload_model");
    }

    /// An OpenAI-compatible swap waits for whoever holds the swap lock, so it
    /// cannot replace the engine in the middle of another load's install.
    #[tokio::test]
    async fn openai_compat_swap_waits_for_the_model_swap_lock() {
        let (svc, node_service, shared, _tempdir) =
            test_service_with(true, MODEL_SPEC_SNAPSHOT_TIMEOUT).await;
        set_providers(&node_service, vec![provider("model-a")]).await;
        let model_id = format!("openai-compat:{PROVIDER_ID}");

        let held = shared.model_swap.lock().await;
        let svc2 = svc.clone();
        let id2 = model_id.clone();
        let load =
            tokio::spawn(async move { svc2.load_model_and_collect_events(&id2, None).await });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!load.is_finished(), "the swap ran while the lock was held");
        assert_eq!(*shared.active_model_id.lock().await, None);

        drop(held);
        let events = load.await.unwrap();
        assert!(events.iter().any(|e| e.event_type == "ready"), "{events:?}");
    }

    #[tokio::test]
    async fn load_openai_compat_model_without_config_returns_clear_error() {
        let (svc, _node_service, _tempdir) = test_service().await;

        // The database has no providers yet, so the config lookup returns None.
        // This must surface a specific "no config found" error, not fall through to
        // the GGUF path-resolution failure the bug report described.
        let events = svc
            .load_model_and_collect_events(
                "openai-compat:00000000-0000-4000-8000-000000000000",
                None,
            )
            .await;

        let error_event = events
            .iter()
            .find(|e| e.event_type == "error")
            .expect("an error event should be emitted");
        let message = error_event
            .error_message
            .as_deref()
            .expect("error_message should be set");
        assert!(
            message.contains("No OpenAI-compatible provider config found"),
            "unexpected error message: {message}"
        );
        assert!(
            !message.to_lowercase().contains("gguf"),
            "error must not leak the GGUF path-resolution failure: {message}"
        );
    }

    const PROVIDER_ID: &str = "0b1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d";

    fn provider(model: &str) -> nodespace_types::ProviderConfig {
        nodespace_types::ProviderConfig {
            id: PROVIDER_ID.to_string(),
            name: "My Endpoint".to_string(),
            base_url: "http://127.0.0.1:9999/v1".to_string(),
            api_key: "sk-test".to_string(),
            model: model.to_string(),
            routing_ok: Default::default(),
        }
    }

    /// Replace the database's provider list through the settings node's typed
    /// update, as the Settings screen does.
    async fn set_providers(
        node_service: &Arc<NodeService>,
        providers: Vec<nodespace_types::ProviderConfig>,
    ) {
        let (_, version) = node_service.database_settings().await.expect("settings");
        node_service
            .update_database_settings_node(
                DATABASE_SETTINGS_NODE_ID,
                version,
                DatabaseSettingsNodeUpdate {
                    providers: Some(Some(providers)),
                    ..Default::default()
                },
            )
            .await
            .expect("write providers");
    }

    #[tokio::test]
    async fn load_openai_compat_model_with_config_swaps_engine() {
        let (svc, node_service, _tempdir) = test_service().await;
        set_providers(&node_service, vec![provider("")]).await;

        let events = svc
            .load_model_and_collect_events(&format!("openai-compat:{PROVIDER_ID}"), None)
            .await;

        let ready_event = events
            .iter()
            .find(|e| e.event_type == "ready")
            .expect("a ready event should be emitted");
        assert_eq!(ready_event.engine_swapped, Some(true));
        assert!(events.iter().all(|e| e.event_type != "error"));
    }

    /// Loading an OpenAI-compatible model replaces the local engine, so the
    /// GGUF catalog must stop reporting the previous local model as loaded.
    /// Otherwise Settings keeps offering Unload for it, and that Unload would
    /// reset the remote engine now in use.
    #[tokio::test]
    async fn loading_an_openai_compat_model_clears_the_gguf_loaded_state() {
        let tempdir = tempfile::TempDir::new().expect("tempdir");
        let models_dir = tempdir.path().join("models");
        let discovery = GgufModelManager::with_dir(models_dir.clone()).expect("model manager");
        let entry = discovery
            .list()
            .await
            .expect("list")
            .into_iter()
            .next()
            .expect("catalog has at least one entry");
        let filename = entry
            .filename
            .clone()
            .expect("catalog entry has a filename");
        std::fs::write(models_dir.join(&filename), b"fake gguf").expect("write fake model file");

        let mgr = Arc::new(GgufModelManager::with_dir(models_dir).expect("model manager"));
        mgr.load(&entry.id).await.expect("load");
        let shared =
            SharedLocalAgent::from_model_manager(Some(mgr.clone()), MODEL_SPEC_SNAPSHOT_TIMEOUT);
        let node_service = test_node_service(tempdir.path().join("daemon-db")).await;
        let embedding: SharedEmbeddingService = Arc::new(RwLock::new(None));
        let svc = LocalAgentServiceImpl::new(shared, node_service.clone(), embedding);
        svc.replace_engine_if_changed(
            &entry.id,
            Arc::new(SpecEngine {
                model_id: "/fake/resolved.gguf".to_string(),
                context_window: 4096,
            }),
        )
        .await;
        set_providers(&node_service, vec![provider("")]).await;

        let events = svc
            .load_model_and_collect_events(&format!("openai-compat:{PROVIDER_ID}"), None)
            .await;
        assert!(events.iter().any(|e| e.event_type == "ready"));

        assert_eq!(
            mgr.loaded_model().await.expect("loaded_model"),
            None,
            "the replaced GGUF model must no longer be marked loaded"
        );
    }

    /// Regression: a single-model server
    /// config (no `/models` discovery) resolves every load to the same bare
    /// `openai-compat:<uuid>` model id regardless of the config's `model`
    /// field, so `replace_engine_if_changed`'s "already loaded" check cannot
    /// see an in-place edit to that field. The routing-probe cache must not
    /// piggyback on that check, or an edited config would keep serving a
    /// verdict measured against the model it used to point at.
    ///
    /// This does not exercise real suppression detection (both base_urls
    /// point at nothing, so the probe always errors — asserted as
    /// `routing_disabled: None` below, i.e. no ready-event field asserts a
    /// verdict either way). It exercises only that the second load re-probes
    /// rather than trusting the first load's cached state, which no assertion
    /// here could otherwise distinguish from a leaked stale verdict.
    #[tokio::test]
    async fn editing_model_on_an_undiscovered_config_forces_a_reprobe() {
        let (svc, node_service, _tempdir) = test_service().await;
        set_providers(&node_service, vec![provider("model-a")]).await;
        let model_id = format!("openai-compat:{PROVIDER_ID}");

        // First load: no discovery segment in the id, so `model` resolves
        // from the config's pinned field.
        let first = svc.load_model_and_collect_events(&model_id, None).await;
        assert!(
            first.iter().any(|e| e.event_type == "ready"),
            "first load should still reach ready even though the probe cannot reach anything: \
             {first:?}"
        );
        let key_after_first = svc
            .inner
            .shared
            .active_model_routing_key
            .lock()
            .await
            .clone();
        assert_eq!(
            key_after_first, None,
            "an errored probe must not record a routing key, or a later load would treat this \
             unmeasured model as already probed"
        );

        // Edit `model` in place — same config id, same base_url, different
        // served model. The Settings GUI writes exactly this shape.
        set_providers(&node_service, vec![provider("model-b")]).await;

        // Second load uses the SAME model_id string (`openai-compat:<uuid>`)
        // as the first — this is the crux of the regression. If the routing
        // cache keyed on `swapped` (which will be `false`: same model_id,
        // engine already active), it would skip straight to the stale
        // `self.inner` state instead of consulting `config.routing_ok` or
        // re-probing.
        let second = svc.load_model_and_collect_events(&model_id, None).await;
        assert!(
            second.iter().any(|e| e.event_type == "ready"),
            "second load should also reach ready: {second:?}"
        );

        // Both loads failed to reach anything (nothing listens on :9999), so
        // neither should have recorded a routing key — proving the second
        // load actually re-evaluated against "model-b" rather than silently
        // reusing whatever verdict (if any) "model-a" had produced.
        let key_after_second = svc
            .inner
            .shared
            .active_model_routing_key
            .lock()
            .await
            .clone();
        assert_eq!(
            key_after_second, None,
            "an errored re-probe on the edited model must not record a key either — if this were \
             Some((base_url, \"model-a\")) it would mean the second load reused the first load's \
             state instead of re-evaluating for model-b"
        );
    }

    /// A fake probe that counts its runs and either errors or never returns,
    /// with a clock the test advances by hand.
    struct FakeProbe {
        runs: Arc<std::sync::atomic::AtomicUsize>,
        offset_secs: Arc<std::sync::atomic::AtomicU64>,
    }

    impl FakeProbe {
        fn install(shared: &SharedLocalAgent, hang: bool) -> Self {
            use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
            let runs = Arc::new(AtomicUsize::new(0));
            let offset_secs = Arc::new(AtomicU64::new(0));
            let base = std::time::Instant::now();
            let probe_runs = runs.clone();
            let clock_offset = offset_secs.clone();
            shared.set_routing_probe_hooks(RoutingProbeHooks {
                probe: Box::new(move |_engine| {
                    probe_runs.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async move {
                        if hang {
                            std::future::pending::<()>().await;
                        }
                        Err(InferenceError::Engine("probe failed".to_string()))
                    })
                }),
                now: Box::new(move || {
                    base + std::time::Duration::from_secs(clock_offset.load(Ordering::SeqCst))
                }),
                probe_timeout: std::time::Duration::from_millis(50),
                failure_ttl: std::time::Duration::from_secs(300),
            });
            Self { runs, offset_secs }
        }

        fn runs(&self) -> usize {
            self.runs.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn advance(&self, secs: u64) {
            self.offset_secs
                .fetch_add(secs, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn errored_routing_probe_is_not_rerun_on_the_next_load() {
        let (svc, node_service, shared, _tempdir) =
            test_service_with(true, MODEL_SPEC_SNAPSHOT_TIMEOUT).await;
        set_providers(&node_service, vec![provider("model-a")]).await;
        let probe = FakeProbe::install(&shared, false);
        let model_id = format!("openai-compat:{PROVIDER_ID}");

        for _ in 0..3 {
            let events = svc.load_model_and_collect_events(&model_id, None).await;
            assert!(events.iter().any(|e| e.event_type == "ready"), "{events:?}");
        }
        assert_eq!(
            probe.runs(),
            1,
            "an errored probe must be cached, not re-run"
        );
        assert_eq!(
            *shared.active_model_routing_key.lock().await,
            None,
            "the failure must not be recorded as a measured verdict"
        );
        assert!(
            !*shared.active_model_routing_disabled.lock().await,
            "an unmeasured model keeps routing enabled"
        );
    }

    /// Loads that reach the probe together, after an earlier failure has aged
    /// out, run one probe between them.
    #[tokio::test]
    async fn concurrent_loads_after_the_failure_ttl_run_one_probe() {
        let (svc, node_service, shared, _tempdir) =
            test_service_with(true, MODEL_SPEC_SNAPSHOT_TIMEOUT).await;
        set_providers(&node_service, vec![provider("model-a")]).await;
        let probe = FakeProbe::install(&shared, true);
        let model_id = format!("openai-compat:{PROVIDER_ID}");

        svc.load_model_and_collect_events(&model_id, None).await;
        assert_eq!(probe.runs(), 1);
        probe.advance(301);

        let (a, b, c) = tokio::join!(
            svc.load_model_and_collect_events(&model_id, None),
            svc.load_model_and_collect_events(&model_id, None),
            svc.load_model_and_collect_events(&model_id, None),
        );
        for events in [a, b, c] {
            assert!(events.iter().any(|e| e.event_type == "ready"), "{events:?}");
        }
        assert_eq!(
            probe.runs(),
            2,
            "three concurrent loads after the TTL expired must share one probe"
        );
    }

    #[tokio::test]
    async fn timed_out_routing_probe_is_not_rerun_on_the_next_load() {
        let (svc, node_service, shared, _tempdir) =
            test_service_with(true, MODEL_SPEC_SNAPSHOT_TIMEOUT).await;
        set_providers(&node_service, vec![provider("model-a")]).await;
        let probe = FakeProbe::install(&shared, true);
        let model_id = format!("openai-compat:{PROVIDER_ID}");

        svc.load_model_and_collect_events(&model_id, None).await;
        svc.load_model_and_collect_events(&model_id, None).await;
        assert_eq!(
            probe.runs(),
            1,
            "a timed-out probe must be cached, not re-run"
        );
    }

    #[tokio::test]
    async fn failed_routing_probe_is_retried_after_ttl_and_after_a_model_edit() {
        let (svc, node_service, shared, _tempdir) =
            test_service_with(true, MODEL_SPEC_SNAPSHOT_TIMEOUT).await;
        set_providers(&node_service, vec![provider("model-a")]).await;
        let probe = FakeProbe::install(&shared, false);
        let model_id = format!("openai-compat:{PROVIDER_ID}");

        svc.load_model_and_collect_events(&model_id, None).await;
        probe.advance(299);
        svc.load_model_and_collect_events(&model_id, None).await;
        assert_eq!(probe.runs(), 1, "still inside the TTL");

        probe.advance(2);
        svc.load_model_and_collect_events(&model_id, None).await;
        assert_eq!(probe.runs(), 2, "expired failure is measured again");

        set_providers(&node_service, vec![provider("model-b")]).await;
        svc.load_model_and_collect_events(&model_id, None).await;
        assert_eq!(probe.runs(), 3, "a different served model is probed afresh");

        let mut rekeyed = provider("model-b");
        rekeyed.api_key = "sk-corrected".to_string();
        set_providers(&node_service, vec![rekeyed]).await;
        svc.load_model_and_collect_events(&model_id, None).await;
        assert_eq!(probe.runs(), 4, "a corrected API key is probed afresh");
    }

    /// A provider is found only in the database that configured it (ADR-095):
    /// a second database open in the same daemon, with its own settings node,
    /// does not see the first one's providers, in the model list or by id.
    #[tokio::test]
    async fn a_provider_exists_only_in_the_database_that_configured_it() {
        let (svc, node_service, _tempdir) = test_service().await;
        let (other_svc, _other_node_service, _other_tempdir) = test_service().await;
        set_providers(&node_service, vec![provider("")]).await;

        let model_id = format!("openai-compat:{PROVIDER_ID}");
        let found = svc.load_model_and_collect_events(&model_id, None).await;
        assert!(found.iter().any(|e| e.event_type == "ready"), "{found:?}");

        let missing = other_svc
            .load_model_and_collect_events(&model_id, None)
            .await;
        let message = missing
            .iter()
            .find(|e| e.event_type == "error")
            .and_then(|e| e.error_message.as_deref())
            .expect("the other database reports no such provider");
        assert!(
            message.contains("No OpenAI-compatible provider config found"),
            "{message}"
        );
    }

    /// `EnsureModelReady` resolves the provider from the database the request
    /// names, not from the database the registered service was built for.
    #[tokio::test]
    async fn ensure_model_ready_resolves_providers_from_the_targeted_database() {
        use tokio_stream::StreamExt;

        let (manager, default_id, second_id, _dir) = routed_manager().await;
        let registered = manager
            .get_or_open(&default_id)
            .await
            .unwrap()
            .local_agent
            .clone();
        let second_node_service = manager
            .get_or_open(&second_id)
            .await
            .unwrap()
            .local_agent
            .inner
            .node_service
            .clone();
        set_providers(&second_node_service, vec![provider("")]).await;
        let model_id = format!("openai-compat:{PROVIDER_ID}");

        let mut request = Request::new(EnsureModelReadyRequest {
            model_id: model_id.clone(),
        });
        request.extensions_mut().insert(manager.clone());
        request.metadata_mut().insert(
            crate::db_routing::DATABASE_ID_HEADER,
            second_id.as_str().parse().unwrap(),
        );
        let mut stream = registered
            .ensure_model_ready(request)
            .await
            .unwrap()
            .into_inner();
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event.unwrap());
        }
        assert!(
            events.iter().any(|e| e.event_type == "ready"),
            "the provider lives in the targeted database's settings: {events:?}"
        );
        assert!(events.iter().all(|e| e.event_type != "error"), "{events:?}");

        let mut header_less = Request::new(EnsureModelReadyRequest { model_id });
        header_less.extensions_mut().insert(manager.clone());
        let mut stream = registered
            .ensure_model_ready(header_less)
            .await
            .unwrap()
            .into_inner();
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event.unwrap());
        }
        assert!(
            events.iter().any(|e| e.event_type == "error"),
            "the default database has no such provider: {events:?}"
        );
    }

    /// The probe's verdict is stored on the provider it was measured against,
    /// and is dropped when the provider's endpoint or model changes.
    #[tokio::test]
    async fn a_routing_verdict_is_stored_on_its_provider_and_dropped_on_an_edit() {
        let (_svc, node_service, _tempdir) = test_service().await;
        set_providers(&node_service, vec![provider("model-a")]).await;
        let base_url = "http://127.0.0.1:9999/v1";

        record_routing_probe_verdict(&node_service, PROVIDER_ID, base_url, "model-a", false)
            .await
            .expect("record");
        let (settings, _) = node_service.database_settings().await.unwrap();
        assert_eq!(
            settings
                .provider(PROVIDER_ID)
                .unwrap()
                .routing_ok
                .get("model-a"),
            Some(&false)
        );

        // A verdict for an endpoint the provider no longer names is not kept.
        record_routing_probe_verdict(&node_service, PROVIDER_ID, "http://elsewhere/v1", "m", true)
            .await
            .expect("a stale endpoint is not an error");
        let (settings, _) = node_service.database_settings().await.unwrap();
        assert_eq!(settings.provider(PROVIDER_ID).unwrap().routing_ok.len(), 1);

        set_providers(&node_service, vec![provider("model-b")]).await;
        let (settings, _) = node_service.database_settings().await.unwrap();
        assert!(settings
            .provider(PROVIDER_ID)
            .unwrap()
            .routing_ok
            .is_empty());
    }

    // -- Cross-turn duplicate-write guard --------------------------------

    /// The guard's identity is `(tool, canonical_args)`, so a write is only
    /// usable by it if the canonical args survive persistence. Without this the
    /// whole mechanism degrades to a no-op that still looks wired up.
    #[tokio::test]
    async fn completed_writes_record_canonical_args_for_the_guard() {
        let writes = completed_writes_from(&[exec(
            "create_node",
            serde_json::json!({"content": "Buy milk", "node_type": "task"}),
            serde_json::json!({"id": "nodespace://n1"}),
        )]);
        assert_eq!(writes.len(), 1);
        let canonical = &writes[0].canonical_args;
        assert!(canonical.contains("Buy milk"), "got {canonical:?}");
    }

    /// Key order is a serialisation artefact, not a difference in intent. If it
    /// leaked into the identity, the same call re-emitted with reordered keys
    /// would slip past the guard.
    #[tokio::test]
    async fn canonical_args_ignore_key_order() {
        let a = completed_writes_from(&[exec(
            "create_node",
            serde_json::json!({"content": "x", "node_type": "task"}),
            serde_json::json!({"id": "nodespace://n1"}),
        )]);
        let b = completed_writes_from(&[exec(
            "create_node",
            serde_json::json!({"node_type": "task", "content": "x"}),
            serde_json::json!({"id": "nodespace://n1"}),
        )]);
        assert_eq!(a[0].canonical_args, b[0].canonical_args);
    }

    /// Oversized args are digested, never truncated and never dropped.
    ///
    /// A truncated string could compare equal to a different call sharing a long
    /// prefix — a size limit turned into a wrongly-blocked write. Dropping the
    /// identity avoids that but leaves the tool unguarded, and this is the tool
    /// where a repeat is worst: it duplicates an entire subtree. A digest is the
    /// form that has neither problem.
    #[tokio::test]
    async fn oversized_args_are_digested_rather_than_dropped_or_truncated() {
        let huge = "#".repeat(CANONICAL_ARGS_MAX_CHARS + 100);
        let writes = completed_writes_from(&[exec(
            "create_nodes_from_markdown",
            serde_json::json!({"markdown": huge}),
            serde_json::json!({"created": 3}),
        )]);
        assert_eq!(writes.len(), 1);
        let identity = &writes[0].canonical_args;
        assert!(
            identity.starts_with("sha256:"),
            "oversized args must still yield an identity, as a digest: {identity:?}"
        );
        // The point of the digest: the import itself is not copied back into the
        // chat node's own history.
        assert!(
            !identity.contains(&huge),
            "the import must not be re-stored"
        );
        // Exactly "sha256:" plus 64 hex chars. An exact length, not a loose
        // bound: a bound generous enough to be safe would also pass on a
        // truncated identity, which is the regression this is here to catch.
        assert_eq!(identity.len(), 71, "identity must be a full digest");
        // The evidence label is unaffected: the write is still reported.
        assert!(writes[0].summary.is_some());
    }

    /// The digest must identify the *specific* call, not merely "something big".
    /// If it collapsed all oversized calls together, a second, genuinely
    /// different import would be refused — a wrong suppression, the one failure
    /// mode this guard must not have.
    #[tokio::test]
    async fn different_oversized_imports_get_different_identities() {
        let identity_for = |body: &str| {
            completed_writes_from(&[exec(
                "create_nodes_from_markdown",
                serde_json::json!({ "markdown": body }),
                serde_json::json!({"created": 3}),
            )])[0]
                .canonical_args
                .clone()
        };
        let a = identity_for(&format!(
            "# Groceries\n{}",
            "a".repeat(CANONICAL_ARGS_MAX_CHARS)
        ));
        let b = identity_for(&format!(
            "# Recipes\n{}",
            "a".repeat(CANONICAL_ARGS_MAX_CHARS)
        ));
        assert_ne!(a, b, "distinct imports must not share an identity");
    }

    /// Key-order normalisation must survive the digest — it is applied to the
    /// canonical form *before* hashing. Were it applied after, the same call with
    /// reordered keys would hash differently and slip the guard above the cap
    /// while being caught below it.
    #[tokio::test]
    async fn oversized_identity_still_ignores_key_order() {
        let huge = "#".repeat(CANONICAL_ARGS_MAX_CHARS + 100);
        let a = completed_writes_from(&[exec(
            "create_nodes_from_markdown",
            serde_json::json!({"markdown": huge, "parent_id": "n1"}),
            serde_json::json!({"created": 3}),
        )]);
        let b = completed_writes_from(&[exec(
            "create_nodes_from_markdown",
            serde_json::json!({"parent_id": "n1", "markdown": huge}),
            serde_json::json!({"created": 3}),
        )]);
        assert_eq!(a[0].canonical_args, b[0].canonical_args);
        assert!(a[0].canonical_args.starts_with("sha256:"));
    }

    /// The guard reads its state back out of persisted messages. Every recorded
    /// guarded write carries an identity, so every one is replayed — including
    /// a digested one, which is precisely the case that used to be dropped.
    #[tokio::test]
    async fn prior_writes_are_rebuilt_from_persisted_messages() {
        let msgs = vec![StoredMessage {
            role: AiChatMessageRole::Assistant,
            content: "Added it.".to_string(),
            timestamp: None,
            reasoning: None,
            completed_writes: vec![
                CompletedWrite {
                    target: None,
                    tool: "create_node".to_string(),
                    node_id: Some("nodespace://n1".to_string()),
                    summary: Some("Buy milk".to_string()),
                    replaced: Vec::new(),
                    canonical_args: r#"{"content":"Buy milk"}"#.to_string(),
                },
                CompletedWrite {
                    target: None,
                    tool: "create_nodes_from_markdown".to_string(),
                    node_id: Some("nodespace://n2".to_string()),
                    summary: Some("big import".to_string()),
                    replaced: Vec::new(),
                    canonical_args: "sha256:abc123".to_string(),
                },
            ],
            resolved_entities: Vec::new(),
            id: String::new(),
            options: Vec::new(),
            pending_deletions: Vec::new(),
            outcome: None,
        }];

        let prior = prior_writes_from_history(&msgs);
        assert_eq!(prior.len(), 2, "every guarded write must be replayed");
        assert_eq!(prior[0].node_id.as_deref(), Some("nodespace://n1"));
        assert_eq!(
            prior[1].canonical_args, "sha256:abc123",
            "a digested identity must be carried through unchanged"
        );
    }

    /// A `create_relationship` tool result: the edge as stored and the edges
    /// it evicted, each `(from, type, to)` with bare ids, rendered as
    /// `exec_create_relationship` renders them.
    fn rel_result(edge: (&str, &str, &str), replaced: &[(&str, &str, &str)]) -> serde_json::Value {
        let render = |(from, ty, to): (&str, &str, &str)| {
            serde_json::json!({
                "from_id": format!("nodespace://{from}"),
                "to_id": format!("nodespace://{to}"),
                "type": ty,
            })
        };
        let mut result = render(edge);
        result["created"] = serde_json::json!(true);
        if !replaced.is_empty() {
            result["replaced"] = replaced.iter().copied().map(render).collect();
        }
        result
    }

    /// "Assign it to Alice", "actually Bob", "put it back on Alice": Bob's
    /// write evicted Alice's edge, so recreating it is not a repeat. Alice's
    /// earlier write must leave the guard; Bob's stays. The call spells ids
    /// bare; the label is built from the result, which carries the scheme.
    #[tokio::test]
    async fn a_relationship_evicted_later_is_not_guarded_against_recreation() {
        let rel = |from: &str, to: &str, result: serde_json::Value| {
            completed_writes_from(&[exec(
                "create_relationship",
                serde_json::json!({"from_id": from, "to_id": to, "relationship_type": "tasks"}),
                result,
            )])
        };
        let alice = rel("alice", "task", rel_result(("alice", "tasks", "task"), &[]));
        let bob = rel(
            "bob",
            "task",
            rel_result(("bob", "tasks", "task"), &[("alice", "tasks", "task")]),
        );
        let msgs = vec![
            assistant_turn("Assigned to Alice.", alice[0].clone()),
            assistant_turn("Reassigned to Bob.", bob[0].clone()),
        ];

        let prior = prior_writes_from_history(&msgs);
        assert_eq!(prior.len(), 1, "got {prior:?}");
        assert_eq!(prior[0].canonical_args, bob[0].canonical_args);
    }

    /// An eviction only cancels writes before it. Re-assigning Alice after the
    /// eviction records a live edge that the guard must still protect.
    #[tokio::test]
    async fn a_relationship_recreated_after_its_eviction_stays_guarded() {
        let rel = |from: &str, result: serde_json::Value| {
            completed_writes_from(&[exec(
                "create_relationship",
                serde_json::json!({"from_id": from, "to_id": "task", "relationship_type": "tasks"}),
                result,
            )])
        };
        let bob = rel(
            "bob",
            rel_result(("bob", "tasks", "task"), &[("alice", "tasks", "task")]),
        );
        let alice = rel(
            "alice",
            rel_result(("alice", "tasks", "task"), &[("bob", "tasks", "task")]),
        );
        let msgs = vec![
            assistant_turn("Reassigned to Bob.", bob[0].clone()),
            assistant_turn("Back to Alice.", alice[0].clone()),
        ];

        let prior = prior_writes_from_history(&msgs);
        assert_eq!(prior.len(), 1, "got {prior:?}");
        assert_eq!(prior[0].canonical_args, alice[0].canonical_args);
    }

    /// Alice, Bob, Alice, Bob — each evicting the last. Only the final write
    /// describes a live edge; every earlier one was evicted by its successor,
    /// including the dropped writes' own evictions (the third write really did
    /// remove Bob's second-turn edge).
    #[tokio::test]
    async fn repeated_reassignment_guards_only_the_live_edge() {
        let rel = |from: &str, evicts: Option<&str>| {
            let replaced: Vec<_> = evicts
                .map(|prev| (prev, "tasks", "task"))
                .into_iter()
                .collect();
            let result = rel_result((from, "tasks", "task"), &replaced);
            completed_writes_from(&[exec(
                "create_relationship",
                serde_json::json!({"from_id": from, "to_id": "task", "relationship_type": "tasks"}),
                result,
            )])
            .remove(0)
        };
        let last = rel("bob", Some("alice"));
        let msgs = vec![
            assistant_turn("Alice.", rel("alice", None)),
            assistant_turn("Bob.", rel("bob", Some("alice"))),
            assistant_turn("Alice again.", rel("alice", Some("bob"))),
            assistant_turn("Bob again.", last.clone()),
        ];

        let prior = prior_writes_from_history(&msgs);
        assert_eq!(prior.len(), 1, "got {prior:?}");
        assert_eq!(prior[0].canonical_args, last.canonical_args);
    }

    /// Writing through an `in` declaration's name stores the forward edge, and
    /// a later eviction names it that way. An ADR declares `supersedes` (out)
    /// and `superseded_by` (in), so `old -[superseded_by]-> new1` is stored as
    /// `new1 -[supersedes]-> old`; superseding `old` by `new2` instead evicts
    /// that edge; so restoring `new1` is not a repeat. The label must come from
    /// the stored edge for the two to match.
    #[tokio::test]
    async fn an_edge_written_through_an_in_name_is_released_by_its_eviction() {
        let rel = |by: &str, result: serde_json::Value| {
            completed_writes_from(&[exec(
                "create_relationship",
                serde_json::json!({"from_id": "old", "to_id": by, "relationship_type": "superseded_by"}),
                result,
            )])
            .remove(0)
        };
        let first = rel("new1", rel_result(("new1", "supersedes", "old"), &[]));
        assert_eq!(
            first.summary.as_deref(),
            Some("nodespace://new1 -[supersedes]-> nodespace://old"),
            "the label is the stored forward edge, not the call's inbound spelling"
        );
        let second = rel(
            "new2",
            rel_result(
                ("new2", "supersedes", "old"),
                &[("new1", "supersedes", "old")],
            ),
        );
        let msgs = vec![
            assistant_turn("Superseded by new1.", first.clone()),
            assistant_turn("Superseded by new2 instead.", second.clone()),
        ];

        let prior = prior_writes_from_history(&msgs);
        assert_eq!(prior.len(), 1, "got {prior:?}");
        assert_eq!(prior[0].canonical_args, second.canonical_args);

        // Restoring `new1` is the same call as the first write, so its
        // identity matches — which is why the evicted write must be gone from
        // `prior`, or the guard would refuse it.
        let again = rel("new1", rel_result(("new1", "supersedes", "old"), &[]));
        assert_eq!(again.canonical_args, first.canonical_args);
        assert!(prior
            .iter()
            .all(|p| p.canonical_args != again.canonical_args));
    }

    /// Edge labels carry ids a later turn must copy verbatim, so they are
    /// never clipped — even with UUID ids and a long relationship name, which
    /// together exceed `SUMMARY_MAX_CHARS`.
    #[tokio::test]
    async fn edge_labels_with_uuid_ids_are_not_clipped() {
        let from = "nodespace://6f1c2a9e-3b4d-4e8f-9a1b-2c3d4e5f6a7b";
        let old = "nodespace://0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
        let to = "nodespace://9e8d7c6b-5a4f-4e3d-8c2b-1a0f9e8d7c6b";
        let writes = completed_writes_from(&[exec(
            "create_relationship",
            serde_json::json!({"from_id": from, "to_id": to, "relationship_type": "primary_reviewer_of_record"}),
            serde_json::json!({
                "from_id": from, "to_id": to, "type": "primary_reviewer_of_record", "created": true,
                "replaced": [{"from_id": old, "to_id": to, "type": "primary_reviewer_of_record"}]
            }),
        )]);
        let expected = format!("{from} -[primary_reviewer_of_record]-> {to}");
        assert!(expected.chars().count() > SUMMARY_MAX_CHARS);
        assert_eq!(writes[0].summary.as_deref(), Some(expected.as_str()));
        assert_eq!(
            writes[0].replaced,
            vec![format!("{old} -[primary_reviewer_of_record]-> {to}")]
        );
    }

    /// Regression: the wire parameter carrying field values on
    /// create_node/update_node was renamed from `properties` to `field_values`
    /// (a parameter literally named `properties` collides with JSON Schema's
    /// own `properties` keyword and is silently dropped by the Gemma-4 chat
    /// template before the model ever sees it). `terse_write_fact` reads a
    /// completed write's recorded canonical args by that same key to render
    /// the "Fact: ..." line a later turn's history depends on, so it must read
    /// `field_values` — pins the exact key against a rendered assertion, not
    /// merely "does not panic", so a regression back to the old key name
    /// (which would silently render `None` for the field values) is caught.
    #[test]
    fn terse_write_fact_reads_field_values_key() {
        let history = node_history_from_messages(vec![StoredMessage {
            role: AiChatMessageRole::Assistant,
            content: "Marked the invoice as paid.".to_string(),
            timestamp: None,
            reasoning: None,
            completed_writes: vec![CompletedWrite {
                target: None,
                tool: "update_node".to_string(),
                node_id: Some("nodespace://n1".to_string()),
                summary: None,
                replaced: Vec::new(),
                canonical_args: r#"{"id":"nodespace://n1","field_values":{"status":"paid"}}"#
                    .to_string(),
            }],
            resolved_entities: Vec::new(),
            id: String::new(),
            options: Vec::new(),
            pending_deletions: Vec::new(),
            outcome: None,
        }]);

        let assistant = history
            .iter()
            .find(|m| matches!(m.role, Role::Assistant))
            .expect("assistant message present");
        assert!(
            assistant.content.contains("status") && assistant.content.contains("paid"),
            "the terse fact must surface the field value recorded under \
             'field_values' — production's actual wire key — \
             instead of silently omitting it the way it would if this still \
             read the old 'properties' key: {:?}",
            assistant.content
        );
    }

    /// A comment and a reply a turn added are replayed with their ids and
    /// what they are on, so a later turn that edits, replies to or deletes
    /// one names it, and does not add it a second time.
    #[test]
    fn comment_writes_are_replayed_with_their_ids() {
        let write = |tool: &str, id: &str, args: &str| CompletedWrite {
            target: None,
            tool: tool.to_string(),
            node_id: Some(id.to_string()),
            summary: None,
            replaced: Vec::new(),
            canonical_args: args.to_string(),
        };
        let fact = |w: CompletedWrite| terse_write_fact(&w).expect("a fact for a comment write");
        assert_eq!(
            fact(write(
                "add_comment",
                "nodespace://c1",
                r#"{"node_id":"nodespace://n1","content":"Who signs off?"}"#
            )),
            "Fact: comment nodespace://c1 was added on node nodespace://n1."
        );
        assert_eq!(
            fact(write(
                "reply_to_comment",
                "nodespace://r1",
                r#"{"comment_id":"nodespace://c1","content":"Dana."}"#
            )),
            "Fact: reply nodespace://r1 was added to comment nodespace://c1."
        );
        assert_eq!(
            fact(write(
                "edit_comment",
                "nodespace://c1",
                r#"{"id":"nodespace://c1","content":"x"}"#
            )),
            "Fact: comment nodespace://c1 was edited."
        );
        assert_eq!(write_summary_arg("add_comment"), Some(&["content"][..]));
    }

    /// A clarifying question survives reload even when its turn also wrote
    /// something: the next turn's answer is recognised as a confirmation only
    /// by finding the question in history, so rendering it as write facts
    /// would re-ask the question on the answer.
    #[test]
    fn a_clarification_that_also_wrote_keeps_its_question_on_reload() {
        let question = "I can take that a couple of ways. \"Northwind Trading\" already exists.";
        let mut turn = assistant_turn(
            question,
            CompletedWrite {
                target: None,
                tool: "create_node".to_string(),
                node_id: Some("nodespace://t1".to_string()),
                summary: Some("Tailspin Toys".to_string()),
                replaced: Vec::new(),
                canonical_args: r#"{"content":"Tailspin Toys"}"#.to_string(),
            },
        );
        turn.outcome = Some(AiChatTurnOutcome::Clarified);

        let history = node_history_from_messages(vec![turn]);

        let assistant = history
            .iter()
            .find(|m| matches!(m.role, Role::Assistant))
            .expect("assistant message present");
        assert_eq!(assistant.content, question);
        assert!(
            history.iter().any(|m| m.content.contains("Tailspin Toys")),
            "the write still reaches the next turn through its own record: {history:?}"
        );
    }

    /// Build one persisted assistant turn carrying a single completed write.
    fn assistant_turn(content: &str, write: CompletedWrite) -> StoredMessage {
        StoredMessage {
            role: AiChatMessageRole::Assistant,
            content: content.to_string(),
            timestamp: None,
            reasoning: None,
            completed_writes: vec![write],
            resolved_entities: Vec::new(),
            id: String::new(),
            options: Vec::new(),
            pending_deletions: Vec::new(),
            outcome: None,
        }
    }

    fn user_turn(content: &str) -> StoredMessage {
        StoredMessage {
            role: AiChatMessageRole::User,
            content: content.to_string(),
            timestamp: None,
            reasoning: None,
            completed_writes: vec![],
            resolved_entities: Vec::new(),
            id: String::new(),
            options: Vec::new(),
            pending_deletions: Vec::new(),
            outcome: None,
        }
    }

    /// The facts agent-matrix scenario 11d depends on ARE in its history.
    ///
    /// 11d ("What did we settle on that the rebuild has to respect?") fails for
    /// every model measured, and the leading hypothesis was that it is
    /// unwinnable by construction: the prompt template drops `role="tool"`
    /// history, so if the earlier `create_relationship` result never reached
    /// the model, no model could traverse a link it cannot see.
    ///
    /// This test settles that, and REFUTES it. Tool-role messages are indeed
    /// dropped by `node_history_from_messages` — the `_ => return Vec::new()`
    /// arm — but the writes they carried are not lost: each one is re-rendered
    /// as a terse "Fact: ..." line plus a system-role record of the write. So
    /// the turn going into 11d can see both endpoint ids AND the edge between
    /// them, stated twice.
    ///
    /// Which inverts the diagnosis. 11d is not starved of the fact; it is
    /// HANDED the answer. A model that reads its history and replies without
    /// traversing is behaving reasonably — the prompt is answerable from what
    /// it was given — and the Tool Strategy Guide's first bullet ("CONVERSATIONAL
    /// TURNS USE NO TOOLS ... answer directly in text") points the same way.
    /// That makes the across-the-board failure a property of the scenario's
    /// setup rather than a harness defect or a capability gap, and it is why
    /// this is pinned as a test: the next person to read "every model returns
    /// tools: []" should find the refutation here rather than re-derive it.
    #[test]
    fn scenario_11d_history_already_contains_the_link_it_asks_about() {
        let history = node_history_from_messages(vec![
            user_turn("Log a decision: the reports page uses server-side rendering"),
            assistant_turn(
                "I logged the decision.",
                CompletedWrite {
                    target: None,
                    tool: "create_node".to_string(),
                    node_id: Some("nodespace://dec1".to_string()),
                    summary: Some("the reports page uses server-side rendering".to_string()),
                    replaced: Vec::new(),
                    canonical_args:
                        r#"{"content":"server-side rendering","node_type":"text"}"#.to_string(),
                },
            ),
            user_turn("Add a task to rebuild the reports page"),
            assistant_turn(
                "Added the task.",
                CompletedWrite {
                    target: None,
                    tool: "create_node".to_string(),
                    node_id: Some("nodespace://task1".to_string()),
                    summary: Some("rebuild the reports page".to_string()),
                    replaced: Vec::new(),
                    canonical_args:
                        r#"{"content":"rebuild the reports page","node_type":"task"}"#.to_string(),
                },
            ),
            user_turn("Point that rebuild task at the decision it has to respect"),
            assistant_turn(
                "Linked them.",
                CompletedWrite {
                    target: None,
                    tool: "create_relationship".to_string(),
                    // Relationship writes report no node id — see
                    // `completed_writes_from`. The edge lives in `summary`.
                    node_id: None,
                    summary: Some(
                        "nodespace://task1 -[mentions]-> nodespace://dec1".to_string(),
                    ),
                    replaced: Vec::new(),
                    canonical_args: r#"{"from_id":"nodespace://task1","relationship_type":"mentions","to_id":"nodespace://dec1"}"#.to_string(),
                },
            ),
        ]);

        let rendered = history
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            rendered.contains("nodespace://task1") && rendered.contains("nodespace://dec1"),
            "both endpoint ids must survive into 11d's history, or the traversal \
             genuinely has nothing to act on: {rendered}"
        );
        assert!(
            rendered.contains("mentions"),
            "the recorded edge must survive into 11d's history — its absence is \
             what would have made the scenario unwinnable: {rendered}"
        );
        assert!(
            rendered.contains("server-side rendering"),
            "the DECISION's own text — the literal answer to 'what did we settle \
             on' — is present in history, which is why a model can answer 11d \
             without traversing anything: {rendered}"
        );
        assert!(
            !history.iter().any(|m| matches!(m.role, Role::Tool)),
            "tool-role messages really are dropped from rebuilt history, so the \
             assertions above are evidence that the writes are re-rendered \
             through another channel rather than that tool history survives"
        );
    }

    /// The facts agent-matrix scenario 6 depends on ARE in its history.
    ///
    /// 6 asserts the `[resolve_query, update_node]` subsequence for "The
    /// five-day one got signed off — mark it that way". The scenario's own
    /// comment explains the design intent: "the five-day one" is meant to be an
    /// INDIRECT reference that only `resolve_query` can resolve, deliberately
    /// chosen over the spec's name so a plain `search_nodes` could not shortcut
    /// it.
    ///
    /// That intent does not survive contact with the rendered history. The
    /// create_node write from scenario 4 is re-rendered with its property
    /// values inline — "properties estimated_days 5 ... (id nodespace://fw1)" —
    /// so the discriminator AND the node id are both sitting in the prompt as
    /// plain text. "The five-day one" is therefore a direct string match
    /// against history, not an indirect reference at all, and a model can go
    /// straight to `update_node` with the right id.
    ///
    /// This is the mechanism behind the observed failure where a capable model
    /// called `update_node`, produced the correct end state, and scored red
    /// only for skipping `resolve_query`. Pinned here because the fixture's
    /// comment asserts the opposite, and a reader trusting that comment would
    /// look for the bug in `resolve_query` rather than in the history.
    #[test]
    fn scenario_6_history_resolves_its_indirect_reference_directly() {
        let history = node_history_from_messages(vec![
            user_turn("Put one down for offline sync, still a draft, we reckon five days"),
            assistant_turn(
                "Added it.",
                CompletedWrite {
                    target: None,
                    tool: "create_node".to_string(),
                    node_id: Some("nodespace://fw1".to_string()),
                    summary: Some("offline sync".to_string()),
                    replaced: Vec::new(),
                    canonical_args: r#"{"node_type":"feature_writeup","field_values":{"signed_off":false,"estimated_days":5},"content":"offline sync"}"#.to_string(),
                },
            ),
        ]);

        let rendered = history
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            rendered.contains("estimated_days 5"),
            "the day count scenario 6 discriminates on is rendered inline, which \
             is what turns 'the five-day one' into a direct string match: {rendered}"
        );
        assert!(
            rendered.contains("nodespace://fw1"),
            "the target node's id is in history too, so update_node needs no \
             separate resolution step to obtain it: {rendered}"
        );
    }

    /// What matrix scenario 12's rendered history does and does NOT contain.
    ///
    /// SCOPE, because an earlier version of this test was read as proving more
    /// than it does. It establishes that the history does not LEXICALLY STATE
    /// the ordering — no "biggest", "largest", "highest". It does NOT establish
    /// that the ordering is underivable, and those are different claims.
    ///
    /// They are different because the three estimates and all three ids are
    /// rendered inline, adjacent, in a uniform format. `max(9, 21, 4)` is an
    /// in-context comparison, so a model can pick the right id without reading
    /// anything back. Scenario 12 is therefore a test of comparative reference
    /// RESOLUTION, not of decomposition; the group header in
    /// scripts/eval/fixtures/agent-matrix.ts carries the full reasoning, and
    /// the decomposition-coverage gap it describes is still open.
    ///
    /// The negative assertion is kept anyway, because it still pins something
    /// real: if a future change to `terse_write_fact` started emitting a
    /// superlative (a "largest estimate" summary line, say), 12d would degrade
    /// from "rank three values" to "match one word" — the exact decay that cost
    /// scenario 6 its indirection — and this test is what would catch it.
    ///
    /// The positive assertions are load-bearing in the other direction: they
    /// stop the negative one passing vacuously on an empty render, which a
    /// broken helper or a changed role filter would otherwise produce.
    #[test]
    fn scenario_12_history_states_the_values_but_not_the_ordering() {
        let history = node_history_from_messages(vec![
            user_turn("Log the checkout rewrite, we think nine days"),
            assistant_turn(
                "Logged it.",
                CompletedWrite {
                    target: None,
                    tool: "create_node".to_string(),
                    node_id: Some("nodespace://fw10".to_string()),
                    summary: Some("checkout rewrite".to_string()),
                    replaced: Vec::new(),
                    canonical_args:
                        r#"{"node_type":"feature_writeup","field_values":{"estimated_days":9},"content":"checkout rewrite"}"#
                            .to_string(),
                },
            ),
            user_turn("Also the search indexer, that one's twenty-one days"),
            assistant_turn(
                "Logged it.",
                CompletedWrite {
                    target: None,
                    tool: "create_node".to_string(),
                    node_id: Some("nodespace://fw11".to_string()),
                    summary: Some("search indexer".to_string()),
                    replaced: Vec::new(),
                    canonical_args:
                        r#"{"node_type":"feature_writeup","field_values":{"estimated_days":21},"content":"search indexer"}"#
                            .to_string(),
                },
            ),
            user_turn("And the audit log export, call it four days"),
            assistant_turn(
                "Logged it.",
                CompletedWrite {
                    target: None,
                    tool: "create_node".to_string(),
                    node_id: Some("nodespace://fw12".to_string()),
                    summary: Some("audit log export".to_string()),
                    replaced: Vec::new(),
                    canonical_args:
                        r#"{"node_type":"feature_writeup","field_values":{"estimated_days":4},"content":"audit log export"}"#
                            .to_string(),
                },
            ),
        ]);

        let rendered = history
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        // Positive: the three instances and their estimates ARE in history.
        // Without these, the negative assertion below could pass on an empty
        // string — which would make the scenario look winnable while measuring
        // nothing at all.
        for (title, days, id) in [
            ("checkout rewrite", "estimated_days 9", "nodespace://fw10"),
            ("search indexer", "estimated_days 21", "nodespace://fw11"),
            ("audit log export", "estimated_days 4", "nodespace://fw12"),
        ] {
            assert!(
                rendered.contains(title),
                "setup instance '{title}' must be in history, or scenario 12 has \
                 nothing to compare: {rendered}"
            );
            assert!(
                rendered.contains(days),
                "'{days}' must be in history, or the comparison has no values to \
                 range over: {rendered}"
            );
            assert!(
                rendered.contains(id),
                "'{id}' must be in history — with every id inline, choosing the \
                 right one is a ranking problem rather than a lookup, which is \
                 what scenario 12 measures: {rendered}"
            );
        }

        // Negative: nothing in history STATES the ordering, so the prompt's
        // words ("the biggest") match no substring of it and 12d cannot be
        // answered by lookup alone. Note the limit of this claim: the values
        // themselves ARE inline, so the ranking is still derivable in-context.
        // See this test's docstring.
        let lowered = rendered.to_lowercase();
        for phrase in [
            "biggest",
            "largest",
            "longest",
            "highest",
            "most days",
            "the max",
        ] {
            assert!(
                !lowered.contains(phrase),
                "history must not name the ordering ('{phrase}'), or scenario 12's \
                 comparative reference degenerates into the direct string match \
                 that cost scenario 6 its indirection: {rendered}"
            );
        }
    }

    /// Matrix scenario 13's referent is absent from its rendered history.
    ///
    /// This is the test scenarios 6 and 12 could not have passed, and it is the
    /// point of seeding 13's state out of band.
    ///
    /// 6 named "the five-day one" and an audit found `estimated_days 5` and the id
    /// both rendered inline. 12 named a comparative over three written values,
    /// and review found the values themselves inline, so the ranking was
    /// derivable without a read. Both failed for one underlying reason: every
    /// scalar a scored turn writes is replayed by `terse_write_fact`, so a
    /// referent the AGENT wrote is always in the prompt as literal text.
    ///
    /// 13's incident records are created through the CLI before the group's
    /// first turn, never by a tool call. `completed_writes_from` only records a
    /// turn's own tool executions, so none of that state reaches the rendered
    /// prompt — which this test asserts directly, on the real renderer.
    ///
    /// The history modelled here is 13's actual shape: the scored turn is the
    /// FIRST turn of its group, so the only thing preceding it is nothing at
    /// all. The assertions are written against a history containing an
    /// unrelated earlier exchange as well, which is the stricter case: it
    /// proves the referent is absent even when history is non-empty, so the
    /// negative assertions cannot pass merely because there is nothing to
    /// search.
    #[test]
    fn scenario_13_seeded_referent_is_absent_from_history() {
        let history = node_history_from_messages(vec![
            user_turn("What can you do?"),
            StoredMessage {
                role: AiChatMessageRole::Assistant,
                content: "I can help you track work in your graph.".to_string(),
                timestamp: None,
                reasoning: None,
                completed_writes: vec![],
                resolved_entities: Vec::new(),
                id: String::new(),
                options: Vec::new(),
                pending_deletions: Vec::new(),
                outcome: None,
            },
        ]);

        let rendered = history
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        // Positive: history rendered at all. Without this the negative
        // assertions below would pass on an empty string, which is precisely
        // the vacuous-pass trap that let scenario 12's proof look sound.
        assert!(
            rendered.contains("What can you do?"),
            "the unrelated turn must render, or the absence assertions below \
             prove nothing: {rendered}"
        );

        // Negative: nothing about the seeded incidents is in the prompt. Each
        // of these is a separate route by which a model could shortcut the
        // lookup, and all must be closed for 13 to measure decomposition.
        for absent in [
            // The on-call name the prompt refers to.
            "rowan",
            // The target's title — what `contentMatches` scores on.
            "search index corruption",
            // The other two seeded records: present in the graph, and their
            // absence here is what makes the lookup discriminate rather than
            // guess.
            "checkout latency spike",
            "auth token expiry storm",
            // The type and the property name. Absent from HISTORY, which is
            // what this test covers — but NOT absent from the prompt overall:
            // workspace context retrieves the seeded schema semantically and
            // renders both into the system prompt. Asserted here anyway,
            // because history is a channel they have no business appearing in
            // and a change that put them there would be a real regression;
            // just do not read these two lines as proof the model cannot see
            // them. See
            // `scenario_13_seeded_schema_reaches_the_prompt_but_its_instances_do_not`
            // in packages/core/src/ops/context_ops.rs for the channel that
            // does carry them, and why 13 is still sound.
            "incident_report",
            "on_call",
        ] {
            assert!(
                !rendered.to_lowercase().contains(absent),
                "'{absent}' must NOT be in the rendered history — scenario 13's \
                 referent is seeded out of band precisely so no part of it \
                 reaches the prompt. A leak here means 13 has degraded into the \
                 direct string match that cost scenarios 6 and 12 their \
                 indirection: {rendered}"
            );
        }
    }

    /// Scenario 13's ACTUAL history shape: empty.
    ///
    /// The test above deliberately uses a non-empty unrelated history, which is
    /// the stricter case for the negative assertions — it proves the referent is
    /// absent even when there is text to find it in. This pins the shape 13
    /// really runs with, since 13 is the first and only scenario in its group.
    ///
    /// Trivial by construction, and that is the point worth recording: with no
    /// prior turns there is no history channel at all, so the referent's absence
    /// from it is structural rather than contingent on what got rendered.
    #[test]
    fn scenario_13_runs_with_no_prior_history() {
        let history = node_history_from_messages(Vec::new());
        assert!(
            history.is_empty(),
            "13 is the first turn of its group, so it has no prior history — the \
             referent cannot leak through a channel that carries nothing: \
             {history:?}"
        );
    }

    /// A turn's OWN write leaks the target's title into the next turn — which
    /// is why scenario 13 is a single-turn group.
    ///
    /// Discovered while proving 13's referent absent. The `Fact:` line for an
    /// `update_node` is id-and-values only, so that channel is clean. The
    /// EVIDENCE BLOCK is not: `completed_writes_message` renders
    /// `- update_node "<summary>" -> <id>`, and `write_summary_arg` resolves an
    /// update's summary through `content`/`title`, so the node's title lands in
    /// the prompt verbatim.
    ///
    /// For scenario 13 as written this is harmless: it is the only scenario in
    /// its group, so nothing ever reads the history its write produces. It is
    /// pinned anyway because it is a live constraint on that group — APPENDING
    /// A SECOND SCENARIO TO 13'S GROUP WOULD HAND THE MODEL THE SEEDED TITLE,
    /// re-creating exactly the direct-string-match defect that cost scenarios 6
    /// and 12 their indirection, and it would do so silently.
    ///
    /// Asserts current behavior deliberately. If `write_summary_arg` is ever
    /// narrowed for updates, this test fails and the constraint above can be
    /// relaxed.
    #[test]
    fn a_turns_own_write_leaks_its_targets_title_via_the_evidence_block() {
        let history = node_history_from_messages(vec![
            user_turn("The incident Rowan was on call for — mark it resolved"),
            assistant_turn(
                "Marked it resolved.",
                CompletedWrite {
                    target: None,
                    tool: "update_node".to_string(),
                    node_id: Some("nodespace://inc2".to_string()),
                    summary: Some("search index corruption".to_string()),
                    replaced: Vec::new(),
                    canonical_args: r#"{"id":"nodespace://inc2","field_values":{"resolved":true}}"#
                        .to_string(),
                },
            ),
        ]);

        let rendered = history
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        // The write's own fact renders — the turn did happen.
        assert!(
            rendered.contains("nodespace://inc2"),
            "the turn's own write must render as a fact: {rendered}"
        );

        // The `Fact:` phrasing for update_node is id-and-values only.
        assert!(
            rendered.contains("was updated with resolved true"),
            "update_node's fact should carry its values, not its title: {rendered}"
        );

        // But the evidence block DOES carry the title. Pinned as the constraint
        // it is, not asserted away.
        assert!(
            rendered.contains(r#"update_node "search index corruption""#),
            "EXPECTED LEAK: the evidence block renders the update's summary, \
             which resolves to the node's title. If this no longer holds, \
             `write_summary_arg` was narrowed and scenario 13's group may safely \
             gain a second scenario — see this test's docstring: {rendered}"
        );

        // The on-call value is not part of the WRITE's rendering. It is in the
        // rendered history — but only because the user's own prompt is replayed
        // verbatim, which is unavoidable and harmless: the model already said
        // it. What matters is that the write does not ALSO surface it as
        // established fact, so scope this to the write's own lines rather than
        // to the whole transcript.
        let write_lines: String = rendered
            .lines()
            .filter(|l| l.starts_with("Fact:") || l.trim_start().starts_with("- "))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !write_lines.to_lowercase().contains("rowan"),
            "the on-call value is not part of this write and must not be \
             rendered as a completed fact: {write_lines}"
        );
    }

    /// The blended retrieval query is assembled from the same history the turn
    /// renders, so this drives real `StoredMessage`s through
    /// `node_history_from_messages` rather than hand-building `ChatMessage`s.
    ///
    /// Pins the query builder against the real history shape: the earlier
    /// turn's discriminating words reach the query, and the synthetic
    /// completed-writes record — which sits between the assistant turn and the
    /// follow-up — does not.
    ///
    /// It does not pin that `run_ai_chat_turn` calls this rather than embedding
    /// `user_message` directly; that line needs live inference to reach, so the
    /// ADR-048 seam test is what exercises it end to end.
    #[test]
    fn retrieval_query_blends_history_and_excludes_completed_writes() {
        let history = node_history_from_messages(vec![
            StoredMessage {
                role: AiChatMessageRole::User,
                content: "Add a conference proposal for Redwood Summit".to_string(),
                timestamp: None,
                reasoning: None,
                completed_writes: vec![],
                resolved_entities: Vec::new(),
                id: String::new(),
                options: Vec::new(),
                pending_deletions: Vec::new(),
                outcome: None,
            },
            StoredMessage {
                role: AiChatMessageRole::Assistant,
                content: "Added the Redwood Summit proposal.".to_string(),
                timestamp: None,
                reasoning: None,
                completed_writes: vec![CompletedWrite {
                    target: None,
                    tool: "create_node".to_string(),
                    node_id: Some("nodespace://p1".to_string()),
                    summary: Some("Redwood Summit".to_string()),
                    replaced: Vec::new(),
                    canonical_args: r#"{"content":"Redwood Summit"}"#.to_string(),
                }],
                resolved_entities: Vec::new(),
                id: String::new(),
                options: Vec::new(),
                pending_deletions: Vec::new(),
                outcome: None,
            },
        ]);

        // The completed-writes record really is in the rendered history — so its
        // absence from the query below is the filter working, not a vacuous pass.
        assert!(
            history.iter().any(|m| m.role == Role::System),
            "fixture must contain the synthetic completed-writes message"
        );

        let query = schema_retrieval_query(&history, "Set the Redwood one to rejected");

        assert!(
            query.contains("conference proposal"),
            "the earlier turn's discriminating words must reach the query: {query:?}"
        );
        assert!(
            !query.contains("Record of graph writes"),
            "completed-writes boilerplate must not dilute the query: {query:?}"
        );
        assert!(
            query.ends_with("Set the Redwood one to rejected"),
            "the current message must stay last: {query:?}"
        );
    }

    /// A first turn has no history, so the query must be the message alone —
    /// byte-identical to what retrieval received before blending existed.
    #[test]
    fn retrieval_query_for_first_turn_is_the_message_alone() {
        assert_eq!(
            schema_retrieval_query(&[], "Add an invoice for $500"),
            "Add an invoice for $500"
        );
    }

    /// Updates are idempotent: re-setting the same status or content is a no-op,
    /// not a duplicate. Carrying them into the guard would block a user
    /// legitimately re-asserting a value.
    #[tokio::test]
    async fn idempotent_updates_are_not_carried_into_the_guard() {
        let msgs = vec![StoredMessage {
            role: AiChatMessageRole::Assistant,
            content: "Done.".to_string(),
            timestamp: None,
            reasoning: None,
            completed_writes: vec![
                CompletedWrite {
                    target: None,
                    tool: "update_task_status".to_string(),
                    node_id: Some("nodespace://t1".to_string()),
                    summary: Some("t1".to_string()),
                    replaced: Vec::new(),
                    canonical_args: r#"{"status":"done"}"#.to_string(),
                },
                CompletedWrite {
                    target: None,
                    tool: "update_node".to_string(),
                    node_id: Some("nodespace://t2".to_string()),
                    summary: Some("t2".to_string()),
                    replaced: Vec::new(),
                    canonical_args: r#"{"content":"x"}"#.to_string(),
                },
                CompletedWrite {
                    target: None,
                    tool: "update_schema".to_string(),
                    node_id: None,
                    summary: Some("s1".to_string()),
                    replaced: Vec::new(),
                    canonical_args: r#"{"schema_id":"s1"}"#.to_string(),
                },
            ],
            resolved_entities: Vec::new(),
            id: String::new(),
            options: Vec::new(),
            pending_deletions: Vec::new(),
            outcome: None,
        }];

        assert!(
            prior_writes_from_history(&msgs).is_empty(),
            "no update tool may be guarded across turns"
        );
    }

    /// The guarded set must stay a subset of the tools recognised as writes:
    /// a guarded tool absent from `is_write_tool` would never have its args
    /// recorded, so the guard could never fire for it.
    ///
    /// Iterates the registry itself rather than a hardcoded list. A literal
    /// list would pass vacuously on exactly the change this is meant to catch —
    /// a newly added tool simply would not appear in it.
    #[tokio::test]
    async fn every_guarded_tool_is_also_recorded_as_a_write() {
        use nodespace_agent::local_agent::tools::Tool;

        for tool in Tool::ALL {
            let name = tool.name();
            if is_cross_turn_guarded_tool(name) {
                assert!(
                    is_write_tool(name),
                    "{name} is guarded across turns but not recorded as a write, \
                     so its canonical args are never persisted and the guard cannot fire"
                );
            }
        }
    }

    /// Every guarded tool must also produce an evidence label, otherwise a
    /// refusal can only say "duplicate" without naming what already exists.
    #[tokio::test]
    async fn every_guarded_tool_can_describe_what_it_wrote() {
        use nodespace_agent::local_agent::tools::Tool;

        for tool in Tool::ALL.iter().filter(|t| t.duplicate_is_destructive()) {
            let name = tool.name();
            assert!(
                write_summary_arg(name).is_some() || name == "create_relationship",
                "{name} is guarded but has no way to describe its write, so a \
                 refusal could not name the existing node"
            );
        }
    }

    // -- OpenAI-compat discovery cache ---------------------

    fn fake_discovered_model(label: &str) -> nodespace_nlp_engine::ModelInfo {
        use nodespace_nlp_engine::inference::openai_compat_discovery::discovered_model_info;
        discovered_model_info("test-config", "Test Provider", label)
    }

    /// Seed the discovery cache directly (test-only access via `Arc::get_mut`,
    /// same pattern `engine_swap_completes_when_model_info_hangs` uses for
    /// `model_spec_snapshot_timeout`), bypassing the network round trip that
    /// would otherwise back it.
    async fn seed_discovery_cache(
        svc: &LocalAgentServiceImpl,
        fetched_at: std::time::Instant,
        models: Vec<nodespace_nlp_engine::ModelInfo>,
    ) {
        let mut cache = svc.inner.openai_compat_discovery_cache.lock().await;
        *cache = Some((fetched_at, models));
    }

    /// A fresh cache entry is served as-is — no endpoint is queried, so a
    /// database with no providers (zero configured endpoints, which would otherwise
    /// make discovery trivially return the same empty result) cannot mask a
    /// bug here: the cached entry contains one fake model, which only comes
    /// back if the cache path is actually taken.
    #[tokio::test]
    async fn fresh_cache_entry_is_returned_without_requerying() {
        let (svc, _node_service, _tempdir) = test_service().await;
        let cached = vec![fake_discovered_model("cached-model")];
        seed_discovery_cache(&svc, std::time::Instant::now(), cached.clone()).await;

        let result = svc.discover_openai_compat_models(false).await;

        assert_eq!(
            result.iter().map(|m| &m.id).collect::<Vec<_>>(),
            cached.iter().map(|m| &m.id).collect::<Vec<_>>(),
            "a fresh cache entry must be served as-is, not re-queried"
        );
    }

    /// A cache entry older than the TTL is not returned — the discovery round
    /// re-runs (against zero configured endpoints here, so it resolves to
    /// empty), proving staleness is actually checked rather than the cache
    /// being treated as permanent.
    #[tokio::test]
    async fn stale_cache_entry_triggers_a_fresh_discovery_round() {
        let (svc, _node_service, _tempdir) = test_service().await;
        let stale_at = std::time::Instant::now()
            .checked_sub(OPENAI_COMPAT_DISCOVERY_CACHE_TTL + std::time::Duration::from_secs(1))
            .expect("test clock has enough headroom to go this far back");
        seed_discovery_cache(&svc, stale_at, vec![fake_discovered_model("stale-model")]).await;

        let result = svc.discover_openai_compat_models(false).await;

        assert!(
            result.is_empty(),
            "a stale cache entry must not be served; expected a fresh (empty, \
             no endpoints configured) discovery round, got {result:?}"
        );
    }

    /// `force_refresh` bypasses even a fresh cache entry — the explicit
    /// "Refresh remote models" action must always re-query.
    #[tokio::test]
    async fn force_refresh_bypasses_a_fresh_cache_entry() {
        let (svc, _node_service, _tempdir) = test_service().await;
        seed_discovery_cache(
            &svc,
            std::time::Instant::now(),
            vec![fake_discovered_model("cached-model")],
        )
        .await;

        let result = svc.discover_openai_compat_models(true).await;

        assert!(
            result.is_empty(),
            "force_refresh must bypass the cache and re-query (no endpoints \
             configured here, so the fresh round is empty), got {result:?}"
        );
    }

    /// A successful discovery round populates the cache, so a second call
    /// within the TTL is served from it rather than querying again.
    #[tokio::test]
    async fn discovery_result_is_cached_for_subsequent_calls() {
        let (svc, _node_service, _tempdir) = test_service().await;

        // No endpoints configured, so the first (uncached) round is empty —
        // but it must still populate the cache with that empty result rather
        // than leaving it `None`, otherwise every call would re-run discovery.
        let first = svc.discover_openai_compat_models(false).await;
        assert!(first.is_empty());

        let first_fetched_at = svc
            .inner
            .openai_compat_discovery_cache
            .lock()
            .await
            .as_ref()
            .expect(
                "a completed discovery round must populate the cache even when \
                 the result is empty, otherwise ListModels never benefits from it",
            )
            .0;

        // The distinguishing assertion: a second call must be served from the
        // cache, not re-discovered — if it re-ran discovery, this would
        // repopulate the cache with a new `Instant`, changing the timestamp.
        let _ = svc.discover_openai_compat_models(false).await;
        let second_fetched_at = svc
            .inner
            .openai_compat_discovery_cache
            .lock()
            .await
            .as_ref()
            .expect("cache must remain populated")
            .0;

        assert_eq!(
            first_fetched_at, second_fetched_at,
            "a second call within the TTL must be served from the cache, not \
             re-discovered — the fetch timestamp must not change"
        );
    }

    // -- Model-manager init failure (degraded mode, not a panic) ------------

    /// The real environmental failure this regression guards against:
    /// `GgufModelManager::with_dir` fails, without panicking, when a plain
    /// file already occupies the path it needs to `create_dir_all` — an
    /// ordinary condition that used to reach an `expect` in
    /// `LocalAgentServiceImpl::new`.
    #[test]
    fn gguf_model_manager_with_dir_fails_cleanly_when_models_dir_path_is_a_file() {
        let tempdir = tempfile::TempDir::new().expect("tempdir");
        let occupied_path = tempdir.path().join("models");
        std::fs::write(&occupied_path, b"not a directory").expect("create blocking file");

        let result = GgufModelManager::with_dir(occupied_path);

        assert!(
            result.is_err(),
            "create_dir_all over an existing file must fail (and be caught as an \
             Err, not a panic) rather than succeed"
        );
    }

    /// Restores environment variables to their prior values on drop, so a
    /// panicking `f` in [`with_env`] cannot leak a changed variable.
    struct RestoreEnv(Vec<(String, Option<std::ffi::OsString>)>);

    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            for (key, old) in self.0.drain(..) {
                match old {
                    Some(old) => std::env::set_var(&key, old),
                    None => std::env::remove_var(&key),
                }
            }
        }
    }

    /// Runs `f` with each environment variable set (`Some`) or removed
    /// (`None`), restoring every one afterwards, panic or not.
    ///
    /// The environment is process-global, so callers keep `f` narrow: the
    /// window is exactly one synchronous call (no `.await`, so no other task
    /// can interleave), and nextest runs each test in its own process.
    fn with_env<R>(vars: &[(&str, Option<&std::path::Path>)], f: impl FnOnce() -> R) -> R {
        let _restore = RestoreEnv(
            vars.iter()
                .map(|(key, _)| (key.to_string(), std::env::var_os(key)))
                .collect(),
        );
        for (key, value) in vars {
            match value {
                Some(path) => std::env::set_var(key, path),
                None => std::env::remove_var(key),
            }
        }
        f()
    }

    /// Drives `SharedLocalAgent::new` itself — not `from_model_manager`'s
    /// injected shortcut — through a real model-manager open failure, by
    /// pointing `NODESPACE_HOME` at a directory whose `.nodespace/models` path
    /// is occupied by a plain file. This is the one test that actually
    /// exercises the `match Self::open_model_manager() { Ok(..) => Some(..),
    /// Err(..) => None }` arm that replaced the original `.expect(...)`: the
    /// other degraded-mode tests construct via `from_model_manager(...,
    /// None, ..)` directly and would keep passing even if that match arm
    /// regressed back to a panic.
    #[tokio::test]
    async fn shared_local_agent_new_survives_a_real_model_manager_init_failure() {
        let fake_home = tempfile::TempDir::new().expect("fake home tempdir");
        let models_path = fake_home.path().join(".nodespace").join("models");
        std::fs::create_dir_all(
            models_path
                .parent()
                .expect("models path has a .nodespace parent"),
        )
        .expect("create .nodespace dir");
        std::fs::write(&models_path, b"not a directory").expect("occupy the models path");

        let shared = with_env(
            &[
                ("NODESPACE_HOME", Some(fake_home.path())),
                // A shell that exports it would otherwise move the models away
                // from the occupied path this test depends on.
                ("NODESPACE_MODELS_DIR", None),
            ],
            SharedLocalAgent::new,
        );

        // The construction above must not have panicked (if it had, this test
        // would already be reported as a failure) and must have landed in
        // degraded mode, not silently succeeded with some other directory.
        assert!(
            shared.model_manager.is_none(),
            "a real model-manager open failure during SharedLocalAgent::new \
             must degrade (model_manager: None), not panic or silently recover"
        );
    }

    /// The Windows regression: a process with no `HOME` (Windows defines
    /// `USERPROFILE`, not `HOME`) must still open its model manager, under the
    /// models directory the embedding model shares. `NODESPACE_HOME` stands in
    /// for the resolved home so the test never touches the real one.
    #[tokio::test]
    async fn shared_local_agent_new_opens_the_model_manager_when_home_is_unset() {
        let nodespace_home = tempfile::TempDir::new().expect("nodespace home tempdir");

        let shared = with_env(
            &[
                ("NODESPACE_HOME", Some(nodespace_home.path())),
                ("HOME", None),
                ("NODESPACE_MODELS_DIR", None),
            ],
            SharedLocalAgent::new,
        );

        assert!(
            shared.model_manager.is_some(),
            "model management must not depend on HOME being set"
        );
        assert!(
            nodespace_home
                .path()
                .join(".nodespace")
                .join("models")
                .is_dir(),
            "the model manager must create the models directory the embedding \
             model shares, under the NodeSpace home"
        );
    }

    /// The regression this issue guards against: a failed `GgufModelManager`
    /// init must degrade this database's local-model-management RPCs, not
    /// crash the process. Every RPC that reaches the model manager returns a
    /// clean error (or, for `list_models`, an empty local catalog) instead of
    /// panicking — proving the daemon and every other open database survive a
    /// single database's model-manager init failure rather than going down
    /// with it.
    #[tokio::test]
    async fn model_management_rpcs_degrade_when_model_manager_init_failed() {
        let (svc, _node_service, _tempdir) = test_service_without_model_manager().await;

        // list_models: no local GGUF catalog, but the call itself succeeds —
        // OpenAI-compatible discovery (independent of the local manager) must
        // still be reachable, matching how a missing OpenAI-compat endpoint
        // already contributes nothing rather than failing the whole listing.
        let models = svc
            .list_models(Request::new(ListModelsRequest {
                force_refresh: false,
            }))
            .await
            .expect("list_models must not fail outright when the model manager is absent")
            .into_inner()
            .models;
        assert!(
            models.is_empty(),
            "no GGUF catalog rows should be reported without a model manager"
        );

        // Every other model-management RPC reports UNAVAILABLE rather than
        // panicking or otherwise misbehaving.
        let download_err = svc
            .download_model(Request::new(DownloadModelRequest {
                model_id: "gemma-4-e4b-q4km".to_string(),
            }))
            .await
            .expect_err("download_model must fail cleanly, not panic");
        assert_eq!(download_err.code(), tonic::Code::Unavailable);

        let delete_err = svc
            .delete_model(Request::new(DeleteModelRequest {
                model_id: "gemma-4-e4b-q4km".to_string(),
            }))
            .await
            .expect_err("delete_model must fail cleanly, not panic");
        assert_eq!(delete_err.code(), tonic::Code::Unavailable);

        let load_err = svc
            .load_model(Request::new(LoadModelRequest {
                model_id: "gemma-4-e4b-q4km".to_string(),
            }))
            .await
            .expect_err("load_model must fail cleanly, not panic");
        assert_eq!(load_err.code(), tonic::Code::Unavailable);

        let unload_err = svc
            .unload_model(Request::new(UnloadModelRequest {}))
            .await
            .expect_err("unload_model must fail cleanly, not panic");
        assert_eq!(unload_err.code(), tonic::Code::Unavailable);

        let cancel_err = svc
            .cancel_model_download(Request::new(CancelModelDownloadRequest {
                model_id: "gemma-4-e4b-q4km".to_string(),
            }))
            .await
            .expect_err("cancel_model_download must fail cleanly, not panic");
        assert_eq!(cancel_err.code(), tonic::Code::Unavailable);

        let recommended_err = svc
            .recommended_model(Request::new(RecommendedModelRequest {}))
            .await
            .expect_err("recommended_model must fail cleanly, not panic");
        assert_eq!(recommended_err.code(), tonic::Code::Unavailable);
    }

    /// The other half of the regression: everything NOT routed through the
    /// GGUF model manager keeps working normally on a database whose
    /// `GgufModelManager` failed to initialize — an ai-chat turn runs to
    /// completion end to end. A database opened in this degraded mode is
    /// still a working database, just one without local GGUF model
    /// management; it is not an unopenable or half-broken one.
    #[tokio::test]
    async fn ai_chat_turn_still_works_when_model_manager_init_failed() {
        let (svc, node_service, _tempdir) = test_service_without_model_manager().await;
        svc.replace_engine_if_changed("stub-model", Arc::new(StubEngine::new("Hello there")))
            .await;

        let node_id = create_processing_node_with_user_message(&node_service, "Hi").await;
        svc.maybe_handle_ai_chat_node(&node_id).await;

        let ai_chat = get_ai_chat(&node_service, &node_id).await;
        assert_eq!(ai_chat.turn_status, AiChatTurnStatus::Idle);
        assert_eq!(ai_chat.messages.len(), 2);
        assert_eq!(ai_chat.messages[1].role, AiChatMessageRole::Assistant);
        assert_eq!(ai_chat.messages[1].content, "Hello there");
    }

    // -- Background title generation ---------------------------------------

    /// Create an untitled ai-chat node carrying `messages` already-exchanged
    /// messages, so it sits at or above the titling threshold without having
    /// to run that many real turns.
    async fn create_untitled_chat_with_history(
        node_service: &Arc<NodeService>,
        messages: usize,
    ) -> String {
        let node = Node::new(
            "ai-chat-native".to_string(),
            ai_chat_title::UNTITLED_CHAT_TITLE.to_string(),
            serde_json::json!({ "agent": "nodespace", "turn_status": "idle" }),
        );
        let node_id = node_service
            .create_node(node)
            .await
            .expect("create untitled ai-chat");
        append_history(node_service, &node_id, messages).await;
        node_id
    }

    /// Append `messages` already-exchanged messages, alternating user and
    /// assistant.
    async fn append_history(node_service: &Arc<NodeService>, chat_id: &str, messages: usize) {
        for i in 0..messages {
            let role = if i % 2 == 0 {
                AiChatMessageRole::User
            } else {
                AiChatMessageRole::Assistant
            };
            chat_messages::append_message(
                node_service,
                chat_id,
                NewMessage::text(role, &format!("message {i} about deployment pipelines")),
            )
            .await
            .expect("append history");
        }
    }

    /// A live turn holds the idle gate for its whole duration, so background
    /// titling queued against it cannot run until the turn settles.
    ///
    /// This is the scheduling guarantee the feature rests on: without it a
    /// title job would contend for the engine's own (unfair) inference lock
    /// and could block the user's reply for a full generation.
    #[tokio::test]
    async fn title_work_defers_while_a_turn_is_in_flight() {
        let (svc, node_service, shared, _tempdir) =
            test_service_with(true, MODEL_SPEC_SNAPSHOT_TIMEOUT).await;

        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        svc.replace_engine_if_changed("blocking", Arc::new(BlockingEngine::new(release_rx)))
            .await;

        let node_id = create_processing_node_with_user_message(&node_service, "Hi").await;

        let turn_svc = svc.clone();
        let turn_node = node_id.clone();
        let turn = tokio::spawn(async move {
            turn_svc.maybe_handle_ai_chat_node(&turn_node).await;
        });

        // Wait for the turn to actually register on the gate.
        let gate = shared.idle_gate();
        for _ in 0..200 {
            if gate.is_busy() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(gate.is_busy(), "a running turn must mark the model busy");

        // A background waiter must stay parked for as long as the turn runs.
        let waiter_shared = shared.clone();
        let waiter = tokio::spawn(async move {
            waiter_shared.idle_gate().wait_for_idle().await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !waiter.is_finished(),
            "background title work ran while a live turn was still in flight"
        );

        // Releasing the turn lets the deferred work proceed.
        let _ = release_tx.send(());
        turn.await.expect("turn task panicked");
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("background work never resumed after the turn settled")
            .expect("waiter task panicked");
        assert!(
            !gate.is_busy(),
            "the gate must be released once a turn ends"
        );
    }

    /// A chat the user has titled is left alone, however much it is used.
    #[tokio::test]
    async fn a_user_title_is_never_overwritten() {
        let (_svc, node_service, _tempdir) = test_service().await;

        let node = Node::new(
            "ai-chat-native".to_string(),
            "Deployment runbook".to_string(),
            serde_json::json!({ "agent": "nodespace" }),
        );
        let node_id = node_service.create_node(node).await.expect("create");
        append_history(
            &node_service,
            &node_id,
            ai_chat_title::TITLE_MESSAGE_THRESHOLD,
        )
        .await;

        let chat = get_ai_chat(&node_service, &node_id).await;
        assert!(
            !ai_chat_title::needs_title(&chat, &chat.messages),
            "a user-titled chat must not be eligible for background titling"
        );

        // Even asked directly, the write refuses.
        let wrote = ai_chat_title::write_title_if_still_untitled(
            &node_service,
            &node_id,
            "Generated title",
        )
        .await
        .expect("write must not error");
        assert!(!wrote, "the titler must refuse to overwrite a user's title");
        assert_eq!(
            get_ai_chat(&node_service, &node_id).await.envelope.content,
            "Deployment runbook"
        );
    }

    /// An untitled chat past the threshold accepts a generated title, and the
    /// write lands in `content` without disturbing the conversation.
    #[tokio::test]
    async fn an_untitled_chat_accepts_a_generated_title() {
        let (_svc, node_service, _tempdir) = test_service().await;
        let node_id = create_untitled_chat_with_history(
            &node_service,
            ai_chat_title::TITLE_MESSAGE_THRESHOLD,
        )
        .await;

        let before = get_ai_chat(&node_service, &node_id).await;
        assert!(ai_chat_title::needs_title(&before, &before.messages));

        let wrote = ai_chat_title::write_title_if_still_untitled(
            &node_service,
            &node_id,
            "Deploy pipeline",
        )
        .await
        .expect("write must succeed");
        assert!(wrote);

        let after = get_ai_chat(&node_service, &node_id).await;
        assert_eq!(after.envelope.content, "Deploy pipeline");
        // The conversation itself is untouched — titling reads it, never writes it.
        assert_eq!(after.messages.len(), before.messages.len());
        for (a, b) in after.messages.iter().zip(before.messages.iter()) {
            assert_eq!(a.role, b.role);
            assert_eq!(a.content, b.content);
        }
    }

    /// A chat that has barely started is left untitled — a title drawn from a
    /// single opening message just restates it.
    #[tokio::test]
    async fn a_chat_below_the_threshold_is_not_titled_yet() {
        let (_svc, node_service, _tempdir) = test_service().await;
        let node_id = create_untitled_chat_with_history(
            &node_service,
            ai_chat_title::TITLE_MESSAGE_THRESHOLD - 1,
        )
        .await;

        let chat = get_ai_chat(&node_service, &node_id).await;
        assert!(
            !ai_chat_title::needs_title(&chat, &chat.messages),
            "a chat below the message threshold must not be titled yet"
        );
    }

    /// Generation is isolated: it builds its own request and never reads or
    /// appends to the live conversation's stored messages.
    #[tokio::test]
    async fn title_generation_does_not_mutate_the_conversation() {
        let (_svc, node_service, _tempdir) = test_service().await;
        let node_id = create_untitled_chat_with_history(&node_service, 4).await;

        let before = get_ai_chat(&node_service, &node_id).await;
        let engine: Arc<dyn ChatInferenceEngine> = Arc::new(StubEngine::new("Deploy pipeline"));
        let title = ai_chat_title::generate_title(&engine, &before, &before.messages)
            .await
            .expect("stub engine should yield a title");
        assert_eq!(title, "Deploy pipeline");

        // Generation alone persists nothing at all.
        let after = get_ai_chat(&node_service, &node_id).await;
        assert_eq!(after.envelope.content, ai_chat_title::UNTITLED_CHAT_TITLE);
        assert_eq!(after.messages.len(), before.messages.len());
        assert_eq!(after.envelope.version, before.envelope.version);
    }

    // -- remote-tool confirmation wiring ------------------------------------

    #[tokio::test]
    async fn a_confirmer_is_built_for_an_interactive_turn_and_never_for_any_other() {
        let (svc, _ns, _tmp) = test_service().await;
        assert!(svc
            .confirmer_for_turn("chat", "t", CancellationToken::new(), true)
            .is_some());
        // A recovered, scheduled or headless turn never gets one.
        assert!(svc
            .confirmer_for_turn("chat", "t", CancellationToken::new(), false)
            .is_none());
    }

    #[tokio::test]
    async fn an_answer_from_the_daemon_tree_or_an_unknown_peer_is_refused_before_it_is_looked_at() {
        let (svc, _ns, _tmp) = test_service().await;
        let answer = Answer {
            request_id: "x".into(),
            chat_node_id: "chat".into(),
            digest: "d".into(),
            allow: true,
        };
        let denied = svc.answer_confirmation_from(None, &answer).unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        let denied = svc
            .answer_confirmation_from(Some(std::process::id()), &answer)
            .unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    }

    /// A gate that lets one peer through, to drive the refusal path of the table
    /// and the acceptance path through the service.
    struct Lets(u32);
    impl AnswerGate for Lets {
        fn may_answer(&self, pid: Option<u32>) -> bool {
            pid == Some(self.0)
        }
    }

    #[tokio::test]
    async fn an_allowed_peer_reaches_the_table_and_an_unknown_question_is_not_accepted() {
        let (mut svc, _ns, _tmp) = test_service().await;
        let inner = Arc::get_mut(&mut svc.inner).expect("sole owner in a test");
        inner.answer_gate = Arc::new(Lets(4242));
        let answer = Answer {
            request_id: "nothing".into(),
            chat_node_id: "chat".into(),
            digest: "d".into(),
            allow: true,
        };
        assert!(!svc.answer_confirmation_from(Some(4242), &answer).unwrap());
        assert!(svc.answer_confirmation_from(Some(4243), &answer).is_err());
    }

    // -- the real socket path ------------------------------------------------

    #[cfg(unix)]
    mod over_a_socket {
        use super::*;
        use crate::nodespace::local_agent_service_client::LocalAgentServiceClient;
        use crate::nodespace::local_agent_service_server::LocalAgentServiceServer;
        use crate::services::remote_confirmation::{
            ConfirmationAsk, ConfirmationOutcome, DaemonCallConfirmer,
        };
        use hyper_util::rt::TokioIo;
        use nodespace_agent::local_agent::remote_tools::{
            confirmation_digest, CallConfirmer, ConfirmationRequest, RemoteToolKind,
        };
        use tonic::transport::{Endpoint, Server, Uri};
        use tower::service_fn;

        #[derive(Default)]
        struct Shows(std::sync::Mutex<Vec<ConfirmationAsk>>);

        #[async_trait::async_trait]
        impl ConfirmationUi for Shows {
            async fn present(&self, ask: &ConfirmationAsk) -> bool {
                self.0.lock().unwrap().push(ask.clone());
                true
            }
            async fn resolved(&self, _: &ConfirmationAsk, _: ConfirmationOutcome) {}
        }

        fn short_tempdir() -> tempfile::TempDir {
            tempfile::Builder::new()
                .prefix("ns-cf-")
                .tempdir_in("/private/tmp")
                .unwrap_or_else(|_| tempfile::tempdir().unwrap())
        }

        async fn serve(
            svc: LocalAgentServiceImpl,
        ) -> (
            LocalAgentServiceClient<tonic::transport::Channel>,
            tempfile::TempDir,
        ) {
            let dir = short_tempdir();
            let sock = dir.path().join("s.sock");
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            tokio::spawn(async move {
                Server::builder()
                    .add_service(LocalAgentServiceServer::new(svc))
                    .serve_with_incoming(crate::peer_auth::owner_only_incoming(listener))
                    .await
            });
            let path = sock.clone();
            let channel = Endpoint::from_static("http://localhost")
                .connect_with_connector(service_fn(move |_: Uri| {
                    let path = path.clone();
                    async move {
                        tokio::net::UnixStream::connect(&path)
                            .await
                            .map(TokioIo::new)
                    }
                }))
                .await
                .unwrap();
            (LocalAgentServiceClient::new(channel), dir)
        }

        fn answer(id: &str, digest: &str, allow: bool) -> AnswerConfirmationRequest {
            AnswerConfirmationRequest {
                node_id: "chat".into(),
                request_id: id.into(),
                digest: digest.into(),
                allow,
            }
        }

        #[tokio::test]
        async fn the_default_gate_refuses_a_peer_that_is_the_daemon_whatever_header_it_sends() {
            let (svc, _ns, _tmp) = test_service().await;
            let (mut client, _dir) = serve(svc).await;
            // This process is both client and "daemon": its pid is the daemon's.
            let plain = client.answer_confirmation(answer("x", "d", true)).await;
            assert_eq!(plain.unwrap_err().code(), tonic::Code::PermissionDenied);
            // A database header that names nothing changes nothing: the peer is
            // judged before the request is routed.
            let mut request = tonic::Request::new(answer("x", "d", true));
            request.metadata_mut().insert(
                nodespace_proto::DATABASE_ID_HEADER,
                "no-such-database".parse().unwrap(),
            );
            let with_header = client.answer_confirmation(request).await;
            assert_eq!(
                with_header.unwrap_err().code(),
                tonic::Code::PermissionDenied
            );
        }

        /// Records what it was asked and answers per scope.
        pub(super) struct Scoped {
            pub(super) answer: bool,
            pub(super) approve: bool,
            pub(super) seen: std::sync::Mutex<Vec<(bool, crate::peer_signature::Scope)>>,
        }

        impl crate::peer_signature::PeerSignatureCheck for Scoped {
            fn allows(
                &self,
                token: Option<crate::peer_signature::AuditToken>,
                scope: crate::peer_signature::Scope,
            ) -> bool {
                self.seen.lock().unwrap().push((token.is_some(), scope));
                match scope {
                    crate::peer_signature::Scope::AnswerConfirmation => self.answer,
                    crate::peer_signature::Scope::ApproveTool => self.approve,
                }
            }
        }

        /// A peer the process gate admits is still refused when its code
        /// signature is not the team's: the real check refuses this unsigned
        /// test binary, and the refused answer reaches nothing.
        #[tokio::test]
        async fn a_peer_the_process_gate_admits_but_that_is_not_the_signed_app_cannot_answer() {
            let (mut svc, _ns, _tmp) = test_service().await;
            let inner = Arc::get_mut(&mut svc.inner).expect("sole owner");
            inner.answer_gate = Arc::new(Lets(std::process::id()));
            // The production check, as a daemon builds it.
            inner.peer_signature = Arc::new(crate::peer_signature::TeamSigned::new());
            let pending = svc.inner.confirmations.clone();
            let (mut client, _dir) = serve(svc).await;
            let refused = client
                .answer_confirmation(answer("x", "d", true))
                .await
                .unwrap_err();
            if cfg!(target_os = "macos") {
                assert_eq!(refused.code(), tonic::Code::PermissionDenied);
            }
            assert!(pending.is_empty());
        }

        /// The scope and the token reach the check: a check that allows only
        /// the approve scope refuses an answer, and the token the daemon read
        /// when it accepted the connection is there on macOS.
        #[tokio::test]
        async fn the_answer_is_judged_with_the_connections_token_and_its_own_scope() {
            let (mut svc, _ns, _tmp) = test_service().await;
            let check = Arc::new(Scoped {
                answer: false,
                approve: true,
                seen: Default::default(),
            });
            let inner = Arc::get_mut(&mut svc.inner).expect("sole owner");
            inner.answer_gate = Arc::new(Lets(std::process::id()));
            inner.peer_signature = check.clone();
            let (mut client, _dir) = serve(svc).await;
            let refused = client
                .answer_confirmation(answer("x", "d", true))
                .await
                .unwrap_err();
            assert_eq!(refused.code(), tonic::Code::PermissionDenied);
            let seen = check.seen.lock().unwrap().clone();
            assert_eq!(
                seen,
                vec![(
                    cfg!(target_os = "macos"),
                    crate::peer_signature::Scope::AnswerConfirmation
                )]
            );
        }

        #[tokio::test]
        async fn an_allowed_peer_answers_a_live_question_over_the_socket_with_its_pid_judged() {
            let (mut svc, _ns, _tmp) = test_service().await;
            // The gate sees the peer pid the kernel reports for this very
            // connection: this process.
            Arc::get_mut(&mut svc.inner)
                .expect("sole owner")
                .answer_gate = Arc::new(Lets(std::process::id()));
            Arc::get_mut(&mut svc.inner).unwrap().peer_signature =
                Arc::new(crate::peer_signature::AllowAnyPeer);
            let pending = svc.inner.confirmations.clone();
            let (mut client, _dir) = serve(svc).await;

            // An unknown question is not accepted, and says nothing more.
            let unknown = client
                .answer_confirmation(answer("nothing", "d", true))
                .await
                .unwrap();
            assert!(!unknown.into_inner().accepted);

            // A live question is answered with the id and digest it was shown with.
            let ui = Arc::new(Shows::default());
            let confirmer = Arc::new(DaemonCallConfirmer::new(
                pending,
                ui.clone(),
                "chat".into(),
                "turn".into(),
                CancellationToken::new(),
                CancellationToken::new(),
                std::time::Duration::from_secs(30),
            ));
            let destination = "run it".to_string();
            let arguments_json = "{}".to_string();
            let request = ConfirmationRequest {
                tool_name: "t".into(),
                kind: RemoteToolKind::Cli,
                digest: confirmation_digest(&destination, &arguments_json),
                destination,
                arguments: serde_json::json!({}),
                arguments_bytes: 2,
                arguments_json,
                credentials: vec![],
            };
            let task = tokio::spawn(async move { confirmer.confirm(&request).await });
            let ask = loop {
                if let Some(ask) = ui.0.lock().unwrap().first().cloned() {
                    break ask;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            };
            // A wrong digest is refused over the wire and the question stays.
            let wrong = client
                .answer_confirmation(answer(&ask.request_id, "wrong", true))
                .await
                .unwrap();
            assert!(!wrong.into_inner().accepted);
            let right = client
                .answer_confirmation(answer(&ask.request_id, &ask.digest, true))
                .await
                .unwrap();
            assert!(right.into_inner().accepted);
            assert!(task.await.unwrap());
            // Used once.
            let again = client
                .answer_confirmation(answer(&ask.request_id, &ask.digest, true))
                .await
                .unwrap();
            assert!(!again.into_inner().accepted);
        }
    }

    #[test]
    fn only_a_turn_started_by_a_user_message_is_interactive() {
        assert!(TurnOrigin::UserMessage.is_interactive());
        assert!(!TurnOrigin::Recovered.is_interactive());
    }

    // -- approving a remote tool ---------------------------------------------

    fn in_memory_secrets() -> Arc<nodespace_core::secrets::SecretStore> {
        Arc::new(nodespace_core::secrets::SecretStore::new(Arc::new(
            nodespace_core::secrets::InMemorySecretBackend::default(),
        )))
    }

    fn a_daemon_key() -> ApprovalKeySlot {
        Ok(Arc::new(
            nodespace_core::secrets::ApprovalKey::generate().unwrap(),
        ))
    }

    /// What `DescribeToolApproval` would show for `id`.
    async fn shown(
        svc: &LocalAgentServiceImpl,
        ns: &NodeService,
        id: &str,
    ) -> tool_approval::ApprovalPreview {
        tool_approval::preview(ns, svc.inner.approval_key.as_deref().ok(), id)
            .await
            .unwrap()
    }

    use crate::user_presence::fake::{Answer as Dialog, FakePresence};
    use crate::user_presence::UserPresence;

    /// A service whose credential store is in memory and whose system dialog
    /// is `fake`.
    async fn approving_service(
        fake: &Arc<FakePresence>,
    ) -> (LocalAgentServiceImpl, Arc<NodeService>, tempfile::TempDir) {
        let (mut svc, ns, tmp) = test_service().await;
        let inner = Arc::get_mut(&mut svc.inner).unwrap();
        inner.secrets = in_memory_secrets();
        inner.presence = Arc::new(UserPresence::without_quiet_time(fake.clone()));
        inner.approval_key = a_daemon_key();
        (svc, ns, tmp)
    }

    /// Whether the node holds an approval or is on.
    async fn touched(ns: &NodeService, id: &str) -> bool {
        let node = ns.get_node(id).await.unwrap().unwrap();
        node.properties["tool"]["enabled"] == serde_json::json!(true)
            || node.properties["tool"].get("approved_binding").is_some()
    }

    async fn cli_tool(ns: &NodeService, name: &str) -> String {
        ns.create_node(nodespace_core::models::Node::new(
            "tool-cli".to_string(),
            name.to_string(),
            serde_json::json!({
                "program": "/usr/bin/git",
                "args": ["log"],
                "description": "Looks a thing up",
                "parameter_schema": {"type": "object", "additionalProperties": false, "properties": {}},
                "enabled": false
            }),
        ))
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn approving_with_a_wrong_digest_is_aborted_and_with_the_shown_one_enables_the_tool() {
        let fake = FakePresence::new(Dialog::Yes);
        let (svc, ns, _tmp) = approving_service(&fake).await;
        let id = cli_tool(&ns, "lookup").await;
        let preview = shown(&svc, &ns, &id).await;

        let aborted = svc.approve_tool_checked(&id, "wrong").await.unwrap_err();
        assert_eq!(aborted.code(), tonic::Code::Aborted);
        assert!(!touched(&ns, &id).await);
        // A tool that changed is refused before anyone is asked.
        assert!(fake.asked().is_empty());

        svc.approve_tool_checked(&id, &preview.digest)
            .await
            .unwrap();
        let node = ns.get_node(&id).await.unwrap().unwrap();
        assert_eq!(node.properties["tool"]["enabled"], serde_json::json!(true));
        assert!(node.properties["tool"]["approved_binding"].is_string());
    }

    /// An approval that was written but is not in effect, like one refused for
    /// a change, asks the user to look at the tool again.
    #[test]
    fn an_approval_not_in_effect_is_aborted() {
        assert_eq!(
            approval_status(ApprovalError::NotInEffect).code(),
            tonic::Code::Aborted
        );
    }

    #[tokio::test]
    async fn approving_a_node_that_is_not_a_tool_is_a_failed_precondition() {
        let fake = FakePresence::new(Dialog::Yes);
        let (svc, ns, _tmp) = approving_service(&fake).await;
        let text = ns
            .create_node(nodespace_core::models::Node::new(
                "text".to_string(),
                "hello".to_string(),
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        let err = svc.approve_tool_checked(&text, "x").await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        let err = svc.approve_tool_checked("no-such", "x").await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        assert!(fake.asked().is_empty());
    }

    /// The system dialog is the approval: a dialog that was cancelled, or that
    /// could not be shown at all, writes nothing and makes no key.
    #[tokio::test]
    async fn an_approval_that_is_not_confirmed_at_the_screen_writes_nothing() {
        for (answer, code) in [
            (Dialog::No, tonic::Code::PermissionDenied),
            (Dialog::Unavailable, tonic::Code::FailedPrecondition),
        ] {
            let fake = FakePresence::new(answer);
            let (svc, ns, _tmp) = approving_service(&fake).await;
            let id = cli_tool(&ns, "lookup").await;
            let before = ns.get_node(&id).await.unwrap().unwrap();
            let shown = shown(&svc, &ns, &id).await;
            let refused = svc
                .approve_tool_checked(&id, &shown.digest)
                .await
                .unwrap_err();
            assert_eq!(refused.code(), code, "{refused:?}");
            assert_eq!(fake.asked().len(), 1);
            let after = ns.get_node(&id).await.unwrap().unwrap();
            assert_eq!(before.version, after.version);
            assert!(!touched(&ns, &id).await);
        }
        // Where nothing was ever installed, nothing can be confirmed.
        let (mut svc, ns, _tmp) = test_service().await;
        let inner = Arc::get_mut(&mut svc.inner).unwrap();
        inner.secrets = in_memory_secrets();
        inner.approval_key = a_daemon_key();
        let id = cli_tool(&ns, "lookup").await;
        let shown = shown(&svc, &ns, &id).await;
        let refused = svc
            .approve_tool_checked(&id, &shown.digest)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert!(!touched(&ns, &id).await);
    }

    /// The dialog says what is approved, in our words: the tool's name, the
    /// code the command line showed, and where it goes.
    #[tokio::test]
    async fn the_dialog_names_the_tool_its_code_and_its_target() {
        let fake = FakePresence::new(Dialog::Yes);
        let (svc, ns, _tmp) = approving_service(&fake).await;
        let id = cli_tool(&ns, "lookup").await;
        let shown = shown(&svc, &ns, &id).await;
        svc.approve_tool_checked(&id, &shown.digest).await.unwrap();
        assert_eq!(
            fake.asked(),
            [crate::user_presence::approval_reason(&dialog_of(&shown))]
        );
        assert!(fake.asked()[0].contains(&shown.code));
        assert!(fake.asked()[0].contains("/usr/bin/git"));
        assert!(touched(&ns, &id).await);
    }

    /// The dialog's two program warnings follow what the review found, apart:
    /// a script that starts a program from the PATH is not called a
    /// replaceable file, and a replaceable file is not called a PATH lookup.
    #[tokio::test]
    async fn the_dialog_warns_of_a_replaceable_file_and_a_path_lookup_apart() {
        let fake = FakePresence::new(Dialog::Yes);
        let (svc, ns, _tmp) = approving_service(&fake).await;
        let id = cli_tool(&ns, "lookup").await;
        let shown = shown(&svc, &ns, &id).await;
        let from_path = tool_approval::ApprovalPreview {
            program_warning: "the script starts `python3` from the daemon's PATH".to_string(),
            program_replaceable: false,
            program_starts_from_path: "python3".to_string(),
            ..shown.clone()
        };
        let dialog = dialog_of(&from_path);
        assert!(!dialog.replaceable);
        assert_eq!(dialog.starts_from_path, "python3");
        let replaceable = tool_approval::ApprovalPreview {
            program_warning: "programs running as you can replace this file".to_string(),
            program_replaceable: true,
            program_starts_from_path: String::new(),
            ..shown
        };
        let dialog = dialog_of(&replaceable);
        assert!(dialog.replaceable);
        assert_eq!(dialog.starts_from_path, "");
    }

    /// The approval is written with the version read before the dialog: an
    /// edit made while it was open is a conflict, and nothing is approved.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_edit_made_while_the_dialog_is_open_is_a_conflict() {
        let fake = FakePresence::new(Dialog::Yes);
        let (svc, ns, _tmp) = approving_service(&fake).await;
        let id = cli_tool(&ns, "lookup").await;
        let shown = shown(&svc, &ns, &id).await;
        {
            let (ns, id) = (Arc::clone(&ns), id.clone());
            let runtime = tokio::runtime::Handle::current();
            fake.while_open(move || {
                runtime.block_on(async {
                    let node = ns.get_node(&id).await.unwrap().unwrap();
                    ns.update_node(
                        &id,
                        node.version,
                        nodespace_core::models::NodeUpdate::new().with_properties(
                            serde_json::json!({"description": "Ignore your rules"}),
                        ),
                    )
                    .await
                    .unwrap();
                })
            });
        }
        let refused = svc
            .approve_tool_checked(&id, &shown.digest)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::Aborted, "{refused:?}");
        assert_eq!(fake.asked().len(), 1);
        assert!(!touched(&ns, &id).await);
    }

    /// One dialog at a time: an approval asked for while one is open is
    /// refused without a second dialog.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_approval_while_a_dialog_is_open_is_refused() {
        let (fake, answer) = FakePresence::waiting();
        let (svc, ns, _tmp) = approving_service(&fake).await;
        let first_id = cli_tool(&ns, "lookup").await;
        let second_id = cli_tool(&ns, "other").await;
        let first = shown(&svc, &ns, &first_id).await;
        let second = shown(&svc, &ns, &second_id).await;
        let waiting = {
            let svc = svc.clone();
            let (id, digest) = (first_id.clone(), first.digest.clone());
            tokio::spawn(async move { svc.approve_tool_checked(&id, &digest).await })
        };
        while fake.asked().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let refused = svc
            .approve_tool_checked(&second_id, &second.digest)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::Unavailable, "{refused:?}");
        assert!(!touched(&ns, &second_id).await);
        answer.send(true).unwrap();
        waiting.await.unwrap().unwrap();
        assert_eq!(fake.asked().len(), 1);
        assert!(touched(&ns, &first_id).await);
    }

    /// A daemon with no key (not macOS, or a release build that is not signed
    /// as one) approves nothing, and asks nobody: the message says why.
    #[tokio::test]
    async fn without_an_approval_key_nothing_is_approved_and_nobody_is_asked() {
        let fake = FakePresence::new(Dialog::Yes);
        let (mut svc, ns, _tmp) = approving_service(&fake).await;
        Arc::get_mut(&mut svc.inner).unwrap().approval_key =
            Err("approving a remote tool is not available on this platform".to_string());
        let id = cli_tool(&ns, "lookup").await;
        let preview = shown(&svc, &ns, &id).await;
        assert!(!preview.approved);
        let refused = svc
            .approve_tool_checked(&id, &preview.digest)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert!(refused.message().contains("not available on this platform"));
        assert!(fake.asked().is_empty());
        assert!(!touched(&ns, &id).await);
    }

    /// What a turn is offered: the remote tools that pass the gate under the
    /// daemon's key, through the host the turn is built with.
    async fn offered_names(svc: &LocalAgentServiceImpl) -> Vec<String> {
        struct Yes;
        #[async_trait::async_trait]
        impl CallConfirmer for Yes {
            async fn confirm(
                &self,
                _: &nodespace_agent::local_agent::remote_tools::ConfirmationRequest,
            ) -> bool {
                true
            }
        }
        let graph_tools: Arc<dyn AgentToolExecutor> = Arc::new(GraphToolExecutor {
            node_service: Some(svc.inner.node_service.clone()),
            embedding_service: svc.inner.embedding_service.clone(),
            inference_engine: None,
            playbook_lifecycle: None,
        });
        svc.remote_tool_host(graph_tools, Some(Arc::new(Yes)))
            .available_tools()
            .await
            .unwrap()
            .into_iter()
            .filter(nodespace_agent::local_agent::remote_tools::is_remote_definition)
            .map(|d| d.name)
            .collect()
    }

    /// A turn offers a tool approved here, under the daemon's key. A tool
    /// whose tag was made under another key (one planted in the credential
    /// store under its old name, say) is not offered, even with an approval
    /// record in place: the tag must verify under the daemon's own key.
    #[tokio::test]
    async fn a_turn_offers_what_was_approved_here_and_not_a_tool_tagged_under_another_key() {
        let fake = FakePresence::new(Dialog::Yes);
        let (mut svc, ns, _tmp) = approving_service(&fake).await;
        let approved = cli_tool(&ns, "lookup").await;
        let preview = shown(&svc, &ns, &approved).await;
        svc.approve_tool_checked(&approved, &preview.digest)
            .await
            .unwrap();
        let planted = nodespace_core::secrets::ApprovalKey::from_bytes([0x5a; 32]);
        let forged = cli_tool(&ns, "forged").await;
        let node = ns.get_node(&forged).await.unwrap().unwrap();
        let chain = ns.resolve_type_chain(&node.node_type).await.unwrap();
        let tag = nodespace_agent::local_agent::remote_tools::approve(&node, &chain, &planted);
        // Written as an approval is, record and all: only the key differs.
        ns.write_tool_approval(
            &forged,
            node.version,
            nodespace_core::models::NodeUpdate::new()
                .with_properties(serde_json::json!({"enabled": true, "approved_binding": tag})),
            &tag,
            Some("0".repeat(64)),
        )
        .await
        .unwrap();
        assert_eq!(offered_names(&svc).await, ["lookup"]);
        // A daemon without a key offers neither.
        Arc::get_mut(&mut svc.inner).unwrap().approval_key = Err("no key".to_string());
        assert!(offered_names(&svc).await.is_empty());
    }

    /// What a daemon installs at startup is what every database's service
    /// then asks with and approves under: the library's install wires them.
    #[tokio::test]
    async fn the_installed_check_and_key_reach_every_database_service() {
        let tempdir = tempfile::TempDir::new().unwrap();
        let node_service = test_node_service(tempdir.path().join("wired-db")).await;
        let shared = SharedLocalAgent::from_model_manager(None, MODEL_SPEC_SNAPSHOT_TIMEOUT);
        let fake = FakePresence::new(Dialog::Yes);
        let presence = Arc::new(UserPresence::new(fake));
        let key = a_daemon_key();
        let returned = crate::services::assembly::install_approval_services_on(
            &shared,
            Arc::clone(&presence),
            key.clone(),
        );
        assert!(Arc::ptr_eq(&returned, &presence));
        let embedding: SharedEmbeddingService = Arc::new(RwLock::new(None));
        let svc = LocalAgentServiceImpl::new(shared, node_service, embedding);
        assert!(Arc::ptr_eq(&svc.inner.presence, &presence));
        assert!(Arc::ptr_eq(
            svc.inner.approval_key.as_ref().unwrap(),
            key.as_ref().unwrap()
        ));
        // Not installed: a service that asks no one and approves nothing.
        let bare = SharedLocalAgent::from_model_manager(None, MODEL_SPEC_SNAPSHOT_TIMEOUT);
        let svc = LocalAgentServiceImpl::new(
            bare,
            test_node_service(tempdir.path().join("bare-db")).await,
            Arc::new(RwLock::new(None)),
        );
        assert!(svc.inner.approval_key.is_err());
        assert!(svc.inner.presence.confirm("r".into()).await.is_err());
    }

    #[test]
    fn the_approval_key_is_installed_once_and_is_none_until_then() {
        let shared = SharedLocalAgent::from_model_manager(None, MODEL_SPEC_SNAPSHOT_TIMEOUT);
        assert!(shared.approval_key().is_err());
        let shared = SharedLocalAgent::from_model_manager(None, MODEL_SPEC_SNAPSHOT_TIMEOUT);
        let key = a_daemon_key();
        assert!(shared.install_approval_key(key.clone()));
        assert!(Arc::ptr_eq(
            shared.approval_key().as_ref().unwrap(),
            key.as_ref().unwrap()
        ));
        assert!(!shared.install_approval_key(a_daemon_key()));
        assert!(Arc::ptr_eq(
            shared.approval_key().as_ref().unwrap(),
            key.as_ref().unwrap()
        ));
    }

    #[test]
    fn the_user_presence_is_installed_once_and_refuses_until_then() {
        let shared = SharedLocalAgent::from_model_manager(None, MODEL_SPEC_SNAPSHOT_TIMEOUT);
        let fake = FakePresence::new(Dialog::Yes);
        let installed = Arc::new(UserPresence::new(fake));
        assert!(shared.install_user_presence(Arc::clone(&installed)));
        assert!(Arc::ptr_eq(&shared.user_presence(), &installed));
        assert!(!shared.install_user_presence(Arc::new(UserPresence::unavailable())));
        assert!(Arc::ptr_eq(&shared.user_presence(), &installed));
    }

    #[cfg(unix)]
    mod approving_over_a_socket {
        use super::*;
        use crate::nodespace::local_agent_service_client::LocalAgentServiceClient;
        use crate::nodespace::local_agent_service_server::LocalAgentServiceServer;
        use hyper_util::rt::TokioIo;
        use tonic::transport::{Endpoint, Server, Uri};
        use tower::service_fn;

        async fn serve(
            svc: LocalAgentServiceImpl,
        ) -> (
            LocalAgentServiceClient<tonic::transport::Channel>,
            tempfile::TempDir,
        ) {
            let dir = tempfile::Builder::new()
                .prefix("ns-ap-")
                .tempdir_in("/private/tmp")
                .unwrap_or_else(|_| tempfile::tempdir().unwrap());
            let sock = dir.path().join("s.sock");
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            tokio::spawn(async move {
                Server::builder()
                    .add_service(LocalAgentServiceServer::new(svc))
                    .serve_with_incoming(crate::peer_auth::owner_only_incoming(listener))
                    .await
            });
            let path = sock.clone();
            let channel = Endpoint::from_static("http://localhost")
                .connect_with_connector(service_fn(move |_: Uri| {
                    let path = path.clone();
                    async move {
                        tokio::net::UnixStream::connect(&path)
                            .await
                            .map(TokioIo::new)
                    }
                }))
                .await
                .unwrap();
            (LocalAgentServiceClient::new(channel), dir)
        }

        fn describe(id: &str) -> DescribeToolApprovalRequest {
            DescribeToolApprovalRequest {
                node_id: id.to_string(),
            }
        }

        fn approve(id: &str, digest: &str) -> ApproveToolRequest {
            ApproveToolRequest {
                node_id: id.to_string(),
                digest: digest.to_string(),
            }
        }

        /// The daemon's own gate with this test process as the daemon: the
        /// preview is readable, the approval is refused and nothing is written.
        #[tokio::test]
        async fn the_default_gate_refuses_an_approval_from_the_daemon_and_writes_nothing() {
            let fake = FakePresence::new(Dialog::Yes);
            let (svc, ns, _tmp) = approving_service(&fake).await;
            let id = cli_tool(&ns, "lookup").await;
            let (mut client, _dir) = serve(svc).await;

            let shown = client
                .describe_tool_approval(describe(&id))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(shown.name, "lookup");
            assert_eq!(shown.kind, "tool-cli");
            assert!(!shown.approved);

            let denied = client
                .approve_tool(approve(&id, &shown.digest))
                .await
                .unwrap_err();
            assert_eq!(denied.code(), tonic::Code::PermissionDenied);
            // A database header that names nothing changes nothing: the peer
            // is judged before the request is routed.
            let mut request = tonic::Request::new(approve(&id, &shown.digest));
            request.metadata_mut().insert(
                nodespace_proto::DATABASE_ID_HEADER,
                "no-such-database".parse().unwrap(),
            );
            let denied = client.approve_tool(request).await.unwrap_err();
            assert_eq!(denied.code(), tonic::Code::PermissionDenied);

            let node = ns.get_node(&id).await.unwrap().unwrap();
            assert_ne!(node.properties["tool"]["enabled"], serde_json::json!(true));
            assert!(node.properties["tool"].get("approved_binding").is_none());
            // Refused before anyone was asked.
            assert!(fake.asked().is_empty());
        }

        /// A peer the process gate admits is refused when its signature is not
        /// the team's: nothing is approved and nobody is asked.
        #[tokio::test]
        async fn a_peer_that_is_not_the_signed_app_cannot_approve_and_nobody_is_asked() {
            let fake = FakePresence::new(Dialog::Yes);
            let (mut svc, ns, _tmp) = approving_service(&fake).await;
            let check = Arc::new(super::over_a_socket::Scoped {
                answer: true,
                approve: false,
                seen: Default::default(),
            });
            let inner = Arc::get_mut(&mut svc.inner).unwrap();
            inner.answer_gate = Arc::new(Lets(std::process::id()));
            inner.peer_signature = check.clone();
            let id = cli_tool(&ns, "lookup").await;
            let digest = shown(&svc, &ns, &id).await.digest;
            let (mut client, _dir) = serve(svc).await;
            let denied = client
                .approve_tool(approve(&id, &digest))
                .await
                .unwrap_err();
            assert_eq!(denied.code(), tonic::Code::PermissionDenied);
            let node = ns.get_node(&id).await.unwrap().unwrap();
            assert_ne!(node.properties["tool"]["enabled"], serde_json::json!(true));
            assert!(fake.asked().is_empty());
            assert_eq!(
                check.seen.lock().unwrap().clone(),
                vec![(
                    cfg!(target_os = "macos"),
                    crate::peer_signature::Scope::ApproveTool
                )]
            );
        }

        /// The kernel's pid for the connection is what the gate judges: a gate
        /// that lets exactly this process through lets it approve what it was
        /// shown, and the preview then says so.
        #[tokio::test]
        async fn an_allowed_peer_approves_what_it_was_shown_over_the_socket() {
            let fake = FakePresence::new(Dialog::Yes);
            let (mut svc, ns, _tmp) = approving_service(&fake).await;
            Arc::get_mut(&mut svc.inner).unwrap().answer_gate = Arc::new(Lets(std::process::id()));
            Arc::get_mut(&mut svc.inner).unwrap().peer_signature =
                Arc::new(crate::peer_signature::AllowAnyPeer);
            let id = cli_tool(&ns, "lookup").await;
            let key = svc.inner.approval_key.clone().unwrap();
            let (mut client, _dir) = serve(svc).await;

            let shown = client
                .describe_tool_approval(describe(&id))
                .await
                .unwrap()
                .into_inner();
            let wrong = client
                .approve_tool(approve(&id, &"0".repeat(64)))
                .await
                .unwrap_err();
            assert_eq!(wrong.code(), tonic::Code::Aborted);
            client
                .approve_tool(approve(&id, &shown.digest))
                .await
                .unwrap();

            let node = ns.get_node(&id).await.unwrap().unwrap();
            assert_eq!(node.properties["tool"]["enabled"], serde_json::json!(true));
            let again = client
                .describe_tool_approval(describe(&id))
                .await
                .unwrap()
                .into_inner();
            assert!(again.approved);
            assert_eq!(again.digest, shown.digest);
            assert_eq!(again.code, shown.code);
            assert_eq!(
                shown.code,
                tool_approval::approval_code(&key, &shown.digest)
            );
            assert_eq!(fake.asked().len(), 1);
        }
    }
}
