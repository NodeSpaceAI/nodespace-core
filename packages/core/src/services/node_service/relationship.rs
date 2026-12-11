//! Relationship and mention operations for NodeService.

use super::*;

/// An edge as the store holds it: in STORED (forward) orientation under the
/// forward name, even when the write that touched it was made through an `in`
/// declaration's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEdge {
    pub source_id: String,
    pub relationship_name: String,
    pub target_id: String,
}

impl StoredEdge {
    fn new(source_id: &str, relationship_name: &str, target_id: &str) -> Self {
        Self {
            source_id: source_id.to_string(),
            relationship_name: relationship_name.to_string(),
            target_id: target_id.to_string(),
        }
    }
}

/// What a `create_relationship` call wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedRelationship {
    /// The edge as stored. A write through an `in` declaration's name comes
    /// back swapped onto the forward name, so it compares equal to the same
    /// edge reported anywhere else — including in a later write's `replaced`.
    pub edge: StoredEdge,
    /// Edges evicted to honor a declared `cardinality: One` /
    /// `reverse_cardinality: One` end. Replace, not reject, is the enforcement
    /// — so this is the only signal a caller gets that the write superseded an
    /// existing assignment. Empty for a plain create.
    pub replaced: Vec<StoredEdge>,
}

impl CreatedRelationship {
    fn plain(source_id: &str, relationship_name: &str, target_id: &str) -> Self {
        Self {
            edge: StoredEdge::new(source_id, relationship_name, target_id),
            replaced: Vec::new(),
        }
    }
}

/// A relationship to create from a node being created. See
/// [`NodeService::create_node_with_relationships`].
#[derive(Debug, Clone)]
pub struct NewRelationship {
    /// The declared relationship's name.
    pub name: String,
    pub target_id: String,
    /// The edge's fields.
    pub edge_data: serde_json::Value,
}

/// A link a node is created with: a relationship to another node and which
/// end of the stored edge the new node is. See
/// [`NodeService::create_placed_node_in_collections`].
#[derive(Debug, Clone)]
pub struct NewNodeLink {
    pub relationship: NewRelationship,
    /// Whether the new node is the edge's target. The edge is stored under the
    /// forward name, so a link a caller spelled with a reverse name is written
    /// from the other node to the new one.
    pub new_node_is_target: bool,
}

/// An invariant-rule dispatch a relationship write owes, deferred until the
/// whole write has landed: the edge's forward source, and the
/// `RelationshipCreated`/`RelationshipDeleted` event describing the change.
struct PendingRelationshipDispatch {
    source: Node,
    event: DomainEvent,
}

impl NodeService {
    /// Refuse any edge whose (stored) target is an `ai-chat` node, one of a
    /// chat's messages, or a node of a type extending either.
    ///
    /// No node may reference an ai-chat node (ADR-061 §8) or a message
    /// (ADR-088 §3): a reference *to* one — a `mentions` edge from an
    /// `@mention`/`[[wikilink]]`, a provenance link from a node an agent
    /// created, or any schema-declared relationship — is refused at creation,
    /// so there is never such a reference to render. Either stays free to be
    /// an edge's *source*, and a `has_child` onto one is outline placement — a
    /// chat nested under a page, a message under its chat — not a reference,
    /// so it is allowed.
    ///
    /// A declared relationship whose *source* is itself a chat or a message is
    /// not a reference from outside, and is allowed too: a message records
    /// that its turn looked up or asked to delete a chat. A `mentions` edge
    /// never is.
    ///
    /// `accepts_references` is the caller's chain-aware answer for `target`.
    fn refuse_ai_chat_target(
        relationship_name: &str,
        target: &Node,
        accepts_references: bool,
    ) -> Result<(), NodeServiceError> {
        if relationship_name != "has_child" && !accepts_references {
            return Err(NodeServiceError::invalid_update(format!(
                "Node '{}' is an {} node; ai-chat nodes and their messages cannot be the \
                 target of a mention or relationship",
                target.id, target.node_type
            )));
        }
        Ok(())
    }

