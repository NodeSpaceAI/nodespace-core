//! Data Models
//!
//! This module contains the core data structures used throughout NodeSpace:
//!
//! - `Node` - Universal node model for all content types
//! - `Embedding` - Vector embeddings for semantic search (root-aggregate model)
//! - Typed readers (SkillFields) for ergonomic access, and the storage
//!   mapping of the `SchemaNode` wire type (`schema_node`)
//! - Core schema definitions for built-in node types
//!
//! All entities use the Pure JSON schema approach with data stored in the
//! `properties` field of the universal `nodes` table.

pub mod conflict;
pub mod core_schemas;
pub mod embedding;
mod node;
pub mod schema;
pub mod seed_update;
pub mod time;

// Type-safe node wrappers
pub(crate) mod schema_node;

// The AI-chat family (ADR-088) is defined once, in nodespace-types.
pub use conflict::{ConflictKind, ConflictRecord, ConflictStatus, Resolution};
pub use node::{
    DeleteResult, FilterOperator, Node, NodeEnvelope, NodeFilter, NodeQuery, NodeReference,
    NodeRelationship, NodeUpdate, OrderBy, PropertyFilter, TraversalDirection, ValidationError,
};
pub use nodespace_types::{
    AiChatAcpNode, AiChatBase, AiChatConfirmationStatus, AiChatMessageNode, AiChatMessageRole,
    AiChatNativeNode, AiChatPartKind, AiChatPendingDeleteEdge, AiChatProvider, AiChatPtyNode,
    AiChatResolvedEdge, AiChatSessionStatus, AiChatToolKind, AiChatToolStatus, AiChatTurnOutcome,
    AiChatTurnStatus, AiChatWrite, AiChatWroteEdge, AI_CHAT_ACP_PROJECT, AI_CHAT_ACP_TASK,
    AI_CHAT_PENDING_DELETE, AI_CHAT_PINS, AI_CHAT_RESOLVED, AI_CHAT_WROTE, NODESPACE_AGENT,
};
pub use nodespace_types::{CommentRange, CommentTarget, CommentThread, COMMENT_ON, REPLY_TO};
pub use schema::{
    LinkValue, RelationshipDirection, SchemaField, SchemaFieldType, SchemaProtectionLevel,
};
pub use seed_update::{PendingSeedUpdate, PendingSeedUpdateRow, SeedAspect};
pub use time::{SystemTimeProvider, TimeProvider};

// Export type-safe wrappers
pub use embedding::{ChunkInfo, Embedding, EmbeddingConfig, EmbeddingSearchResult, NewEmbedding};
pub use nodespace_types::SchemaNode;
pub use nodespace_types::{SchemaChildrenRule, SchemaParentRule};
pub use nodespace_types::{
    SkillFields, SkillRole, DEFAULT_SKILL_MAX_ITERATIONS, SKILL_APPLIES_TO,
    SKILL_APPLIES_TO_OFFERED, SKILL_ATTACHED_SKILLS, SKILL_ATTACHED_TO, SKILL_NODE_TYPE,
    SKILL_REPLACED_BY, SKILL_REPLACES, SKILL_SCOPE, SKILL_SCOPED_SKILLS,
};

// The core type registry (ADR-086 §3): the one list of the types NodeSpace
// ships, and what each records.
pub use nodespace_types::{
    checkbox_is_checked, ChildrenRule, ContentRole, CoreNodeType, CoreTypeInfo, CoreTypeKind,
    DerivedAttribute, ParentRule, ParticipationRules, StructuralRules, TypeCategory, WireShape,
};

// node_to_typed_value and nodes_to_typed_values are the single canonical
// implementations in nodespace-types, re-exported here for all entry points.
pub use nodespace_types::{
    flat_properties_view, node_to_typed_value, nodes_to_typed_values, promoted_fields,
};

// Typed update payloads for the core types whose writes route through the
// generic update pipeline (`NodeService::update_task_node` and its siblings).
// Defined once in nodespace-types so the Tauri command layer deserializes the
// same struct the service consumes.
pub use nodespace_types::{
    CaptureContent, CollectionNodeUpdate, DatabaseSettingsFields, DatabaseSettingsNodeUpdate,
    DecisionNodeUpdate, IssueNodeUpdate, PersonNodeUpdate, ProjectNodeUpdate, ProviderConfig,
    QueryNodeUpdate, SkillNodeUpdate, SoftwareProjectNodeUpdate, SpecNodeUpdate, TaskNodeUpdate,
};

// The vocabularies of the task and project fields: each type's own status,
// an issue's (a task's and two more), and the priority scale they share.
pub use nodespace_types::{
    IssueStatus, Priority, ProjectStatus, TaskStatus, TASK_AWAITED_BY, TASK_WAITING_ON,
};

// The closed status vocabularies of the spec and decision types.
pub use nodespace_types::{DecisionStatus, SpecStatus};

// The stored query's typed fields — the only reader of a query node's
// properties (see `QueryDefinition::from_fields` for the execution mapping).
pub use nodespace_types::{
    PlayFields, PlayNodeUpdate, PlaySuspensionReason, PLAY_NODE_TYPE, PLAY_RULES_FIELD,
};
pub use nodespace_types::{QueryFields, QueryGeneratedBy, QUERY_NODE_TYPE};

// The lifecycle-status allow-list and its validator live in nodespace-types
// (owner of the `Node`/`NodeUpdate` types), re-exported here as the single
// source of truth for the storage-layer write guard.
pub use nodespace_types::{is_valid_lifecycle_status, LIFECYCLE_STATUSES};
