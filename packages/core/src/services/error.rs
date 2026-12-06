//! Service Layer Error Types
//!
//! This module defines error types for service-layer operations, providing
//! detailed error handling for business logic failures.

use crate::db::{DatabaseError, TreeInvariantViolation};
use crate::models::ValidationError;
use thiserror::Error;

/// Service operation errors
///
/// Provides high-level error types for all service operations,
/// with detailed context and proper error chaining.
#[derive(Error, Debug)]
pub enum NodeServiceError {
    /// Node not found by ID
    #[error("Node not found: {id}")]
    NodeNotFound { id: String },

    /// Validation failed for node
    #[error("Node validation failed: {0}")]
    ValidationFailed(#[from] ValidationError),

    /// Database operation failed
    #[error("Database operation failed: {0}")]
    DatabaseError(#[from] DatabaseError),

    /// Invalid parent reference
    #[error("Invalid parent node: {parent_id}")]
    InvalidParent { parent_id: String },

    /// A write refused because it would break a tree invariant — a cycle, a
    /// collection with a parent, or a member below a parent (ADR-059 §2). A
    /// refusal the caller can act on, carrying which rule fired and which
    /// nodes were involved; distinct from [`Self::QueryFailed`] so clients
    /// never have to parse the message to tell the two apart.
    #[error("{0}")]
    TreeInvariantViolation(#[from] TreeInvariantViolation),

    /// Node hierarchy constraint violation
    #[error("Hierarchy constraint violated: {0}")]
    HierarchyViolation(String),

    /// Cascade delete refused because the subtree contains nodes the current actor
    /// cannot read (ADR-041 access gate). Distinct from `HierarchyViolation` so it can
    /// be surfaced to the UI as its own refusal case, not an ordinary validation error.
    #[error("Delete refused: subtree contains {inaccessible_count} node(s) not accessible to the current actor")]
    SubtreeAccessDenied { inaccessible_count: u64 },

    /// Bulk operation failed
    #[error("Bulk operation failed: {context}")]
    BulkOperationFailed { context: String },

    /// Transaction failed
    #[error("Transaction failed: {context}")]
    TransactionFailed { context: String },

    /// Invalid update operation
    #[error("Invalid update: {0}")]
    InvalidUpdate(String),

    /// Serialization/deserialization error
    #[error("Serialization error: {0}")]
    SerializationError(String),

    /// Query execution error
    #[error("Query failed: {0}")]
    QueryFailed(String),

    /// The embedding model is not loaded, failed to load, or failed its
    /// integrity check, so a query cannot be embedded. Structured so callers
    /// tell "the search backend is not ready" from a failed embedding of one
    /// particular query without matching on message text.
    #[error("Embedding service unavailable: {0}")]
    EmbeddingUnavailable(String),

    /// Version conflict (optimistic concurrency control)
    #[error("Version conflict for node {node_id}: expected version {expected_version}, found {actual_version}")]
    VersionConflict {
        node_id: String,
        expected_version: i64,
        actual_version: i64,
    },

    /// Service initialization failed
    #[error("Initialization error: {0}")]
    InitializationError(String),

    /// Collection path error
    #[error("Invalid collection path: {0}")]
    InvalidCollectionPath(String),

    /// A node already holds the deterministic id a new collection would take
    /// (a live collection of another spelling, a renamed or archived collection,
    /// or a node of another type), so the create is refused rather than reusing it
    #[error("Cannot create collection '{name}': {holder_type} node '{holder_title}' (id {holder_id}) already holds its id")]
    CollectionIdTaken {
        name: String,
        holder_id: String,
        holder_title: String,
        holder_type: String,
    },

    /// Collection not found
    #[error("Collection not found: {0}")]
    CollectionNotFound(String),

    /// Collection hierarchy cycle detected
    #[error("Collection hierarchy cycle detected: {0}")]
    CollectionCycle(String),

    /// Maximum collection depth exceeded
    #[error("Collection path exceeds maximum depth of {max_depth} levels: {path}")]
    CollectionDepthExceeded { path: String, max_depth: usize },

    /// Play validation failed (synchronous gate before persist)
    #[error("Play validation failed: {errors}")]
    PlayValidationFailed { errors: String },

    /// An invariant rule's action failed inside the triggering write's
    /// transaction (ADR-060 §1), whether that write is a create or an
    /// update. Fail-closed: the triggering write is NOT committed — the
    /// caller's `with_transaction` rolls back the whole unit of work.
    #[error("Invariant rule '{rule_name}' (play {play_id}) failed: {message}")]
    InvariantRuleFailed {
        play_id: String,
        rule_name: String,
        message: String,
    },

    /// A `RuleClass::Invariant` rule's `reject` action (ADR-060 §2) fired
    /// against this write. Structurally the same category of outcome as
    /// [`Self::VersionConflict`] — the caller's write did not take effect,
    /// and the message here is the complete explanation — modeled on it
    /// deliberately: returned as a plain `Err` directly from the failing
    /// `create_node`/`update_node` call, no `DomainEvent` involved. `message`
    /// is the rejecting rule's own author-supplied text (see
    /// `playbook::types::ActionType::Reject`), not a generic description.
    #[error(
        "Play rule '{rule_name}' (play {play_id}) rejected the write to node {node_id}: {message}"
    )]
    PlayRuleRejected {
        node_id: String,
        play_id: String,
        rule_name: String,
        message: String,
    },

    /// `node_type` is neither a registered core type nor an existing schema id
    #[error(
        "Unknown node_type '{node_type}': no such core type or schema. Create the schema first with create_schema, or use an existing type id."
    )]
    UnknownNodeType { node_type: String },

    /// The persisted hierarchy is malformed — a cyclic or unreachably deep
    /// `has_child` chain found while reading, not proposed by the caller.
    ///
    /// Distinct from [`Self::TreeInvariantViolation`] and [`Self::HierarchyViolation`],
    /// which the write paths raise when a caller *proposes* a cycle (moving a
    /// node under its own descendant); those are refusals the caller can fix
    /// by sending a different request. This one is a
    /// stored-data bug: the request was valid, retrying it unchanged fails
    /// identically, and only a repair of the graph resolves it. It therefore
    /// maps to an internal error so it lands in server-error reporting rather
    /// than being counted as client misuse.
    #[error("Corrupt stored hierarchy: {0}")]
    CorruptHierarchy(String),

    /// The requested subtree has more nodes than `get_children_tree` will
    /// serialize into a single response. Distinct from [`Self::CorruptHierarchy`]:
    /// the stored data is fine, the tree is just larger than one gRPC message
    /// should carry — the caller's request is valid but this RPC cannot answer
    /// it, which is a `resource_exhausted` case, not a server bug or a bad
    /// argument.
    #[error(
        "Subtree at node '{node_id}' has {count} nodes, exceeding the maximum of {max} supported by GetChildrenTree"
    )]
    TreeTooLarge {
        node_id: String,
        count: usize,
        max: usize,
    },
}