    /// Create a mention relationship between two existing nodes
    ///
    /// Adds an entry to the relationship table (relationship_type = 'mentions') to track that one node mentions another.
    /// This enables backlink/references functionality.
    ///
    /// # Arguments
    ///
    /// * `mentioning_node_id` - ID of the node that contains the mention
    /// * `mentioned_node_id` - ID of the node being mentioned
    ///
    /// # Returns
    ///
    /// `Ok(())` if successful
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - Either node doesn't exist
    /// - Database insertion fails
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use nodespace_core::services::NodeService;
    /// # use nodespace_core::db::SqliteStore;
    /// # use std::path::PathBuf;
    /// # use std::sync::Arc;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut db = Arc::new(SqliteStore::new(PathBuf::from("./test.db")).await?);
    /// # let service = NodeService::new(&mut db).await?;
    /// // Create mention: "daily-note" mentions "project-planning"
    /// service.create_mention("daily-note-id", "project-planning-id").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn create_mention(
        &self,
        mentioning_node_id: &str,
        mentioned_node_id: &str,
    ) -> Result<(), NodeServiceError> {
        // Prevent direct self-references
        if mentioning_node_id == mentioned_node_id {
            return Err(NodeServiceError::ValidationFailed(
                crate::models::ValidationError::InvalidParent(
                    "Cannot create self-referencing mention".to_string(),
                ),
            ));
        }

        // Validate both nodes exist
        if !self.node_exists(mentioning_node_id).await? {
            return Err(NodeServiceError::node_not_found(mentioning_node_id));
        }
        let mentioned = self
            .get_node(mentioned_node_id)
            .await?
            .ok_or_else(|| NodeServiceError::node_not_found(mentioned_node_id))?;
        let accepts_references = self
            .accepts_inbound_references(&mentioned.node_type)
            .await?;
        Self::refuse_ai_chat_target("mentions", &mentioned, accepts_references)?;

        // Prevent root-level self-references (child mentioning its own root)
        // Get root ID via edge traversal for validation only
        let root_id = self.get_root_id(mentioning_node_id).await?;

        if root_id == mentioned_node_id {
            return Err(NodeServiceError::ValidationFailed(
                crate::models::ValidationError::InvalidParent(
                    "Cannot mention own root (root-level self-reference)".to_string(),
                ),
            ));
        }

        // Store returns relationship ID, service emits event
        // root_id no longer stored - computed dynamically via graph traversal
        let relationship_id = self
            .store
            .create_mention(mentioning_node_id, mentioned_node_id)
            .await
            .map_err(NodeServiceError::from_store)?;

        // Emit event if relationship was created (not already existing)
        if let Some(rel_id) = relationship_id {
            self.emit_event(DomainEvent::RelationshipCreated {
                relationship: crate::db::events::RelationshipEvent::new(
                    rel_id,
                    mentioning_node_id,
                    mentioned_node_id,
                    "mentions",
                    serde_json::json!({}),
                ),
            });
        }

        Ok(())
    }

    /// Delete a mention relationship between two nodes
    ///
    /// Removes an entry from the relationship table (relationship_type = 'mentions').
    ///
    /// # Arguments
    ///
    /// * `mentioning_node_id` - ID of the node that contains the mention
    /// * `mentioned_node_id` - ID of the node being mentioned
    ///
    /// # Returns
    ///
    /// `Ok(())` if successful (idempotent - succeeds even if mention doesn't exist)
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use nodespace_core::services::NodeService;
    /// # use nodespace_core::db::SqliteStore;
    /// # use std::path::PathBuf;
    /// # use std::sync::Arc;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut db = Arc::new(SqliteStore::new(PathBuf::from("./test.db")).await?);
    /// # let service = NodeService::new(&mut db).await?;
    /// service.delete_mention("daily-note-id", "project-planning-id").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn delete_mention(
        &self,
        mentioning_node_id: &str,
        mentioned_node_id: &str,
    ) -> Result<(), NodeServiceError> {
        // Store returns relationship ID, service emits event
        let relationship_id = self
            .store
            .delete_mention(mentioning_node_id, mentioned_node_id)
            .await
            .map_err(NodeServiceError::from_store)?;

        // Emit event if relationship was deleted (existed). Normalize
        // ids the same way `RelationshipEvent::new` does for the
        // created/updated variants — see `db::events::node_thing` for
        // the rationale (consumers parse on `:` and reject bare ids).
        if let Some(rel_id) = relationship_id {
            self.emit_event(DomainEvent::RelationshipDeleted {
                id: rel_id,
                from_id: crate::db::events::node_thing(mentioning_node_id),
                to_id: crate::db::events::node_thing(mentioned_node_id),
                relationship_type: "mentions".to_string(),
            });
        }

        Ok(())
    }

    /// Populate outgoing mentions from the relationship table (relationship_type = 'mentions')
    ///
    /// Queries the relationship table to populate outgoing mentions for a node.
    /// Note: mentioned_in (backlinks) is not populated here or anywhere on the
    /// node payload — it's fetched as its own resource via
    /// `get_mentioning_containers`, independently of any node read.
    pub(crate) async fn populate_mentions(&self, node: &mut Node) -> Result<(), NodeServiceError> {
        // Query outgoing mentions (nodes that THIS node references)
        let mentions = self
            .store
            .get_outgoing_mentions(&node.id)
            .await
            .map_err(|e| {
                NodeServiceError::query_failed(format!("Failed to get outgoing mentions: {}", e))
            })?;
        node.mentions = mentions;

        Ok(())
    }

    /// Remove a mention from one node to another
    ///
    /// Deletes a mention relationship from the relationship table (relationship_type = 'mentions').
    ///
    /// # Arguments
    ///
    /// * `source_id` - ID of the node that is mentioning
    /// * `target_id` - ID of the node being mentioned
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use nodespace_core::services::NodeService;
    /// # use nodespace_core::db::SqliteStore;
    /// # use std::path::PathBuf;
    /// # use std::sync::Arc;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut db = Arc::new(SqliteStore::new(PathBuf::from("./test.db")).await?);
    /// # let service = NodeService::new(&mut db).await?;
    /// service.remove_mention("node-123", "node-456").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn remove_mention(
        &self,
        source_id: &str,
        target_id: &str,
    ) -> Result<(), NodeServiceError> {
        // Store returns relationship ID, service emits event
        let relationship_id = self
            .store
            .delete_mention(source_id, target_id)
            .await
            .map_err(|e| {
                NodeServiceError::query_failed(format!("Failed to delete mention: {}", e))
            })?;

        // Emit event if relationship was deleted (existed). Normalize
        // ids — same rationale as the other `RelationshipDeleted`
        // sites; see `db::events::node_thing`.
        if let Some(rel_id) = relationship_id {
            self.emit_event(DomainEvent::RelationshipDeleted {
                id: rel_id,
                from_id: crate::db::events::node_thing(source_id),
                to_id: crate::db::events::node_thing(target_id),
                relationship_type: "mentions".to_string(),
            });
        }

        Ok(())
    }

    /// Get all nodes that a specific node mentions (outgoing references)
    ///
    /// # Arguments
    ///
    /// * `node_id` - The node ID to get mentions for
    ///
    /// # Returns
    ///
    /// Vector of node IDs that this node mentions
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use nodespace_core::services::NodeService;
    /// # use nodespace_core::db::SqliteStore;
    /// # use std::path::PathBuf;
    /// # use std::sync::Arc;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut db = Arc::new(SqliteStore::new(PathBuf::from("./test.db")).await?);
    /// # let service = NodeService::new(&mut db).await?;
    /// let mentions = service.get_mentions("node-123").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_mentions(&self, node_id: &str) -> Result<Vec<String>, NodeServiceError> {
        let ids = self
            .store
            .get_outgoing_mentions(node_id)
            .await
            .map_err(NodeServiceError::from_store)?;

        // A node's mentions are a list, like its backlinks: an archived
        // target is not in it (ADR-087 §2). Filtered here and not in the
        // store, because mention sync diffs against every stored edge.
        let targets = self
            .store
            .get_nodes_by_ids(&ids)
            .await
            .map_err(NodeServiceError::from_store)?;
        Ok(ids
            .into_iter()
            .filter(|id| targets.get(id).is_some_and(crate::governance::participates))
            .collect())
    }

    /// Get all nodes that mention a specific node (incoming references/backlinks)
    ///
    /// # Arguments
    ///
    /// * `node_id` - The node ID to get backlinks for
    ///
    /// # Returns
    ///
    /// Vector of node IDs that mention this node
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use nodespace_core::services::NodeService;
    /// # use nodespace_core::db::SqliteStore;
    /// # use std::path::PathBuf;
    /// # use std::sync::Arc;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut db = Arc::new(SqliteStore::new(PathBuf::from("./test.db")).await?);
    /// # let service = NodeService::new(&mut db).await?;
    /// let backlinks = service.get_mentioned_by("node-456").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_mentioned_by(&self, node_id: &str) -> Result<Vec<String>, NodeServiceError> {
        self.store
            .get_incoming_mentions(node_id)
            .await
            .map_err(NodeServiceError::from_store)
    }

    /// Get containers (root or task nodes) that mention the target node (backlinks).
    ///
    /// This resolves incoming mentions to their container nodes and deduplicates.
    /// Returns `NodeReference` with {id, title, nodeType} for efficient UI display.
    ///
    /// # Container Resolution Logic
    /// - For task, ai-chat and ai-chat-message nodes: Uses the node itself
    ///   (its own container)
    /// - For other nodes: Traverses up the hierarchy to find the root node
    ///
    /// # Performance
    ///
    /// Uses optimized batch queries with recursive ancestor traversal:
    /// - Single query to get all mentioning sources with their ancestor chains
    /// - Single batch query to fetch container nodes
    ///
    /// # Example
    /// ```no_run
    /// # use nodespace_core::services::NodeService;
    /// # use nodespace_core::db::SqliteStore;
    /// # use std::path::PathBuf;
    /// # use std::sync::Arc;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut db = Arc::new(SqliteStore::new(PathBuf::from("./test.db")).await?);
    /// # let service = NodeService::new(&mut db).await?;
    /// // If nodes A and B (both children of Container X) mention target node,
    /// // returns [NodeReference { id: "container-x-id", title: "...", nodeType: "text" }]
    /// let containers = service.get_mentioning_containers("target-node-id").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_mentioning_containers(
        &self,
        node_id: &str,
    ) -> Result<Vec<crate::models::NodeReference>, NodeServiceError> {
        self.store
            .get_incoming_mention_containers(node_id)
            .await
            .map_err(NodeServiceError::from_store)
    }

    // ========================================================================
    // Relationship CRUD Operations (Phase 4)
    // ========================================================================

    /// Create a relationship between two nodes
    ///
    /// Creates an edge in the appropriate relationship table based on the schema definition.
    /// Validates that both nodes exist, enforces cardinality constraints, and supports
    /// edge field data.
    ///
    /// # TODO: UI components needed for relationship interaction
    /// The backend API is complete, but users need UI components to:
    /// - Select nodes to relate (search/dropdown)
    /// - View existing relationships
    /// - Remove relationships
    ///
    /// # Arguments
    ///
    /// * `source_id` - ID of the source node
    /// * `relationship_name` - Name of the relationship (e.g., "assigned_to")
    /// * `target_id` - ID of the target node
    /// * `edge_data` - Optional JSON data for edge fields
    ///
    /// # Returns
    ///
    /// The edges this call evicted to honor a cardinality-one end (see Errors
    /// below) — empty for a plain create, an idempotent repeat, or a builtin.
    ///
    /// # Errors
    ///
    /// - `NodeNotFound` - Source or target node doesn't exist
    /// - `SchemaNotFound` - Source node's schema doesn't exist
    /// - `RelationshipNotFound` - Relationship not defined in schema
    /// - `TargetTypeMismatch` - Target node type doesn't match schema definition
    /// - A `cardinality: One` source or `reverse_cardinality: One` target does NOT
    ///   error on a second edge — the prior edge is replaced (evicted, then the
    ///   new one inserted), atomically with the insert, and the evicted edge is
    ///   returned. This call can still fail
    ///   if the evicted edge's own source relationship is declared `required:
    ///   true` and this was its last edge — the eviction refuses to leave that
    ///   invariant violated, surfacing an error instead.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use nodespace_core::services::NodeService;
    /// # use nodespace_core::db::SqliteStore;
    /// # use std::path::PathBuf;
    /// # use std::sync::Arc;
    /// # use serde_json::json;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut db = Arc::new(SqliteStore::new(PathBuf::from("./test.db")).await?);
    /// # let service = NodeService::new(&mut db).await?;
    /// // Create relationship with edge field data
    /// service.create_relationship(
    ///     "task-123",
    ///     "assigned_to",
    ///     "person-456",
    ///     json!({"role": "owner", "assigned_at": "2025-01-15"})
    /// ).await?;
    /// # Ok(())
    /// # }
    /// ```
    /// Find `relationship_name` on `schema_id` or any of its `extends`
    /// ancestors, as a declaration a caller may create an edge under.
    ///
    /// The lookup walks the chain because an extending schema inherits its
    /// ancestors' relationships (ADR-078): `task.blocks` is declared on `task`,
    /// and an `issue` IS a task, so `blocks` must be creatable from an issue.
    /// Checking only the node's own type made inherited relationships
    /// unusable — `create_relationship` rejected them outright, which meant a
    /// subtype could never participate in an edge its parent declares.
    ///
    /// Delegates to [`Self::resolve_relationships`] rather than hand-walking
    /// the chain itself — same chain source (`resolve_type_chain`), same
    /// nearest-first shadowing (`flatten_chain_by_name`), so this can't drift
    /// from the resolver every other relationship-reading call site already
    /// uses. Two behavioral differences from the old per-scope hand-walk,
    /// both deliberate:
    ///
    /// - `resolve_relationships` excludes the `extends`/`extended_by`
    ///   type-system bookkeeping row (see its own doc comment), which the old
    ///   `SchemaNode::get_relationship` lookup did not — that lookup would
    ///   happily return a schema's own `extends` declaration if a caller
    ///   named it as `relationship_name`, letting `create_relationship`
    ///   create a real data-level `extends` edge between two ordinary node
    ///   instances. That was never a reachable, intentional path (nothing
    ///   creates such an edge), and is closed now rather than preserved.
    /// - The old hand-walk stopped at the first scope that declared
    ///   `relationship_name`, so a match on the node's own (nearest) schema
    ///   never touched a farther ancestor at all. `resolve_relationships`
    ///   always resolves every scope in the chain before this function's own
    ///   `.find()` picks the nearest match, so (a) a chain of depth N always
    ///   costs N `get_schema_node` reads rather than stopping early, and (b)
    ///   a real `Err` from a farther ancestor's read (a DB failure, not the
    ///   ordinary "no schema there" `Ok(None)`) now propagates even when the
    ///   nearest scope already had the answer, where it previously would
    ///   never have been reached. Both are accepted, not incidental: extends
    ///   chains are shallow by construction (ADR-078 composition is a rare,
    ///   administrative act, and nothing about this call site changes
    ///   `MAX_EXTENDS_DEPTH`'s cap), and every other single-name lookup through
    ///   `resolve_relationships`/`resolve_field_owners` in this codebase
    ///   (e.g. `check_node_completeness`, `find_duplicate_for`) already
    ///   resolves the full chain unconditionally rather than
    ///   short-circuiting — this brings the relationship-creation path's cost
    ///   and failure shape in line with theirs instead of leaving it as the
    ///   one outlier with a bespoke early exit. A short-circuit-then-fallback
    ///   variant was considered and rejected: it would need its own
    ///   nearest-scope peek ahead of `resolve_relationships`, reintroducing a
    ///   second, slightly different chain-walk this consolidation exists to
    ///   eliminate, to save work on a path that's already cheap in practice.
    ///
    /// Returns the owners map alongside the match (mirroring
    /// `resolve_relationships`'s own shape) rather than discarding it —
    /// `create_relationship_in_tx`'s `reverse_cardinality: One` branch needs
    /// the declaring schema for this exact `schema_id`/`relationship_name`
    /// pair immediately after, and previously re-derived it with a second,
    /// redundant full-chain `resolve_relationships` call of its own while
    /// the write transaction was still open.
    async fn resolve_declared_relationship(
        &self,
        schema_id: &str,
        relationship_name: &str,
    ) -> Result<
        (
            crate::models::schema::SchemaRelationship,
            std::collections::HashMap<String, String>,
        ),
        NodeServiceError,
    > {
        let (relationships, owners) = self.resolve_relationships(schema_id).await?;

        let relationship = relationships
            .into_iter()
            .find(|rel| rel.name == relationship_name)
            .ok_or_else(|| {
                // Nearest scope first is already `resolve_relationships`'s own
                // resolution order; `schema_id` is reported unconditionally
                // here regardless of how deep a match would have been in the
                // chain — that is the type the caller named.
                NodeServiceError::invalid_update(format!(
                    "Relationship '{}' not defined in schema '{}'. Built-in relationships (member_of, has_child, mentions, has_role) are universal.",
                    relationship_name, schema_id
                ))
            })?;

        Ok((relationship, owners))
    }

    /// The forward name an edge addressed through an `in`-direction
    /// declaration's name is stored under.
    ///
    /// An edge is stored once: `relationship_type` is the forward (`out`)
    /// name, `in_node` its source, `out_node` its target. An `in` declaration
    /// is the target's view of that same edge, and its `reverse_name` is the
    /// forward name — so `old --superseded_by--> new` is `new --supersedes-->
    /// old` written from the other end. Every write path rewrites such a call
    /// to the forward spelling (endpoints swapped) before touching storage,
    /// so one logical edge has exactly one storage shape and the forward-name
    /// validation (target type, cardinality on both ends, required last-edge
    /// protection) applies to it unchanged.
    ///
    /// `schema_id` is the addressed source's type; `None` (a builtin, or a
    /// source that does not exist) never rewrites. Returns `None` too when
    /// `relationship_name` does not resolve on the extends chain to an `in`
    /// declaration — including an undeclared name, which the caller's own
    /// resolution reports.
    async fn in_declaration_forward_name(
        &self,
        schema_id: Option<&str>,
        relationship_name: &str,
    ) -> Result<Option<String>, NodeServiceError> {
        let Some(schema_id) = schema_id else {
            return Ok(None);
        };
        let (relationships, _) = self.resolve_relationships(schema_id).await?;
        Ok(relationships
            .into_iter()
            .find(|r| {
                r.name == relationship_name
                    && r.direction == crate::models::schema::RelationshipDirection::In
            })
            .map(|r| r.reverse_name))
    }

    /// The `required: true` `in` declarations on `target_type` (extends-chain
    /// aware, ADR-078) that view a `forward_name` edge from the target's end —
    /// the declarations that deleting a `forward_name` edge into a node of
    /// that type can leave unsatisfied. Empty in the common case, letting the
    /// caller skip reading the target's inbound edges.
    ///
    /// The source-side last-edge guard in [`Self::delete_relationship`] and
    /// [`Self::remove_relationship_in_tx`] resolves the SOURCE's schema, so it
    /// only ever sees `out` declarations; an `in` declaration lives on the
    /// target's schema and needs this separate lookup.
    async fn required_in_declarations(
        &self,
        target_type: &str,
        forward_name: &str,
    ) -> Result<Vec<crate::models::schema::SchemaRelationship>, NodeServiceError> {
        let (relationships, _) = self.resolve_relationships(target_type).await?;
        Ok(relationships
            .into_iter()
            .filter(|r| {
                r.required == Some(true)
                    && r.direction == crate::models::schema::RelationshipDirection::In
                    && r.reverse_name == forward_name
            })
            .collect())
    }

    /// Rejects deleting `source_id`'s edge into `target_id` when it is the
    /// last qualifying inbound edge of one of `declarations` (from
    /// [`Self::required_in_declarations`]). `inbound_edges` is every
    /// `(source id, source type)` edge of the forward name into `target_id`,
    /// read by the caller in its own consistency scope; a no-op when
    /// `source_id` is not among them, so deleting a nonexistent edge stays
    /// harmless.
    ///
    /// Counts the way `check_node_completeness` does: only an edge from a
    /// source satisfying the declaration's `target_type` (itself or an
    /// ADR-078 descendant) qualifies, since another schema may declare the
    /// same forward name toward this type. An edge that doesn't qualify is
    /// neither protected nor counted toward the remaining edges.
    async fn ensure_not_last_required_in_edge(
        &self,
        declarations: &[crate::models::schema::SchemaRelationship],
        target_id: &str,
        source_id: &str,
        inbound_edges: &[(String, String)],
    ) -> Result<(), NodeServiceError> {
        let Some((_, source_type)) = inbound_edges.iter().find(|(id, _)| id == source_id) else {
            return Ok(());
        };
        for declaration in declarations {
            let Some(expected) = declaration.target_type.as_deref() else {
                // No declared source type: every inbound edge qualifies.
                if inbound_edges.len() <= 1 {
                    return Err(Self::last_required_in_edge_error(declaration, target_id));
                }
                continue;
            };
            if !self.type_satisfies(source_type, expected).await? {
                continue;
            }
            let mut another_remains = false;
            for (id, node_type) in inbound_edges {
                if id != source_id && self.type_satisfies(node_type, expected).await? {
                    another_remains = true;
                    break;
                }
            }
            if !another_remains {
                return Err(Self::last_required_in_edge_error(declaration, target_id));
            }
        }
        Ok(())
    }

    fn last_required_in_edge_error(
        declaration: &crate::models::schema::SchemaRelationship,
        target_id: &str,
    ) -> NodeServiceError {
        NodeServiceError::invalid_update(format!(
            "Relationship '{}' on '{}' is required and this is its last edge; add another source before removing this one",
            declaration.name, target_id
        ))
    }

    /// `_in_tx` equivalent of [`Self::get_node`]'s virtual-date fallback.
    ///
    /// A date node (`YYYY-MM-DD`) with no row yet is still a legitimate
    /// endpoint — it auto-persists the first time something is actually
    /// filed under it or an edge is written to it, and until then `get_node`
    /// synthesizes it on read rather than reporting `NodeNotFound`. The raw
    /// `SqliteStore::get_node_in_tx` has no such fallback, so a declared
    /// relationship's tx-scoped source/target lookup needs this wrapper —
    /// without it, any custom-relationship create touching an
    /// as-yet-unvisited date page (CLI, agent tool, or the daemon RPC
    /// surface — everything routed through `create_relationship_in_tx`)
    /// would fail with a hard `NodeNotFound` that the old non-tx path never
    /// produced.
    async fn get_node_in_tx_or_virtual_date(
        tx: &NodeServiceTx<'_>,
        id: &str,
    ) -> Result<Option<crate::models::Node>, NodeServiceError> {
        if let Some(node) = crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), id)
            .await
            .map_err(NodeServiceError::from_store)?
        {
            return Ok(Some(node));
        }
        if is_date_node_id(id) {
            return Ok(Some(crate::models::Node {
                id: id.to_string(),
                node_type: "date".to_string(),
                content: id.to_string(),
                version: 1,
                created_at: chrono::Utc::now(),
                modified_at: chrono::Utc::now(),
                properties: serde_json::json!({}),
                mentions: vec![],
                mentioned_in: vec![],
                title: None,
                lifecycle_status: "active".to_string(),
            }));
        }
        Ok(None)
    }

    /// Whether `source_type`'s own nearest-first resolution of
    /// `relationship_name` lands on the `declaring_type` declaration —
    /// ownership *equality* (via `resolve_relationships`'s owners map), not
    /// [`Self::type_satisfies`]'s ancestor-chain *membership*. The two diverge
    /// when a nearer schema shadows an inherited declaration of the same name:
    /// the ancestor is still in the chain, but this source's edges belong to
    /// the shadowing declaration, so they must not be scoped into the
    /// ancestor's reverse-cardinality check.
    pub(super) async fn source_resolves_relationship_to(
        &self,
        source_type: &str,
        relationship_name: &str,
        declaring_type: &str,
    ) -> Result<bool, NodeServiceError> {
        let (_, owners) = self.resolve_relationships(source_type).await?;
        Ok(owners
            .get(relationship_name)
            .is_some_and(|owner| owner == declaring_type))
    }

    /// Whether `node_type` satisfies a declaration expecting `expected_type` —
    /// true when they match, or when `expected_type` is an ancestor of
    /// `node_type` (ADR-078).
    pub(super) async fn type_satisfies(
        &self,
        node_type: &str,
        expected_type: &str,
    ) -> Result<bool, NodeServiceError> {
        if node_type == expected_type {
            return Ok(true);
        }
        Ok(self
            .resolve_type_chain(node_type)
            .await?
            .iter()
            .any(|scope| scope == expected_type))
    }

    /// Refuse edge properties whose bucket of another build's fields on
    /// `relationship_name` does not satisfy their declaration (ADR-082 §2.2).
    /// Every edge write that takes its properties from a caller runs it before
    /// anything is stored, an idempotent create of an existing edge included.
    /// A bucket no build registered is never read.
    fn validate_extension_edge_fields(
        &self,
        relationship_name: &str,
        properties: &serde_json::Value,
    ) -> Result<(), NodeServiceError> {
        self.edge_fields
            .validate(relationship_name, properties)
            .map_err(NodeServiceError::invalid_update)
    }

    /// Whether the edge a caller names is already stored, under the forward
    /// spelling a write would store it with. Read inside `tx`, ahead of the
    /// write, so a public call can tell a no-op from a real change.
    async fn named_edge_exists_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        source_id: &str,
        relationship_name: &str,
        target_id: &str,
    ) -> Result<bool, NodeServiceError> {
        let source_type = crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), source_id)
            .await
            .map_err(NodeServiceError::from_store)?
            .map(|n| n.node_type);
        let forward_name = self
            .in_declaration_forward_name(source_type.as_deref(), relationship_name)
            .await?;
        let (source_id, relationship_name, target_id) = forward_endpoints(
            forward_name.as_deref(),
            source_id,
            relationship_name,
            target_id,
        );
        crate::db::SqliteStore::relationship_exists_in_tx(
            tx.store_tx(),
            source_id,
            target_id,
            relationship_name,
        )
        .await
        .map_err(|e| {
            NodeServiceError::query_failed(format!("Failed to check existing relationship: {}", e))
        })
    }

    pub async fn create_relationship(
        &self,
        source_id: &str,
        relationship_name: &str,
        target_id: &str,
        edge_data: serde_json::Value,
    ) -> Result<CreatedRelationship, NodeServiceError> {
        // Unified relationship creation - ALL relationships use the `relationship` table
        // The relationship_type field distinguishes between different relationship types
        refuse_author_link(relationship_name)?;

        // Built-in type validation
        let is_builtin = crate::models::schema::is_builtin_relationship(relationship_name);

        if !is_builtin {
            // A declared (custom) relationship's full validation — including
            // the cardinality-one replace on either end — runs against
            // `create_relationship_in_tx`, wrapped in one transaction here so
            // a public, non-tx caller (CLI, agent tools, the daemon RPC
            // surface) gets the same atomicity an invariant Play's
            // `add_relationship` action already gets by calling that method
            // directly. Without this, the replace's evict-then-insert was two
            // separate auto-committed statements: a crash between them left a
            // cardinality-one end with ZERO live edges — worse than the
            // all-or-nothing reject this replaced, and the opposite of the
            // crash-safety this change is meant to provide.
            let service = self.clone();
            let service_for_tx = service.clone();
            let source_id = source_id.to_string();
            let relationship_name = relationship_name.to_string();
            let target_id = target_id.to_string();
            let (created, existed) = service
                .with_transaction({
                    let (source_id, relationship_name, target_id) = (
                        source_id.clone(),
                        relationship_name.clone(),
                        target_id.clone(),
                    );
                    move |tx| {
                        Box::pin(async move {
                            let existed = service_for_tx
                                .named_edge_exists_in_tx(
                                    tx,
                                    &source_id,
                                    &relationship_name,
                                    &target_id,
                                )
                                .await?;
                            let created = service_for_tx
                                .create_relationship_in_tx(
                                    tx,
                                    &source_id,
                                    &relationship_name,
                                    &target_id,
                                    edge_data,
                                )
                                .await?;
                            Ok((created, existed))
                        })
                    }
                })
                .await?;
            // A user's link on a built-in skill is theirs; seeding writes
            // through the transaction twin and never reaches here. A create
            // of an edge already stored changed nothing.
            if !existed {
                service
                    .mark_seeded_links_modified(&relationship_name, &source_id)
                    .await;
            }
            return Ok(created);
        }

        // Another build's fields on this built-in relationship (ADR-082 §2.2).
        // A declared relationship is checked in `write_relationship_in_tx`.
        self.validate_extension_edge_fields(relationship_name, &edge_data)?;

        // A declared (custom) relationship runs this same refusal inside
        // `create_relationship_in_tx`, after its `in` rewrite settles which
        // end is the stored target. `has_child` is exempt, so it skips the
        // lookup on the hot outline path.
        if relationship_name != "has_child" {
            // Both ends must exist: left to the store, a missing one is a
            // foreign-key failure no caller can tell from a fault.
            if !self.node_exists(source_id).await? {
                return Err(NodeServiceError::node_not_found(source_id));
            }
            let target = self
                .get_node(target_id)
                .await?
                .ok_or_else(|| NodeServiceError::node_not_found(target_id))?;
            let accepts_references = self.accepts_inbound_references(&target.node_type).await?;
            Self::refuse_ai_chat_target(relationship_name, &target, accepts_references)?;
        }

        // Built-in type-specific validation. Only a builtin reaches here — a
        // declared (custom) relationship returned early above.
        if relationship_name == "member_of" {
            let target = self
                .get_node(target_id)
                .await?
                .ok_or_else(|| NodeServiceError::node_not_found(target_id))?;
            if !self
                .type_is_a(&target.node_type, crate::models::CoreNodeType::Collection)
                .await?
            {
                return Err(NodeServiceError::invalid_update(format!(
                    "member_of target must be a collection node, got '{}'",
                    target.node_type
                )));
            }
            // Collection hierarchy (collection member_of collection) is a
            // DAG, but nothing enforced it — `a member_of b` + `b member_of a`
            // created a cycle that makes the recursive members walk loop. Reject
            // a hierarchy edge that would close a cycle. Only relevant when the
            // source is itself a collection; a content node has no member_of
            // descendants, so the check is a cheap no-op for ordinary membership.
            let source = self
                .get_node(source_id)
                .await?
                .ok_or_else(|| NodeServiceError::node_not_found(source_id))?;
            if self
                .type_is_a(&source.node_type, crate::models::CoreNodeType::Collection)
                .await?
            {
                self.store
                    .validate_no_member_of_cycle(source_id, target_id)
                    .await
                    .map_err(|e| NodeServiceError::collection_cycle(e.to_string()))?;
            }
        }

        if relationship_name == "has_child" {
            let target = self
                .get_node(target_id)
                .await?
                .ok_or_else(|| NodeServiceError::node_not_found(target_id))?;
            // Both structural rules (ADR-089), as a typed refusal; the
            // triggers back it up on every write path.
            self.store
                .assert_has_child_edges_allowed(&[(source_id, target.id.as_str())])
                .await
                .map_err(NodeServiceError::from_store)?;
        }

        // The outline is single-parent, and every read path assumes it:
        // `get_parent`/`get_parent_id` resolve with `LIMIT 1`, so a second
        // parent does not produce an error — it silently hides one of them
        // and makes which parent a node has depend on row order.
        //
        // A built-in skips the declared-cardinality check below (it has no
        // `SchemaRelationship` to carry `cardinality: One`), so until now
        // nothing rejected the second edge: `relationship create --type
        // has_child` from the CLI, or the agent's `create_relationship`
        // tool, would just add it. Enforce at the service entry point,
        // which every external caller reaches, rather than in each one.
        //
        // Mirrored in `create_relationship_in_tx`. The reparenting paths
        // (`move_node`, `bulk_create_has_child`, `create_parent_edge_in_tx`)
        // do NOT pass through here and need no guard: each is structurally
        // single-parent already — delete-then-insert in one transaction, a
        // skip of already-parented children, or a child created in the same
        // transaction that cannot yet hold a parent.
        if relationship_name == "has_child" {
            if let Some(existing) = self.store.get_parent_id(target_id).await.map_err(|e| {
                NodeServiceError::query_failed(format!("Failed to check existing parent: {e}"))
            })? {
                if existing != source_id {
                    return Err(second_parent_refused(target_id, &existing, source_id));
                }
            }
        }

        // An endpoint the checks above accepted as an unvisited date page has
        // no row yet; the edge's foreign keys need one. A `has_child` source
        // is not checked above, and a date page is the usual parent.
        self.ensure_date_exists(source_id).await?;
        self.ensure_date_exists(target_id).await?;

        // For member_of relationships with auto-order, use the atomic
        // add_to_collection method to prevent race conditions. This ensures the
        // order calculation and relationship creation happen in a single query.
        if relationship_name == "member_of" {
            let has_explicit_order = edge_data
                .as_object()
                .map(|o| o.contains_key("order"))
                .unwrap_or(false);

            if !has_explicit_order {
                // Use atomic add_to_collection for auto-ordered member_of
                let created = self
                    .store
                    .add_to_collection(source_id, target_id, &edge_data)
                    .await
                    .map_err(|e| {
                        NodeServiceError::from_store(e.context("Failed to add to collection"))
                    })?;

                // Emit event if relationship was created (not idempotent hit)
                if let Some((id, merged_props)) = created {
                    self.emit_event(DomainEvent::RelationshipCreated {
                        relationship: crate::db::events::RelationshipEvent::new(
                            id,
                            source_id,
                            target_id,
                            "member_of",
                            merged_props,
                        ),
                    });
                }
                return Ok(CreatedRelationship::plain(
                    source_id,
                    relationship_name,
                    target_id,
                ));
            }
        }

        // Check for existing relationship (idempotency)
        let already_exists = self
            .store
            .relationship_exists(source_id, target_id, relationship_name)
            .await
            .map_err(|e| {
                NodeServiceError::query_failed(format!(
                    "Failed to check existing relationship: {}",
                    e
                ))
            })?;
        if already_exists {
            // Relationship already exists, idempotent success
            return Ok(CreatedRelationship::plain(
                source_id,
                relationship_name,
                target_id,
            ));
        }

        // Auto-ordered `has_child` with no caller-supplied order: the next
        // fractional key MUST be read and written as one atomic unit, or a
        // concurrent reorder can interleave between the read and the write and
        // collide the order key. The store method does the read → compute →
        // write under the store's write guard. (member_of auto-order is likewise handled
        // atomically above via add_to_collection.) Explicit-order has_child and
        // the unordered builtins fall through to the generic path below.
        if relationship_name == "has_child" && edge_data.get("order").is_none() {
            let (order, rel_id) = self
                .store
                .append_child_edge(source_id, target_id)
                .await
                .map_err(|e| {
                    NodeServiceError::from_store(e.context("Failed to append child edge"))
                })?;
            self.refresh_for_rootness(target_id, false, None).await;

            self.emit_event(DomainEvent::RelationshipCreated {
                relationship: crate::db::events::RelationshipEvent::new(
                    rel_id,
                    source_id,
                    target_id,
                    "has_child",
                    serde_json::json!({ "order": order }),
                ),
            });

            return Ok(CreatedRelationship::plain(
                source_id,
                relationship_name,
                target_id,
            ));
        }

        // Remaining relationships carry the caller's edge_data as-is, apart
        // from an explicit `order` (see `normalize_edge_order`): the two
        // auto-ordered builtins (member_of, has_child) returned early above
        // when auto-ordered, and mentions / has_role are unordered. Only a
        // builtin ever reaches here at all — a declared (custom) relationship
        // returned early above, through the transactional
        // `create_relationship_in_tx` path. Builtins normalize a non-object
        // payload to an empty object and carry no declared reverse name (the
        // store derives a builtin's reverse from its forward name).
        let mut final_edge_data =
            serde_json::json!(edge_data.as_object().cloned().unwrap_or_default());
        normalize_edge_order(relationship_name, &mut final_edge_data)?;

        let rel_id = self
            .store
            .create_generic_relationship(
                source_id,
                target_id,
                relationship_name,
                None,
                &final_edge_data,
            )
            .await
            .map_err(|e| {
                NodeServiceError::from_store(e.context("Failed to create relationship"))
            })?;
        if relationship_name == "has_child" {
            self.refresh_for_rootness(target_id, false, None).await;
        }

        self.emit_event(DomainEvent::RelationshipCreated {
            relationship: crate::db::events::RelationshipEvent::new(
                rel_id,
                source_id,
                target_id,
                relationship_name,
                final_edge_data,
            ),
        });

        Ok(CreatedRelationship::plain(
            source_id,
            relationship_name,
            target_id,
        ))
    }

    /// Tx-scoped twin of [`Self::create_relationship`] — the path every
    /// declared-relationship create runs through, and the one invariant rules
    /// with a `relationship_added` trigger are dispatched from, after the edge
    /// lands and inside the same transaction, so a `reject` rolls it back. An
    /// invariant rule's own `add_relationship` action uses
    /// [`Self::create_relationship_in_tx_no_invariant_dispatch`] instead.
    ///
    /// Covers the same validation
    /// (built-in target-type checks, schema-declared custom relationships,
    /// edge-field validation, cardinality-one, the ADR-059 §2 `member_of`
    /// root-only gate) against tx-consistent reads via
    /// `SqliteStore::get_node_in_tx`, since `source_id` is very often the
    /// node this same transaction just inserted.
    ///
    /// Deliberately narrower than `create_relationship` in one way: it does
    /// **not** implement the atomic auto-order paths `add_to_collection` /
    /// `append_child_edge` provide for `member_of` / `has_child` when
    /// `edge_data` omits `order` (their read-current-max-then-write has no
    /// transaction-scoped twin here — see
    /// `SqliteStore::create_generic_relationship_in_tx`'s doc). Save-time
    /// validation (`playbook::validation`) rejects an invariant
    /// `add_relationship` action for either of those two types unless
    /// `edge_data` supplies an explicit `order`, so this method never has to
    /// reject at execution time for that reason — an omission here would be
    /// a validation bug, not a normal runtime outcome.
    pub(crate) async fn create_relationship_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        source_id: &str,
        relationship_name: &str,
        target_id: &str,
        edge_data: serde_json::Value,
    ) -> Result<CreatedRelationship, NodeServiceError> {
        let (created, pending) = self
            .write_relationship_in_tx(tx, source_id, relationship_name, target_id, edge_data)
            .await?;
        self.dispatch_pending_relationship_rules_in_tx(tx, pending)
            .await?;
        Ok(created)
    }

    /// File `node_id` into each collection of `collection_ids` on the caller's
    /// transaction, appending after each collection's current last member.
    /// Any failure (a missing collection, a target that is not a collection)
    /// propagates so the caller's transaction rolls back.
    pub(crate) async fn join_collections_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        node_id: &str,
        collection_ids: &[String],
    ) -> Result<(), NodeServiceError> {
        for collection_id in collection_ids {
            let order =
                crate::db::SqliteStore::get_next_member_order_in_tx(tx.store_tx(), collection_id)
                    .await
                    .map_err(NodeServiceError::from_store)?;
            self.create_relationship_in_tx(
                tx,
                node_id,
                "member_of",
                collection_id,
                serde_json::json!({ "order": order }),
            )
            .await?;
        }
        Ok(())
    }

    /// Link `node_id` to each of `links` on the caller's transaction. The
    /// first edge a rule refuses (an undeclared name, a missing target, a
    /// cardinality or type rule) fails with the pair named, so the caller's
    /// transaction rolls back.
    pub(crate) async fn create_new_relationships_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        node_id: &str,
        links: &[NewNodeLink],
    ) -> Result<(), NodeServiceError> {
        for link in links {
            let relationship = &link.relationship;
            let (source_id, target_id) = if link.new_node_is_target {
                (relationship.target_id.as_str(), node_id)
            } else {
                (node_id, relationship.target_id.as_str())
            };
            self.create_relationship_in_tx(
                tx,
                source_id,
                &relationship.name,
                target_id,
                relationship.edge_data.clone(),
            )
            .await
            .map_err(|e| {
                NodeServiceError::invalid_update(format!(
                    "Cannot link the new node with {}={}: {e}",
                    relationship.name, relationship.target_id
                ))
            })?;
        }
        Ok(())
    }

    /// [`Self::create_relationship_in_tx`] without invariant-rule dispatch,
    /// for an invariant rule's own `add_relationship` action. ADR-060 §2
    /// requires invariant rules to be depth 1 — an invariant action must not
    /// itself trigger further rule evaluation — and, as with
    /// `insert_node_in_tx_no_invariant_dispatch`, that holds by call structure:
    /// nothing reachable from here dispatches. The compiler guards it too:
    /// routing an invariant action to the dispatching variant makes
    /// `execute_actions_in_tx` recursive, which does not compile (E0733)
    /// without a deliberate `Box::pin`.
    pub(crate) async fn create_relationship_in_tx_no_invariant_dispatch(
        &self,
        tx: &NodeServiceTx<'_>,
        source_id: &str,
        relationship_name: &str,
        target_id: &str,
        edge_data: serde_json::Value,
    ) -> Result<CreatedRelationship, NodeServiceError> {
        self.write_relationship_in_tx(tx, source_id, relationship_name, target_id, edge_data)
            .await
            .map(|(created, _)| created)
    }

    /// Run the invariant rules a relationship write deferred, once the whole
    /// write — the new edge and any cardinality-one evictions — has landed,
    /// so every rule reads the relationship as it will commit.
    async fn dispatch_pending_relationship_rules_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        pending: Vec<PendingRelationshipDispatch>,
    ) -> Result<(), NodeServiceError> {
        for PendingRelationshipDispatch { source, event } in pending {
            self.dispatch_invariant_rules_for_relationship_in_tx(tx, &source, event)
                .await?;
        }
        Ok(())
    }

    /// Write a comment's `comment_on` edge on the caller's transaction, with
    /// every check a declared relationship gets. The one writer of the edge:
    /// every other path refuses it ([`refuse_comment_edge`]).
    pub(crate) async fn create_comment_on_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        comment_id: &str,
        target_id: &str,
        edge_data: serde_json::Value,
    ) -> Result<CreatedRelationship, NodeServiceError> {
        self.create_comment_edge_in_tx(
            tx,
            comment_id,
            crate::models::COMMENT_ON,
            target_id,
            edge_data,
        )
        .await
    }

    /// Write a reply's `reply_to` edge to `comment_id` on the caller's
    /// transaction, with every check a declared relationship gets. The one
    /// writer of the edge: every other path refuses it
    /// ([`refuse_comment_edge`]). The caller has checked that `comment_id`
    /// is a comment on a node.
    pub(crate) async fn create_reply_to_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        reply_id: &str,
        comment_id: &str,
    ) -> Result<CreatedRelationship, NodeServiceError> {
        self.create_comment_edge_in_tx(
            tx,
            reply_id,
            crate::models::REPLY_TO,
            comment_id,
            serde_json::json!({}),
        )
        .await
    }

    /// The one writer of a `comment_on` or `reply_to` edge. A comment holds
    /// exactly one of the two, so the edge is refused when `source_id` holds
    /// either already.
    pub(crate) async fn create_comment_edge_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        source_id: &str,
        relationship_name: &str,
        target_id: &str,
        edge_data: serde_json::Value,
    ) -> Result<CreatedRelationship, NodeServiceError> {
        for held in [crate::models::COMMENT_ON, crate::models::REPLY_TO] {
            let edges = crate::db::SqliteStore::get_relationship_edges_from_source_in_tx(
                tx.store_tx(),
                source_id,
                held,
            )
            .await
            .map_err(NodeServiceError::from_store)?;
            if let Some((_, existing)) = edges.first() {
                return Err(NodeServiceError::invalid_update(format!(
                    "Comment '{source_id}' already has a '{held}' edge to '{existing}': a comment \
                     is on one node or replies to one comment, never both and never twice"
                )));
            }
        }
        let (created, pending) = self
            .write_relationship_in_tx_as(
                tx,
                source_id,
                relationship_name,
                target_id,
                edge_data,
                true,
            )
            .await?;
        self.dispatch_pending_relationship_rules_in_tx(tx, pending)
            .await?;
        Ok(created)
    }

    /// The write half of [`Self::create_relationship_in_tx`]: validates and
    /// stores the edge, and returns — undispatched — the invariant-rule
    /// dispatch each edge it added or evicted is owed.
    async fn write_relationship_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        source_id: &str,
        relationship_name: &str,
        target_id: &str,
        edge_data: serde_json::Value,
    ) -> Result<(CreatedRelationship, Vec<PendingRelationshipDispatch>), NodeServiceError> {
        self.write_relationship_in_tx_as(
            tx,
            source_id,
            relationship_name,
            target_id,
            edge_data,
            false,
        )
        .await
    }

    /// Refuse a skill's `replaces` link that would make a chain: a skill that
    /// replaces itself, one that replaces a skill which itself replaces
    /// another, and one that is itself replaced. A reader swaps a replaced
    /// skill for its replacement once, so a chain would hand over a skill
    /// that is replaced in turn.
    async fn refuse_replacement_chain_in_tx(
        tx: &NodeServiceTx<'_>,
        source_id: &str,
        target_id: &str,
    ) -> Result<(), NodeServiceError> {
        let replaces = crate::models::SKILL_REPLACES;
        if source_id == target_id {
            return Err(NodeServiceError::invalid_update(format!(
                "Skill '{source_id}' cannot replace itself"
            )));
        }
        let target_replaces = crate::db::SqliteStore::get_relationship_edges_from_source_in_tx(
            tx.store_tx(),
            target_id,
            replaces,
        )
        .await
        .map_err(NodeServiceError::from_store)?;
        if let Some((_, replaced)) = target_replaces.first() {
            return Err(NodeServiceError::invalid_update(format!(
                "Skill '{target_id}' replaces skill '{replaced}', so it cannot itself be \
                 replaced: a replaced skill is never a replacement. Make '{source_id}' replace \
                 '{replaced}' instead"
            )));
        }
        let source_replaced_by = crate::db::SqliteStore::get_relationship_edges_into_target_in_tx(
            tx.store_tx(),
            source_id,
            replaces,
        )
        .await
        .map_err(NodeServiceError::from_store)?;
        if let Some((_, replacing, _)) = source_replaced_by.first() {
            return Err(NodeServiceError::invalid_update(format!(
                "Skill '{source_id}' is replaced by skill '{replacing}', so it cannot replace \
                 another: a replaced skill is never a replacement"
            )));
        }
        Ok(())
    }

    /// [`Self::write_relationship_in_tx`], where `comment_writer` marks the
    /// comment operations, the one writer of a `comment_on` edge.
    async fn write_relationship_in_tx_as(
        &self,
        tx: &NodeServiceTx<'_>,
        source_id: &str,
        relationship_name: &str,
        target_id: &str,
        edge_data: serde_json::Value,
        comment_writer: bool,
    ) -> Result<(CreatedRelationship, Vec<PendingRelationshipDispatch>), NodeServiceError> {
        refuse_author_link(relationship_name)?;
        let is_builtin = crate::models::schema::is_builtin_relationship(relationship_name);

        // A write through an `in` declaration's name is stored as the forward
        // edge — see `in_declaration_forward_name`. Everything below then
        // validates and stores the forward spelling.
        let source_type = if is_builtin {
            None
        } else {
            Self::get_node_in_tx_or_virtual_date(tx, source_id)
                .await?
                .map(|n| n.node_type)
        };
        let forward_name = self
            .in_declaration_forward_name(source_type.as_deref(), relationship_name)
            .await?;
        let requested_name = relationship_name;
        let (source_id, relationship_name, target_id) = forward_endpoints(
            forward_name.as_deref(),
            source_id,
            relationship_name,
            target_id,
        );
        if !comment_writer {
            refuse_comment_edge(relationship_name)?;
        }

        // Another build's fields on the stored relationship (ADR-082 §2.2).
        self.validate_extension_edge_fields(relationship_name, &edge_data)?;

        // Parity with `create_relationship`: a built-in edge (other than the
        // outline's `has_child`) to a node that does not exist is a missing
        // node, not the store's foreign-key failure.
        if is_builtin
            && relationship_name != "has_child"
            && Self::get_node_in_tx_or_virtual_date(tx, source_id)
                .await?
                .is_none()
        {
            return Err(NodeServiceError::node_not_found(source_id));
        }
        let target = Self::get_node_in_tx_or_virtual_date(tx, target_id).await?;
        if is_builtin && relationship_name != "has_child" && target.is_none() {
            return Err(NodeServiceError::node_not_found(target_id));
        }
        if let Some(target) = target {
            let accepts_references = crate::db::SqliteStore::accepts_inbound_references_in_tx(
                tx.store_tx(),
                &target.node_type,
            )
            .await
            .map_err(NodeServiceError::from_store)?;
            // The rule keeps other nodes from referencing a chat. A chat and
            // its messages are on the inside of it: a message's record of
            // what its turn wrote, looked up or asked to delete may point at
            // a chat or a message (ADR-088 §3), or a delete of one could be
            // asked for and never confirmed.
            //
            // Only a declared relationship is such a record: a builtin edge
            // (a mention) to a chat is refused whatever its source. The
            // source is read only when the target would be refused.
            let from_inside = if accepts_references || is_builtin {
                false
            } else {
                match Self::get_node_in_tx_or_virtual_date(tx, source_id).await? {
                    Some(source) => !crate::db::SqliteStore::accepts_inbound_references_in_tx(
                        tx.store_tx(),
                        &source.node_type,
                    )
                    .await
                    .map_err(NodeServiceError::from_store)?,
                    None => false,
                }
            };
            Self::refuse_ai_chat_target(
                relationship_name,
                &target,
                accepts_references || from_inside,
            )?;
        }

        // See `create_relationship` — a declared relationship's instance edge
        // must carry its declaration's reverse name, or the column lands NULL.
        let mut declared_reverse_name: Option<String> = None;

        // Cardinality-one replace's evictions, gathered below (custom
        // relationships only — always `None` for a builtin) but not yet
        // performed — see the comment at the gathering site for why eviction
        // must wait until after the new edge is inserted.
        let mut evict_after_insert: Option<(Vec<String>, Vec<String>)> = None;

        // The forward source of a declared relationship, for the invariant
        // dispatch this edge is owed. Always `None` for a builtin — see
        // `dispatch_invariant_rules_for_relationship_in_tx` for why.
        let mut dispatch_source: Option<Node> = None;

        if is_builtin {
            if relationship_name == "member_of" {
                let target = crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), target_id)
                    .await
                    .map_err(NodeServiceError::from_store)?
                    .ok_or_else(|| NodeServiceError::node_not_found(target_id))?;
                let target_is_collection = crate::db::SqliteStore::type_is_a_in_tx(
                    tx.store_tx(),
                    &target.node_type,
                    crate::models::CoreNodeType::Collection,
                )
                .await
                .map_err(NodeServiceError::from_store)?;
                if !target_is_collection {
                    return Err(NodeServiceError::invalid_update(format!(
                        "member_of target must be a collection node, got '{}'",
                        target.node_type
                    )));
                }
                let source = crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), source_id)
                    .await
                    .map_err(NodeServiceError::from_store)?
                    .ok_or_else(|| NodeServiceError::node_not_found(source_id))?;
                let source_is_collection = crate::db::SqliteStore::type_is_a_in_tx(
                    tx.store_tx(),
                    &source.node_type,
                    crate::models::CoreNodeType::Collection,
                )
                .await
                .map_err(NodeServiceError::from_store)?;
                if source_is_collection {
                    crate::db::SqliteStore::validate_no_member_of_cycle_in_tx(
                        tx.store_tx(),
                        source_id,
                        target_id,
                    )
                    .await
                    .map_err(|e| NodeServiceError::collection_cycle(e.to_string()))?;
                }
            }

            // Single-parent, same as the non-tx twin. An invariant Play's
            // `add_relationship` action reaches this path, so leaving it out
            // would make the guard's own rationale — enforce where every
            // surface converges — false for the one surface that runs in a
            // transaction.
            if relationship_name == "has_child" {
                let target = Self::get_node_in_tx_or_virtual_date(tx, target_id)
                    .await?
                    .ok_or_else(|| NodeServiceError::node_not_found(target_id))?;
                crate::db::SqliteStore::assert_has_child_edges_allowed_in_tx(
                    tx.store_tx(),
                    &[(source_id, target.id.as_str())],
                )
                .await
                .map_err(NodeServiceError::from_store)?;
                if let Some(existing) =
                    crate::db::SqliteStore::get_parent_id_in_tx(tx.store_tx(), target_id)
                        .await
                        .map_err(|e| {
                            NodeServiceError::query_failed(format!(
                                "Failed to check existing parent: {e}"
                            ))
                        })?
                {
                    if existing != source_id {
                        return Err(second_parent_refused(target_id, &existing, source_id));
                    }
                }
            }
        } else {
            let source = Self::get_node_in_tx_or_virtual_date(tx, source_id)
                .await?
                .ok_or_else(|| NodeServiceError::node_not_found(source_id))?;

            if crate::models::CoreNodeType::Schema.is_exactly(&source.node_type) {
                return Err(NodeServiceError::invalid_update(format!(
                    "'{}' is a schema node; typed relationships between schemas are declarations \
                     — declare them via update_schema, not create_relationship",
                    source_id
                )));
            }

            let schema_id = &source.node_type;
            // A rewritten `in` write must land on the forward declaration that
            // mirrors it. Schema save enforces the pairing, so this only
            // catches a pair broken below it — `set_schema_relationships`
            // (which Play actions call) writes declarations unvalidated.
            // Storing under anything else (an undeclared name, another `in`,
            // a forward naming a different reverse) would reintroduce a second
            // storage shape. Report it in the caller's own terms.
            let resolved = self
                .resolve_declared_relationship(schema_id, relationship_name)
                .await;
            let (relationship, declared_owners) = match (&forward_name, resolved) {
                (None, resolved) => resolved?,
                (Some(_), Ok((rel, owners)))
                    if rel.direction == crate::models::schema::RelationshipDirection::Out
                        && rel.reverse_name == requested_name =>
                {
                    (rel, owners)
                }
                (Some(_), _) => {
                    return Err(NodeServiceError::invalid_update(format!(
                        "'{}' on '{}' is the inbound view of '{}.{}', which '{}' does not \
                         declare as an outbound relationship naming it back",
                        requested_name,
                        source_type.as_deref().unwrap_or_default(),
                        schema_id,
                        relationship_name,
                        schema_id
                    )));
                }
            };

            declared_reverse_name = Some(relationship.reverse_name.clone());

            let target = Self::get_node_in_tx_or_virtual_date(tx, target_id)
                .await?
                .ok_or_else(|| NodeServiceError::node_not_found(target_id))?;

            // A relationship declared with no target type reaches any node, a
            // schema included: a chat message's `wrote` edge points at the
            // schema its turn created. So does one declared to target schema
            // nodes themselves: a skill's `applies_to`. Either is an instance
            // edge, told apart from a declaration by its source, which is not
            // a schema. A relationship that names any other target type never
            // reaches a schema node.
            if crate::models::CoreNodeType::Schema.is_exactly(&target.node_type)
                && relationship
                    .target_type
                    .as_deref()
                    .is_some_and(|t| !crate::models::CoreNodeType::Schema.is_exactly(t))
            {
                return Err(NodeServiceError::invalid_update(format!(
                    "'{}' is a schema node; typed relationships between schemas are declarations \
                     — declare them via update_schema, not create_relationship",
                    target_id
                )));
            }

            if let Some(expected_type) = &relationship.target_type {
                // A subtype satisfies its ancestor's declared target type
                // (ADR-078): `task.blocks` targets `task`, and an `issue` IS a
                // task, so an issue is a legal target. Comparing the concrete
                // type alone made an inherited relationship undeclarable from
                // one subtype to another.
                if !self
                    .type_satisfies(&target.node_type, expected_type)
                    .await?
                {
                    // The declaration's own description says what the
                    // relationship is for, which is what a caller who
                    // picked the wrong type needs to read.
                    let purpose = relationship
                        .description
                        .as_deref()
                        .map(|d| format!(": {d}"))
                        .unwrap_or_default();
                    return Err(NodeServiceError::invalid_update(format!(
                        "Target node type '{}' doesn't match expected type '{}' for relationship '{}'{}",
                        target.node_type, expected_type, relationship_name, purpose
                    )));
                }
            }

            if let Some(edge_fields) = relationship.edge_fields.as_deref() {
                validate_edge_data_against_fields(&edge_data, edge_fields, relationship_name)?;
            }

            if relationship_name == crate::models::SKILL_REPLACES
                && crate::db::SqliteStore::type_is_a_in_tx(
                    tx.store_tx(),
                    &source.node_type,
                    crate::models::CoreNodeType::Skill,
                )
                .await
                .map_err(NodeServiceError::from_store)?
            {
                Self::refuse_replacement_chain_in_tx(tx, source_id, target_id).await?;
            }

            // Replace semantics for cardinality 'one' — see the non-tx twin
            // in `create_relationship` for the full rationale (agreement
            // between forward/reverse enforcement, and why an add-then-remove
            // reassignment needs the add half to evict the prior edge rather
            // than fail). This only GATHERS which edges to evict — the
            // actual eviction happens AFTER the new edge is inserted below,
            // not here. Evicting first would mean `remove_relationship_in_tx`'s
            // required-relationship last-edge check counts `source_id`'s
            // edges for this relationship type while it still has exactly
            // the one about to be replaced (cardinality: One guarantees at
            // most one), so it would ALWAYS conclude "this is the last
            // edge" and reject — even though a replacement is about to land
            // in the very same transaction and the invariant would never
            // actually be violated. Reject-first was tried and confirmed
            // broken by review: a `cardinality: One` relationship that is
            // ALSO `required: true` could never be reassigned at all. Insert
            // first, then evict: at that point `source_id` briefly holds
            // both edges, so the required-check correctly sees more than
            // one and evicts the old one cleanly. The store's unique index
            // is on `(in_node, out_node, relationship_type)`, not
            // `(out_node, relationship_type)`, so briefly holding both is
            // not a constraint violation — and it is invisible to any
            // reader outside this transaction regardless. Inserting first
            // helps only the source's own count: the evicted edge's old
            // TARGET loses an inbound edge the insert does not replace, so
            // when that was its last qualifying edge of a required `in`
            // declaration, the target-side guard rejects the eviction and
            // the whole create rolls back — the same trap as the reverse
            // case below.
            let mut forward_targets_to_evict: Vec<String> = Vec::new();
            if relationship.cardinality == crate::models::schema::RelationshipCardinality::One {
                let existing_edges =
                    crate::db::SqliteStore::get_relationship_edges_from_source_in_tx(
                        tx.store_tx(),
                        source_id,
                        relationship_name,
                    )
                    .await
                    .map_err(|e| {
                        NodeServiceError::query_failed(format!(
                            "Failed to check cardinality: {}",
                            e
                        ))
                    })?;
                for (_, existing_target_id) in existing_edges {
                    if existing_target_id == target_id {
                        continue;
                    }
                    forward_targets_to_evict.push(existing_target_id);
                }
            }

            // Reverse cardinality — see the non-tx twin in `create_relationship`
            // for why this is needed alongside the forward check above, and
            // for why matches are scoped to the declaring schema (two schemas
            // may share a forward name toward the same target type as
            // logically distinct relationships). Also gather-only, for
            // symmetry with the forward case — though the source-side
            // required-relationship trap above is specific to the forward
            // direction: an evicted
            // reverse-side edge belongs to a DIFFERENT node than the one
            // gaining the new edge, so inserting first cannot help it the
            // same way (that node's own edge count is genuinely unaffected
            // by this insert), and a real "last required edge" there
            // correctly stays rejected either way.
            let mut reverse_sources_to_evict: Vec<String> = Vec::new();
            if relationship.reverse_cardinality
                == crate::models::schema::RelationshipCardinality::One
            {
                // Reuses the owners map `resolve_declared_relationship` above
                // already built for this same `schema_id` rather than paying
                // for a second full-chain `resolve_relationships` call while
                // this write transaction is still open.
                let declaring_type = declared_owners
                    .get(relationship_name)
                    .cloned()
                    .unwrap_or_else(|| schema_id.clone());

                let existing_edges =
                    crate::db::SqliteStore::get_relationship_edges_into_target_in_tx(
                        tx.store_tx(),
                        target_id,
                        relationship_name,
                    )
                    .await
                    .map_err(|e| {
                        NodeServiceError::query_failed(format!(
                            "Failed to check reverse cardinality: {}",
                            e
                        ))
                    })?;

                for (_, existing_source_id, existing_source_type) in existing_edges {
                    if existing_source_id == source_id {
                        continue;
                    }
                    if !self
                        .source_resolves_relationship_to(
                            &existing_source_type,
                            relationship_name,
                            &declaring_type,
                        )
                        .await?
                    {
                        continue;
                    }
                    reverse_sources_to_evict.push(existing_source_id);
                }
            }

            evict_after_insert = Some((forward_targets_to_evict, reverse_sources_to_evict));
            dispatch_source = Some(source);
        }

        // Idempotency check (mirrors `create_relationship`'s generic path;
        // the auto-order `member_of`/`has_child` short-circuits are
        // deliberately not reproduced here — see this method's doc).
        let already_exists = crate::db::SqliteStore::relationship_exists_in_tx(
            tx.store_tx(),
            source_id,
            target_id,
            relationship_name,
        )
        .await
        .map_err(|e| {
            NodeServiceError::query_failed(format!("Failed to check existing relationship: {}", e))
        })?;
        if already_exists {
            return Ok((
                CreatedRelationship::plain(source_id, relationship_name, target_id),
                Vec::new(),
            ));
        }

        let mut final_edge_data = if is_builtin {
            serde_json::json!(edge_data.as_object().cloned().unwrap_or_default())
        } else {
            edge_data.clone()
        };
        if is_builtin {
            normalize_edge_order(relationship_name, &mut final_edge_data)?;
        }

        // An endpoint accepted above as an unvisited date page has no row
        // yet; the edge's foreign keys need one.
        self.ensure_date_exists_in_tx(tx, source_id).await?;
        self.ensure_date_exists_in_tx(tx, target_id).await?;

        let rel_id = crate::db::SqliteStore::create_generic_relationship_in_tx(
            tx.store_tx(),
            source_id,
            target_id,
            relationship_name,
            declared_reverse_name.as_deref(),
            &final_edge_data,
        )
        .await
        .map_err(|e| NodeServiceError::from_store(e.context("Failed to create relationship")))?;
        if relationship_name == "has_child" {
            self.refresh_for_rootness_in_tx(tx, target_id, false, None)
                .await?;
        }

        let created = DomainEvent::RelationshipCreated {
            relationship: crate::db::events::RelationshipEvent::new(
                rel_id,
                source_id,
                target_id,
                relationship_name,
                final_edge_data,
            ),
        };
        self.emit_event_in_tx(tx, created.clone());

        // Now that the new edge is durably inserted (above), evict whatever
        // cardinality-one replace gathered earlier — see the gathering
        // site's comment for why this must happen AFTER the insert rather
        // than before it. Each eviction is reported back so the caller can
        // tell a plain create from a reassignment.
        let mut replaced = Vec::new();
        let mut pending = Vec::new();
        if let Some(source) = dispatch_source {
            pending.push(PendingRelationshipDispatch {
                source,
                event: created,
            });
        }
        if let Some((forward_targets_to_evict, reverse_sources_to_evict)) = evict_after_insert {
            for existing_target_id in forward_targets_to_evict {
                pending.extend(
                    self.delete_relationship_edge_in_tx(
                        tx,
                        source_id,
                        relationship_name,
                        &existing_target_id,
                    )
                    .await?,
                );
                replaced.push(StoredEdge::new(
                    source_id,
                    relationship_name,
                    &existing_target_id,
                ));
            }
            for existing_source_id in reverse_sources_to_evict {
                pending.extend(
                    self.delete_relationship_edge_in_tx(
                        tx,
                        &existing_source_id,
                        relationship_name,
                        target_id,
                    )
                    .await?,
                );
                replaced.push(StoredEdge::new(
                    &existing_source_id,
                    relationship_name,
                    target_id,
                ));
            }
        }

        Ok((
            CreatedRelationship {
                edge: StoredEdge::new(source_id, relationship_name, target_id),
                replaced,
            },
            pending,
        ))
    }

    /// Closes the gap `SqliteStore::merge_nodes_in_tx` cannot close on its
    /// own: that store-level step re-points every edge touching the merge's
    /// loser onto the survivor with no notion of a declared relationship's
    /// `cardinality`/`reverse_cardinality` (schema resolution lives here, in
    /// `NodeService`, not the store). When survivor and loser each held
    /// their own compliant edge of the same `cardinality: One` (or
    /// `reverse_cardinality: One`) relationship toward *different* targets,
    /// the repoint leaves the survivor with two live edges where the schema
    /// allows at most one.
    ///
    /// Called by [`Self::merge_nodes`] immediately after
    /// `SqliteStore::merge_nodes_in_tx` returns, in the same transaction,
    /// with that call's `repointed_edges`. For each repointed edge whose
    /// declared relationship is cardinality-one on the end the survivor now
    /// occupies, evicts that edge — the one just re-pointed from the loser —
    /// via [`Self::remove_relationship_in_tx`], the same eviction primitive
    /// `create_relationship_in_tx`'s replace semantics use, keeping the
    /// survivor's own pre-existing edge intact. Mirrors that method's gather
    /// logic but does not need its "insert first, evict after" ordering
    /// trick — the repoint has already landed, so a `required` relationship's
    /// last-edge check sees both edges and cannot mistake this eviction for
    /// removing the last one.
    ///
    /// Built-in relationship types (`has_child`, `mentions`, `member_of`,
    /// `has_role`) carry no declared cardinality and are skipped — `has_child`
    /// single-parent is a separate, structural guarantee untouched by this,
    /// and remains its own pre-existing gap (independent of this method):
    /// a repoint can still hand a survivor two `has_child` parents when
    /// each already had a different one, since that collision isn't caught
    /// by the store's raw unique-index check either (different `in_node`
    /// values, same `out_node`).
    ///
    /// **Either branch can abort the whole merge.** The forward branch's
    /// source-side check counts the survivor's OWN edges, which the repoint
    /// has already grown to two, so it can never fire (see above) — but the
    /// evicted edge's target is a different node, and if that edge is its
    /// last qualifying inbound edge of a `required: true` `in` declaration,
    /// the target-side guard rejects the eviction just as described below. The
    /// reverse branch's eviction target is a DIFFERENT node (the repointed
    /// edge's `source_id`, e.g. the loser's own former counterpart), and
    /// that node's edge count is genuinely unaffected by the repoint: if
    /// this is its only edge of a relationship that is ALSO `required: true`
    /// on its schema, [`Self::remove_relationship_in_tx`]'s last-edge guard
    /// rejects the eviction, and that `Err` propagates out of this method,
    /// out of `merge_nodes`'s `with_transaction` closure, and rolls back the
    /// ENTIRE merge — not just this one edge. This is intentional, not a
    /// bug: the conflict is real and irreconcilable (keeping the edge
    /// violates the survivor's `reverse_cardinality: One`; evicting it
    /// violates the source's `required: true`), so failing the merge closed
    /// is the only safe outcome, and it needs no special handling here — the
    /// existing transaction rollback (verified atomic; see
    /// `SqliteStore::with_transaction`) already leaves the database exactly
    /// as it was before the merge was attempted. Exactly mirrors
    /// `create_relationship_in_tx`'s own reverse-cardinality eviction, which
    /// has the identical trap by the same design (see its doc comment).
    ///
    /// Returns the number of repointed edges evicted here, so the caller can
    /// fold them into the merge's overall `edges_dropped` count (and subtract
    /// them from `edges_repointed`, since they did not end up surviving).
    pub(crate) async fn enforce_cardinality_after_merge_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        survivor_id: &str,
        repointed_edges: &[(String, String, String)],
    ) -> Result<u32, NodeServiceError> {
        let mut evicted = 0u32;
        // Cached lazily — only needed once a forward-cardinality edge is seen.
        let mut survivor_node_type: Option<String> = None;

        for (relationship_type, source_id, target_id) in repointed_edges {
            if crate::models::schema::is_builtin_relationship(relationship_type) {
                continue;
            }

            // Forward end: this repointed edge now originates from the
            // survivor. A declared `cardinality: One` means the survivor may
            // hold at most one edge of this type — if the repoint gave it a
            // second (its own pre-existing edge, plus this one from the
            // loser), evict this one.
            if source_id == survivor_id {
                if survivor_node_type.is_none() {
                    let survivor =
                        crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), survivor_id)
                            .await
                            .map_err(NodeServiceError::from_store)?
                            .ok_or_else(|| NodeServiceError::node_not_found(survivor_id))?;
                    survivor_node_type = Some(survivor.node_type);
                }
                let schema_id = survivor_node_type.as_deref().unwrap_or_default();

                let relationship = match self
                    .resolve_declared_relationship(schema_id, relationship_type)
                    .await
                {
                    // Owners map unused on this branch — only the reverse
                    // branch below needs it, to resolve the declaring schema
                    // for a `reverse_cardinality: One` collision check.
                    Ok((rel, _owners)) => rel,
                    // Not a declared relationship on this schema (e.g. the
                    // schema changed since the edge was created) — nothing to
                    // enforce here.
                    Err(NodeServiceError::InvalidUpdate(_)) => continue,
                    Err(e) => return Err(e),
                };

                if relationship.cardinality == crate::models::schema::RelationshipCardinality::One {
                    let existing_edges =
                        crate::db::SqliteStore::get_relationship_edges_from_source_in_tx(
                            tx.store_tx(),
                            survivor_id,
                            relationship_type,
                        )
                        .await
                        .map_err(NodeServiceError::from_store)?;

                    let collides = existing_edges
                        .iter()
                        .any(|(_, existing_target)| existing_target != target_id);
                    if collides {
                        self.remove_relationship_in_tx_no_invariant_dispatch(
                            tx,
                            source_id,
                            relationship_type,
                            target_id,
                        )
                        .await?;
                        evicted += 1;
                        continue;
                    }
                }
            }

            // Reverse end: this repointed edge now targets the survivor. A
            // declared `reverse_cardinality: One` means the survivor may be
            // the target of at most one edge of this type (from the
            // declaring schema's sources) — if the repoint gave it a second,
            // evict this one.
            if target_id == survivor_id {
                // Same resolver `create_relationship_in_tx` uses for a
                // relationship's source (see its own call site) — a plain
                // `get_node_in_tx` would silently skip enforcement for a
                // not-yet-persisted virtual node instead of resolving it.
                let Some(source) = Self::get_node_in_tx_or_virtual_date(tx, source_id).await?
                else {
                    continue;
                };

                let (relationship, owners) = match self
                    .resolve_declared_relationship(&source.node_type, relationship_type)
                    .await
                {
                    Ok(found) => found,
                    Err(NodeServiceError::InvalidUpdate(_)) => continue,
                    Err(e) => return Err(e),
                };

                if relationship.reverse_cardinality
                    == crate::models::schema::RelationshipCardinality::One
                {
                    // Reuses the owners map `resolve_declared_relationship`
                    // above already built for this same `source.node_type`
                    // rather than paying for a second full-chain
                    // `resolve_relationships` call while this write
                    // transaction is still open — same rationale as
                    // `create_relationship_in_tx`'s identical reuse.
                    let declaring_type = owners
                        .get(relationship_type)
                        .cloned()
                        .unwrap_or_else(|| source.node_type.clone());

                    let existing_edges =
                        crate::db::SqliteStore::get_relationship_edges_into_target_in_tx(
                            tx.store_tx(),
                            survivor_id,
                            relationship_type,
                        )
                        .await
                        .map_err(NodeServiceError::from_store)?;

                    let mut collides = false;
                    for (_, existing_source_id, existing_source_type) in &existing_edges {
                        if existing_source_id == source_id {
                            continue;
                        }
                        if !self
                            .source_resolves_relationship_to(
                                existing_source_type,
                                relationship_type,
                                &declaring_type,
                            )
                            .await?
                        {
                            continue;
                        }
                        collides = true;
                        break;
                    }

                    if collides {
                        self.remove_relationship_in_tx_no_invariant_dispatch(
                            tx,
                            source_id,
                            relationship_type,
                            target_id,
                        )
                        .await?;
                        evicted += 1;
                    }
                }
            }
        }

        Ok(evicted)
    }

    /// Tx-scoped twin of [`Self::delete_relationship`]. Reproduces the
    /// required-relationship last-edge protection via tx-consistent reads,
    /// then dispatches invariant rules with a `relationship_removed` trigger
    /// inside the same transaction. An invariant rule's own
    /// `remove_relationship` action uses
    /// [`Self::remove_relationship_in_tx_no_invariant_dispatch`] instead.
    pub(crate) async fn remove_relationship_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        source_id: &str,
        relationship_name: &str,
        target_id: &str,
    ) -> Result<(), NodeServiceError> {
        let pending = self
            .delete_relationship_edge_in_tx(tx, source_id, relationship_name, target_id)
            .await?;
        self.dispatch_pending_relationship_rules_in_tx(tx, pending.into_iter().collect())
            .await
    }

    /// [`Self::remove_relationship_in_tx`] without invariant-rule dispatch —
    /// the removal twin of
    /// [`Self::create_relationship_in_tx_no_invariant_dispatch`], for an
    /// invariant rule's own `remove_relationship` action, and for a merge's
    /// cardinality repair: a merge re-points edges below this layer, so
    /// dispatching for its evictions alone would fire rules for some of the
    /// merge's edge changes and not the ones that actually move membership.
    pub(crate) async fn remove_relationship_in_tx_no_invariant_dispatch(
        &self,
        tx: &NodeServiceTx<'_>,
        source_id: &str,
        relationship_name: &str,
        target_id: &str,
    ) -> Result<(), NodeServiceError> {
        self.delete_relationship_edge_in_tx(tx, source_id, relationship_name, target_id)
            .await
            .map(|_| ())
    }

    /// The write half of [`Self::remove_relationship_in_tx`]: validates and
    /// deletes the edge, and returns — undispatched — the invariant-rule
    /// dispatch its removal is owed, if any. Removing an edge that does not
    /// exist is a no-op and owes none: nothing was removed for a rule to veto.
    async fn delete_relationship_edge_in_tx(
        &self,
        tx: &NodeServiceTx<'_>,
        source_id: &str,
        relationship_name: &str,
        target_id: &str,
    ) -> Result<Option<PendingRelationshipDispatch>, NodeServiceError> {
        refuse_author_link(relationship_name)?;
        let is_builtin = crate::models::schema::is_builtin_relationship(relationship_name);

        // Same forward spelling the create path stored — see
        // `in_declaration_forward_name`.
        let source_type = if is_builtin {
            None
        } else {
            crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), source_id)
                .await
                .map_err(NodeServiceError::from_store)?
                .map(|n| n.node_type)
        };
        let forward_name = self
            .in_declaration_forward_name(source_type.as_deref(), relationship_name)
            .await?;
        let (source_id, relationship_name, target_id) = forward_endpoints(
            forward_name.as_deref(),
            source_id,
            relationship_name,
            target_id,
        );
        refuse_comment_edge(relationship_name)?;

        // The forward source, for the invariant dispatch this removal is
        // owed — see the same variable in `write_relationship_in_tx`.
        let mut dispatch_source: Option<Node> = None;

        if !is_builtin {
            if let Some(source) = crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), source_id)
                .await
                .map_err(NodeServiceError::from_store)?
            {
                if crate::models::CoreNodeType::Schema.is_exactly(&source.node_type) {
                    return Err(NodeServiceError::invalid_update(format!(
                        "'{}' is a schema node; '{}' is a relationship declaration — \
                         remove it via update_schema, not delete_relationship",
                        source_id, relationship_name
                    )));
                }
                // Chain-aware (ADR-078): an inherited `required: true`
                // relationship (declared on an ancestor, not redeclared on
                // this subtype) still gets last-edge protection — the same
                // merged set `resolve_declared_relationship` resolves against
                // on the create side. `required` is an outbound-declaration
                // property, so only a `direction: out` relationship counts.
                let (relationships, _) = self.resolve_relationships(&source.node_type).await?;
                let is_required = relationships
                    .iter()
                    .find(|r| r.name == relationship_name)
                    .map(|r| {
                        r.required == Some(true)
                            && r.direction == crate::models::schema::RelationshipDirection::Out
                    })
                    .unwrap_or(false);
                if is_required {
                    let edge_exists = crate::db::SqliteStore::relationship_exists_in_tx(
                        tx.store_tx(),
                        source_id,
                        target_id,
                        relationship_name,
                    )
                    .await
                    .map_err(|e| {
                        NodeServiceError::query_failed(format!(
                            "Failed to check relationship existence: {}",
                            e
                        ))
                    })?;
                    let total = crate::db::SqliteStore::check_relationship_exists_in_tx(
                        tx.store_tx(),
                        source_id,
                        relationship_name,
                    )
                    .await
                    .map_err(|e| {
                        NodeServiceError::query_failed(format!(
                            "Failed to count relationship edges: {}",
                            e
                        ))
                    })?;
                    if edge_exists && total <= 1 {
                        return Err(NodeServiceError::invalid_update(format!(
                            "Relationship '{}' is required and this is its last edge; add another target before removing this one",
                            relationship_name
                        )));
                    }
                }
                dispatch_source = Some(source);
            }
            // Target end: a required `in` declaration on the target's schema.
            if let Some(target) = crate::db::SqliteStore::get_node_in_tx(tx.store_tx(), target_id)
                .await
                .map_err(NodeServiceError::from_store)?
            {
                let declarations = self
                    .required_in_declarations(&target.node_type, relationship_name)
                    .await?;
                if !declarations.is_empty() {
                    let inbound_edges: Vec<(String, String)> =
                        crate::db::SqliteStore::get_relationship_edges_into_target_in_tx(
                            tx.store_tx(),
                            target_id,
                            relationship_name,
                        )
                        .await
                        .map_err(NodeServiceError::from_store)?
                        .into_iter()
                        .map(|(_, id, node_type)| (id, node_type))
                        .collect();
                    self.ensure_not_last_required_in_edge(
                        &declarations,
                        target_id,
                        source_id,
                        &inbound_edges,
                    )
                    .await?;
                }
            }
        }

        let rel_id = crate::db::SqliteStore::get_relationship_id_in_tx(
            tx.store_tx(),
            source_id,
            target_id,
            relationship_name,
        )
        .await
        .map_err(|e| {
            NodeServiceError::query_failed(format!("Failed to get relationship ID: {}", e))
        })?;

        crate::db::SqliteStore::delete_generic_relationship_in_tx(
            tx.store_tx(),
            source_id,
            target_id,
            relationship_name,
        )
        .await
        .map_err(|e| NodeServiceError::from_store(e.context("Failed to delete relationship")))?;
        if relationship_name == "has_child" && rel_id.is_some() {
            self.refresh_for_rootness_in_tx(tx, target_id, true, Some(source_id))
                .await?;
        }

        let Some(id) = rel_id else {
            return Ok(None);
        };
        let deleted = DomainEvent::RelationshipDeleted {
            id,
            from_id: crate::db::events::node_thing(source_id),
            to_id: crate::db::events::node_thing(target_id),
            relationship_type: relationship_name.to_string(),
        };
        self.emit_event_in_tx(tx, deleted.clone());

        Ok(dispatch_source.map(|source| PendingRelationshipDispatch {
            source,
            event: deleted,
        }))
    }

    /// Bulk-create `member_of` edges AND emit a `RelationshipCreated` event for
    /// each newly created edge, so every event subscriber learns of them.
    ///
    /// The raw `store.bulk_add_to_collections` inserts the rows directly and
    /// emits nothing, so without this no subscriber learns of the edges: not
    /// other windows, not CLI watchers, not a host that mirrors changes.
    /// Routing the batch importer's collection assignment through here puts
    /// each membership on the exact same event path as
    /// [`Self::create_relationship`], so bulk import and single-file import
    /// notify subscribers identically. Returns the number of edges actually
    /// created (idempotent hits are skipped and not re-emitted).
    pub async fn bulk_add_to_collections_notify(
        &self,
        memberships: &[(String, String)],
    ) -> Result<usize, NodeServiceError> {
        let created = self
            .store
            .bulk_add_to_collections(memberships)
            .await
            .map_err(NodeServiceError::from_store)?;

        // The domain-event broadcast channel is bounded
        // (`DOMAIN_EVENT_CHANNEL_CAPACITY`). A large import can create more
        // `member_of` edges than the buffer holds; emitting them all in a tight
        // loop could make a slow subscriber lag and DROP edges. Yield every
        // chunk so subscribers drain between bursts. The chunk stays well under
        // the channel capacity.
        const EMIT_CHUNK: usize = 50;
        for (i, (rel_id, node_id, collection_id, order)) in created.iter().enumerate() {
            self.emit_event(DomainEvent::RelationshipCreated {
                relationship: crate::db::events::RelationshipEvent::new(
                    rel_id.clone(),
                    node_id,
                    collection_id,
                    "member_of",
                    serde_json::json!({ "order": order }),
                ),
            });
            if (i + 1) % EMIT_CHUNK == 0 {
                tokio::task::yield_now().await;
            }
        }

        Ok(created.len())
    }

    /// Delete a relationship between two nodes
    ///
    /// Removes the edge between the source and target nodes for the specified relationship.
    ///
    /// # TODO: UI components needed for relationship interaction
    ///
    /// # Arguments
    ///
    /// * `source_id` - ID of the source node
    /// * `relationship_name` - Name of the relationship
    /// * `target_id` - ID of the target node
    ///
    /// # Returns
    ///
    /// Ok(()) if successful (idempotent - succeeds even if edge doesn't exist)
    ///
    /// # Errors
    ///
    /// - `NodeNotFound` - Source node doesn't exist
    /// - `SchemaNotFound` - Source node's schema doesn't exist
    /// - `RelationshipNotFound` - Relationship not defined in schema
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use nodespace_core::services::NodeService;
    /// # use nodespace_core::db::SqliteStore;
    /// # use std::path::PathBuf;
    /// # use std::sync::Arc;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut db = Arc::new(SqliteStore::new(PathBuf::from("./test.db")).await?);
    /// # let service = NodeService::new(&mut db).await?;
    /// service.delete_relationship("task-123", "assigned_to", "person-456").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn delete_relationship(
        &self,
        source_id: &str,
        relationship_name: &str,
        target_id: &str,
    ) -> Result<(), NodeServiceError> {
        // Unified relationship deletion - ALL relationships use the `relationship` table
        // The relationship_type field distinguishes between different relationship types
        refuse_author_link(relationship_name)?;
        let is_builtin = crate::models::schema::is_builtin_relationship(relationship_name);

        if !is_builtin {
            // A declared relationship's removal — the required-relationship
            // last-edge protection on both ends, and invariant-rule dispatch —
            // runs in `remove_relationship_in_tx`, wrapped in one transaction
            // here for the same reason `create_relationship` wraps its twin:
            // an invariant rule's veto must be able to roll the removal back.
            let service = self.clone();
            let service_for_tx = service.clone();
            let source_id = source_id.to_string();
            let relationship_name = relationship_name.to_string();
            let target_id = target_id.to_string();
            let existed = service
                .with_transaction({
                    let (source_id, relationship_name, target_id) = (
                        source_id.clone(),
                        relationship_name.clone(),
                        target_id.clone(),
                    );
                    move |tx| {
                        Box::pin(async move {
                            let existed = service_for_tx
                                .named_edge_exists_in_tx(
                                    tx,
                                    &source_id,
                                    &relationship_name,
                                    &target_id,
                                )
                                .await?;
                            service_for_tx
                                .remove_relationship_in_tx(
                                    tx,
                                    &source_id,
                                    &relationship_name,
                                    &target_id,
                                )
                                .await?;
                            Ok(existed)
                        })
                    }
                })
                .await?;
            // Removing an edge that is not stored changed nothing.
            if existed {
                service
                    .mark_seeded_links_modified(&relationship_name, &source_id)
                    .await;
            }
            return Ok(());
        }

        // Built-in structural relationships are not schema-declared: no
        // required-edge protection, no reverse-name rewrite.
        let rel_id = self
            .store
            .get_relationship_id(source_id, target_id, relationship_name)
            .await
            .map_err(|e| {
                NodeServiceError::query_failed(format!("Failed to get relationship ID: {}", e))
            })?;

        self.store
            .delete_generic_relationship(source_id, target_id, relationship_name)
            .await
            .map_err(|e| {
                NodeServiceError::from_store(e.context("Failed to delete relationship"))
            })?;
        if relationship_name == "has_child" && rel_id.is_some() {
            self.refresh_for_rootness(target_id, true, Some(source_id))
                .await;
        }

        // Emit RelationshipDeleted event. Normalize ids — same
        // rationale as the other `RelationshipDeleted` sites; see
        // `db::events::node_thing`.
        if let Some(id) = rel_id {
            self.emit_event(DomainEvent::RelationshipDeleted {
                id,
                from_id: crate::db::events::node_thing(source_id),
                to_id: crate::db::events::node_thing(target_id),
                relationship_type: relationship_name.to_string(),
            });
        }

        Ok(())
    }

    /// The stored attributes of one relationship edge, or `None` when there is
    /// no such edge. The name is resolved as [`Self::update_relationship_properties`]
    /// resolves it, so a write through an `in` declaration's name reads the
    /// edge stored under the forward name with its ends swapped.
    pub async fn relationship_properties(
        &self,
        source_id: &str,
        relationship_name: &str,
        target_id: &str,
    ) -> Result<Option<serde_json::Value>, NodeServiceError> {
        let source_type = if crate::models::schema::is_builtin_relationship(relationship_name) {
            None
        } else {
            self.get_node(source_id).await?.map(|n| n.node_type)
        };
        let forward_name = self
            .in_declaration_forward_name(source_type.as_deref(), relationship_name)
            .await?;
        let (source_id, relationship_name, target_id) = forward_endpoints(
            forward_name.as_deref(),
            source_id,
            relationship_name,
            target_id,
        );
        let record = self
            .store
            .get_relationship_record(source_id, target_id, relationship_name)
            .await
            .map_err(|e| {
                NodeServiceError::query_failed(format!("Failed to read relationship: {e}"))
            })?;
        Ok(record.map(|record| record.properties))
    }

    /// Replace the stored edge attributes on an existing typed relationship.
    ///
    /// Overwrites the `properties` JSON of the edge (`source_id` → `target_id`,
    /// of type `relationship_name`) wholesale with `properties`. The edge must
    /// already exist — updating a nonexistent edge is a caller error, surfaced
    /// as `invalid_update`, not a silent no-op. Edits values only: it neither
    /// creates, moves, nor deletes the edge, and never changes its endpoints
    /// — this is the relationship viewer's in-place edge-attribute edit
    /// endpoint. Emits `RelationshipUpdated`
    /// so the change syncs like any other edge write.
    pub async fn update_relationship_properties(
        &self,
        source_id: &str,
        relationship_name: &str,
        target_id: &str,
        mut properties: serde_json::Value,
    ) -> Result<(), NodeServiceError> {
        refuse_author_link(relationship_name)?;
        // Edge attributes are a JSON object (mirrors `edge_data` on create, which
        // defaults to `{}`). Reject a scalar/array/null so an edit can't replace a
        // structured edge-fields blob with a shape `get_related_nodes_with_edges`
        // consumers don't expect.
        if !properties.is_object() {
            return Err(NodeServiceError::invalid_update(format!(
                "Relationship properties must be a JSON object, got {}",
                match &properties {
                    serde_json::Value::Null => "null",
                    serde_json::Value::Bool(_) => "a boolean",
                    serde_json::Value::Number(_) => "a number",
                    serde_json::Value::String(_) => "a string",
                    serde_json::Value::Array(_) => "an array",
                    serde_json::Value::Object(_) => "an object",
                }
            )));
        }

        // A non-builtin edge whose source is a schema node is a relationship
        // DECLARATION, and its `properties` column holds the authoritative
        // `SchemaRelationship` — overwriting it with edge-attribute JSON would
        // corrupt the declaration (it then fails to parse and silently
        // disappears from every read path). Builtin edges are exempt: e.g. a
        // schema's description subtree legitimately carries `has_child` edges
        // whose order attribute may be rewritten.
        let is_builtin = crate::models::schema::is_builtin_relationship(relationship_name);
        if is_builtin {
            normalize_edge_order(relationship_name, &mut properties)?;
        }

        // Same forward spelling the create path stored — see
        // `in_declaration_forward_name`.
        let source_type = if is_builtin {
            None
        } else {
            self.get_node(source_id).await?.map(|n| n.node_type)
        };
        let forward_name = self
            .in_declaration_forward_name(source_type.as_deref(), relationship_name)
            .await?;
        // Named as the caller wrote it, for the missing-edge error below.
        let requested = format!("'{relationship_name}' from '{source_id}' to '{target_id}'");
        let (source_id, relationship_name, target_id) = forward_endpoints(
            forward_name.as_deref(),
            source_id,
            relationship_name,
            target_id,
        );
        refuse_comment_edge(relationship_name)?;

        // Another build's fields on the stored relationship (ADR-082 §2.2).
        // Only a built-in relationship can have them; for any other this
        // finds no declaration and reads nothing.
        self.validate_extension_edge_fields(relationship_name, &properties)?;

        if !is_builtin {
            if let Some(source) = self.get_node(source_id).await? {
                if crate::models::CoreNodeType::Schema.is_exactly(&source.node_type) {
                    return Err(NodeServiceError::invalid_update(format!(
                        "'{}' is a schema node; '{}' is a relationship declaration — \
                         edit it via update_schema, not update_relationship_properties",
                        source_id, relationship_name
                    )));
                }

                // Validate the replacement attributes against the declared edge
                // fields, so an in-place edit cannot introduce an enum value
                // that `create_relationship` would have rejected. A missing
                // schema or undeclared relationship is not this method's error
                // to raise — the edge already exists, and the update below
                // reports a genuinely absent edge on its own.
                // Chain-aware (ADR-078): an edge-field enum declared only on an
                // ancestor schema (inherited, not redeclared on this subtype)
                // must still be validated — same merged/effective set
                // `resolve_declared_relationship` resolves against on create.
                // Bound to a local rather than chained off the `await?`: the
                // borrowed edge fields must outlive the relationship list they
                // come from, and an inline chain only keeps that alive by
                // virtue of temporary-lifetime extension in the `if let`
                // scrutinee.
                let (relationships, _) = self.resolve_relationships(&source.node_type).await?;
                if let Some(edge_fields) = relationships
                    .iter()
                    .find(|r| r.name == relationship_name)
                    .and_then(|rel| rel.edge_fields.as_deref())
                {
                    validate_edge_data_against_fields(&properties, edge_fields, relationship_name)?;
                }
            }
        }

        let rel_id = self
            .store
            .update_relationship_properties(source_id, target_id, relationship_name, &properties)
            .await
            .map_err(|e| {
                NodeServiceError::query_failed(format!(
                    "Failed to update relationship properties: {}",
                    e
                ))
            })?;

        let Some(rel_id) = rel_id else {
            return Err(NodeServiceError::invalid_update(format!(
                "Relationship {requested} does not exist"
            )));
        };

        self.emit_event(DomainEvent::RelationshipUpdated {
            relationship: crate::db::events::RelationshipEvent::new(
                rel_id,
                source_id,
                target_id,
                relationship_name.to_string(),
                properties,
            ),
        });

        Ok(())
    }

    /// Get all related nodes for a given relationship
    ///
    /// Queries the relationship table and returns all target nodes connected via the specified
    /// relationship. Supports both "out" and "in" directions.
    ///
    /// # TODO: UI components needed for relationship interaction
    ///
    /// # Arguments
    ///
    /// * `node_id` - ID of the node to get relationships for
    /// * `relationship_name` - Name of the relationship
    /// * `direction` - Direction to traverse ("out" for forward, "in" for reverse)
    ///
    /// # Returns
    ///
    /// Vector of related nodes
    ///
    /// # Errors
    ///
    /// - `NodeNotFound` - Source node doesn't exist
    /// - `SchemaNotFound` - Source node's schema doesn't exist
    /// - `RelationshipNotFound` - Relationship not defined in schema
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use nodespace_core::services::NodeService;
    /// # use nodespace_core::db::SqliteStore;
    /// # use std::path::PathBuf;
    /// # use std::sync::Arc;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut db = Arc::new(SqliteStore::new(PathBuf::from("./test.db")).await?);
    /// # let service = NodeService::new(&mut db).await?;
    /// // Get all people assigned to this task
    /// let assigned = service.get_related_nodes("task-123", "assigned_to", "out").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_related_nodes(
        &self,
        node_id: &str,
        relationship_name: &str,
        direction: &str,
    ) -> Result<Vec<Node>, NodeServiceError> {
        if direction != "out" && direction != "in" {
            return Err(NodeServiceError::invalid_update(format!(
                "Invalid direction '{}', must be 'out' or 'in'",
                direction
            )));
        }
        self.store
            .get_nodes_by_relationship(node_id, relationship_name, direction)
            .await
            .map_err(|e| {
                NodeServiceError::query_failed(format!("Failed to get related nodes: {}", e))
            })
    }

    /// Get related nodes together with each connecting edge's stored properties.
    ///
    /// Same traversal as [`get_related_nodes`](Self::get_related_nodes) but also
    /// returns the `relationship.properties` JSON for each edge, so callers can
    /// display edge attributes (e.g. a `role`/`assigned_at` carried on an
    /// `assigned_to` edge). Used by the relationship viewer aggregation
    /// (`rel_ops::get_node_relationships`). Returns `(node,
    /// edge_properties)` pairs.
    pub async fn get_related_nodes_with_edges(
        &self,
        node_id: &str,
        relationship_name: &str,
        direction: &str,
    ) -> Result<Vec<(Node, serde_json::Value)>, NodeServiceError> {
        if direction != "out" && direction != "in" {
            return Err(NodeServiceError::invalid_update(format!(
                "Invalid direction '{}', must be 'out' or 'in'",
                direction
            )));
        }
        self.store
            .get_related_nodes_with_edges(node_id, relationship_name, direction)
            .await
            .map_err(|e| {
                NodeServiceError::query_failed(format!(
                    "Failed to get related nodes with edges: {}",
                    e
                ))
            })
    }

    /// The edges of the given relationship types that leave the children of
    /// `parent_id`, in the order they were created, each as `(child id,
    /// relationship type, target node, edge properties)`.
    ///
    /// "What did this chat create?" is this read over its messages' `wrote`
    /// edges (ADR-088 §3).
    pub async fn get_child_edges(
        &self,
        parent_id: &str,
        relationship_names: &[&str],
    ) -> Result<Vec<(String, String, Node, serde_json::Value)>, NodeServiceError> {
        self.store
            .get_child_edges(parent_id, relationship_names)
            .await
            .map_err(|e| {
                NodeServiceError::query_failed(format!(
                    "Failed to get the edges of the children of {parent_id}: {e}"
                ))
            })
    }

    /// Create a node under a parent together with relationships from it, in
    /// one transaction: the node and every edge commit, or none does.
    ///
    /// For a node whose edges are part of what it records: a chat message and
    /// what its turn wrote, looked up or asked to delete (ADR-088 §3). A
    /// relationship whose target no longer exists is left out, since an edge
    /// to a deleted node would have gone with it anyway; its index in
    /// `relationships` is returned. Any other failure fails the whole create.
    ///
    /// Returns the new node's id and the indexes of the relationships left
    /// out.
    pub async fn create_node_with_relationships(
        &self,
        params: CreateNodeParams,
        relationships: Vec<NewRelationship>,
    ) -> Result<(String, Vec<usize>), NodeServiceError> {
        let content = params.content.clone();
        let node_type = params.node_type.clone();
        let has_parent = params.parent_id.is_some();
        let service = self.clone();
        let (node_id, skipped) = self
            .with_transaction(move |tx| {
                Box::pin(async move {
                    let created = service
                        .insert_node_with_parent_in_tx_no_invariant_dispatch(tx, params)
                        .await?;
                    let node_id = created.id.clone();
                    let mut skipped = Vec::new();
                    for (index, relationship) in relationships.into_iter().enumerate() {
                        let target =
                            Self::get_node_in_tx_or_virtual_date(tx, &relationship.target_id)
                                .await?;
                        if target.is_none() {
                            skipped.push(index);
                            continue;
                        }
                        service
                            .create_relationship_in_tx(
                                tx,
                                &node_id,
                                &relationship.name,
                                &relationship.target_id,
                                relationship.edge_data,
                            )
                            .await?;
                    }
                    // The rules read the node with its relationships in place.
                    service
                        .dispatch_creation_rules_after_edges_in_tx(tx, &created)
                        .await?;
                    Ok((node_id, skipped))
                })
            })
            .await?;

        self.queue_created_root_for_embedding(&node_id, &node_type, has_parent)
            .await;
        self.sync_created_mentions(&node_id, &content).await;
        Ok((node_id, skipped))
    }

    /// Get inbound relationships for a node type
    ///
    /// Returns all relationships from other schemas that point TO this node
    /// type, resolved from the table-hydrated schema set (`get_all_schemas`).
    ///
    /// # Arguments
    ///
    /// * `target_type` - The node type to find inbound relationships for (e.g., "customer")
    ///
    /// # Returns
    ///
    /// Vector of tuples: (source_schema_id, relationship)
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use nodespace_core::services::NodeService;
    /// # use nodespace_core::db::SqliteStore;
    /// # use std::path::PathBuf;
    /// # use std::sync::Arc;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut db = Arc::new(SqliteStore::new(PathBuf::from("./test.db")).await?);
    /// # let service = NodeService::new(&mut db).await?;
    /// // What relationships point TO customer?
    /// let inbound = service.get_inbound_relationships("customer").await?;
    /// for (source_type, rel) in inbound {
    ///     println!("{}.{} -> customer", source_type, rel.name);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_inbound_relationships(
        &self,
        target_type: &str,
    ) -> Result<Vec<(String, crate::models::schema::SchemaRelationship)>, NodeServiceError> {
        let schemas = self.get_all_schemas().await?;

        // A relationship targeting an ancestor also reaches its descendants
        // (ADR-078): `task.blocks` targets `task`, and an `issue` IS a task, so
        // `blocked_by` must resolve on an issue exactly as it does on a task.
        //
        // Without this the inheritance is half-real — an `issue` inherits
        // `task`'s fields and matches `task`-scoped queries, but a relationship
        // pointing at `task` resolves to nothing from the issue's end. That
        // asymmetry is invisible at save time (a Play referencing
        // `node.blocked_by` validates fine) and silently empty at runtime,
        // which makes a condition over it read as false rather than fail.
        let scope_chain = self.resolve_type_chain(target_type).await?;

        let mut inbound = Vec::new();
        for schema in schemas {
            for relationship in schema.relationships {
                // Only a forward (`out`) declaration describes stored edges. An
                // `in` declaration is its target's name for another schema's
                // forward edge — writes through it are stored as that edge — so
                // it never has instance edges of its own pointing anywhere.
                if relationship.direction != crate::models::schema::RelationshipDirection::Out {
                    continue;
                }
                // Include typed relationships matching this target or any of
                // its ancestors, plus untyped (None) relationships.
                let matches = relationship
                    .target_type
                    .as_deref()
                    .map(|t| scope_chain.iter().any(|scope| scope == t))
                    .unwrap_or(true); // None = untyped, applies to all types
                if matches {
                    inbound.push((schema.envelope.id.clone(), relationship));
                }
            }
        }

        Ok(inbound)
    }

    /// Get relationship graph summary for NLP
    ///
    /// Returns a summary of all relationships in the system, useful for
    /// NLP to understand the overall data model structure. Chain-aware
    /// (ADR-078): each schema's *effective* relationship set is listed, so
    /// an extending type's inherited relationships appear under it too.
    ///
    /// The `extends` edge is not among them: a schema holds its parent as
    /// `extends`, not as a relationship (see `resolve_relationships`), so it
    /// is never surfaced as a `(child, "extends", parent)` tuple here.
    ///
    /// # Returns
    ///
    /// Vector of tuples: (source_type, relationship_name, target_type)
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use nodespace_core::services::NodeService;
    /// # use nodespace_core::db::SqliteStore;
    /// # use std::path::PathBuf;
    /// # use std::sync::Arc;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut db = Arc::new(SqliteStore::new(PathBuf::from("./test.db")).await?);
    /// # let service = NodeService::new(&mut db).await?;
    /// let graph = service.get_relationship_graph().await?;
    /// for (source, rel_name, target) in graph {
    ///     let target_str = target.as_deref().unwrap_or("*");
    ///     println!("{} --{}-> {}", source, rel_name, target_str);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_relationship_graph(
        &self,
    ) -> Result<Vec<(String, String, Option<String>)>, NodeServiceError> {
        let schemas = self.get_all_schemas().await?;

        // Chain-aware (ADR-078): resolve each schema's effective/merged
        // relationship set rather than its own declarations only, so an
        // extending type's inherited relationships (e.g. `task.blocks` as
        // seen from `issue`) show up in the graph exactly as they're
        // actually creatable via `create_relationship`.
        let mut edges = Vec::new();
        for schema in schemas {
            let (relationships, _) = self.resolve_relationships(&schema.envelope.id).await?;
            for relationship in relationships {
                edges.push((
                    schema.envelope.id.clone(),
                    relationship.name.clone(),
                    relationship.target_type.clone(),
                ));
            }
        }

        Ok(edges)
    }
}

