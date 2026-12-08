//! gRPC client that connects to the external `nodespaced` daemon over a Unix
//! Domain Socket.
//!
//! Socket path resolution order:
//!   1. `NODESPACED_SOCKET` environment variable
//!   2. Build-flavour-scoped default (see daemon_setup::daemon_socket_relative)
//!
//! The `GrpcClient` is registered as Tauri managed state once and cloned
//! cheaply per command (tonic `Channel` is an `Arc` internally).

use std::sync::Arc;
use std::time::Duration;

use nodespace_proto::nodespace::GetNodeRequest;
use nodespace_proto::{
    with_message_limits, AgentSessionServiceClient, DatabaseServiceClient, EmbeddingsServiceClient,
    ImportServiceClient, LocalAgentServiceClient, NodeServiceClient, CLIENT_ID_HEADER,
    DATABASE_ID_HEADER,
};
use tokio::sync::{watch, RwLock};
use tonic::metadata::{Ascii, MetadataValue};
use tonic::service::interceptor::InterceptedService;
use tonic::service::Interceptor;
use tonic::transport::Channel;

use super::startup_hold::{StartupHold, StartupHoldState, STARTUP_HOLD_LIMIT};

/// Stamps the ADR-053 `x-ns-database-id` routing header and the ADR-026 C5
/// extension's `x-ns-client-id` identity header on every outgoing request.
///
/// Concrete (not a closure) so the intercepted client types stay nameable and
/// aliasable — see [`NodeClient`] and friends. `database_id: None` stamps
/// nothing, letting the daemon fall back to its default database; the variant
/// is applied uniformly so a routed client's type is the same whether or not a
/// database is currently selected. Same-named struct as the CLI's interceptor
/// (`packages/cli/src/lib.rs`) but an independent implementation in a
/// different crate — the CLI's copy deliberately does not stamp
/// `x-ns-client-id`; see its doc comment for why.
///
/// The client id is generated once per `GrpcClient` (i.e. once per app
/// process/window) in [`GrpcClient::from_channel`] and carried through every
/// interceptor rebuild (database switches rebuild the routed clients but must
/// keep the SAME client id, or the daemon would stop recognizing this window's
/// own writes on echo suppression after every switch). Stamping it lets the
/// daemon scope this connection's writes via `NodeService::with_client()` and
/// drop their echo on this connection's own `WatchNodes` stream (see
/// `watcher.rs`).
///
/// [`without_client_id`](Self::without_client_id) derives the variant that
/// stamps only the routing header — see [`GrpcClient::client`] for why that is
/// the default for writes.
#[derive(Clone)]
pub struct DatabaseIdInterceptor {
    // Some(id) → stamp header on every request; None → stamp nothing (daemon
    // uses its default database).
    database_id: Option<MetadataValue<Ascii>>,
    // Some(id) → stamp `x-ns-client-id`, so the daemon suppresses this
    // request's write echoes on the same client's watch stream; None → the
    // writes echo back like any other client's.
    client_id: Option<MetadataValue<Ascii>>,
}

impl DatabaseIdInterceptor {
    /// No routing header — the daemon serves its default database. Still
    /// stamps `client_id` so writes made before any database is selected are
    /// still attributable.
    pub fn none(client_id: MetadataValue<Ascii>) -> Self {
        Self {
            database_id: None,
            client_id: Some(client_id),
        }
    }

    /// Stamp `x-ns-database-id: <id>` on every request when `id` is `Some`,
    /// and `x-ns-client-id: <client_id>` unconditionally.
    /// `id` must be an already resolved registry identifier (ULID); the daemon
    /// resolves the header as an id only, never a name. An id that is not a
    /// valid gRPC header value falls back to no routing (default database)
    /// rather than poisoning every subsequent request.
    pub fn for_id(id: Option<&str>, client_id: MetadataValue<Ascii>) -> Self {
        let database_id = id.and_then(|id| match MetadataValue::try_from(id) {
            Ok(value) => Some(value),
            Err(_) => {
                // A resolved ULID is always valid ASCII, so this should be
                // unreachable — but log it rather than silently serving the
                // default database, which would be a hard-to-spot wrong-database
                // fallback.
                tracing::warn!(
                    "database id {id:?} is not a valid routing header; \
                     falling back to the default database"
                );
                None
            }
        });
        Self {
            database_id,
            client_id: Some(client_id),
        }
    }

    /// The same routing, without the `x-ns-client-id` header: writes made
    /// through it are not attributed to this window, so the daemon delivers
    /// their events on this window's own `WatchNodes` stream too.
    pub fn without_client_id(&self) -> Self {
        Self {
            database_id: self.database_id.clone(),
            client_id: None,
        }
    }
}

impl Interceptor for DatabaseIdInterceptor {
    fn call(&mut self, mut req: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
        if let Some(id) = &self.database_id {
            req.metadata_mut().insert(DATABASE_ID_HEADER, id.clone());
        }
        if let Some(id) = &self.client_id {
            req.metadata_mut().insert(CLIENT_ID_HEADER, id.clone());
        }
        Ok(req)
    }
}

/// Generate a fresh client id for this `GrpcClient` (one per app
/// process/window, per ADR-026's C5 extension). A UUID is always valid ASCII, so this
/// cannot fail in practice.
fn generate_client_id() -> MetadataValue<Ascii> {
    MetadataValue::try_from(uuid::Uuid::new_v4().to_string())
        .expect("uuid v4 string is always a valid ascii metadata value")
}

