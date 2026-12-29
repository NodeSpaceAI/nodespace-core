use chrono::{DateTime, Utc};
use nodespace_types::{Node, NodeReference};
use serde_json::{json, Value};
use uuid::Uuid;

/// Builds a [`Node`]: a fresh id, version 1, active, timestamps of now, empty
/// properties, no mentions and no title, until a setter says otherwise.
#[derive(Debug, Clone)]
pub struct NodeBuilder {
    id: String,
    node_type: String,
    content: String,
    version: i64,
    created_at: DateTime<Utc>,
    modified_at: DateTime<Utc>,
    properties: Value,
    mentions: Vec<String>,
    mentioned_in: Vec<NodeReference>,
    title: Option<String>,
    lifecycle_status: String,
}

impl NodeBuilder {
    pub fn new(node_type: impl Into<String>) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4().to_string(),
            node_type: node_type.into(),
            content: String::new(),
            version: 1,
            created_at: now,
            modified_at: now,
            properties: json!({}),
            mentions: Vec::new(),
            mentioned_in: Vec::new(),
            title: None,
            lifecycle_status: "active".to_string(),
        }
    }

    /// A `text` node, the type most tests want.
    pub fn text(content: impl Into<String>) -> Self {
        Self::new("text").content(content)
    }

    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    pub fn content(mut self, content: impl Into<String>) -> Self {
        self.content = content.into();
        self
    }

    pub fn version(mut self, version: i64) -> Self {
        self.version = version;
        self
    }

    /// Sets both timestamps; use [`Self::modified_at`] after it for a node
    /// that was edited after it was created.
    pub fn created_at(mut self, at: DateTime<Utc>) -> Self {
        self.created_at = at;
        self.modified_at = at;
        self
    }

    pub fn modified_at(mut self, at: DateTime<Utc>) -> Self {
        self.modified_at = at;
        self
    }

    pub fn properties(mut self, properties: Value) -> Self {
        self.properties = properties;
        self
    }

    pub fn mentions(mut self, mentions: Vec<String>) -> Self {
        self.mentions = mentions;
        self
    }

    pub fn mentioned_in(mut self, mentioned_in: Vec<NodeReference>) -> Self {
        self.mentioned_in = mentioned_in;
        self
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn lifecycle_status(mut self, status: impl Into<String>) -> Self {
        self.lifecycle_status = status.into();
        self
    }

    pub fn build(self) -> Node {
        Node {
            id: self.id,
            node_type: self.node_type,
            content: self.content,
            version: self.version,
            created_at: self.created_at,
            modified_at: self.modified_at,
            properties: self.properties,
            mentions: self.mentions,
            mentioned_in: self.mentioned_in,
            title: self.title,
            lifecycle_status: self.lifecycle_status,
        }
    }
}