/// Refuse a `comment_on` or `reply_to` edge on a generic relationship path:
/// only the comment operations write them, the deletes of a comment or its
/// node remove them, and a merge moves a `comment_on` edge, so a comment is
/// always on exactly one node or replies to exactly one comment.
fn refuse_comment_edge(relationship_name: &str) -> Result<(), NodeServiceError> {
    if relationship_name == crate::models::COMMENT_ON
        || relationship_name == crate::models::REPLY_TO
    {
        return Err(NodeServiceError::invalid_update(format!(
            "'{relationship_name}' is written only by the comment operations: add, reply to, \
             move or remove a comment through them, not as a relationship"
        )));
    }
    Ok(())
}

/// The refusal for a `has_child` edge to a node that already has another
/// parent. It names the command that moves the node under `source_id`.
fn second_parent_refused(target_id: &str, existing: &str, source_id: &str) -> NodeServiceError {
    NodeServiceError::invalid_update(format!(
        "Node '{target_id}' already has parent '{existing}'; the outline is single-parent. Move \
         it with `nodespace node move {target_id} --parent {source_id}` instead of adding a \
         second `has_child` edge."
    ))
}

/// Store a caller's `order` on a `has_child` or `member_of` edge as the float
/// every internal writer stores, and refuse one that is not a number.
///
/// Those two edges sort their siblings or members by `order`, and the store
/// reads it as a float. A whole JSON number (`5`) stored as given comes back
/// from SQLite as an integer instead, so it is rewritten to `5.0` before it
/// is stored or announced. A `null` order is left alone: the store treats it
/// as an edge with no order.
fn normalize_edge_order(
    relationship_name: &str,
    edge_data: &mut serde_json::Value,
) -> Result<(), NodeServiceError> {
    if !matches!(relationship_name, "has_child" | "member_of") {
        return Ok(());
    }
    let Some(order) = edge_data.get_mut("order") else {
        return Ok(());
    };
    match order.as_f64() {
        Some(number) => *order = serde_json::json!(number),
        None if order.is_null() => {}
        None => {
            return Err(NodeServiceError::invalid_update(format!(
                "'{relationship_name}' edge order must be a number, got {order}"
            )))
        }
    }
    Ok(())
}

