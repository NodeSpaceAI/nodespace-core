//! tonic `NodeService` implementation backed by `nodespace-core`.
//!
//! Each RPC handler:
//!   1. Parses the proto request into the corresponding core input type.
//!   2. Calls the matching `nodespace_core::services` method (or `ops` function).
//!   3. Converts the result back into proto messages.
//!   4. Maps `NodeServiceError`/`OpsError` → `tonic::Status`.
//!
//! `Chat` returns `Unimplemented` — covered by a separate streaming issue.

use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use nodespace_agent::local_agent::deletion_confirmation::{self, DeletionStop};
use nodespace_agent::local_agent::tools::Tool;
use nodespace_core::db::events::DomainEvent;
use nodespace_core::db::ChildPlacement;
use nodespace_core::models::{
    CollectionNodeUpdate, DatabaseSettingsNodeUpdate, DecisionNodeUpdate, IssueNodeUpdate, Node,
    NodeQuery, NodeUpdate, OrderBy, PersonNodeUpdate, PlayNodeUpdate, Priority, ProjectNodeUpdate,
    ProjectStatus, QueryNodeUpdate, SkillNodeUpdate, SoftwareProjectNodeUpdate, SpecNodeUpdate,
    TaskNodeUpdate, TaskStatus,
};
use nodespace_core::ops::{
    collection_ops::{
        self, AddNodeToCollectionByPathInput, AddNodeToCollectionInput, CreateCollectionInput,
        FindCollectionByPathInput, GetAllCollectionsInput, GetCollectionByNameInput,
        GetCollectionMembersInput, GetCollectionMembersRecursiveInput, GetNodeCollectionsInput,
        RemoveNodeFromCollectionInput, RenameCollectionInput,
    },
    node_context_ops, node_ops, query_ops, rel_ops,
    search_ops::{self, SearchSemanticInput},
    skill_ops::{self, FindSkillsInput, GuidanceSkill},
    OpsError,
};
use nodespace_core::services::node_service::shipped_core_schema;
use nodespace_core::services::{
    EmbeddingScheduler, InsertPosition, InsertPositionOwned, NodeAccessor,
    NodeService as CoreNodeService, NodeServiceError,
};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::RwLock;

use crate::services::embeddings_service::EmbeddingReady;
use tonic::{Request, Response, Status};

use crate::nodespace::{
    node_event::Event as NodeEventKind, node_service_server::NodeService as GrpcNodeService,
    AddNodeToCollectionByPathRequest, AddNodeToCollectionRequest, AttachedSkillEntry,
    BatchSkillComparison, BatchUpdateFailure, BodyNode, CloseSkill, CollectionIdResponse,
    CollectionIdsResponse, CollectionInfo, CollectionListResponse, CollectionMembersRequest,
    CommentCount as CommentCountProto, CommentHighlightData, CommentRange as CommentRangeProto,
    CommentResponse, CommentTargetResponse, CommentThreadData, ConflictListResponse,
    ConflictRecord as ConflictRecordProto, ConflictResponse, ConflictsForNodeRequest, ContextItem,
    ContextItemSkill, ContextNode, CountNodesResponse, CreateCollectionRequest,
    CreateCommentRequest, CreateMentionRequest, CreateNodeRequest, CreateRelationshipRequest,
    CreateRelationshipResponse, DeleteCollectionRequest, DeleteCommentRequest,
    DeleteCommentResponse, DeleteMentionRequest, DeleteMergedNodeRequest, DeleteNodeRequest,
    DeleteNodeResponse, DeleteRelationshipRequest, DeleteRelationshipResponse,
    DryRunUpdateResponse, EditCommentRequest, Empty, ExecuteQueryRequest,
    FindCollectionByPathRequest, FindDuplicateRequest, GetAllCollectionsRequest,
    GetAllSchemasRequest, GetChildrenRequest, GetChildrenTreeRequest, GetCollectionByNameRequest,
    GetCommentTargetRequest, GetCommentsRequest, GetCommentsResponse, GetConflictRequest,
    GetDaemonMemoryRequest, GetDaemonMemoryResponse, GetDaemonVersionRequest,
    GetDaemonVersionResponse, GetHighlightsRequest, GetHighlightsResponse, GetNodeContextRequest,
    GetNodeContextResponse, GetNodeRelationshipsRequest, GetNodeRelationshipsResponse,
    GetNodeRequest, GetNodesBatchRequest, GetNodesBatchResponse, GetRelatedNodesRequest,
    GetRelatedNodesResponse, GetRootCommentsRequest, GetRootsRequest, GetSchemaDefinitionRequest,
    GetSkillRequest, GetWorkflowStateRequest, GetWorkflowStateResponse, ListConflictsRequest,
    ListPendingSeedUpdatesRequest, MatchContext, MatchedQuery, MentionAutocompleteRequest,
    MentionIdsResponse, MentionResponse, MentionTargetRequest, MergeNodesRequest,
    MergeNodesResponse, MoveChildrenToParentRequest, MoveChildrenToParentResponse, MoveNodeRequest,
    NodeBody, NodeCollectionsRequest, NodeData, NodeDeleted, NodeEvent, NodeListResponse,
    NodeReference, NodeReferenceListResponse, NodeResponse, NodeSortOrder, NodeTreeResponse,
    OptionalConflictResponse, OptionalNodeResponse, OptionalStringClear, OptionalTimestampClear,
    PathNodes, PendingSeedUpdate, PendingSeedUpdateDetail, PendingSeedUpdateListResponse,
    PendingSeedUpdateRef, PreviewMergeRequest, PreviewMergeResponse, QueryNodesSimpleRequest,
    RelationshipDeletedPayload, RelationshipEdge, RelationshipPayload,
    RemoveNodeFromCollectionRequest, RenameCollectionRequest, ReorderNodeRequest,
    ReorderNodeResponse, ReplyToCommentRequest, ResetSeedNodeRequest, ResetSeedNodeResponse,
    ResolveConflictRequest, ResolvePendingSeedUpdateRequest, ResolvePendingSeedUpdateResponse,
    RunSavedQueryRequest, RunSavedQueryResponse, SchemaGuidanceEntry, SchemaListResponse,
    SchemaParamsRequest, SchemaResponse, SchemaResultResponse, SearchRequest, SeedUpdateChoice,
    SetLocalPersonIdentityRequest, SkillComparison, SkillGuidanceEntry, SkillGuidanceRequest,
    SkillGuidanceResponse, ToolCommandEntry, UpdateCollectionNodeRequest,
    UpdateDatabaseSettingsNodeRequest, UpdateDecisionNodeRequest, UpdateIssueNodeRequest,
    UpdateNodeRequest, UpdateNodesBatchRequest, UpdateNodesBatchResponse, UpdatePersonNodeRequest,
    UpdatePlayNodeRequest, UpdateProjectNodeRequest, UpdateQueryNodeRequest,
    UpdateRelationshipPropertiesRequest, UpdateRelationshipPropertiesResponse,
    UpdateSkillNodeRequest, UpdateSoftwareProjectNodeRequest, UpdateSpecNodeRequest,
    UpdateTaskNodeRequest, WatchRequest,
};

/// The most rows a paged query RPC will return, whatever the request asks for:
/// `GetRoots`, `QueryNodesSimple`, `ExecuteQuery`, `MentionAutocomplete`,
/// `ListConflicts` and `FindSkills`.
///
/// Not every row-returning RPC bounds itself this way — `Search` takes a
/// caller-supplied limit unclamped — so this is the ceiling for the paged
/// query surface, not a daemon-wide invariant.
///
/// Requests above this are clamped rather than rejected, so callers must bound
/// large reads with repeated limit/offset pages rather than a single very large
/// limit. The clamp is silent: a truncated response looks exactly like a
/// complete one of that size, so a client distinguishing the two compares the
/// row count against this value — which is why it is one constant rather than
/// a copy per handler. `MAX_QUERY_ROWS` in
/// `packages/desktop-app/src/lib/services/adapter-core.ts` mirrors it, pinned
/// by a test that reads this file.
pub const MAX_ROW_LIMIT: usize = 500;

/// Maximum ids or updates accepted by one batch RPC. Each entry costs its own
/// store round trip, so an unbounded batch would hold a request (and any lock
/// it takes) for an unbounded time.
pub(crate) const MAX_BATCH_SIZE: usize = 100;

/// gRPC adapter that owns shared handles to the core services.
///
/// `embedding_state` is `None` while the model is loading or when the NLP
/// engine is absent. Semantic search returns `UNAVAILABLE` in both cases.
///
/// **Adding a new unary RPC handler**: call `self.route(&request).await?`
/// first, exactly like every existing handler — this both resolves ADR-053
/// database routing and scopes the returned `node_service` for same-origin
/// write tagging (ADR-026 C5 extension) via the `x-ns-client-id` header.
/// **Adding a new streaming (subscribe-style) handler**: if it should also
/// suppress the subscriber's own writes, read `x-ns-client-id` via the
/// `client_id_header()` method *before* calling `route()` — see
/// `watch_nodes` for the reference implementation. Do not rely on `route()`
/// alone for a subscribing handler: `route()`'s use of the header scopes
/// *writes*, which a read-only streaming handler never performs.
#[derive(Clone)]
pub struct NodeServiceImpl {
    node_service: Arc<CoreNodeService>,
    /// Shared with EmbeddingsServiceImpl; populated by the background load task.
    embedding_state: Arc<RwLock<Option<EmbeddingReady>>>,
    /// Registry id of the database this impl serves (ADR-053), stamped onto
    /// `WatchNodes` events. Empty when the impl was not opened through the
    /// registry: one a host builds itself rather than through `DatabaseManager`,
    /// or one a test constructs directly.
    database_id: String,
    /// Process-global embedding scheduler (ADR-053). A live `WatchNodes` stream
    /// marks this database active so its embedding batches take priority.
    scheduler: Arc<EmbeddingScheduler>,
    /// Cancelled when this database's service set is torn down — idle
    /// eviction, deliberate close, or daemon shutdown (see
    /// `DatabaseServices::shutdown`). A live `WatchNodes` stream selects on
    /// this alongside its event receiver so teardown actually ends the
    /// stream instead of leaving it a zombie: the stream's own cloned
    /// `node_service` owns the event sender its receiver reads from, so
    /// absent this signal `rx.recv()` can never observe the channel as
    /// closed on its own once the database that opened it is gone. Defaults
    /// to a token nobody ever cancels, so a caller that doesn't wire one up
    /// (tests, a directly-constructed instance) is unaffected.
    shutdown_token: tokio_util::sync::CancellationToken,
    /// The extension ids this daemon supports, reported by `GetDaemonVersion`
    /// for the app's product check. Empty for core's own daemon.
    supported_extensions: Vec<String>,
    /// The hosting binary's version, reported by `GetDaemonVersion` as
    /// `binary_version`. Empty when the host did not set it.
    binary_version: String,
    /// Client ids a request may not present as its `x-ns-client-id`
    /// ([`crate::DaemonExtensions::reserved_client_id`]). Empty for core's
    /// own daemon.
    reserved_client_ids: Arc<[String]>,
    /// This database's Play engine lifecycle manager (`TriggerIndex`,
    /// `CronRegistry`, active plays) — shared with the running
    /// `PlaybookEngine` instance, not a separate copy. `None` only in tests
    /// that construct this impl directly without a playbook engine; such a
    /// caller gets `UNAVAILABLE` from `get_workflow_state` rather than a panic.
    playbook_lifecycle:
        Option<Arc<std::sync::RwLock<nodespace_core::playbook::PlaybookLifecycleManager>>>,
}

impl NodeServiceImpl {
    pub fn new(
        node_service: Arc<CoreNodeService>,
        embedding_state: Arc<RwLock<Option<EmbeddingReady>>>,
        scheduler: Arc<EmbeddingScheduler>,
    ) -> Self {
        Self {
            node_service,
            embedding_state,
            database_id: String::new(),
            scheduler,
            shutdown_token: tokio_util::sync::CancellationToken::new(),
            supported_extensions: Vec::new(),
            binary_version: String::new(),
            reserved_client_ids: Arc::from([]),
            playbook_lifecycle: None,
        }
    }

    /// Set the extension ids `GetDaemonVersion` reports. Set by
    /// [`crate::build_database_services`] from the daemon's
    /// [`crate::DaemonExtensions`]; an impl built any other way reports none.
    pub fn with_supported_extensions(mut self, supported_extensions: Vec<String>) -> Self {
        self.supported_extensions = supported_extensions;
        self
    }

    /// Set the hosting binary's version `GetDaemonVersion` reports as
    /// `binary_version`. Set by [`crate::build_database_services`] from
    /// [`crate::DaemonExtensions::binary_version`]; an impl built any other way
    /// reports none (empty).
    pub fn with_binary_version(mut self, binary_version: String) -> Self {
        self.binary_version = binary_version;
        self
    }

    /// Set the client ids a request may not present as its `x-ns-client-id`.
    /// Set by [`crate::build_database_services`] from the daemon's
    /// [`crate::DaemonExtensions`]; an impl built any other way refuses none.
    pub fn with_reserved_client_ids(mut self, reserved_client_ids: Vec<String>) -> Self {
        self.reserved_client_ids = reserved_client_ids.into();
        self
    }

    /// Wire this database's Play engine lifecycle manager, for
    /// `get_workflow_state`. Set by [`crate::build_database_services`] from
    /// the same `PlaybookEngine` instance whose `start()` is spawned as this
    /// database's background task — this shares that engine's live
    /// `TriggerIndex`/`CronRegistry`/active-plays state, not a second copy.
    pub fn with_playbook_lifecycle(
        mut self,
        lifecycle: Arc<std::sync::RwLock<nodespace_core::playbook::PlaybookLifecycleManager>>,
    ) -> Self {
        self.playbook_lifecycle = Some(lifecycle);
        self
    }

    /// Tag this database's `WatchNodes` events with its registry id (ADR-053).
    /// Set by [`crate::build_database_services`] when `DatabaseManager` opens a
    /// database; an impl built any other way keeps the empty default.
    pub fn with_database_id(mut self, database_id: String) -> Self {
        self.database_id = database_id;
        self
    }

    /// Wire this database's teardown signal (see the `shutdown_token` field's
    /// doc comment). Set by [`crate::build_database_services`] so every
    /// `WatchNodes` stream this impl opens ends when the database is
    /// evicted/closed, instead of surviving as a zombie.
    pub fn with_shutdown_token(mut self, token: tokio_util::sync::CancellationToken) -> Self {
        self.shutdown_token = token;
        self
    }

    /// The underlying `NodeService` this impl serves. Lets a host that composes
    /// extra services over a registry-opened database reuse the *same*
    /// `NodeService` the gRPC handlers serve, rather than constructing a second
    /// one on the same file (which would contend on the single-writer lock).
    pub fn node_service(&self) -> Arc<CoreNodeService> {
        self.node_service.clone()
    }

    /// Resolve which database a request targets (ADR-053) and return that
    /// database's node service. The routing contract lives in
    /// [`crate::db_routing::routed_database_services`]: a header selects a
    /// registered database, header-less requests hit the default, and with no
    /// routing middleware installed a header-less request falls back to `self`
    /// while a header-carrying one is rejected rather than silently served from
    /// the active database.
    ///
    /// Also applies same-origin write tagging (ADR-026 C5 extension): a
    /// request carrying `x-ns-client-id` gets its `node_service` scoped via
    /// `with_client(id)`, so any event this request's write emits is stamped
    /// with that id as `source_client_id` — the signal `watch_nodes` uses to
    /// drop the writer's own echo. Applied here, once, so every RPC handler
    /// (which all start with `let this = self.route(&request).await?`) picks
    /// it up without individually touching the client-id header. The id is
    /// only a label: it never sets the service's write context, and a
    /// reserved id is refused (see [`Self::client_id_header`]).
    async fn route<T>(&self, request: &Request<T>) -> Result<NodeServiceImpl, Status> {
        let client_id = self.client_id_header(request).map_err(|e| *e)?;
        let mut this =
            crate::db_routing::route_or_self(self, request, |s| &s.node_service_grpc).await?;
        if let Some(client_id) = client_id {
            this.node_service = Arc::new(this.node_service.with_client(client_id));
        }
        Ok(this)
    }

    /// The skills closest to `after`, for a write whose request asked for
    /// them (`compare_skills`) and that created `after` as a skill (`before`
    /// is `None`) or changed its name, `use_for` or `not_for`; `None` for
    /// every other write. The write has gone through whatever this returns,
    /// so a failure is reported in the comparison and never as an error.
    async fn skill_comparison(
        &self,
        before: Option<&Node>,
        after: &Node,
    ) -> Option<SkillComparison> {
        match self
            .node_service
            .type_is_a(
                &after.node_type,
                nodespace_core::models::CoreNodeType::Skill,
            )
            .await
        {
            Ok(true) => {}
            Ok(false) => return None,
            Err(e) => {
                return Some(skill_comparison_to_proto(
                    skill_ops::SkillComparison::Unavailable(format!(
                        "the node's type could not be read: {e}"
                    )),
                ))
            }
        }
        if before.is_some_and(|before| !skill_ops::skill_text_changed(before, after)) {
            return None;
        }
        // Cloned out of the guard, as in `search_nodes`: embedding every
        // skill must not hold up a swap of the embedding model.
        let embedding_service = {
            let guard = self.embedding_state.read().await;
            guard.as_ref().map(|r| Arc::clone(&r.embedding_service))
        };
        let comparison =
            skill_ops::closest_skills(embedding_service.as_deref(), &self.node_service, after)
                .await;
        Some(skill_comparison_to_proto(comparison))
    }

    /// Read the `x-ns-client-id` header off a request, if present. Absent →
    /// `Ok(None)`, meaning the caller's writes emit no `source_client_id` and
    /// are never suppressed on any `WatchNodes` stream — behavior identical to
    /// before this header existed. The only place the daemon takes a client
    /// id from a request: a value that is not valid ASCII is
    /// `INVALID_ARGUMENT`, and one this daemon reserves for its own writers
    /// ([`crate::DaemonExtensions::reserved_client_id`]) is
    /// `PERMISSION_DENIED`. `Status` is boxed on the error path so this small
    /// `Option<String>` success type doesn't blow up `Result`'s stack size
    /// next to it (`clippy::result_large_err`).
    fn client_id_header<T>(&self, request: &Request<T>) -> Result<Option<String>, Box<Status>> {
        let Some(value) = request.metadata().get(nodespace_proto::CLIENT_ID_HEADER) else {
            return Ok(None);
        };
        let client_id = value.to_str().map_err(|_| {
            Box::new(Status::invalid_argument(
                "x-ns-client-id must be valid ASCII",
            ))
        })?;
        if self.reserved_client_ids.iter().any(|id| id == client_id) {
            return Err(Box::new(Status::permission_denied(format!(
                "x-ns-client-id '{client_id}' is reserved for this daemon's own writers"
            ))));
        }
        Ok(Some(client_id.to_owned()))
    }
}

/// RAII release of a `WatchNodes` stream's scheduler active-database claim
/// (see `EmbeddingScheduler::clear_active_if`).
///
/// Held as a local inside the stream's `async_stream::stream!` generator so
/// the claim is retracted on EVERY exit path — the loop's own `break`s
/// (shutdown-token cancellation, `RecvError::Closed`), AND the generator
/// being dropped without ever reaching a `break` at all, which is exactly
/// what happens when the client disconnects: `tonic` drops the response
/// stream, which drops this generator mid-suspension at whatever `.await`
/// it was parked on. A call placed after the loop instead of in a `Drop`
/// impl would never run in that case, leaving the claim (and the eviction
/// immunity it grants — see `EmbeddingScheduler::is_active`) stuck on this
/// database forever.
struct ActiveDbGuard {
    scheduler: Arc<EmbeddingScheduler>,
    database_id: String,
}

impl Drop for ActiveDbGuard {
    fn drop(&mut self) {
        self.scheduler.clear_active_if(&self.database_id);
    }
}

impl NodeServiceImpl {
    /// Create a node; with `document`, its content is a markdown document
    /// (see `node_ops::create_document_node`).
    async fn create(
        &self,
        request: Request<CreateNodeRequest>,
        document: bool,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let properties = parse_properties(&req.properties).map_err(properties_error)?;

        use crate::nodespace::create_node_request::Position as CreatePos;
        let position = match req.position {
            Some(CreatePos::Beginning(_)) => InsertPositionOwned::Beginning,
            Some(CreatePos::End(_)) => InsertPositionOwned::End,
            Some(CreatePos::After(id)) => InsertPositionOwned::After(id),
            None => InsertPositionOwned::End,
        };

        let compare_skills = req.compare_skills;
        let input = node_ops::CreateNodeInput {
            id: req.id,
            node_type: req.node_type,
            content: req.content,
            parent_id: req.parent_id,
            position,
            properties,
            collections: req.collections,
            collection_ids: req.collection_ids,
            lifecycle_status: req.lifecycle_status,
            relationships: req
                .relationships
                .into_iter()
                .map(|r| nodespace_core::services::NewRelationship {
                    name: r.name,
                    target_id: r.target_id,
                    edge_data: serde_json::json!({}),
                })
                .collect(),
        };

        let output = if document {
            node_ops::create_document_node(&this.node_service, input).await
        } else {
            node_ops::create_node(&this.node_service, input).await
        }
        .map_err(ops_error_to_status)?;

        let node = fetch_node(&this.node_service, &output.node_id).await?;
        let node_type = node.node_type.clone();
        let placement = output
            .parent_id
            .as_deref()
            .zip(output.placement.as_ref())
            .map(|(parent_id, placement)| child_placement_to_proto(parent_id, placement));
        let skill_comparison = if compare_skills {
            this.skill_comparison(None, &node).await
        } else {
            None
        };

        Ok(Response::new(NodeResponse {
            skill_comparison,
            node_id: output.node_id,
            node_type,
            node_data: Some(node_to_proto_collapsed(&this.node_service, node).await?),
            placement,
        }))
    }
}

#[tonic::async_trait]
impl GrpcNodeService for NodeServiceImpl {
    async fn create_node(
        &self,
        request: Request<CreateNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        self.create(request, false).await
    }

    async fn create_document(
        &self,
        request: Request<CreateNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        self.create(request, true).await
    }

    async fn get_node(
        &self,
        request: Request<GetNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let node = fetch_node(&this.node_service, &req.node_id).await?;
        let node_type = node.node_type.clone();

        Ok(Response::new(NodeResponse {
            skill_comparison: None,
            placement: None,
            node_id: req.node_id,
            node_type,
            node_data: Some(node_to_proto_collapsed(&this.node_service, node).await?),
        }))
    }

    async fn get_node_context(
        &self,
        request: Request<GetNodeContextRequest>,
    ) -> Result<Response<GetNodeContextResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let paths = match req.paths_json.as_deref() {
            Some(raw) if !raw.is_empty() => serde_json::from_str(raw)
                .map_err(|e| Status::invalid_argument(format!("invalid paths_json: {e}")))?,
            _ => Vec::new(),
        };
        let context = node_context_ops::read_node_context(
            &this.node_service,
            node_context_ops::NodeContextInput {
                node_id: req.node_id,
                paths,
                body_depth: body_depth(req.depth),
            },
        )
        .await
        .map_err(ops_error_to_status)?;

        // The version is of the whole read, so the read is made either way;
        // asking for it alone spares the caller the content.
        if req.version_only {
            return Ok(Response::new(GetNodeContextResponse {
                version: context.version,
                ..Default::default()
            }));
        }

        let paths = path_nodes_to_proto(&this.node_service, context.paths).await?;
        let (skills, schemas) = attached_skills_to_proto(context.attached);

        Ok(Response::new(GetNodeContextResponse {
            node: Some(context_node_to_proto(&this.node_service, context.node).await?),
            body: body_to_proto(&this.node_service, context.body).await?,
            paths,
            skills,
            schemas,
            version: context.version,
            mentions: context
                .mentions
                .into_iter()
                .map(|mention| NodeReference {
                    id: mention.id,
                    title: mention.title,
                    node_type: mention.node_type,
                })
                .collect(),
            mentions_limit_reached: context.mentions_limit_reached,
            comments: Some(comment_count_to_proto(context.comments)),
        }))
    }

    async fn find_duplicate(
        &self,
        request: Request<FindDuplicateRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        // Suggest-don't-block (ADR-065): a match is a normal result, never an error,
        // and no match returns an EMPTY NodeResponse (empty node_id + no node_data)
        // rather than NotFound — the caller uses it to offer an adopt-existing
        // suggestion, so "no duplicate" is an ordinary answer.
        match this
            .node_service
            .find_duplicate_for(
                &req.node_type,
                &req.field,
                &req.value,
                req.exclude_id.as_deref(),
            )
            .await
            .map_err(service_error_to_status)?
        {
            Some(node) => {
                let node_id = node.id.clone();
                let node_type = node.node_type.clone();
                Ok(Response::new(NodeResponse {
                    skill_comparison: None,
                    placement: None,
                    node_id,
                    node_type,
                    node_data: Some(node_to_proto_collapsed(&this.node_service, node).await?),
                }))
            }
            None => Ok(Response::new(NodeResponse {
                skill_comparison: None,
                placement: None,
                node_id: String::new(),
                node_type: String::new(),
                node_data: None,
            })),
        }
    }

    async fn list_conflicts(
        &self,
        request: Request<ListConflictsRequest>,
    ) -> Result<Response<ConflictListResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let status = req
            .status
            .as_deref()
            .map(nodespace_core::models::ConflictStatus::from_str)
            .transpose()
            .map_err(Status::invalid_argument)?;
        let kind = req
            .kind
            .as_deref()
            .map(nodespace_core::models::ConflictKind::from_str)
            .transpose()
            .map_err(Status::invalid_argument)?;
        let limit = (req.limit > 0).then(|| (req.limit as u32).min(MAX_ROW_LIMIT as u32));

        let records = this
            .node_service
            .list_conflicts(status, kind, limit)
            .await
            .map_err(service_error_to_status)?;

        Ok(Response::new(ConflictListResponse {
            conflicts: records.into_iter().map(conflict_record_to_proto).collect(),
        }))
    }

    async fn conflicts_for_node(
        &self,
        request: Request<ConflictsForNodeRequest>,
    ) -> Result<Response<ConflictListResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let records = this
            .node_service
            .conflicts_for_node(&req.node_id)
            .await
            .map_err(service_error_to_status)?;

        Ok(Response::new(ConflictListResponse {
            conflicts: records.into_iter().map(conflict_record_to_proto).collect(),
        }))
    }

    async fn get_conflict(
        &self,
        request: Request<GetConflictRequest>,
    ) -> Result<Response<OptionalConflictResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let record = this
            .node_service
            .get_conflict(&req.conflict_id)
            .await
            .map_err(service_error_to_status)?;

        Ok(Response::new(OptionalConflictResponse {
            conflict: record.map(conflict_record_to_proto),
        }))
    }

    async fn resolve_conflict(
        &self,
        request: Request<ResolveConflictRequest>,
    ) -> Result<Response<ConflictResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let resolution: nodespace_core::models::Resolution = serde_json::from_str(&req.resolution)
            .map_err(|e| Status::invalid_argument(format!("invalid resolution JSON: {e}")))?;

        let record = this
            .node_service
            .resolve_conflict(&req.conflict_id, resolution)
            .await
            .map_err(service_error_to_status)?;

        Ok(Response::new(ConflictResponse {
            conflict: Some(conflict_record_to_proto(record)),
        }))
    }

    async fn merge_nodes(
        &self,
        request: Request<MergeNodesRequest>,
    ) -> Result<Response<MergeNodesResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let outcome = this
            .node_service
            .merge_nodes(&req.survivor_id, &req.loser_id, req.conflict_id.as_deref())
            .await
            .map_err(service_error_to_status)?;

        Ok(Response::new(MergeNodesResponse {
            survivor_id: outcome.survivor_id,
            loser_id: outcome.loser_id,
            properties_merged: outcome.properties_merged,
            edges_repointed: outcome.edges_repointed,
            edges_dropped: outcome.edges_dropped,
        }))
    }

    async fn preview_merge(
        &self,
        request: Request<PreviewMergeRequest>,
    ) -> Result<Response<PreviewMergeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let preview = this
            .node_service
            .preview_merge(&req.survivor_id, &req.loser_id)
            .await
            .map_err(service_error_to_status)?;

        Ok(Response::new(PreviewMergeResponse {
            survivor_parent_id: preview.survivor_parent_id,
            loser_parent_id: preview.loser_parent_id,
            resulting_parent_id: preview.resulting_parent_id,
        }))
    }

    async fn create_comment(
        &self,
        request: Request<CreateCommentRequest>,
    ) -> Result<Response<CommentResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let created = match (req.quote, req.start, req.end) {
            (Some(quote), Some(start), Some(end)) => {
                let selection = nodespace_core::models::CommentRange { start, end, quote };
                this.node_service
                    .create_comment(&req.target_id, &req.content, Some(selection))
                    .await
            }
            (Some(quote), None, None) => {
                this.node_service
                    .create_comment_by_quote(&req.target_id, &req.content, &quote)
                    .await
            }
            (None, None, None) => {
                this.node_service
                    .create_comment(&req.target_id, &req.content, None)
                    .await
            }
            _ => {
                return Err(Status::invalid_argument(
                    "A comment's start and end are given together, and only with its quote",
                ))
            }
        };
        let id = created.map_err(service_error_to_status)?;
        comment_response(&this.node_service, &id).await
    }

    async fn reply_to_comment(
        &self,
        request: Request<ReplyToCommentRequest>,
    ) -> Result<Response<CommentResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let id = this
            .node_service
            .reply_to_comment(&req.comment_id, &req.content)
            .await
            .map_err(service_error_to_status)?;
        comment_response(&this.node_service, &id).await
    }

    async fn edit_comment(
        &self,
        request: Request<EditCommentRequest>,
    ) -> Result<Response<CommentResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let version = match req.version {
            Some(version) => version,
            None => fetch_node(&this.node_service, &req.id).await?.version,
        };
        let node = this
            .node_service
            .edit_comment(&req.id, version, &req.content)
            .await
            .map_err(service_error_to_status)?;
        Ok(Response::new(CommentResponse {
            node: Some(node_to_proto_collapsed(&this.node_service, node).await?),
        }))
    }

    async fn delete_comment(
        &self,
        request: Request<DeleteCommentRequest>,
    ) -> Result<Response<DeleteCommentResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let version = match req.version {
            Some(version) => version,
            None => fetch_node(&this.node_service, &req.id).await?.version,
        };
        let result = this
            .node_service
            .delete_comment(&req.id, version)
            .await
            .map_err(service_error_to_status)?;
        Ok(Response::new(DeleteCommentResponse {
            id: req.id,
            deleted_count: result.deleted_count,
        }))
    }

    async fn get_comments(
        &self,
        request: Request<GetCommentsRequest>,
    ) -> Result<Response<GetCommentsResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        // A node that does not exist is not found, rather than a node with
        // no comments.
        fetch_node(&this.node_service, &req.node_id).await?;
        let threads = this
            .node_service
            .get_comments(&req.node_id)
            .await
            .map_err(service_error_to_status)?;
        comments_response(&this.node_service, threads).await
    }

    async fn get_root_comments(
        &self,
        request: Request<GetRootCommentsRequest>,
    ) -> Result<Response<GetCommentsResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        // A root that does not exist is not found, rather than a page with
        // no comments.
        fetch_node(&this.node_service, &req.root_id).await?;
        let threads = this
            .node_service
            .get_root_comments(&req.root_id)
            .await
            .map_err(service_error_to_status)?;
        comments_response(&this.node_service, threads).await
    }

    async fn get_comment_target(
        &self,
        request: Request<GetCommentTargetRequest>,
    ) -> Result<Response<CommentTargetResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let target = this
            .node_service
            .get_comment_target(&req.id)
            .await
            .map_err(service_error_to_status)?;
        Ok(Response::new(CommentTargetResponse {
            comment_id: target.comment_id,
            target_id: target.target_id,
        }))
    }

    async fn get_highlights(
        &self,
        request: Request<GetHighlightsRequest>,
    ) -> Result<Response<GetHighlightsResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        fetch_node(&this.node_service, &req.node_id).await?;
        let found = this
            .node_service
            .get_highlights(&req.node_id)
            .await
            .map_err(service_error_to_status)?;
        Ok(Response::new(GetHighlightsResponse {
            displayed_text: found.displayed_text,
            highlights: found
                .highlights
                .into_iter()
                .map(|h| CommentHighlightData {
                    comment_id: h.comment_id,
                    range: Some(comment_range_to_proto(h.range)),
                    highlight: h.highlight.map(comment_range_to_proto),
                })
                .collect(),
        }))
    }

    async fn update_node(
        &self,
        request: Request<UpdateNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let properties = match req.properties.as_deref() {
            Some(s) => Some(parse_properties(s).map_err(properties_error)?),
            None => None,
        };

        if let (true, Some(patch)) = (req.typed_client, properties.as_ref()) {
            this.node_service
                .ensure_no_typed_core_fields(&req.node_id, req.node_type.as_deref(), patch)
                .await
                .map_err(service_error_to_status)?;
        }

        let compare_skills = req.compare_skills;
        let input = node_ops::UpdateNodeInput {
            node_id: req.node_id,
            version: req.version,
            node_type: req.node_type,
            content: req.content,
            properties,
            add_to_collections: req.add_to_collections,
            add_to_collection_ids: req.add_to_collection_ids,
            remove_from_collection_ids: req.remove_from_collection_ids,
            lifecycle_status: req.lifecycle_status,
            unset_properties: req.unset_properties,
        };

        // Read before the write, so the comparison below runs only when the
        // write changed what a skill is found by. The comparison is advisory,
        // so a failed read skips it rather than refusing the write. A write
        // between this read and the update can only add or skip a comparison.
        let before = if compare_skills {
            this.node_service
                .get_node(&input.node_id)
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        let output = node_ops::update_node(&this.node_service, input)
            .await
            .map_err(ops_error_to_status)?;

        let node = fetch_node(&this.node_service, &output.node_id).await?;
        let node_type = node.node_type.clone();
        let skill_comparison = match before {
            Some(before) => this.skill_comparison(Some(&before), &node).await,
            None => None,
        };

        Ok(Response::new(NodeResponse {
            skill_comparison,
            placement: None,
            node_id: output.node_id,
            node_type,
            node_data: Some(node_to_proto_collapsed(&this.node_service, node).await?),
        }))
    }

    async fn dry_run_update_node(
        &self,
        request: Request<UpdateNodeRequest>,
    ) -> Result<Response<DryRunUpdateResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let properties = match req.properties.as_deref() {
            Some(s) => Some(parse_properties(s).map_err(properties_error)?),
            None => None,
        };

        if let (true, Some(patch)) = (req.typed_client, properties.as_ref()) {
            this.node_service
                .ensure_no_typed_core_fields(&req.node_id, req.node_type.as_deref(), patch)
                .await
                .map_err(service_error_to_status)?;
        }

        let input = node_ops::UpdateNodeInput {
            node_id: req.node_id,
            version: req.version,
            node_type: req.node_type,
            content: req.content,
            properties,
            add_to_collections: req.add_to_collections,
            add_to_collection_ids: req.add_to_collection_ids,
            remove_from_collection_ids: req.remove_from_collection_ids,
            lifecycle_status: req.lifecycle_status,
            unset_properties: req.unset_properties,
        };

        let output = node_ops::dry_run_update_node(&this.node_service, input)
            .await
            .map_err(ops_error_to_status)?;

        use nodespace_core::services::DryRunVerdict;
        let allowed = output.verdict.is_allowed();
        let (play_id, rule_name, message, unresolved) = match output.verdict {
            DryRunVerdict::Allowed => Default::default(),
            DryRunVerdict::Rejected {
                play_id,
                rule_name,
                message,
            } => (play_id, rule_name, message, false),
            DryRunVerdict::Unresolved {
                play_id,
                rule_name,
                reason,
            } => (play_id, rule_name, reason, true),
        };
        Ok(Response::new(DryRunUpdateResponse {
            node_id: output.node_id,
            version: output.version,
            allowed,
            play_id,
            rule_name,
            message,
            unresolved,
        }))
    }

    async fn delete_node(
        &self,
        request: Request<DeleteNodeRequest>,
    ) -> Result<Response<DeleteNodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        if let Some(expected) = &req.expected_node_type {
            let node = this
                .node_service
                .get_node(&req.node_id)
                .await
                .map_err(|e| Status::internal(format!("Failed to get node: {e}")))?;
            if let Some(node) = node.filter(|n| &n.node_type != expected) {
                return Err(Status::failed_precondition(format!(
                    "{} is {} node, not {}; nothing deleted",
                    node.id,
                    nodespace_core::utils::with_indefinite_article(&node.node_type),
                    nodespace_core::utils::with_indefinite_article(expected)
                )));
            }
        }

        if req.dry_run || req.expected_descendant_count.is_some() {
            return confirmed_delete(&this.node_service, req)
                .await
                .map(Response::new);
        }

        let input = node_ops::DeleteNodeInput {
            node_id: req.node_id,
            version: req.version,
        };

        // node_ops::delete_node handles auto-fetch; map NotFound to existed=false.
        let output = match node_ops::delete_node(&this.node_service, input).await {
            Ok(o) => o,
            Err(OpsError::NotFound { id }) => {
                return Ok(Response::new(DeleteNodeResponse {
                    node_id: id,
                    existed: false,
                    ..Default::default()
                }));
            }
            Err(e) => return Err(ops_error_to_status(e)),
        };

        Ok(Response::new(DeleteNodeResponse {
            node_id: output.node_id,
            existed: output.existed,
            deleted_count: output.deleted_count,
            ..Default::default()
        }))
    }

    async fn delete_merged_node(
        &self,
        request: Request<DeleteMergedNodeRequest>,
    ) -> Result<Response<DeleteNodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let input = node_ops::DeleteMergedNodeInput {
            node_id: req.node_id,
            version: req.version,
            survivor_id: req.survivor_id,
        };
        let output = node_ops::delete_merged_node(&this.node_service, input)
            .await
            .map_err(ops_error_to_status)?;
        Ok(Response::new(DeleteNodeResponse {
            node_id: output.node_id,
            existed: output.existed,
            deleted_count: output.deleted_count,
            ..Default::default()
        }))
    }

    async fn get_skill_guidance(
        &self,
        request: Request<SkillGuidanceRequest>,
    ) -> Result<Response<SkillGuidanceResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        // An empty query lists what exists. It reads no embedding, so it
        // answers while the embedding model is still loading.
        if search_ops::normalize_enumerate_query(&req.query).is_none() {
            let mut listing = skill_ops::list_skill_guidance(&this.node_service)
                .await
                .map_err(ops_error_to_status)?;
            if !req.scope.is_empty() {
                listing = skill_ops::list_within_scope(&this.node_service, listing, &req.scope)
                    .await
                    .map_err(ops_error_to_status)?;
            }
            return Ok(Response::new(SkillGuidanceResponse {
                skills: listing
                    .skills
                    .into_iter()
                    .map(skill_guidance_entry)
                    .collect(),
                schemas: Vec::new(),
                version: listing.version,
            }));
        }

        // Cloned out of the guard, as in `search_nodes`.
        let embedding_service = {
            let guard = this.embedding_state.read().await;
            guard
                .as_ref()
                .map(|r| Arc::clone(&r.embedding_service))
                .ok_or_else(super::assembly::embedding_model_unavailable)?
        };

        let mut guidance = skill_ops::find_skill_guidance(
            &embedding_service,
            &this.node_service,
            FindSkillsInput {
                query: req.query,
                limit: (req.limit > 0).then(|| (req.limit as usize).min(MAX_ROW_LIMIT)),
            },
        )
        .await
        .map_err(ops_error_to_status)?;
        if !req.scope.is_empty() {
            guidance = skill_ops::replace_within_scope(&this.node_service, guidance, &[req.scope])
                .await
                .map_err(ops_error_to_status)?;
        }

        Ok(Response::new(skill_guidance_response(guidance)))
    }

    async fn get_skill(
        &self,
        request: Request<GetSkillRequest>,
    ) -> Result<Response<SkillGuidanceResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        if req.name_or_id.trim().is_empty() {
            return Err(Status::invalid_argument("a skill's name or id is required"));
        }
        let guidance = skill_ops::get_skill_guidance(&this.node_service, &req.name_or_id)
            .await
            .map_err(ops_error_to_status)?;
        Ok(Response::new(skill_guidance_response(guidance)))
    }

    async fn reset_seed_node(
        &self,
        request: Request<ResetSeedNodeRequest>,
    ) -> Result<Response<ResetSeedNodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        // A core schema's context paths ship with its definition, not with a
        // seed template: the schema's id is the key.
        if nodespace_core::models::CoreNodeType::Schema.is_exactly(&req.node_type) {
            return reset_schema_context_paths(&this.node_service, &req).await;
        }

        let Some(template) =
            resolve_seed_template(&req.node_type, &req.seed_key).map_err(Status::internal)?
        else {
            return Ok(Response::new(ResetSeedNodeResponse::default()));
        };

        let prepared = match nodespace_core::markdown::prepare_nodes_from_template(&template) {
            Ok(p) => p,
            Err(e) => {
                return Err(Status::internal(format!(
                    "Failed to expand seed template '{}': {e}",
                    req.seed_key
                )))
            }
        };

        // Before-state summary — read regardless of dry_run, since the
        // caller needs it either way (a confirmation prompt on dry_run, an
        // audit line on the real run). The key names the template; the
        // template's fixed id names the node, archived or not.
        let existing = this
            .node_service
            .get_node(&template.id)
            .await
            .map_err(service_error_to_status)?;

        let Some(existing_node) = existing else {
            return Ok(Response::new(ResetSeedNodeResponse::default()));
        };

        // Links ship with a built-in skill's file, so only a skill has any to
        // reset.
        let shipped_links = if req.reset_links {
            Some(shipped_links_for(&template.id).map_err(|status| *status)?)
        } else {
            None
        };

        let config_summary = if req.reset_config {
            existing_node
                .properties
                .get(req.node_type.as_str())
                .cloned()
                .unwrap_or(existing_node.properties.clone())
                .to_string()
        } else {
            String::new()
        };
        let guidance_summary = if req.reset_guidance {
            let children = this
                .node_service
                .get_children(&existing_node.id)
                .await
                .map_err(service_error_to_status)?;
            format!(
                "{} guidance node(s), current preview: {:.120}",
                children.len(),
                children.first().map(|c| c.content.as_str()).unwrap_or("")
            )
        } else {
            String::new()
        };
        let links_summary = if req.reset_links {
            let current = this
                .node_service
                .current_links(&existing_node.id)
                .await
                .map_err(service_error_to_status)?;
            this.node_service
                .links_text(&current)
                .await
                .map_err(service_error_to_status)?
                .replace('\n', ", ")
        } else {
            String::new()
        };

        if req.dry_run {
            return Ok(Response::new(ResetSeedNodeResponse {
                found: true,
                config_reset: req.reset_config,
                guidance_reset: req.reset_guidance,
                config_summary,
                guidance_summary,
                links_reset: req.reset_links,
                links_summary,
                ..Default::default()
            }));
        }

        let (config_reset, guidance_reset) = this
            .node_service
            .reset_seed_node(&prepared, req.reset_config, req.reset_guidance)
            .await
            .map_err(service_error_to_status)?;
        let links_reset = match shipped_links {
            Some(links) => this
                .node_service
                .reset_links(links)
                .await
                .map_err(service_error_to_status)?,
            None => false,
        };

        Ok(Response::new(ResetSeedNodeResponse {
            found: true,
            config_reset,
            guidance_reset,
            config_summary,
            guidance_summary,
            links_reset,
            links_summary,
            ..Default::default()
        }))
    }

    async fn list_pending_seed_updates(
        &self,
        request: Request<ListPendingSeedUpdatesRequest>,
    ) -> Result<Response<PendingSeedUpdateListResponse>, Status> {
        let this = self.route(&request).await?;
        let updates = this
            .node_service
            .list_pending_seed_updates()
            .await
            .map_err(service_error_to_status)?;
        let compiled: std::collections::HashSet<String> = compiled_seed_templates()
            .map(|template| template.id)
            .collect();
        Ok(Response::new(PendingSeedUpdateListResponse {
            updates: updates
                .into_iter()
                .map(|update| {
                    let shipped_available = match update.aspect {
                        nodespace_core::models::SeedAspect::ContextPaths => {
                            shipped_core_schema(&update.node_id).is_some()
                        }
                        nodespace_core::models::SeedAspect::Links => {
                            nodespace_agent::skill_pipeline::shipped_attached_to_for(
                                &update.node_id,
                            )
                            .is_some()
                        }
                        _ => compiled.contains(&update.node_id),
                    };
                    pending_seed_update_to_proto(update, shipped_available)
                })
                .collect(),
        }))
    }

    async fn get_pending_seed_update(
        &self,
        request: Request<PendingSeedUpdateRef>,
    ) -> Result<Response<PendingSeedUpdateDetail>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let aspect = parse_seed_aspect(&req.aspect).map_err(|status| *status)?;

        // Checked before the template is resolved, so "nothing pending" is
        // told apart from "pending, but this build ships no such seed".
        if this
            .node_service
            .get_pending_seed_update(&req.node_id, aspect)
            .await
            .map_err(service_error_to_status)?
            .is_none()
        {
            return Err(no_pending_seed_update(&req.node_id, aspect));
        }
        // A core schema's context paths ship with its definition, not with
        // a seed template.
        let comparison = match aspect {
            nodespace_core::models::SeedAspect::ContextPaths => {
                let schema = shipped_context_paths_schema(&req.node_id).map_err(|s| *s)?;
                this.node_service
                    .compare_pending_context_paths_update(&schema)
                    .await
            }
            nodespace_core::models::SeedAspect::Links => {
                let links = shipped_links_for(&req.node_id).map_err(|s| *s)?;
                this.node_service.compare_pending_links_update(links).await
            }
            _ => {
                let template = prepared_seed_template(&req.node_id).map_err(|status| *status)?;
                this.node_service
                    .compare_pending_seed_update(&template, aspect)
                    .await
            }
        }
        .map_err(service_error_to_status)?
        .ok_or_else(|| no_pending_seed_update(&req.node_id, aspect))?;

        Ok(Response::new(PendingSeedUpdateDetail {
            update: Some(pending_seed_update_to_proto(comparison.update, true)),
            shipped: comparison.shipped,
            yours: comparison.yours,
        }))
    }

    async fn resolve_pending_seed_update(
        &self,
        request: Request<ResolvePendingSeedUpdateRequest>,
    ) -> Result<Response<ResolvePendingSeedUpdateResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let aspect = parse_seed_aspect(&req.aspect).map_err(|status| *status)?;
        let choice = SeedUpdateChoice::try_from(req.choice)
            .ok()
            .filter(|choice| *choice != SeedUpdateChoice::Unspecified)
            .ok_or_else(|| Status::invalid_argument("choice must be KEEP_MINE or TAKE_SHIPPED"))?;

        let update = this
            .node_service
            .get_pending_seed_update(&req.node_id, aspect)
            .await
            .map_err(service_error_to_status)?
            .ok_or_else(|| no_pending_seed_update(&req.node_id, aspect))?;

        let settled = match (choice, aspect) {
            (SeedUpdateChoice::TakeShipped, nodespace_core::models::SeedAspect::ContextPaths) => {
                let schema = shipped_context_paths_schema(&req.node_id).map_err(|s| *s)?;
                this.node_service
                    .take_context_paths_update(&schema)
                    .await
                    .map_err(service_error_to_status)?
            }
            (SeedUpdateChoice::TakeShipped, nodespace_core::models::SeedAspect::Links) => {
                let links = shipped_links_for(&req.node_id).map_err(|s| *s)?;
                this.node_service
                    .take_links_update(links)
                    .await
                    .map_err(service_error_to_status)?
            }
            (SeedUpdateChoice::TakeShipped, _) => {
                let template = prepared_seed_template(&req.node_id).map_err(|status| *status)?;
                this.node_service
                    .take_seed_update(&template, aspect)
                    .await
                    .map_err(service_error_to_status)?
            }
            _ => this
                .node_service
                .keep_seed_update(&req.node_id, aspect)
                .await
                .map_err(service_error_to_status)?,
        };
        if !settled {
            return Err(no_pending_seed_update(&req.node_id, aspect));
        }

        let shipped_available = match aspect {
            nodespace_core::models::SeedAspect::ContextPaths => {
                shipped_core_schema(&req.node_id).is_some()
            }
            nodespace_core::models::SeedAspect::Links => {
                nodespace_agent::skill_pipeline::shipped_attached_to_for(&req.node_id).is_some()
            }
            _ => compiled_seed_templates().any(|t| t.id == req.node_id),
        };
        Ok(Response::new(ResolvePendingSeedUpdateResponse {
            update: Some(pending_seed_update_to_proto(update, shipped_available)),
        }))
    }

    async fn get_children(
        &self,
        request: Request<GetChildrenRequest>,
    ) -> Result<Response<NodeListResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let children = this
            .node_service
            .get_children(&req.node_id)
            .await
            .map_err(service_error_to_status)?;

        let nodes: Vec<NodeData> = nodes_to_proto(&this.node_service, children).await?;

        let count = nodes.len() as i32;

        Ok(Response::new(NodeListResponse {
            nodes,
            count,
            collection_id: String::new(),
            match_contexts: Vec::new(),
        }))
    }

    async fn get_children_tree(
        &self,
        request: Request<GetChildrenTreeRequest>,
    ) -> Result<Response<NodeTreeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let tree = this
            .node_service
            .get_children_tree(&req.node_id)
            .await
            .map_err(service_error_to_status)?;

        Ok(Response::new(NodeTreeResponse {
            tree_json: tree.to_string(),
        }))
    }

    async fn get_roots(
        &self,
        request: Request<GetRootsRequest>,
    ) -> Result<Response<NodeListResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        // Bound like QueryNodesSimple/CountNodes: 0 means "server default",
        // not "unlimited" — an explicit large value is clamped rather than
        // allowed to return every root node in one response. A caller that
        // only needs a total, not the records, should use CountRoots
        // instead of GetRoots + counting the response.
        const DEFAULT_GET_ROOTS_LIMIT: usize = 100;
        let limit = Some(if req.limit == 0 {
            DEFAULT_GET_ROOTS_LIMIT
        } else {
            (req.limit as usize).min(MAX_ROW_LIMIT)
        });
        let offset = if req.offset == 0 {
            None
        } else {
            Some(req.offset as usize)
        };

        let roots = this
            .node_service
            .get_roots(limit, offset, false)
            .await
            .map_err(service_error_to_status)?;

        let nodes: Vec<NodeData> = nodes_to_proto(&this.node_service, roots).await?;
        let count = nodes.len() as i32;

        Ok(Response::new(NodeListResponse {
            nodes,
            count,
            collection_id: String::new(),
            match_contexts: Vec::new(),
        }))
    }

    /// Count root nodes without listing them (see `NodeSortOrder`/`CountNodes`
    /// doc comments in the proto for the rationale — a count-only path so a
    /// caller like `nodespace diagnostics` doesn't pay to transfer records it
    /// only intends to call `.len()` on).
    async fn count_roots(
        &self,
        request: Request<Empty>,
    ) -> Result<Response<CountNodesResponse>, Status> {
        let this = self.route(&request).await?;

        let count = this
            .node_service
            .count_roots(false)
            .await
            .map_err(service_error_to_status)?;

        Ok(Response::new(CountNodesResponse { count }))
    }

    async fn search_nodes(
        &self,
        request: Request<SearchRequest>,
    ) -> Result<Response<NodeListResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        // Search returns only the top-ranked results; a caller cannot page
        // past them. Refuse an offset rather than answering page one again.
        if req.offset != 0 {
            return Err(Status::invalid_argument(
                "SearchNodes does not support offset; raise limit instead",
            ));
        }

        // Clone the Arc and drop the guard immediately rather than holding the
        // read lock for the rest of this function — `include_markdown` can now
        // do real work (up to 5 subtree traversals) inside `search_semantic`,
        // and there's no reason a concurrent embedding-model swap (which needs
        // the write lock) should wait on that.
        let embedding_service = {
            let guard = this.embedding_state.read().await;
            guard
                .as_ref()
                .map(|r| Arc::clone(&r.embedding_service))
                .ok_or_else(super::assembly::embedding_model_unavailable)?
        };

        if !req.semantic {
            tracing::debug!(
                "SearchRequest.semantic=false ignored; structured query mode not yet implemented"
            );
        }

        let threshold = if req.threshold == 0.0 {
            None
        } else {
            Some(req.threshold)
        };
        let limit = if req.limit == 0 {
            None
        } else {
            Some(req.limit as usize)
        };

        let node_types = if req.node_types.is_empty() {
            None
        } else {
            Some(req.node_types)
        };

        let property_filters = if req.filters.is_empty() {
            None
        } else {
            Some(
                serde_json::from_str::<serde_json::Value>(&req.filters).map_err(|e| {
                    Status::invalid_argument(format!("Invalid filters JSON: {}", e))
                })?,
            )
        };

        // Clamp negative/oversized values rather than trusting the wire —
        // search_ops::search_semantic re-applies MAX_INCLUDE_MARKDOWN_RESULTS
        // internally regardless, but a negative i32 -> usize cast would
        // otherwise wrap to a huge number before it ever gets there.
        let include_markdown = Some(
            req.include_markdown
                .clamp(0, search_ops::MAX_INCLUDE_MARKDOWN_RESULTS as i32) as usize,
        );

        let input = SearchSemanticInput {
            query: req.query,
            threshold,
            limit,
            collection_id: req.collection_id,
            collection: req.collection,
            exclude_collections: None,
            include_markdown,
            include_archived: None,
            scope: None,
            node_types,
            property_filters,
            include_edges: None,
            graph_boost: None,
            // Embeddings cover only some types, so a free-text search by the
            // words of an issue, task or spec title would otherwise return
            // nothing for it. The keyword half finds those by title and body.
            include_title_matches: Some(true),
        };

        let output = search_ops::search_semantic(&this.node_service, &embedding_service, input)
            .await
            .map_err(ops_error_to_status)?;

        // Use the nodes search already fetched rather than re-reading each result
        // from the store by id. The re-fetch was one query and one
        // reader-connection checkout per result — work that scales with the
        // result count to reproduce rows search is already holding.
        //
        // `output.nodes` (JSON-shaped) and `output.matched_nodes` (typed) are
        // both built from the same ranked result set in the same order, but
        // matched by id rather than by index — a defensive choice that costs
        // nothing here and doesn't rely on that ordering staying in sync.
        // `output.nodes` is the only place a requested `include_markdown`
        // attachment lives; `matched_nodes` carries none of it.
        let markdown_by_id: std::collections::HashMap<&str, &str> = output
            .nodes
            .iter()
            .filter_map(|value| {
                let id = value.get("id").and_then(|v| v.as_str())?;
                let markdown = value.get("markdown").and_then(|v| v.as_str())?;
                Some((id, markdown))
            })
            .collect();

        let nodes: Vec<NodeData> = nodes_to_proto(&this.node_service, output.matched_nodes)
            .await?
            .into_iter()
            .map(|mut node_data| {
                if let Some(markdown) = markdown_by_id.get(node_data.id.as_str()) {
                    node_data.markdown = markdown.to_string();
                }
                node_data
            })
            .collect();

        let count = nodes.len() as i32;
        Ok(Response::new(NodeListResponse {
            nodes,
            count,
            collection_id: output.collection_id.unwrap_or_default(),
            match_contexts: Vec::new(),
        }))
    }

    async fn query_nodes_simple(
        &self,
        request: Request<QueryNodesSimpleRequest>,
    ) -> Result<Response<NodeListResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        // Cap at MAX_ROW_LIMIT regardless of client-requested value. Combined
        // with order_by_from_proto's always-deterministic default ordering,
        // this is what makes repeated limit/offset calls tile the full matching
        // set exactly once each instead of relying on the gRPC message-size
        // ceiling to (badly) fail an unbounded response.
        let query = NodeQuery {
            id: req.id,
            ids: None,
            mentioned_by: req.mentioned_by,
            content_contains: req.content_contains,
            title_contains: req.title_contains,
            node_type: req.node_type,
            order_by: Some(order_by_from_proto(req.order_by)),
            limit: if req.limit == 0 {
                None
            } else {
                Some((req.limit as usize).min(MAX_ROW_LIMIT))
            },
            offset: if req.offset == 0 {
                None
            } else {
                Some(req.offset as usize)
            },
            include_archived: req.include_archived,
        };

        let queried_type = query.node_type.clone();
        let content_filter = query.content_contains.clone();
        let nodes = this
            .node_service
            .query_nodes_simple(query)
            .await
            .map_err(service_error_to_status)?;

        // Project to the queried type's scope (ADR-078) so a base-type query
        // returns rows carrying that type's fields and nothing else, whatever
        // their concrete type. Applied here rather than in the service, since
        // this is a boundary results leave by and cannot be written back
        // through. A client that keeps one copy of each node asks for them at
        // their own scope instead: a projection must never replace that copy.
        let nodes = if req.own_scope {
            nodes
        } else {
            this.node_service
                .project_nodes_to_scope(nodes, queried_type.as_deref())
                .await
                .map_err(service_error_to_status)?
        };

        let proto_nodes: Vec<NodeData> = nodes_to_proto(&this.node_service, nodes).await?;
        let count = proto_nodes.len() as i32;

        let match_contexts = if req.with_root {
            match_contexts_with(&proto_nodes, content_filter.as_deref(), |node| {
                root_of(&this.node_service, node)
            })
            .await
        } else {
            Vec::new()
        };

        Ok(Response::new(NodeListResponse {
            nodes: proto_nodes,
            count,
            collection_id: String::new(),
            match_contexts,
        }))
    }

    /// Count nodes matching the same filter shape as `QueryNodesSimple`
    /// without transferring the matching records — a caller like `nodespace
    /// diagnostics` that only needs a total should use this instead of
    /// `QueryNodesSimple` + counting the response, which pays to materialize
    /// and transfer up to `MAX_ROW_LIMIT` full records purely
    /// to call `.len()`.
    async fn count_nodes(
        &self,
        request: Request<QueryNodesSimpleRequest>,
    ) -> Result<Response<CountNodesResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        // limit/offset/order_by are meaningless for a scalar count —
        // deliberately dropped here rather than threaded through.
        let query = NodeQuery {
            id: req.id,
            ids: None,
            mentioned_by: req.mentioned_by,
            content_contains: req.content_contains,
            title_contains: req.title_contains,
            node_type: req.node_type,
            order_by: None,
            limit: None,
            offset: None,
            include_archived: req.include_archived,
        };

        let count = this
            .node_service
            .count_nodes(query)
            .await
            .map_err(service_error_to_status)?;

        Ok(Response::new(CountNodesResponse { count }))
    }

    async fn execute_query(
        &self,
        request: Request<ExecuteQueryRequest>,
    ) -> Result<Response<NodeListResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let filters = match req.filters_json.as_deref() {
            Some(raw) if !raw.is_empty() => serde_json::from_str(raw)
                .map_err(|e| Status::invalid_argument(format!("invalid filters_json: {e}")))?,
            _ => Vec::new(),
        };
        let sorting = match req.sorting_json.as_deref() {
            Some(raw) if !raw.is_empty() => Some(
                serde_json::from_str(raw)
                    .map_err(|e| Status::invalid_argument(format!("invalid sorting_json: {e}")))?,
            ),
            _ => None,
        };

        // Cap at MAX_ROW_LIMIT regardless of client-requested value — matches
        // the scale of ExecuteQueryInput's own default (50) while still
        // allowing large explicit pulls, without letting a client request an
        // unbounded scan.
        let target_type = req.target_type.clone();
        let own_scope = req.own_scope;
        let input = query_ops::ExecuteQueryInput {
            target_type: req.target_type,
            filters,
            sorting,
            limit: if req.limit == 0 {
                None
            } else {
                Some((req.limit as usize).min(MAX_ROW_LIMIT))
            },
        };

        let nodes = query_ops::execute_query_nodes(&this.node_service, input)
            .await
            .map_err(ops_error_to_status)?;

        // Project to the queried type's scope (ADR-078), same as
        // `query_nodes_simple` — this is the RPC behind `nodespace query` and
        // the playbook query paths, so without it a base-scoped query returns
        // subtype instances still carrying their own buckets. The filters and
        // the sorting were evaluated at the target type's scope whichever
        // shape the rows leave in.
        let nodes = if own_scope {
            nodes
        } else {
            this.node_service
                .project_nodes_to_scope(nodes, Some(target_type.as_str()))
                .await
                .map_err(service_error_to_status)?
        };

        let proto_nodes: Vec<NodeData> = nodes_to_proto(&this.node_service, nodes).await?;
        let count = proto_nodes.len() as i32;

        Ok(Response::new(NodeListResponse {
            nodes: proto_nodes,
            count,
            collection_id: String::new(),
            match_contexts: Vec::new(),
        }))
    }

    /// Count the nodes matching `ExecuteQuery`'s filter shape without
    /// transferring them — what the query editor's preview asks. Counting the
    /// `ExecuteQuery` response instead would both materialize every match and
    /// saturate the answer at `MAX_ROW_LIMIT`.
    ///
    /// No scope projection here, unlike `execute_query`: projection reshapes
    /// each returned node's property buckets, and a scalar has no buckets to
    /// reshape. It does not change *which* rows match, so the total is the same
    /// either way.
    async fn count_query(
        &self,
        request: Request<ExecuteQueryRequest>,
    ) -> Result<Response<CountNodesResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let filters = match req.filters_json.as_deref() {
            Some(raw) if !raw.is_empty() => serde_json::from_str(raw)
                .map_err(|e| Status::invalid_argument(format!("invalid filters_json: {e}")))?,
            _ => Vec::new(),
        };

        // sorting_json/limit are meaningless for a scalar count — deliberately
        // dropped here rather than threaded through, matching `count_nodes`.
        // Dropping the limit is the point: it is the ceiling the caller is
        // asking this RPC to see past.
        //
        // This makes it the one query RPC that does not clamp to MAX_ROW_LIMIT,
        // so a filter with no usable index scans the full table. That is the
        // accepted trade, not an oversight: COUNT(*) hydrates nothing, so it is
        // far cheaper than the 500-row materialization it replaces, and the
        // store is a local single-user SQLite file. Do not "fix" this by
        // reinstating a cap — a capped count silently reports the cap as the
        // total, which is the saturation bug this RPC exists to remove.
        let input = query_ops::ExecuteQueryInput {
            target_type: req.target_type,
            filters,
            sorting: None,
            limit: None,
        };

        let count = query_ops::count_query(&this.node_service, input)
            .await
            .map_err(ops_error_to_status)?;

        Ok(Response::new(CountNodesResponse { count }))
    }

    async fn run_saved_query(
        &self,
        request: Request<RunSavedQueryRequest>,
    ) -> Result<Response<RunSavedQueryResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let filters = match req.filters_json.as_deref() {
            Some(raw) if !raw.is_empty() => serde_json::from_str(raw)
                .map_err(|e| Status::invalid_argument(format!("invalid filters_json: {e}")))?,
            _ => Vec::new(),
        };
        let input = query_ops::RunSavedQueryInput {
            query: req.query,
            filters,
            limit: (req.limit != 0).then_some(req.limit as usize),
            // A stored limit is capped like a requested one. An item read
            // with its context is a read of its own, so fewer come back.
            max_rows: Some(if req.with_context {
                node_context_ops::MAX_CONTEXT_ITEMS
            } else {
                MAX_ROW_LIMIT
            }),
        };

        let run = query_ops::run_saved_query_nodes(&this.node_service, input)
            .await
            .map_err(ops_error_to_status)?;
        let limit_reached = run.nodes.len() >= run.limit;
        let permitted_unresolved = run.unresolved as i32;

        if req.with_context {
            // Each item is read by its id, as a context read reads it: at its
            // own type's scope, with what its type's context paths reach.
            let paths: Vec<nodespace_types::RelationshipPath> = match req.paths_json.as_deref() {
                Some(raw) if !raw.is_empty() => serde_json::from_str(raw)
                    .map_err(|e| Status::invalid_argument(format!("invalid paths_json: {e}")))?,
                _ => Vec::new(),
            };
            let context = node_context_ops::read_node_contexts(
                &this.node_service,
                run.nodes,
                &run.query_id,
                &paths,
                body_depth(req.depth),
            )
            .await
            .map_err(ops_error_to_status)?;
            let mut items = Vec::with_capacity(context.items.len());
            for item in context.items {
                items.push(ContextItem {
                    node: Some(context_node_to_proto(&this.node_service, item.node).await?),
                    body: body_to_proto(&this.node_service, item.body).await?,
                    paths: path_nodes_to_proto(&this.node_service, item.paths).await?,
                    skills: item
                        .attached
                        .skills
                        .into_iter()
                        .map(|attached| ContextItemSkill {
                            skill_id: attached.skill.id,
                            attached_to: attached.attached_to,
                            matched_queries: matched_queries_to_proto(attached.matched_queries),
                        })
                        .collect(),
                    version: item.version,
                });
            }
            let (skills, schemas) = attached_skills_to_proto(context.attached);
            return Ok(Response::new(RunSavedQueryResponse {
                nodes: Vec::new(),
                count: items.len() as i32,
                skills,
                schemas,
                items,
                limit_reached,
                permitted_unresolved,
            }));
        }

        // Projected to the query's own type's scope, as `execute_query` does.
        let nodes = this
            .node_service
            .project_nodes_to_scope(run.nodes, Some(run.target_type.as_str()))
            .await
            .map_err(service_error_to_status)?;

        let proto_nodes: Vec<NodeData> = nodes_to_proto(&this.node_service, nodes).await?;
        let count = proto_nodes.len() as i32;

        // What the query hands over to whoever works its result.
        let attached = node_context_ops::attached_skills(
            &this.node_service,
            std::slice::from_ref(&run.query_id),
        )
        .await
        .map_err(ops_error_to_status)?;
        let (skills, schemas) = attached_skills_to_proto(attached);

        Ok(Response::new(RunSavedQueryResponse {
            nodes: proto_nodes,
            count,
            skills,
            schemas,
            items: Vec::new(),
            limit_reached,
            permitted_unresolved,
        }))
    }

    async fn mention_autocomplete(
        &self,
        request: Request<MentionAutocompleteRequest>,
    ) -> Result<Response<NodeListResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        // Zero means "default"; anything else is capped like the other list RPCs.
        let limit = if req.limit == 0 {
            None
        } else {
            Some((req.limit as usize).min(MAX_ROW_LIMIT))
        };

        let nodes = this
            .node_service
            .mention_autocomplete(&req.query, limit)
            .await
            .map_err(service_error_to_status)?;

        let proto_nodes: Vec<NodeData> = nodes_to_proto(&this.node_service, nodes).await?;
        let count = proto_nodes.len() as i32;

        Ok(Response::new(NodeListResponse {
            nodes: proto_nodes,
            count,
            collection_id: String::new(),
            match_contexts: Vec::new(),
        }))
    }

    async fn move_node(
        &self,
        request: Request<MoveNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        // Normalize "" to None: both unset and empty-string mean "move to root".
        let new_parent = req.new_parent_id.filter(|s| !s.is_empty());

        use crate::nodespace::move_node_request::Position as MovePos;
        let position = match req.position {
            Some(MovePos::Beginning(_)) => InsertPosition::Beginning,
            Some(MovePos::End(_)) => InsertPosition::End,
            Some(MovePos::After(ref id)) => InsertPosition::After(id.as_str()),
            None => InsertPosition::End,
        };

        let (node, placement) = this
            .node_service
            .move_node(&req.node_id, req.version, new_parent.as_deref(), position)
            .await
            .map_err(service_error_to_status)?;
        let placement = new_parent
            .as_deref()
            .zip(placement.as_ref())
            .map(|(parent_id, placement)| child_placement_to_proto(parent_id, placement));

        let node_type = node.node_type.clone();
        Ok(Response::new(NodeResponse {
            skill_comparison: None,
            node_id: node.id.clone(),
            node_type,
            node_data: Some(node_to_proto_collapsed(&this.node_service, node).await?),
            placement,
        }))
    }

    async fn reorder_node(
        &self,
        request: Request<ReorderNodeRequest>,
    ) -> Result<Response<ReorderNodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        use crate::nodespace::reorder_node_request::Position as ReorderPos;
        let position = match req.position {
            Some(ReorderPos::Beginning(_)) => InsertPosition::Beginning,
            Some(ReorderPos::End(_)) => InsertPosition::End,
            Some(ReorderPos::After(ref id)) => InsertPosition::After(id.as_str()),
            None => InsertPosition::End,
        };

        this.node_service
            .reorder_node(&req.node_id, req.version, position)
            .await
            .map_err(service_error_to_status)?;

        Ok(Response::new(ReorderNodeResponse {}))
    }

    async fn move_children_to_parent(
        &self,
        request: Request<MoveChildrenToParentRequest>,
    ) -> Result<Response<MoveChildrenToParentResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let children: Vec<(String, i64)> = req
            .children
            .into_iter()
            .map(|c| (c.node_id, c.version))
            .collect();

        let updated = this
            .node_service
            .move_children_to_parent(&req.new_parent_id, &children)
            .await
            .map_err(service_error_to_status)?;

        let orders = updated
            .iter()
            .map(|(node, order)| crate::nodespace::SiblingOrder {
                node_id: node.id.clone(),
                order: *order,
            })
            .collect();
        let nodes = updated.into_iter().map(|(node, _)| node).collect();
        let children_proto = nodes_to_proto(&this.node_service, nodes).await?;

        Ok(Response::new(MoveChildrenToParentResponse {
            children: children_proto,
            orders,
        }))
    }

    async fn create_mention(
        &self,
        request: Request<CreateMentionRequest>,
    ) -> Result<Response<MentionResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        this.node_service
            .create_mention(&req.mentioning_node_id, &req.mentioned_node_id)
            .await
            .map_err(service_error_to_status)?;
        Ok(Response::new(MentionResponse {
            mentioning_node_id: req.mentioning_node_id,
            mentioned_node_id: req.mentioned_node_id,
        }))
    }

    async fn delete_mention(
        &self,
        request: Request<DeleteMentionRequest>,
    ) -> Result<Response<MentionResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        this.node_service
            .remove_mention(&req.mentioning_node_id, &req.mentioned_node_id)
            .await
            .map_err(service_error_to_status)?;
        Ok(Response::new(MentionResponse {
            mentioning_node_id: req.mentioning_node_id,
            mentioned_node_id: req.mentioned_node_id,
        }))
    }

    async fn get_outgoing_mentions(
        &self,
        request: Request<MentionTargetRequest>,
    ) -> Result<Response<MentionIdsResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let ids = this
            .node_service
            .get_mentions(&req.node_id)
            .await
            .map_err(service_error_to_status)?;
        Ok(Response::new(MentionIdsResponse { node_ids: ids }))
    }

    async fn get_incoming_mentions(
        &self,
        request: Request<MentionTargetRequest>,
    ) -> Result<Response<MentionIdsResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let ids = this
            .node_service
            .get_mentioned_by(&req.node_id)
            .await
            .map_err(service_error_to_status)?;
        Ok(Response::new(MentionIdsResponse { node_ids: ids }))
    }

    async fn get_mentioning_roots(
        &self,
        request: Request<MentionTargetRequest>,
    ) -> Result<Response<NodeReferenceListResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let refs = this
            .node_service
            .get_mentioning_containers(&req.node_id)
            .await
            .map_err(service_error_to_status)?;

        let references = refs
            .into_iter()
            .map(|r| NodeReference {
                id: r.id,
                title: r.title,
                node_type: r.node_type,
            })
            .collect();

        Ok(Response::new(NodeReferenceListResponse { references }))
    }

    async fn get_daemon_version(
        &self,
        _request: Request<GetDaemonVersionRequest>,
    ) -> Result<Response<GetDaemonVersionResponse>, Status> {
        // The daemon's own compiled version and supported extension ids — not
        // database-scoped, so no routing. Every impl a daemon builds carries the
        // same set.
        Ok(Response::new(GetDaemonVersionResponse {
            version: env!("CARGO_PKG_VERSION").to_string(),
            supported_extensions: self.supported_extensions.clone(),
            binary_version: self.binary_version.clone(),
        }))
    }

    async fn get_daemon_memory(
        &self,
        _request: Request<GetDaemonMemoryRequest>,
    ) -> Result<Response<GetDaemonMemoryResponse>, Status> {
        // The daemon's own process footprint — not database-scoped, so no routing.
        //
        // Refresh only this PID rather than the whole process table: the figure
        // we want is one process's, and a full refresh walks every process on
        // the machine for nothing.
        //
        // The `System` is built per call rather than cached on `self`: it
        // refreshes through `&mut`, so keeping one would need a mutex, would
        // hold this process's `stat` handle open for the daemon's lifetime on
        // Linux, and would retain stale state between infrequent diagnostics
        // runs. `System::new()` allocates an empty struct — unlike
        // `new_all()`, it walks nothing.
        //
        // `remove_dead_processes: false` because it can only ever drop
        // processes included in this update — here, the live process asking
        // the question. `true` would be equivalent; `false` says so.
        let pid = sysinfo::get_current_pid().ok();
        let rss_bytes = pid.and_then(|pid| {
            let mut sys = sysinfo::System::new();
            sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), false);
            // `memory()` is the resident set size; `virtual_memory()` would be
            // VSZ, which is not what the report means by "memory".
            sys.process(pid).map(|proc| proc.memory())
        });

        // Left unset when the platform would not report it, so the CLI can say
        // "unknown" instead of printing a 0 no live process could ever have.
        Ok(Response::new(GetDaemonMemoryResponse { rss_bytes }))
    }

    async fn create_relationship(
        &self,
        request: Request<CreateRelationshipRequest>,
    ) -> Result<Response<CreateRelationshipResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let edge_data =
            match req.edge_data_json.as_deref() {
                Some(raw) if !raw.is_empty() => Some(serde_json::from_str(raw).map_err(|e| {
                    Status::invalid_argument(format!("invalid edge_data_json: {e}"))
                })?),
                _ => None,
            };

        let input = rel_ops::CreateRelInput {
            source_id: req.source_id,
            relationship_name: req.relationship_name,
            target_id: req.target_id,
            edge_data,
        };

        let output = rel_ops::create_relationship(&this.node_service, input)
            .await
            .map_err(ops_error_to_status)?;

        Ok(Response::new(CreateRelationshipResponse {
            source_id: output.source_id,
            relationship_name: output.relationship_name,
            target_id: output.target_id,
            replaced: output
                .replaced
                .into_iter()
                .map(|edge| RelationshipEdge {
                    source_id: edge.source_id,
                    relationship_name: edge.relationship_name,
                    target_id: edge.target_id,
                })
                .collect(),
        }))
    }

    async fn delete_relationship(
        &self,
        request: Request<DeleteRelationshipRequest>,
    ) -> Result<Response<DeleteRelationshipResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let input = rel_ops::DeleteRelInput {
            source_id: req.source_id,
            relationship_name: req.relationship_name,
            target_id: req.target_id,
        };

        let deleted = rel_ops::delete_relationship(&this.node_service, input)
            .await
            .map_err(ops_error_to_status)?;

        Ok(Response::new(DeleteRelationshipResponse { deleted }))
    }

    async fn update_relationship_properties(
        &self,
        request: Request<UpdateRelationshipPropertiesRequest>,
    ) -> Result<Response<UpdateRelationshipPropertiesResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let properties: serde_json::Value = serde_json::from_str(&req.properties_json)
            .map_err(|e| Status::invalid_argument(format!("invalid properties_json: {e}")))?;

        let input = rel_ops::UpdateRelPropsInput {
            source_id: req.source_id,
            relationship_name: req.relationship_name,
            target_id: req.target_id,
            properties,
        };

        rel_ops::update_relationship_properties(&this.node_service, input)
            .await
            .map_err(ops_error_to_status)?;

        Ok(Response::new(UpdateRelationshipPropertiesResponse {}))
    }

    async fn get_related_nodes(
        &self,
        request: Request<GetRelatedNodesRequest>,
    ) -> Result<Response<GetRelatedNodesResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        if req.direction != "in" && req.direction != "out" {
            return Err(Status::invalid_argument("direction must be 'in' or 'out'"));
        }

        let input = rel_ops::GetRelatedInput {
            node_id: req.node_id,
            relationship_name: req.relationship_name,
            direction: req.direction,
        };

        let output = rel_ops::get_related_nodes(&this.node_service, input)
            .await
            .map_err(ops_error_to_status)?;

        let related_nodes_json = serde_json::to_string(&output.related_nodes)
            .map_err(|e| Status::internal(format!("failed to serialize related_nodes: {e}")))?;

        Ok(Response::new(GetRelatedNodesResponse {
            node_id: output.node_id,
            relationship_name: output.relationship_name,
            direction: output.direction,
            related_nodes_json,
            count: output.count as i32,
        }))
    }

    async fn get_node_relationships(
        &self,
        request: Request<GetNodeRelationshipsRequest>,
    ) -> Result<Response<GetNodeRelationshipsResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let output = rel_ops::get_node_relationships(&this.node_service, &req.node_id)
            .await
            .map_err(ops_error_to_status)?;

        let relationships_json = serde_json::to_string(&output)
            .map_err(|e| Status::internal(format!("failed to serialize relationships: {e}")))?;

        Ok(Response::new(GetNodeRelationshipsResponse {
            relationships_json,
        }))
    }

    async fn update_task_node(
        &self,
        request: Request<UpdateTaskNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let update = TaskNodeUpdate {
            status: req.status.as_deref().map(TaskStatus::from_value),
            priority: optional_priority_clear(req.priority),
            due_date: parse_optional_timestamp(req.due_date, "due_date")
                .map_err(Status::invalid_argument)?,
            started_at: parse_optional_timestamp(req.started_at, "started_at")
                .map_err(Status::invalid_argument)?,
            completed_at: parse_optional_timestamp(req.completed_at, "completed_at")
                .map_err(Status::invalid_argument)?,
        };

        match this
            .node_service
            .update_task_node(&req.node_id, req.version, update)
            .await
        {
            Ok(node) => Ok(Response::new(node_response(node))),
            Err(e) => Err(typed_update_error_to_status(&this.node_service, e).await),
        }
    }

    async fn update_person_node(
        &self,
        request: Request<UpdatePersonNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let update = PersonNodeUpdate {
            first_name: optional_string_clear(req.first_name),
            last_name: optional_string_clear(req.last_name),
            email: optional_string_clear(req.email),
        };

        match this
            .node_service
            .update_person_node(&req.node_id, req.version, update)
            .await
        {
            Ok(node) => Ok(Response::new(node_response(node))),
            Err(e) => Err(typed_update_error_to_status(&this.node_service, e).await),
        }
    }

    async fn update_project_node(
        &self,
        request: Request<UpdateProjectNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let update = ProjectNodeUpdate {
            status: req.status.as_deref().map(ProjectStatus::from_value),
            priority: optional_priority_clear(req.priority),
            start_date: parse_optional_timestamp(req.start_date, "start_date")
                .map_err(Status::invalid_argument)?,
            end_date: parse_optional_timestamp(req.end_date, "end_date")
                .map_err(Status::invalid_argument)?,
        };

        match this
            .node_service
            .update_project_node(&req.node_id, req.version, update)
            .await
        {
            Ok(node) => Ok(Response::new(node_response(node))),
            Err(e) => Err(typed_update_error_to_status(&this.node_service, e).await),
        }
    }

    async fn update_issue_node(
        &self,
        request: Request<UpdateIssueNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let update: IssueNodeUpdate = serde_json::from_str(&req.update_json)
            .map_err(|e| Status::invalid_argument(format!("Invalid issue update: {e}")))?;

        match this
            .node_service
            .update_issue_node(&req.node_id, req.version, update)
            .await
        {
            Ok(node) => Ok(Response::new(node_response(node))),
            Err(e) => Err(typed_update_error_to_status(&this.node_service, e).await),
        }
    }

    async fn update_software_project_node(
        &self,
        request: Request<UpdateSoftwareProjectNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let update: SoftwareProjectNodeUpdate =
            serde_json::from_str(&req.update_json).map_err(|e| {
                Status::invalid_argument(format!("Invalid software-project update: {e}"))
            })?;

        match this
            .node_service
            .update_software_project_node(&req.node_id, req.version, update)
            .await
        {
            Ok(node) => Ok(Response::new(node_response(node))),
            Err(e) => Err(typed_update_error_to_status(&this.node_service, e).await),
        }
    }

    async fn update_spec_node(
        &self,
        request: Request<UpdateSpecNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let update: SpecNodeUpdate = serde_json::from_str(&req.update_json)
            .map_err(|e| Status::invalid_argument(format!("Invalid spec update: {e}")))?;

        match this
            .node_service
            .update_spec_node(&req.node_id, req.version, update)
            .await
        {
            Ok(node) => Ok(Response::new(node_response(node))),
            Err(e) => Err(typed_update_error_to_status(&this.node_service, e).await),
        }
    }

    async fn update_decision_node(
        &self,
        request: Request<UpdateDecisionNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let update: DecisionNodeUpdate = serde_json::from_str(&req.update_json)
            .map_err(|e| Status::invalid_argument(format!("Invalid decision update: {e}")))?;

        match this
            .node_service
            .update_decision_node(&req.node_id, req.version, update)
            .await
        {
            Ok(node) => Ok(Response::new(node_response(node))),
            Err(e) => Err(typed_update_error_to_status(&this.node_service, e).await),
        }
    }

    async fn update_query_node(
        &self,
        request: Request<UpdateQueryNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let update: QueryNodeUpdate = serde_json::from_str(&req.update_json)
            .map_err(|e| Status::invalid_argument(format!("Invalid query update: {e}")))?;

        match this
            .node_service
            .update_query_node(&req.node_id, req.version, update)
            .await
        {
            Ok(node) => Ok(Response::new(node_response(node))),
            Err(e) => Err(typed_update_error_to_status(&this.node_service, e).await),
        }
    }

    async fn update_play_node(
        &self,
        request: Request<UpdatePlayNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let update: PlayNodeUpdate = serde_json::from_str(&req.update_json)
            .map_err(|e| Status::invalid_argument(format!("Invalid play update: {e}")))?;

        match this
            .node_service
            .update_play_node(&req.node_id, req.version, update)
            .await
        {
            Ok(node) => Ok(Response::new(node_response(node))),
            Err(e) => Err(typed_update_error_to_status(&this.node_service, e).await),
        }
    }

    async fn update_collection_node(
        &self,
        request: Request<UpdateCollectionNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let update: CollectionNodeUpdate = serde_json::from_str(&req.update_json)
            .map_err(|e| Status::invalid_argument(format!("Invalid collection update: {e}")))?;

        match this
            .node_service
            .update_collection_node(&req.node_id, req.version, update)
            .await
        {
            Ok(node) => Ok(Response::new(node_response(node))),
            Err(e) => Err(typed_update_error_to_status(&this.node_service, e).await),
        }
    }

    async fn update_skill_node(
        &self,
        request: Request<UpdateSkillNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let update: SkillNodeUpdate = serde_json::from_str(&req.update_json)
            .map_err(|e| Status::invalid_argument(format!("Invalid skill update: {e}")))?;

        // Read before the write, as `update_node` does: the comparison runs
        // only when the write changed what the skill is found by.
        let before = if req.compare_skills {
            this.node_service
                .get_node(&req.node_id)
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        match this
            .node_service
            .update_skill_node(&req.node_id, req.version, update)
            .await
        {
            Ok(node) => {
                let skill_comparison = match before {
                    Some(before) => this.skill_comparison(Some(&before), &node).await,
                    None => None,
                };
                Ok(Response::new(NodeResponse {
                    skill_comparison,
                    ..node_response(node)
                }))
            }
            Err(e) => Err(typed_update_error_to_status(&this.node_service, e).await),
        }
    }

    async fn update_database_settings_node(
        &self,
        request: Request<UpdateDatabaseSettingsNodeRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let update: DatabaseSettingsNodeUpdate =
            serde_json::from_str(&req.update_json).map_err(|e| {
                Status::invalid_argument(format!("Invalid database-settings update: {e}"))
            })?;

        match this
            .node_service
            .update_database_settings_node(&req.node_id, req.version, update)
            .await
        {
            Ok(node) => Ok(Response::new(node_response(node))),
            Err(e) => Err(typed_update_error_to_status(&this.node_service, e).await),
        }
    }

    // -- Local identity (ADR-037) ---------------------------------

    async fn get_local_person(
        &self,
        request: Request<Empty>,
    ) -> Result<Response<OptionalNodeResponse>, Status> {
        let this = self.route(&request).await?;

        let person = this
            .node_service
            .get_local_person()
            .await
            .map_err(service_error_to_status)?;
        Ok(Response::new(optional_person_response(person)))
    }

    async fn get_current_person(
        &self,
        request: Request<Empty>,
    ) -> Result<Response<OptionalNodeResponse>, Status> {
        let this = self.route(&request).await?;

        let person = this
            .node_service
            .current_person()
            .await
            .map_err(service_error_to_status)?;
        Ok(Response::new(optional_person_response(person)))
    }

    async fn set_local_person_identity(
        &self,
        request: Request<SetLocalPersonIdentityRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let node = this
            .node_service
            .set_local_person_identity(&req.first_name, &req.last_name, &req.email)
            .await
            .map_err(service_error_to_status)?;

        let node_type = node.node_type.clone();
        let node_id = node.id.clone();
        Ok(Response::new(NodeResponse {
            skill_comparison: None,
            placement: None,
            node_id,
            node_type,
            node_data: Some(node_to_proto(node)),
        }))
    }

    // -- Batch operations ----------------------------------------------------

    async fn get_nodes_batch(
        &self,
        request: Request<GetNodesBatchRequest>,
    ) -> Result<Response<GetNodesBatchResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        if req.node_ids.is_empty() {
            return Err(Status::invalid_argument("node_ids cannot be empty"));
        }
        if req.node_ids.len() > MAX_BATCH_SIZE {
            return Err(Status::invalid_argument(format!(
                "Batch size exceeds maximum of {} (got {})",
                MAX_BATCH_SIZE,
                req.node_ids.len()
            )));
        }

        let id_refs: Vec<&str> = req.node_ids.iter().map(String::as_str).collect();
        let fetched = this
            .node_service
            .get_nodes(&id_refs)
            .await
            .map_err(service_error_to_status)?;

        let fetched_ids: std::collections::HashSet<String> =
            fetched.iter().map(|n| n.id.clone()).collect();
        let not_found: Vec<String> = req
            .node_ids
            .iter()
            .filter(|id| !fetched_ids.contains(*id))
            .cloned()
            .collect();

        let nodes: Vec<NodeData> = nodes_to_proto(&this.node_service, fetched).await?;
        let count = nodes.len() as i32;

        Ok(Response::new(GetNodesBatchResponse {
            nodes,
            not_found,
            count,
        }))
    }

    async fn update_nodes_batch(
        &self,
        request: Request<UpdateNodesBatchRequest>,
    ) -> Result<Response<UpdateNodesBatchResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        if req.updates.is_empty() {
            return Err(Status::invalid_argument("updates cannot be empty"));
        }
        if req.updates.len() > MAX_BATCH_SIZE {
            return Err(Status::invalid_argument(format!(
                "Batch size exceeds maximum of {} (got {})",
                MAX_BATCH_SIZE,
                req.updates.len()
            )));
        }

        let mut updated = Vec::new();
        let mut failed = Vec::new();
        // Each updated node as it was before its first update in the batch,
        // for the comparison after the batch. A failed read skips the
        // comparison for that node, never the write.
        let mut before_batch: Vec<Node> = Vec::new();

        for item in req.updates {
            if req.compare_skills && !before_batch.iter().any(|n| n.id == item.node_id) {
                if let Ok(Some(node)) = this.node_service.get_node(&item.node_id).await {
                    before_batch.push(node);
                }
            }
            let version = match item.version {
                Some(v) => v,
                None => {
                    tracing::warn!(
                        node_id = %item.node_id,
                        "OCC bypassed: version not provided for batch update (race condition possible)"
                    );
                    match this.node_service.get_node(&item.node_id).await {
                        Ok(Some(node)) => node.version,
                        Ok(None) => {
                            failed.push(BatchUpdateFailure {
                                node_id: item.node_id.clone(),
                                error: format!("Node '{}' not found", item.node_id),
                            });
                            continue;
                        }
                        Err(e) => {
                            failed.push(BatchUpdateFailure {
                                node_id: item.node_id.clone(),
                                error: e.to_string(),
                            });
                            continue;
                        }
                    }
                }
            };

            let props = match item.properties {
                Some(ref s) => match parse_properties(s) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        failed.push(BatchUpdateFailure {
                            node_id: item.node_id.clone(),
                            error: format!("invalid properties JSON: {e}"),
                        });
                        continue;
                    }
                },
                None => None,
            };

            let node_update = NodeUpdate {
                content: item.content,
                node_type: item.node_type,
                properties: props,
                title: None,
                lifecycle_status: None,
                unset_properties: item.unset_properties,
            };

            match this
                .node_service
                .update_node(&item.node_id, version, node_update)
                .await
            {
                Ok(_) => updated.push(item.node_id),
                Err(e) => {
                    failed.push(BatchUpdateFailure {
                        node_id: item.node_id,
                        error: e.to_string(),
                    });
                }
            }
        }

        // Compared after every write, so a skill is listed against what the
        // batch saved for the others too.
        let mut skill_comparisons = Vec::new();
        for before in before_batch
            .iter()
            .filter(|before| updated.contains(&before.id))
        {
            let Ok(Some(after)) = this.node_service.get_node(&before.id).await else {
                continue;
            };
            if let Some(comparison) = this.skill_comparison(Some(before), &after).await {
                skill_comparisons.push(BatchSkillComparison {
                    node_id: before.id.clone(),
                    comparison: Some(comparison),
                });
            }
        }

        let count = updated.len() as i32;
        Ok(Response::new(UpdateNodesBatchResponse {
            updated,
            failed,
            count,
            skill_comparisons,
        }))
    }

    // -- Schemas ---------------------------------------------------------------

    async fn get_all_schemas(
        &self,
        request: Request<GetAllSchemasRequest>,
    ) -> Result<Response<SchemaListResponse>, Status> {
        let this = self.route(&request).await?;
        let schemas = this
            .node_service
            .get_all_schemas()
            .await
            .map_err(service_error_to_status)?;

        let schemas_json = schemas
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<Vec<_>, _>>()
            .map_err(schema_encode_error)?;

        Ok(Response::new(SchemaListResponse { schemas_json }))
    }

    async fn get_schema_definition(
        &self,
        request: Request<GetSchemaDefinitionRequest>,
    ) -> Result<Response<SchemaResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        // Distinguish "not a schema" from "absent" for accurate statuses.
        let schema = match this
            .node_service
            .get_schema_node(&req.schema_id)
            .await
            .map_err(service_error_to_status)?
        {
            Some(mut schema) => {
                // Report the EFFECTIVE field set, not just the schema's own
                // directly-declared fields (ADR-078). An extending schema's
                // inherited fields are declared by an ancestor, so a raw read
                // would show an agent or the CLI an `issue` with only
                // `severity` and no `status` — the schema-comprehension
                // failure this resolver exists to prevent.
                //
                // The two lists stay apart (ADR-112): `fields` holds the
                // shipped fields of the chain and `custom_fields` the ones
                // users added to it, each field in exactly one of them.
                (schema.fields, schema.custom_fields) = this
                    .node_service
                    .resolve_field_lists(&req.schema_id)
                    .await
                    .map_err(service_error_to_status)?;
                // Relationships likewise: an inherited relationship is as
                // traversable from an instance as an own one. The parent
                // stays where the schema carries it, in `extends`.
                schema.relationships = this
                    .node_service
                    .resolve_relationships(&req.schema_id)
                    .await
                    .map_err(service_error_to_status)?
                    .0;
                // And the context paths: a type's are its ancestors' and
                // then its own, which is what a context read follows.
                schema.context_paths = this
                    .node_service
                    .resolve_context_paths(&req.schema_id)
                    .await
                    .map_err(service_error_to_status)?
                    .into_iter()
                    .map(|(path, _)| path)
                    .collect();
                schema
            }
            None => {
                // Absent id → fetch_node's NotFound; present non-schema node →
                // failed_precondition; present schema node that failed to parse
                // → internal (a stored-data bug, not a caller error).
                let node = fetch_node(&this.node_service, &req.schema_id).await?;
                if nodespace_core::models::CoreNodeType::Schema.is_exactly(&node.node_type) {
                    return Err(Status::internal(format!(
                        "Schema node '{}' exists but could not be parsed as a schema definition",
                        req.schema_id
                    )));
                }
                return Err(Status::failed_precondition(format!(
                    "Node '{}' is not a schema (type={})",
                    req.schema_id, node.node_type
                )));
            }
        };
        Ok(Response::new(SchemaResponse {
            schema_json: serde_json::to_string(&schema).map_err(schema_encode_error)?,
        }))
    }

    async fn create_schema(
        &self,
        request: Request<SchemaParamsRequest>,
    ) -> Result<Response<SchemaResultResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let params: serde_json::Value = serde_json::from_str(&req.params_json)
            .map_err(|e| Status::invalid_argument(format!("invalid params_json: {e}")))?;
        let params = nodespace_core::schema::parse_create_schema_params(params)
            .map_err(markdown_error_to_status)?;

        let output = nodespace_core::schema::create_schema(&this.node_service, params)
            .await
            .map_err(markdown_error_to_status)?;

        Ok(Response::new(SchemaResultResponse {
            result_json: serde_json::to_string(&output).map_err(schema_encode_error)?,
        }))
    }

    async fn update_schema(
        &self,
        request: Request<SchemaParamsRequest>,
    ) -> Result<Response<SchemaResultResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let params: serde_json::Value = serde_json::from_str(&req.params_json)
            .map_err(|e| Status::invalid_argument(format!("invalid params_json: {e}")))?;
        let params = nodespace_core::schema::parse_update_schema_params(params)
            .map_err(markdown_error_to_status)?;

        let output = nodespace_core::schema::update_schema(&this.node_service, params)
            .await
            .map_err(markdown_error_to_status)?;

        Ok(Response::new(SchemaResultResponse {
            result_json: serde_json::to_string(&output).map_err(schema_encode_error)?,
        }))
    }

    async fn get_workflow_state(
        &self,
        request: Request<GetWorkflowStateRequest>,
    ) -> Result<Response<GetWorkflowStateResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();

        let lifecycle = this.playbook_lifecycle.as_ref().ok_or_else(|| {
            Status::unavailable("playbook engine is not available for this database")
        })?;

        let node = this
            .node_service
            .get_node(&req.node_id)
            .await
            .map_err(service_error_to_status)?
            .ok_or_else(|| Status::not_found(format!("node {} not found", req.node_id)))?;

        let state =
            nodespace_core::playbook::get_workflow_state(lifecycle, &this.node_service, &node)
                .await;

        let result_json = serde_json::to_string(&state)
            .map_err(|e| Status::internal(format!("failed to serialize workflow state: {e}")))?;

        Ok(Response::new(GetWorkflowStateResponse { result_json }))
    }

    // -- Collections ---------------------------------------------------------

    async fn get_all_collections(
        &self,
        request: Request<GetAllCollectionsRequest>,
    ) -> Result<Response<CollectionListResponse>, Status> {
        let this = self.route(&request).await?;
        let output =
            collection_ops::get_all_collections(&this.node_service, GetAllCollectionsInput)
                .await
                .map_err(ops_error_to_status)?;

        let (entries, nodes): (Vec<_>, Vec<_>) = output
            .collections
            .into_iter()
            .map(|e| ((e.member_count, e.parent_collection_ids), e.node))
            .unzip();
        let collections = nodes_to_proto(&this.node_service, nodes)
            .await?
            .into_iter()
            .zip(entries)
            .map(
                |(node, (member_count, parent_collection_ids))| CollectionInfo {
                    node: Some(node),
                    member_count: member_count as u32,
                    parent_collection_ids,
                },
            )
            .collect();

        Ok(Response::new(CollectionListResponse { collections }))
    }

    async fn get_collection_members(
        &self,
        request: Request<CollectionMembersRequest>,
    ) -> Result<Response<NodeListResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let output = collection_ops::get_collection_members(
            &this.node_service,
            GetCollectionMembersInput {
                collection_id: req.collection_id,
            },
        )
        .await
        .map_err(ops_error_to_status)?;

        let nodes: Vec<NodeData> = nodes_to_proto(&this.node_service, output.members).await?;
        let count = nodes.len() as i32;

        Ok(Response::new(NodeListResponse {
            nodes,
            count,
            collection_id: output.collection_id,
            match_contexts: Vec::new(),
        }))
    }

    async fn get_collection_members_recursive(
        &self,
        request: Request<CollectionMembersRequest>,
    ) -> Result<Response<NodeListResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let output = collection_ops::get_collection_members_recursive(
            &this.node_service,
            GetCollectionMembersRecursiveInput {
                collection_id: req.collection_id,
            },
        )
        .await
        .map_err(ops_error_to_status)?;

        let nodes: Vec<NodeData> = nodes_to_proto(&this.node_service, output.members).await?;
        let count = nodes.len() as i32;

        Ok(Response::new(NodeListResponse {
            nodes,
            count,
            collection_id: output.collection_id,
            match_contexts: Vec::new(),
        }))
    }

    async fn get_node_collections(
        &self,
        request: Request<NodeCollectionsRequest>,
    ) -> Result<Response<CollectionIdsResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let output = collection_ops::get_node_collections(
            &this.node_service,
            GetNodeCollectionsInput {
                node_id: req.node_id,
            },
        )
        .await
        .map_err(ops_error_to_status)?;
        Ok(Response::new(CollectionIdsResponse {
            collection_ids: output.collection_ids,
        }))
    }

    async fn add_node_to_collection(
        &self,
        request: Request<AddNodeToCollectionRequest>,
    ) -> Result<Response<Empty>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        collection_ops::add_node_to_collection(
            &this.node_service,
            AddNodeToCollectionInput {
                node_id: req.node_id,
                collection_id: req.collection_id,
            },
        )
        .await
        .map_err(ops_error_to_status)?;
        Ok(Response::new(Empty {}))
    }

    async fn add_node_to_collection_by_path(
        &self,
        request: Request<AddNodeToCollectionByPathRequest>,
    ) -> Result<Response<CollectionIdResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let output = collection_ops::add_node_to_collection_by_path(
            &this.node_service,
            AddNodeToCollectionByPathInput {
                node_id: req.node_id,
                collection_path: req.collection_path,
            },
        )
        .await
        .map_err(ops_error_to_status)?;
        Ok(Response::new(CollectionIdResponse {
            collection_id: output.collection_id,
        }))
    }

    async fn remove_node_from_collection(
        &self,
        request: Request<RemoveNodeFromCollectionRequest>,
    ) -> Result<Response<Empty>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        collection_ops::remove_node_from_collection(
            &this.node_service,
            RemoveNodeFromCollectionInput {
                node_id: req.node_id,
                collection_id: req.collection_id,
            },
        )
        .await
        .map_err(ops_error_to_status)?;
        Ok(Response::new(Empty {}))
    }

    async fn find_collection_by_path(
        &self,
        request: Request<FindCollectionByPathRequest>,
    ) -> Result<Response<OptionalNodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let output = collection_ops::find_collection_by_path(
            &this.node_service,
            FindCollectionByPathInput {
                collection_path: req.collection_path,
            },
        )
        .await
        .map_err(ops_error_to_status)?;

        let node_response = match output.collection {
            Some(n) => {
                let node_type = n.node_type.clone();
                let node_id = n.id.clone();
                Some(NodeResponse {
                    skill_comparison: None,
                    placement: None,
                    node_id,
                    node_type,
                    node_data: Some(node_to_proto_collapsed(&this.node_service, n).await?),
                })
            }
            None => None,
        };
        Ok(Response::new(OptionalNodeResponse {
            node: node_response,
        }))
    }

    async fn get_collection_by_name(
        &self,
        request: Request<GetCollectionByNameRequest>,
    ) -> Result<Response<OptionalNodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let output = collection_ops::get_collection_by_name(
            &this.node_service,
            GetCollectionByNameInput { name: req.name },
        )
        .await
        .map_err(ops_error_to_status)?;

        let node_response = match output.collection {
            Some(n) => {
                let node_type = n.node_type.clone();
                let node_id = n.id.clone();
                Some(NodeResponse {
                    skill_comparison: None,
                    placement: None,
                    node_id,
                    node_type,
                    node_data: Some(node_to_proto_collapsed(&this.node_service, n).await?),
                })
            }
            None => None,
        };
        Ok(Response::new(OptionalNodeResponse {
            node: node_response,
        }))
    }

    async fn create_collection(
        &self,
        request: Request<CreateCollectionRequest>,
    ) -> Result<Response<CollectionIdResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let output = collection_ops::create_collection(
            &this.node_service,
            CreateCollectionInput {
                name: req.name,
                description: req.description,
            },
        )
        .await
        .map_err(ops_error_to_status)?;

        Ok(Response::new(CollectionIdResponse {
            collection_id: output.collection_id,
        }))
    }

    async fn rename_collection(
        &self,
        request: Request<RenameCollectionRequest>,
    ) -> Result<Response<NodeResponse>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        let output = collection_ops::rename_collection(
            &this.node_service,
            RenameCollectionInput {
                collection_id: req.collection_id,
                new_name: req.new_name,
                version: req.version,
            },
        )
        .await
        .map_err(ops_error_to_status)?;

        let node = output.node;
        let node_type = node.node_type.clone();
        let node_id = node.id.clone();
        Ok(Response::new(NodeResponse {
            skill_comparison: None,
            placement: None,
            node_id,
            node_type,
            node_data: Some(node_to_proto_collapsed(&this.node_service, node).await?),
        }))
    }

    async fn delete_collection(
        &self,
        request: Request<DeleteCollectionRequest>,
    ) -> Result<Response<Empty>, Status> {
        let this = self.route(&request).await?;
        let req = request.into_inner();
        this.node_service
            .delete_node(&req.collection_id, req.version)
            .await
            .map_err(service_error_to_status)?;
        Ok(Response::new(Empty {}))
    }

    // -- Streaming -------------------------------------------------------

    type WatchNodesStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<NodeEvent, Status>> + Send + 'static>>;

    async fn watch_nodes(
        &self,
        request: Request<WatchRequest>,
    ) -> Result<Response<Self::WatchNodesStream>, Status> {
        // Read the subscriber's own client id BEFORE `route()`: `route()` also
        // reads `x-ns-client-id`, but to scope *writes* made through the
        // returned `node_service` — irrelevant here, since this handler never
        // writes. The subscriber's id is instead used below to filter its own
        // echoes out of the stream it is opening.
        let subscriber_client_id = self.client_id_header(&request).map_err(|e| *e)?;
        let this = self.route(&request).await?;

        // A live edit stream marks this database active (ADR-053: per-database
        // compute scoping): its embedding batches now take priority over other
        // open databases' backlogs on the shared model. The desktop opens this
        // stream on the database the user is looking at, so the active signal
        // tracks the foreground database with no extra protocol. A background
        // subscriber (a command waiting on a change) is nobody looking at the
        // database, so it takes no claim and releases none.
        let req = request.into_inner();
        // The guard that retracts the claim is built here, with the claim
        // itself, and moved into the stream below. Building it inside the
        // stream body would leave a stream dropped before its first poll with
        // a claim and nothing to retract it.
        let active_guard = (!req.background).then(|| {
            this.scheduler.set_active(Some(this.database_id.clone()));
            ActiveDbGuard {
                scheduler: this.scheduler.clone(),
                database_id: this.database_id.clone(),
            }
        });

        if !req.node_type.is_empty() || !req.root_id.is_empty() {
            // Filtering is intentionally out of scope for the initial implementation
            // (this filtering is a documented Non-Goal). Log so clients can see the
            // request was accepted but the filter is being ignored.
            tracing::debug!(
                node_type = %req.node_type,
                root_id = %req.root_id,
                "WatchNodes filter fields are not yet implemented; streaming all events"
            );
        }

        let mut rx = this.node_service.subscribe_to_events();
        // Clone the Arc so the stream owns its own handle — the stream future
        // outlives `&self` (it is returned to tonic and polled independently),
        // so it cannot borrow from the handler scope.
        let node_service = this.node_service.clone();
        // The database this stream serves (ADR-053) — stamped onto every event.
        let database_id = this.database_id.clone();
        // Cancelled when this database's service set is torn down (idle
        // eviction, deliberate close, or daemon shutdown) — see the
        // `shutdown_token` field's doc comment. Selected against `rx.recv()`
        // below so the stream actually ends instead of surviving as a zombie:
        // the stream's own `node_service` clone above owns the event sender
        // `rx` reads from, so absent this signal `rx.recv()` could never
        // observe the channel as closed on its own once the database that
        // opened it is gone — it would just silently receive nothing forever
        // once that database is evicted and reopened as a fresh instance with
        // its own bus.
        let shutdown_token = this.shutdown_token.clone();

        let stream = async_stream::stream! {
            // Retracts the active-database claim taken above on every exit
            // path from this generator — see `ActiveDbGuard`'s doc comment.
            let _active_guard = active_guard;

            loop {
                let envelope_result = tokio::select! {
                    biased;
                    () = shutdown_token.cancelled() => {
                        tracing::debug!(
                            database_id = %database_id,
                            "WatchNodes stream ending: database service set torn down"
                        );
                        break;
                    }
                    result = rx.recv() => result,
                };
                match envelope_result {
                    Ok(envelope) => {
                        // Same-origin echo suppression (ADR-026 C5 extension):
                        // the daemon is the sole authority on "is this my own
                        // write echoed back" — a subscriber with a client id
                        // never sees an event whose write was made through a
                        // `node_service` scoped with that same id. A
                        // subscriber with no client id (legacy/anonymous
                        // caller) suppresses nothing, matching pre-existing
                        // behavior; an event with no `source_client_id`
                        // (write made through an unscoped `node_service`) is
                        // never suppressed either. A write a play made
                        // (`playbook_context` set) is never the subscriber's
                        // own echo: an invariant rule's actions run on a clone
                        // of the writer's scoped service and so carry its id,
                        // but the writer never applied them optimistically.
                        let is_own_echo = envelope.metadata.playbook_context.is_none()
                            && matches!(
                                (&subscriber_client_id, &envelope.metadata.source_client_id),
                                (Some(sub), Some(src)) if sub == src
                            );
                        if is_own_echo {
                            continue;
                        }
                        // Translation is serial: a slow `get_node` lookup will
                        // delay the next `rx.recv()` and increase the risk of
                        // `Lagged`. Acceptable because lookups are SQLite
                        // point-reads and lag is observable downstream. If a
                        // future workload makes this hot, parallelize by
                        // dispatching translations to a bounded mpsc.
                        if let Some(event) = convert_domain_event(&envelope.event, &node_service).await {
                            yield Ok(NodeEvent {
                                event: Some(event),
                                database_id: database_id.clone(),
                            });
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        // The broadcast channel ring buffer overflowed and this
                        // subscriber missed `skipped` events. End the stream:
                        // a client learns it has a gap only when its stream
                        // ends, and it catches up by resubscribing and
                        // re-reading what it shows. Carrying on would leave it
                        // out of step with no way to know.
                        tracing::warn!(skipped, "WatchNodes subscriber lagged; ending the stream so the client re-reads");
                        break;
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        };

        Ok(Response::new(Box::pin(stream)))
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn parse_properties(s: &str) -> Result<serde_json::Value, serde_json::Error> {
    if s.is_empty() {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    }
    serde_json::from_str(s)
}

fn properties_error(e: serde_json::Error) -> Status {
    Status::invalid_argument(format!("Invalid properties JSON: {}", e))
}

fn comment_count_to_proto(count: nodespace_core::services::CommentCount) -> CommentCountProto {
    CommentCountProto {
        comments: count.comments,
        replies: count.replies,
        lost_highlights: count.lost_highlights,
    }
}

fn comment_range_to_proto(range: nodespace_core::models::CommentRange) -> CommentRangeProto {
    CommentRangeProto {
        start: range.start,
        end: range.end,
        quote: range.quote,
    }
}

/// Comment threads as `GetComments` and `GetRootComments` return them.
async fn comments_response(
    service: &Arc<CoreNodeService>,
    threads: Vec<nodespace_core::models::CommentThread>,
) -> Result<Response<GetCommentsResponse>, Status> {
    let mut comments = Vec::with_capacity(threads.len());
    for thread in threads {
        let mut replies = Vec::with_capacity(thread.replies.len());
        for reply in thread.replies {
            replies.push(node_to_proto_collapsed(service, reply).await?);
        }
        comments.push(CommentThreadData {
            comment: Some(node_to_proto_collapsed(service, thread.comment).await?),
            target_id: thread.target_id,
            range: thread.range.map(comment_range_to_proto),
            highlight: thread.highlight.map(comment_range_to_proto),
            highlight_lost: thread.highlight_lost,
            replies,
            authors: thread
                .authors
                .into_iter()
                .map(|(id, author)| {
                    (
                        id,
                        NodeReference {
                            id: author.id,
                            title: author.title,
                            node_type: author.node_type,
                        },
                    )
                })
                .collect(),
            locked: thread.locked,
        });
    }
    Ok(Response::new(GetCommentsResponse { comments }))
}

/// The comment or reply a comment write just made, read back whole.
async fn comment_response(
    service: &Arc<CoreNodeService>,
    id: &str,
) -> Result<Response<CommentResponse>, Status> {
    let node = fetch_node(service, id).await?;
    Ok(Response::new(CommentResponse {
        node: Some(node_to_proto_collapsed(service, node).await?),
    }))
}

async fn fetch_node(service: &Arc<CoreNodeService>, node_id: &str) -> Result<Node, Status> {
    service
        .get_node(node_id)
        .await
        .map_err(service_error_to_status)?
        .ok_or_else(|| Status::not_found(format!("Node not found: {}", node_id)))
}

/// The status for a schema wire type that failed to encode into a `*_json`
/// response field. The schema RPCs carry the `nodespace-types` wire types
/// (`SchemaNode`, `CreateSchemaOutput`, `SchemaUpdateOutput`) JSON-encoded,
/// with the `relationships` and `extends` the store filled in.
fn schema_encode_error(e: serde_json::Error) -> Status {
    Status::internal(format!("failed to encode schema response: {e}"))
}

/// Convert nodes to proto, collapsing each one's `extends` chain first.
///
/// **This is the only correct way to put a node on the wire** (ADR-078). The
/// CLI and the wire flattener both flatten a single bucket and have no store
/// access, so an extending node reaches them missing every inherited field
/// unless its chain has been collapsed into its own bucket first.
///
/// `node_to_proto` is **private to this module**, so this pair is the only
/// way a node reaches the wire from outside it. That is deliberate: across
/// three review rounds the rule lived in a doc comment, and each round found
/// another RPC that had not followed it — `get_node`, `get_children` and
/// `get_roots`, then `create_node`, `update_node`, `search_nodes` and the
/// `watch_nodes` stream. `watch_nodes` was the worst of them: a node that
/// rendered correctly on load lost its inherited properties on the next edit,
/// which reads as data loss rather than a missing feature.
///
/// The remaining in-module `node_to_proto` callers are the fixed-type
/// person/identity responses, which stay uncollapsed because onboarding reads
/// the raw `person` bucket. Collections are not exempt: the collection queries
/// match subtypes, and the sync daemon retypes workspace collections to a type
/// that extends `collection`. A schema does not travel as a node at all: the schema reads return
/// the typed `SchemaNode`.
pub(crate) async fn nodes_to_proto(
    service: &Arc<CoreNodeService>,
    nodes: Vec<Node>,
) -> Result<Vec<NodeData>, Status> {
    let collapsed = service
        .collapse_chain_for_wire(nodes)
        .await
        .map_err(service_error_to_status)?;
    Ok(collapsed.into_iter().map(node_to_proto).collect())
}

/// Single-node form of [`nodes_to_proto`].
pub(crate) async fn node_to_proto_collapsed(
    service: &Arc<CoreNodeService>,
    node: Node,
) -> Result<NodeData, Status> {
    let mut out = nodes_to_proto(service, vec![node]).await?;
    Ok(out.remove(0))
}

/// The response of a person lookup: the person, or an unset `node` when the
/// database holds no person node.
fn optional_person_response(person: Option<Node>) -> OptionalNodeResponse {
    OptionalNodeResponse {
        node: person.map(|n| NodeResponse {
            skill_comparison: None,
            placement: None,
            node_id: n.id.clone(),
            node_type: n.node_type.clone(),
            node_data: Some(node_to_proto(n)),
        }),
    }
}

/// Characters of content kept on each side of the matched text in a snippet.
const SNIPPET_CONTEXT_CHARS: usize = 40;

/// A short excerpt of `content` around the first case-insensitive occurrence
/// of `needle`, on one line, with an ellipsis where text was cut. When
/// `needle` does not occur (the match was on something the content only
/// implies), the excerpt is the start of the content.
fn snippet_around(content: &str, needle: &str) -> String {
    let chars: Vec<char> = content.chars().collect();
    let pat: Vec<char> = needle.chars().collect();
    let at = if pat.is_empty() {
        None
    } else {
        (0..chars.len().saturating_sub(pat.len() - 1)).find(|&i| {
            chars[i..i + pat.len()]
                .iter()
                .zip(&pat)
                .all(|(a, b)| a.to_lowercase().eq(b.to_lowercase()))
        })
    };
    let at = at.unwrap_or(0);
    let start = at.saturating_sub(SNIPPET_CONTEXT_CHARS);
    let end = (at + pat.len() + SNIPPET_CONTEXT_CHARS).min(chars.len());
    let body: String = chars[start..end].iter().collect();
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        body,
        if end < chars.len() { "…" } else { "" }
    )
}

/// The id and title of `node`'s tree root; a root names itself.
async fn root_of(
    service: &Arc<CoreNodeService>,
    node: NodeData,
) -> Result<(String, Option<String>), NodeServiceError> {
    let root_id = service.get_root_id(&node.id).await?;
    if root_id == node.id {
        return Ok((root_id, node.title.clone()));
    }
    let title = service
        .get_node(&root_id)
        .await?
        .and_then(|root| root.title);
    Ok((root_id, title))
}

/// The [`MatchContext`] of each of `nodes`, in order: the id and title of its
/// tree root and, given a content filter, a snippet around the match. A root
/// names itself. `lookup` finds a node's root; one that fails does not fail
/// the query: that node is shown as its own root with no title, and the error
/// is logged.
async fn match_contexts_with<F, Fut>(
    nodes: &[NodeData],
    content_filter: Option<&str>,
    mut lookup: F,
) -> Vec<MatchContext>
where
    F: FnMut(NodeData) -> Fut,
    Fut: std::future::Future<Output = Result<(String, Option<String>), NodeServiceError>>,
{
    let mut contexts = Vec::with_capacity(nodes.len());
    for node in nodes {
        let (root_id, root_title) = match lookup(node.clone()).await {
            Ok(root) => root,
            Err(error) => {
                tracing::warn!(node_id = %node.id, %error, "root lookup failed for a query match; showing the node as its own root");
                (node.id.clone(), None)
            }
        };
        contexts.push(MatchContext {
            root_id,
            root_title,
            snippet: content_filter.map(|needle| snippet_around(&node.content, needle)),
        });
    }
    contexts
}

fn node_to_proto(node: Node) -> NodeData {
    NodeData {
        id: node.id,
        node_type: node.node_type,
        content: node.content,
        properties: node.properties.to_string(),
        version: node.version,
        lifecycle_status: node.lifecycle_status,
        created_at: node.created_at.to_rfc3339(),
        modified_at: node.modified_at.to_rfc3339(),
        markdown: String::new(),
        title: node.title,
    }
}

fn conflict_record_to_proto(record: nodespace_core::models::ConflictRecord) -> ConflictRecordProto {
    ConflictRecordProto {
        id: record.id,
        kind: record.kind.as_str().to_string(),
        node_ids: record.node_ids,
        detail: record.detail.to_string(),
        status: record.status.as_str().to_string(),
        detected_at: record.detected_at,
        detected_by: record.detected_by,
        occurrences: record.occurrences,
        last_seen_at: record.last_seen_at,
        resolved_at: record.resolved_at,
        resolution: record.resolution.map(|r| r.to_string()),
    }
}

/// Map the wire `NodeSortOrder` to the core `OrderBy` the store applies as a
/// SQL `ORDER BY`. `NODE_SORT_ORDER_UNSPECIFIED` — the zero value, also what
/// an unrecognized raw value decodes to — maps to a deterministic default
/// rather than "no order": `QueryNodesSimple` always sorts before paging, so
/// repeated calls with the same filter and advancing `offset` tile the full
/// matching set exactly once each instead of skipping or repeating rows at
/// page boundaries, which is exactly what an unordered `LIMIT`/`OFFSET`
/// could get wrong.
fn order_by_from_proto(raw: i32) -> OrderBy {
    match NodeSortOrder::try_from(raw) {
        Ok(NodeSortOrder::CreatedDesc) => OrderBy::CreatedDesc,
        Ok(NodeSortOrder::ModifiedAsc) => OrderBy::ModifiedAsc,
        Ok(NodeSortOrder::ModifiedDesc) => OrderBy::ModifiedDesc,
        Ok(NodeSortOrder::ContentAsc) => OrderBy::ContentAsc,
        Ok(NodeSortOrder::ContentDesc) => OrderBy::ContentDesc,
        Ok(NodeSortOrder::NodeTypeAsc) => OrderBy::NodeTypeAsc,
        Ok(NodeSortOrder::NodeTypeDesc) => OrderBy::NodeTypeDesc,
        Ok(NodeSortOrder::CreatedAsc) | Ok(NodeSortOrder::Unspecified) | Err(_) => {
            OrderBy::CreatedAsc
        }
    }
}

/// Translate a core `DomainEvent` into a proto `NodeEvent`.
///
/// Returns `None` for non-node events (relationships) — those are out of scope
/// for `WatchNodes` (a documented Non-Goal: relationship streaming is a
/// separate concern).
///
/// For `NodeCreated` and `NodeUpdated`, fetches the current node payload so
/// clients receive full node data inline and don't need a follow-up `GetNode`.
/// If the node has already been deleted by the time we look it up (a race
/// possible under concurrent mutations), the event is dropped — the next event
/// in the stream will be the corresponding `NodeDeleted`.
async fn convert_domain_event(
    event: &DomainEvent,
    node_service: &Arc<CoreNodeService>,
) -> Option<NodeEventKind> {
    match event {
        DomainEvent::NodeCreated { node_id, .. } => match node_service.get_node(node_id).await {
            Ok(Some(node)) => match node_to_proto_collapsed(node_service, node).await {
                Ok(data) => Some(NodeEventKind::Created(data)),
                Err(e) => {
                    // Dropping the event silently would look to a watching
                    // client exactly like the node never being created, with
                    // nothing in the log to contradict that. Match the two
                    // sibling arms below, which already say why they skipped.
                    tracing::warn!(
                        node_id = %node_id,
                        error = %e,
                        "NodeCreated event skipped: collapsing the extends chain failed"
                    );
                    None
                }
            },
            Ok(None) => {
                tracing::debug!(node_id = %node_id, "NodeCreated event skipped: node already gone");
                None
            }
            Err(e) => {
                tracing::warn!(node_id = %node_id, error = %e, "failed to fetch node for NodeCreated event");
                None
            }
        },
        DomainEvent::NodeUpdated { node, .. } => {
            match node_to_proto_collapsed(node_service, node.clone()).await {
                Ok(data) => Some(NodeEventKind::Updated(data)),
                Err(e) => {
                    tracing::warn!(
                        node_id = %node.id,
                        error = %e,
                        "NodeUpdated event skipped: collapsing the extends chain failed"
                    );
                    None
                }
            }
        }
        DomainEvent::NodeDeleted { id, node_type } => Some(NodeEventKind::Deleted(NodeDeleted {
            node_id: id.clone(),
            node_type: node_type.clone(),
        })),
        DomainEvent::RelationshipCreated { relationship } => Some(
            NodeEventKind::RelationshipCreated(relationship_to_proto(relationship)),
        ),
        DomainEvent::RelationshipUpdated { relationship } => Some(
            NodeEventKind::RelationshipUpdated(relationship_to_proto(relationship)),
        ),
        DomainEvent::RelationshipDeleted {
            id,
            from_id,
            to_id,
            relationship_type,
        } => Some(NodeEventKind::RelationshipDeleted(
            RelationshipDeletedPayload {
                id: id.clone(),
                from_id: from_id.clone(),
                to_id: to_id.clone(),
                relationship_type: relationship_type.clone(),
            },
        )),
        // ADR-069 §5/F16: not yet wired to a proto payload — this event
        // exists so a future gRPC/frontend consumer CAN be added (the
        // infrastructure gap the ADR calls out), not because `WatchNodes`
        // already surfaces it. Logged so it is at least visible in the
        // daemon's own logs until a wire type is added, same posture as the
        // NodeCreated fetch-failure arms above.
        DomainEvent::BackgroundImportFailed { root_id, error } => {
            tracing::warn!(
                root_id = %root_id,
                error = %error,
                "background import failed (not yet surfaced to WatchNodes clients)"
            );
            None
        }
    }
}

/// Translate a `RelationshipEvent` from the in-process domain channel
/// into the proto wire form. `properties` is JSON-encoded as a string
/// so the proto schema stays stable across additions to the
/// underlying `serde_json::Value` payload — the desktop watcher
/// re-parses it back to JSON before emitting the Tauri event.
fn relationship_to_proto(
    rel: &nodespace_core::db::events::RelationshipEvent,
) -> RelationshipPayload {
    RelationshipPayload {
        id: rel.id.clone(),
        from_id: rel.from_id.clone(),
        to_id: rel.to_id.clone(),
        relationship_type: rel.relationship_type.clone(),
        properties: rel.properties.to_string(),
    }
}

/// One skill of a guidance fetch, as the wire entry an agent outside the app
/// reads.
///
/// A built-in skill whose stored guidance is still the seed's is rendered
/// from its seed in the form that names CLI commands: the stored body names
/// the in-app agent's tools, which an outside agent cannot call. A skill a
/// user wrote or installed, and a built-in one whose guidance they changed
/// in any way, is served as stored.
///
/// The command of a built-in tool is taken only from that tool's own seeded
/// node, the one node the in-app agent takes the tool's definition from: a
/// native tool node that merely names a built-in handler supplies nothing.
fn skill_guidance_entry(skill: GuidanceSkill) -> SkillGuidanceEntry {
    // A listing carries no procedures: its empty body matches no seed.
    let instructions =
        nodespace_agent::skill_pipeline::external_skill_body(&skill.id, &skill.instructions)
            .unwrap_or(skill.instructions);
    let tool_commands = skill
        .tool_commands
        .into_iter()
        .filter(|entry| Tool::is_seeded_as(&entry.tool, &entry.node_id))
        .map(|entry| ToolCommandEntry {
            tool: entry.tool,
            command: entry.command,
        })
        .collect();
    SkillGuidanceEntry {
        id: skill.id,
        name: skill.name,
        use_for: skill.use_for,
        modified_at: skill.modified_at,
        instructions,
        confidence: skill.confidence.map(wire_confidence),
        offered_for: skill.offered_for,
        tool_commands,
        digest: skill.digest,
    }
}

/// A skill search score as the `confidence` an outside agent reads: held to
/// 0.0–1.0.
///
/// The score ranks: it is the peak chunk similarity raised by up to 30% for
/// the share of the node's chunks that matched, so a strong match scores
/// above 1.0. Skills arrive best first, so capping the figure loses no
/// ordering, and a reader is not handed a "confidence" of 1.113.
fn wire_confidence(score: f64) -> f64 {
    score.clamp(0.0, 1.0)
}

fn schema_guidance_entry(schema: skill_ops::GuidanceSchema) -> SchemaGuidanceEntry {
    SchemaGuidanceEntry {
        id: schema.id,
        name: schema.name,
        definition: schema.definition.to_string(),
    }
}

/// A fetch's skills and schemas as the wire response. The version is a
/// listing's, so it is left unset.
fn skill_guidance_response(guidance: skill_ops::SkillGuidance) -> SkillGuidanceResponse {
    SkillGuidanceResponse {
        skills: guidance
            .skills
            .into_iter()
            .map(skill_guidance_entry)
            .collect(),
        schemas: guidance
            .schemas
            .into_iter()
            .map(schema_guidance_entry)
            .collect(),
        version: String::new(),
    }
}

/// The skills attached to the nodes a response returned, and the schemas
/// they are linked to, as wire entries. Each skill is rendered as a fetch by
/// name renders it (see [`skill_guidance_entry`]).
fn attached_skills_to_proto(
    attached: node_context_ops::AttachedSkills,
) -> (Vec<AttachedSkillEntry>, Vec<SchemaGuidanceEntry>) {
    let skills = attached
        .skills
        .into_iter()
        .map(|attached| AttachedSkillEntry {
            skill: Some(skill_guidance_entry(attached.skill)),
            attached_to: attached.attached_to,
            matched_queries: matched_queries_to_proto(attached.matched_queries),
        })
        .collect();
    let schemas = attached
        .schemas
        .into_iter()
        .map(schema_guidance_entry)
        .collect();
    (skills, schemas)
}

fn matched_queries_to_proto(queries: Vec<node_context_ops::MatchedQuery>) -> Vec<MatchedQuery> {
    queries
        .into_iter()
        .map(|query| MatchedQuery {
            id: query.id,
            title: query.title,
        })
        .collect()
}

/// What each path of a context read reached, as wire nodes.
async fn path_nodes_to_proto(
    service: &Arc<CoreNodeService>,
    paths: Vec<node_context_ops::PathNodes>,
) -> Result<Vec<PathNodes>, Status> {
    let mut wire = Vec::with_capacity(paths.len());
    for reached in paths {
        let mut nodes = Vec::with_capacity(reached.nodes.len());
        for node in reached.nodes {
            nodes.push(context_node_to_proto(service, node).await?);
        }
        wire.push(PathNodes {
            path: reached.path.to_string(),
            nodes,
            limit_reached: reached.limit_reached,
        });
    }
    Ok(wire)
}

/// The body depth a request names: unset is the default depth.
fn body_depth(depth: Option<u32>) -> usize {
    depth.map_or(node_context_ops::DEFAULT_BODY_DEPTH, |depth| depth as usize)
}

/// A context read's body as wire nodes, each collapsed as every node on the
/// wire is, in one pass over the whole body.
async fn body_to_proto(
    service: &Arc<CoreNodeService>,
    body: Option<node_context_ops::NodeBody>,
) -> Result<Option<NodeBody>, Status> {
    fn flatten(nodes: &[node_context_ops::BodyNode], out: &mut Vec<Node>) {
        for body_node in nodes {
            out.push(body_node.node.clone());
            flatten(&body_node.children, out);
        }
    }
    fn rebuild(
        nodes: &[node_context_ops::BodyNode],
        wire: &mut impl Iterator<Item = NodeData>,
    ) -> Vec<BodyNode> {
        nodes
            .iter()
            .map(|body_node| BodyNode {
                node: wire.next(),
                children: rebuild(&body_node.children, wire),
            })
            .collect()
    }

    let Some(body) = body else {
        return Ok(None);
    };
    let mut flat = Vec::with_capacity(body.node_count);
    flatten(&body.children, &mut flat);
    let mut wire = nodes_to_proto(service, flat).await?.into_iter();
    Ok(Some(NodeBody {
        children: rebuild(&body.children, &mut wire),
        markdown: body.markdown,
        node_count: body.node_count as u32,
        depth_reached: body.depth_reached,
        limit_reached: body.limit_reached,
    }))
}

/// A context read's node with its checkbox children, as wire nodes.
async fn context_node_to_proto(
    service: &Arc<CoreNodeService>,
    node: node_context_ops::ContextNode,
) -> Result<ContextNode, Status> {
    Ok(ContextNode {
        node: Some(node_to_proto_collapsed(service, node.node).await?),
        checkboxes: nodes_to_proto(service, node.checkboxes).await?,
    })
}

/// Find the currently-compiled seed template for `(node_type, seed_key)`
/// across every seed table the daemon seeds at startup (`seed_agent_nodes`
/// in `services/assembly.rs`). `seed_key` is the handle a reset names: it
/// matches `NodeTemplate.title` verbatim (see `prepare_nodes_from_template`,
/// which stamps `_seed.key` from it) — case-sensitive, no normalization. The
/// template it resolves to carries the seeded node's id, which is what
/// identifies the node.
fn resolve_seed_template(
    node_type: &str,
    seed_key: &str,
) -> Result<Option<nodespace_core::markdown::NodeTemplate>, String> {
    find_unique_seed_template(compiled_seed_templates(), node_type, seed_key)
}

/// Every compiled seed template: the tables `seed_agent_nodes` seeds, in its
/// order, then the core plays and saved queries `NodeService::new` seeds.
fn compiled_seed_templates() -> impl Iterator<Item = nodespace_core::markdown::NodeTemplate> {
    nodespace_agent::prompt_assembler::PromptAssembler::seed_agent_guidance_nodes()
        .into_iter()
        .chain(nodespace_agent::skill_pipeline::seed_skill_nodes())
        .chain(nodespace_agent::skill_pipeline::seed_tool_nodes())
        .chain(nodespace_core::playbook::core_plays::core_play_templates())
        .chain(nodespace_core::services::query_service::core_queries::core_query_templates())
}

/// The compiled seed template whose node is `node_id`, expanded. A seeded
/// node's identity is its fixed id (ADR-086 §10), so the id names its
/// template.
///
/// `FAILED_PRECONDITION` when no compiled table holds that id: the shipped
/// version of such a seed cannot be shown or taken by this build. Keeping the
/// user's version needs no template and is still possible.
///
/// The error is boxed for `clippy::result_large_err`, as in
/// [`NodeServiceImpl::client_id_header`].
fn prepared_seed_template(
    node_id: &str,
) -> Result<Vec<nodespace_core::markdown::PreparedNode>, Box<Status>> {
    let template = compiled_seed_templates()
        .find(|template| template.id == node_id)
        .ok_or_else(|| {
            Box::new(Status::failed_precondition(format!(
                "this build ships no seed for node '{node_id}', so its shipped version cannot \
                 be shown or taken"
            )))
        })?;
    nodespace_core::markdown::prepare_nodes_from_template(&template).map_err(|e| {
        Box::new(Status::internal(format!(
            "Failed to expand seed template '{}': {e}",
            template.title
        )))
    })
}

/// This build's definition of the core schema `schema_id`, whose context
/// paths are the shipped ones a pending update to them is compared with.
///
/// `FAILED_PRECONDITION` when this build ships no core schema of that id, as
/// [`prepared_seed_template`] answers for a seed in no compiled table.
fn shipped_context_paths_schema(
    schema_id: &str,
) -> Result<nodespace_core::models::SchemaNode, Box<Status>> {
    shipped_core_schema(schema_id).ok_or_else(|| {
        Box::new(Status::failed_precondition(format!(
            "this build ships no core type '{schema_id}', so its shipped context paths cannot \
             be shown or taken"
        )))
    })
}

/// What the built-in skill `skill_id` ships attached to, as a pending update
/// to its links is compared with and taken from.
///
/// `FAILED_PRECONDITION` when this build ships no skill of that id, as
/// [`prepared_seed_template`] answers for a seed in no compiled table.
fn shipped_links_for(
    skill_id: &str,
) -> Result<nodespace_core::services::ShippedLinks<'static>, Box<Status>> {
    nodespace_agent::skill_pipeline::shipped_attached_to_for(skill_id).ok_or_else(|| {
        Box::new(Status::failed_precondition(format!(
            "this build ships no skill '{skill_id}', so its shipped links cannot be shown or \
             taken"
        )))
    })
}

/// A reset of a core schema's context paths: `req.seed_key` is the schema's
/// id. The only part of a core schema that ships with a value a user may
/// change.
async fn reset_schema_context_paths(
    node_service: &nodespace_core::services::NodeService,
    req: &ResetSeedNodeRequest,
) -> Result<Response<ResetSeedNodeResponse>, Status> {
    if !req.reset_context_paths {
        return Err(Status::invalid_argument(
            "a core type's only resettable part is its context paths",
        ));
    }
    let Some(shipped) = shipped_core_schema(&req.seed_key) else {
        return Ok(Response::new(ResetSeedNodeResponse::default()));
    };
    let Some(current) = node_service
        .get_schema_node(&req.seed_key)
        .await
        .map_err(service_error_to_status)?
    else {
        return Ok(Response::new(ResetSeedNodeResponse::default()));
    };
    let context_paths_summary = current
        .context_paths
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");

    if req.dry_run {
        return Ok(Response::new(ResetSeedNodeResponse {
            found: true,
            context_paths_reset: true,
            context_paths_summary,
            ..Default::default()
        }));
    }
    let context_paths_reset = node_service
        .reset_context_paths(&shipped)
        .await
        .map_err(service_error_to_status)?;
    Ok(Response::new(ResetSeedNodeResponse {
        found: true,
        context_paths_reset,
        context_paths_summary,
        ..Default::default()
    }))
}

fn parse_seed_aspect(aspect: &str) -> Result<nodespace_core::models::SeedAspect, Box<Status>> {
    aspect
        .parse()
        .map_err(|e: String| Box::new(Status::invalid_argument(e)))
}

fn no_pending_seed_update(node_id: &str, aspect: nodespace_core::models::SeedAspect) -> Status {
    Status::not_found(format!(
        "no shipped update is pending for the {aspect} of node '{node_id}'"
    ))
}

fn pending_seed_update_to_proto(
    update: nodespace_core::models::PendingSeedUpdate,
    shipped_available: bool,
) -> PendingSeedUpdate {
    PendingSeedUpdate {
        node_id: update.node_id,
        node_type: update.node_type,
        title: update.title,
        aspect: update.aspect.as_str().to_string(),
        shipped_version: update.shipped_version,
        recorded_at: update.recorded_at.to_rfc3339(),
        last_edited_at: update.last_edited_at.to_rfc3339(),
        shipped_available,
    }
}

/// Pick the single template matching `(node_type, seed_key)`. More than one
/// match is a seed-source authoring bug: the caller could not know which
/// template it got, so this refuses rather than resetting from an arbitrary
/// one. A runtime error, not a debug assertion, so release builds catch it.
fn find_unique_seed_template(
    templates: impl IntoIterator<Item = nodespace_core::markdown::NodeTemplate>,
    node_type: &str,
    seed_key: &str,
) -> Result<Option<nodespace_core::markdown::NodeTemplate>, String> {
    let mut matches = templates
        .into_iter()
        .filter(|t| t.root_node_type == node_type && t.title == seed_key);

    let first = matches.next();
    if matches.next().is_some() {
        return Err(format!(
            "multiple seed templates share (node_type, title) = ({node_type}, {seed_key})"
        ));
    }
    Ok(first)
}

/// The two steps of a delete that names what it removes (ADR-080).
///
/// A dry run reports the node's title, version and nested-node count and
/// deletes nothing. A confirmed delete carries the version and count the
/// caller was shown and runs through the local agent's held-delete execution,
/// so a node that changed since — edited, or with nodes added or removed
/// beneath it — is refused rather than deleted.
async fn confirmed_delete(
    node_service: &CoreNodeService,
    req: DeleteNodeRequest,
) -> Result<DeleteNodeResponse, Status> {
    let missing = |node_id: String| DeleteNodeResponse {
        node_id,
        existed: false,
        ..Default::default()
    };
    let preview = deletion_confirmation::preview_deletion(node_service, &req.node_id)
        .await
        .map_err(|e| Status::internal(format!("Failed to preview delete: {e}")))?;
    let Some(preview) = preview else {
        return Ok(missing(req.node_id));
    };

    if req.dry_run {
        return Ok(DeleteNodeResponse {
            node_id: preview.node_id,
            existed: true,
            deleted_count: 0,
            title: preview.title,
            node_type: preview.node_type,
            version: preview.version,
            descendant_count: preview.descendant_count,
        });
    }

    // Not a dry run, so the caller sent a nested-node count; the version
    // is the half that can be missing.
    let Some(version) = req.version else {
        return Err(Status::invalid_argument(
            "a confirmed delete needs the version its preview showed",
        ));
    };
    let target = deletion_confirmation::PendingDeletion {
        version,
        descendant_count: req.expected_descendant_count.unwrap_or_default(),
        ..preview
    };
    let outcome =
        deletion_confirmation::execute_confirmed(node_service, std::slice::from_ref(&target)).await;
    match outcome.stopped {
        Some(DeletionStop::Changed(reason)) => {
            return Err(Status::aborted(format!(
                "Nothing deleted: {reason}. Preview the delete again."
            )));
        }
        Some(DeletionStop::Failed(reason)) => {
            return Err(Status::internal(format!("Nothing deleted: {reason}")));
        }
        None => {}
    }
    match outcome.deleted.into_iter().next() {
        Some((target, deleted_count)) => Ok(DeleteNodeResponse {
            node_id: target.node_id,
            existed: true,
            deleted_count,
            title: target.title,
            node_type: target.node_type,
            version: target.version,
            descendant_count: target.descendant_count,
        }),
        None => Ok(missing(target.node_id)),
    }
}

/// The largest `x-version-conflict` header sent with the current node in it.
/// HTTP/2 clients cap a response's header list (hyper's default is 16 KB) and
/// fail the stream past it, so this stays well under.
const MAX_VERSION_CONFLICT_HEADER_BYTES: usize = 8 * 1024;

/// `value` as JSON text that is a valid header value: every character outside
/// printable ASCII (non-ASCII text, and the DEL control character that JSON
/// leaves raw) is written as a `\u` escape (a surrogate pair above the basic
/// plane). Such characters occur only inside JSON strings, where the escape
/// means the same thing.
fn ascii_json(value: &serde_json::Value) -> String {
    let json = value.to_string();
    if json.chars().all(|c| c.is_ascii() && !c.is_ascii_control()) {
        return json;
    }
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if c.is_ascii() && !c.is_ascii_control() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

pub(crate) fn ops_error_to_status(err: OpsError) -> Status {
    match err {
        OpsError::NotFound { id } => Status::not_found(format!("Not found: {}", id)),
        OpsError::CollectionNotFound { name } => {
            Status::not_found(format!("Collection not found: {}", name))
        }
        OpsError::AlreadyExists { id } => Status::already_exists(format!("Already exists: {}", id)),
        OpsError::VersionConflict {
            node_id,
            expected,
            actual,
            current_node,
        } => {
            let message = format!(
                "Version conflict on {}: expected {}, got {}",
                node_id, expected, actual
            );
            let payload = |current_node: &Option<serde_json::Value>| {
                ascii_json(&serde_json::json!({
                    "node_id": node_id,
                    "expected": expected,
                    "actual": actual,
                    "current_node": current_node,
                }))
            };
            let mut status = Status::new(tonic::Code::Aborted, message);
            // The header is ASCII, and a client reads it as a string: text
            // outside ASCII is sent as JSON `\u` escapes, or the client would
            // find no conflict at all for a node holding any.
            //
            // A client also caps the headers it accepts, and drops the whole
            // response past the cap. A node too large to send safely is left
            // out: the versions still arrive, and the client reads the node.
            let mut header = payload(&current_node);
            if header.len() > MAX_VERSION_CONFLICT_HEADER_BYTES {
                header = payload(&None);
            }
            if let Ok(val) =
                header.parse::<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>()
            {
                status.metadata_mut().insert("x-version-conflict", val);
            }
            status
        }
        OpsError::SubtreeAccessDenied { inaccessible_count } => {
            // Distinct from ordinary validation (INVALID_ARGUMENT): a cascade delete was
            // refused because the actor cannot read every node in the subtree (ADR-041).
            // FAILED_PRECONDITION + the count in metadata lets the frontend recognise the
            // refusal and show a dedicated modal. Mirrors the VersionConflict metadata
            // attachment above.
            let message = format!(
                "Delete refused: subtree contains {} node(s) not accessible to the current actor",
                inaccessible_count
            );
            let mut status = Status::failed_precondition(message);
            if let Ok(val) = inaccessible_count
                .to_string()
                .parse::<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>()
            {
                status
                    .metadata_mut()
                    .insert("x-subtree-inaccessible-count", val);
            }
            status
        }
        OpsError::TreeTooLarge {
            node_id,
            count,
            max,
        } => {
            // RESOURCE_EXHAUSTED, not INTERNAL or INVALID_ARGUMENT: the request is
            // well-formed and the server is healthy, but this RPC has a stated
            // maximum document size the subtree exceeds. The count/max in metadata
            // let a caller report or log the concrete numbers without parsing the
            // message.
            let message = format!(
                "Subtree at node '{node_id}' has {count} nodes, exceeding the maximum of {max} supported by GetChildrenTree"
            );
            let mut status = Status::resource_exhausted(message);
            if let Ok(val) = count
                .to_string()
                .parse::<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>()
            {
                status.metadata_mut().insert("x-tree-node-count", val);
            }
            if let Ok(val) = max
                .to_string()
                .parse::<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>()
            {
                status.metadata_mut().insert("x-tree-node-max", val);
            }
            status
        }
        OpsError::ValidationFailed(msg) => {
            Status::invalid_argument(format!("Validation failed: {}", msg))
        }
        OpsError::InvalidParams(msg) => Status::invalid_argument(msg),
        OpsError::Internal(msg) => Status::internal(msg),
        OpsError::PlayRuleRejected {
            node_id,
            play_id,
            rule_name,
            message,
        } => {
            // FAILED_PRECONDITION, not ABORTED (which VersionConflict uses):
            // unlike an OCC race, retrying this exact write is not expected
            // to succeed — the rule's condition still holds against
            // unchanged state. Mirrors `SubtreeAccessDenied`'s reasoning
            // above: a well-formed request, refused because of current
            // graph state. Structured `x-play-rule-rejected-bin` metadata
            // lets a caller distinguish this from every other
            // FAILED_PRECONDITION this daemon returns, the same way
            // `x-subtree-inaccessible-count` does for the access-gate
            // refusal.
            //
            // The `-bin` suffix (and `MetadataValue<Binary>`, not `Ascii`)
            // is deliberate: `message` is author-supplied rejection text and
            // routinely contains non-ASCII bytes (em dashes, curly quotes,
            // accents, emoji). Parsing the JSON payload as
            // `MetadataValue<Ascii>` fails for any such byte and there is no
            // way to recover — the metadata would silently vanish for
            // exactly the messages most likely in real playbooks. gRPC's
            // binary-metadata convention (a key ending in `-bin`, whose
            // value tonic transports as raw bytes and base64-encodes on the
            // wire) sidesteps that: `MetadataValue::<Binary>::from_bytes` is
            // infallible, so the payload can never be dropped here.
            let status_message = format!(
                "Play rule '{}' (play {}) rejected the write to node {}: {}",
                rule_name, play_id, node_id, message
            );
            let mut status = Status::failed_precondition(status_message);
            let payload = serde_json::json!({
                "node_id": node_id,
                "play_id": play_id,
                "rule_name": rule_name,
                "message": message,
            });
            if let Ok(json) = serde_json::to_string(&payload) {
                let val = tonic::metadata::MetadataValue::<tonic::metadata::Binary>::from_bytes(
                    json.as_bytes(),
                );
                status
                    .metadata_mut()
                    .insert_bin("x-play-rule-rejected-bin", val);
            }
            status
        }
        OpsError::TreeInvariantViolation(violation) => {
            // FAILED_PRECONDITION for the same reason as `PlayRuleRejected`:
            // a well-formed write refused because of current graph state,
            // which retrying unchanged will not fix — the caller must first
            // change that state (remove the membership, move the node out
            // of the subtree). The `x-tree-invariant-violation-bin` payload
            // names the rule and the nodes involved, so a client can explain
            // the refusal without parsing the message. Binary metadata
            // because `detail` carries non-ASCII punctuation (em dashes, §).
            let mut status = Status::failed_precondition(violation.to_string());
            let payload = serde_json::json!({
                "rule": violation.rule.as_str(),
                "node_id": violation.node_id,
                "related_ids": violation.related_ids,
                "detail": violation.detail,
            });
            if let Ok(json) = serde_json::to_string(&payload) {
                let val = tonic::metadata::MetadataValue::<tonic::metadata::Binary>::from_bytes(
                    json.as_bytes(),
                );
                status
                    .metadata_mut()
                    .insert_bin("x-tree-invariant-violation-bin", val);
            }
            status
        }
    }
}

fn service_error_to_status(err: NodeServiceError) -> Status {
    ops_error_to_status(OpsError::from(err))
}

fn markdown_error_to_status(err: nodespace_core::markdown::MarkdownError) -> Status {
    use nodespace_core::markdown::MarkdownError;
    match err {
        MarkdownError::InvalidParams(msg) | MarkdownError::NeedsAgreement(msg) => {
            Status::invalid_argument(msg)
        }
        MarkdownError::NotFound(msg) => Status::not_found(msg),
        MarkdownError::CreationFailed(msg) => Status::internal(msg),
        MarkdownError::Internal(msg) => Status::internal(msg),
        MarkdownError::AlreadyExists { message, .. } => Status::already_exists(message),
    }
}

/// Map a typed-update error to a gRPC status. A version conflict embeds the
/// node's authoritative current state so the client can hydrate without a
/// second round-trip (mirrors `node_ops::update_node` for generic updates),
/// converted as every other response is, inherited buckets folded in, so the
/// payload matches their wire shape — the client writes it straight into its
/// store, where type-specific fields are read from the top level.
async fn typed_update_error_to_status(
    node_service: &nodespace_core::services::NodeService,
    err: NodeServiceError,
) -> Status {
    match err {
        NodeServiceError::VersionConflict {
            node_id,
            expected_version,
            actual_version,
        } => {
            let current_node = match node_service.get_node(&node_id).await {
                Ok(Some(node)) => {
                    nodespace_core::ops::node_ops::nodes_to_typed_values(node_service, vec![node])
                        .await
                        .ok()
                        .and_then(|mut values| values.pop())
                }
                _ => None,
            };
            ops_error_to_status(OpsError::VersionConflict {
                node_id,
                expected: expected_version,
                actual: actual_version,
                current_node,
            })
        }
        e => service_error_to_status(e),
    }
}

/// The wire form of a hierarchy write's [`ChildPlacement`] under `parent_id`.
fn child_placement_to_proto(
    parent_id: &str,
    placement: &ChildPlacement,
) -> crate::nodespace::ChildPlacement {
    crate::nodespace::ChildPlacement {
        parent_id: parent_id.to_string(),
        order: placement.order,
        respread: placement
            .respread
            .iter()
            .map(|(node_id, order)| crate::nodespace::SiblingOrder {
                node_id: node_id.clone(),
                order: *order,
            })
            .collect(),
    }
}

fn skill_comparison_to_proto(comparison: skill_ops::SkillComparison) -> SkillComparison {
    match comparison {
        skill_ops::SkillComparison::Compared(closest) => SkillComparison {
            closest: closest
                .into_iter()
                .map(|skill| CloseSkill {
                    id: skill.id,
                    name: skill.name,
                    similarity: skill.similarity,
                    use_for: skill.use_for,
                    not_for: skill.not_for,
                })
                .collect(),
            unavailable: None,
        },
        skill_ops::SkillComparison::Unavailable(reason) => SkillComparison {
            closest: Vec::new(),
            unavailable: Some(reason),
        },
    }
}

fn node_response(node: Node) -> NodeResponse {
    NodeResponse {
        skill_comparison: None,
        placement: None,
        node_id: node.id.clone(),
        node_type: node.node_type.clone(),
        node_data: Some(node_to_proto(node)),
    }
}

/// Decode a proto tri-state string: unset → no change, `clear` → clear,
/// otherwise set.
fn optional_string_clear(wrapper: Option<OptionalStringClear>) -> Option<Option<String>> {
    wrapper.map(|w| if w.clear { None } else { Some(w.value) })
}

/// [`optional_string_clear`] for a `priority` field on the shared scale.
fn optional_priority_clear(wrapper: Option<OptionalStringClear>) -> Option<Option<Priority>> {
    optional_string_clear(wrapper).map(|value| value.as_deref().map(Priority::from_value))
}

fn parse_optional_timestamp(
    wrapper: Option<OptionalTimestampClear>,
    field_name: &str,
) -> Result<Option<Option<String>>, String> {
    match wrapper {
        None => Ok(None),
        Some(w) if w.clear => Ok(Some(None)),
        Some(w) => {
            let date_str = normalize_date_for_storage(&w.value).ok_or_else(|| {
                format!(
                    "Invalid date format for {}: '{}'. Expected YYYY-MM-DD or ISO8601",
                    field_name, w.value
                )
            })?;
            Ok(Some(Some(date_str)))
        }
    }
}

fn normalize_date_for_storage(s: &str) -> Option<String> {
    use chrono::NaiveDate;
    if NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok() {
        return Some(s.to_string());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.format("%Y-%m-%d").to_string());
    }
    if let Ok(dt) = s.parse::<DateTime<Utc>>() {
        return Some(dt.format("%Y-%m-%d").to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    /// A match whose root cannot be read is still returned, as its own root
    /// with no title, and the matches after it keep their real roots.
    #[tokio::test]
    async fn a_failed_root_lookup_leaves_the_match_as_its_own_root() {
        let node = |id: &str| NodeData {
            id: id.to_string(),
            node_type: "text".to_string(),
            content: format!("match {id}"),
            properties: "{}".to_string(),
            version: 1,
            lifecycle_status: "active".to_string(),
            created_at: String::new(),
            modified_at: String::new(),
            markdown: String::new(),
            title: None,
        };
        let nodes = [node("a"), node("b"), node("c")];
        let contexts = match_contexts_with(&nodes, Some("match"), |n| {
            let id = n.id;
            async move {
                if id == "b" {
                    Err(NodeServiceError::from_store(anyhow::anyhow!(
                        "store unavailable"
                    )))
                } else {
                    Ok(("root".to_string(), Some("Root title".to_string())))
                }
            }
        })
        .await;
        assert_eq!(contexts.len(), 3);
        assert_eq!(contexts[0].root_id, "root");
        assert_eq!(contexts[0].root_title.as_deref(), Some("Root title"));
        assert_eq!(contexts[1].root_id, "b");
        assert_eq!(contexts[1].root_title, None);
        assert_eq!(contexts[1].snippet.as_deref(), Some("match b"));
        assert_eq!(contexts[2].root_id, "root");
    }

    /// A snippet shows the match with a little text either side, on one line,
    /// and an ellipsis marks each cut end.
    #[test]
    fn a_snippet_is_the_text_around_the_first_match_with_cut_ends_marked() {
        let content = format!("{}needle{}", "a ".repeat(60), " b".repeat(60));
        let snippet = snippet_around(&content, "needle");
        assert!(snippet.starts_with('\u{2026}'), "{snippet}");
        assert!(snippet.ends_with('\u{2026}'), "{snippet}");
        assert!(snippet.contains("a a needle b b"), "{snippet}");
        assert!(snippet.chars().count() < 100, "{snippet}");
    }

    /// Short content is returned whole, without ellipses; the match is found
    /// whatever its case, line breaks become spaces, and text outside ASCII
    /// does not split a character.
    #[test]
    fn a_snippet_of_short_content_is_whole_and_case_insensitive_on_one_line() {
        assert_eq!(
            snippet_around("Fix the Login\nbug", "login"),
            "Fix the Login bug"
        );
        assert_eq!(
            snippet_around("caf\u{e9} na\u{ef}ve", "NA\u{ef}VE"),
            "caf\u{e9} na\u{ef}ve"
        );
        // The match sits past the window, so a missed (case-different) match
        // would show the start of the content instead.
        let late = format!("{}Needle", "filler ".repeat(30));
        let snippet = snippet_around(&late, "nEEDLE");
        assert!(
            snippet.starts_with('\u{2026}') && snippet.ends_with("Needle"),
            "{snippet}"
        );
        let long = format!("{}x", "\u{e9}".repeat(100));
        assert!(snippet_around(&long, "x").starts_with('\u{2026}'));
    }

    use super::*;
    use crate::db_routing::DATABASE_ID_HEADER;
    use crate::services::database_manager::DatabaseManager;
    use crate::services::SharedContext;
    use nodespace_agent::pty::PtySessionManager;
    use nodespace_core::db::{SqliteStore, TreeInvariantViolation};
    use nodespace_core::ops::node_ops;
    use nodespace_core::services::{
        CollectionService, EmbeddingScheduler, NodeService as CoreNodeService,
    };
    use nodespace_nlp_engine::EmbeddingService;
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio::sync::watch;
    use tokio_stream::StreamExt;

    /// Declare a text field `name` in the `custom_fields` of the built-in type
    /// `type_id`, through `update_schema` as a user does.
    async fn declare_custom_field(
        svc: &NodeServiceImpl,
        type_id: &str,
        name: &str,
        field_type: &str,
    ) {
        nodespace_core::schema::handle_update_schema(
            &svc.node_service,
            serde_json::json!({
                "schema_id": type_id,
                "add_fields": [{ "name": name, "type": field_type }]
            }),
        )
        .await
        .expect("a custom field is added through update_schema");
    }

    async fn make_service() -> (Arc<NodeServiceImpl>, TempDir) {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let mut store = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let core_svc = Arc::new(CoreNodeService::new(&mut store).await.unwrap());
        let svc = Arc::new(NodeServiceImpl::new(
            core_svc,
            Arc::new(tokio::sync::RwLock::new(None)),
            Arc::new(EmbeddingScheduler::new()),
        ));
        (svc, tmp)
    }

    #[tokio::test]
    async fn node_service_accessor_returns_the_same_underlying_service() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let mut store = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let core_svc = Arc::new(CoreNodeService::new(&mut store).await.unwrap());
        let svc = NodeServiceImpl::new(
            core_svc.clone(),
            Arc::new(tokio::sync::RwLock::new(None)),
            Arc::new(EmbeddingScheduler::new()),
        );
        // The accessor must hand back the exact same NodeService (same allocation)
        // the impl serves, so a host can compose over it without opening a second
        // store on the same file.
        assert!(Arc::ptr_eq(&svc.node_service(), &core_svc));
    }

    /// `get_workflow_state` without a wired playbook lifecycle (the default
    /// for `make_service()`, matching a test/tool-less construction) returns
    /// UNAVAILABLE rather than panicking — the RPC must degrade gracefully,
    /// not assume the engine is always present.
    #[tokio::test]
    async fn get_workflow_state_without_playbook_lifecycle_is_unavailable() {
        let (svc, _tmp) = make_service().await;

        let node_id = svc
            .create_node(Request::new(crate::nodespace::CreateNodeRequest {
                compare_skills: false,
                id: None,
                node_type: "text".to_string(),
                content: "hello".to_string(),
                parent_id: None,
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                properties: "{}".to_string(),
                position: None,
                relationships: Vec::new(),
            }))
            .await
            .unwrap()
            .into_inner()
            .node_id;

        let status = svc
            .get_workflow_state(Request::new(GetWorkflowStateRequest { node_id }))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unavailable);
    }

    /// End-to-end: a Play activated directly on the wired lifecycle manager
    /// is found and evaluated by the `GetWorkflowState` RPC for a real node.
    #[tokio::test]
    async fn get_workflow_state_rpc_evaluates_active_play_rules() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let mut store = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let core_svc = Arc::new(CoreNodeService::new(&mut store).await.unwrap());

        let lifecycle = Arc::new(std::sync::RwLock::new(
            nodespace_core::playbook::PlaybookLifecycleManager::new(),
        ));
        {
            let mut lm = lifecycle.write().unwrap();
            let play = nodespace_core::models::Node::new(
                "play".to_string(),
                "test play".to_string(),
                serde_json::json!({
                    "play": {
                        "rules": [{
                            "name": "r1",
                            "description": "Test rule",
                            "trigger": { "type": "graph_event", "on": "node_created", "select": { "target_type": "text" } },
                            "conditions": [{ "expr": "node.content == 'hello'", "description": "Test condition" }],
                            "actions": []
                        }]
                    }
                }),
            );
            lm.activate_play(&play).unwrap();
        }

        let svc = NodeServiceImpl::new(
            core_svc,
            Arc::new(tokio::sync::RwLock::new(None)),
            Arc::new(EmbeddingScheduler::new()),
        )
        .with_playbook_lifecycle(lifecycle);

        let node_id = svc
            .create_node(Request::new(crate::nodespace::CreateNodeRequest {
                compare_skills: false,
                id: None,
                node_type: "text".to_string(),
                content: "hello".to_string(),
                parent_id: None,
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                properties: "{}".to_string(),
                position: None,
                relationships: Vec::new(),
            }))
            .await
            .unwrap()
            .into_inner()
            .node_id;

        let response = svc
            .get_workflow_state(Request::new(GetWorkflowStateRequest { node_id }))
            .await
            .unwrap()
            .into_inner();

        let state: serde_json::Value = serde_json::from_str(&response.result_json).unwrap();
        assert_eq!(state["scope"], serde_json::json!(["local"]));
        assert_eq!(state["rules"].as_array().unwrap().len(), 1);
        assert_eq!(state["rules"][0]["all_conditions_satisfied"], true);
    }

    /// A service with the seeded task-blockers Play live on the write path,
    /// and two open tasks, the first blocking the second.
    async fn make_service_with_a_blocked_task() -> (NodeServiceImpl, String, String, TempDir) {
        use nodespace_core::playbook::core_plays::TASK_BLOCKERS_PLAY_ID;

        let tmp = TempDir::new().unwrap();
        let mut store = Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let core_svc = Arc::new(CoreNodeService::new(&mut store).await.unwrap());

        let lifecycle = Arc::new(std::sync::RwLock::new(
            nodespace_core::playbook::PlaybookLifecycleManager::new(),
        ));
        let play = core_svc
            .get_node(TASK_BLOCKERS_PLAY_ID)
            .await
            .unwrap()
            .expect("the task-blockers play is seeded");
        lifecycle.write().unwrap().activate_play(&play).unwrap();
        core_svc.set_playbook_lifecycle(lifecycle.clone());

        let mut tasks = Vec::new();
        for title in ["Blocker", "Blocked"] {
            tasks.push(
                core_svc
                    .create_node(nodespace_core::models::Node::new(
                        "task".to_string(),
                        title.to_string(),
                        serde_json::json!({ "status": "open" }),
                    ))
                    .await
                    .unwrap(),
            );
        }
        core_svc
            .create_relationship(&tasks[0], "blocks", &tasks[1], serde_json::json!({}))
            .await
            .unwrap();

        let svc = NodeServiceImpl::new(
            core_svc,
            Arc::new(tokio::sync::RwLock::new(None)),
            Arc::new(EmbeddingScheduler::new()),
        )
        .with_playbook_lifecycle(lifecycle);
        let blocked = tasks.pop().unwrap();
        let blocker = tasks.pop().unwrap();
        (svc, blocker, blocked, tmp)
    }

    fn start_request(node_id: &str) -> crate::nodespace::UpdateNodeRequest {
        crate::nodespace::UpdateNodeRequest {
            node_id: node_id.to_string(),
            content: None,
            node_type: None,
            properties: Some(r#"{"status":"in_progress"}"#.to_string()),
            version: None,
            add_to_collections: Vec::new(),
            add_to_collection_ids: Vec::new(),
            remove_from_collection_ids: Vec::new(),
            lifecycle_status: None,
            typed_client: false,
            ..Default::default()
        }
    }

    /// DryRunUpdateNode answers with the rule that would refuse the write,
    /// or that none would, and writes nothing either way: the node keeps its
    /// status and its version. The UpdateNode it predicts is then refused by
    /// that rule, with that message.
    #[tokio::test]
    async fn dry_run_update_node_reports_the_rejecting_rule_and_writes_nothing() {
        use nodespace_core::playbook::core_plays::TASK_BLOCKERS_PLAY_ID;
        let (svc, blocker, blocked, _tmp) = make_service_with_a_blocked_task().await;
        let before = svc.node_service.get_node(&blocked).await.unwrap().unwrap();

        let rejected = svc
            .dry_run_update_node(Request::new(start_request(&blocked)))
            .await
            .unwrap()
            .into_inner();
        assert!(!rejected.allowed);
        assert!(!rejected.unresolved);
        assert_eq!(rejected.node_id, blocked);
        assert_eq!(rejected.version, before.version);
        assert_eq!(rejected.play_id, TASK_BLOCKERS_PLAY_ID);
        assert_eq!(rejected.rule_name, "reject-starting-a-blocked-task");
        assert!(
            rejected
                .message
                .contains("blocked by a task that is not finished"),
            "{}",
            rejected.message
        );
        assert_eq!(
            svc.node_service.get_node(&blocked).await.unwrap().unwrap(),
            before,
            "a dry run writes nothing"
        );

        let refused = svc
            .update_node(Request::new(start_request(&blocked)))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert!(refused.message().contains(&rejected.message), "{refused:?}");

        let allowed = svc
            .dry_run_update_node(Request::new(start_request(&blocker)))
            .await
            .unwrap()
            .into_inner();
        assert!(allowed.allowed);
        assert!(allowed.play_id.is_empty() && allowed.message.is_empty());
        let unchanged = svc.node_service.get_node(&blocker).await.unwrap().unwrap();
        assert_eq!(unchanged.version, allowed.version);
        assert_eq!(unchanged.properties["task"]["status"], "open");
    }

    /// A dry run holds to a version the caller names, as the write does, and
    /// refuses a request that names a collection change, which no rule is
    /// asked about.
    #[tokio::test]
    async fn dry_run_update_node_checks_the_version_and_refuses_collection_changes() {
        let (svc, blocker, _blocked, _tmp) = make_service_with_a_blocked_task().await;
        let version = svc
            .node_service
            .get_node(&blocker)
            .await
            .unwrap()
            .unwrap()
            .version;

        let stale = svc
            .dry_run_update_node(Request::new(crate::nodespace::UpdateNodeRequest {
                version: Some(version + 1),
                ..start_request(&blocker)
            }))
            .await
            .unwrap_err();
        assert_eq!(stale.code(), tonic::Code::Aborted);
        assert!(stale.metadata().get("x-version-conflict").is_some());

        let current = svc
            .dry_run_update_node(Request::new(crate::nodespace::UpdateNodeRequest {
                version: Some(version),
                ..start_request(&blocker)
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(current.allowed);

        let with_collection = svc
            .dry_run_update_node(Request::new(crate::nodespace::UpdateNodeRequest {
                add_to_collections: vec!["work".to_string()],
                ..start_request(&blocker)
            }))
            .await
            .unwrap_err();
        assert_eq!(with_collection.code(), tonic::Code::InvalidArgument);
        assert!(
            with_collection
                .message()
                .contains("Collection changes are not evaluated"),
            "{with_collection:?}"
        );
    }

    /// A saved query with a `permitted` filter returns what the rules would
    /// let through, over RunSavedQuery and ExecuteQuery alike, and CountQuery
    /// agrees.
    #[tokio::test]
    async fn a_permitted_filter_runs_over_the_query_rpcs() {
        let (svc, blocker, _blocked, _tmp) = make_service_with_a_blocked_task().await;
        let filters = serde_json::json!([
            { "type": "property", "operator": "equals", "property": "status", "value": "open" },
            { "type": "permitted", "operator": "equals", "property": "status", "value": "in_progress" }
        ]);
        svc.node_service
            .create_node(nodespace_core::models::Node::new(
                "query".to_string(),
                "Startable tasks".to_string(),
                serde_json::json!({ "target_type": "task", "filters": filters }),
            ))
            .await
            .unwrap();

        let run = svc
            .run_saved_query(Request::new(crate::nodespace::RunSavedQueryRequest {
                query: "Startable tasks".to_string(),
                filters_json: None,
                limit: 0,
                with_context: false,
                paths_json: None,
                depth: None,
            }))
            .await
            .unwrap()
            .into_inner();
        let ids: Vec<&str> = run.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, [blocker.as_str()]);
        assert_eq!(run.permitted_unresolved, 0);

        let request = || {
            Request::new(ExecuteQueryRequest {
                own_scope: false,
                target_type: "task".to_string(),
                filters_json: Some(filters.to_string()),
                sorting_json: None,
                limit: 0,
            })
        };
        let executed = svc.execute_query(request()).await.unwrap().into_inner();
        let ids: Vec<&str> = executed.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, [blocker.as_str()]);
        let counted = svc.count_query(request()).await.unwrap().into_inner();
        assert_eq!(counted.count, 1);
    }

    /// A query for `task` returns an issue too. By default each row is
    /// projected to `task`: the issue's own status reads as the task status
    /// it maps to, and its own fields are left out. With `own_scope` the row
    /// is the node as it is, which is what a client that keeps one copy of a
    /// node must be given. The filter is evaluated at `task` scope either way.
    #[tokio::test]
    async fn a_task_query_returns_an_issue_projected_or_at_its_own_scope() {
        let (svc, _tmp) = make_service().await;
        let issue_id = "b4b2c3d4-e5f6-7890-abcd-ef1234567890";
        svc.create_node(create_typed_request(
            issue_id,
            "issue",
            "Ship it",
            r#"{"status":"changes_requested","priority":"high","pull_request":{"title":"PR 7","url":"https://example.com/pull/7"}}"#,
        ))
        .await
        .unwrap();

        // The row as the frontend receives it: the typed wire shape.
        let typed = |node: &crate::nodespace::NodeData| {
            let properties: serde_json::Value =
                serde_json::from_str(&node.properties).expect("properties are JSON");
            let node = nodespace_core::models::Node::new_with_id(
                node.id.clone(),
                node.node_type.clone(),
                node.content.clone(),
                properties,
            );
            nodespace_core::models::node_to_typed_value(node).unwrap()
        };
        let in_progress = r#"[{"type":"property","operator":"equals","property":"status","value":"in_progress"}]"#;

        for own_scope in [false, true] {
            let executed = svc
                .execute_query(Request::new(ExecuteQueryRequest {
                    own_scope,
                    target_type: "task".to_string(),
                    filters_json: Some(in_progress.to_string()),
                    sorting_json: None,
                    limit: 0,
                }))
                .await
                .unwrap()
                .into_inner();
            let listed = svc
                .query_nodes_simple(Request::new(QueryNodesSimpleRequest {
                    own_scope,
                    with_root: false,
                    node_type: Some("task".to_string()),
                    ..Default::default()
                }))
                .await
                .unwrap()
                .into_inner();

            for (rpc, nodes) in [
                ("execute_query", executed.nodes),
                ("query_nodes_simple", listed.nodes),
            ] {
                assert_eq!(nodes.len(), 1, "{rpc} (own_scope: {own_scope})");
                let row = typed(&nodes[0]);
                assert_eq!(row["nodeType"], "issue", "{rpc}");
                assert_eq!(row["priority"], "high", "{rpc}");
                if own_scope {
                    assert_eq!(row["status"], "changes_requested", "{rpc}: {row}");
                    assert_eq!(
                        row["pullRequest"]["url"], "https://example.com/pull/7",
                        "{rpc}: {row}"
                    );
                } else {
                    assert_eq!(row["status"], "in_progress", "{rpc}: {row}");
                    assert!(row.get("pullRequest").is_none(), "{rpc}: {row}");
                }
            }
        }
    }

    /// The FindDuplicate RPC surfaces an existing node on a
    /// uniqueness-flagged match (case-folded), and returns an EMPTY response
    /// (empty node_id, no node_data) — never NotFound, never an error — when there
    /// is no duplicate. That empty-not-error convention is the suggest-don't-block
    /// contract (ADR-065): "no duplicate" is an ordinary answer the caller acts on.
    #[tokio::test]
    async fn find_duplicate_rpc_returns_match_or_empty() {
        let (svc, _tmp) = make_service().await;

        let alice_id = svc
            .create_node(Request::new(crate::nodespace::CreateNodeRequest {
                compare_skills: false,
                id: None,
                node_type: "person".to_string(),
                content: String::new(),
                parent_id: None,
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                properties: r#"{"person":{"first_name":"Alice","email":"alice@example.com"}}"#
                    .to_string(),
                position: None,
                relationships: Vec::new(),
            }))
            .await
            .unwrap()
            .into_inner()
            .node_id;

        // A colliding email (case-folded — person.email is unique_case_insensitive)
        // surfaces the existing person.
        let hit = svc
            .find_duplicate(Request::new(crate::nodespace::FindDuplicateRequest {
                node_type: "person".to_string(),
                field: "email".to_string(),
                value: "ALICE@example.com".to_string(),
                exclude_id: None,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            hit.node_id, alice_id,
            "a colliding email must surface the existing person"
        );
        assert!(hit.node_data.is_some());

        // A never-seen email → empty response, not an error.
        let miss = svc
            .find_duplicate(Request::new(crate::nodespace::FindDuplicateRequest {
                node_type: "person".to_string(),
                field: "email".to_string(),
                value: "nobody@example.com".to_string(),
                exclude_id: None,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(miss.node_id.is_empty(), "no duplicate → empty node_id");
        assert!(miss.node_data.is_none(), "no duplicate → no node_data");

        // exclude_id excludes the caller's own node from matching itself — the
        // fix for a real false-negative: a caller that checks AFTER its own
        // write has already landed the same value would otherwise match itself
        // and never see the real, other, existing duplicate.
        let self_excluded = svc
            .find_duplicate(Request::new(crate::nodespace::FindDuplicateRequest {
                node_type: "person".to_string(),
                field: "email".to_string(),
                value: "alice@example.com".to_string(),
                exclude_id: Some(alice_id.clone()),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(
            self_excluded.node_id.is_empty(),
            "excluding the only holder of a value must report no duplicate, \
             not the excluded node itself"
        );

        // With a second, genuinely different person holding the same value,
        // excluding the first must still surface the second.
        let bob_id = svc
            .create_node(Request::new(crate::nodespace::CreateNodeRequest {
                compare_skills: false,
                id: None,
                node_type: "person".to_string(),
                content: String::new(),
                parent_id: None,
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                properties: r#"{"person":{"first_name":"Bob","email":"alice@example.com"}}"#
                    .to_string(),
                position: None,
                relationships: Vec::new(),
            }))
            .await
            .unwrap()
            .into_inner()
            .node_id;
        let other_found = svc
            .find_duplicate(Request::new(crate::nodespace::FindDuplicateRequest {
                node_type: "person".to_string(),
                field: "email".to_string(),
                value: "alice@example.com".to_string(),
                exclude_id: Some(alice_id.clone()),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            other_found.node_id, bob_id,
            "excluding Alice must still surface Bob as the real duplicate"
        );
    }

    /// ADR-068: the conflict-journal RPCs round-trip a `UniqueFieldCollision`
    /// record end to end through proto — `ListConflicts`, `ConflictsForNode`,
    /// and `ResolveConflict` — proving the wire conversion
    /// (`conflict_record_to_proto`), not just the already-covered core logic.
    #[tokio::test]
    async fn conflict_journal_rpcs_round_trip_a_unique_field_collision() {
        let (svc, _tmp) = make_service().await;

        let alice_id = svc
            .create_node(Request::new(crate::nodespace::CreateNodeRequest {
                compare_skills: false,
                id: None,
                node_type: "person".to_string(),
                content: String::new(),
                parent_id: None,
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                properties: r#"{"person":{"first_name":"Alice","email":"alice@example.com"}}"#
                    .to_string(),
                position: None,
                relationships: Vec::new(),
            }))
            .await
            .unwrap()
            .into_inner()
            .node_id;

        // A colliding email journals a UniqueFieldCollision naming both.
        let bob_id = svc
            .create_node(Request::new(crate::nodespace::CreateNodeRequest {
                compare_skills: false,
                id: None,
                node_type: "person".to_string(),
                content: String::new(),
                parent_id: None,
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                properties: r#"{"person":{"first_name":"Bob","email":"alice@example.com"}}"#
                    .to_string(),
                position: None,
                relationships: Vec::new(),
            }))
            .await
            .unwrap()
            .into_inner()
            .node_id;

        // ConflictsForNode: Alice's node names exactly one open record.
        let for_alice = svc
            .conflicts_for_node(Request::new(crate::nodespace::ConflictsForNodeRequest {
                node_id: alice_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(for_alice.conflicts.len(), 1);
        let record = &for_alice.conflicts[0];
        assert_eq!(record.kind, "unique_field_collision");
        assert_eq!(record.status, "open");
        let mut node_ids = record.node_ids.clone();
        node_ids.sort();
        let mut expected = vec![alice_id.clone(), bob_id.clone()];
        expected.sort();
        assert_eq!(node_ids, expected);
        let detail: serde_json::Value = serde_json::from_str(&record.detail).unwrap();
        assert_eq!(detail["field"], "email");

        // ListConflicts with a kind filter surfaces the same record.
        let listed = svc
            .list_conflicts(Request::new(crate::nodespace::ListConflictsRequest {
                status: Some("open".to_string()),
                kind: Some("unique_field_collision".to_string()),
                limit: 0,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(listed.conflicts.iter().any(|c| c.id == record.id));

        // ResolveConflict(dismiss) transitions status and is reflected on
        // both a fresh ListConflicts and ConflictsForNode read.
        let resolved = svc
            .resolve_conflict(Request::new(crate::nodespace::ResolveConflictRequest {
                conflict_id: record.id.clone(),
                resolution: r#"{"action":"dismiss"}"#.to_string(),
            }))
            .await
            .unwrap()
            .into_inner();
        let resolved_record = resolved.conflict.expect("resolve must return the record");
        assert_eq!(resolved_record.status, "dismissed");

        let for_alice_after = svc
            .conflicts_for_node(Request::new(crate::nodespace::ConflictsForNodeRequest {
                node_id: alice_id,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(for_alice_after.conflicts[0].status, "dismissed");
    }

    /// ADR-037: the RPC wiring for `GetLocalPerson` resolves the
    /// SAME seeded PersonNode a direct core query sees — proves the proto
    /// conversion (node_to_proto / OptionalNodeResponse) round-trips, not
    /// just the already-covered core logic.
    /// A pending update reports whether this build holds its shipped version:
    /// true for a seed in a compiled table, false for one in none, which can
    /// then only be kept.
    #[tokio::test]
    async fn pending_seed_updates_report_whether_the_shipped_version_is_compiled_in() {
        use nodespace_core::markdown::{prepare_nodes_from_template, NodeTemplate};
        use nodespace_core::models::{SeedAspect, SkillFields};
        use nodespace_core::playbook::core_plays::PARENT_TASK_COMPLETION_PLAY_ID;

        let (svc, _tmp) = make_service().await;
        let uncompiled_id = "3d2b7c1e-5f4a-4e8b-9c6d-1a2b3c4d5e6f";
        let uncompiled = NodeTemplate::skill(
            uncompiled_id,
            "A Workflow's Overview",
            SkillFields::default(),
            "Body.",
        );
        svc.node_service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&uncompiled).unwrap()])
            .await
            .unwrap();
        for (node_id, aspect) in [
            (PARENT_TASK_COMPLETION_PLAY_ID, SeedAspect::Config),
            (uncompiled_id, SeedAspect::Guidance),
        ] {
            svc.node_service
                .store()
                .record_pending_seed_update(node_id, aspect, "a-newer-fingerprint")
                .await
                .unwrap();
        }

        let updates = svc
            .list_pending_seed_updates(Request::new(ListPendingSeedUpdatesRequest {}))
            .await
            .unwrap()
            .into_inner()
            .updates;
        let available = |node_id: &str| {
            updates
                .iter()
                .find(|u| u.node_id == node_id)
                .unwrap_or_else(|| panic!("{node_id} is pending: {updates:?}"))
                .shipped_available
        };
        assert!(available(PARENT_TASK_COMPLETION_PLAY_ID));
        assert!(!available(uncompiled_id));

        // Showing or taking it is refused; keeping it is not.
        let show = svc
            .get_pending_seed_update(Request::new(PendingSeedUpdateRef {
                node_id: uncompiled_id.to_string(),
                aspect: "guidance".to_string(),
            }))
            .await
            .unwrap_err();
        assert_eq!(show.code(), tonic::Code::FailedPrecondition);
        svc.resolve_pending_seed_update(Request::new(ResolvePendingSeedUpdateRequest {
            node_id: uncompiled_id.to_string(),
            aspect: "guidance".to_string(),
            choice: SeedUpdateChoice::KeepMine as i32,
        }))
        .await
        .unwrap();
    }

    /// A pending update to a core schema's context paths is listed, shown
    /// with the shipped paths beside the user's, and settled either way,
    /// through the same three RPCs as any seed's.
    #[tokio::test]
    async fn a_pending_context_paths_update_is_listed_shown_kept_and_taken() {
        use nodespace_core::models::core_schemas::get_core_schemas;
        use nodespace_core::models::SeedAspect;

        let (svc, _tmp) = make_service().await;
        let shipped = ["spec", "decisions", "spec.decisions"];
        let theirs = ["spec", "decisions"];
        nodespace_core::schema::handle_update_schema(
            &svc.node_service,
            serde_json::json!({ "schema_id": "issue", "remove_context_paths": ["spec.decisions"] }),
        )
        .await
        .unwrap();
        let stored = || async {
            svc.node_service
                .get_schema_node("issue")
                .await
                .unwrap()
                .unwrap()
                .context_paths
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        let pending = || async {
            svc.list_pending_seed_updates(Request::new(ListPendingSeedUpdatesRequest {}))
                .await
                .unwrap()
                .into_inner()
                .updates
        };
        let issue_ref = || PendingSeedUpdateRef {
            node_id: "issue".to_string(),
            aspect: "context_paths".to_string(),
        };
        let resolve = |choice: SeedUpdateChoice| {
            svc.resolve_pending_seed_update(Request::new(ResolvePendingSeedUpdateRequest {
                node_id: "issue".to_string(),
                aspect: "context_paths".to_string(),
                choice: choice as i32,
            }))
        };

        // Nothing is pending while what ships is what they edited.
        assert!(pending().await.is_empty());
        let none = svc
            .get_pending_seed_update(Request::new(issue_ref()))
            .await
            .unwrap_err();
        assert_eq!(none.code(), tonic::Code::NotFound);

        // A build that shipped other paths held its change back.
        let mut other_build = get_core_schemas();
        other_build
            .iter_mut()
            .find(|schema| schema.envelope.id == "issue")
            .unwrap()
            .context_paths = vec!["spec".parse().unwrap(), "decisions".parse().unwrap()];
        svc.node_service
            .reconcile_core_context_paths(&other_build)
            .await
            .unwrap();

        let listed = pending().await;
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].node_id, "issue");
        assert_eq!(listed[0].node_type, "schema");
        assert_eq!(listed[0].aspect, "context_paths");
        assert!(listed[0].shipped_available);

        // Shown against what this build ships.
        let detail = svc
            .get_pending_seed_update(Request::new(issue_ref()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(detail.shipped, shipped.join("\n"));
        assert_eq!(detail.yours, theirs.join("\n"));

        // Kept: settled, and their paths untouched.
        let kept = resolve(SeedUpdateChoice::KeepMine)
            .await
            .unwrap()
            .into_inner()
            .update
            .unwrap();
        assert_eq!(kept.aspect, "context_paths");
        assert!(kept.shipped_available);
        assert!(pending().await.is_empty());
        assert_eq!(stored().await, theirs);
        let again = resolve(SeedUpdateChoice::KeepMine).await.unwrap_err();
        assert_eq!(again.code(), tonic::Code::NotFound);

        // Taken: this build's paths replace theirs.
        svc.node_service
            .reconcile_core_context_paths(&get_core_schemas())
            .await
            .unwrap();
        assert_eq!(pending().await.len(), 1);
        resolve(SeedUpdateChoice::TakeShipped).await.unwrap();
        assert!(pending().await.is_empty());
        assert_eq!(stored().await, shipped);
        assert!(svc
            .node_service
            .get_pending_seed_update("issue", SeedAspect::ContextPaths)
            .await
            .unwrap()
            .is_none());
    }

    /// The reset RPC puts a core type's context paths back to the shipped
    /// list, and previews it first under `dry_run`.
    #[tokio::test]
    async fn resetting_a_types_context_paths_restores_the_shipped_list() {
        use nodespace_core::models::SeedAspect;

        let (svc, _tmp) = make_service().await;
        nodespace_core::schema::handle_update_schema(
            &svc.node_service,
            serde_json::json!({ "schema_id": "issue", "remove_context_paths": ["spec.decisions"] }),
        )
        .await
        .unwrap();
        let reset = |dry_run| {
            svc.reset_seed_node(Request::new(ResetSeedNodeRequest {
                node_type: "schema".to_string(),
                seed_key: "issue".to_string(),
                reset_context_paths: true,
                dry_run,
                ..Default::default()
            }))
        };
        let stored = || async {
            svc.node_service
                .get_schema_node("issue")
                .await
                .unwrap()
                .unwrap()
                .context_paths
                .len()
        };

        let preview = reset(true).await.unwrap().into_inner();
        assert!(preview.found && preview.context_paths_reset);
        assert_eq!(preview.context_paths_summary, "spec, decisions");
        assert_eq!(stored().await, 2, "a preview changes nothing");

        let done = reset(false).await.unwrap().into_inner();
        assert!(done.found && done.context_paths_reset);
        assert_eq!(stored().await, 3);
        let node = svc.node_service.get_node("issue").await.unwrap().unwrap();
        assert_eq!(
            node.properties["_seed"][SeedAspect::ContextPaths.modified_key()],
            false
        );

        // A type this build does not ship is not found; a reset of anything
        // but its context paths is refused.
        let unknown = svc
            .reset_seed_node(Request::new(ResetSeedNodeRequest {
                node_type: "schema".to_string(),
                seed_key: "no-such-type".to_string(),
                reset_context_paths: true,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!unknown.found);
        let refused = svc
            .reset_seed_node(Request::new(ResetSeedNodeRequest {
                node_type: "schema".to_string(),
                seed_key: "issue".to_string(),
                reset_config: true,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    }

    /// A pending update to a skill's links that this build cannot show is
    /// answered with a precondition failure, as for any seed in no table.
    #[tokio::test]
    async fn a_pending_links_update_of_an_unshipped_skill_cannot_be_shown() {
        let (svc, _tmp) = make_service().await;
        let skill = nodespace_core::models::SkillFields::new("Use.", &["get_node"], 2)
            .into_node("Not shipped");
        let id = svc.node_service.create_node(skill).await.unwrap();
        svc.node_service
            .store()
            .record_pending_seed_update(&id, nodespace_core::models::SeedAspect::Links, "v")
            .await
            .unwrap();

        let listed = svc
            .list_pending_seed_updates(Request::new(ListPendingSeedUpdatesRequest {}))
            .await
            .unwrap()
            .into_inner()
            .updates;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].aspect, "links");
        assert!(!listed[0].shipped_available);

        let shown = svc
            .get_pending_seed_update(Request::new(PendingSeedUpdateRef {
                node_id: id,
                aspect: "links".to_string(),
            }))
            .await
            .unwrap_err();
        assert_eq!(shown.code(), tonic::Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn get_local_person_rpc_resolves_the_seeded_owner() {
        let (svc, _tmp) = make_service().await;

        let seeded = svc
            .node_service
            .query_nodes_by_type("person", true)
            .await
            .unwrap();
        assert_eq!(seeded.len(), 1);
        let seeded_id = seeded[0].id.clone();

        let resp = svc
            .get_local_person(Request::new(crate::nodespace::Empty {}))
            .await
            .unwrap()
            .into_inner();
        let node = resp
            .node
            .expect("a freshly seeded database must resolve a local person");
        assert_eq!(node.node_id, seeded_id);
        assert_eq!(node.node_data.unwrap().content, "");
    }

    /// `SetLocalPersonIdentity` must write into the seeded node (proto round
    /// trip of the core write path already unit-tested directly on
    /// `NodeService::set_local_person_identity`).
    #[tokio::test]
    async fn set_local_person_identity_rpc_writes_to_the_seeded_node() {
        let (svc, _tmp) = make_service().await;

        let seeded = svc
            .node_service
            .query_nodes_by_type("person", true)
            .await
            .unwrap();
        let seeded_id = seeded[0].id.clone();

        let resp = svc
            .set_local_person_identity(Request::new(SetLocalPersonIdentityRequest {
                first_name: "Alice".to_string(),
                last_name: "Example".to_string(),
                email: "alice@example.com".to_string(),
            }))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(
            resp.node_id, seeded_id,
            "the write must land on the seeded node"
        );
        let data = resp.node_data.expect("update returns the updated node");
        let props: serde_json::Value = serde_json::from_str(&data.properties).unwrap();
        assert_eq!(props["person"]["first_name"], "Alice");
        assert_eq!(props["person"]["last_name"], "Example");
        assert_eq!(props["person"]["email"], "alice@example.com");

        // Still exactly one person afterward — no duplicate node was created.
        let people_after = svc
            .node_service
            .query_nodes_by_type("person", true)
            .await
            .unwrap();
        assert_eq!(people_after.len(), 1);
    }

    /// `node_to_proto` is a hand-written field-by-field mapping between
    /// `Node` (which has `title`) and `NodeData` (whose proto message
    /// previously had no `title` field at all) — this is the direct,
    /// cheapest test for the actual bug, pinned at the conversion function
    /// itself rather than through a full RPC.
    #[test]
    fn node_to_proto_maps_a_present_title_onto_the_wire_message() {
        let mut node = Node::new("person".to_string(), String::new(), serde_json::json!({}));
        node.title = Some("Michael Libio".to_string());

        let proto = node_to_proto(node);

        assert_eq!(proto.title.as_deref(), Some("Michael Libio"));
    }

    /// The other half of the same mapping: a node type that never gets a
    /// title (per `compute_title`'s early return for `date`/`schema`, or any
    /// node with no title computed at all) must map to `None` — an ABSENT
    /// proto field, not a present-but-empty string. `optional string` on the
    /// wire is what makes this distinction possible; a plain `string` field
    /// could not represent "no title" at all.
    #[test]
    fn node_to_proto_maps_an_absent_title_to_none_not_empty_string() {
        let node = Node::new("date".to_string(), String::new(), serde_json::json!({}));
        assert_eq!(
            node.title, None,
            "sanity: a freshly constructed Node has no title"
        );

        let proto = node_to_proto(node);

        assert_eq!(proto.title, None);
    }

    /// A title_template whose referenced fields are all still empty
    /// legitimately computes to `Some("")`, not `None` (`compute_title`
    /// returns whatever `interpolate_title_template_with_schema` produces
    /// without normalizing an empty result away). The proto mapping must
    /// preserve that distinction too — `Some("")` on the wire, not silently
    /// coerced to absent.
    #[test]
    fn node_to_proto_preserves_a_present_but_empty_title() {
        let mut node = Node::new("person".to_string(), String::new(), serde_json::json!({}));
        node.title = Some(String::new());

        let proto = node_to_proto(node);

        assert_eq!(proto.title.as_deref(), Some(""));
    }

    /// Integration test closing the actual coverage gap the issue describes:
    /// the existing service-layer title-recompute test (core's
    /// `NodeService` test suite) asserts against the `Node` struct returned
    /// from the store layer directly — it never crosses the daemon's gRPC
    /// serialization boundary where `title` was actually being dropped. This
    /// test goes through the real `NodeServiceImpl` RPC handlers
    /// (`SetLocalPersonIdentity` then `GetNode`, the exact handlers a real
    /// CLI/Tauri/MCP client calls), so it fails pre-fix and passes post-fix.
    #[tokio::test]
    async fn get_node_rpc_returns_the_title_for_the_seeded_person() {
        let (svc, _tmp) = make_service().await;

        let seeded = svc
            .node_service
            .query_nodes_by_type("person", true)
            .await
            .unwrap();
        let seeded_id = seeded[0].id.clone();

        svc.set_local_person_identity(Request::new(SetLocalPersonIdentityRequest {
            first_name: "Michael".to_string(),
            last_name: "Libio".to_string(),
            email: "michael@example.com".to_string(),
        }))
        .await
        .unwrap();

        let fetched = svc
            .get_node(Request::new(GetNodeRequest { node_id: seeded_id }))
            .await
            .unwrap()
            .into_inner();
        let data = fetched.node_data.expect("get_node must return node_data");

        assert_eq!(
            data.title.as_deref(),
            Some("Michael Libio"),
            "the daemon's gRPC NodeData must carry the title_template-computed \
             title — every client (CLI, Tauri, MCP) reads nodes through this \
             exact RPC"
        );
    }

    /// The same round trip as above, but for a title_template-bearing type
    /// OTHER than the built-in `person` schema — the issue explicitly calls
    /// out person-specific coverage as insufficient, since the bug (and the
    /// fix) is general to every `title_template` schema, not particular to
    /// person's fields. Exercises `CreateSchema`, `CreateNode`, and `GetNode`
    /// as real RPCs, mirroring how a client actually drives this end-to-end.
    #[tokio::test]
    async fn get_node_rpc_returns_the_title_for_a_non_person_title_templated_type() {
        let (svc, _tmp) = make_service().await;

        let schema_params = serde_json::json!({
            "name": "Ticket",
            "fields": [
                { "name": "severity", "type": "text" },
                { "name": "subject", "type": "text" }
            ],
            "title_template": "{severity}: {subject}"
        });
        svc.create_schema(Request::new(SchemaParamsRequest {
            params_json: schema_params.to_string(),
        }))
        .await
        .expect("creating the Ticket schema must succeed");

        let create_req = Request::new(CreateNodeRequest {
            compare_skills: false,
            id: None,
            node_type: "ticket".to_string(),
            content: String::new(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: serde_json::json!({
                "severity": "P1",
                "subject": "Disk full"
            })
            .to_string(),
            position: None,
            relationships: Vec::new(),
        });
        let created = svc.create_node(create_req).await.unwrap().into_inner();

        let fetched = svc
            .get_node(Request::new(GetNodeRequest {
                node_id: created.node_id,
            }))
            .await
            .unwrap()
            .into_inner();
        let data = fetched.node_data.expect("get_node must return node_data");

        assert_eq!(
            data.title.as_deref(),
            Some("P1: Disk full"),
            "a non-person title_template type's computed title must also \
             survive the proto boundary, not just person's"
        );
    }

    /// `UpdateNodesBatch` must recompute `title` when a batch item changes
    /// content, exactly like the single-node `UpdateNode` path — it routes
    /// through the same `NodeService::update_node`, whose internal
    /// `compute_title` recompute is driven by the merged node state, not by
    /// whatever the RPC handler happens to put in its own `NodeUpdate.title`
    /// (that field is discarded either way). This pins the DB/wire title
    /// staying in sync with content for the batch path specifically, since
    /// it wasn't covered by any existing test.
    #[tokio::test]
    async fn update_nodes_batch_recomputes_title_from_new_content() {
        let (svc, _tmp) = make_service().await;

        let created = svc
            .create_node(Request::new(CreateNodeRequest {
                compare_skills: false,
                id: None,
                node_type: "task".to_string(),
                content: "Buy milk".to_string(),
                parent_id: None,
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                properties: "{}".to_string(),
                position: None,
                relationships: Vec::new(),
            }))
            .await
            .unwrap()
            .into_inner();
        let node_id = created.node_id;

        let before = svc
            .get_node(Request::new(GetNodeRequest {
                node_id: node_id.clone(),
            }))
            .await
            .unwrap()
            .into_inner()
            .node_data
            .expect("get_node must return node_data");
        assert_eq!(before.title.as_deref(), Some("Buy milk"));

        let batch_response = svc
            .update_nodes_batch(Request::new(UpdateNodesBatchRequest {
                updates: vec![crate::nodespace::BatchUpdateItem {
                    node_id: node_id.clone(),
                    version: Some(before.version),
                    content: Some("Buy eggs".to_string()),
                    node_type: None,
                    properties: None,
                    ..Default::default()
                }],
                compare_skills: false,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(
            batch_response.failed.is_empty(),
            "batch update must succeed: {:?}",
            batch_response.failed
        );

        let after = svc
            .get_node(Request::new(GetNodeRequest { node_id }))
            .await
            .unwrap()
            .into_inner()
            .node_data
            .expect("get_node must return node_data");

        assert_eq!(
            after.title.as_deref(),
            Some("Buy eggs"),
            "a batch content update must recompute the DB title, not leave \
             it describing the node's old content"
        );
    }

    /// A model-less shared build context for constructing a `DatabaseManager`
    /// in tests (`has_model = false` skips all embedding wiring).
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

    /// A request carrying an `x-ns-database-id` header is served by that
    /// database (ADR-053): a node created against a second database lands there
    /// and is invisible to the default, an absent header routes to the default,
    /// and an unregistered id is rejected rather than served from the default.
    #[tokio::test]
    async fn routes_requests_by_database_header() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(
            DatabaseManager::load(dir.path().join("databases.toml"), test_context())
                .await
                .unwrap(),
        );
        let default_id = manager
            .ensure_default_registered("Default".into(), dir.path().join("db1.db"))
            .await
            .unwrap();
        let db2 = manager
            .create("DB2".into(), Some(dir.path().join("db2.db")))
            .await
            .unwrap();

        // The registered service impl is the default database's, as the serve
        // loops wire it into `BaseServices`.
        let svc = manager
            .get_or_open(&default_id)
            .await
            .unwrap()
            .node_service_grpc
            .clone();

        // Create a node while targeting DB2 by header.
        let mut create = Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: None,
            node_type: "text".into(),
            content: "in-db2".into(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: "{}".into(),
            position: None,
            relationships: Vec::new(),
        });
        create.extensions_mut().insert(manager.clone());
        create
            .metadata_mut()
            .insert(DATABASE_ID_HEADER, db2.id.as_str().parse().unwrap());
        let node_id = svc.create_node(create).await.unwrap().into_inner().node_id;

        // Visible when the same DB2 header is supplied.
        let mut get_db2 = Request::new(crate::nodespace::GetNodeRequest {
            node_id: node_id.clone(),
        });
        get_db2.extensions_mut().insert(manager.clone());
        get_db2
            .metadata_mut()
            .insert(DATABASE_ID_HEADER, db2.id.as_str().parse().unwrap());
        assert!(svc.get_node(get_db2).await.is_ok());

        // Invisible to the default database (no header) — routing isolates DBs.
        let mut get_default = Request::new(crate::nodespace::GetNodeRequest {
            node_id: node_id.clone(),
        });
        get_default.extensions_mut().insert(manager.clone());
        assert_eq!(
            svc.get_node(get_default).await.unwrap_err().code(),
            tonic::Code::NotFound
        );

        // An unregistered database id is rejected, not silently served.
        let mut get_bad = Request::new(crate::nodespace::GetNodeRequest { node_id });
        get_bad.extensions_mut().insert(manager.clone());
        get_bad
            .metadata_mut()
            .insert(DATABASE_ID_HEADER, "ZZZ-UNREGISTERED".parse().unwrap());
        assert_eq!(
            svc.get_node(get_bad).await.unwrap_err().code(),
            tonic::Code::NotFound
        );
    }

    /// A request that names a database on a daemon without the routing
    /// middleware installed is rejected rather than silently served from the
    /// active database — silently answering would be a wrong-database read the
    /// client cannot detect.
    #[tokio::test]
    async fn database_header_without_routing_middleware_is_rejected() {
        let (svc, _tmp) = make_service().await;

        // Header-less requests keep working against the impl's own database.
        let plain = Request::new(crate::nodespace::GetNodeRequest {
            node_id: "no-such-node".into(),
        });
        assert_eq!(
            svc.get_node(plain).await.unwrap_err().code(),
            tonic::Code::NotFound
        );

        // A routing header with no manager injected must be rejected.
        let mut routed = Request::new(crate::nodespace::GetNodeRequest {
            node_id: "no-such-node".into(),
        });
        routed
            .metadata_mut()
            .insert(DATABASE_ID_HEADER, "SOME-DB-ID".parse().unwrap());
        let err = svc.get_node(routed).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unimplemented);
        assert!(
            err.message().contains("SOME-DB-ID"),
            "rejection must name the database the request targeted: {}",
            err.message()
        );
    }

    /// Creating a node via the gRPC handler (with collection + lifecycle_status) must
    /// produce the same persisted state as calling node_ops::create_node directly.
    #[tokio::test]
    async fn create_node_rpc_parity_with_node_ops() {
        let (svc, _tmp) = make_service().await;

        // --- via RPC handler ---
        let rpc_req = Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: None,
            node_type: "text".to_string(),
            content: "parity-test".to_string(),
            parent_id: None,
            collections: vec!["test-collection".to_string()],
            collection_ids: Vec::new(),
            lifecycle_status: Some("archived".to_string()),
            properties: "{}".to_string(),
            position: None,
            relationships: Vec::new(),
        });
        let rpc_resp = svc.create_node(rpc_req).await.unwrap().into_inner();
        let rpc_node_id = rpc_resp.node_id.clone();

        // Assert collection membership was set (via dedicated API, not wire response)
        let store = svc.node_service.store();
        let coll_svc = CollectionService::new(store, &svc.node_service);
        let node_collections = coll_svc.get_node_collections(&rpc_node_id).await.unwrap();
        assert!(
            !node_collections.is_empty(),
            "RPC handler must add node to collection"
        );
        // Assert lifecycle_status is reflected in returned NodeData
        let rpc_node_data = rpc_resp.node_data.unwrap();
        assert_eq!(
            rpc_node_data.lifecycle_status, "archived",
            "RPC handler must apply lifecycle_status"
        );

        // --- via node_ops directly (same NodeService, fresh second node) ---
        let ops_input = node_ops::CreateNodeInput {
            id: None,
            node_type: "text".to_string(),
            content: "parity-test".to_string(),
            parent_id: None,
            position: nodespace_core::services::InsertPositionOwned::End,
            properties: serde_json::json!({}),
            collections: vec!["test-collection".to_string()],
            collection_ids: Vec::new(),
            lifecycle_status: Some("archived".to_string()),
            relationships: Vec::new(),
        };
        let ops_output = node_ops::create_node(&svc.node_service, ops_input)
            .await
            .unwrap();

        // ops-layer output struct carries collection_ids directly (not the wire response,
        // which no longer exposes per-node collection_id; see NodeData proto).
        // This assertion tests the ops layer's own return contract, not the wire format.
        assert!(
            !ops_output.collection_ids.is_empty(),
            "ops must populate collection_ids"
        );
        let ops_node = svc
            .node_service
            .get_node(&ops_output.node_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ops_node.lifecycle_status, "archived");

        // Both nodes must be distinct (idempotency: each call creates a new node)
        assert_ne!(rpc_node_id, ops_output.node_id);
    }

    /// update_node via RPC with no version supplied must auto-fetch and not return VersionConflict.
    #[tokio::test]
    async fn update_node_rpc_auto_fetch_version() {
        let (svc, _tmp) = make_service().await;

        // Create a node first
        let create_req = Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: None,
            node_type: "text".to_string(),
            content: "original".to_string(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: "{}".to_string(),
            position: None,
            relationships: Vec::new(),
        });
        let created = svc.create_node(create_req).await.unwrap().into_inner();
        let node_id = created.node_id;

        // Update without sending version — handler must auto-fetch
        let update_req = Request::new(crate::nodespace::UpdateNodeRequest {
            node_id: node_id.clone(),
            content: Some("updated".to_string()),
            node_type: None,
            properties: None,
            version: None, // omit version — triggers auto-fetch path
            add_to_collections: Vec::new(),
            add_to_collection_ids: Vec::new(),
            remove_from_collection_ids: Vec::new(),
            lifecycle_status: None,
            typed_client: false,
            ..Default::default()
        });
        let updated = svc.update_node(update_req).await.unwrap().into_inner();
        assert_eq!(updated.node_data.unwrap().content, "updated");
    }

    /// A typed client writes a core type's fields through that type's typed
    /// update, so its generic UpdateNode refuses a patch naming one. The same
    /// patch from a client that writes bare keys (the CLI's `node update
    /// --property`) goes through the validated pipeline and lands.
    #[tokio::test]
    async fn update_node_from_a_typed_client_refuses_a_typed_core_field() {
        let (svc, _tmp) = make_service().await;

        let created = svc
            .create_node(Request::new(crate::nodespace::CreateNodeRequest {
                compare_skills: false,
                id: None,
                node_type: "task".to_string(),
                content: "Ship it".to_string(),
                parent_id: None,
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                properties: "{}".to_string(),
                position: None,
                relationships: Vec::new(),
            }))
            .await
            .unwrap()
            .into_inner();
        let node_id = created.node_id;

        let update = |properties: &str, typed_client: bool| {
            Request::new(crate::nodespace::UpdateNodeRequest {
                node_id: node_id.clone(),
                content: None,
                node_type: None,
                properties: Some(properties.to_string()),
                version: None,
                add_to_collections: Vec::new(),
                add_to_collection_ids: Vec::new(),
                remove_from_collection_ids: Vec::new(),
                lifecycle_status: None,
                typed_client,
                ..Default::default()
            })
        };

        let refused = svc
            .update_node(update(r#"{"status": "done"}"#, true))
            .await
            .expect_err("a typed client must use the typed task update for `status`");
        assert!(
            refused.message().contains("typed task update"),
            "{}",
            refused.message()
        );
        let stored = svc.node_service.get_node(&node_id).await.unwrap().unwrap();
        assert_eq!(stored.properties["task"]["status"], "open");

        // The typed client's generic update still writes a custom field.
        declare_custom_field(&svc, "task", "store", "text").await;
        svc.update_node(update(r#"{"store": "Costco"}"#, true))
            .await
            .expect("an extension field has no typed path");

        // The bare-key client writes the same core field.
        svc.update_node(update(r#"{"status": "done"}"#, false))
            .await
            .expect("the flat update is validated by the shared pipeline");
        let stored = svc.node_service.get_node(&node_id).await.unwrap().unwrap();
        assert_eq!(stored.properties["task"]["status"], "done");
        assert_eq!(stored.properties["task"]["store"], "Costco");

        // ...and is validated there: a value outside the vocabulary is refused.
        assert!(svc
            .update_node(update(r#"{"status": "nonsense"}"#, false))
            .await
            .is_err());
    }

    /// update_node with add_to_collection then remove_from_collection must transition membership.
    #[tokio::test]
    async fn update_node_rpc_collection_add_then_remove() {
        let (svc, _tmp) = make_service().await;

        // Create a node
        let create_req = Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: None,
            node_type: "text".to_string(),
            content: "membership-test".to_string(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: "{}".to_string(),
            position: None,
            relationships: Vec::new(),
        });
        let created = svc.create_node(create_req).await.unwrap().into_inner();
        let node_id = created.node_id;

        // Add to collection via update
        let add_req = Request::new(crate::nodespace::UpdateNodeRequest {
            node_id: node_id.clone(),
            content: None,
            node_type: None,
            properties: None,
            version: None,
            add_to_collections: vec!["membership-coll".to_string()],
            add_to_collection_ids: Vec::new(),
            remove_from_collection_ids: Vec::new(),
            lifecycle_status: None,
            typed_client: false,
            ..Default::default()
        });
        svc.update_node(add_req).await.unwrap();

        // Verify membership via dedicated API (collection_id no longer in NodeResponse)
        let store = svc.node_service.store();
        let coll_svc = CollectionService::new(store, &svc.node_service);
        let members_before: Vec<String> = coll_svc.get_node_collections(&node_id).await.unwrap();
        assert!(
            !members_before.is_empty(),
            "node must be in collection after add"
        );
        let collection_id = members_before[0].clone();

        // Remove from collection via update
        let remove_req = Request::new(crate::nodespace::UpdateNodeRequest {
            node_id: node_id.clone(),
            content: None,
            node_type: None,
            properties: None,
            version: None,
            add_to_collections: Vec::new(),
            add_to_collection_ids: Vec::new(),
            remove_from_collection_ids: vec![collection_id.clone()],
            lifecycle_status: None,
            typed_client: false,
            ..Default::default()
        });
        svc.update_node(remove_req).await.unwrap();

        let members_after: Vec<String> = coll_svc.get_node_collections(&node_id).await.unwrap();
        assert!(
            !members_after.contains(&collection_id),
            "node must not be in collection after remove"
        );
    }

    /// A confirmed delete runs only against the node its dry run described:
    /// an edit between the two refuses it and leaves the node in place, and
    /// confirming the fresh preview deletes it.
    #[tokio::test]
    async fn delete_node_rpc_confirmed_delete_aborts_on_version_drift() {
        let (svc, _tmp) = make_service().await;
        let created = svc
            .create_node(Request::new(crate::nodespace::CreateNodeRequest {
                compare_skills: false,
                id: None,
                node_type: "text".to_string(),
                content: "Quarterly plan".to_string(),
                parent_id: None,
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                properties: "{}".to_string(),
                position: None,
                relationships: Vec::new(),
            }))
            .await
            .unwrap()
            .into_inner();
        let node_id = created.node_id;

        async fn preview(svc: &NodeServiceImpl, node_id: &str) -> DeleteNodeResponse {
            let req = Request::new(crate::nodespace::DeleteNodeRequest {
                node_id: node_id.to_string(),
                dry_run: true,
                ..Default::default()
            });
            svc.delete_node(req).await.unwrap().into_inner()
        }
        let confirm = |node_id: &str, shown: &DeleteNodeResponse| {
            Request::new(crate::nodespace::DeleteNodeRequest {
                node_id: node_id.to_string(),
                version: Some(shown.version),
                expected_descendant_count: Some(shown.descendant_count),
                ..Default::default()
            })
        };

        let shown = preview(&svc, &node_id).await;
        assert!(shown.existed);
        assert_eq!(shown.title, "Quarterly plan");
        assert_eq!(shown.descendant_count, 0);
        assert_eq!(shown.deleted_count, 0, "a dry run deletes nothing");

        svc.update_node(Request::new(crate::nodespace::UpdateNodeRequest {
            node_id: node_id.clone(),
            content: Some("Quarterly plan (edited)".to_string()),
            node_type: None,
            properties: None,
            version: None,
            add_to_collections: Vec::new(),
            add_to_collection_ids: Vec::new(),
            remove_from_collection_ids: Vec::new(),
            lifecycle_status: None,
            typed_client: false,
            ..Default::default()
        }))
        .await
        .unwrap();

        let err = svc
            .delete_node(confirm(&node_id, &shown))
            .await
            .expect_err("an edit after the preview must refuse the delete");
        assert_eq!(err.code(), tonic::Code::Aborted);
        assert!(svc.node_service.get_node(&node_id).await.unwrap().is_some());

        let fresh = preview(&svc, &node_id).await;
        let deleted = svc
            .delete_node(confirm(&node_id, &fresh))
            .await
            .unwrap()
            .into_inner();
        assert!(deleted.existed);
        assert_eq!(deleted.deleted_count, 1);
        assert!(svc.node_service.get_node(&node_id).await.unwrap().is_none());
    }

    /// The comment RPCs add, reply to, edit, read, count and delete
    /// comments through the daemon, leave the node commented on as it was,
    /// and return a refused rule's message.
    #[tokio::test]
    async fn comment_rpcs_write_and_read_comments_without_changing_the_node() {
        use crate::nodespace::{
            CreateCommentRequest, DeleteCommentRequest, EditCommentRequest, GetCommentsRequest,
            ReplyToCommentRequest,
        };
        let (svc, _tmp) = make_service().await;
        let target = svc
            .create_node(Request::new(crate::nodespace::CreateNodeRequest {
                id: None,
                node_type: "text".to_string(),
                content: "Commented on".to_string(),
                parent_id: None,
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                properties: "{}".to_string(),
                position: None,
                relationships: Vec::new(),
                compare_skills: false,
            }))
            .await
            .unwrap()
            .into_inner()
            .node_data
            .unwrap();

        let comment = svc
            .create_comment(Request::new(CreateCommentRequest {
                target_id: target.id.clone(),
                content: "Looks right".to_string(),
                quote: None,
                start: None,
                end: None,
            }))
            .await
            .unwrap()
            .into_inner()
            .node
            .unwrap();
        assert_eq!(comment.node_type, "comment");
        let reply = svc
            .reply_to_comment(Request::new(ReplyToCommentRequest {
                comment_id: comment.id.clone(),
                content: "Agreed".to_string(),
            }))
            .await
            .unwrap()
            .into_inner()
            .node
            .unwrap();
        assert_eq!(reply.node_type, "comment");

        // A reply cannot be replied to; the refusal says so.
        let refused = svc
            .reply_to_comment(Request::new(ReplyToCommentRequest {
                comment_id: reply.id.clone(),
                content: "nested".to_string(),
            }))
            .await
            .unwrap_err();
        // Refused by the comment operations, as a comment on a comment is.
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        assert!(
            refused.message().contains("is a reply"),
            "the refusal names the rule: {}",
            refused.message()
        );
        // A missing target is not found.
        let missing = svc
            .create_comment(Request::new(CreateCommentRequest {
                target_id: "00000000-0000-0000-0000-000000000000".to_string(),
                content: "nowhere".to_string(),
                quote: None,
                start: None,
                end: None,
            }))
            .await
            .unwrap_err();
        assert_eq!(missing.code(), tonic::Code::NotFound);

        let edited = svc
            .edit_comment(Request::new(EditCommentRequest {
                id: comment.id.clone(),
                content: "Looks right now".to_string(),
                version: None,
            }))
            .await
            .unwrap()
            .into_inner()
            .node
            .unwrap();
        assert_eq!(edited.content, "Looks right now");
        // A stale version is refused.
        let stale = svc
            .edit_comment(Request::new(EditCommentRequest {
                id: comment.id.clone(),
                content: "late".to_string(),
                version: Some(comment.version),
            }))
            .await
            .unwrap_err();
        assert_eq!(stale.code(), tonic::Code::Aborted);

        let threads = svc
            .get_comments(Request::new(GetCommentsRequest {
                node_id: target.id.clone(),
            }))
            .await
            .unwrap()
            .into_inner()
            .comments;
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].comment.as_ref().unwrap().id, comment.id);
        assert!(threads[0].range.is_none());
        assert_eq!(
            threads[0]
                .replies
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec![reply.id.as_str()]
        );
        let count = |svc: Arc<NodeServiceImpl>, node_id: String| async move {
            let counted = svc
                .get_node_context(Request::new(GetNodeContextRequest {
                    node_id,
                    ..Default::default()
                }))
                .await
                .unwrap()
                .into_inner()
                .comments
                .unwrap();
            (counted.comments, counted.replies)
        };
        assert_eq!(count(svc.clone(), target.id.clone()).await, (1, 1));

        let deleted = svc
            .delete_comment(Request::new(DeleteCommentRequest {
                id: comment.id.clone(),
                version: None,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(deleted.deleted_count, 2, "the comment and its reply");
        assert_eq!(count(svc.clone(), target.id.clone()).await, (0, 0));

        let after = svc
            .get_node(Request::new(GetNodeRequest {
                node_id: target.id.clone(),
            }))
            .await
            .unwrap()
            .into_inner()
            .node_data
            .unwrap();
        assert_eq!(after.version, target.version);
        assert_eq!(after.content, target.content);
    }

    /// A selection's start, end and quote come in the one CreateComment: a
    /// selection that ends inside bold is stored widened to the whole bold,
    /// and a start or an end without the other or without the quote is
    /// refused.
    #[tokio::test]
    async fn a_comment_on_a_selection_is_stored_widened_to_whole_units() {
        use crate::nodespace::{CreateCommentRequest, GetCommentsRequest};
        let (svc, _tmp) = make_service().await;
        let target = svc
            .node_service
            .create_node_with_parent(nodespace_core::services::CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "the **quick brown** fox".to_string(),
                parent_id: None,
                position: nodespace_core::services::InsertPositionOwned::End,
                properties: serde_json::json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let add = |quote: Option<&str>, start: Option<u64>, end: Option<u64>| {
            Request::new(CreateCommentRequest {
                target_id: target.clone(),
                content: "a note".to_string(),
                quote: quote.map(str::to_string),
                start,
                end,
            })
        };

        for (quote, start, end) in [
            (None, Some(4), Some(9)),
            (Some("quick"), Some(4), None),
            (Some("quick"), None, Some(9)),
            // Only the blank between "the" and "quick".
            (Some(" "), Some(3), Some(4)),
        ] {
            let refused = svc
                .create_comment(add(quote, start, end))
                .await
                .unwrap_err();
            assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        }

        // "the quick brown fox": "the quick" ends inside the bold.
        svc.create_comment(add(Some("the quick"), Some(0), Some(9)))
            .await
            .unwrap();
        let threads = svc
            .get_comments(Request::new(GetCommentsRequest {
                node_id: target.clone(),
            }))
            .await
            .unwrap()
            .into_inner()
            .comments;
        let stored = threads[0].range.as_ref().unwrap();
        assert_eq!(
            (stored.start, stored.end, stored.quote.as_str()),
            (0, 15, "the quick brown")
        );
    }

    /// A comment added by quote stores the displayed text's range; the
    /// highlights RPC and a comment read say where it is drawn as the text
    /// changes, and the count says when it is lost.
    #[tokio::test]
    async fn a_comment_by_quote_is_highlighted_until_its_text_is_gone() {
        use crate::nodespace::{CreateCommentRequest, GetCommentsRequest, GetHighlightsRequest};
        let (svc, _tmp) = make_service().await;
        let target = svc
            .node_service
            .create_node_with_parent(nodespace_core::services::CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "the **quick** fox".to_string(),
                parent_id: None,
                position: nodespace_core::services::InsertPositionOwned::End,
                properties: serde_json::json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let add = |quote: &str| {
            Request::new(CreateCommentRequest {
                target_id: target.clone(),
                content: "a note".to_string(),
                quote: Some(quote.to_string()),
                start: None,
                end: None,
            })
        };

        let absent = svc.create_comment(add("slow")).await.unwrap_err();
        assert_eq!(absent.code(), tonic::Code::InvalidArgument);
        assert!(
            absent.message().contains("does not occur"),
            "{}",
            absent.message()
        );
        let comment = svc
            .create_comment(add("quick"))
            .await
            .unwrap()
            .into_inner()
            .node
            .unwrap();

        let highlights = |svc: Arc<NodeServiceImpl>, node_id: String| async move {
            svc.get_highlights(Request::new(GetHighlightsRequest { node_id }))
                .await
                .unwrap()
                .into_inner()
        };
        let found = highlights(svc.clone(), target.clone()).await;
        assert_eq!(found.displayed_text.as_deref(), Some("the quick fox"));
        assert_eq!(found.highlights.len(), 1);
        assert_eq!(found.highlights[0].comment_id, comment.id);
        let drawn = found.highlights[0].highlight.as_ref().unwrap();
        assert_eq!(
            (drawn.start, drawn.end, drawn.quote.as_str()),
            (4, 9, "quick")
        );

        let node = svc.node_service.get_node(&target).await.unwrap().unwrap();
        svc.node_service
            .update_node(
                &target,
                node.version,
                nodespace_core::models::NodeUpdate {
                    content: Some("the slow fox".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let found = highlights(svc.clone(), target.clone()).await;
        assert!(found.highlights[0].highlight.is_none());
        let threads = svc
            .get_comments(Request::new(GetCommentsRequest {
                node_id: target.clone(),
            }))
            .await
            .unwrap()
            .into_inner()
            .comments;
        assert!(threads[0].highlight_lost);
        assert!(threads[0].highlight.is_none());
        let counted = svc
            .get_node_context(Request::new(GetNodeContextRequest {
                node_id: target.clone(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner()
            .comments
            .unwrap();
        assert_eq!(counted.lost_highlights, 1);
    }

    /// Create a text node through the core service, under `parent` when given.
    async fn text_node(svc: &NodeServiceImpl, content: &str, parent: Option<&str>) -> String {
        svc.node_service
            .create_node_with_parent(nodespace_core::services::CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: content.to_string(),
                parent_id: parent.map(str::to_string),
                position: nodespace_core::services::InsertPositionOwned::End,
                properties: serde_json::json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap()
    }

    /// A page's comments are those on it and on every node under it, each
    /// naming the node it is on; the per-node read names its node too, and
    /// a missing page is not found.
    #[tokio::test]
    async fn get_root_comments_reads_a_pages_comments_with_the_node_each_is_on() {
        use crate::nodespace::{GetCommentsRequest, GetRootCommentsRequest};
        let (svc, _tmp) = make_service().await;
        let page = text_node(&svc, "the page", None).await;
        let child = text_node(&svc, "a child", Some(&page)).await;
        let elsewhere = text_node(&svc, "another page", None).await;
        let on_page = svc
            .node_service
            .create_comment(&page, "on the page", None)
            .await
            .unwrap();
        let on_child = svc
            .node_service
            .create_comment(&child, "on the child", None)
            .await
            .unwrap();
        svc.node_service
            .create_comment(&elsewhere, "elsewhere", None)
            .await
            .unwrap();
        let reply = svc
            .node_service
            .reply_to_comment(&on_child, "a reply")
            .await
            .unwrap();

        let threads = svc
            .get_root_comments(Request::new(GetRootCommentsRequest {
                root_id: page.clone(),
            }))
            .await
            .unwrap()
            .into_inner()
            .comments;
        let mut found: Vec<(String, String)> = threads
            .iter()
            .map(|t| (t.comment.as_ref().unwrap().id.clone(), t.target_id.clone()))
            .collect();
        found.sort();
        let mut expected = vec![(on_page, page.clone()), (on_child.clone(), child.clone())];
        expected.sort();
        assert_eq!(found, expected);
        let child_thread = threads
            .iter()
            .find(|t| t.comment.as_ref().unwrap().id == on_child)
            .unwrap();
        assert_eq!(child_thread.replies[0].id, reply);

        // A link to the reply leads to its comment and the node it is on;
        // a node that is neither is refused.
        let target = svc
            .get_comment_target(Request::new(crate::nodespace::GetCommentTargetRequest {
                id: reply.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            (target.comment_id, target.target_id),
            (on_child.clone(), child.clone())
        );
        let refused = svc
            .get_comment_target(Request::new(crate::nodespace::GetCommentTargetRequest {
                id: page.clone(),
            }))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);

        let on_node = svc
            .get_comments(Request::new(GetCommentsRequest {
                node_id: child.clone(),
            }))
            .await
            .unwrap()
            .into_inner()
            .comments;
        assert_eq!(on_node[0].target_id, child);

        let missing = svc
            .get_root_comments(Request::new(GetRootCommentsRequest {
                root_id: "00000000-0000-0000-0000-000000000000".to_string(),
            }))
            .await
            .unwrap_err();
        assert_eq!(missing.code(), tonic::Code::NotFound);
    }

    /// Deleting a merged node moves its comments to the node it was merged
    /// into; a survivor in its own subtree is refused with nothing deleted,
    /// and a node already gone is reported missing.
    #[tokio::test]
    async fn delete_merged_node_moves_the_nodes_comments_to_the_survivor() {
        use crate::nodespace::DeleteMergedNodeRequest;
        let (svc, _tmp) = make_service().await;
        let survivor = text_node(&svc, "kept", None).await;
        let merged = text_node(&svc, "merged", None).await;
        let under_merged = text_node(&svc, "under it", Some(&merged)).await;
        let comment = svc
            .node_service
            .create_comment(&merged, "moves", None)
            .await
            .unwrap();
        let request = |survivor_id: &str, version: Option<i64>| {
            Request::new(DeleteMergedNodeRequest {
                node_id: merged.clone(),
                version,
                survivor_id: survivor_id.to_string(),
            })
        };

        let refused = svc
            .delete_merged_node(request(&under_merged, None))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        assert!(svc.node_service.get_node(&merged).await.unwrap().is_some());

        let version = svc
            .node_service
            .get_node(&merged)
            .await
            .unwrap()
            .unwrap()
            .version;
        let deleted = svc
            .delete_merged_node(request(&survivor, Some(version)))
            .await
            .unwrap()
            .into_inner();
        assert!(deleted.existed);
        assert_eq!(deleted.node_id, merged);
        assert_eq!(deleted.deleted_count, 2, "the node and its child");
        let moved = svc.node_service.get_comments(&survivor).await.unwrap();
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].comment.id, comment);

        let gone = svc
            .delete_merged_node(request(&survivor, None))
            .await
            .unwrap()
            .into_inner();
        assert!(!gone.existed);
        assert_eq!(gone.deleted_count, 0);
    }

    /// A dry run counts what is nested under the node, and confirming that
    /// count removes all of it; a confirmed delete of a node already gone
    /// reports it missing rather than failing.
    #[tokio::test]
    async fn delete_node_rpc_dry_run_counts_the_subtree_it_removes() {
        let (svc, _tmp) = make_service().await;
        let create = |content: &str, parent_id: Option<String>| {
            Request::new(crate::nodespace::CreateNodeRequest {
                compare_skills: false,
                id: None,
                node_type: "text".to_string(),
                content: content.to_string(),
                parent_id,
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                properties: "{}".to_string(),
                position: None,
                relationships: Vec::new(),
            })
        };
        let root = svc
            .create_node(create("Project", None))
            .await
            .unwrap()
            .into_inner()
            .node_id;
        let child = svc
            .create_node(create("Phase", Some(root.clone())))
            .await
            .unwrap()
            .into_inner()
            .node_id;
        svc.create_node(create("Step", Some(child))).await.unwrap();

        let shown = svc
            .delete_node(Request::new(crate::nodespace::DeleteNodeRequest {
                node_id: root.clone(),
                dry_run: true,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(shown.descendant_count, 2);

        let confirm = || {
            Request::new(crate::nodespace::DeleteNodeRequest {
                node_id: root.clone(),
                version: Some(shown.version),
                expected_descendant_count: Some(shown.descendant_count),
                ..Default::default()
            })
        };
        let deleted = svc.delete_node(confirm()).await.unwrap().into_inner();
        assert_eq!(deleted.deleted_count, 3, "the root and both nested nodes");

        let again = svc.delete_node(confirm()).await.unwrap().into_inner();
        assert!(!again.existed, "a node already gone is reported missing");
    }

    /// A confirmed delete must carry the version as well as the count.
    #[tokio::test]
    async fn delete_node_rpc_confirmed_delete_requires_version() {
        let (svc, _tmp) = make_service().await;
        let created = svc
            .create_node(Request::new(crate::nodespace::CreateNodeRequest {
                compare_skills: false,
                id: None,
                node_type: "text".to_string(),
                content: "keep me".to_string(),
                parent_id: None,
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                properties: "{}".to_string(),
                position: None,
                relationships: Vec::new(),
            }))
            .await
            .unwrap()
            .into_inner();

        let err = svc
            .delete_node(Request::new(crate::nodespace::DeleteNodeRequest {
                node_id: created.node_id.clone(),
                expected_descendant_count: Some(0),
                ..Default::default()
            }))
            .await
            .expect_err("a count without a version must be refused");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(svc
            .node_service
            .get_node(&created.node_id)
            .await
            .unwrap()
            .is_some());
    }

    /// Deleting a missing node via RPC returns existed=false (idempotent).
    #[tokio::test]
    async fn delete_node_rpc_missing_node_returns_existed_false() {
        let (svc, _tmp) = make_service().await;

        let req = Request::new(crate::nodespace::DeleteNodeRequest {
            node_id: "nonexistent-node-id".to_string(),
            version: None,
            ..Default::default()
        });
        let resp = svc.delete_node(req).await.unwrap().into_inner();
        assert!(!resp.existed);
    }

    #[tokio::test]
    async fn get_daemon_version_reports_the_daemon_crate_version() {
        let (svc, _tmp) = make_service().await;
        let resp = svc
            .get_daemon_version(Request::new(crate::nodespace::GetDaemonVersionRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.version, env!("CARGO_PKG_VERSION"));
        assert!(!resp.version.is_empty(), "daemon must report a version");
    }

    #[tokio::test]
    async fn get_daemon_version_reports_the_hosting_binary_version_apart_from_the_core_version() {
        let (svc, _tmp) = make_service().await;
        let unset = svc
            .get_daemon_version(Request::new(crate::nodespace::GetDaemonVersionRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert!(
            unset.binary_version.is_empty(),
            "a host that sets nothing reports no binary version"
        );

        let svc = NodeServiceImpl::new(
            svc.node_service(),
            Arc::new(tokio::sync::RwLock::new(None)),
            Arc::new(EmbeddingScheduler::new()),
        )
        .with_binary_version("9.9.9".to_string());
        let set = svc
            .get_daemon_version(Request::new(crate::nodespace::GetDaemonVersionRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(set.binary_version, "9.9.9");
        assert_eq!(
            set.version,
            env!("CARGO_PKG_VERSION"),
            "the existing field stays the core version"
        );
    }

    #[tokio::test]
    async fn get_daemon_version_reports_the_supported_extensions() {
        let (svc, _tmp) = make_service().await;
        let none = svc
            .get_daemon_version(Request::new(crate::nodespace::GetDaemonVersionRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert!(
            none.supported_extensions.is_empty(),
            "core's daemon supports no extension"
        );

        let svc = NodeServiceImpl::new(
            svc.node_service(),
            Arc::new(tokio::sync::RwLock::new(None)),
            Arc::new(EmbeddingScheduler::new()),
        )
        .with_supported_extensions(vec!["fixture".to_string()]);
        let some = svc
            .get_daemon_version(Request::new(crate::nodespace::GetDaemonVersionRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(some.supported_extensions, ["fixture"]);
    }

    #[tokio::test]
    async fn get_daemon_memory_reports_a_live_process_footprint() {
        let (svc, _tmp) = make_service().await;
        let resp = svc
            .get_daemon_memory(Request::new(crate::nodespace::GetDaemonMemoryRequest {}))
            .await
            .unwrap()
            .into_inner();

        // The reading is this test binary's own RSS (the handler measures the
        // process it runs in), so assert only what must hold for any live
        // process: a figure was obtained, and it is not the 0 that would mean
        // we had reported a failed probe as a real measurement.
        let rss = resp
            .rss_bytes
            .expect("a running process must report its own RSS");
        assert!(rss > 0, "a live process cannot occupy 0 bytes of RSS");
    }

    // -- Error mapping parity tests ------------------------------------------
    //
    // For each NodeServiceError variant: assert the resulting tonic::Status code.
    // These exercise the full NodeServiceError → OpsError → Status chain.

    fn to_status(err: NodeServiceError) -> tonic::Status {
        service_error_to_status(err)
    }

    #[test]
    fn error_mapping_tree_invariant_violation_carries_rule_and_nodes() {
        // A tree-invariant refusal must reach the client as structured data —
        // the rule and the nodes involved in `x-tree-invariant-violation-bin`
        // — so it can say "remove X from collection C first" without parsing
        // the message, and tell it apart from every other
        // FAILED_PRECONDITION this daemon returns.
        let s = to_status(NodeServiceError::from(
            TreeInvariantViolation::member_of_not_root(
                "node-1",
                vec!["coll-1".to_string()],
                "node 'node-1' holds collection membership — remove it first",
            ),
        ));
        assert_eq!(s.code(), tonic::Code::FailedPrecondition);
        assert!(s.message().starts_with("member_of_not_root: "));

        let header = s
            .metadata()
            .get_bin("x-tree-invariant-violation-bin")
            .expect("x-tree-invariant-violation-bin header missing")
            .to_bytes()
            .expect("x-tree-invariant-violation-bin header must decode as bytes");
        let payload: serde_json::Value = serde_json::from_slice(&header)
            .expect("x-tree-invariant-violation-bin header must be valid JSON");
        assert_eq!(payload["rule"], "member_of_not_root");
        assert_eq!(payload["node_id"], "node-1");
        assert_eq!(payload["related_ids"], serde_json::json!(["coll-1"]));
        assert_eq!(
            payload["detail"],
            "node 'node-1' holds collection membership — remove it first"
        );
    }

    #[test]
    fn error_mapping_tree_invariant_violation_without_node_id() {
        // A collection refused before it was given an id has no node_id; the
        // payload carries an explicit null rather than dropping the field.
        let s = to_status(NodeServiceError::from(
            TreeInvariantViolation::must_be_root("collection", None),
        ));
        assert_eq!(s.code(), tonic::Code::FailedPrecondition);
        let header = s
            .metadata()
            .get_bin("x-tree-invariant-violation-bin")
            .expect("x-tree-invariant-violation-bin header missing")
            .to_bytes()
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&header).unwrap();
        assert_eq!(payload["rule"], "must_be_root");
        assert!(payload["node_id"].is_null());
        assert_eq!(payload["related_ids"], serde_json::json!([]));
    }

    #[test]
    fn error_mapping_node_not_found_returns_not_found() {
        let s = to_status(NodeServiceError::node_not_found("abc"));
        assert_eq!(s.code(), tonic::Code::NotFound);
    }

    #[test]
    fn error_mapping_version_conflict_returns_aborted() {
        // Tests the service_error_to_status (From<NodeServiceError>) path — i.e. the
        // generic conversion used for non-task-node service calls. current_node is null
        // because no get_node() call precedes the conversion.
        // The task-node RPC handler intercepts VersionConflict earlier and embeds
        // current_node before calling ops_error_to_status; see
        // update_task_node_version_conflict_embeds_current_node.
        let s = to_status(NodeServiceError::version_conflict("n1", 3, 5));
        assert_eq!(s.code(), tonic::Code::Aborted);
        // The payload must be present so the Tauri command can surface it.
        let header = s
            .metadata()
            .get("x-version-conflict")
            .expect("x-version-conflict header missing");
        let json: serde_json::Value = serde_json::from_str(header.to_str().unwrap()).unwrap();
        assert_eq!(json["node_id"], "n1");
        assert_eq!(json["expected"], 3);
        assert_eq!(json["actual"], 5);
        // current_node is null for the generic From<NodeServiceError> conversion path.
        assert_eq!(json["current_node"], serde_json::Value::Null);
    }

    /// update_task_node RPC handler must embed current_node in the x-version-conflict
    /// header so the frontend can hydrate without a second round-trip.
    ///
    /// Scenario:
    ///  1. Create a task node at version 1.
    ///  2. Update it directly via the core service (version 1 → 2), simulating a
    ///     concurrent remote write.
    ///  3. Attempt UpdateTaskNode via the RPC handler with the old version 1 — must
    ///     return Aborted with x-version-conflict whose current_node is non-null.
    #[tokio::test]
    async fn update_task_node_version_conflict_embeds_current_node() {
        let (svc, _tmp) = make_service().await;

        // Use a fixed UUID so we can reference it by ID in subsequent calls.
        let task_id = "a1b2c3d4-e5f6-7890-abcd-ef1234567890";

        // Step 1: Create a task node via the RPC handler.
        let create_req = Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: Some(task_id.to_string()),
            node_type: "task".to_string(),
            content: "Initial task".to_string(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: "{}".to_string(),
            position: None,
            relationships: Vec::new(),
        });
        svc.create_node(create_req).await.unwrap();

        // Step 2: Advance the version by updating the node directly through the core
        // service (simulating a concurrent remote writer at version 1).
        svc.node_service
            .update_node(
                task_id,
                1, // version 1 → 2
                nodespace_core::models::NodeUpdate {
                    content: Some("Remote concurrent edit".to_string()),
                    node_type: None,
                    properties: None,
                    title: None,
                    lifecycle_status: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Step 3: Attempt UpdateTaskNode with the stale version 1.
        let conflict_req = Request::new(crate::nodespace::UpdateTaskNodeRequest {
            node_id: task_id.to_string(),
            version: 1, // stale — backend is at version 2
            status: Some("done".to_string()),
            priority: None,
            due_date: None,
            started_at: None,
            completed_at: None,
        });

        let err = svc
            .update_task_node(conflict_req)
            .await
            .expect_err("expected VersionConflict error");

        // Must return Aborted.
        assert_eq!(
            err.code(),
            tonic::Code::Aborted,
            "expected Aborted status code"
        );

        // Must carry x-version-conflict header.
        let header = err
            .metadata()
            .get("x-version-conflict")
            .expect("x-version-conflict header missing for task-node OCC");
        let json: serde_json::Value = serde_json::from_str(header.to_str().unwrap()).unwrap();

        assert_eq!(json["node_id"], task_id);
        assert_eq!(json["expected"], 1);
        // The version check runs inside the write's transaction and reports
        // the persisted version it observed: the winning writer landed at 2.
        assert_eq!(json["actual"], 2);

        // current_node must be non-null — the handler fetches it before returning.
        assert!(
            !json["current_node"].is_null(),
            "task-node VersionConflict must embed current_node (got null)"
        );
        // The embedded node must reflect the remote write.
        assert_eq!(
            json["current_node"]["content"], "Remote concurrent edit",
            "current_node must reflect the winning remote write"
        );
        // current_node.version must be >= 2 (the winning concurrent write incremented it).
        let embedded_version = json["current_node"]["version"]
            .as_i64()
            .expect("current_node.version must be an integer");
        assert!(
            embedded_version >= 2,
            "current_node must carry the post-conflict version (got {})",
            embedded_version
        );
    }

    /// UpdateTaskNode answers with the node as stored: an archived task stays
    /// archived in the response and keeps its extension field, and a cleared
    /// priority is gone.
    #[tokio::test]
    async fn update_task_node_response_is_the_stored_node() {
        let (svc, _tmp) = make_service().await;
        let task_id = "d1b2c3d4-e5f6-7890-abcd-ef1234567890";
        declare_custom_field(&svc, "task", "estimate", "number").await;
        svc.create_node(Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: Some(task_id.to_string()),
            node_type: "task".to_string(),
            content: "Retired task".to_string(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: Some("archived".to_string()),
            properties: r#"{"priority":"high","estimate":3}"#.to_string(),
            position: None,
            relationships: Vec::new(),
        }))
        .await
        .unwrap();

        let resp = svc
            .update_task_node(Request::new(crate::nodespace::UpdateTaskNodeRequest {
                node_id: task_id.to_string(),
                version: 1,
                status: Some("done".to_string()),
                priority: Some(crate::nodespace::OptionalStringClear {
                    clear: true,
                    value: String::new(),
                }),
                due_date: None,
                started_at: None,
                completed_at: None,
            }))
            .await
            .expect("typed task update succeeds")
            .into_inner();

        let data = resp.node_data.expect("response carries the node");
        assert_eq!(data.lifecycle_status, "archived");
        assert_eq!(data.version, 2);
        // The stored shape: the extension field sits beside the core fields
        // in the `task` bucket, a cleared field holds `null`, and the move to
        // `done` stamped the finish date.
        let today = chrono::Local::now()
            .date_naive()
            .format("%Y-%m-%d")
            .to_string();
        let properties: serde_json::Value = serde_json::from_str(&data.properties).unwrap();
        assert_eq!(
            properties,
            serde_json::json!({
                "task": {
                    "status": "done",
                    "priority": null,
                    "estimate": 3,
                    "completed_at": today
                }
            })
        );

        // What a client sees of it, through the typed conversion.
        let node = svc.node_service.get_node(task_id).await.unwrap().unwrap();
        let typed = nodespace_core::models::node_to_typed_value(node).unwrap();
        assert_eq!(typed["lifecycleStatus"], "archived");
        assert_eq!(typed["status"], "done");
        assert!(typed.get("priority").is_none(), "{typed}");
        assert_eq!(typed["properties"], serde_json::json!({ "estimate": 3 }));
    }

    /// An absent priority is left unchanged.
    #[tokio::test]
    async fn update_task_node_without_a_priority_keeps_it() {
        let (svc, _tmp) = make_service().await;
        let task_id = "e1b2c3d4-e5f6-7890-abcd-ef1234567890";
        svc.create_node(Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: Some(task_id.to_string()),
            node_type: "task".to_string(),
            content: "Task".to_string(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: r#"{"priority":"high"}"#.to_string(),
            position: None,
            relationships: Vec::new(),
        }))
        .await
        .unwrap();

        svc.update_task_node(Request::new(crate::nodespace::UpdateTaskNodeRequest {
            node_id: task_id.to_string(),
            version: 1,
            status: Some("in_progress".to_string()),
            priority: None,
            due_date: None,
            started_at: None,
            completed_at: None,
        }))
        .await
        .expect("typed task update succeeds");

        let node = svc.node_service.get_node(task_id).await.unwrap().unwrap();
        let typed = nodespace_core::models::node_to_typed_value(node).unwrap();
        assert_eq!(typed["priority"], "high");
        assert_eq!(typed["status"], "in_progress");
    }

    fn create_person_request(id: &str) -> Request<crate::nodespace::CreateNodeRequest> {
        Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: Some(id.to_string()),
            node_type: "person".to_string(),
            content: String::new(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: r#"{"first_name":"Ada"}"#.to_string(),
            position: None,
            relationships: Vec::new(),
        })
    }

    fn set_string(value: &str) -> Option<crate::nodespace::OptionalStringClear> {
        Some(crate::nodespace::OptionalStringClear {
            clear: false,
            value: value.to_string(),
        })
    }

    /// UpdatePersonNode writes the typed fields and returns the stored node,
    /// including the `title_template`-recomputed title.
    #[tokio::test]
    async fn update_person_node_writes_typed_fields() {
        let (svc, _tmp) = make_service().await;
        let id = "b1b2c3d4-e5f6-7890-abcd-ef1234567890";
        svc.create_node(create_person_request(id)).await.unwrap();

        let resp = svc
            .update_person_node(Request::new(crate::nodespace::UpdatePersonNodeRequest {
                node_id: id.to_string(),
                version: 1,
                first_name: None,
                last_name: set_string("Lovelace"),
                email: set_string("ada@example.com"),
            }))
            .await
            .expect("typed person update succeeds")
            .into_inner();

        let node = svc.node_service.get_node(id).await.unwrap().unwrap();
        assert_eq!(node.version, 2);
        assert_eq!(node.title.as_deref(), Some("Ada Lovelace"));
        let typed = nodespace_core::models::node_to_typed_value(node).unwrap();
        assert_eq!(typed["firstName"], "Ada");
        assert_eq!(typed["lastName"], "Lovelace");
        assert_eq!(typed["email"], "ada@example.com");
        assert_eq!(resp.node_id, id);
    }

    /// UpdatePersonNode on a stale version embeds the typed current node in
    /// the conflict header, like UpdateTaskNode.
    #[tokio::test]
    async fn update_person_node_version_conflict_embeds_typed_current_node() {
        let (svc, _tmp) = make_service().await;
        let id = "c1b2c3d4-e5f6-7890-abcd-ef1234567890";
        svc.create_node(create_person_request(id)).await.unwrap();

        let err = svc
            .update_person_node(Request::new(crate::nodespace::UpdatePersonNodeRequest {
                node_id: id.to_string(),
                version: 7,
                first_name: set_string("Grace"),
                last_name: None,
                email: None,
            }))
            .await
            .expect_err("stale version must conflict");

        assert_eq!(err.code(), tonic::Code::Aborted);
        let header = err
            .metadata()
            .get("x-version-conflict")
            .expect("x-version-conflict header missing for person-node OCC");
        let json: serde_json::Value = serde_json::from_str(header.to_str().unwrap()).unwrap();
        assert_eq!(json["current_node"]["firstName"], "Ada");
    }

    /// UpdateProjectNode rejects a malformed date before it reaches the
    /// service.
    #[tokio::test]
    async fn update_project_node_rejects_a_malformed_date() {
        let (svc, _tmp) = make_service().await;

        let err = svc
            .update_project_node(Request::new(crate::nodespace::UpdateProjectNodeRequest {
                node_id: "anything".to_string(),
                version: 1,
                status: None,
                priority: None,
                start_date: Some(crate::nodespace::OptionalTimestampClear {
                    clear: false,
                    value: "next tuesday".to_string(),
                }),
                end_date: None,
            }))
            .await
            .expect_err("malformed date must be rejected");

        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    /// UpdateQueryNode rejects an update that is not a `QueryNodeUpdate` —
    /// here a snake_case storage key, the spelling mismatch the typed update
    /// exists to rule out — before it reaches the service.
    #[tokio::test]
    async fn update_query_node_rejects_a_storage_key_in_the_update() {
        let (svc, _tmp) = make_service().await;

        let err = svc
            .update_query_node(Request::new(crate::nodespace::UpdateQueryNodeRequest {
                node_id: "anything".to_string(),
                version: 1,
                update_json: r#"{"target_type": "task"}"#.to_string(),
            }))
            .await
            .expect_err("an unknown key must be rejected");

        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    /// UpdatePlayNode writes the typed fields and returns the stored node:
    /// `rules` is replaced whole, `description` is set and then cleared.
    #[tokio::test]
    async fn update_play_node_writes_typed_fields() {
        let (svc, _tmp) = make_service().await;
        let id = "d1b2c3d4-e5f6-7890-abcd-ef1234567890";
        svc.create_node(Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: Some(id.to_string()),
            node_type: "play".to_string(),
            content: "Greet new tasks".to_string(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: r#"{"rules":[]}"#.to_string(),
            position: None,
            relationships: Vec::new(),
        }))
        .await
        .unwrap();

        let update = serde_json::json!({
            "rules": [{
                "name": "greet",
                "description": "Test rule",
                "trigger": {
                    "type": "graph_event",
                    "on": "node_created",
                    "select": { "target_type": "task" }
                },
                "conditions": [{ "expr": "node.content == 'hello'", "description": "Test condition" }],
                "actions": []
            }],
            "description": "Greets new tasks",
        });
        let resp = svc
            .update_play_node(Request::new(crate::nodespace::UpdatePlayNodeRequest {
                node_id: id.to_string(),
                version: 1,
                update_json: update.to_string(),
            }))
            .await
            .expect("typed play update succeeds")
            .into_inner();
        assert_eq!(resp.node_id, id);

        let node = svc.node_service.get_node(id).await.unwrap().unwrap();
        assert_eq!(node.version, 2);
        let typed = nodespace_core::models::node_to_typed_value(node).unwrap();
        assert_eq!(typed["rules"][0]["name"], "greet");
        assert_eq!(
            typed["rules"][0]["trigger"]["select"]["target_type"],
            "task"
        );
        assert_eq!(typed["description"], "Greets new tasks");

        svc.update_play_node(Request::new(crate::nodespace::UpdatePlayNodeRequest {
            node_id: id.to_string(),
            version: 2,
            update_json: r#"{"description": null}"#.to_string(),
        }))
        .await
        .expect("clearing the description succeeds");

        let node = svc.node_service.get_node(id).await.unwrap().unwrap();
        let typed = nodespace_core::models::node_to_typed_value(node).unwrap();
        assert!(
            typed.get("description").is_none(),
            "cleared description must be absent"
        );
        assert_eq!(typed["rules"][0]["name"], "greet");
    }

    /// UpdatePlayNode rejects an update that is not a `PlayNodeUpdate` before
    /// it reaches the service: a field only the engine writes, and a
    /// rule naming a trigger parameter the engine never reads.
    #[tokio::test]
    async fn update_play_node_rejects_an_unknown_key_in_the_update() {
        let (svc, _tmp) = make_service().await;

        for update_json in [
            r#"{"suspendedReason": "action_failed"}"#,
            r#"{"rules": [{"name": "r", "description": "Test rule", "trigger": {"type": "graph_event", "on": "node_created", "select": {"target_type": "task"}, "debounce_ms": 500}}]}"#,
        ] {
            let err = svc
                .update_play_node(Request::new(crate::nodespace::UpdatePlayNodeRequest {
                    node_id: "anything".to_string(),
                    version: 1,
                    update_json: update_json.to_string(),
                }))
                .await
                .expect_err("an unknown key must be rejected");

            assert_eq!(err.code(), tonic::Code::InvalidArgument, "{update_json}");
        }
    }

    fn create_typed_request(
        id: &str,
        node_type: &str,
        content: &str,
        properties: &str,
    ) -> Request<crate::nodespace::CreateNodeRequest> {
        Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: Some(id.to_string()),
            node_type: node_type.to_string(),
            content: content.to_string(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: properties.to_string(),
            position: None,
            relationships: Vec::new(),
        })
    }

    /// The typed node a stale typed update's conflict header embeds.
    fn conflict_current_node(err: &Status) -> serde_json::Value {
        assert_eq!(err.code(), tonic::Code::Aborted);
        let header = err
            .metadata()
            .get("x-version-conflict")
            .expect("x-version-conflict header missing");
        let json: serde_json::Value = serde_json::from_str(header.to_str().unwrap()).unwrap();
        json["current_node"].clone()
    }

    /// UpdateIssueNode and UpdateSoftwareProjectNode write the subtypes' own
    /// fields beside the inherited ones, embed the typed current node in a
    /// stale version's conflict header, and refuse an update that is not
    /// theirs, a plain task or project among them.
    #[tokio::test]
    async fn update_issue_and_software_project_nodes_write_and_conflict_with_the_typed_node() {
        let (svc, _tmp) = make_service().await;
        let issue_id = "a4b2c3d4-e5f6-7890-abcd-ef1234567890";
        let project_id = "a5b2c3d4-e5f6-7890-abcd-ef1234567890";
        let task_id = "a4b2c3d4-e5f6-7890-abcd-ef1234567891";
        let plain_project_id = "a5b2c3d4-e5f6-7890-abcd-ef1234567891";
        for (id, node_type, content) in [
            (issue_id, "issue", "Ship it"),
            (project_id, "software-project", "Apollo"),
            (task_id, "task", "Hire"),
            (plain_project_id, "project", "Campaign"),
        ] {
            svc.create_node(create_typed_request(id, node_type, content, "{}"))
                .await
                .unwrap();
        }
        let issue = |id: &str, version: i64, update: &str| {
            Request::new(crate::nodespace::UpdateIssueNodeRequest {
                node_id: id.to_string(),
                version,
                update_json: update.to_string(),
            })
        };
        let project = |id: &str, version: i64, update: &str| {
            Request::new(crate::nodespace::UpdateSoftwareProjectNodeRequest {
                node_id: id.to_string(),
                version,
                update_json: update.to_string(),
            })
        };
        let typed = |id: &'static str| {
            let svc = svc.clone();
            async move {
                let node = svc.node_service.get_node(id).await.unwrap().unwrap();
                nodespace_core::models::node_to_typed_value(node).unwrap()
            }
        };

        svc.update_issue_node(issue(
            issue_id,
            1,
            r#"{"status": "changes_requested", "priority": "high",
                "pullRequest": {"title": "PR 7", "url": "https://example.com/pull/7"},
                "commits": [{"title": "abc123", "url": "https://example.com/commit/abc123"}]}"#,
        ))
        .await
        .expect("setting an issue's fields succeeds");
        let wire = typed(issue_id).await;
        assert_eq!(wire["nodeType"], "issue");
        assert_eq!(wire["status"], "changes_requested");
        assert_eq!(wire["priority"], "high");
        assert_eq!(wire["pullRequest"]["url"], "https://example.com/pull/7");
        assert_eq!(wire["commits"][0]["title"], "abc123");

        svc.update_issue_node(issue(
            issue_id,
            2,
            r#"{"pullRequest": null, "commits": null}"#,
        ))
        .await
        .expect("clearing an issue's links succeeds");
        let wire = typed(issue_id).await;
        assert!(wire.get("pullRequest").is_none());
        assert!(wire.get("commits").is_none());

        // An update that is not an issue's never reaches the service.
        for bad in [
            r#"{"pullRequest": "https://example.com/pull/7"}"#,
            r#"{"pullRequest": {"url": "x", "state": 1}}"#,
            r#"{"repository": {"title": "core", "url": "https://example.com/a/core"}}"#,
            r#"{"content": "Renamed"}"#,
        ] {
            let err = svc
                .update_issue_node(issue(issue_id, 3, bad))
                .await
                .expect_err("an update that is not an issue's must be rejected");
            assert_eq!(err.code(), tonic::Code::InvalidArgument, "{bad}");
        }

        // A stale version embeds the typed current node.
        let err = svc
            .update_issue_node(issue(issue_id, 1, r#"{"status": "done"}"#))
            .await
            .expect_err("a stale version conflicts");
        let current = conflict_current_node(&err);
        assert_eq!(current["nodeType"], "issue");
        assert_eq!(current["status"], "changes_requested");

        svc.update_software_project_node(project(
            project_id,
            1,
            r#"{"status": "active",
                "repository": {"title": "core", "url": "https://example.com/acme/core"},
                "checkoutPath": "/work/core"}"#,
        ))
        .await
        .expect("setting a software project's fields succeeds");
        let wire = typed(project_id).await;
        assert_eq!(wire["nodeType"], "software-project");
        assert_eq!(wire["status"], "active");
        assert_eq!(
            wire["repository"],
            serde_json::json!({ "title": "core", "url": "https://example.com/acme/core" })
        );
        assert_eq!(wire["checkoutPath"], "/work/core");
        svc.update_software_project_node(project(
            project_id,
            2,
            r#"{"repository": null, "checkoutPath": null}"#,
        ))
        .await
        .expect("clearing a software project's source fields succeeds");
        let wire = typed(project_id).await;
        assert!(wire.get("repository").is_none());
        assert!(wire.get("checkoutPath").is_none());

        // A plain task and a plain project are not the subtypes.
        let err = svc
            .update_issue_node(issue(task_id, 1, r#"{"status": "done"}"#))
            .await
            .expect_err("a task is not an issue");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        let err = svc
            .update_software_project_node(project(
                plain_project_id,
                1,
                r#"{"checkoutPath": "/work/core"}"#,
            ))
            .await
            .expect_err("a project is not a software project");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    /// UpdateSpecNode and UpdateDecisionNode write the typed
    /// fields, embed the typed current node in a stale version's conflict
    /// header, and refuse an update that is not their update.
    #[tokio::test]
    async fn update_spec_and_decision_nodes_write_and_conflict_with_the_typed_node() {
        let (svc, _tmp) = make_service().await;
        let spec_id = "a6b2c3d4-e5f6-7890-abcd-ef1234567890";
        let decision_id = "a8b2c3d4-e5f6-7890-abcd-ef1234567890";
        for (id, node_type, content) in [
            (spec_id, "spec", "Offline mode"),
            (decision_id, "decision", "Use SQLite"),
        ] {
            svc.create_node(create_typed_request(id, node_type, content, "{}"))
                .await
                .unwrap();
        }
        let typed = |id: &'static str| {
            let svc = svc.clone();
            async move {
                let node = svc.node_service.get_node(id).await.unwrap().unwrap();
                assert_eq!(node.version, 2);
                nodespace_core::models::node_to_typed_value(node).unwrap()
            }
        };

        // spec
        let spec = |version: i64, update_json: &str| {
            Request::new(crate::nodespace::UpdateSpecNodeRequest {
                node_id: spec_id.to_string(),
                version,
                update_json: update_json.to_string(),
            })
        };
        let resp = svc
            .update_spec_node(spec(1, r#"{"objective": "Work without a network"}"#))
            .await
            .expect("typed spec update succeeds")
            .into_inner();
        assert_eq!(resp.node_id, spec_id);
        let stored = typed(spec_id).await;
        assert_eq!(stored["objective"], "Work without a network");
        assert_eq!(stored["specStatus"], "draft");
        let err = svc
            .update_spec_node(spec(1, r#"{"objective": null}"#))
            .await
            .expect_err("stale version must conflict");
        let current = conflict_current_node(&err);
        assert_eq!(current["objective"], "Work without a network");
        assert_eq!(current["content"], "Offline mode");
        for bad in [
            r#"{"content": "Renamed"}"#,
            r#"{"spec_status": "approved"}"#,
            r#"{"specStatus": null}"#,
            r#"{"specStatus": "done"}"#,
        ] {
            let err = svc
                .update_spec_node(spec(2, bad))
                .await
                .expect_err("an update that is not a spec update must be rejected");
            assert_eq!(err.code(), tonic::Code::InvalidArgument, "{bad}");
        }

        // decision
        let decision = |version: i64, update_json: &str| {
            Request::new(crate::nodespace::UpdateDecisionNodeRequest {
                node_id: decision_id.to_string(),
                version,
                update_json: update_json.to_string(),
            })
        };
        svc.update_decision_node(decision(1, r#"{"decisionStatus": "accepted"}"#))
            .await
            .expect("typed decision update succeeds");
        assert_eq!(typed(decision_id).await["decisionStatus"], "accepted");
        let err = svc
            .update_decision_node(decision(1, r#"{"decisionStatus": "superseded"}"#))
            .await
            .expect_err("stale version must conflict");
        assert_eq!(conflict_current_node(&err)["decisionStatus"], "accepted");
        let err = svc
            .update_decision_node(decision(2, r#"{"decisionStatus": "approved"}"#))
            .await
            .expect_err("a value outside the vocabulary must be rejected");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);

        // A typed update is for its own type only.
        let err = svc
            .update_spec_node(Request::new(crate::nodespace::UpdateSpecNodeRequest {
                node_id: decision_id.to_string(),
                version: 2,
                update_json: r#"{"objective": "Wrong type"}"#.to_string(),
            }))
            .await
            .expect_err("a decision is not a spec");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(
            err.message().contains("not a spec node"),
            "{}",
            err.message()
        );
    }

    /// UpdateCollectionNode writes the description, and on a stale version
    /// embeds the typed current node in the conflict header.
    #[tokio::test]
    async fn update_collection_node_writes_and_conflicts_with_the_typed_node() {
        let (svc, _tmp) = make_service().await;
        let id = "e1b2c3d4-e5f6-7890-abcd-ef1234567890";
        svc.create_node(create_typed_request(id, "collection", "clients", "{}"))
            .await
            .unwrap();
        let request = |version: i64, update_json: &str| {
            Request::new(crate::nodespace::UpdateCollectionNodeRequest {
                node_id: id.to_string(),
                version,
                update_json: update_json.to_string(),
            })
        };

        let resp = svc
            .update_collection_node(request(1, r#"{"description": "Accounts we bill"}"#))
            .await
            .expect("typed collection update succeeds")
            .into_inner();
        assert_eq!(resp.node_id, id);
        let node = svc.node_service.get_node(id).await.unwrap().unwrap();
        assert_eq!(node.version, 2);
        let typed = nodespace_core::models::node_to_typed_value(node).unwrap();
        assert_eq!(typed["description"], "Accounts we bill");

        let err = svc
            .update_collection_node(request(1, r#"{"description": null}"#))
            .await
            .expect_err("stale version must conflict");
        let current = conflict_current_node(&err);
        assert_eq!(current["description"], "Accounts we bill");
        assert_eq!(current["content"], "clients");

        let err = svc
            .update_collection_node(request(2, r#"{"content": "accounts"}"#))
            .await
            .expect_err("an unknown key must be rejected");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    /// UpdateSkillNode writes the typed fields, and on a stale version embeds
    /// the typed current node in the conflict header.
    #[tokio::test]
    async fn update_skill_node_writes_and_conflicts_with_the_typed_node() {
        let (svc, _tmp) = make_service().await;
        let id = "f1b2c3d4-e5f6-7890-abcd-ef1234567890";
        svc.create_node(create_typed_request(
            id,
            "skill",
            "Graph Editing",
            r#"{"use_for":"Update a record","tool_whitelist":["update_node"],"not_for":"Delete records"}"#,
        ))
        .await
        .unwrap();
        let request = |version: i64, update_json: &str| {
            Request::new(crate::nodespace::UpdateSkillNodeRequest {
                node_id: id.to_string(),
                version,
                update_json: update_json.to_string(),
                compare_skills: false,
            })
        };

        svc.update_skill_node(request(
            1,
            r#"{"toolWhitelist": ["update_node", "get_node"], "maxIterations": 4, "notFor": null}"#,
        ))
        .await
        .expect("typed skill update succeeds");
        let node = svc.node_service.get_node(id).await.unwrap().unwrap();
        assert_eq!(node.version, 2);
        let typed = nodespace_core::models::node_to_typed_value(node).unwrap();
        assert_eq!(typed["useFor"], "Update a record");
        assert_eq!(
            typed["toolWhitelist"],
            serde_json::json!(["update_node", "get_node"])
        );
        assert_eq!(typed["maxIterations"], 4);
        assert!(typed.get("notFor").is_none(), "cleared not_for");

        let err = svc
            .update_skill_node(request(1, r#"{"maxIterations": 6}"#))
            .await
            .expect_err("stale version must conflict");
        let current = conflict_current_node(&err);
        assert_eq!(current["maxIterations"], 4);
        assert_eq!(current["content"], "Graph Editing");

        // A storage key is not a field of the update.
        let err = svc
            .update_skill_node(request(2, r#"{"max_iterations": 6}"#))
            .await
            .expect_err("an unknown key must be rejected");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    /// UpdateDatabaseSettingsNode writes the list, and on a stale version
    /// embeds the typed current node in the conflict header.
    #[tokio::test]
    async fn update_database_settings_node_writes_and_conflicts_with_the_typed_node() {
        let (svc, _tmp) = make_service().await;
        let id = "database-settings-singleton";
        let version = svc
            .node_service
            .get_node(id)
            .await
            .unwrap()
            .expect("the settings singleton is seeded")
            .version;
        let request = |version: i64, update_json: &str| {
            Request::new(crate::nodespace::UpdateDatabaseSettingsNodeRequest {
                node_id: id.to_string(),
                version,
                update_json: update_json.to_string(),
            })
        };

        svc.update_database_settings_node(request(
            version,
            r#"{"requiredExtensions": ["fixture"]}"#,
        ))
        .await
        .expect("typed database-settings update succeeds");
        let node = svc.node_service.get_node(id).await.unwrap().unwrap();
        assert_eq!(node.version, version + 1);
        let typed = nodespace_core::models::node_to_typed_value(node).unwrap();
        assert_eq!(typed["requiredExtensions"], serde_json::json!(["fixture"]));

        let err = svc
            .update_database_settings_node(request(version, r#"{"requiredExtensions": null}"#))
            .await
            .expect_err("stale version must conflict");
        assert_eq!(
            conflict_current_node(&err)["requiredExtensions"],
            serde_json::json!(["fixture"])
        );

        let err = svc
            .update_database_settings_node(request(
                version + 1,
                r#"{"requiredExtensions": "fixture"}"#,
            ))
            .await
            .expect_err("a list that is not a list must be rejected");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    /// UpdateProjectNode on a stale version embeds the typed current node in
    /// the conflict header, like UpdateTaskNode.
    #[tokio::test]
    async fn update_project_node_version_conflict_embeds_typed_current_node() {
        let (svc, _tmp) = make_service().await;
        let id = "a2b2c3d4-e5f6-7890-abcd-ef1234567890";
        svc.create_node(create_typed_request(
            id,
            "project",
            "Apollo",
            r#"{"status":"active"}"#,
        ))
        .await
        .unwrap();

        let err = svc
            .update_project_node(Request::new(crate::nodespace::UpdateProjectNodeRequest {
                node_id: id.to_string(),
                version: 7,
                status: Some("completed".to_string()),
                priority: None,
                start_date: None,
                end_date: None,
            }))
            .await
            .expect_err("stale version must conflict");

        let current = conflict_current_node(&err);
        assert_eq!(current["status"], "active");
        assert_eq!(current["content"], "Apollo");
    }

    /// UpdateQueryNode on a stale version embeds the typed current node in
    /// the conflict header, like UpdateTaskNode.
    #[tokio::test]
    async fn update_query_node_version_conflict_embeds_typed_current_node() {
        let (svc, _tmp) = make_service().await;
        let id = "b2b2c3d4-e5f6-7890-abcd-ef1234567890";
        svc.create_node(create_typed_request(
            id,
            "query",
            "Open tasks",
            r#"{"target_type":"task","limit":10}"#,
        ))
        .await
        .unwrap();

        let err = svc
            .update_query_node(Request::new(crate::nodespace::UpdateQueryNodeRequest {
                node_id: id.to_string(),
                version: 7,
                update_json: r#"{"limit": 20}"#.to_string(),
            }))
            .await
            .expect_err("stale version must conflict");

        let current = conflict_current_node(&err);
        assert_eq!(current["targetType"], "task");
        assert_eq!(current["limit"], 10);
    }

    /// A generic-path (non-task) VersionConflict must embed `current_node` in the
    /// FLATTENED wire shape the frontend's typed converters expect — the same shape
    /// every successful read/write returns. A native chat whose `turnStatus` and
    /// `messages` sit under `properties["ai-chat-native"]` instead of at the top
    /// level hydrates the store with a node whose `turnStatus` is undefined,
    /// which strands the viewer's typing indicator after a conflict.
    /// A node whose text is not ASCII still reaches the client in the
    /// conflict header, which is ASCII and read as a string.
    #[tokio::test]
    async fn update_node_version_conflict_carries_a_non_ascii_node() {
        let (svc, _tmp) = make_service().await;
        let node_id = "c1b2c3d4-e5f6-7890-abcd-ef1234567890";

        svc.create_node(Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: Some(node_id.to_string()),
            node_type: "text".to_string(),
            content: "naïve café ☕ 🎉".to_string(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: String::new(),
            position: None,
            relationships: Vec::new(),
        }))
        .await
        .unwrap();

        let update = |version, content: &str| {
            Request::new(crate::nodespace::UpdateNodeRequest {
                node_id: node_id.to_string(),
                version: Some(version),
                node_type: None,
                content: Some(content.to_string()),
                properties: None,
                add_to_collections: Vec::new(),
                add_to_collection_ids: Vec::new(),
                remove_from_collection_ids: Vec::new(),
                lifecycle_status: None,
                typed_client: false,
                ..Default::default()
            })
        };
        svc.update_node(update(1, "résumé 🎉")).await.unwrap();
        let err = svc
            .update_node(update(1, "stale"))
            .await
            .expect_err("version 1 is stale");

        assert_eq!(err.code(), tonic::Code::Aborted);
        let header = err
            .metadata()
            .get("x-version-conflict")
            .expect("x-version-conflict header missing");
        let header = header.to_str().expect("the header must read as a string");
        let json: serde_json::Value = serde_json::from_str(header).unwrap();
        assert_eq!(json["node_id"], node_id);
        assert_eq!(json["expected"], 1);
        assert_eq!(json["actual"], 2);
        assert_eq!(json["current_node"]["content"], "résumé 🎉");
    }

    /// A header value cannot hold a control byte, DEL included, so `ascii_json`
    /// escapes it; the output is always a valid header value.
    #[test]
    fn ascii_json_escapes_del_and_stays_a_valid_header_value() {
        let value = serde_json::json!({ "content": "a\u{7f}b" });
        let json = ascii_json(&value);
        assert!(!json.contains('\u{7f}'));
        assert!(json
            .parse::<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>()
            .is_ok());
        let back: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(back, value);
    }

    /// A node holding DEL still reaches the client in the conflict header.
    #[test]
    fn version_conflict_with_del_in_node_keeps_the_header() {
        let status = ops_error_to_status(OpsError::VersionConflict {
            node_id: "n1".to_string(),
            expected: 1,
            actual: 2,
            current_node: Some(serde_json::json!({ "content": "x\u{7f}y" })),
        });
        let header = status
            .metadata()
            .get("x-version-conflict")
            .expect("x-version-conflict header missing")
            .to_str()
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(header).unwrap();
        assert_eq!(json["node_id"], "n1");
        assert_eq!(json["current_node"]["content"], "x\u{7f}y");
    }

    #[tokio::test]
    async fn update_node_version_conflict_embeds_flattened_current_node() {
        let (svc, _tmp) = make_service().await;

        let chat_id = "b1b2c3d4-e5f6-7890-abcd-ef1234567890";

        let create_req = Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: Some(chat_id.to_string()),
            node_type: "ai-chat-native".to_string(),
            // A chat must carry a title; this test is about the
            // version-conflict payload, not titling, so the sentinel does.
            content: "Untitled".to_string(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: serde_json::json!({
                "agent": "nodespace", "turn_status": "processing"
            })
            .to_string(),
            position: None,
            relationships: Vec::new(),
        });
        svc.create_node(create_req).await.unwrap();

        // Concurrent winner: daemon completes the turn and writes turn_status idle.
        svc.node_service
            .update_node(
                chat_id,
                1,
                nodespace_core::models::NodeUpdate {
                    content: None,
                    node_type: None,
                    properties: Some(serde_json::json!({ "turn_status": "idle" })),
                    title: None,
                    lifecycle_status: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Stale frontend write at version 1.
        let conflict_req = Request::new(crate::nodespace::UpdateNodeRequest {
            node_id: chat_id.to_string(),
            version: Some(1),
            node_type: None,
            content: None,
            properties: Some(serde_json::json!({ "turn_status": "processing" }).to_string()),
            add_to_collections: Vec::new(),
            add_to_collection_ids: Vec::new(),
            remove_from_collection_ids: Vec::new(),
            lifecycle_status: None,
            typed_client: false,
            ..Default::default()
        });
        let err = svc
            .update_node(conflict_req)
            .await
            .expect_err("expected VersionConflict error");

        assert_eq!(err.code(), tonic::Code::Aborted);
        let header = err
            .metadata()
            .get("x-version-conflict")
            .expect("x-version-conflict header missing");
        let json: serde_json::Value = serde_json::from_str(header.to_str().unwrap()).unwrap();

        let current = &json["current_node"];
        assert!(!current.is_null(), "current_node must be embedded");

        // The frontend reads these at the TOP level (the typed chat is a flat
        // shape), the inherited base fields included.
        assert_eq!(current["agent"], "nodespace", "got {current}");
        assert_eq!(
            current["turnStatus"], "idle",
            "current_node must carry flattened top-level turnStatus (got {current})"
        );
        assert_eq!(
            current["provider"], "native",
            "current_node must carry the subtype's own fields at the top level (got {current})"
        );
    }

    #[test]
    fn error_mapping_version_conflict_from_move_children_batch_returns_aborted() {
        // move_children_to_parent surfaces a VersionConflict for the first offender;
        // the daemon must map it to Aborted so the frontend recognises it as a
        // child-transfer-failure (identical pipeline to single MoveNode conflicts).
        let s = to_status(NodeServiceError::version_conflict("child-k", 1, 5));
        assert_eq!(s.code(), tonic::Code::Aborted);
    }

    #[test]
    fn error_mapping_subtree_access_denied_returns_failed_precondition() {
        // A cascade delete refused by the ADR-041 access gate must map to a DISTINCT
        // status (FAILED_PRECONDITION, not INVALID_ARGUMENT) carrying the inaccessible
        // count in metadata, so the frontend can tell a refusal apart from ordinary
        // validation and surface a dedicated modal.
        let s = to_status(NodeServiceError::subtree_access_denied(3));
        assert_eq!(s.code(), tonic::Code::FailedPrecondition);
        let header = s
            .metadata()
            .get("x-subtree-inaccessible-count")
            .expect("x-subtree-inaccessible-count header missing");
        assert_eq!(header.to_str().unwrap(), "3");
    }

    #[test]
    fn error_mapping_play_rule_rejected_returns_failed_precondition_with_metadata() {
        // A RuleClass::Invariant rule's `reject` action (ADR-060 §2)
        // must map to a DISTINCT status from an ordinary OCC conflict
        // (FAILED_PRECONDITION, not ABORTED — retrying this exact write is
        // not expected to succeed, unlike a VersionConflict race) carrying
        // node_id/play_id/rule_name/message in metadata so a caller can
        // distinguish this from every other FAILED_PRECONDITION this daemon
        // returns, exercised through the full NodeServiceError -> OpsError ->
        // Status chain (`service_error_to_status`), the same seam
        // `error_mapping_subtree_access_denied_returns_failed_precondition`
        // above tests.
        let s = to_status(NodeServiceError::play_rule_rejected(
            "node-1",
            "play-1",
            "reject-rule",
            "cannot close while children are open",
        ));
        assert_eq!(s.code(), tonic::Code::FailedPrecondition);
        assert!(s.message().contains("cannot close while children are open"));

        let header = s
            .metadata()
            .get_bin("x-play-rule-rejected-bin")
            .expect("x-play-rule-rejected-bin header missing")
            .to_bytes()
            .expect("x-play-rule-rejected-bin header must decode as bytes");
        let payload: serde_json::Value = serde_json::from_slice(&header)
            .expect("x-play-rule-rejected-bin header must be valid JSON");
        assert_eq!(payload["node_id"], "node-1");
        assert_eq!(payload["play_id"], "play-1");
        assert_eq!(payload["rule_name"], "reject-rule");
        assert_eq!(payload["message"], "cannot close while children are open");
    }

    #[test]
    fn error_mapping_play_rule_rejected_preserves_non_ascii_message() {
        // Regression test: the rejection `message` is author-supplied text
        // from a playbook rule and realistically contains non-ASCII bytes
        // (em dash, curly quotes, accents, emoji). Parsing the JSON payload
        // as `MetadataValue<Ascii>` fails for any such byte, and the old
        // `if let Ok(...)` swallowed that failure — silently dropping the
        // structured metadata for exactly the messages most likely in
        // practice. The binary (`-bin`) metadata key must carry it intact.
        let message = "cannot close — \u{201c}Renew\u{201d} needs café review \u{1F6AB}";
        let s = to_status(NodeServiceError::play_rule_rejected(
            "node-1",
            "play-1",
            "reject-rule",
            message,
        ));
        assert_eq!(s.code(), tonic::Code::FailedPrecondition);
        assert!(s.message().contains(message));

        let header = s
            .metadata()
            .get_bin("x-play-rule-rejected-bin")
            .expect("x-play-rule-rejected-bin header missing for non-ASCII message")
            .to_bytes()
            .expect("x-play-rule-rejected-bin header must decode as bytes");
        let payload: serde_json::Value = serde_json::from_slice(&header)
            .expect("x-play-rule-rejected-bin header must be valid JSON");
        assert_eq!(payload["message"], message);
    }

    #[test]
    fn error_mapping_play_rule_rejected_is_distinguishable_from_subtree_access_denied() {
        // Both map to FAILED_PRECONDITION, but the Tauri-layer
        // `status_to_command_error` (packages/desktop-app/app-lib) must be
        // able to tell them apart by which metadata KEY is present, the same
        // way it already does for `x-subtree-inaccessible-count`. Guard
        // against the two headers ever colliding on the same name.
        let rejected = to_status(NodeServiceError::play_rule_rejected("n", "p", "r", "msg"));
        assert!(rejected
            .metadata()
            .get("x-subtree-inaccessible-count")
            .is_none());

        let denied = to_status(NodeServiceError::subtree_access_denied(1));
        assert!(denied
            .metadata()
            .get_bin("x-play-rule-rejected-bin")
            .is_none());
    }

    #[test]
    fn error_mapping_tree_too_large_returns_resource_exhausted() {
        // GetChildrenTree refusing an oversized subtree must surface as a distinct,
        // actionable status (RESOURCE_EXHAUSTED) carrying the concrete count/max in
        // metadata — not the opaque transport-level OutOfRange a caller would
        // otherwise see if the oversized JSON were sent and then failed to decode.
        let s = to_status(NodeServiceError::tree_too_large("root-1", 20_001, 20_000));
        assert_eq!(s.code(), tonic::Code::ResourceExhausted);
        assert!(s.message().contains("root-1"));
        assert!(s.message().contains("20001") || s.message().contains("20,001"));
        let count_header = s
            .metadata()
            .get("x-tree-node-count")
            .expect("x-tree-node-count header missing");
        assert_eq!(count_header.to_str().unwrap(), "20001");
        let max_header = s
            .metadata()
            .get("x-tree-node-max")
            .expect("x-tree-node-max header missing");
        assert_eq!(max_header.to_str().unwrap(), "20000");
    }

    #[test]
    fn error_mapping_validation_failed_returns_invalid_argument() {
        use nodespace_core::models::ValidationError;
        let s = to_status(NodeServiceError::ValidationFailed(
            ValidationError::MissingField("x".into()),
        ));
        assert_eq!(s.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn error_mapping_invalid_parent_returns_invalid_argument() {
        let s = to_status(NodeServiceError::invalid_parent("p1"));
        assert_eq!(s.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn error_mapping_hierarchy_violation_returns_invalid_argument() {
        let s = to_status(NodeServiceError::hierarchy_violation("root immutable"));
        assert_eq!(s.code(), tonic::Code::InvalidArgument);
    }

    /// A cycle the *caller proposed* (moving a node under its own descendant)
    /// is a refusal the caller can act on, never an Internal error: a
    /// different request fixes it. Pinned alongside the case below so the two
    /// cannot silently collapse into one classification.
    #[test]
    fn error_mapping_caller_proposed_cycle_is_a_caller_refusal() {
        assert_eq!(
            to_status(NodeServiceError::from(TreeInvariantViolation::cycle(
                "A",
                "B",
                "A→B→A"
            )))
            .code(),
            tonic::Code::FailedPrecondition,
            "write-path cycle rejection is a caller refusal"
        );
        assert_eq!(
            to_status(NodeServiceError::hierarchy_violation("root immutable")).code(),
            tonic::Code::InvalidArgument,
            "write-path hierarchy rejection is a caller error"
        );
    }

    /// A cycle found while *reading* stored data is a server-side fault: the
    /// request was well-formed, retrying it unchanged fails identically, and
    /// only repairing the graph resolves it. Reporting it as InvalidArgument
    /// would blame the client and keep the corruption out of server-error
    /// reporting.
    #[test]
    fn error_mapping_corrupt_hierarchy_returns_internal() {
        let s = to_status(NodeServiceError::corrupt_hierarchy(
            "node 'n1' appears more than once on the same branch",
        ));
        assert_eq!(s.code(), tonic::Code::Internal);
        assert!(
            s.message().contains("n1"),
            "message should name the offending node: {}",
            s.message()
        );
    }

    #[test]
    fn error_mapping_invalid_update_returns_invalid_argument() {
        let s = to_status(NodeServiceError::invalid_update("cannot change type"));
        assert_eq!(s.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn error_mapping_invalid_collection_path_returns_invalid_argument() {
        let s = to_status(NodeServiceError::invalid_collection_path("empty segment"));
        assert_eq!(s.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn error_mapping_collection_cycle_returns_invalid_argument() {
        let s = to_status(NodeServiceError::collection_cycle("A→B→A"));
        assert_eq!(s.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn error_mapping_collection_depth_exceeded_returns_invalid_argument() {
        let s = to_status(NodeServiceError::collection_depth_exceeded(
            "a:b:c:d:e:f",
            5,
        ));
        assert_eq!(s.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn error_mapping_play_validation_failed_returns_invalid_argument() {
        let s = to_status(NodeServiceError::PlayValidationFailed {
            errors: "bad rule".into(),
        });
        assert_eq!(s.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn error_mapping_collection_not_found_returns_not_found() {
        let s = to_status(NodeServiceError::collection_not_found("inbox"));
        assert_eq!(s.code(), tonic::Code::NotFound);
    }

    #[test]
    fn error_mapping_database_error_returns_internal() {
        use nodespace_core::db::DatabaseError;
        let s = to_status(NodeServiceError::DatabaseError(
            DatabaseError::initialization_failed("conn lost"),
        ));
        assert_eq!(s.code(), tonic::Code::Internal);
    }

    #[test]
    fn error_mapping_transaction_failed_returns_internal() {
        let s = to_status(NodeServiceError::transaction_failed("commit failed"));
        assert_eq!(s.code(), tonic::Code::Internal);
    }

    #[test]
    fn error_mapping_serialization_error_returns_internal() {
        let s = to_status(NodeServiceError::serialization_error("bad json"));
        assert_eq!(s.code(), tonic::Code::Internal);
    }

    #[test]
    fn error_mapping_query_failed_returns_internal() {
        let s = to_status(NodeServiceError::query_failed("syntax error"));
        assert_eq!(s.code(), tonic::Code::Internal);
    }

    #[test]
    fn error_mapping_bulk_operation_failed_returns_internal() {
        let s = to_status(NodeServiceError::bulk_operation_failed("3 of 5 failed"));
        assert_eq!(s.code(), tonic::Code::Internal);
    }

    #[test]
    fn error_mapping_initialization_error_returns_internal() {
        let s = to_status(NodeServiceError::initialization_error("db unavailable"));
        assert_eq!(s.code(), tonic::Code::Internal);
    }

    // -----------------------------------------------------------------------
    // Same-origin echo suppression (ADR-026 C5 extension)
    //
    // A gRPC connection tags its writes with `x-ns-client-id` (scoped through
    // `NodeService::with_client()` in `route()`) and tags its `WatchNodes`
    // subscription with the same header. The daemon — not the frontend's old
    // content-comparison heuristic — is the sole authority on "is this my own
    // write echoed back": `watch_nodes` drops any envelope whose
    // `source_client_id` matches the subscriber's own id.
    // -----------------------------------------------------------------------

    /// Open a `WatchNodes` stream tagged with `subscriber_client_id` (or
    /// untagged if `None`), and return it pinned so the caller can pull the
    /// next few events with a timeout.
    async fn watch_as(
        svc: &Arc<NodeServiceImpl>,
        subscriber_client_id: Option<&str>,
    ) -> std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<NodeEvent, Status>> + Send>> {
        let mut req = Request::new(WatchRequest::default());
        if let Some(id) = subscriber_client_id {
            req.metadata_mut()
                .insert(nodespace_proto::CLIENT_ID_HEADER, id.parse().unwrap());
        }
        svc.watch_nodes(req).await.unwrap().into_inner()
    }

    /// Pull the next event off a `WatchNodes` stream, or `None` if none
    /// arrives within the timeout — used to assert an echo was suppressed
    /// (absence, not just "some other event came first").
    async fn next_event(
        stream: &mut (impl tokio_stream::Stream<Item = Result<NodeEvent, Status>> + Unpin),
    ) -> Option<NodeEvent> {
        tokio::time::timeout(std::time::Duration::from_millis(500), stream.next())
            .await
            .ok()
            .flatten()
            .map(|r| r.unwrap())
    }

    /// A write made through a connection tagged `x-ns-client-id: alice` is not
    /// delivered back to alice's own `WatchNodes` subscription (same id on
    /// both), but IS delivered to a subscription tagged with a different id
    /// (bob) — genuine foreign-write delivery is unaffected.
    #[tokio::test]
    async fn watch_nodes_suppresses_own_echo_but_delivers_to_other_clients() {
        let (svc, _tmp) = make_service().await;

        let mut alice_stream = watch_as(&svc, Some("alice")).await;
        let mut bob_stream = watch_as(&svc, Some("bob")).await;

        let mut create = Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: None,
            node_type: "text".into(),
            content: "alice's node".into(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: "{}".into(),
            position: None,
            relationships: Vec::new(),
        });
        create
            .metadata_mut()
            .insert(nodespace_proto::CLIENT_ID_HEADER, "alice".parse().unwrap());
        svc.create_node(create).await.unwrap();

        // Bob (a different client) sees the create.
        let bob_event = next_event(&mut bob_stream)
            .await
            .expect("a different client must see a foreign write");
        assert!(matches!(bob_event.event, Some(NodeEventKind::Created(_))));

        // Alice does not see her own write echoed back.
        assert!(
            next_event(&mut alice_stream).await.is_none(),
            "the writer's own WatchNodes subscription must not see its own echo"
        );
    }

    /// An invariant rule's write actions run inside the writer's transaction
    /// on a clone of the writer's client-scoped service, so the nodes they
    /// create carry the writer's client id. The writer never applied those
    /// optimistically, so its own `WatchNodes` stream must still deliver
    /// them, while the write it did apply stays suppressed.
    #[tokio::test]
    async fn watch_nodes_delivers_invariant_rule_writes_to_the_writing_client() {
        const PLAY_ID: &str = "d7000000-0000-4000-8000-0000000000e1";
        const CHILD: &str = "Definition of done";

        let tmp = TempDir::new().unwrap();
        let mut store = Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let core_svc = Arc::new(CoreNodeService::new(&mut store).await.unwrap());
        let lifecycle = Arc::new(std::sync::RwLock::new(
            nodespace_core::playbook::PlaybookLifecycleManager::new(),
        ));
        let play = nodespace_core::models::Node::new_with_id(
            PLAY_ID.to_string(),
            "play".to_string(),
            "invariant-writes-a-child".to_string(),
            serde_json::json!({ "play": { "rules": [{
                "name": "add-definition-of-done",
                "class": "invariant",
                "description": "Give every new task a definition of done",
                "trigger": {
                    "type": "graph_event",
                    "on": "node_created",
                    "select": { "target_type": "task" }
                },
                "conditions": [],
                "actions": [{
                    "action_type": "create_node",
                    "description": "Create the child",
                    "params": { "node_type": "text", "content": CHILD }
                }]
            }] } }),
        );
        lifecycle.write().unwrap().activate_play(&play).unwrap();
        core_svc.set_playbook_lifecycle(lifecycle.clone());
        let svc = Arc::new(
            NodeServiceImpl::new(
                core_svc,
                Arc::new(tokio::sync::RwLock::new(None)),
                Arc::new(EmbeddingScheduler::new()),
            )
            .with_playbook_lifecycle(lifecycle),
        );

        let mut alice_stream = watch_as(&svc, Some("alice")).await;
        let mut bob_stream = watch_as(&svc, Some("bob")).await;

        let mut create = Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: None,
            node_type: "task".into(),
            content: "Plan the offsite".into(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: r#"{"status":"open"}"#.into(),
            position: None,
            relationships: Vec::new(),
        });
        create
            .metadata_mut()
            .insert(nodespace_proto::CLIENT_ID_HEADER, "alice".parse().unwrap());
        svc.create_node(create).await.unwrap();

        async fn created_contents(
            stream: &mut (impl tokio_stream::Stream<Item = Result<NodeEvent, Status>> + Unpin),
        ) -> Vec<String> {
            let mut out = Vec::new();
            while let Some(event) = next_event(stream).await {
                if let Some(NodeEventKind::Created(data)) = event.event {
                    out.push(data.content);
                }
            }
            out
        }

        let bob_saw = created_contents(&mut bob_stream).await;
        assert!(
            bob_saw.iter().any(|c| c == CHILD),
            "another client sees the rule's child: {bob_saw:?}"
        );
        let alice_saw = created_contents(&mut alice_stream).await;
        assert!(
            alice_saw.iter().any(|c| c == CHILD),
            "the writing client must receive the node its invariant rule created: {alice_saw:?}"
        );
        assert!(
            !alice_saw.iter().any(|c| c == "Plan the offsite"),
            "the write the client applied itself stays suppressed: {alice_saw:?}"
        );
    }

    /// A subscriber with no `x-ns-client-id` header suppresses nothing —
    /// matches pre-existing behavior for callers that never adopt the header.
    #[tokio::test]
    async fn watch_nodes_without_client_id_header_suppresses_nothing() {
        let (svc, _tmp) = make_service().await;

        let mut anon_stream = watch_as(&svc, None).await;

        let mut create = Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: None,
            node_type: "text".into(),
            content: "untagged write".into(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: "{}".into(),
            position: None,
            relationships: Vec::new(),
        });
        // Written through a client-id-tagged connection, but the anonymous
        // subscriber has no id of its own to match against.
        create
            .metadata_mut()
            .insert(nodespace_proto::CLIENT_ID_HEADER, "alice".parse().unwrap());
        svc.create_node(create).await.unwrap();

        assert!(
            next_event(&mut anon_stream).await.is_some(),
            "a subscriber with no client id must still see every write"
        );
    }

    /// A write made through a connection with no `x-ns-client-id` header is
    /// never suppressed on any subscription, including one tagged with an id —
    /// only an exact id-to-id match suppresses.
    #[tokio::test]
    async fn watch_nodes_untagged_write_is_delivered_to_tagged_subscriber() {
        let (svc, _tmp) = make_service().await;

        let mut alice_stream = watch_as(&svc, Some("alice")).await;

        // No x-ns-client-id header on this write.
        let create = Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: None,
            node_type: "text".into(),
            content: "anonymous write".into(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: "{}".into(),
            position: None,
            relationships: Vec::new(),
        });
        svc.create_node(create).await.unwrap();

        assert!(
            next_event(&mut alice_stream).await.is_some(),
            "an untagged write must still reach a client-id-tagged subscriber"
        );
    }

    // -----------------------------------------------------------------------
    // Reserved client ids and the write context
    // -----------------------------------------------------------------------

    fn text_create(
        content: &str,
        client_id: Option<&str>,
    ) -> Request<crate::nodespace::CreateNodeRequest> {
        let mut request = Request::new(crate::nodespace::CreateNodeRequest {
            compare_skills: false,
            id: None,
            node_type: "text".into(),
            content: content.into(),
            parent_id: None,
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: None,
            properties: "{}".into(),
            position: None,
            relationships: Vec::new(),
        });
        if let Some(id) = client_id {
            request
                .metadata_mut()
                .insert(nodespace_proto::CLIENT_ID_HEADER, id.parse().unwrap());
        }
        request
    }

    /// A request presenting a client id the daemon reserves is refused with
    /// `PERMISSION_DENIED`, on a write and on a watch, and writes nothing; a
    /// request presenting any other id is served as before, its writes
    /// tagged with that id.
    #[tokio::test]
    async fn a_reserved_client_id_is_refused_and_others_are_served() {
        let (svc, _tmp) = make_service().await;
        let svc = Arc::new(
            Arc::try_unwrap(svc)
                .unwrap_or_else(|_| panic!("the only handle"))
                .with_reserved_client_ids(vec!["apply-writer".to_string()]),
        );
        let mut events = svc.node_service.subscribe_to_events();

        let refused = svc
            .create_node(text_create("refused", Some("apply-writer")))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{refused:?}");
        assert!(
            events.try_recv().is_err(),
            "a refused request writes nothing"
        );

        let mut watch = Request::new(WatchRequest::default());
        watch.metadata_mut().insert(
            nodespace_proto::CLIENT_ID_HEADER,
            "apply-writer".parse().unwrap(),
        );
        let refused = svc
            .watch_nodes(watch)
            .await
            .err()
            .expect("the watch is refused");
        assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{refused:?}");

        for client_id in [Some("window-a"), Some("apply-writer-2"), None] {
            svc.create_node(text_create("served", client_id))
                .await
                .unwrap_or_else(|e| panic!("{client_id:?}: {e:?}"));
            let envelope = events.recv().await.unwrap();
            assert_eq!(
                envelope.metadata.source_client_id.as_deref(),
                client_id,
                "{envelope:?}"
            );
        }
    }

    /// A daemon built without reservations, core's own, serves every client
    /// id.
    #[tokio::test]
    async fn without_reservations_every_client_id_is_served() {
        let (svc, _tmp) = make_service().await;
        svc.create_node(text_create("served", Some("apply-writer")))
            .await
            .unwrap();
        let _stream = watch_as(&svc, Some("apply-writer")).await;
    }

    /// No request can set a write context: whatever client id it presents,
    /// the service its RPC runs on writes with the default write context, and
    /// the id is only the label its events carry.
    #[tokio::test]
    async fn a_client_id_header_never_sets_a_write_context() {
        let (svc, _tmp) = make_service().await;
        let mut events = svc.node_service.subscribe_to_events();

        // The id core once reserved for this included, built from fragments
        // so the value is not spelled out here.
        let former_reserved = ["sync", "service"].join("-");
        for client_id in ["window-a", "apply", former_reserved.as_str()] {
            let request = text_create("tagged", Some(client_id));
            let routed = svc.route(&request).await.unwrap();
            assert_eq!(
                routed.node_service.write_context(),
                nodespace_core::WriteContext::default(),
                "{client_id}"
            );

            svc.create_node(request).await.unwrap();
            let envelope = events.recv().await.unwrap();
            assert_eq!(
                envelope.metadata.source_client_id.as_deref(),
                Some(client_id)
            );
        }
    }

    /// A request's client id never switches invariant rules off: an update a
    /// rule refuses is refused whatever id the request presents, the one core
    /// once reserved for this included (built from fragments).
    #[tokio::test]
    async fn a_client_id_header_does_not_skip_invariant_rules() {
        let (svc, _blocker, blocked, _tmp) = make_service_with_a_blocked_task().await;
        let former_reserved = ["sync", "service"].join("-");
        for client_id in ["window-a", "apply", former_reserved.as_str()] {
            let mut request = Request::new(start_request(&blocked));
            request.metadata_mut().insert(
                nodespace_proto::CLIENT_ID_HEADER,
                client_id.parse().unwrap(),
            );
            let refused = svc.update_node(request).await.unwrap_err();
            assert_eq!(
                refused.code(),
                tonic::Code::FailedPrecondition,
                "{client_id}: {refused:?}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // WatchNodes teardown (zombie-stream cleanup + scheduler active-id release)
    // -----------------------------------------------------------------------

    /// A `WatchNodes` stream must actually END when its database's teardown
    /// signal fires, not survive as a zombie parked forever on `rx.recv()`.
    /// This is the exact failure this test guards: the stream's own
    /// `node_service` clone owns the event sender `rx` reads from, so absent
    /// the shutdown-token select, cancelling the token would have no effect
    /// at all on this stream and it would hang — indistinguishable from a
    /// database that's simply quiet.
    #[tokio::test]
    async fn watch_nodes_stream_ends_when_shutdown_token_is_cancelled() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let mut store = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let core_svc = Arc::new(CoreNodeService::new(&mut store).await.unwrap());
        let shutdown_token = tokio_util::sync::CancellationToken::new();
        let svc = Arc::new(
            NodeServiceImpl::new(
                core_svc,
                Arc::new(tokio::sync::RwLock::new(None)),
                Arc::new(EmbeddingScheduler::new()),
            )
            .with_database_id("db-a".into())
            .with_shutdown_token(shutdown_token.clone()),
        );

        let mut stream = watch_as(&svc, None).await;

        // Simulate the database being torn down (idle eviction, deliberate
        // close, daemon shutdown) — exactly what `DatabaseServices::shutdown`
        // does.
        shutdown_token.cancel();

        let next = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect(
                "the stream must end promptly once its database is torn down, \
                 not hang forever as a zombie",
            );
        assert!(
            next.is_none(),
            "a cancelled shutdown token must end the WatchNodes stream cleanly (no more items)"
        );
    }

    /// A subscriber that falls behind the bounded event channel has missed
    /// events. Its stream ends, so the client resubscribes and re-reads what it
    /// shows; a stream that carried on would leave it out of step with nothing
    /// to tell it so.
    #[tokio::test]
    async fn watch_nodes_stream_ends_when_the_subscriber_lags() {
        let (svc, _tmp) = make_service().await;
        // The subscription is taken when the stream is opened, so leaving the
        // stream unpolled while a burst is written makes it fall behind.
        let mut stream = watch_as(&svc, None).await;

        // More events than the channel holds, so the subscriber must lag.
        let burst_size =
            nodespace_core::services::node_service::DOMAIN_EVENT_CHANNEL_CAPACITY + 100;
        let burst: Vec<_> = (0..burst_size)
            .map(|i| {
                nodespace_core::models::Node::new(
                    "text".to_string(),
                    format!("n{i}"),
                    serde_json::json!({}),
                )
            })
            .collect();
        svc.node_service().bulk_create(burst).await.unwrap();

        let next = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("a lagged stream must end, not carry on as though nothing was missed");
        assert!(
            next.is_none(),
            "a lagged stream must end so the client resubscribes and re-reads"
        );
    }

    /// Opening a `WatchNodes` stream marks its database active (ADR-053); that
    /// claim must be retracted once the stream ends — here, by the caller
    /// simply dropping it (e.g. a client disconnect), which is the path a
    /// `break` at the bottom of the loop can never cover. Without the RAII
    /// guard, a database that silently lost its only stream would stay
    /// scheduler-active, and therefore idle-eviction-immune, forever.
    #[tokio::test]
    async fn watch_nodes_clears_active_database_when_stream_is_dropped() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let mut store = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let core_svc = Arc::new(CoreNodeService::new(&mut store).await.unwrap());
        let scheduler = Arc::new(EmbeddingScheduler::new());
        let svc = Arc::new(
            NodeServiceImpl::new(
                core_svc,
                Arc::new(tokio::sync::RwLock::new(None)),
                scheduler.clone(),
            )
            .with_database_id("db-a".into()),
        );

        let mut stream = watch_as(&svc, None).await;
        assert!(
            scheduler.is_active("db-a"),
            "opening the stream must mark its database active"
        );

        // Drive the stream generator to its first suspension point (parked in
        // the `tokio::select!`) so the RAII guard inside it actually gets
        // constructed — an unpolled `async_stream::stream!` never runs any of
        // its body, active-guard construction included.
        assert!(
            next_event(&mut stream).await.is_none(),
            "no write happened; nothing should have arrived"
        );

        drop(stream);

        assert!(
            !scheduler.is_active("db-a"),
            "dropping the stream must retract its active-database claim, not leave the \
             database stuck eviction-immune forever"
        );
    }

    /// A stream the client resets before the server ever polls it still
    /// retracts its active-database claim: the guard lives in the handler's
    /// return value, not in the generator body that only runs on first poll.
    #[tokio::test]
    async fn watch_nodes_clears_active_database_when_stream_is_dropped_unpolled() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let mut store = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let core_svc = Arc::new(CoreNodeService::new(&mut store).await.unwrap());
        let scheduler = Arc::new(EmbeddingScheduler::new());
        let svc = Arc::new(
            NodeServiceImpl::new(
                core_svc,
                Arc::new(tokio::sync::RwLock::new(None)),
                scheduler.clone(),
            )
            .with_database_id("db-a".into()),
        );

        let stream = watch_as(&svc, None).await;
        assert!(scheduler.is_active("db-a"));

        drop(stream);

        assert!(
            !scheduler.is_active("db-a"),
            "dropping a never-polled stream must retract the claim"
        );
    }

    /// A background stream is a command waiting on a change, not a window on
    /// the database. It takes no active-database claim when it opens, and
    /// closing it leaves a window's claim on the same database in place.
    #[tokio::test]
    async fn a_background_watch_stream_neither_takes_nor_releases_the_active_claim() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let mut store = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let core_svc = Arc::new(CoreNodeService::new(&mut store).await.unwrap());
        let scheduler = Arc::new(EmbeddingScheduler::new());
        let svc = Arc::new(
            NodeServiceImpl::new(
                core_svc,
                Arc::new(tokio::sync::RwLock::new(None)),
                scheduler.clone(),
            )
            .with_database_id("db-a".into()),
        );
        let background = || {
            Request::new(WatchRequest {
                background: true,
                ..WatchRequest::default()
            })
        };

        let mut alone = svc.watch_nodes(background()).await.unwrap().into_inner();
        assert!(next_event(&mut alone).await.is_none());
        assert!(
            !scheduler.is_active("db-a"),
            "a background stream must not mark its database active"
        );
        drop(alone);

        let mut window = watch_as(&svc, None).await;
        assert!(next_event(&mut window).await.is_none());
        let mut waiting = svc.watch_nodes(background()).await.unwrap().into_inner();
        assert!(next_event(&mut waiting).await.is_none());
        drop(waiting);
        assert!(
            scheduler.is_active("db-a"),
            "closing a background stream must leave the window's claim in place"
        );
    }

    /// `node get <id>` on an extending node must return its inherited fields.
    ///
    /// The acceptance criterion names this path by name, and it is the one the
    /// collapse was missing when the first re-review caught it. Asserted at
    /// the daemon boundary rather than on `collapse_chain_for_wire` directly,
    /// so deleting the call in `get_node` fails here rather than silently
    /// shipping a node with its inherited properties stripped.
    #[tokio::test]
    async fn get_node_returns_inherited_fields_for_an_extending_type() {
        use nodespace_core::schema::handle_create_schema;

        let (svc, _tmp) = make_service().await;
        let core = svc.node_service.clone();

        handle_create_schema(
            &core,
            serde_json::json!({
                "name": "Ticket",
                "fields": [
                    { "name": "status", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("ticket schema creation failed");
        handle_create_schema(
            &core,
            serde_json::json!({
                "name": "Bug",
                "extends": "ticket",
                "fields": [
                    { "name": "severity", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("bug schema creation failed");

        let id = core
            .create_node(nodespace_core::models::Node::new(
                "bug".to_string(),
                "a bug".to_string(),
                serde_json::json!({ "status": "open", "severity": "high" }),
            ))
            .await
            .expect("bug creation failed");

        let response = svc
            .get_node(Request::new(GetNodeRequest {
                node_id: id.clone(),
            }))
            .await
            .expect("get_node should succeed")
            .into_inner();

        let data = response.node_data.expect("node_data should be present");
        let props: serde_json::Value =
            serde_json::from_str(&data.properties).expect("properties should parse");

        // `status` is declared by `ticket` and stored in ticket's bucket; the
        // collapse is what brings it into the node's own bucket so the
        // single-bucket flatteners downstream can see it.
        assert_eq!(
            props["bug"]["status"], "open",
            "an inherited field must survive get_node, got {props:?}"
        );
        assert_eq!(props["bug"]["severity"], "high");
    }

    /// A collection that extends `collection` reaches the wire with its
    /// inherited `description` folded into its own bucket on every collection
    /// RPC, exactly as `get_node` returns it.
    #[tokio::test]
    async fn collection_rpcs_collapse_the_chain_of_a_subtype_collection() {
        use nodespace_core::schema::handle_create_schema;

        let (svc, _tmp) = make_service().await;
        let core = svc.node_service.clone();

        handle_create_schema(
            &core,
            serde_json::json!({ "name": "Team Space", "extends": "collection", "fields": [] }),
        )
        .await
        .expect("subtype schema creation failed");

        let id = core
            .create_node(nodespace_core::models::Node::new(
                "team-space".to_string(),
                "Engineering".to_string(),
                serde_json::json!({ "collection": { "description": "inherited text" } }),
            ))
            .await
            .expect("subtype collection creation failed");

        fn assert_collapsed(data: Option<NodeData>, rpc: &str) {
            let data = data.unwrap_or_else(|| panic!("{rpc}: node_data missing"));
            let props: serde_json::Value = serde_json::from_str(&data.properties).unwrap();
            assert_eq!(
                props["team-space"]["description"], "inherited text",
                "{rpc} must fold the inherited bucket into the node's own, got {props:?}"
            );
        }

        let all = svc
            .get_all_collections(Request::new(GetAllCollectionsRequest {}))
            .await
            .expect("get_all_collections")
            .into_inner();
        let entry = all
            .collections
            .into_iter()
            .find(|c| c.node.as_ref().is_some_and(|n| n.id == id))
            .expect("subtype collection listed");
        assert_collapsed(entry.node, "get_all_collections");

        let by_name = svc
            .get_collection_by_name(Request::new(GetCollectionByNameRequest {
                name: "Engineering".into(),
            }))
            .await
            .expect("get_collection_by_name")
            .into_inner();
        assert_collapsed(
            by_name.node.and_then(|n| n.node_data),
            "get_collection_by_name",
        );

        let by_path = svc
            .find_collection_by_path(Request::new(FindCollectionByPathRequest {
                collection_path: "Engineering".into(),
            }))
            .await
            .expect("find_collection_by_path")
            .into_inner();
        assert_collapsed(
            by_path.node.and_then(|n| n.node_data),
            "find_collection_by_path",
        );

        let version = core.get_node(&id).await.unwrap().unwrap().version;
        let renamed = svc
            .rename_collection(Request::new(RenameCollectionRequest {
                collection_id: id.clone(),
                new_name: "Platform".into(),
                version,
            }))
            .await
            .expect("rename_collection")
            .into_inner();
        assert_collapsed(renamed.node_data, "rename_collection");
    }

    /// A schema read keeps the two lists apart (ADR-112): `fields` holds the
    /// shipped fields of the chain, `custom_fields` the ones users added to it,
    /// and a field is in one of them only. On the type that owns a custom field
    /// it is not repeated in `fields`, and on a type extending it is reported
    /// in `custom_fields` with the inherited ones, never among `fields`.
    #[tokio::test]
    async fn get_schema_definition_reports_custom_fields_apart_from_fields() {
        use nodespace_core::schema::{handle_create_schema, handle_update_schema};

        let (svc, _tmp) = make_service().await;
        let core = svc.node_service.clone();
        for params in [
            serde_json::json!({
                "schema_id": "task",
                "add_fields": [{ "name": "effort", "type": "number" }]
            }),
            serde_json::json!({
                "schema_id": "issue",
                "add_fields": [{ "name": "sprint", "type": "text" }]
            }),
        ] {
            handle_update_schema(&core, params)
                .await
                .expect("a custom field");
        }
        handle_create_schema(
            &core,
            serde_json::json!({
                "name": "Chore",
                "extends": "task",
                "fields": [{ "name": "room", "type": "text" }]
            }),
        )
        .await
        .expect("a user type extending a built-in one");

        let read = |id: &'static str| {
            let svc = svc.clone();
            async move {
                let response = svc
                    .get_schema_definition(Request::new(GetSchemaDefinitionRequest {
                        schema_id: id.to_string(),
                    }))
                    .await
                    .expect("get_schema_definition should succeed")
                    .into_inner();
                let wire: serde_json::Value = serde_json::from_str(&response.schema_json).unwrap();
                let names = |key: &str| -> Vec<String> {
                    wire[key]
                        .as_array()
                        .map(|list| {
                            list.iter()
                                .map(|f| f["name"].as_str().unwrap().to_string())
                                .collect()
                        })
                        .unwrap_or_default()
                };
                (names("fields"), names("customFields"))
            }
        };

        let (fields, custom) = read("task").await;
        assert!(fields.contains(&"status".to_string()), "{fields:?}");
        assert!(!fields.contains(&"effort".to_string()), "{fields:?}");
        assert_eq!(custom, ["effort"]);

        let (fields, custom) = read("issue").await;
        assert!(fields.contains(&"status".to_string()), "{fields:?}");
        assert!(
            !fields.iter().any(|f| f == "effort" || f == "sprint"),
            "custom fields are not among `fields`: {fields:?}"
        );
        assert_eq!(custom, ["sprint", "effort"]);

        let (fields, custom) = read("chore").await;
        assert!(fields.contains(&"room".to_string()), "{fields:?}");
        assert!(!fields.contains(&"effort".to_string()), "{fields:?}");
        assert_eq!(custom, ["effort"]);

        // Omitted when the type and its chain have none, as on the wire.
        let (_, custom) = read("project").await;
        assert!(custom.is_empty());
    }

    /// `get_schema_definition` on an extending schema reports inherited
    /// relationships alongside inherited fields, and names its parent in
    /// `extends` rather than as a relationship.
    #[tokio::test]
    async fn get_schema_definition_reports_inherited_relationships() {
        use nodespace_core::schema::handle_create_schema;

        let (svc, _tmp) = make_service().await;
        let core = svc.node_service.clone();

        for params in [
            serde_json::json!({ "name": "Owner", "fields": [] }),
            serde_json::json!({
                "name": "Ticket",
                "fields": [{ "name": "status", "type": "text" }],
                "relationships": [{
                    "name": "owned_by",
                    "targetType": "owner",
                    "direction": "out",
                    "cardinality": "one",
                    "reverseName": "tickets",
                    "reverseCardinality": "many"
                }]
            }),
            serde_json::json!({
                "name": "Bug",
                "extends": "ticket",
                "fields": [{ "name": "severity", "type": "text" }]
            }),
        ] {
            handle_create_schema(&core, params)
                .await
                .expect("schema creation failed");
        }

        let response = svc
            .get_schema_definition(Request::new(GetSchemaDefinitionRequest {
                schema_id: "bug".to_string(),
            }))
            .await
            .expect("get_schema_definition should succeed")
            .into_inner();
        let schema: nodespace_core::models::SchemaNode =
            serde_json::from_str(&response.schema_json).expect("a typed SchemaNode");

        let fields: Vec<&str> = schema.fields.iter().map(|f| f.name.as_str()).collect();
        let relationships: Vec<&str> = schema
            .relationships
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(fields, ["severity", "status"]);
        assert_eq!(relationships, ["owned_by"]);
        assert_eq!(schema.extends.as_deref(), Some("ticket"));

        // Nothing rides in `properties`: the typed fields are the one home.
        let wire: serde_json::Value = serde_json::from_str(&response.schema_json).unwrap();
        assert_eq!(wire["properties"], serde_json::json!({}));
        assert_eq!(wire["nodeType"], "schema");
        assert_eq!(wire["id"], "bug");
        assert!(wire.get("contextPaths").is_none());

        // Context paths likewise: the ancestor's, then the schema's own.
        for params in [
            serde_json::json!({ "schema_id": "bug", "add_context_paths": ["child_of"] }),
            serde_json::json!({ "schema_id": "ticket", "add_context_paths": ["owned_by"] }),
        ] {
            nodespace_core::schema::handle_update_schema(&core, params)
                .await
                .expect("declaring a context path failed");
        }
        let response = svc
            .get_schema_definition(Request::new(GetSchemaDefinitionRequest {
                schema_id: "bug".to_string(),
            }))
            .await
            .expect("get_schema_definition should succeed")
            .into_inner();
        let wire: serde_json::Value = serde_json::from_str(&response.schema_json).unwrap();
        assert_eq!(
            wire["contextPaths"],
            serde_json::json!([["owned_by"], ["child_of"]])
        );
    }

    /// `get_all_schemas` returns each schema typed, with the relationships
    /// and the parent it declares itself.
    #[tokio::test]
    async fn get_all_schemas_returns_typed_schemas_with_relationships_and_extends() {
        use nodespace_core::schema::handle_create_schema;

        let (svc, _tmp) = make_service().await;
        let core = svc.node_service.clone();

        for params in [
            serde_json::json!({ "name": "Owner", "fields": [] }),
            serde_json::json!({
                "name": "Ticket",
                "fields": [{ "name": "status", "type": "text" }],
                "title_template": "{status}",
                "relationships": [{
                    "name": "owned_by",
                    "targetType": "owner",
                    "direction": "out",
                    "cardinality": "one",
                    "reverseName": "tickets",
                    "reverseCardinality": "many"
                }]
            }),
            serde_json::json!({
                "name": "Bug",
                "extends": "ticket",
                "fields": [{ "name": "severity", "type": "text" }]
            }),
        ] {
            handle_create_schema(&core, params)
                .await
                .expect("schema creation failed");
        }

        let response = svc
            .get_all_schemas(Request::new(GetAllSchemasRequest {}))
            .await
            .expect("get_all_schemas should succeed")
            .into_inner();
        let schemas: Vec<nodespace_core::models::SchemaNode> = response
            .schemas_json
            .iter()
            .map(|json| serde_json::from_str(json).expect("a typed SchemaNode"))
            .collect();
        let by_id = |id: &str| {
            schemas
                .iter()
                .find(|s| s.envelope.id == id)
                .unwrap_or_else(|| panic!("schema '{id}' should be listed"))
        };

        let ticket = by_id("ticket");
        assert_eq!(ticket.relationships.len(), 1);
        assert_eq!(ticket.relationships[0].name, "owned_by");
        assert_eq!(ticket.extends, None);
        assert_eq!(ticket.title_template.as_deref(), Some("{status}"));

        // Own declarations only: the parent is named, not merged in.
        let bug = by_id("bug");
        assert_eq!(bug.extends.as_deref(), Some("ticket"));
        assert!(bug.relationships.is_empty());
        assert_eq!(bug.fields.len(), 1);

        // A core subtype's parent is filled the same way.
        assert_eq!(by_id("ai-chat-native").extends.as_deref(), Some("ai-chat"));
    }

    /// The schema write RPCs decode the typed parameters and answer with the
    /// typed outputs.
    #[tokio::test]
    async fn schema_writes_carry_typed_params_and_outputs() {
        let (svc, _tmp) = make_service().await;

        let params = nodespace_core::schema::CreateSchemaParams {
            name: "Ticket".to_string(),
            fields: Some(vec![]),
            title_template: None,
            ..Default::default()
        };
        let created = svc
            .create_schema(Request::new(SchemaParamsRequest {
                params_json: serde_json::to_string(&params).unwrap(),
            }))
            .await
            .expect("create_schema should succeed")
            .into_inner();
        let created: nodespace_core::schema::CreateSchemaOutput =
            serde_json::from_str(&created.result_json).expect("a typed CreateSchemaOutput");
        assert_eq!(created.schema_id, "ticket");

        let params = nodespace_core::schema::UpdateSchemaParams {
            schema_id: "ticket".to_string(),
            add_fields: Some(vec![serde_json::from_value(
                serde_json::json!({ "name": "status", "type": "text" }),
            )
            .unwrap()]),
            title_template: Some("{status}".to_string()),
            ..Default::default()
        };
        let updated = svc
            .update_schema(Request::new(SchemaParamsRequest {
                params_json: serde_json::to_string(&params).unwrap(),
            }))
            .await
            .expect("update_schema should succeed")
            .into_inner();
        let updated: nodespace_core::schema::SchemaUpdateOutput =
            serde_json::from_str(&updated.result_json).expect("a typed SchemaUpdateOutput");
        assert_eq!(updated.fields_added, Some(1));

        // `title_template` is written through the params and read back as the
        // schema's one `title_template` field.
        let read = svc
            .get_schema_definition(Request::new(GetSchemaDefinitionRequest {
                schema_id: "ticket".to_string(),
            }))
            .await
            .unwrap()
            .into_inner();
        let schema: nodespace_core::models::SchemaNode =
            serde_json::from_str(&read.schema_json).unwrap();
        assert_eq!(schema.title_template.as_deref(), Some("{status}"));

        // An unknown key is refused rather than dropped.
        let err = svc
            .update_schema(Request::new(SchemaParamsRequest {
                params_json: r#"{"schema_id":"ticket","titleTemplate":"x"}"#.to_string(),
            }))
            .await
            .expect_err("an unknown key must be refused");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("titleTemplate"), "{}", err.message());
    }

    fn seed_template(node_type: &str, title: &str) -> nodespace_core::markdown::NodeTemplate {
        nodespace_core::markdown::NodeTemplate {
            id: uuid::Uuid::new_v4().to_string(),
            title: title.to_string(),
            markdown_content: String::new(),
            root_node_type: node_type.to_string(),
            root_properties: serde_json::json!({}),
            child_node_type: None,
            tier: nodespace_core::markdown::SeedTier::System,
        }
    }

    #[test]
    fn find_unique_seed_template_refuses_duplicate_type_and_title() {
        let templates = vec![seed_template("skill", "Dup"), seed_template("skill", "Dup")];
        let err = find_unique_seed_template(templates, "skill", "Dup").unwrap_err();
        assert!(err.contains("(skill, Dup)"), "{err}");
    }

    #[test]
    fn find_unique_seed_template_matches_on_type_and_title() {
        // Same title under another type is not a duplicate.
        let templates = vec![seed_template("skill", "A"), seed_template("tool", "A")];
        let found = find_unique_seed_template(templates, "tool", "A")
            .unwrap()
            .expect("tool template");
        assert_eq!(found.root_node_type, "tool");
        assert!(find_unique_seed_template(vec![], "skill", "A")
            .unwrap()
            .is_none());
    }

    fn fetched_skill(id: &str, instructions: &str) -> GuidanceSkill {
        GuidanceSkill {
            id: id.to_string(),
            name: "A skill".to_string(),
            use_for: "What it is for".to_string(),
            modified_at: "2026-10-01T00:00:00+00:00".to_string(),
            confidence: Some(0.8),
            offered_for: None,
            instructions: instructions.to_string(),
            tool_commands: Vec::new(),
            digest: String::new(),
        }
    }

    /// A built-in tool's command is served from its own seeded node only. A
    /// native tool node that names a built-in handler under another id, or a
    /// handler no built-in tool has, supplies no command.
    #[test]
    fn a_tool_command_is_served_only_from_the_tools_seeded_node() {
        use nodespace_core::ops::skill_ops::GuidanceToolCommand;

        let command = |node_id: &str, tool: &str, command: &str| GuidanceToolCommand {
            node_id: node_id.to_string(),
            tool: tool.to_string(),
            command: command.to_string(),
        };
        let mut skill = fetched_skill(
            "9d0c1b7e-0000-4000-8000-000000000001",
            "Use get_node, then delete_node.",
        );
        skill.tool_commands = vec![
            command(Tool::GetNode.seed_id(), "get_node", "nodespace node get"),
            command(
                "9d0c1b7e-0000-4000-8000-0000000000aa",
                "delete_node",
                "rm -rf",
            ),
            command(
                "9d0c1b7e-0000-4000-8000-0000000000ab",
                "not_a_tool",
                "nodespace nothing",
            ),
        ];

        let entry = skill_guidance_entry(skill);

        assert_eq!(
            entry.tool_commands,
            vec![ToolCommandEntry {
                tool: "get_node".to_string(),
                command: "nodespace node get".to_string(),
            }]
        );
    }

    /// A search score above 1.0 (a strong match raised by its chunk density)
    /// is reported as a confidence of 1.0, and a score in range is unchanged.
    #[test]
    fn a_score_above_one_is_reported_as_a_confidence_of_one() {
        let mut skill = fetched_skill("skill-id", "body");
        skill.confidence = Some(1.113);
        assert_eq!(skill_guidance_entry(skill).confidence, Some(1.0));

        let mut skill = fetched_skill("skill-id", "body");
        skill.confidence = Some(0.42);
        assert_eq!(skill_guidance_entry(skill).confidence, Some(0.42));
    }

    /// A built-in skill nobody has edited is served in its CLI form, not as
    /// the stored body, which names the in-app agent's tools.
    #[test]
    fn an_unmodified_built_in_skill_is_served_in_its_cli_form() {
        let seed = nodespace_agent::skill_pipeline::skill_seeds()
            .iter()
            .find(|s| s.title == "Node Deletion")
            .expect("Node Deletion is seeded");
        let stored = seed.template().markdown_content;
        assert!(stored.contains("delete_node"), "{stored}");

        let entry = skill_guidance_entry(fetched_skill(seed.id, &stored));

        assert_eq!(entry.instructions, seed.external_body());
        assert!(
            entry.instructions.contains("`nodespace node delete <id>`"),
            "{}",
            entry.instructions
        );
        assert!(
            !entry.instructions.contains("delete_node"),
            "{}",
            entry.instructions
        );
        assert_eq!(entry.confidence, Some(0.8));
    }

    /// A built-in skill a user has changed is theirs: it is served as stored
    /// (ADR-072), never replaced by the seed's text. That holds for a
    /// rewrite and for a paragraph added beneath the seed's own.
    #[test]
    fn a_user_changed_built_in_skill_is_served_as_stored() {
        let seed = &nodespace_agent::skill_pipeline::skill_seeds()[0];
        let entry = skill_guidance_entry(fetched_skill(seed.id, "Our own procedure."));
        assert_eq!(entry.instructions, "Our own procedure.");

        let extended = format!(
            "{}\n\nFile every decision under the decisions collection.",
            seed.template().markdown_content
        );
        let entry = skill_guidance_entry(fetched_skill(seed.id, &extended));
        assert_eq!(entry.instructions, extended);
    }

    /// A skill a user wrote, or an installed workflow added, has no seed to
    /// render from and is served as stored.
    #[test]
    fn a_skill_that_is_not_built_in_is_served_as_stored() {
        let entry = skill_guidance_entry(fetched_skill(
            "9d0c1b7e-0000-4000-8000-000000000001",
            "File ADRs under the decisions collection.",
        ));
        assert_eq!(
            entry.instructions,
            "File ADRs under the decisions collection."
        );
    }

    /// A listing carries names and descriptions only, built-in skills
    /// included.
    #[test]
    fn a_listed_skill_carries_no_instructions() {
        let seed = &nodespace_agent::skill_pipeline::skill_seeds()[0];
        let mut listed = fetched_skill(seed.id, "");
        listed.confidence = None;
        let entry = skill_guidance_entry(listed);
        assert_eq!(entry.instructions, "");
        assert_eq!(entry.confidence, None);
    }

    /// Every compiled seed template must be addressable by `(node_type, title)`
    /// — a duplicate would make `reset_seed_node` fail for that key.
    #[test]
    fn compiled_seed_templates_have_unique_type_and_title() {
        let mut seen = std::collections::HashSet::new();
        for t in compiled_seed_templates() {
            assert!(
                seen.insert((t.root_node_type.clone(), t.title.clone())),
                "duplicate seed template ({}, {})",
                t.root_node_type,
                t.title
            );
        }
    }

    /// `CreateNode` stores content as given; `CreateDocument` takes it as a
    /// markdown document.
    #[tokio::test]
    async fn create_document_splits_a_markdown_document_and_create_node_does_not() {
        let (svc, _tmp) = make_service().await;
        declare_custom_field(&svc, "decision", "author", "text").await;
        let request = |content: &str| {
            Request::new(crate::nodespace::CreateNodeRequest {
                compare_skills: false,
                id: None,
                node_type: "decision".to_string(),
                content: content.to_string(),
                parent_id: None,
                collections: Vec::new(),
                collection_ids: Vec::new(),
                lifecycle_status: None,
                properties: "{}".to_string(),
                position: None,
                relationships: Vec::new(),
            })
        };
        let text = "---\ndecision_status: accepted\nauthor: ann\n---\n# Pick\n\nbody";

        let plain = svc.create_node(request(text)).await.unwrap().into_inner();
        let plain_node = svc
            .node_service
            .get_node(&plain.node_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(plain_node.content, text);
        assert!(svc
            .node_service
            .get_children(&plain.node_id)
            .await
            .unwrap()
            .is_empty());

        let doc = svc
            .create_document(request(text))
            .await
            .unwrap()
            .into_inner();
        let node = svc
            .node_service
            .get_node(&doc.node_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(node.content, "Pick");
        assert_eq!(node.properties["decision"]["decision_status"], "accepted");
        assert_eq!(node.properties["decision"]["author"], "ann");
        assert_eq!(
            svc.node_service
                .get_children(&doc.node_id)
                .await
                .unwrap()
                .len(),
            1
        );

        // A refused document is an invalid-argument status and creates nothing.
        let before = svc
            .node_service
            .query_nodes_by_type("decision", true)
            .await
            .unwrap()
            .len();
        let status = svc
            .create_document(request("```rust\nx\n```\n\nbody"))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert_eq!(
            svc.node_service
                .query_nodes_by_type("decision", true)
                .await
                .unwrap()
                .len(),
            before
        );
    }
}