/// A channel wrapped so every request carries the database routing header.
pub type Intercepted = InterceptedService<Channel, DatabaseIdInterceptor>;
/// `NodeService` client bound to the active database (ADR-053).
pub type NodeClient = NodeServiceClient<Intercepted>;
/// `ImportService` client bound to the active database.
pub type ImportClient = ImportServiceClient<Intercepted>;
/// `EmbeddingsService` client bound to the active database.
pub type EmbeddingsClient = EmbeddingsServiceClient<Intercepted>;
/// `AgentSessionService` client bound to the active database.
pub type AgentSessionClient = AgentSessionServiceClient<Intercepted>;
/// `LocalAgentService` client bound to the active database (ADR-053).
pub type LocalAgentClient = LocalAgentServiceClient<Intercepted>;

struct GrpcClientInner {
    // Routed data-plane clients — rebuilt with a fresh interceptor whenever the
    // active database changes so their requests carry the routing header. The
    // daemon routes node/import/embeddings/agent_session/local_agent by
    // `x-ns-database-id`.
    //
    // `node` omits the client id, `node_echo_suppressed` stamps it — see
    // `GrpcClient::client` / `GrpcClient::echo_suppressed_client`.
    node: NodeClient,
    node_echo_suppressed: NodeClient,
    import: ImportClient,
    embeddings: EmbeddingsClient,
    agent_session: AgentSessionClient,
    local_agent: LocalAgentClient,
    // Unrouted client — registry-global (database_service); it never carries
    // the routing header.
    database_service: DatabaseServiceClient<Channel>,
    /// The desktop-local "which database am I viewing" selection. `None` = the
    /// daemon's default database. Distinct from the daemon-wide default set via
    /// `DatabaseService::SetDefault`.
    active_database_id: Option<String>,
    /// This process/window's stable identity (ADR-026's C5 extension), generated once in
    /// [`GrpcClient::from_channel`] and re-stamped by every interceptor rebuild
    /// in [`GrpcClient::set_active_database`] — it must never change for the
    /// lifetime of this `GrpcClient`, or the daemon would stop recognizing this
    /// window's own writes on its `WatchNodes` echo-suppression check after a
    /// database switch.
    client_id: MetadataValue<Ascii>,
    /// Underlying transport channel — held so extension services can ride the
    /// same h2 connection via `GrpcClient::channel()`. One channel, multiple
    /// service surfaces. Opening a parallel channel to the same socket failed
    /// with "Service was not ready: transport error" after a stream was
    /// dropped.
    channel: Channel,
}

/// How long [`GrpcClient::data_plane_round_trip`] callers wait for the daemon
/// to answer before treating the channel as wedged or the daemon as silent.
pub const DATA_PLANE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// The node id [`GrpcClient::data_plane_round_trip`] asks for. No node has it,
/// so a healthy daemon answers `NotFound`.
const DATA_PLANE_PROBE_NODE_ID: &str = "__ns_channel_probe__";

/// The outcome of one [`GrpcClient::data_plane_round_trip`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataPlaneRoundTrip {
    /// The daemon answered: a response, or `NotFound`, which is what a healthy
    /// daemon returns for the probe's node id.
    Answered,
    /// The call completed with any other status: a transport failure while
    /// nothing serves the socket, or an error on the daemon's side.
    Failed(tonic::Code),
    /// Nothing completed within the timeout: a wedged channel, or a daemon
    /// that accepts the connection but does not answer.
    TimedOut,
}

/// Managed Tauri state wrapping the gRPC clients connected to `nodespaced`.
///
/// `Channel` is cheap to clone (it is an `Arc` internally). Commands clone
/// clients per call since tonic's generated methods take `&mut self`.
#[derive(Clone)]
pub struct GrpcClient {
    inner: Arc<RwLock<GrpcClientInner>>,
    /// Bumped by [`set_active_database`] on every switch so the node-event
    /// watcher can re-open its `WatchNodes` stream against the newly-active
    /// database. `watch::Sender` is not `Clone`, hence the `Arc`.
    db_generation: Arc<watch::Sender<u64>>,
    /// What the channel's connector waits on before it dials the socket. The
    /// app's own client holds until a start attempt finds this app's daemon
    /// answering; every other client is built released.
    hold: StartupHold,
}

impl GrpcClient {
    /// Connect to the `nodespaced` daemon over a Unix Domain Socket and return
    /// a fully-initialised client bundle.
    ///
    /// Returns an error if the socket cannot be reached. The Tauri app should
    /// treat this as a fatal startup error (daemon not running).
    #[cfg(unix)]
    pub async fn connect() -> Result<Self, GrpcClientError> {
        let sock = resolve_socket_path();
        tracing::info!(socket = %sock.display(), "Connecting to nodespaced");

        let channel = uds_channel(&sock).await.map_err(GrpcClientError::Connect)?;

        tracing::info!(socket = %sock.display(), "Connected to nodespaced");

        Ok(Self::from_channel(channel, StartupHold::released()))
    }

    /// Connect to the `nodespaced` daemon over a Named Pipe and return
    /// a fully-initialised client bundle.
    #[cfg(windows)]
    pub async fn connect() -> Result<Self, GrpcClientError> {
        let pipe = resolve_pipe_name();
        tracing::info!(pipe = %pipe, "Connecting to nodespaced (Named Pipe)");
        let channel = pipe_channel(&pipe)
            .await
            .map_err(GrpcClientError::Connect)?;
        tracing::info!(pipe = %pipe, "Connected to nodespaced");
        Ok(Self::from_channel(channel, StartupHold::released()))
    }

