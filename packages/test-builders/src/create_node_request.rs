use nodespace_proto::nodespace::{
    create_node_request::Position, CreateNodeRequest, NewNodeRelationship,
};
use serde_json::Value;

/// Builds the gRPC [`CreateNodeRequest`]: a root `text` node with no
/// properties, no collections and no relationships, until a setter says
/// otherwise. The server generates the id unless [`Self::id`] is set.
#[derive(Debug, Clone)]
pub struct CreateNodeRequestBuilder {
    node_type: String,
    content: String,
    parent_id: Option<String>,
    properties: String,
    collections: Vec<String>,
    lifecycle_status: Option<String>,
    id: Option<String>,
    position: Option<Position>,
    collection_ids: Vec<String>,
    relationships: Vec<NewNodeRelationship>,
    compare_skills: bool,
}

impl CreateNodeRequestBuilder {
    pub fn new(node_type: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            node_type: node_type.into(),
            content: content.into(),
            parent_id: None,
            properties: String::new(),
            collections: Vec::new(),
            lifecycle_status: None,
            id: None,
            position: None,
            collection_ids: Vec::new(),
            relationships: Vec::new(),
            compare_skills: false,
        }
    }

    /// A `text` node.
    pub fn text(content: impl Into<String>) -> Self {
        Self::new("text", content)
    }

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

    /// The properties as JSON; the wire carries them encoded as a string.
    pub fn properties(mut self, properties: Value) -> Self {
        self.properties = properties.to_string();
        self
    }

    /// The properties exactly as the wire string, for a test of a malformed
    /// or empty value.
    pub fn properties_raw(mut self, properties: impl Into<String>) -> Self {
        self.properties = properties.into();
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

    pub fn lifecycle_status(mut self, status: impl Into<String>) -> Self {
        self.lifecycle_status = Some(status.into());
        self
    }

    /// The lifecycle status, set from a value that may be absent.
    pub fn lifecycle_status_opt(mut self, status: Option<String>) -> Self {
        self.lifecycle_status = status;
        self
    }

    pub fn position(mut self, position: Position) -> Self {
        self.position = Some(position);
        self
    }

    /// The position, set from a value that may be absent.
    pub fn position_opt(mut self, position: Option<Position>) -> Self {
        self.position = position;
        self
    }

    pub fn relationships(mut self, relationships: Vec<NewNodeRelationship>) -> Self {
        self.relationships = relationships;
        self
    }

    pub fn relationship(mut self, name: impl Into<String>, target_id: impl Into<String>) -> Self {
        self.relationships.push(NewNodeRelationship {
            name: name.into(),
            target_id: target_id.into(),
        });
        self
    }

    pub fn compare_skills(mut self, compare: bool) -> Self {
        self.compare_skills = compare;
        self
    }

    pub fn build(self) -> CreateNodeRequest {
        CreateNodeRequest {
            node_type: self.node_type,
            content: self.content,
            parent_id: self.parent_id,
            properties: self.properties,
            collections: self.collections,
            lifecycle_status: self.lifecycle_status,
            id: self.id,
            position: self.position,
            collection_ids: self.collection_ids,
            relationships: self.relationships,
            compare_skills: self.compare_skills,
        }
    }
}
