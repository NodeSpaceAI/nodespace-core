use nodespace_types::Node;
use serde_json::Value;

/// The key a stored `task` node keeps its own fields under, inside the node's
/// `properties` (`{"task": {"status": "open"}}`).
pub const TASK_BUCKET: &str = "task";

pub(crate) const STATUS: &str = "status";
pub(crate) const PRIORITY: &str = "priority";
pub(crate) const DUE_DATE: &str = "due_date";
pub(crate) const STARTED_AT: &str = "started_at";
pub(crate) const COMPLETED_AT: &str = "completed_at";

/// Reads a stored task's own fields out of a node's `properties`.
///
/// This is the one place a test learns where a task keeps its fields: the key
/// of the bucket and the name of each field. A test reads `status`,
/// `priority`, the dates or a custom field through it, and writes a SQL path
/// to a task field with [`TaskProps::json_path`] or
/// [`TaskProps::json_extract`], so a change to how a task is stored is a
/// change here and to no test. The reader borrows the properties and never
/// copies or changes them.
///
/// An absent bucket or field reads as absent (`None`, `Value::Null`), the way
/// indexing a JSON value by a missing key does, so a test that expects a field
/// to be missing asks [`TaskProps::has_field`] and one that expects a null
/// reads [`TaskProps::field`].
#[derive(Debug, Clone, Copy)]
pub struct TaskProps<'a> {
    /// The task bucket, or `Value::Null` when `properties` holds none.
    bucket: &'a Value,
}

impl<'a> TaskProps<'a> {
    /// The task fields of a stored node.
    pub fn of(node: &'a Node) -> Self {
        Self::in_properties(&node.properties)
    }

    /// The task fields in a `properties` value: the node's own, or one parsed
    /// from the JSON text a wire message carries.
    pub fn in_properties(properties: &'a Value) -> Self {
        Self {
            bucket: properties.get(TASK_BUCKET).unwrap_or(&Value::Null),
        }
    }

    /// Whether `properties` holds a task bucket at all (a key, even with a
    /// null value).
    pub fn exists(&self) -> bool {
        !self.bucket.is_null()
    }

    /// Whether the bucket is a JSON object.
    pub fn is_object(&self) -> bool {
        self.bucket.is_object()
    }

    /// Whether the bucket holds `name` as a key.
    pub fn has_field(&self, name: &str) -> bool {
        self.bucket.get(name).is_some()
    }

    /// One field's value, `Value::Null` when the bucket or the field is
    /// absent. Reads custom fields a schema adds to a task, and values that
    /// are not text.
    pub fn field(&self, name: &str) -> &'a Value {
        self.bucket.get(name).unwrap_or(&Value::Null)
    }

    pub fn status(&self) -> Option<&'a str> {
        self.field(STATUS).as_str()
    }

    pub fn priority(&self) -> Option<&'a str> {
        self.field(PRIORITY).as_str()
    }

    pub fn due_date(&self) -> Option<&'a str> {
        self.field(DUE_DATE).as_str()
    }

    pub fn started_at(&self) -> Option<&'a str> {
        self.field(STARTED_AT).as_str()
    }

    pub fn completed_at(&self) -> Option<&'a str> {
        self.field(COMPLETED_AT).as_str()
    }

    /// The JSON path SQL uses for a task field: `$.task.status`. A nested
    /// field is a dotted `field`: `repository.url`.
    pub fn json_path(field: &str) -> String {
        format!("$.{TASK_BUCKET}.{field}")
    }

    /// The SQL expression that reads a task field from the `node` table's
    /// `properties` column: `json_extract(properties, '$.task.status')`.
    pub fn json_extract(field: &str) -> String {
        format!("json_extract(properties, '{}')", Self::json_path(field))
    }
}