    /// Wrap an established (or lazy) channel in the full service-client bundle.
    /// Shared by [`connect`] and [`connect_lazy`] so the set of service clients
    /// stays in sync as new services are added. `Channel` is platform-agnostic.
    /// `hold` must be the one the channel's connector waits on.
    fn from_channel(channel: Channel, hold: StartupHold) -> Self {
        // One stable id for this GrpcClient's whole lifetime (ADR-026's C5 extension) —
        // generated once here, never regenerated on a database switch.
        let client_id = generate_client_id();
        // No database selected initially → the routed clients carry an empty
        // interceptor and requests fall back to the daemon's default database,
        // exactly as before ADR-053 client routing existed. The client-id
        // header is still stamped.
        let interceptor = DatabaseIdInterceptor::none(client_id.clone());
        let inner = GrpcClientInner {
            node: with_message_limits!(NodeServiceClient::with_interceptor(
                channel.clone(),
                interceptor.without_client_id()
            )),
            node_echo_suppressed: with_message_limits!(NodeServiceClient::with_interceptor(
                channel.clone(),
                interceptor.clone()
            )),
            import: with_message_limits!(ImportServiceClient::with_interceptor(
                channel.clone(),
                interceptor.clone()
            )),
            embeddings: with_message_limits!(EmbeddingsServiceClient::with_interceptor(
                channel.clone(),
                interceptor.clone(),
            )),
            agent_session: with_message_limits!(AgentSessionServiceClient::with_interceptor(
                channel.clone(),
                interceptor.clone(),
            )),
            local_agent: with_message_limits!(LocalAgentServiceClient::with_interceptor(
                channel.clone(),
                interceptor
            )),
            database_service: with_message_limits!(DatabaseServiceClient::new(channel.clone())),
            active_database_id: None,
            client_id,
            channel,
        };
        let (db_generation, _) = watch::channel(0u64);
        Self {
            inner: Arc::new(RwLock::new(inner)),
            db_generation: Arc::new(db_generation),
            hold,
        }
    }

    /// Build a client over a LAZY UDS channel — it connects on the first RPC
    /// rather than now, so this returns synchronously and can be `.manage()`'d at
    /// app setup BEFORE the daemon socket is reachable. This removes the startup
    /// race where the frontend invoked a command (e.g. `get_children_tree`) before
    /// the async `connect()` had run, getting a fatal "state not managed for field
    /// `client`" that closed the view. With a lazy client managed up front, an
    /// early call instead waits / yields a retryable transport error.
    #[cfg(any(unix, windows))]
    pub fn connect_lazy() -> Self {
        Self::lazy_at(&resolve_socket_path(), StartupHold::released())
    }

    /// [`connect_lazy`](Self::connect_lazy), with the channel held until
    /// [`release_startup_hold`](Self::release_startup_hold): its connector
    /// does not dial the socket before then, so no call on the channel reaches
    /// any daemon. Calls made meanwhile wait, and fail with `UNAVAILABLE` only
    /// once [`STARTUP_HOLD_LIMIT`] has passed without a release. This is the
    /// app's own client, held until a start attempt has found this app's
    /// daemon answering on the socket (ADR-084 §4.3).
    ///
    /// The hold covers the calls made through this client and its channel,
    /// and nothing else that dials the socket.
    #[cfg(any(unix, windows))]
    pub(crate) fn connect_lazy_held() -> Self {
        Self::lazy_at(
            &resolve_socket_path(),
            StartupHold::holding(STARTUP_HOLD_LIMIT),
        )
    }

    /// A lazy client dialing `endpoint` (a socket path, or a pipe name on
    /// Windows) once `hold` is released.
    #[cfg(any(unix, windows))]
    pub(crate) fn lazy_at(endpoint: &std::path::Path, hold: StartupHold) -> Self {
        tracing::info!(
            endpoint = %endpoint.display(),
            held = hold.state() != StartupHoldState::Released,
            "gRPC client (lazy) — connects on first use"
        );
        let channel = channel_lazy(endpoint, hold.clone());
        Self::from_channel(channel, hold)
    }

    /// Ends the startup hold: calls waiting on the channel go out, and later
    /// ones dial at once. Called by a start attempt that found this app's
    /// daemon answering on the socket, or nothing answering at all
    /// ([`crate::daemon_setup::start_attempt`]). Crate-only, so an extension
    /// holding this client cannot open the channel early.
    pub(crate) fn release_startup_hold(&self) {
        self.hold.release();
    }

    /// Where the startup hold on this client's channel stands.
    pub(crate) fn startup_hold(&self) -> StartupHoldState {
        self.hold.state()
    }

    /// Borrow a clone of the routed `NodeService` client (carries the active
    /// database's `x-ns-database-id` header).
    ///
    /// Does NOT stamp `x-ns-client-id`, so the events of any write made
    /// through it come back to this window's own `WatchNodes` stream and reach
    /// the frontend store via the watcher. That is the right default: a write
    /// the frontend store did not apply itself (onboarding identity, a
    /// playbook install, a merge, a collection edit, ...) is otherwise
    /// invisible to this window until a restart. Use
    /// [`echo_suppressed_client`](Self::echo_suppressed_client) only for a
    /// write the store has already applied optimistically.
    pub async fn client(&self) -> NodeClient {
        self.inner.read().await.node.clone()
    }

