//! Node Operations
//!
//! Typed orchestration for node CRUD. Extracted from MCP handlers so both
//! MCP and local agent tools share the same logic.

use crate::db::ChildPlacement;
use crate::models::{
    CoreNodeType, FilterOperator, Node, NodeFilter, NodeUpdate, OrderBy, PropertyFilter,
};
use crate::ops::collection_ops::new_collection_id;
use crate::ops::rel_ops;
use crate::ops::OpsError;
use crate::services::{
    CollectionService, InsertPositionOwned, NewNodeLink, NewRelationship, NodeService,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;

// ============================================================================
// Input / Output types
// ============================================================================

#[derive(Debug)]
pub struct CreateNodeInput {
    /// Optional explicit node ID; generated if `None`.
    pub id: Option<String>,
    pub node_type: String,
    pub content: String,
    pub parent_id: Option<String>,
    pub position: InsertPositionOwned,
    pub properties: Value,
    /// Collection paths to add the node to (e.g. "hr:policy:vacation").
    /// Missing path segments are created. Empty = no collection assignment.
    pub collections: Vec<String>,
    /// Collection IDs to add the node to. The ID-based counterpart of
    /// [`Self::collections`]; callers pass one form or the other, never both.
    pub collection_ids: Vec<String>,
    /// Relationships to create from the new node, each a name the node's type
    /// may use (a reverse name included, or a built-in one) and the node it
    /// links to. They commit with the node: when one is refused, nothing is
    /// created. `member_of` joins a collection like [`Self::collection_ids`];
    /// `has_child` is refused, since the parent is `parent_id`.
    pub relationships: Vec<NewRelationship>,
    /// Optional lifecycle status. Only `"active"` and `"archived"` are supported;
    /// any other value is rejected at the storage boundary.
    pub lifecycle_status: Option<String>,
}

#[cfg(any(test, feature = "test-builders"))]
impl CreateNodeInput {
    /// Starts a [`CreateNodeInputBuilder`]: a root node of `node_type` with
    /// `content`, appended, with empty properties and no collections or
    /// relationships. Tests build their input here instead of spelling out
    /// every field, so a new field is added in one place.
    pub fn builder(
        node_type: impl Into<String>,
        content: impl Into<String>,
    ) -> CreateNodeInputBuilder {
        CreateNodeInputBuilder {
            id: None,
            node_type: node_type.into(),
            content: content.into(),
            parent_id: None,
            position: InsertPositionOwned::End,
            properties: Value::Object(Default::default()),
            collections: Vec::new(),
            collection_ids: Vec::new(),
            relationships: Vec::new(),
            lifecycle_status: None,
        }
    }
}

/// Builds a [`CreateNodeInput`]; see [`CreateNodeInput::builder`].
#[cfg(any(test, feature = "test-builders"))]
#[derive(Debug)]
pub struct CreateNodeInputBuilder {
    id: Option<String>,
    node_type: String,
    content: String,
    parent_id: Option<String>,
    position: InsertPositionOwned,
    properties: Value,
    collections: Vec<String>,
    collection_ids: Vec<String>,
    relationships: Vec<NewRelationship>,
    lifecycle_status: Option<String>,
}

#[cfg(any(test, feature = "test-builders"))]
impl CreateNodeInputBuilder {
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// id, set from a value that may be absent.
    pub fn id_opt(mut self, id: Option<String>) -> Self {
        self.id = id;
        self
    }

    pub fn parent_id(mut self, parent_id: impl Into<String>) -> Self {
        self.parent_id = Some(parent_id.into());
        self
    }

    /// parent_id, set from a value that may be absent.
    pub fn parent_id_opt(mut self, parent_id: Option<String>) -> Self {
        self.parent_id = parent_id;
        self
    }

    pub fn position(mut self, position: InsertPositionOwned) -> Self {
        self.position = position;
        self
    }

    pub fn properties(mut self, properties: Value) -> Self {
        self.properties = properties;
        self
    }

    pub fn collections(mut self, collections: Vec<String>) -> Self {
        self.collections = collections;
        self
    }

    pub fn collection_ids(mut self, collection_ids: Vec<String>) -> Self {
        self.collection_ids = collection_ids;
        self
    }

    pub fn relationships(mut self, relationships: Vec<NewRelationship>) -> Self {
        self.relationships = relationships;
        self
    }

    pub fn lifecycle_status(mut self, status: impl Into<String>) -> Self {
        self.lifecycle_status = Some(status.into());
        self
    }

    /// The lifecycle status, set from a value that may be absent.
    pub fn lifecycle_status_opt(mut self, status: Option<String>) -> Self {
        self.lifecycle_status = status;
        self
    }

    pub fn build(self) -> CreateNodeInput {
        CreateNodeInput {
            id: self.id,
            node_type: self.node_type,
            content: self.content,
            parent_id: self.parent_id,
            position: self.position,
            properties: self.properties,
            collections: self.collections,
            collection_ids: self.collection_ids,
            relationships: self.relationships,
            lifecycle_status: self.lifecycle_status,
        }
    }
}

#[derive(Debug)]
pub struct CreateNodeOutput {
    pub node_id: String,
    pub node_type: String,
    pub parent_id: Option<String>,
    /// Leaf collection IDs the node was added to, in request order.
    pub collection_ids: Vec<String>,
    pub node_data: Value,
    /// Where the store placed the node's parent edge; `None` for a root node.
    pub placement: Option<ChildPlacement>,
}

#[derive(Debug)]
pub struct GetNodeInput {
    pub node_id: String,
}

pub type GetNodeOutput = Value;

#[derive(Debug, Default)]
pub struct UpdateNodeInput {
    pub node_id: String,
    /// If None, current version is auto-fetched (convenient for agents).
    pub version: Option<i64>,
    pub node_type: Option<String>,
    pub content: Option<String>,
    pub properties: Option<Value>,
    /// Collection paths to add the node to. Missing segments are created.
    pub add_to_collections: Vec<String>,
    /// Collection IDs to add the node to. The ID-based counterpart of
    /// [`Self::add_to_collections`]; callers pass one form or the other.
    pub add_to_collection_ids: Vec<String>,
    /// Collection IDs to remove the node from. IDs, not paths: removal detaches
    /// an existing `member_of` edge, so a path passed here would resolve to
    /// nothing and silently remove no membership.
    pub remove_from_collection_ids: Vec<String>,
    pub lifecycle_status: Option<String>,
    /// Property keys to remove, after `properties` is merged. See
    /// `NodeUpdate::unset_properties`.
    pub unset_properties: Vec<String>,
}

#[derive(Debug)]
pub struct UpdateNodeOutput {
    pub node_id: String,
    pub version: i64,
    pub node_data: Value,
    /// Leaf collection IDs added, in request order.
    pub collections_added: Vec<String>,
    /// Collection IDs removed, in request order.
    pub collections_removed: Vec<String>,
}

#[derive(Debug)]
pub struct DeleteNodeInput {
    pub node_id: String,
    pub version: Option<i64>,
}

#[derive(Debug)]
pub struct DeleteMergedNodeInput {
    pub node_id: String,
    pub version: Option<i64>,
    /// The node it was merged into, which takes its comments.
    pub survivor_id: String,
}

#[derive(Debug)]
pub struct DeleteNodeOutput {
    pub node_id: String,
    pub existed: bool,
    pub deleted_count: u64,
}

/// A single filter condition
#[derive(Debug, Deserialize)]
pub struct QueryFilterItem {
    pub field: String,
    pub operator: String,
    pub value: Value,
}

#[derive(Debug)]
pub struct QueryNodesInput {
    pub node_type: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub collection_id: Option<String>,
    pub collection: Option<String>,
    pub filters: Option<Vec<QueryFilterItem>>,
}

#[derive(Debug)]
pub struct QueryNodesOutput {
    pub nodes: Vec<Value>,
    pub count: usize,
    pub collection_id: Option<String>,
}

// ============================================================================
// Helpers
// ============================================================================

/// Convert nodes to the flattened wire shape, with each extending node's
/// inherited property buckets folded into its own first (ADR-078).
///
/// The flattener reads a single bucket, so without the collapse an extending
/// node comes back missing every inherited value — an `issue` extending
/// `task` loses its `status`. Every read and write result in this module goes
/// through here so none can skip it; the daemon applies the same collapse at
/// its own boundary for the same reason. Public for a consumer that holds
/// [`Node`]s another op returned and needs them in this shape. Values come
/// back in the order the nodes were given.
pub async fn nodes_to_typed_values(
    node_service: &NodeService,
    nodes: Vec<Node>,
) -> Result<Vec<Value>, OpsError> {
    let collapsed = node_service.collapse_chain_for_wire(nodes).await?;
    crate::models::nodes_to_typed_values(collapsed).map_err(OpsError::Internal)
}

/// Single-node form of [`nodes_to_typed_values`].
async fn node_to_typed_value(node_service: &NodeService, node: Node) -> Result<Value, OpsError> {
    let mut values = nodes_to_typed_values(node_service, vec![node]).await?;
    values
        .pop()
        .ok_or_else(|| OpsError::Internal("node conversion returned no value".to_string()))
}

fn parse_filter_operator(op: &str) -> Result<FilterOperator, OpsError> {
    match op {
        "equals" => Ok(FilterOperator::Equals),
        "not_equals" => Ok(FilterOperator::NotEquals),
        "contains" => Ok(FilterOperator::Contains),
        "starts_with" => Ok(FilterOperator::StartsWith),
        "ends_with" => Ok(FilterOperator::EndsWith),
        other => Err(OpsError::InvalidParams(format!(
            "Unsupported filter operator: '{}'. Supported: equals, not_equals, contains, starts_with, ends_with",
            other
        ))),
    }
}

// ============================================================================
// Operations
// ============================================================================

/// The types whose nodes are the root of a document: a node of one of these
/// (or of a type that extends one) takes its content as a markdown document
/// when it is created through [`create_document_node`].
///
/// The markup types (`code-block`, `quote-block`, `table` and the other block
/// types) keep multi-line content as it is, and so do the types that name
/// themselves some other way (`person`, `date`, `collection`, `schema` and the
/// rest).
const DOCUMENT_TYPES: [CoreNodeType; 7] = [
    CoreNodeType::Text,
    CoreNodeType::Task,
    CoreNodeType::Project,
    CoreNodeType::Spec,
    CoreNodeType::Decision,
    // `issue` and `software-project` extend `task` and `project`; they are
    // listed so the list reads as the types a document can be.
    CoreNodeType::Issue,
    CoreNodeType::SoftwareProject,
];

/// A document's body, parsed to hang under its root.
struct DocumentBody {
    root_id: String,
    children: Vec<crate::markdown::PreparedNode>,
}

fn parse_error(e: impl std::fmt::Debug) -> OpsError {
    OpsError::InvalidParams(format!("Failed to parse markdown: {e:?}"))
}

/// Give a single block with no front matter the type and content the importer
/// gives it. A `text` create takes the parsed node type, content and
/// properties (a heading is a `header`, a checklist line a `checkbox`, a bullet
/// line a `text` without its marker). Any other document type is a named
/// record, so its type is kept and the block is its title: a heading loses its
/// marker, a plain paragraph is stored as given, and a block that cannot be a
/// title is refused, as the first line of a longer document is.
fn apply_single_block(
    input: &mut CreateNodeInput,
    block: crate::markdown::PreparedNode,
) -> Result<(), OpsError> {
    if crate::models::CoreNodeType::Text.is_exactly(&input.node_type) {
        input.node_type = block.node_type;
        input.content = block.content;
        let mut merged = match block.properties {
            Value::Object(parsed) => parsed,
            _ => serde_json::Map::new(),
        };
        match std::mem::take(&mut input.properties) {
            Value::Object(given) => merged.extend(given),
            Value::Null => {}
            other => {
                input.properties = other;
                return Err(OpsError::InvalidParams(
                    "properties must be an object".to_string(),
                ));
            }
        }
        input.properties = Value::Object(merged);
        return Ok(());
    }
    let first_line = input
        .content
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default();
    if let Some(problem) = crate::markdown::title_line_problem(first_line) {
        return Err(OpsError::InvalidParams(format!(
            "The content of a {} is its title, and it must be a plain line or a heading; this \
             one is {problem}",
            input.node_type
        )));
    }
    if crate::models::CoreNodeType::Header.is_exactly(&block.node_type) {
        input.content = crate::markdown::root_content_for_title(first_line, false);
    }
    Ok(())
}

/// Turn the content of a create into a document: the root takes the title
/// and the front matter, and the rest is parsed into children by the
/// importer's parser. Does nothing for a type that is not a document type. A
/// single block with no front matter stays one node, with the type and content
/// [`apply_single_block`] gives it. Refuses (so nothing is created) content whose first
/// line cannot be a title, and a front matter block that does not parse.
async fn split_document(
    node_service: &Arc<NodeService>,
    input: &mut CreateNodeInput,
) -> Result<Option<DocumentBody>, OpsError> {
    let mut is_document_type = false;
    for base in DOCUMENT_TYPES {
        if node_service.type_is_a(&input.node_type, base).await? {
            is_document_type = true;
            break;
        }
    }
    if !is_document_type || input.content.trim().is_empty() {
        return Ok(None);
    }
    if input.content.len() > crate::markdown::MAX_MARKDOWN_SIZE {
        return Err(OpsError::InvalidParams(format!(
            "Markdown content exceeds maximum size of {} bytes (got {} bytes)",
            crate::markdown::MAX_MARKDOWN_SIZE,
            input.content.len()
        )));
    }

    let front_matter = match crate::markdown::parse_front_matter(&input.content) {
        crate::markdown::FrontMatterBlock::Absent => None,
        crate::markdown::FrontMatterBlock::Parsed(front) => Some(front),
        crate::markdown::FrontMatterBlock::Malformed => {
            return Err(OpsError::InvalidParams(
                "The content starts with a `---` block that is not front matter: between the \
                 `---` lines it must be a YAML mapping with unique string keys"
                    .to_string(),
            ))
        }
    };
    let document = match &front_matter {
        Some(front) => front.body.clone(),
        None => input.content.clone(),
    };

    let blocks =
        crate::markdown::prepare_nodes_from_markdown(&document, None).map_err(parse_error)?;
    if front_matter.is_none() && blocks.len() <= 1 {
        if let Some(block) = blocks.into_iter().next() {
            apply_single_block(input, block)?;
        }
        return Ok(None);
    }

    let first_line = document
        .lines()
        .find(|l| !l.trim().is_empty())
        .ok_or_else(|| {
            OpsError::InvalidParams(
                "The content has front matter but no title: the first line after it is the node's title"
                    .to_string(),
            )
        })?;
    if let Some(problem) = crate::markdown::title_line_problem(first_line) {
        return Err(OpsError::InvalidParams(format!(
            "The first line of a markdown document is the node's title, and it must be a plain \
             line or a heading; this one is {problem}"
        )));
    }
    let title = crate::markdown::root_content_for_title(first_line, false);
    let body = crate::markdown::content_without_title_line(&document, first_line, false);

    let root_id = input
        .id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let children = crate::markdown::prepare_nodes_from_markdown(&body, Some(root_id.clone()))
        .map_err(parse_error)?;
    if children.len() + 1 > crate::markdown::MAX_NODES_PER_IMPORT {
        return Err(OpsError::InvalidParams(format!(
            "The content would create {} nodes, exceeding the maximum of {}",
            children.len() + 1,
            crate::markdown::MAX_NODES_PER_IMPORT
        )));
    }

    if let Some(front) = front_matter {
        // Every key is set as given: the write stores one the type declares
        // and refuses any other, naming the key and the type. A property the
        // caller gave explicitly wins.
        let from_front_matter = crate::markdown::front_matter_properties(front.fields);
        let mut properties = match std::mem::take(&mut input.properties) {
            Value::Object(map) => map,
            Value::Null => serde_json::Map::new(),
            other => {
                input.properties = other;
                return Err(OpsError::InvalidParams(
                    "properties must be an object when the content has front matter".to_string(),
                ));
            }
        };
        for (key, value) in from_front_matter {
            properties.entry(key).or_insert(value);
        }
        input.properties = Value::Object(properties);
    }

    input.id = Some(root_id.clone());
    input.content = title;
    Ok(Some(DocumentBody { root_id, children }))
}

/// Create a node from a markdown document: the entry point for a caller that
/// means its content to be one (the CLI's `node create`). A node of a document
/// type given more than one block, or front matter, has its first line as its
/// content, its front matter as its properties and the rest as its children
/// (see [`DOCUMENT_TYPES`]). Anything else is [`create_node`].
///
/// The root and its body are written by two transactions, so the guarantee is
/// weaker than one: if the body cannot be written the root is deleted again,
/// and the call fails.
pub async fn create_document_node(
    node_service: &Arc<NodeService>,
    mut input: CreateNodeInput,
) -> Result<CreateNodeOutput, OpsError> {
    let document = split_document(node_service, &mut input).await?;
    let output = create_node(node_service, input).await?;
    let Some(DocumentBody { root_id, children }) = document else {
        return Ok(output);
    };
    if children.is_empty() {
        return Ok(output);
    }

    let rows: Vec<_> = children
        .into_iter()
        .map(|n| {
            (
                n.id,
                n.node_type,
                n.content,
                n.parent_id.or_else(|| Some(root_id.clone())),
                n.order,
                n.properties,
            )
        })
        .collect();
    if let Err(error) = node_service.bulk_create_hierarchy(rows).await {
        // The root alone is not the document that was asked for.
        if let Err(cleanup) = node_service.delete_node_unchecked(&root_id).await {
            tracing::warn!(root_id, %cleanup, "could not remove a document root whose body failed");
        }
        return Err(error.into());
    }
    Ok(output)
}

/// Create a node, optionally adding to a collection and setting lifecycle status.
pub async fn create_node(
    node_service: &Arc<NodeService>,
    input: CreateNodeInput,
) -> Result<CreateNodeOutput, OpsError> {
    let parent_id = input.parent_id.clone();
    let node_type = input.node_type.clone();

    if !input.collections.is_empty() && !input.collection_ids.is_empty() {
        return Err(OpsError::InvalidParams(
            "Pass collection paths or collection IDs, not both".to_string(),
        ));
    }

    // A node with a parent cannot be a member of a collection directly, and
    // the join would refuse it only after the paths below had created
    // collections and hierarchy edges, so it is refused first.
    if input.parent_id.is_some() && !input.collections.is_empty() {
        return Err(OpsError::InvalidParams(
            "A node with a parent cannot be filed into collections; file its root node instead"
                .to_string(),
        ));
    }

    // Collections named by path are resolved (and created when missing) to
    // ids before the node is written, so a bad path (too deep, invalid, a
    // store error) fails the call with no node behind it, and the join to the
    // leaf collections then goes through the create's own transaction like
    // one requested by id. A collection resolved here and left empty by a
    // later refusal is harmless: it is the node a retry resolves to.
    let mut collection_ids_requested = input.collection_ids.clone();
    let mut links = Vec::new();
    for relationship in input.relationships {
        match relationship.name.as_str() {
            "member_of" => {
                if !collection_ids_requested.contains(&relationship.target_id) {
                    collection_ids_requested.push(relationship.target_id);
                }
                continue;
            }
            "has_child" => {
                return Err(OpsError::InvalidParams(
                    "has_child is not a relationship to pass on create; set the parent instead"
                        .to_string(),
                ));
            }
            _ => {}
        }
        // A reverse name (`project` for a project's `tasks`) is stored as the
        // forward edge from the other node, so it is written that way round.
        // The resolver reads the node id only to probe whether an untyped
        // declaration's edges reach it. A new node has none, so the reverse
        // name of an untyped declaration is refused here, where `relationship
        // create` would resolve it: refused, never linked the wrong way round.
        let resolved = rel_ops::resolve_relationship_name(
            node_service,
            "",
            &input.node_type,
            &relationship.name,
        )
        .await
        .map_err(|e| {
            OpsError::InvalidParams(format!(
                "Cannot link the new node with {}={}: {e}",
                relationship.name, relationship.target_id
            ))
        })?;
        match resolved {
            rel_ops::ResolvedRelName::Reverse { forward_name, .. } => {
                if crate::models::schema::is_builtin_relationship(&forward_name) {
                    return Err(OpsError::InvalidParams(format!(
                        "Cannot link the new node with {}={}: {} is the other end of a \
                         built-in relationship, which a create does not write",
                        relationship.name, relationship.target_id, relationship.name
                    )));
                }
                links.push(NewNodeLink {
                    relationship: NewRelationship {
                        name: forward_name,
                        ..relationship
                    },
                    new_node_is_target: true,
                });
            }
            _ => links.push(NewNodeLink {
                relationship,
                new_node_is_target: false,
            }),
        }
    }
    if !input.collections.is_empty() {
        let collection_service = CollectionService::new(node_service.store(), node_service);
        for path in &input.collections {
            let resolved = collection_service.resolve_path(path).await?;
            // Two paths can end on the same collection; it is joined once.
            if !collection_ids_requested
                .iter()
                .any(|id| id == resolved.leaf_id())
            {
                collection_ids_requested.push(resolved.leaf_id().to_string());
            }
        }
    }

    // A collection's id is derived from its name, so a collection created
    // here is the same node as one created by the collection op or an import.
    // A subtype of collection is named the same way (ADR-086 §5).
    let id = match input.id {
        Some(id) => Some(id),
        None => {
            if node_service
                .type_is_a(&input.node_type, CoreNodeType::Collection)
                .await?
            {
                Some(new_collection_id(node_service, &input.content).await?)
            } else {
                None
            }
        }
    };

    // ADR-069 §5/F6: lifecycle_status is passed into the create itself
    // rather than applied via a separate update afterward. The old
    // two-write shape had a real gap — a failure on the second write left a
    // node the caller asked to be archived/draft live and visible as
    // active, while the caller was told the operation failed. Setting it on
    // the initial insert makes that window impossible: the status is part
    // of the one write that creates the row.
    let (node_id, placement) = node_service
        .create_placed_node_in_collections(
            crate::services::CreateNodeParams {
                id,
                node_type: input.node_type,
                content: input.content,
                parent_id: input.parent_id,
                position: input.position,
                properties: input.properties,
                lifecycle_status: input.lifecycle_status,
            },
            collection_ids_requested.clone(),
            links,
        )
        .await?;

    // Every requested collection, by path or by id, was joined inside the
    // create's own transaction, so a failed join left no node behind. The one
    // exception: a database-settings create that finds the singleton already
    // present returns it without joining anything, though the ids are still
    // echoed here.
    let collection_ids = collection_ids_requested;

    // Re-fetch for final state
    let created_node = node_service
        .get_node(&node_id)
        .await
        .map_err(|e| OpsError::Internal(format!("Failed to fetch created node: {}", e)))?
        .ok_or_else(|| OpsError::Internal("Created node not found".to_string()))?;

    let node_data = node_to_typed_value(node_service, created_node).await?;

    Ok(CreateNodeOutput {
        node_id,
        node_type,
        parent_id,
        collection_ids,
        node_data,
        placement,
    })
}

/// Get a single node by ID.
pub async fn get_node(
    node_service: &Arc<NodeService>,
    input: GetNodeInput,
) -> Result<GetNodeOutput, OpsError> {
    let node = node_service
        .get_node(&input.node_id)
        .await
        .map_err(|e| OpsError::Internal(format!("Failed to get node: {}", e)))?
        .ok_or_else(|| OpsError::NotFound {
            id: input.node_id.clone(),
        })?;

    node_to_typed_value(node_service, node).await
}

/// Update a node with auto-fetch of version when not provided.
/// On VersionConflict, embeds current node state in the error.
pub async fn update_node(
    node_service: &Arc<NodeService>,
    input: UpdateNodeInput,
) -> Result<UpdateNodeOutput, OpsError> {
    if !input.add_to_collections.is_empty() && !input.add_to_collection_ids.is_empty() {
        return Err(OpsError::InvalidParams(
            "Pass collection paths or collection IDs, not both".to_string(),
        ));
    }

    let update = NodeUpdate {
        content: input.content,
        node_type: input.node_type,
        properties: input.properties,
        title: None,
        lifecycle_status: input.lifecycle_status,
        unset_properties: input.unset_properties,
    };

    // When there are no field changes, skip the core update call — a no-op
    // NodeUpdate would be rejected with "Update contains no changes". Collection
    // operations below are still applied.
    let current_node = if update.is_empty() {
        let node = node_service
            .get_node(&input.node_id)
            .await
            .map_err(|e| OpsError::Internal(format!("Failed to get node: {}", e)))?
            .ok_or_else(|| OpsError::NotFound {
                id: input.node_id.clone(),
            })?;
        // A version the caller named holds for the collection changes below
        // too: they are refused when the node has moved past it. This is a
        // check ahead of them, not a lock: a membership change does not
        // advance the node's version.
        if let Some(expected) = input.version.filter(|v| *v != node.version) {
            let actual = node.version;
            return Err(OpsError::VersionConflict {
                node_id: input.node_id,
                expected,
                actual,
                current_node: node_to_typed_value(node_service, node).await.ok(),
            });
        }
        node
    } else {
        // Auto-fetch version if not provided
        let version = match input.version {
            Some(v) => v,
            None => {
                let node = node_service
                    .get_node(&input.node_id)
                    .await
                    .map_err(|e| OpsError::Internal(format!("Failed to get node: {}", e)))?
                    .ok_or_else(|| OpsError::NotFound {
                        id: input.node_id.clone(),
                    })?;
                node.version
            }
        };

        match node_service
            .update_node(&input.node_id, version, update)
            .await
        {
            Ok(node) => node,
            Err(crate::services::NodeServiceError::VersionConflict {
                node_id,
                expected_version,
                actual_version,
            }) => {
                // Embed current state for client-side merge, in the FLATTENED
                // wire shape (`node_to_typed_value`) every other read/write
                // returns. Serializing the raw `Node` here instead would leave
                // type-specific fields buried under `properties[<type>]`, and
                // the client hydrates this payload directly into its store —
                // so an ai-chat conflict would strand the viewer with
                // `status`/`messages` undefined at the top level.
                let current_node = match node_service.get_node(&node_id).await {
                    // Best-effort: failing to render the payload must not
                    // mask the conflict itself.
                    Ok(Some(n)) => match node_to_typed_value(node_service, n).await {
                        Ok(value) => Some(value),
                        Err(e) => {
                            tracing::warn!(%node_id, error = %e, "version conflict: could not render the current node for the client merge");
                            None
                        }
                    },
                    _ => None,
                };
                return Err(OpsError::VersionConflict {
                    node_id,
                    expected: expected_version,
                    actual: actual_version,
                    current_node,
                });
            }
            Err(e) => return Err(OpsError::from(e)),
        }
    };

    // Handle collection operations
    let collection_service = CollectionService::new(node_service.store(), node_service);
    let mut collections_added =
        Vec::with_capacity(input.add_to_collections.len() + input.add_to_collection_ids.len());
    let mut collections_removed = Vec::with_capacity(input.remove_from_collection_ids.len());

    for path in &input.add_to_collections {
        let resolved = collection_service
            .add_to_collection_by_path(&input.node_id, path)
            .await?;
        collections_added.push(resolved.leaf_id().to_string());
    }

    for collection_id in &input.add_to_collection_ids {
        collection_service
            .add_to_collection(&input.node_id, collection_id)
            .await?;
        collections_added.push(collection_id.clone());
    }

    for collection_id in &input.remove_from_collection_ids {
        collection_service
            .remove_from_collection(&input.node_id, collection_id)
            .await?;
        collections_removed.push(collection_id.clone());
    }

    // Re-fetch if collection membership changed
    let final_node = if !collections_added.is_empty() || !collections_removed.is_empty() {
        node_service
            .get_node(&input.node_id)
            .await
            .map_err(|e| OpsError::Internal(format!("Failed to fetch updated node: {}", e)))?
            .unwrap_or(current_node)
    } else {
        current_node
    };

    let node_data = node_to_typed_value(node_service, final_node).await?;
    let version = node_data
        .get("version")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    Ok(UpdateNodeOutput {
        node_id: input.node_id,
        version,
        node_data,
        collections_added,
        collections_removed,
    })
}

/// What a dry run of an update found, with the node it was asked of.
#[derive(Debug)]
pub struct DryRunUpdateOutput {
    pub node_id: String,
    /// The version the node is at. A dry run changes nothing, this included.
    pub version: i64,
    pub verdict: crate::services::DryRunVerdict,
}

impl DryRunUpdateOutput {
    /// The verdict as the JSON a CLI or an agent tool call reads.
    pub fn to_json(&self) -> Value {
        use crate::services::DryRunVerdict;
        let mut out = serde_json::json!({
            "dry_run": true,
            "node_id": self.node_id,
            "version": self.version,
            "allowed": self.verdict.is_allowed(),
        });
        match &self.verdict {
            DryRunVerdict::Allowed => {}
            DryRunVerdict::Rejected {
                play_id,
                rule_name,
                message,
            } => {
                out["rejected_by"] = serde_json::json!({
                    "play_id": play_id, "rule_name": rule_name, "message": message,
                });
            }
            DryRunVerdict::Unresolved {
                play_id,
                rule_name,
                reason,
            } => {
                out["unresolved"] = serde_json::json!({
                    "play_id": play_id, "rule_name": rule_name, "reason": reason,
                });
            }
        }
        out
    }
}

/// Evaluate an update without making it (ADR-094 §9): would a rule reject
/// this change to the node's content, type or properties? Nothing is written
/// and no version changes.
///
/// A version the caller names is held to as on a write: a node that has moved
/// past it is a `VersionConflict`. Whatever else would fail the write before
/// a rule runs (a value the schema refuses, say) fails the dry run the same
/// way. Collection changes run no invariant rule and are refused here.
pub async fn dry_run_update_node(
    node_service: &Arc<NodeService>,
    input: UpdateNodeInput,
) -> Result<DryRunUpdateOutput, OpsError> {
    if !input.add_to_collections.is_empty()
        || !input.add_to_collection_ids.is_empty()
        || !input.remove_from_collection_ids.is_empty()
    {
        return Err(OpsError::InvalidParams(
            "A dry run evaluates a change to a node's content, type or properties. Collection \
             changes are not evaluated: leave them out."
                .to_string(),
        ));
    }
    let node = node_service
        .get_node(&input.node_id)
        .await
        .map_err(|e| OpsError::Internal(format!("Failed to get node: {}", e)))?
        .ok_or_else(|| OpsError::NotFound {
            id: input.node_id.clone(),
        })?;
    if let Some(expected) = input.version.filter(|v| *v != node.version) {
        let actual = node.version;
        return Err(OpsError::VersionConflict {
            node_id: input.node_id,
            expected,
            actual,
            current_node: node_to_typed_value(node_service, node).await.ok(),
        });
    }

    let update = NodeUpdate {
        content: input.content,
        node_type: input.node_type,
        properties: input.properties,
        title: None,
        lifecycle_status: input.lifecycle_status,
        unset_properties: input.unset_properties,
    };
    let verdict = node_service.dry_run_update(&node, update).await?;
    Ok(DryRunUpdateOutput {
        node_id: node.id,
        version: node.version,
        verdict,
    })
}

/// Delete a node with optional version check.
pub async fn delete_node(
    node_service: &Arc<NodeService>,
    input: DeleteNodeInput,
) -> Result<DeleteNodeOutput, OpsError> {
    // Auto-fetch version if not provided
    let version = match input.version {
        Some(v) => v,
        None => {
            let node = node_service
                .get_node(&input.node_id)
                .await
                .map_err(|e| OpsError::Internal(format!("Failed to get node: {}", e)))?
                .ok_or_else(|| OpsError::NotFound {
                    id: input.node_id.clone(),
                })?;
            node.version
        }
    };

    let result = node_service.delete_node(&input.node_id, version).await?;

    Ok(DeleteNodeOutput {
        node_id: input.node_id,
        existed: result.existed,
        deleted_count: result.deleted_count,
    })
}

/// Delete a node merged into `survivor_id`, moving its comments there, at
/// `version` or else its current version. A node already gone is reported
/// with `existed: false` rather than refused; a missing survivor is
/// [`OpsError::NotFound`].
pub async fn delete_merged_node(
    node_service: &Arc<NodeService>,
    input: DeleteMergedNodeInput,
) -> Result<DeleteNodeOutput, OpsError> {
    let version = match input.version {
        Some(v) => v,
        None => match node_service.get_node(&input.node_id).await? {
            Some(node) => node.version,
            None => {
                return Ok(DeleteNodeOutput {
                    node_id: input.node_id,
                    existed: false,
                    deleted_count: 0,
                })
            }
        },
    };
    let result = node_service
        .delete_merged_node(&input.node_id, version, &input.survivor_id)
        .await?;
    Ok(DeleteNodeOutput {
        node_id: input.node_id,
        existed: result.existed,
        deleted_count: result.deleted_count,
    })
}

/// Query nodes with collection resolution, collection-scoped pagination, and
/// structured title/content/property filters.
pub async fn query_nodes(
    node_service: &Arc<NodeService>,
    input: QueryNodesInput,
) -> Result<QueryNodesOutput, OpsError> {
    query_nodes_excluding(node_service, input, &[]).await
}

/// [`query_nodes`], leaving out every node whose type is one of `excluded` or
/// extends one of them. The exclusion is part of the statement, so `limit`
/// rows come back whenever that many match.
pub async fn query_nodes_excluding(
    node_service: &Arc<NodeService>,
    input: QueryNodesInput,
    excluded: &[crate::models::CoreNodeType],
) -> Result<QueryNodesOutput, OpsError> {
    // Resolve collection ID if path provided
    let collection_id = if let Some(path) = &input.collection {
        let collection_service = CollectionService::new(node_service.store(), node_service);
        match collection_service.resolve_path(path).await {
            Ok(resolved) => Some(resolved.leaf_id().to_string()),
            Err(crate::services::NodeServiceError::CollectionNotFound(_)) => {
                return Ok(QueryNodesOutput {
                    nodes: vec![],
                    count: 0,
                    collection_id: None,
                });
            }
            Err(e) => return Err(OpsError::from(e)),
        }
    } else {
        input.collection_id.clone()
    };

    // Get collection members if filtering
    let collection_member_ids: Option<HashSet<String>> = if let Some(coll_id) = &collection_id {
        let collection_service = CollectionService::new(node_service.store(), node_service);
        let members = collection_service
            .get_collection_members(coll_id, false)
            .await?;
        Some(members.into_iter().map(|n| n.id).collect())
    } else {
        None
    };

    // Build filter
    let mut filter = NodeFilter::new();

    if let Some(node_type) = input.node_type {
        filter = filter.with_node_type(node_type);
    }

    // pagination differs for a collection-scoped query. Pushing offset/limit
    // to SQL paginated the WRONG set (membership is filtered after the query), and
    // the old fixed 1000 over-fetch silently dropped any member outside the newest
    // 1000 rows. Instead SCOPE the SQL to the collection's members via `with_ids` —
    // which `NodeQuery.ids` now translates to a chunked `id IN (…)` (bounded by the
    // member set, NOT a full-table scan) — and apply offset/limit IN MEMORY below.
    match &collection_member_ids {
        Some(member_ids) if member_ids.is_empty() => {
            // Empty collection → no members can match; skip the query entirely.
            return Ok(QueryNodesOutput {
                nodes: vec![],
                count: 0,
                collection_id,
            });
        }
        Some(member_ids) => {
            filter = filter.with_ids(member_ids.iter().cloned().collect());
        }
        None => {
            filter = filter.with_limit(input.limit.unwrap_or(100));
            if let Some(offset) = input.offset {
                filter = filter.with_offset(offset);
            }
        }
    }

    // Apply structured filters
    if let Some(filters) = input.filters {
        let mut seen_fields = HashSet::new();
        for f in filters {
            if !seen_fields.insert(f.field.clone()) {
                return Err(OpsError::InvalidParams(format!(
                    "Duplicate filter field '{}'. Each field may appear at most once.",
                    f.field
                )));
            }
            let value_str = match &f.value {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            match (f.field.as_str(), f.operator.as_str()) {
                ("content", "contains") => {
                    filter = filter.with_content_contains(value_str);
                }
                ("title", "contains") => {
                    filter = filter.with_title_contains(value_str);
                }
                ("content" | "title", op) => {
                    return Err(OpsError::InvalidParams(format!(
                        "Field '{}' only supports 'contains' operator, got '{}'",
                        f.field, op
                    )));
                }
                (_field, op) => {
                    let operator = parse_filter_operator(op)?;
                    let path = format!("$.{}", f.field);
                    let prop_filter = PropertyFilter::new(path, operator, f.value.clone())
                        .map_err(|e| {
                            OpsError::InvalidParams(format!("Invalid property filter: {}", e))
                        })?;
                    filter = filter.with_property_filter(prop_filter);
                }
            }
        }
    }

    filter = filter.with_order_by(OrderBy::CreatedDesc);

    let nodes = node_service
        .query_nodes_excluding(filter, excluded)
        .await
        .map_err(|e| OpsError::Internal(format!("Failed to query nodes: {}", e)))?;

    // Paginate IN MEMORY. The SQL is already id-scoped to members (the
    // `id IN (…)` from `with_ids`), so this `member_ids.contains` is a genuine
    // defensive double-check, not the thing producing correctness. Apply offset +
    // limit over the membership set (CreatedDesc-ordered) so `offset>0` and `limit`
    // page the actual members, not the global set.
    let filtered_nodes = if let Some(member_ids) = collection_member_ids {
        let mut result: Vec<_> = nodes
            .into_iter()
            .filter(|n| member_ids.contains(&n.id))
            .collect();
        let offset = input.offset.unwrap_or(0);
        if offset > 0 {
            result = result.into_iter().skip(offset).collect();
        }
        if let Some(limit) = input.limit {
            result.truncate(limit);
        }
        result
    } else {
        nodes
    };

    let count = filtered_nodes.len();
    let typed_nodes = nodes_to_typed_values(node_service, filtered_nodes).await?;

    Ok(QueryNodesOutput {
        nodes: typed_nodes,
        count,
        collection_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::NodeServiceError;

    /// The builder's defaults are what most tests rely on: a root node
    /// appended among its siblings, with nothing else set.
    #[test]
    fn the_builder_defaults_to_a_root_node_appended_at_the_end() {
        let input = CreateNodeInput::builder("text", "c").build();
        assert!(matches!(input.position, InsertPositionOwned::End));
        assert!(input.id.is_none() && input.parent_id.is_none());
        assert_eq!(input.properties, serde_json::json!({}));
        assert!(input.lifecycle_status.is_none());
    }

    #[test]
    fn test_parse_filter_operator_valid() {
        assert!(matches!(
            parse_filter_operator("equals"),
            Ok(FilterOperator::Equals)
        ));
        assert!(matches!(
            parse_filter_operator("not_equals"),
            Ok(FilterOperator::NotEquals)
        ));
        assert!(matches!(
            parse_filter_operator("contains"),
            Ok(FilterOperator::Contains)
        ));
        assert!(matches!(
            parse_filter_operator("starts_with"),
            Ok(FilterOperator::StartsWith)
        ));
        assert!(matches!(
            parse_filter_operator("ends_with"),
            Ok(FilterOperator::EndsWith)
        ));
    }

    #[test]
    fn test_parse_filter_operator_invalid() {
        let err = parse_filter_operator("like").unwrap_err();
        assert!(matches!(err, OpsError::InvalidParams(_)));
    }

    #[test]
    fn test_ops_error_from_node_not_found() {
        let svc_err = NodeServiceError::NodeNotFound {
            id: "abc".to_string(),
        };
        let ops_err: OpsError = svc_err.into();
        assert!(matches!(ops_err, OpsError::NotFound { id } if id == "abc"));
    }

    #[test]
    fn test_ops_error_from_version_conflict() {
        let svc_err = NodeServiceError::VersionConflict {
            node_id: "n1".to_string(),
            expected_version: 5,
            actual_version: 3,
        };
        let ops_err: OpsError = svc_err.into();
        assert!(matches!(
            ops_err,
            OpsError::VersionConflict {
                node_id,
                expected: 5,
                actual: 3,
                ..
            } if node_id == "n1"
        ));
    }

    /// `create_node`'s `NodeServiceError` -> `OpsError` conversion must go
    /// through the shared `From` impl (`?`), not a hand-rolled `map_err` that
    /// flattens every failure to `Internal`. The daemon's gRPC boundary keys
    /// its status code off the `OpsError` variant
    /// (`OpsError::InvalidParams` -> `INVALID_ARGUMENT`,
    /// `OpsError::Internal` -> `INTERNAL`), so losing the variant here would
    /// report a caller mistake (an unknown node_type) as a server fault.
    #[tokio::test]
    async fn create_node_unknown_type_surfaces_as_invalid_params_not_internal() {
        let temp_dir = std::env::temp_dir().join(format!(
            "test_create_node_ops_error_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let store = crate::db::SqliteStore::new(temp_dir.join("test.db"))
            .await
            .unwrap();
        let mut store = std::sync::Arc::new(store);
        let ns = std::sync::Arc::new(crate::services::NodeService::new(&mut store).await.unwrap());

        let err = create_node(
            &ns,
            CreateNodeInput::builder("Not A Real Type", "content")
                .position(crate::services::InsertPositionOwned::End)
                .build(),
        )
        .await
        .expect_err("an unknown node_type must be rejected");

        assert!(
            matches!(err, OpsError::InvalidParams(_)),
            "expected InvalidParams so the daemon reports INVALID_ARGUMENT, got: {:?}",
            err
        );
    }
    async fn test_service(tag: &str) -> std::sync::Arc<crate::services::NodeService> {
        let temp_dir = std::env::temp_dir().join(format!("{tag}_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let store = crate::db::SqliteStore::new(temp_dir.join("test.db"))
            .await
            .unwrap();
        let mut store = std::sync::Arc::new(store);
        std::sync::Arc::new(crate::services::NodeService::new(&mut store).await.unwrap())
    }

    fn root_text_input(id: &str, collection_ids: Vec<String>) -> CreateNodeInput {
        CreateNodeInput::builder("text", String::new())
            .id(id.to_string())
            .position(crate::services::InsertPositionOwned::End)
            .collection_ids(collection_ids)
            .build()
    }

    #[tokio::test]
    async fn create_root_text_node_joins_collection_by_id() {
        let ns = test_service("create_node_join_ok").await;
        let collection = ns
            .create_node(Node::new(
                "collection".to_string(),
                "Reading".to_string(),
                serde_json::json!({}),
            ))
            .await
            .unwrap();

        let node_id = uuid::Uuid::new_v4().to_string();
        let out = create_node(&ns, root_text_input(&node_id, vec![collection.clone()]))
            .await
            .unwrap();

        assert_eq!(out.collection_ids, vec![collection.clone()]);
        let memberships = ns.store().get_node_memberships(&out.node_id).await.unwrap();
        assert_eq!(memberships, vec![collection]);
    }

    #[tokio::test]
    async fn failed_collection_join_by_id_leaves_no_node_behind() {
        let ns = test_service("create_node_join_missing").await;

        let missing_id = uuid::Uuid::new_v4().to_string();
        let missing = create_node(
            &ns,
            root_text_input(&missing_id, vec![uuid::Uuid::new_v4().to_string()]),
        )
        .await;
        assert!(missing.is_err(), "joining a missing collection must fail");
        assert!(
            ns.get_node(&missing_id).await.unwrap().is_none(),
            "a failed join must not leave the node persisted"
        );

        let not_a_collection = ns
            .create_node(Node::new(
                "text".to_string(),
                "plain".to_string(),
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        let wrong_id = uuid::Uuid::new_v4().to_string();
        let wrong = create_node(&ns, root_text_input(&wrong_id, vec![not_a_collection])).await;
        assert!(wrong.is_err(), "joining a non-collection must fail");
        assert!(ns.get_node(&wrong_id).await.unwrap().is_none());
    }

    fn root_text_input_with_paths(id: &str, collections: Vec<String>) -> CreateNodeInput {
        CreateNodeInput {
            collections,
            ..root_text_input(id, Vec::new())
        }
    }

    #[tokio::test]
    async fn create_root_text_node_joins_collections_named_by_path_in_the_create() {
        let ns = test_service("create_node_join_path").await;

        let node_id = uuid::Uuid::new_v4().to_string();
        let out = create_node(
            &ns,
            root_text_input_with_paths(
                &node_id,
                vec!["hr:policy".to_string(), "hr:policy".to_string()],
            ),
        )
        .await
        .unwrap();

        assert_eq!(out.collection_ids.len(), 1, "a repeated path joins once");
        let memberships = ns.store().get_node_memberships(&out.node_id).await.unwrap();
        assert_eq!(memberships, out.collection_ids);
    }

    /// A path that cannot be resolved fails the call before the node is
    /// written, for the CLI and gRPC callers that name collections by path.
    #[tokio::test]
    async fn failed_collection_path_leaves_no_node_behind() {
        let ns = test_service("create_node_path_invalid").await;

        for path in ["", "a::b", "a:b:c:d:e:f:g:h:i:j:k"] {
            let node_id = uuid::Uuid::new_v4().to_string();
            let result = create_node(
                &ns,
                root_text_input_with_paths(&node_id, vec!["ok".to_string(), path.to_string()]),
            )
            .await;
            assert!(result.is_err(), "path {path:?} must be refused");
            assert!(
                ns.get_node(&node_id).await.unwrap().is_none(),
                "a refused path {path:?} must not leave the node persisted"
            );
        }
    }

    /// A collection id repeated in one request is joined once: the join is
    /// idempotent, so the repeat neither fails nor doubles the membership.
    #[tokio::test]
    async fn duplicate_collection_id_joins_once() {
        let ns = test_service("create_node_join_duplicate").await;
        let collection = ns
            .create_node(Node::new(
                "collection".to_string(),
                "Reading".to_string(),
                serde_json::json!({}),
            ))
            .await
            .unwrap();

        let node_id = uuid::Uuid::new_v4().to_string();
        let out = create_node(
            &ns,
            root_text_input(&node_id, vec![collection.clone(), collection.clone()]),
        )
        .await
        .expect("a repeated collection id is not an error");
        let memberships = ns.store().get_node_memberships(&out.node_id).await.unwrap();
        assert_eq!(memberships, vec![collection]);
    }

    /// A path with a parent is refused before any collection is created.
    #[tokio::test]
    async fn collection_path_with_a_parent_creates_no_collections() {
        let ns = test_service("create_node_path_parent").await;
        let parent_id = ns
            .create_node(Node::new(
                "text".to_string(),
                "parent".to_string(),
                serde_json::json!({}),
            ))
            .await
            .unwrap();

        let node_id = uuid::Uuid::new_v4().to_string();
        let result = create_node(
            &ns,
            CreateNodeInput {
                parent_id: Some(parent_id),
                ..root_text_input_with_paths(&node_id, vec!["hr:policy".to_string()])
            },
        )
        .await;
        assert!(
            matches!(result, Err(OpsError::InvalidParams(_))),
            "{result:?}"
        );
        assert!(ns.get_node(&node_id).await.unwrap().is_none());
        let collections = ns.query_nodes_by_type("collection", false).await.unwrap();
        assert!(
            collections.is_empty(),
            "no collection may be created for a refused call: {collections:?}"
        );
    }

    /// A child created with a parent and a collection: a failed join takes the
    /// node and its parent edge back out together.
    #[tokio::test]
    async fn failed_collection_join_rolls_back_a_child_with_its_parent_edge() {
        use crate::services::CreateNodeParams;

        let ns = test_service("create_placed_join_rollback").await;
        let parent_id = ns
            .create_node(Node::new(
                "text".to_string(),
                "parent".to_string(),
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        let params = |id: &str| CreateNodeParams {
            id: Some(id.to_string()),
            node_type: "text".to_string(),
            content: "child".to_string(),
            parent_id: Some(parent_id.clone()),
            position: crate::services::InsertPositionOwned::End,
            properties: serde_json::json!({}),
            lifecycle_status: None,
        };

        let missing_child = uuid::Uuid::new_v4().to_string();
        let result = ns
            .create_placed_node_in_collections(
                params(&missing_child),
                vec![uuid::Uuid::new_v4().to_string()],
                Vec::new(),
            )
            .await;
        assert!(result.is_err(), "a missing collection must fail the create");
        assert!(ns.get_node(&missing_child).await.unwrap().is_none());

        // A real collection does not help: a node with a parent cannot be a
        // member of one directly, which the join refuses after the insert and
        // the parent edge are written.
        let collection = ns
            .create_node(Node::new(
                "collection".to_string(),
                "Reading".to_string(),
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        let filed_child = uuid::Uuid::new_v4().to_string();
        let result = ns
            .create_placed_node_in_collections(params(&filed_child), vec![collection], Vec::new())
            .await;
        assert!(result.is_err(), "a child cannot join a collection");
        assert!(ns.get_node(&filed_child).await.unwrap().is_none());

        let children = ns.get_children(&parent_id).await.unwrap();
        assert!(
            children.is_empty(),
            "no parent edge may survive a rolled-back create: {children:?}"
        );
    }
}