impl From<crate::db::VersionConflict> for NodeServiceError {
    fn from(c: crate::db::VersionConflict) -> Self {
        Self::version_conflict(c.node_id, c.expected, c.actual)
    }
}

impl NodeServiceError {
    /// Create a node not found error
    pub fn node_not_found(id: impl Into<String>) -> Self {
        Self::NodeNotFound { id: id.into() }
    }

    /// Create an invalid parent error
    pub fn invalid_parent(parent_id: impl Into<String>) -> Self {
        Self::InvalidParent {
            parent_id: parent_id.into(),
        }
    }

    /// Map a store error, recovering a [`TreeInvariantViolation`] a store
    /// guard raised by type, and an [`AuthorLinkRefused`](crate::db::AuthorLinkRefused)
    /// or a [`NotAPerson`](crate::db::NotAPerson) as an invalid update;
    /// anything else is a [`Self::QueryFailed`] carrying the whole context
    /// chain, so `store_call.map_err(|e|
    /// from_store(e.context("Failed to …")))` reads "Failed to …: cause".
    pub fn from_store(err: anyhow::Error) -> Self {
        if let Some(refused) = err
            .chain()
            .find_map(|e| e.downcast_ref::<crate::db::AuthorLinkRefused>())
        {
            return Self::invalid_update(refused.to_string());
        }
        if let Some(not_a_person) = err
            .chain()
            .find_map(|e| e.downcast_ref::<crate::db::NotAPerson>())
        {
            return Self::invalid_update(not_a_person.to_string());
        }
        match err
            .chain()
            .find_map(|e| e.downcast_ref::<TreeInvariantViolation>())
        {
            Some(violation) => Self::TreeInvariantViolation(violation.clone()),
            None => Self::QueryFailed(format!("{err:#}")),
        }
    }

