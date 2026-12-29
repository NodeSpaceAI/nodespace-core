//! Each builder builds a valid value: one the type's own wire format accepts
//! and reads back unchanged.

use nodespace_proto::nodespace::CreateNodeRequest;
use nodespace_test_builders::{
    CreateNodeRequestBuilder, NodeBuilder, RawNodeInsert, SchemaFieldBuilder, SchemaNodeBuilder,
    TaskNodeBuilder, TaskPropertiesBuilder,
};
use nodespace_types::{Node, Priority, SchemaField, SchemaFieldType, SchemaNode, TaskStatus};
use prost::Message;
use serde_json::{json, Value};

#[test]
fn a_built_node_round_trips_through_its_wire_format() {
    let node = NodeBuilder::text("hello")
        .id("n1")
        .title("Hello")
        .properties(json!({"note": {"k": 1}}))
        .mentions(vec!["m1".into()])
        .build();
    let back: Node = serde_json::from_value(serde_json::to_value(&node).unwrap()).unwrap();
    assert_eq!(back, node);
    assert_eq!(node.version, 1);
    assert_eq!(node.lifecycle_status, "active");
    assert_eq!(node.node_type, "text");
}

#[test]
fn a_built_node_gets_a_fresh_id_each_time() {
    assert_ne!(
        NodeBuilder::text("a").build().id,
        NodeBuilder::text("a").build().id
    );
}

#[test]
fn a_built_request_survives_encoding_and_carries_json_properties() {
    let request = CreateNodeRequestBuilder::new("task", "write it")
        .id("t1")
        .parent_id("p1")
        .properties(json!({"task": {"status": "open"}}))
        .collections(vec!["a:b".into()])
        .relationship("related_to", "x")
        .build();
    let back = CreateNodeRequest::decode(request.encode_to_vec().as_slice()).unwrap();
    assert_eq!(back, request);
    let properties: Value = serde_json::from_str(&request.properties).unwrap();
    assert_eq!(properties["task"]["status"], "open");
    assert_eq!(request.relationships.len(), 1);
}

#[test]
fn a_default_request_is_a_root_text_node_with_no_extras() {
    let request = CreateNodeRequestBuilder::text("x").build();
    assert_eq!(request.node_type, "text");
    assert!(request.parent_id.is_none() && request.id.is_none() && request.position.is_none());
    assert!(request.collections.is_empty() && request.collection_ids.is_empty());
    assert!(!request.compare_skills);
}

#[test]
fn a_built_schema_field_round_trips_through_its_wire_format() {
    let field = SchemaFieldBuilder::new("status", SchemaFieldType::Enum)
        .friendly_name("Status")
        .required(true)
        .indexed(true)
        .description("where it stands")
        .build();
    // The wire type refuses unknown keys, so a builder that wrote a key the
    // type does not know would fail here.
    let back: SchemaField = serde_json::from_value(serde_json::to_value(&field).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(&back).unwrap(),
        serde_json::to_value(&field).unwrap()
    );
    assert_eq!(field.required, Some(true));
}

#[test]
fn a_built_schema_node_is_a_schema_the_wire_format_reads_back() {
    let schema = SchemaNodeBuilder::new("invoice", "Invoice")
        .field(SchemaFieldBuilder::text("number").build())
        .extends("task")
        .title_template("{number}")
        .build();
    let back: SchemaNode = serde_json::from_value(serde_json::to_value(&schema).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(&back).unwrap(),
        serde_json::to_value(&schema).unwrap()
    );
    assert_eq!(schema.envelope.id, "invoice");
    assert_eq!(schema.envelope.node_type, "schema");
    assert_eq!(schema.envelope.content, "Invoice");
    assert!(!schema.is_core);
    assert_eq!(back.fields.len(), 1);
}

#[test]
fn a_built_task_serializes_as_a_task_with_its_typed_fields() {
    let task = TaskNodeBuilder::new("ship it")
        .id("t1")
        .status(TaskStatus::InProgress)
        .priority(Priority::High)
        .due_date("2026-12-31")
        .build();
    let json = serde_json::to_value(&task).unwrap();
    assert_eq!(json["id"], "t1");
    assert_eq!(json["nodeType"], "task");
    assert_eq!(json["status"], "in_progress");
    assert_eq!(json["priority"], "high");
    assert_eq!(json["dueDate"], "2026-12-31");
    assert!(json.get("startedAt").is_none());
}

#[test]
fn task_properties_are_the_stored_task_bucket() {
    let properties = TaskPropertiesBuilder::new()
        .status(TaskStatus::Done)
        .priority(Priority::Low)
        .completed_at("2026-01-02")
        .build();
    assert_eq!(
        properties,
        json!({"task": {"status": "done", "priority": "low", "completed_at": "2026-01-02"}})
    );
    let node = TaskPropertiesBuilder::new().node("a task");
    assert_eq!(node.node_type, "task");
    assert_eq!(node.properties["task"]["status"], "open");
}

#[test]
fn a_raw_insert_has_one_value_for_each_placeholder() {
    let insert = RawNodeInsert::new("n1", "text").content("c").title("t");
    let placeholders = insert.sql().matches('?').count();
    assert_eq!(placeholders, insert.values().len());
    assert!(insert.sql().starts_with("INSERT INTO node "));
    assert!(insert
        .or_replace()
        .sql()
        .starts_with("INSERT OR REPLACE INTO node "));
}

#[tokio::test]
async fn execute_all_writes_every_row_across_statement_boundaries() {
    let db = libsql::Builder::new_local(":memory:")
        .build()
        .await
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "CREATE TABLE node (id TEXT PRIMARY KEY, node_type TEXT NOT NULL, content TEXT NOT NULL, \
         properties TEXT NOT NULL, title TEXT, lifecycle_status TEXT NOT NULL, version INTEGER NOT NULL, \
         created_at TEXT NOT NULL, modified_at TEXT NOT NULL)",
        (),
    )
    .await
    .unwrap();
    let count = nodespace_test_builders::ROWS_PER_STATEMENT * 2 + 7;
    let rows: Vec<RawNodeInsert> = (0..count)
        .map(|i| RawNodeInsert::new(format!("n{i}"), "text").content(format!("c{i}")))
        .collect();
    RawNodeInsert::execute_all(&conn, &rows).await;
    let mut result = conn
        .query(
            "SELECT count(*), (SELECT content FROM node WHERE id = ?1) FROM node",
            libsql::params![format!("n{}", count - 1)],
        )
        .await
        .unwrap();
    let row = result.next().await.unwrap().unwrap();
    assert_eq!(row.get::<i64>(0).unwrap() as usize, count);
    assert_eq!(row.get::<String>(1).unwrap(), format!("c{}", count - 1));
}

#[test]
fn a_raw_insert_defaults_are_the_columns_defaults() {
    let values = RawNodeInsert::new("n", "text").values();
    assert_eq!(values[3], libsql::Value::Text("{}".into()));
    assert_eq!(values[4], libsql::Value::Null);
    assert_eq!(values[5], libsql::Value::Text("active".into()));
    assert_eq!(values[6], libsql::Value::Integer(1));
}

#[test]
fn a_schema_field_defaults_to_user_protection() {
    assert_eq!(
        SchemaFieldBuilder::text("f").build().protection,
        nodespace_types::SchemaProtectionLevel::User
    );
}