    /// Borrow a clone of the routed `NodeService` client that also stamps this
    /// window's `x-ns-client-id` (ADR-026's C5 extension). The daemon then
    /// drops the echo of every write made through it from this window's own
    /// `WatchNodes` stream.
    ///
    /// Only for writes the frontend store has already applied optimistically —
    /// a late echo of those could overwrite newer local state — and for the
    /// watcher's own `WatchNodes` subscription, which must carry the same id
    /// for the daemon to recognize whose echoes to drop. A write through this
    /// client that the store did not apply never reaches the UI.
    pub async fn echo_suppressed_client(&self) -> NodeClient {
        self.inner.read().await.node_echo_suppressed.clone()
    }

    /// Borrow a clone of the routed `ImportService` client, paired with the
    /// database id its routing header names (`None` = the daemon's default).
    /// Both are read under one lock so a concurrent database switch can never
    /// pair a client with another database's id — the import commands route
    /// their progress events by this id.
    pub async fn import_client(&self) -> (ImportClient, Option<String>) {
        let inner = self.inner.read().await;
        (inner.import.clone(), inner.active_database_id.clone())
    }

    /// Borrow a clone of the routed `EmbeddingsService` client.
    ///
    /// Embeddings are always available in the daemon (unlike the old in-process
    /// optional configuration), so this returns the client directly.
    pub async fn embeddings_client(&self) -> EmbeddingsClient {
        self.inner.read().await.embeddings.clone()
    }

    /// Borrow a clone of the routed `AgentSessionService` client.
    pub async fn agent_session_client(&self) -> AgentSessionClient {
        self.inner.read().await.agent_session.clone()
    }

    /// Borrow a clone of the routed `LocalAgentService` client (carries the
    /// active database header).
    ///
    /// The loaded inference model itself is daemon-global, but a chat turn is
    /// not: the turn's cancellation token, its live token stream, and its
    /// busy/idle status all belong to the database whose ai-chat node is being
    /// generated into. Without the header those calls reach whichever database
    /// the daemon happened to boot with, so on any other database cancelling
    /// silently does nothing, no tokens ever arrive, and status reports the
    /// wrong database's activity.
    pub async fn local_agent_client(&self) -> LocalAgentClient {
        self.inner.read().await.local_agent.clone()
    }

    /// Borrow a clone of the `DatabaseServiceClient`. The registry is global to
    /// the daemon and is never routed by database.
    pub async fn database_service_client(&self) -> DatabaseServiceClient<Channel> {
        self.inner.read().await.database_service.clone()
    }

    /// Select which local database the routed data-plane clients target
    /// (ADR-053). `Some(id)` stamps `x-ns-database-id: <id>` on every
    /// node/import/embeddings/agent_session/local_agent request; `None` clears
    /// the header so requests route to the daemon's default database.
    ///
    /// Only the routed clients are rebuilt — over the SAME channel, so no
    /// reconnection happens. `database_service` stays unrouted. Bumps
    /// a generation counter so the node-event watcher re-opens its `WatchNodes`
    /// stream against the newly-active database.
    pub async fn set_active_database(&self, id: Option<String>) {
        {
            let mut inner = self.inner.write().await;
            if inner.active_database_id == id {
                return;
            }
            let interceptor = DatabaseIdInterceptor::for_id(id.as_deref(), inner.client_id.clone());
            let channel = inner.channel.clone();
            inner.node = with_message_limits!(NodeServiceClient::with_interceptor(
                channel.clone(),
                interceptor.without_client_id()
            ));
            inner.node_echo_suppressed = with_message_limits!(NodeServiceClient::with_interceptor(
                channel.clone(),
                interceptor.clone()
            ));
            inner.import = with_message_limits!(ImportServiceClient::with_interceptor(
                channel.clone(),
                interceptor.clone()
            ));
            inner.embeddings = with_message_limits!(EmbeddingsServiceClient::with_interceptor(
                channel.clone(),
                interceptor.clone()
            ));
            inner.agent_session = with_message_limits!(
                AgentSessionServiceClient::with_interceptor(channel.clone(), interceptor.clone())
            );
            inner.local_agent = with_message_limits!(LocalAgentServiceClient::with_interceptor(
                channel,
                interceptor
            ));
            inner.active_database_id = id;
        }
        // Signal the watcher (outside the lock) to re-subscribe to the new
        // database's event stream.
        self.db_generation.send_modify(|g| *g = g.wrapping_add(1));
    }

    /// The database the routed clients target, or `None` for the daemon's
    /// default database.
    pub async fn active_database_id(&self) -> Option<String> {
        self.inner.read().await.active_database_id.clone()
    }

    /// Subscribe to active-database switches. The value is an opaque generation
    /// counter bumped on every [`set_active_database`]; the node-event watcher
    /// awaits changes to re-open its `WatchNodes` stream against the new
    /// database.
    pub fn subscribe_active_database(&self) -> watch::Receiver<u64> {
        self.db_generation.subscribe()
    }

    /// Clone of the underlying `tonic::transport::Channel`, for extension
    /// services to ride the same h2 connection (one channel, multiple service
    /// surfaces).
    ///
    /// A clone handed out before [`GrpcClient::reconnect`] still points at the
    /// old connection, so a caller that caches one registers
    /// `AppExtensions::on_channel_rebuilt` to take the new channel.
    pub async fn channel(&self) -> Channel {
        self.inner.read().await.channel.clone()
    }