/// `(source, name, target)` as stored: swapped onto `forward_name` when
/// [`NodeService::in_declaration_forward_name`] found one, unchanged otherwise.
fn forward_endpoints<'a>(
    forward_name: Option<&'a str>,
    source_id: &'a str,
    relationship_name: &'a str,
    target_id: &'a str,
) -> (&'a str, &'a str, &'a str) {
    match forward_name {
        Some(name) => (target_id, name, source_id),
        None => (source_id, relationship_name, target_id),
    }
}

/// Validate edge attribute values against the relationship's declared
/// `edgeFields`, rejecting anything an `enum` field does not admit and
/// anything but a JSON boolean for a `boolean` field.
///
/// This is the edge-side counterpart to `validate_node_with_fields` (node
/// properties) and runs on every write path — `create_relationship` and
/// `update_relationship_properties` — so the CLI's `--edge-data`, the daemon,
/// the Tauri commands and the agent tools are all covered by one check rather
/// than each boundary validating (or forgetting to validate) on its own.
///
/// Scope is deliberately limited to enum membership and boolean type. Broader
/// edge-value typing (numbers, dates, required-ness) is not enforced on a core
/// relationship's declared edge fields;
/// adding it here would change the acceptance of existing callers well beyond
/// these two. They are the cases where an unconstrained value is actively
/// harmful: a role of `"onwer"` is a permission that silently grants nothing,
/// and a skill link's `offered` of `"true"` is a mark that silently offers
/// nothing, since only a JSON `true` is read as set.
///
/// Keys with no declared edge field are left alone — undeclared edge attributes
/// are an existing, supported shape (the viewer renders them as free text).
fn validate_edge_data_against_fields(
    edge_data: &serde_json::Value,
    edge_fields: &[crate::models::schema::EdgeField],
    relationship_name: &str,
) -> Result<(), NodeServiceError> {
    let Some(obj) = edge_data.as_object() else {
        return Ok(());
    };

    for field in edge_fields {
        let Some(value) = obj.get(&field.name) else {
            continue;
        };
        // An explicit null clears the attribute rather than setting an illegal
        // value, matching how a null enum is treated on node properties.
        if value.is_null() {
            continue;
        }
        if field.field_type == crate::models::SchemaFieldType::Boolean {
            if !value.is_boolean() {
                return Err(NodeServiceError::invalid_update(format!(
                    "Edge field '{}' on relationship '{}' is a boolean, so its value must be \
                     true, false or null, got {}",
                    field.name, relationship_name, value
                )));
            }
            continue;
        }
        if field.field_type != crate::models::SchemaFieldType::Enum {
            continue;
        }

        let values = field.core_values.as_deref().unwrap_or(&[]);

        let Some(value_str) = value.as_str() else {
            return Err(NodeServiceError::invalid_update(format!(
                "Edge field '{}' on relationship '{}' is an enum, so its value must be a string \
                 or null, got {}",
                field.name,
                relationship_name,
                match value {
                    serde_json::Value::Bool(_) => "a boolean",
                    serde_json::Value::Number(_) => "a number",
                    serde_json::Value::Array(_) => "an array",
                    serde_json::Value::Object(_) => "an object",
                    _ => "another type",
                }
            )));
        };

        if !values.iter().any(|ev| ev.value == value_str) {
            return Err(NodeServiceError::invalid_update(format!(
                "Invalid value '{}' for enum edge field '{}' on relationship '{}'. Valid values: {}",
                value_str,
                field.name,
                relationship_name,
                values
                    .iter()
                    .map(|ev| format!("{} ({})", ev.label, ev.value))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }

    Ok(())
}

/// Refuses a relationship write that names an author link (`created_by`,
/// `modified_by` or either reverse name): only core records who created and
/// last modified a node, so no caller adds, changes or removes one. The
/// store's generic relationship writes refuse it too, for a write that does
/// not come through here.
fn refuse_author_link(relationship_name: &str) -> Result<(), NodeServiceError> {
    crate::db::refuse_author_link(relationship_name).map_err(NodeServiceError::from_store)
}

/// Last-edge protection for a `required: true` `in` declaration, which lives
/// on the TARGET's schema: `adr.superseded_by` (in, `reverseName: supersedes`)
/// is satisfied by an inbound `supersedes` edge from an ADR. `memo` declares
/// its own `supersedes` toward ADRs, sharing the stored forward name — its
/// edges neither satisfy nor are protected by the ADR's declaration.
#[cfg(test)]
mod required_in_last_edge_tests {
    use crate::db::SqliteStore;
    use crate::models::Node;
    use crate::services::error::NodeServiceError;
    use crate::services::NodeService;
    use serde_json::json;
    use std::sync::Arc;
    use tempfile::TempDir;

    async fn service() -> (Arc<NodeService>, TempDir) {
        let tmp = TempDir::new().unwrap();
        let mut store = Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
        let svc = Arc::new(NodeService::new(&mut store).await.unwrap());
        crate::schema::handle_create_schema(
            &svc,
            json!({
                "name": "guard-adr",
                "fields": [],
                "relationships": [
                    {
                        "name": "supersedes",
                        "targetType": "guard-adr",
                        "direction": "out",
                        "cardinality": "many",
                        "reverseName": "superseded_by",
                        "reverseCardinality": "many"
                    },
                    {
                        "name": "superseded_by",
                        "targetType": "guard-adr",
                        "direction": "in",
                        "cardinality": "many",
                        "required": true,
                        "reverseName": "supersedes",
                        "reverseCardinality": "many"
                    }
                ]
            }),
        )
        .await
        .expect("adr schema");
        crate::schema::handle_create_schema(
            &svc,
            json!({
                "name": "guard-memo",
                "fields": [],
                "relationships": [{
                    "name": "supersedes",
                    "targetType": "guard-adr",
                    "direction": "out",
                    "cardinality": "many",
                    "reverseName": "memo_superseded_by",
                    "reverseCardinality": "many"
                }]
            }),
        )
        .await
        .expect("memo schema");
        (svc, tmp)
    }

    async fn node(svc: &NodeService, id: &str, node_type: &str) {
        svc.create_node(Node::new_with_id(
            id.to_string(),
            node_type.to_string(),
            id.to_string(),
            json!({}),
        ))
        .await
        .unwrap();
    }

    async fn supersede(svc: &NodeService, source: &str, target: &str) {
        svc.create_relationship(source, "supersedes", target, json!({}))
            .await
            .unwrap();
    }

    async fn superseders(svc: &NodeService, id: &str) -> Vec<String> {
        let mut ids: Vec<String> = svc
            .get_related_nodes(id, "supersedes", "in")
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        ids.sort();
        ids
    }

    /// Deletes through `remove_relationship_in_tx`, committing on success.
    async fn remove_in_tx(
        svc: &Arc<NodeService>,
        source: &str,
        name: &str,
        target: &str,
    ) -> Result<(), NodeServiceError> {
        let inner = svc.clone();
        let (source, name, target) = (source.to_string(), name.to_string(), target.to_string());
        svc.with_transaction(move |tx| {
            Box::pin(async move {
                inner
                    .remove_relationship_in_tx(tx, &source, &name, &target)
                    .await
            })
        })
        .await
    }

    fn assert_last_edge_rejection(result: Result<(), NodeServiceError>) {
        let message = result
            .expect_err("last qualifying inbound edge")
            .to_string();
        assert!(
            message.contains(
                "'superseded_by' on 'ac012a23-2b8e-5fdc-9aca-df129fe90625' is required and this is \
                 its last edge"
            ),
            "{message}"
        );
    }

    #[tokio::test]
    async fn deleting_the_last_inbound_edge_is_rejected() {
        let (svc, _tmp) = service().await;
        node(&svc, "ac012a23-2b8e-5fdc-9aca-df129fe90625", "guard-adr").await;
        node(&svc, "15881b3b-b2c4-5713-8dc5-03428d288eb7", "guard-adr").await;
        supersede(
            &svc,
            "15881b3b-b2c4-5713-8dc5-03428d288eb7",
            "ac012a23-2b8e-5fdc-9aca-df129fe90625",
        )
        .await;

        assert_last_edge_rejection(
            svc.delete_relationship(
                "15881b3b-b2c4-5713-8dc5-03428d288eb7",
                "supersedes",
                "ac012a23-2b8e-5fdc-9aca-df129fe90625",
            )
            .await,
        );
        // Through the `in` spelling, normalized to the same forward edge.
        assert_last_edge_rejection(
            svc.delete_relationship(
                "ac012a23-2b8e-5fdc-9aca-df129fe90625",
                "superseded_by",
                "15881b3b-b2c4-5713-8dc5-03428d288eb7",
            )
            .await,
        );
        assert_last_edge_rejection(
            remove_in_tx(
                &svc,
                "15881b3b-b2c4-5713-8dc5-03428d288eb7",
                "supersedes",
                "ac012a23-2b8e-5fdc-9aca-df129fe90625",
            )
            .await,
        );
        assert_last_edge_rejection(
            remove_in_tx(
                &svc,
                "ac012a23-2b8e-5fdc-9aca-df129fe90625",
                "superseded_by",
                "15881b3b-b2c4-5713-8dc5-03428d288eb7",
            )
            .await,
        );

        assert_eq!(
            superseders(&svc, "ac012a23-2b8e-5fdc-9aca-df129fe90625").await,
            ["15881b3b-b2c4-5713-8dc5-03428d288eb7"]
        );
        assert!(
            svc.check_node_completeness("ac012a23-2b8e-5fdc-9aca-df129fe90625")
                .await
                .unwrap()
                .is_complete
        );
    }

    #[tokio::test]
    async fn deleting_one_of_several_inbound_edges_succeeds() {
        let (svc, _tmp) = service().await;
        for id in [
            "ac012a23-2b8e-5fdc-9aca-df129fe90625",
            "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90",
            "c9668a68-ab56-5b6a-b13d-1bef2f88c379",
            "bff0a8d2-4776-5ce4-9176-c4dd4cfc8f19",
        ] {
            node(&svc, id, "guard-adr").await;
        }
        for source in [
            "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90",
            "c9668a68-ab56-5b6a-b13d-1bef2f88c379",
            "bff0a8d2-4776-5ce4-9176-c4dd4cfc8f19",
        ] {
            supersede(&svc, source, "ac012a23-2b8e-5fdc-9aca-df129fe90625").await;
        }

        svc.delete_relationship(
            "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90",
            "supersedes",
            "ac012a23-2b8e-5fdc-9aca-df129fe90625",
        )
        .await
        .unwrap();
        remove_in_tx(
            &svc,
            "ac012a23-2b8e-5fdc-9aca-df129fe90625",
            "superseded_by",
            "c9668a68-ab56-5b6a-b13d-1bef2f88c379",
        )
        .await
        .unwrap();
        assert_eq!(
            superseders(&svc, "ac012a23-2b8e-5fdc-9aca-df129fe90625").await,
            ["bff0a8d2-4776-5ce4-9176-c4dd4cfc8f19"]
        );

        assert_last_edge_rejection(
            svc.delete_relationship(
                "bff0a8d2-4776-5ce4-9176-c4dd4cfc8f19",
                "supersedes",
                "ac012a23-2b8e-5fdc-9aca-df129fe90625",
            )
            .await,
        );
        assert_last_edge_rejection(
            remove_in_tx(
                &svc,
                "bff0a8d2-4776-5ce4-9176-c4dd4cfc8f19",
                "supersedes",
                "ac012a23-2b8e-5fdc-9aca-df129fe90625",
            )
            .await,
        );
    }

    #[tokio::test]
    async fn edge_from_an_unqualified_source_neither_counts_nor_is_protected() {
        let (svc, _tmp) = service().await;
        node(&svc, "ac012a23-2b8e-5fdc-9aca-df129fe90625", "guard-adr").await;
        node(&svc, "15881b3b-b2c4-5713-8dc5-03428d288eb7", "guard-adr").await;
        node(&svc, "e6a50d56-17e6-5811-a64d-f182cc21963b", "guard-memo").await;
        node(&svc, "1bd8dbd6-5886-52fc-9c55-af605a38ba28", "guard-memo").await;
        supersede(
            &svc,
            "15881b3b-b2c4-5713-8dc5-03428d288eb7",
            "ac012a23-2b8e-5fdc-9aca-df129fe90625",
        )
        .await;
        supersede(
            &svc,
            "e6a50d56-17e6-5811-a64d-f182cc21963b",
            "ac012a23-2b8e-5fdc-9aca-df129fe90625",
        )
        .await;
        supersede(
            &svc,
            "1bd8dbd6-5886-52fc-9c55-af605a38ba28",
            "ac012a23-2b8e-5fdc-9aca-df129fe90625",
        )
        .await;

        // The memo edges don't keep `superseded_by` satisfied...
        assert_last_edge_rejection(
            svc.delete_relationship(
                "15881b3b-b2c4-5713-8dc5-03428d288eb7",
                "supersedes",
                "ac012a23-2b8e-5fdc-9aca-df129fe90625",
            )
            .await,
        );
        assert_last_edge_rejection(
            remove_in_tx(
                &svc,
                "15881b3b-b2c4-5713-8dc5-03428d288eb7",
                "supersedes",
                "ac012a23-2b8e-5fdc-9aca-df129fe90625",
            )
            .await,
        );

        // ...and aren't protected by it.
        svc.delete_relationship(
            "e6a50d56-17e6-5811-a64d-f182cc21963b",
            "supersedes",
            "ac012a23-2b8e-5fdc-9aca-df129fe90625",
        )
        .await
        .unwrap();
        remove_in_tx(
            &svc,
            "1bd8dbd6-5886-52fc-9c55-af605a38ba28",
            "supersedes",
            "ac012a23-2b8e-5fdc-9aca-df129fe90625",
        )
        .await
        .unwrap();
        assert_eq!(
            superseders(&svc, "ac012a23-2b8e-5fdc-9aca-df129fe90625").await,
            ["15881b3b-b2c4-5713-8dc5-03428d288eb7"]
        );
    }

    /// A `cardinality: one` replace evicts the source's previous edge through
    /// `remove_relationship_in_tx`. Inserting the replacement first satisfies
    /// only the source's own count; when the evicted edge was its old
    /// target's last qualifying inbound edge, the create rolls back whole.
    #[tokio::test]
    async fn replace_that_strands_the_old_target_is_rejected() {
        let (svc, _tmp) = service().await;
        crate::schema::handle_create_schema(
            &svc,
            json!({
                "name": "guard-one",
                "fields": [],
                "relationships": [
                    {
                        "name": "replaces",
                        "targetType": "guard-one",
                        "direction": "out",
                        "cardinality": "one",
                        "reverseName": "replaced_by",
                        "reverseCardinality": "many"
                    },
                    {
                        "name": "replaced_by",
                        "targetType": "guard-one",
                        "direction": "in",
                        "cardinality": "many",
                        "required": true,
                        "reverseName": "replaces",
                        "reverseCardinality": "one"
                    }
                ]
            }),
        )
        .await
        .expect("one schema");
        for id in [
            "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90",
            "c9668a68-ab56-5b6a-b13d-1bef2f88c379",
            "6c453fe8-3e1e-5b84-9c1b-ba03442649a2",
            "31502b29-9308-57b3-8aa6-b0a42a0010b7",
        ] {
            node(&svc, id, "guard-one").await;
        }
        let targets = |id: &'static str| {
            let svc = svc.clone();
            async move {
                svc.get_related_nodes(id, "replaces", "out")
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|n| n.id)
                    .collect::<Vec<_>>()
            }
        };
        svc.create_relationship(
            "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90",
            "replaces",
            "6c453fe8-3e1e-5b84-9c1b-ba03442649a2",
            json!({}),
        )
        .await
        .unwrap();

        let message = svc
            .create_relationship(
                "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90",
                "replaces",
                "31502b29-9308-57b3-8aa6-b0a42a0010b7",
                json!({}),
            )
            .await
            .expect_err("evicting a -> x strands x")
            .to_string();
        assert!(
            message.contains(
                "'replaced_by' on '6c453fe8-3e1e-5b84-9c1b-ba03442649a2' is required and this is \
                 its last edge"
            ),
            "{message}"
        );
        assert_eq!(
            targets("7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90").await,
            ["6c453fe8-3e1e-5b84-9c1b-ba03442649a2"],
            "the create rolled back whole"
        );

        // With another qualifying source on `x`, the same replace goes through.
        svc.create_relationship(
            "c9668a68-ab56-5b6a-b13d-1bef2f88c379",
            "replaces",
            "6c453fe8-3e1e-5b84-9c1b-ba03442649a2",
            json!({}),
        )
        .await
        .unwrap();
        svc.create_relationship(
            "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90",
            "replaces",
            "31502b29-9308-57b3-8aa6-b0a42a0010b7",
            json!({}),
        )
        .await
        .unwrap();
        assert_eq!(
            targets("7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90").await,
            ["31502b29-9308-57b3-8aa6-b0a42a0010b7"]
        );
    }

    /// Builds `shadow-child extends shadow-base`, both declaring `owns`
    /// (reverse cardinality one) toward `shadow-thing`, with the child's own
    /// declaration shadowing the inherited one. Unreachable through
    /// `create_schema` / `update_schema` (cross-chain collision validation
    /// rejects it), so the shadow is written with the lower-level
    /// `set_schema_relationships`.
    async fn shadowed_owns_fixture(svc: &Arc<NodeService>) {
        let owns = |reverse_name: &str| {
            json!({
                "name": "owns",
                "targetType": "shadow-thing",
                "direction": "out",
                "cardinality": "many",
                "reverseName": reverse_name,
                "reverseCardinality": "one"
            })
        };
        crate::schema::handle_create_schema(
            svc,
            json!({ "name": "shadow-thing", "fields": [], "relationships": [] }),
        )
        .await
        .expect("thing schema");
        crate::schema::handle_create_schema(
            svc,
            json!({
                "name": "shadow-base",
                "fields": [],
                "relationships": [owns("base_owner")]
            }),
        )
        .await
        .expect("base schema");
        crate::schema::handle_create_schema(
            svc,
            json!({
                "name": "shadow-child",
                "extends": "shadow-base",
                "fields": [],
                "relationships": []
            }),
        )
        .await
        .expect("child schema");

        // Shadow the inherited `owns` on the child, bypassing the collision
        // validation the public schema paths run.
        let mut declarations = svc
            .store()
            .get_schema_declarations("shadow-child")
            .await
            .unwrap();
        declarations.push(serde_json::from_value(owns("child_owner")).unwrap());
        svc.set_schema_relationships("shadow-child", &declarations)
            .await
            .unwrap();
        let (_, owners) = svc.resolve_relationships("shadow-child").await.unwrap();
        assert_eq!(owners.get("owns").map(String::as_str), Some("shadow-child"));
    }

    /// Reverse-cardinality-one scoping is ownership *equality*, not
    /// ancestor-chain membership. `shadow-child` extends
    /// `shadow-base`; both end up declaring `owns` (reverse cardinality one)
    /// toward `shadow-thing`, but `shadow-child`'s own declaration shadows the
    /// inherited one. That state is unreachable through `create_schema` /
    /// `update_schema` (cross-chain collision validation rejects it), so it is
    /// built directly with the lower-level `set_schema_relationships`.
    ///
    /// An existing `shadow-child` edge resolves `owns` to `shadow-child`, so
    /// it belongs to a different declaration than a `shadow-base` source's and
    /// must NOT be evicted by it. Chain-membership (`type_satisfies`) wrongly
    /// counted it because `shadow-base` is in `shadow-child`'s chain.
    #[tokio::test]
    async fn reverse_cardinality_scope_ignores_edges_owned_by_a_shadowing_declaration() {
        let (svc, _tmp) = service().await;
        shadowed_owns_fixture(&svc).await;

        node(&svc, "88c17c94-8606-52a6-9e7a-31c6abf519d3", "shadow-thing").await;
        node(&svc, "759e78dc-004a-52e4-95a2-2668cd21aad9", "shadow-child").await;
        node(&svc, "93fc523e-f0ea-5ce6-8340-1e756ac6fa13", "shadow-base").await;
        node(&svc, "66348493-e523-5f42-8f27-c97eac4699e6", "shadow-base").await;

        svc.create_relationship(
            "759e78dc-004a-52e4-95a2-2668cd21aad9",
            "owns",
            "88c17c94-8606-52a6-9e7a-31c6abf519d3",
            json!({}),
        )
        .await
        .unwrap();
        let created = svc
            .create_relationship(
                "93fc523e-f0ea-5ce6-8340-1e756ac6fa13",
                "owns",
                "88c17c94-8606-52a6-9e7a-31c6abf519d3",
                json!({}),
            )
            .await
            .unwrap();
        assert!(
            created.replaced.is_empty(),
            "the child's edge belongs to the shadowing declaration, not base's: {:?}",
            created.replaced
        );
        assert!(svc
            .store()
            .relationship_exists(
                "759e78dc-004a-52e4-95a2-2668cd21aad9",
                "88c17c94-8606-52a6-9e7a-31c6abf519d3",
                "owns"
            )
            .await
            .unwrap());

        // Same-declaration edges are still replaced.
        let replaced = svc
            .create_relationship(
                "66348493-e523-5f42-8f27-c97eac4699e6",
                "owns",
                "88c17c94-8606-52a6-9e7a-31c6abf519d3",
                json!({}),
            )
            .await
            .unwrap();
        assert_eq!(replaced.replaced.len(), 1);
        assert_eq!(
            replaced.replaced[0].source_id,
            "93fc523e-f0ea-5ce6-8340-1e756ac6fa13"
        );
        assert!(svc
            .store()
            .relationship_exists(
                "759e78dc-004a-52e4-95a2-2668cd21aad9",
                "88c17c94-8606-52a6-9e7a-31c6abf519d3",
                "owns"
            )
            .await
            .unwrap());
    }

    /// Same ownership-equality scoping on the merge path
    /// (`evict_reverse_collisions` re-pointing): merging thing `lost` into
    /// `kept` re-points `base -> lost` onto `kept`, which already holds
    /// `child -> kept`. Those belong to different declarations, so neither is
    /// evicted.
    #[tokio::test]
    async fn merge_repoint_ignores_edges_owned_by_a_shadowing_declaration() {
        let (svc, _tmp) = service().await;
        shadowed_owns_fixture(&svc).await;
        node(&svc, "dd82a82d-26ba-5088-aae1-a5492e8a688d", "shadow-thing").await;
        node(&svc, "127fa0d7-9a70-55e8-9571-2768eec9d989", "shadow-thing").await;
        node(&svc, "759e78dc-004a-52e4-95a2-2668cd21aad9", "shadow-child").await;
        node(&svc, "93fc523e-f0ea-5ce6-8340-1e756ac6fa13", "shadow-base").await;
        svc.create_relationship(
            "759e78dc-004a-52e4-95a2-2668cd21aad9",
            "owns",
            "dd82a82d-26ba-5088-aae1-a5492e8a688d",
            json!({}),
        )
        .await
        .unwrap();
        svc.create_relationship(
            "93fc523e-f0ea-5ce6-8340-1e756ac6fa13",
            "owns",
            "127fa0d7-9a70-55e8-9571-2768eec9d989",
            json!({}),
        )
        .await
        .unwrap();

        let outcome = svc
            .merge_nodes(
                "dd82a82d-26ba-5088-aae1-a5492e8a688d",
                "127fa0d7-9a70-55e8-9571-2768eec9d989",
                None,
            )
            .await
            .unwrap();
        assert_eq!(outcome.edges_dropped, 0, "{outcome:?}");
        assert_eq!(outcome.edges_repointed, 1, "{outcome:?}");
        assert!(svc
            .store()
            .relationship_exists(
                "759e78dc-004a-52e4-95a2-2668cd21aad9",
                "dd82a82d-26ba-5088-aae1-a5492e8a688d",
                "owns"
            )
            .await
            .unwrap());
        assert!(svc
            .store()
            .relationship_exists(
                "93fc523e-f0ea-5ce6-8340-1e756ac6fa13",
                "dd82a82d-26ba-5088-aae1-a5492e8a688d",
                "owns"
            )
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn deleting_a_nonexistent_inbound_edge_stays_a_no_op() {
        let (svc, _tmp) = service().await;
        node(&svc, "ac012a23-2b8e-5fdc-9aca-df129fe90625", "guard-adr").await;
        node(&svc, "15881b3b-b2c4-5713-8dc5-03428d288eb7", "guard-adr").await;
        node(&svc, "6e52f1e6-c527-50df-8892-cde6cb435c5a", "guard-adr").await;
        supersede(
            &svc,
            "15881b3b-b2c4-5713-8dc5-03428d288eb7",
            "ac012a23-2b8e-5fdc-9aca-df129fe90625",
        )
        .await;

        svc.delete_relationship(
            "6e52f1e6-c527-50df-8892-cde6cb435c5a",
            "supersedes",
            "ac012a23-2b8e-5fdc-9aca-df129fe90625",
        )
        .await
        .unwrap();
        remove_in_tx(
            &svc,
            "6e52f1e6-c527-50df-8892-cde6cb435c5a",
            "supersedes",
            "ac012a23-2b8e-5fdc-9aca-df129fe90625",
        )
        .await
        .unwrap();
        assert_eq!(
            superseders(&svc, "ac012a23-2b8e-5fdc-9aca-df129fe90625").await,
            ["15881b3b-b2c4-5713-8dc5-03428d288eb7"]
        );
    }
}
