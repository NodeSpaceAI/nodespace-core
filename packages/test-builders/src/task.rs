use nodespace_types::{Node, Priority, TaskNode, TaskStatus};
use serde_json::{json, Map, Value};

use crate::task_props::{COMPLETED_AT, DUE_DATE, PRIORITY, STARTED_AT, STATUS};
use crate::{NodeBuilder, TASK_BUCKET};

/// Builds a [`TaskNode`], the typed shape of a `task` node: status `open`, no
/// priority and no dates, until a setter says otherwise. The envelope is
/// built by [`NodeBuilder`], so it is a task-typed node with a fresh id.
#[derive(Debug, Clone)]
pub struct TaskNodeBuilder {
    envelope: Node,
    status: TaskStatus,
    priority: Option<Priority>,
    due_date: Option<String>,
    started_at: Option<String>,
    completed_at: Option<String>,
}

impl TaskNodeBuilder {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            envelope: NodeBuilder::new("task").content(content).build(),
            status: TaskStatus::Open,
            priority: None,
            due_date: None,
            started_at: None,
            completed_at: None,
        }
    }

    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.envelope.id = id.into();
        self
    }

    pub fn status(mut self, status: TaskStatus) -> Self {
        self.status = status;
        self
    }

    pub fn priority(mut self, priority: Priority) -> Self {
        self.priority = Some(priority);
        self
    }

    pub fn due_date(mut self, due_date: impl Into<String>) -> Self {
        self.due_date = Some(due_date.into());
        self
    }

    pub fn started_at(mut self, started_at: impl Into<String>) -> Self {
        self.started_at = Some(started_at.into());
        self
    }

    pub fn completed_at(mut self, completed_at: impl Into<String>) -> Self {
        self.completed_at = Some(completed_at.into());
        self
    }

    pub fn build(self) -> TaskNode {
        TaskNode {
            envelope: self.envelope,
            status: self.status,
            priority: self.priority,
            due_date: self.due_date,
            started_at: self.started_at,
            completed_at: self.completed_at,
        }
    }
}

/// Builds the `properties` of a stored `task` node: the `task` bucket with
/// the status and whichever of priority and dates are set. A stored task keeps
/// each of its own fields in that bucket (`{"task": {"status": "open"}}`).
#[derive(Debug, Clone)]
pub struct TaskPropertiesBuilder {
    status: TaskStatus,
    priority: Option<Priority>,
    due_date: Option<String>,
    started_at: Option<String>,
    completed_at: Option<String>,
}

impl Default for TaskPropertiesBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskPropertiesBuilder {
    pub fn new() -> Self {
        Self {
            status: TaskStatus::Open,
            priority: None,
            due_date: None,
            started_at: None,
            completed_at: None,
        }
    }

    pub fn status(mut self, status: TaskStatus) -> Self {
        self.status = status;
        self
    }

    pub fn priority(mut self, priority: Priority) -> Self {
        self.priority = Some(priority);
        self
    }

    pub fn due_date(mut self, due_date: impl Into<String>) -> Self {
        self.due_date = Some(due_date.into());
        self
    }

    pub fn started_at(mut self, started_at: impl Into<String>) -> Self {
        self.started_at = Some(started_at.into());
        self
    }

    pub fn completed_at(mut self, completed_at: impl Into<String>) -> Self {
        self.completed_at = Some(completed_at.into());
        self
    }

    /// The `properties` value: the fields under the task bucket (`{"task": {...}}`).
    pub fn build(self) -> Value {
        let mut bucket = Map::new();
        bucket.insert(STATUS.into(), json!(self.status.as_str()));
        if let Some(priority) = &self.priority {
            bucket.insert(PRIORITY.into(), json!(priority.as_str()));
        }
        for (key, value) in [
            (DUE_DATE, self.due_date),
            (STARTED_AT, self.started_at),
            (COMPLETED_AT, self.completed_at),
        ] {
            if let Some(value) = value {
                bucket.insert(key.into(), json!(value));
            }
        }
        let mut properties = Map::new();
        properties.insert(TASK_BUCKET.into(), Value::Object(bucket));
        Value::Object(properties)
    }

    /// A stored `task` node holding these properties.
    pub fn node(self, content: impl Into<String>) -> Node {
        NodeBuilder::new("task")
            .content(content)
            .properties(self.build())
            .build()
    }
}