    /// Send one lightweight data-plane RPC on the shared channel and report
    /// whether the daemon answered within `timeout`.
    ///
    /// A connectable socket only proves something accepts connections; this
    /// proves gRPC answers. The RPC is a `GetNode` for an id no node has, so it
    /// reads nothing and a healthy daemon answers `NotFound`.
    pub async fn data_plane_round_trip(&self, timeout: Duration) -> DataPlaneRoundTrip {
        let mut client = self.client().await;
        let request = tonic::Request::new(GetNodeRequest {
            node_id: DATA_PLANE_PROBE_NODE_ID.to_string(),
        });
        match tokio::time::timeout(timeout, client.get_node(request)).await {
            Ok(Ok(_)) => DataPlaneRoundTrip::Answered,
            Ok(Err(status)) if status.code() == tonic::Code::NotFound => {
                DataPlaneRoundTrip::Answered
            }
            Ok(Err(status)) => DataPlaneRoundTrip::Failed(status.code()),
            Err(_) => DataPlaneRoundTrip::TimedOut,
        }
    }

    /// Rebuild the underlying lazy channel and every service client from
    /// scratch, preserving the active-database routing — what a full app
    /// restart does, but in place.
    ///
    /// Recovers a **wedged** h2 connection: the daemon can be healthy (it
    /// answers a freshly-dialed client) while this long-lived channel is stuck,
    /// so `get_node`/writes and the WatchNodes stream hang indefinitely (the
    /// lazy channel has no client-side timeout). A stream churn during a heavy
    /// sync can put the single shared connection into that state. Replacing the
    /// channel gives every surface a clean connection on its next call; bumping
    /// `db_generation` makes the node-event watcher re-open its stream on it.
    ///
    /// `probe_and_recover_channel` runs the channel-rebuilt hooks after it.
    #[cfg(unix)]
    pub async fn reconnect(&self) {
        let sock = resolve_socket_path();
        let channel = uds_channel_lazy(&sock, self.hold.clone());
        self.swap_channel(channel).await;
        tracing::info!(socket = %sock.display(), "gRPC client: channel rebuilt (reconnect)");
    }

    /// Named-pipe variant of [`reconnect`].
    #[cfg(windows)]
    pub async fn reconnect(&self) {
        let pipe = resolve_pipe_name();
        let channel = pipe_channel_lazy(&pipe, self.hold.clone());
        self.swap_channel(channel).await;
        tracing::info!(pipe = %pipe, "gRPC client: channel rebuilt (reconnect)");
    }

    /// Replace the channel behind every service client, keeping the current
    /// `x-ns-database-id` routing, then signal the watcher to re-subscribe.
    async fn swap_channel(&self, channel: Channel) {
        {
            let mut inner = self.inner.write().await;
            // Preserve this window's client id across the rebuild — the daemon
            // scopes echo suppression by it, so a fresh id would make our own
            // writes re-appear as remote changes on the new WatchNodes stream.
            let interceptor = DatabaseIdInterceptor::for_id(
                inner.active_database_id.as_deref(),
                inner.client_id.clone(),
            );
            inner.node = with_message_limits!(NodeServiceClient::with_interceptor(
                channel.clone(),
                interceptor.without_client_id()
            ));
            inner.node_echo_suppressed = with_message_limits!(NodeServiceClient::with_interceptor(
                channel.clone(),
                interceptor.clone()
            ));
            inner.import = with_message_limits!(ImportServiceClient::with_interceptor(
                channel.clone(),
                interceptor.clone()
            ));
            inner.embeddings = with_message_limits!(EmbeddingsServiceClient::with_interceptor(
                channel.clone(),
                interceptor.clone()
            ));
            inner.agent_session = with_message_limits!(
                AgentSessionServiceClient::with_interceptor(channel.clone(), interceptor.clone())
            );
            inner.local_agent = with_message_limits!(LocalAgentServiceClient::with_interceptor(
                channel.clone(),
                interceptor
            ));
            inner.database_service =
                with_message_limits!(DatabaseServiceClient::new(channel.clone()));
            inner.channel = channel;
        }
        self.db_generation.send_modify(|g| *g = g.wrapping_add(1));
    }
}

/// Resolve the daemon socket path.
///
/// Checks `NODESPACED_SOCKET` env var first, then falls back to the build-flavour-
/// scoped default from `daemon_setup::daemon_socket_relative()`. `pub(crate)` so
/// the daemon-reachability checks in `lib.rs` probe the SAME socket the client
/// actually dials — otherwise a `NODESPACED_SOCKET` override (two-window demo,
/// custom setups) makes them check the wrong path and falsely report "not running".
#[cfg(unix)]
pub(crate) fn resolve_socket_path() -> std::path::PathBuf {
    if let Ok(p) = std::env::var(nodespace_proto::socket::SOCKET_ENV_VAR) {
        return std::path::PathBuf::from(p);
    }
    default_socket_path()
}

/// The socket this build dials when `NODESPACED_SOCKET` is absent. Reads no
/// environment, so a test can compare it with another path without racing the
/// tests that set the variable.
#[cfg(unix)]
pub(crate) fn default_socket_path() -> std::path::PathBuf {
    default_socket_path_for(cfg!(debug_assertions))
}

/// The socket [`resolve_socket_path`] falls back to when `NODESPACED_SOCKET` is
/// absent, for an arbitrary build flavour rather than this binary's own.
///
/// Two things are deliberate here. It takes the flavour as a parameter because
/// a compiled app is only ever one flavour, so this is the only way an ordinary
/// `#[test]` can check that the app dials, for both flavours, the socket the
/// daemon binds. And it reads no environment at all: `cargo test` runs the whole
/// binary in one process on a thread pool, so a test of an env-reading resolver
/// races every other test that touches the same variable. Keeping the override
/// in the caller leaves this half deterministic and testable, and leaves the
/// override itself covered by a single test that owns the variable.
#[cfg(unix)]
pub(crate) fn default_socket_path_for(is_debug: bool) -> std::path::PathBuf {
    default_socket_path_in(
        &dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/tmp")),
        is_debug,
    )
}