    /// Create a corrupt-stored-hierarchy error
    pub fn corrupt_hierarchy(msg: impl Into<String>) -> Self {
        Self::CorruptHierarchy(msg.into())
    }

    /// Create a tree-too-large error
    pub fn tree_too_large(node_id: impl Into<String>, count: usize, max: usize) -> Self {
        Self::TreeTooLarge {
            node_id: node_id.into(),
            count,
            max,
        }
    }

    /// Create a hierarchy violation error
    pub fn hierarchy_violation(msg: impl Into<String>) -> Self {
        Self::HierarchyViolation(msg.into())
    }

    /// Create a subtree-access-denied error (ADR-041 cascade-delete gate refusal)
    pub fn subtree_access_denied(inaccessible_count: u64) -> Self {
        Self::SubtreeAccessDenied { inaccessible_count }
    }

    /// Create a bulk operation failed error
    pub fn bulk_operation_failed(context: impl Into<String>) -> Self {
        Self::BulkOperationFailed {
            context: context.into(),
        }
    }

    /// Create a transaction failed error
    pub fn transaction_failed(context: impl Into<String>) -> Self {
        Self::TransactionFailed {
            context: context.into(),
        }
    }

    /// Create an invalid update error
    pub fn invalid_update(msg: impl Into<String>) -> Self {
        Self::InvalidUpdate(msg.into())
    }

    /// Create a serialization error
    pub fn serialization_error(msg: impl Into<String>) -> Self {
        Self::SerializationError(msg.into())
    }

    /// Create a query failed error
    pub fn query_failed(msg: impl Into<String>) -> Self {
        Self::QueryFailed(msg.into())
    }

    /// Create an invariant-rule-failed error (ADR-060 §1, fail-closed)
    pub fn invariant_rule_failed(
        play_id: impl Into<String>,
        rule_name: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self::InvariantRuleFailed {
            play_id: play_id.into(),
            rule_name: rule_name.into(),
            message: message.into(),
        }
    }

    /// Create a play-rule-rejected error (ADR-060 §2 `reject` action)
    pub fn play_rule_rejected(
        node_id: impl Into<String>,
        play_id: impl Into<String>,
        rule_name: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self::PlayRuleRejected {
            node_id: node_id.into(),
            play_id: play_id.into(),
            rule_name: rule_name.into(),
            message: message.into(),
        }
    }

    /// Create a version conflict error
    pub fn version_conflict(
        node_id: impl Into<String>,
        expected_version: i64,
        actual_version: i64,
    ) -> Self {
        Self::VersionConflict {
            node_id: node_id.into(),
            expected_version,
            actual_version,
        }
    }

    /// Create an initialization error
    pub fn initialization_error(msg: impl Into<String>) -> Self {
        Self::InitializationError(msg.into())
    }

    /// Create an invalid collection path error
    pub fn invalid_collection_path(msg: impl Into<String>) -> Self {
        Self::InvalidCollectionPath(msg.into())
    }

    /// Create a collection not found error
    pub fn collection_not_found(name: impl Into<String>) -> Self {
        Self::CollectionNotFound(name.into())
    }