/// The socket the app dials by default when its home directory is `home`.
///
/// The app places its socket under its own home (`HOME`) and never under
/// `NODESPACE_HOME`, which only moves a daemon's state. `pub` so an integration
/// test can ask where an app launched with a given home would dial, without
/// changing the process's own `HOME`.
#[cfg(unix)]
pub fn default_socket_path_in(home: &std::path::Path, is_debug: bool) -> std::path::PathBuf {
    home.join(nodespace_proto::socket::daemon_socket_relative(is_debug))
}

/// Resolve the Named Pipe name used on Windows.
///
/// Checks `NODESPACED_SOCKET` env var first (mirrors Unix override convention),
/// then falls back to `\\.\pipe\nodespace-daemon`.
#[cfg(windows)]
pub(crate) fn resolve_pipe_name() -> String {
    if let Ok(p) = std::env::var(nodespace_proto::socket::SOCKET_ENV_VAR) {
        return p;
    }
    nodespace_proto::socket::DAEMON_PIPE_NAME.to_string()
}

/// On Windows, return the pipe name as a `PathBuf` so callers that take a `Path`
/// (e.g. `check_daemon_socket`) work without platform-specific call sites.
#[cfg(windows)]
pub(crate) fn resolve_socket_path() -> std::path::PathBuf {
    std::path::PathBuf::from(resolve_pipe_name())
}

/// Build a tonic `Channel` connected over a Unix Domain Socket.
#[cfg(unix)]
async fn uds_channel(sock: &std::path::Path) -> Result<Channel, tonic::transport::Error> {
    use hyper_util::rt::TokioIo;
    use tokio::net::UnixStream;
    use tonic::transport::{Endpoint, Uri};
    use tower::service_fn;

    let sock = sock.to_path_buf();
    // The URI host is ignored for UDS — tonic needs a syntactically valid URI.
    Endpoint::from_static("http://localhost")
        .connect_with_connector(service_fn(move |_: Uri| {
            let sock = sock.clone();
            async move { UnixStream::connect(&sock).await.map(TokioIo::new) }
        }))
        .await
}

/// Lazy variant of [`uds_channel`] — builds the channel without connecting; the
/// first RPC establishes (and later re-establishes) the UDS connection, once
/// `hold` is released.
#[cfg(unix)]
fn uds_channel_lazy(sock: &std::path::Path, hold: StartupHold) -> Channel {
    use hyper_util::rt::TokioIo;
    use tokio::net::UnixStream;
    use tonic::transport::{Endpoint, Uri};
    use tower::service_fn;

    let sock = sock.to_path_buf();
    Endpoint::from_static("http://localhost").connect_with_connector_lazy(service_fn(
        move |_: Uri| {
            let sock = sock.clone();
            let hold = hold.clone();
            async move {
                hold.wait().await?;
                UnixStream::connect(&sock).await.map(TokioIo::new)
            }
        },
    ))
}

#[cfg(unix)]
fn channel_lazy(endpoint: &std::path::Path, hold: StartupHold) -> Channel {
    uds_channel_lazy(endpoint, hold)
}

#[cfg(windows)]
fn channel_lazy(endpoint: &std::path::Path, hold: StartupHold) -> Channel {
    pipe_channel_lazy(&endpoint.to_string_lossy(), hold)
}

/// Dials `endpoint` (a socket path, or a pipe name on Windows) on a connection
/// of its own, outside any client's startup hold. For the start attempt's
/// check of which daemon holds the socket, which runs while the app's own
/// channel is still held.
#[cfg(unix)]
pub(crate) async fn dial_once(
    endpoint: &std::path::Path,
) -> Result<Channel, tonic::transport::Error> {
    uds_channel(endpoint).await
}

#[cfg(windows)]
pub(crate) async fn dial_once(
    endpoint: &std::path::Path,
) -> Result<Channel, tonic::transport::Error> {
    pipe_channel(&endpoint.to_string_lossy()).await
}

/// Build a tonic `Channel` connected over a Named Pipe (Windows). It waits out
/// a busy pipe ([`open_pipe_when_free`]) rather than failing on it.
#[cfg(windows)]
async fn pipe_channel(pipe: &str) -> Result<Channel, tonic::transport::Error> {
    use hyper_util::rt::TokioIo;
    use tonic::transport::{Endpoint, Uri};
    use tower::service_fn;

    let pipe = pipe.to_string();
    Endpoint::from_static("http://localhost")
        .connect_with_connector(service_fn(move |_: Uri| {
            let pipe = pipe.clone();
            async move { open_pipe_when_free(&pipe).await.map(TokioIo::new) }
        }))
        .await
}

/// Win32 `ERROR_PIPE_BUSY`: every instance of the pipe is taken.
#[cfg(windows)]
pub(crate) const ERROR_PIPE_BUSY: i32 = 231;

/// How long [`open_pipe_when_free`] keeps retrying a busy pipe.
#[cfg(windows)]
const PIPE_BUSY_WAIT: Duration = Duration::from_secs(2);

/// Opens the client end of `pipe`, retrying for up to [`PIPE_BUSY_WAIT`]
/// while every instance is busy, then failing with the busy error.
///
/// The daemon creates the next pipe instance only after it has accepted a
/// connection, so a client that dials in between gets `ERROR_PIPE_BUSY` even
/// though the daemon is up. The startup check dials right after a probe has
/// connected, which is exactly that moment.
#[cfg(windows)]
async fn open_pipe_when_free(
    pipe: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use tokio::net::windows::named_pipe::ClientOptions;

    let deadline = tokio::time::Instant::now() + PIPE_BUSY_WAIT;
    loop {
        let opened = ClientOptions::new().open(pipe);
        match opened {
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY)
                    && tokio::time::Instant::now() < deadline => {}
            opened => return opened,
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Lazy variant of [`pipe_channel`] — builds the channel without connecting,
/// and connects once `hold` is released.
#[cfg(windows)]
fn pipe_channel_lazy(pipe: &str, hold: StartupHold) -> Channel {
    use hyper_util::rt::TokioIo;
    use tonic::transport::{Endpoint, Uri};
    use tower::service_fn;

    let pipe = pipe.to_string();
    Endpoint::from_static("http://localhost").connect_with_connector_lazy(service_fn(
        move |_: Uri| {
            let pipe = pipe.clone();
            let hold = hold.clone();
            async move { open_pipe_after_hold(&pipe, &hold).await.map(TokioIo::new) }
        },
    ))
}

/// Waits for `hold` to release, then opens `pipe`, waiting out a busy pipe
/// ([`open_pipe_when_free`]) like the eager channel does.
#[cfg(windows)]
async fn open_pipe_after_hold(
    pipe: &str,
    hold: &StartupHold,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    hold.wait().await?;
    open_pipe_when_free(pipe).await
}

#[derive(Debug, thiserror::Error)]
pub enum GrpcClientError {
    #[error("Failed to connect to nodespaced: {0}")]
    Connect(tonic::transport::Error),
}

#[cfg(all(test, unix))]
mod tests {
    use super::resolve_socket_path;
    use std::sync::Mutex;

    /// `NODESPACED_SOCKET` is process-global state, and this binary's tests run
    /// in parallel, so serialize anything that touches it. Only one test here
    /// does today — its sibling deliberately reads no environment at all — but
    /// an unguarded mutation is a trap for whichever env-reading test lands
    /// next, and the guard costs nothing. Mirrors `tests.rs`'s `ENV_LOCK`.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Recover from a poisoned lock rather than cascading: the guarded block is
    /// plain env read/write assertions, so an earlier panic holding the lock
    /// shouldn't fail every later test too.
    fn env_lock_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Regression for the false "background service not running" banner: the
    /// daemon-reachability checks must resolve the SAME socket the gRPC client
    /// dials, i.e. honor `NODESPACED_SOCKET` over the default.
    #[test]
    fn resolve_socket_path_honors_env_override_then_falls_back() {
        let _guard = env_lock_guard();
        let prev = std::env::var_os("NODESPACED_SOCKET");

        std::env::set_var("NODESPACED_SOCKET", "/tmp/ns-demo-a.sock");
        assert_eq!(
            resolve_socket_path(),
            std::path::PathBuf::from("/tmp/ns-demo-a.sock"),
            "NODESPACED_SOCKET override must win"
        );

        std::env::remove_var("NODESPACED_SOCKET");
        let default_path = resolve_socket_path();
        assert!(
            default_path.starts_with(dirs::home_dir().unwrap()),
            "with no override, fall back to a path under HOME"
        );
        assert!(
            default_path.to_string_lossy().contains(".nodespace/daemon"),
            "with no override, fall back to a .nodespace/daemon* socket"
        );

        // Restore prior state so we don't leak into other tests.
        match prev {
            Some(v) => std::env::set_var("NODESPACED_SOCKET", v),
            None => std::env::remove_var("NODESPACED_SOCKET"),
        }
    }

    /// The app half of the app/daemon agreement check.
    ///
    /// These two strings are pinned literally here AND, identically, in the
    /// daemon's `socket_fallback_flavour_tests`. That duplication is the point:
    /// both sides now derive their default from one shared table, so a test that
    /// re-derived the expectation from that same table would still pass if the
    /// table itself were wrong. Pinning the values on each side independently
    /// means the two can only agree by actually being right.
    ///
    /// The failure this guards against is asymmetric and near-invisible: only a
    /// dev build is affected, since release is the flavour whose scoped and
    /// unscoped names coincide.
    ///
    /// Reads no environment, so it cannot race the sibling test above (which
    /// takes `ENV_LOCK` while it owns `NODESPACED_SOCKET`) — see
    /// `default_socket_path_for`'s doc comment.
    #[test]
    fn each_flavour_dials_the_socket_its_daemon_binds() {
        let home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
        for (is_debug, expected) in [
            (false, ".nodespace/daemon.sock"),
            (true, ".nodespace/daemon-dev.sock"),
        ] {
            assert_eq!(
                super::default_socket_path_for(is_debug),
                home.join(expected),
                "flavour (debug={is_debug}) must dial {expected}"
            );
        }
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::StartupHold;
    use super::{open_pipe_after_hold, resolve_pipe_name, resolve_socket_path, ERROR_PIPE_BUSY};
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

    /// Both tests below mutate `NODESPACED_SOCKET`, which is process-global, so
    /// serialize them — unlike the unix module's pair, these two genuinely race
    /// each other at the `--test-threads=2` this binary now runs under. Same
    /// shape as the unix `ENV_LOCK` above and `tests.rs`'s.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Recover from a poisoned lock rather than cascading: the guarded blocks
    /// are plain env read/write assertions, so an earlier panic holding the
    /// lock shouldn't fail every later test too.
    fn env_lock_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn resolve_pipe_name_honors_env_override_then_falls_back() {
        let _guard = env_lock_guard();
        let prev = std::env::var_os("NODESPACED_SOCKET");

        std::env::set_var("NODESPACED_SOCKET", r"\\.\pipe\ns-test");
        assert_eq!(
            resolve_pipe_name(),
            r"\\.\pipe\ns-test",
            "NODESPACED_SOCKET override must win"
        );

        std::env::remove_var("NODESPACED_SOCKET");
        assert_eq!(
            resolve_pipe_name(),
            r"\\.\pipe\nodespace-daemon",
            "default pipe name must be correct"
        );

        match prev {
            Some(v) => std::env::set_var("NODESPACED_SOCKET", v),
            None => std::env::remove_var("NODESPACED_SOCKET"),
        }
    }

    /// The lazy channel's connector must wait out a busy pipe: with the only
    /// instance taken, a dial fails with `ERROR_PIPE_BUSY`, and the connector
    /// succeeds once the daemon's next instance appears.
    #[tokio::test]
    async fn lazy_pipe_open_retries_a_busy_pipe() {
        let pipe = format!(r"\\.\pipe\ns-busy-test-{}", std::process::id());

        let first = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe)
            .expect("create first instance");
        let _taken = ClientOptions::new().open(&pipe).expect("take the instance");
        first.connect().await.expect("accept");

        let busy = ClientOptions::new()
            .open(&pipe)
            .err()
            .expect("pipe is busy");
        assert_eq!(busy.raw_os_error(), Some(ERROR_PIPE_BUSY));

        let next_pipe = pipe.clone();
        let next = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            ServerOptions::new()
                .create(&next_pipe)
                .expect("create next instance")
        });

        let client = open_pipe_after_hold(&pipe, &StartupHold::released()).await;
        assert!(
            client.is_ok(),
            "lazy open must outlast a busy pipe: {:?}",
            client.err()
        );
        drop(next.await.expect("next instance task"));
    }

    #[test]
    fn resolve_socket_path_delegates_to_pipe_name() {
        let _guard = env_lock_guard();
        let prev = std::env::var_os("NODESPACED_SOCKET");
        std::env::remove_var("NODESPACED_SOCKET");

        let path = resolve_socket_path();
        assert_eq!(
            path.to_string_lossy().as_ref(),
            r"\\.\pipe\nodespace-daemon"
        );

        match prev {
            Some(v) => std::env::set_var("NODESPACED_SOCKET", v),
            None => std::env::remove_var("NODESPACED_SOCKET"),
        }
    }
}