    /// Create a collection cycle error
    pub fn collection_cycle(context: impl Into<String>) -> Self {
        Self::CollectionCycle(context.into())
    }

    /// Create a collection depth exceeded error
    pub fn collection_depth_exceeded(path: impl Into<String>, max_depth: usize) -> Self {
        Self::CollectionDepthExceeded {
            path: path.into(),
            max_depth,
        }
    }

    /// Create an unknown-node-type error
    pub fn unknown_node_type(node_type: impl Into<String>) -> Self {
        Self::UnknownNodeType {
            node_type: node_type.into(),
        }
    }

    /// A create or retype named an abstract type (ADR-086 §6).
    pub fn abstract_node_type(node_type: impl Into<String>) -> Self {
        let node_type = node_type.into();
        Self::invalid_update(format!(
            "'{node_type}' is an abstract type: no node can have it as its type. Use one of \
             the types that extend it."
        ))
    }

    /// Create a play validation failed error from a list of validation errors
    pub fn play_validation_failed(
        errors: &[crate::playbook::validation::PlayValidationError],
    ) -> Self {
        let msg = errors
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("; ");
        Self::PlayValidationFailed { errors: msg }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_node_not_found_error() {
        let err = NodeServiceError::node_not_found("test-id");
        let msg = err.to_string();
        assert!(matches!(err, NodeServiceError::NodeNotFound { .. }));
        assert!(msg.contains("test-id"));
    }

    #[test]
    fn invariant_rule_failed_message_does_not_claim_a_create() {
        let err = NodeServiceError::InvariantRuleFailed {
            play_id: "p1".into(),
            rule_name: "r1".into(),
            message: "boom".into(),
        };
        let msg = err.to_string();
        assert_eq!(msg, "Invariant rule 'r1' (play p1) failed: boom");
        assert!(!msg.contains("not created"));
    }

    #[test]
    fn test_invalid_parent_error() {
        let err = NodeServiceError::invalid_parent("parent-123");
        let msg = err.to_string();
        assert!(matches!(err, NodeServiceError::InvalidParent { .. }));
        assert!(msg.contains("parent-123"));
    }

    #[test]
    fn from_store_recovers_tree_invariant_violation_through_context() {
        use crate::db::TreeInvariantRule;
        let violation = TreeInvariantViolation::cycle("a", "b", "a cannot go under b");
        let err = anyhow::Error::new(violation.clone()).context("while moving");
        match NodeServiceError::from_store(err) {
            NodeServiceError::TreeInvariantViolation(v) => {
                assert_eq!(v, violation);
                assert_eq!(v.rule, TreeInvariantRule::Cycle);
            }
            other => panic!("expected TreeInvariantViolation, got {other:?}"),
        }
    }

    #[test]
    fn from_store_maps_other_errors_to_query_failed() {
        let err = NodeServiceError::from_store(anyhow::anyhow!("disk I/O error"));
        assert!(
            matches!(&err, NodeServiceError::QueryFailed(msg) if msg == "disk I/O error"),
            "{err:?}"
        );
    }

    #[test]
    fn test_hierarchy_violation_error() {
        let err = NodeServiceError::hierarchy_violation("Cannot move root node");
        let msg = err.to_string();
        assert!(matches!(err, NodeServiceError::HierarchyViolation(_)));
        assert!(msg.contains("Hierarchy constraint"));
    }

    #[test]
    fn test_bulk_operation_failed_error() {
        let err = NodeServiceError::bulk_operation_failed("3 of 5 nodes failed");
        let msg = err.to_string();
        assert!(matches!(err, NodeServiceError::BulkOperationFailed { .. }));
        assert!(msg.contains("Bulk operation"));
    }

    #[test]
    fn test_transaction_failed_error() {
        let err = NodeServiceError::transaction_failed("Commit failed");
        let msg = err.to_string();
        assert!(matches!(err, NodeServiceError::TransactionFailed { .. }));
        assert!(msg.contains("Transaction failed"));
    }

    #[test]
    fn test_invalid_update_error() {
        let err = NodeServiceError::invalid_update("Cannot change node type");
        let msg = err.to_string();
        assert!(matches!(err, NodeServiceError::InvalidUpdate(_)));
        assert!(msg.contains("Invalid update"));
    }

    #[test]
    fn test_serialization_error() {
        let err = NodeServiceError::serialization_error("Invalid JSON");
        let msg = err.to_string();
        assert!(matches!(err, NodeServiceError::SerializationError(_)));
        assert!(msg.contains("Serialization error"));
    }

    #[test]
    fn test_query_failed_error() {
        let err = NodeServiceError::query_failed("Syntax error in SQL");
        let msg = err.to_string();
        assert!(matches!(err, NodeServiceError::QueryFailed(_)));
        assert!(msg.contains("Query failed"));
    }

    #[test]
    fn test_version_conflict_error() {
        let err = NodeServiceError::version_conflict("node-789", 5, 3);
        let msg = err.to_string();
        assert!(matches!(err, NodeServiceError::VersionConflict { .. }));
        assert!(msg.contains("Version conflict"));
        assert!(msg.contains("expected version 5"));
        assert!(msg.contains("found 3"));
    }

    #[test]
    fn test_initialization_error() {
        let err = NodeServiceError::initialization_error("Database connection failed");
        let msg = err.to_string();
        assert!(matches!(err, NodeServiceError::InitializationError(_)));
        assert!(msg.contains("Initialization error"));
    }

    #[test]
    fn test_invalid_collection_path_error() {
        let err = NodeServiceError::invalid_collection_path("Empty path segment");
        let msg = err.to_string();
        assert!(matches!(err, NodeServiceError::InvalidCollectionPath(_)));
        assert!(msg.contains("Invalid collection path"));
    }

    #[test]
    fn test_collection_not_found_error() {
        let err = NodeServiceError::collection_not_found("favorites");
        let msg = err.to_string();
        assert!(matches!(err, NodeServiceError::CollectionNotFound(_)));
        assert!(msg.contains("Collection not found"));
    }

    #[test]
    fn test_collection_cycle_error() {
        let err = NodeServiceError::collection_cycle("A -> B -> A");
        let msg = err.to_string();
        assert!(matches!(err, NodeServiceError::CollectionCycle(_)));
        assert!(msg.contains("Collection hierarchy cycle"));
    }

    #[test]
    fn test_collection_depth_exceeded_error() {
        let err = NodeServiceError::collection_depth_exceeded("a:b:c:d:e:f", 5);
        let msg = err.to_string();
        assert!(matches!(
            err,
            NodeServiceError::CollectionDepthExceeded { .. }
        ));
        assert!(msg.contains("maximum depth of 5"));
    }

    #[test]
    fn test_play_validation_failed_error() {
        use crate::playbook::validation::PlayValidationError;
        let errors = vec![
            PlayValidationError::UnknownNodeType {
                node_type: "bogus".to_string(),
                location: "rule[0].trigger".to_string(),
            },
            PlayValidationError::MissingActionParam {
                param: "node_type".to_string(),
                location: "rule[0].action[0]".to_string(),
            },
        ];
        let err = NodeServiceError::play_validation_failed(&errors);
        let msg = err.to_string();
        assert!(matches!(err, NodeServiceError::PlayValidationFailed { .. }));
        assert!(msg.contains("Play validation failed"));
        assert!(msg.contains("bogus"));
        assert!(msg.contains("missing required param"));
    }

    #[test]
    fn test_error_from_validation_error() {
        let validation_err = ValidationError::MissingField("test_field".to_string());
        let err: NodeServiceError = validation_err.into();
        assert!(matches!(err, NodeServiceError::ValidationFailed(_)));
    }

    #[test]
    fn test_error_from_database_error() {
        let db_err = DatabaseError::initialization_failed("Connection lost");
        let err: NodeServiceError = db_err.into();
        assert!(matches!(err, NodeServiceError::DatabaseError(_)));
    }
}