#[cfg(test)]
mod interceptor_tests {
    use super::{generate_client_id, DatabaseIdInterceptor};
    use nodespace_proto::{CLIENT_ID_HEADER, DATABASE_ID_HEADER};
    use tonic::service::Interceptor;

    fn stamped(mut interceptor: DatabaseIdInterceptor) -> tonic::metadata::MetadataMap {
        interceptor
            .call(tonic::Request::new(()))
            .expect("interceptor never rejects")
            .metadata()
            .clone()
    }

    /// The default `NodeService` client is built from `without_client_id()`:
    /// it must keep the database routing but drop the client id, or the
    /// daemon suppresses the echo of this window's non-store writes.
    #[test]
    fn without_client_id_keeps_routing_and_drops_the_client_id() {
        let tagged = DatabaseIdInterceptor::for_id(Some("db-1"), generate_client_id());

        let untagged = stamped(tagged.without_client_id());
        assert_eq!(untagged.get(DATABASE_ID_HEADER).unwrap(), "db-1");
        assert!(untagged.get(CLIENT_ID_HEADER).is_none());

        let tagged = stamped(tagged);
        assert_eq!(tagged.get(DATABASE_ID_HEADER).unwrap(), "db-1");
        assert!(tagged.get(CLIENT_ID_HEADER).is_some());
    }
}

/// [`GrpcClient::data_plane_round_trip`] against endpoints that are not a
/// daemon. TCP keeps them platform-agnostic; the answered case needs a real
/// daemon and lives in the startup-readiness integration test.
#[cfg(test)]
mod data_plane_round_trip_tests {
    use super::{DataPlaneRoundTrip, GrpcClient};
    use std::time::Duration;
    use tonic::transport::Endpoint;

    fn client_for(port: u16) -> GrpcClient {
        let channel = Endpoint::from_shared(format!("http://127.0.0.1:{port}"))
            .expect("a loopback URI is valid")
            .connect_lazy();
        GrpcClient::from_channel(channel, super::StartupHold::released())
    }

    /// Unix answers a closed port with an immediate reset, so 2 s is generous.
    /// Windows retransmits the SYN for about two seconds before reporting the
    /// refusal, so only there does the bound need to be looser.
    const REFUSAL_BOUND: Duration = if cfg!(windows) {
        Duration::from_secs(10)
    } else {
        Duration::from_secs(2)
    };

    #[tokio::test]
    async fn a_refused_endpoint_fails_without_timing_out() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);

        let outcome = client_for(port).data_plane_round_trip(REFUSAL_BOUND).await;

        assert!(
            matches!(outcome, DataPlaneRoundTrip::Failed(_)),
            "nothing listens on the port, so the call completes with a failure: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_silent_endpoint_times_out() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        // Accept every connection and hold it open without writing a byte, so
        // the client's handshake never completes.
        let holder = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let outcome = client_for(port)
            .data_plane_round_trip(Duration::from_millis(200))
            .await;
        holder.abort();

        assert_eq!(outcome, DataPlaneRoundTrip::TimedOut);
    }
}
