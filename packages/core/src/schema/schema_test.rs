//! Integration tests for schema creation and updates
//!
//! Tests exercise handle_create_schema and handle_update_schema end-to-end
//! against a real NodeService / SqliteStore, covering title_template
//! validation including the field-removal-while-template-exists edge case.

use super::*;
use crate::db::SqliteStore;
use crate::models::Node;
use crate::services::NodeService;
use nodespace_test_builders::TaskProps;
use serde_json::json;
use std::sync::Arc;
use tempfile::TempDir;

async fn create_test_service() -> (Arc<NodeService>, TempDir) {
    let temp_dir = TempDir::new().expect("tempdir creation failed");
    let db_path = temp_dir.path().join("test.db");
    // NodeService::new takes &mut Arc<SqliteStore> to allow internal Arc replacement during init
    let mut store = Arc::new(
        SqliteStore::new(db_path)
            .await
            .expect("SqliteStore init failed"),
    );
    let node_service = Arc::new(
        NodeService::new(&mut store)
            .await
            .expect("NodeService init failed"),
    );
    (node_service, temp_dir)
}

// ============================================================================
// create_schema + title_template
// ============================================================================

#[tokio::test]
async fn test_create_schema_with_valid_title_template() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Customer",
            "fields": [
                { "name": "first_name", "type": "text", "protection": "user", "indexed": false },
                { "name": "last_name",  "type": "text", "protection": "user", "indexed": false }
            ],
            "title_template": "{first_name} {last_name}"
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "Valid title_template should succeed: {:?}",
        result
    );
    let val = result.expect("valid create_schema should return Ok");
    assert_eq!(val["schemaId"], "customer");
}

#[tokio::test]
async fn test_create_schema_title_template_undefined_field_rejected() {
    let (svc, _tmp) = create_test_service().await;

    // title_template references "nonexistent" which is not in fields
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Customer",
            "fields": [
                { "name": "first_name", "type": "text", "protection": "user", "indexed": false }
            ],
            "title_template": "{nonexistent}"
        }),
    )
    .await;

    assert!(
        result.is_err(),
        "title_template referencing undefined field should fail"
    );
    let err = result.unwrap_err();
    let msg = format!("{:?}", err);
    assert!(
        msg.contains("nonexistent"),
        "Error should name the bad field: {}",
        msg
    );
}

#[tokio::test]
async fn test_create_schema_without_title_template_succeeds() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "fields": [
                { "name": "amount", "type": "number", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "Schema without title_template should succeed: {:?}",
        result
    );
}

#[tokio::test]
async fn test_create_schema_duplicate_rejection_carries_existing_definition() {
    let (svc, _tmp) = create_test_service().await;

    // Seed a "ticket" schema with a specific, deliberately distinctive set of
    // fields — these are the ONLY fields the rejection is allowed to name.
    handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [
                { "name": "title", "type": "text", "protection": "user", "indexed": false, "required": true },
                { "name": "owner", "type": "text", "protection": "user", "indexed": false },
                {
                    "name": "status",
                    "type": "enum",
                    "protection": "user",
                    "indexed": false,
                    "required": true,
                    "coreValues": [
                        { "value": "triage", "label": "Triage" },
                        { "value": "shipped", "label": "Shipped" }
                    ]
                }
            ]
        }),
    )
    .await
    .expect("seed schema creation should succeed");

    // A second call names the same type but with an entirely different,
    // invented field set — the exact shape an agent sends when it never saw
    // the real definition and is guessing from the user's request.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [
                { "name": "assignee", "type": "text", "protection": "user", "indexed": false },
                { "name": "sprint", "type": "text", "protection": "user", "indexed": false },
                {
                    "name": "status",
                    "type": "enum",
                    "protection": "user",
                    "indexed": false,
                    "coreValues": [
                        { "value": "ready for dev", "label": "Ready for dev" },
                        { "value": "done", "label": "Done" }
                    ]
                }
            ]
        }),
    )
    .await;

    let msg = result
        .expect_err("creating a schema that already exists must be rejected")
        .to_string();

    // States the call was not applied.
    assert!(
        msg.contains("NOT modified") && msg.contains("NOT applied"),
        "rejection must state the existing type was not modified and this call's \
         fields were not applied: {msg}"
    );

    // Carries the EXISTING type's real fields...
    assert!(
        msg.contains("title")
            && msg.contains("owner")
            && msg.contains("triage")
            && msg.contains("shipped"),
        "rejection must render the existing type's actual definition: {msg}"
    );

    // ...and not the invented fields from the rejected call.
    assert!(
        !msg.contains("assignee") && !msg.contains("sprint") && !msg.contains("ready for dev"),
        "rejection must not describe the fields from the rejected call as if they \
         belonged to the existing type: {msg}"
    );
}

// ============================================================================
// update_schema + title_template
// ============================================================================

/// Helper: create a schema with the given fields (no title_template)
async fn create_base_schema(svc: &Arc<NodeService>, name: &str, field_names: &[&str]) -> String {
    let fields: Vec<_> = field_names
        .iter()
        .map(|n| json!({ "name": n, "type": "text", "protection": "user", "indexed": false }))
        .collect();

    let result = handle_create_schema(svc, json!({ "name": name, "fields": fields }))
        .await
        .expect("create_base_schema: schema creation failed");

    result["schemaId"]
        .as_str()
        .expect("create_base_schema: schemaId missing in response")
        .to_string()
}

/// Test-only stand-in for the deleted `SchemaNode::get_relationship`
/// accessor — its only production caller was folded into
/// `NodeService::resolve_relationships`. A schema's own directly-declared
/// relationships only, exactly as `get_relationship` read them; several
/// assertions below still want to pluck one out by name.
fn find_relationship<'a>(
    schema: &'a crate::models::SchemaNode,
    name: &str,
) -> Option<&'a crate::models::schema::SchemaRelationship> {
    schema.relationships.iter().find(|r| r.name == name)
}

#[tokio::test]
async fn test_update_schema_add_valid_title_template() {
    let (svc, _tmp) = create_test_service().await;
    // NB: not "Person" — that now collides with the core `person` schema (ADR-037).
    let schema_id = create_base_schema(&svc, "Employee", &["first_name", "last_name"]).await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "title_template": "{first_name} {last_name}"
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "Adding valid title_template should succeed: {:?}",
        result
    );
}

#[tokio::test]
async fn test_update_schema_title_template_undefined_field_rejected() {
    let (svc, _tmp) = create_test_service().await;
    let schema_id = create_base_schema(&svc, "Contact", &["email"]).await;

    // Template references "name" which doesn't exist in this schema
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "title_template": "{name}"
        }),
    )
    .await;

    assert!(
        result.is_err(),
        "title_template referencing undefined field should fail"
    );
    let msg = format!("{:?}", result.unwrap_err());
    assert!(
        msg.contains("name"),
        "Error should name the bad field: {}",
        msg
    );
}

#[tokio::test]
async fn test_update_schema_remove_field_referenced_by_existing_template_rejected() {
    let (svc, _tmp) = create_test_service().await;

    // Create schema with both fields and a title_template
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Employee",
            "fields": [
                { "name": "first_name", "type": "text", "protection": "user", "indexed": false },
                { "name": "last_name",  "type": "text", "protection": "user", "indexed": false }
            ],
            "title_template": "{first_name} {last_name}"
        }),
    )
    .await
    .expect("Employee schema creation failed");
    let schema_id = result["schemaId"].as_str().expect("schemaId missing");

    // Now try to remove first_name — template still references it
    let update_result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "remove_fields": ["first_name"]
        }),
    )
    .await;

    assert!(
        update_result.is_err(),
        "Removing a field still referenced by title_template should be rejected"
    );
    let msg = format!("{:?}", update_result.unwrap_err());
    assert!(
        msg.contains("first_name"),
        "Error should identify the dangling field: {}",
        msg
    );
}

/// Renaming a field the title template names is refused before anything is
/// written, rather than rekeying the field and then failing on the template.
/// The rename is validated against the template already stored, so it goes
/// through only in three calls: a template that does not name the field, the
/// rename, then the template with the new name.
#[tokio::test]
async fn test_update_schema_rename_of_a_field_the_template_names_changes_nothing() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Contact",
            "fields": [
                { "name": "first_name", "type": "text" },
                { "name": "last_name", "type": "text" }
            ],
            "title_template": "{first_name} {last_name}"
        }),
    )
    .await
    .expect("Contact schema creation failed");

    let refused = handle_update_schema(
        &svc,
        json!({
            "schema_id": "contact",
            "rename_fields": [{ "from": "first_name", "to": "given_name" }]
        }),
    )
    .await
    .expect_err("a rename the template still names is refused");
    let message = format!("{refused:?}");
    assert!(
        message.contains("first_name") && message.contains("title template"),
        "{message}"
    );
    let schema = svc.get_schema_node("contact").await.unwrap().unwrap();
    let names: Vec<&str> = schema.fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["first_name", "last_name"], "nothing was renamed");

    // The sequence the refusal names: a template that does not name the
    // field, the rename, then the template with the new name.
    for step in [
        json!({ "schema_id": "contact", "title_template": "{last_name}" }),
        json!({
            "schema_id": "contact",
            "rename_fields": [{ "from": "first_name", "to": "given_name" }]
        }),
        json!({ "schema_id": "contact", "title_template": "{given_name} {last_name}" }),
    ] {
        handle_update_schema(&svc, step.clone())
            .await
            .unwrap_or_else(|e| panic!("{step}: {e:?}"));
    }
    let schema = svc.get_schema_node("contact").await.unwrap().unwrap();
    assert!(schema.fields.iter().any(|f| f.name == "given_name"));
    assert_eq!(
        schema.title_template.as_deref(),
        Some("{given_name} {last_name}")
    );
}

#[tokio::test]
async fn test_update_schema_remove_field_and_clear_template_succeeds() {
    let (svc, _tmp) = create_test_service().await;

    // Create schema with title_template
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Widget",
            "fields": [
                { "name": "sku",   "type": "text", "protection": "user", "indexed": false },
                { "name": "color", "type": "text", "protection": "user", "indexed": false }
            ],
            "title_template": "{sku}"
        }),
    )
    .await
    .expect("Widget schema creation failed");
    let schema_id = result["schemaId"].as_str().expect("schemaId missing");

    // Clearing the template (empty string) while removing sku should succeed:
    // the empty template has no tokens so validation passes.
    // Note: we pass an empty string because Option<String> with serde default
    // can't distinguish "omit" from "clear" — this tests the case where
    // the caller explicitly sets an empty template to clear it.
    let update_result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "remove_fields": ["sku"],
            "title_template": ""
        }),
    )
    .await;

    assert!(
        update_result.is_ok(),
        "Removing field after clearing template should succeed: {:?}",
        update_result
    );
}

#[tokio::test]
async fn test_update_schema_remove_unrelated_field_with_template_succeeds() {
    let (svc, _tmp) = create_test_service().await;

    // Create schema with three fields; template only uses two
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Product",
            "fields": [
                { "name": "name",  "type": "text", "protection": "user", "indexed": false },
                { "name": "sku",   "type": "text", "protection": "user", "indexed": false },
                { "name": "notes", "type": "text", "protection": "user", "indexed": false }
            ],
            "title_template": "{name} ({sku})"
        }),
    )
    .await
    .expect("Product schema creation failed");
    let schema_id = result["schemaId"].as_str().expect("schemaId missing");

    // Remove "notes" — not in the template — should succeed
    let update_result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "remove_fields": ["notes"]
        }),
    )
    .await;

    assert!(
        update_result.is_ok(),
        "Removing a field not referenced by title_template should succeed: {:?}",
        update_result
    );
}

// ============================================================================
// rename_fields
// ============================================================================

#[tokio::test]
async fn test_rename_field_updates_schema_definition() {
    let (svc, _tmp) = create_test_service().await;

    // Create a schema with a field to rename
    let create_result = handle_create_schema(
        &svc,
        json!({
            "name": "RenameTest",
            "fields": [
                { "name": "old_name", "type": "text", "protection": "user", "indexed": false },
                { "name": "keep_me",  "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("Schema creation failed");
    let schema_id = create_result["schemaId"]
        .as_str()
        .expect("schemaId missing");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "rename_fields": [{ "from": "old_name", "to": "new_name" }]
        }),
    )
    .await;

    assert!(result.is_ok(), "rename_fields should succeed: {:?}", result);
    let output = result.unwrap();
    assert_eq!(output["fieldsRenamed"], serde_json::json!(1));

    // Schema definition should reflect the rename
    let schema = svc
        .get_schema_node(schema_id)
        .await
        .expect("get_schema_node failed")
        .expect("schema not found");

    let field_names: Vec<&str> = schema.fields.iter().map(|f| f.name.as_str()).collect();
    assert!(
        field_names.contains(&"new_name"),
        "new_name should exist in schema fields: {:?}",
        field_names
    );
    assert!(
        !field_names.contains(&"old_name"),
        "old_name should no longer exist in schema fields: {:?}",
        field_names
    );
    assert!(
        field_names.contains(&"keep_me"),
        "keep_me should be unchanged: {:?}",
        field_names
    );
}

#[tokio::test]
async fn test_rename_field_not_found_returns_error() {
    let (svc, _tmp) = create_test_service().await;

    let create_result = handle_create_schema(
        &svc,
        json!({
            "name": "RenameErrorTest",
            "fields": [
                { "name": "existing", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("Schema creation failed");
    let schema_id = create_result["schemaId"]
        .as_str()
        .expect("schemaId missing");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "rename_fields": [{ "from": "does_not_exist", "to": "new_name" }]
        }),
    )
    .await;

    assert!(result.is_err(), "Renaming a nonexistent field should fail");
}

#[tokio::test]
async fn test_rename_field_to_existing_field_returns_error() {
    let (svc, _tmp) = create_test_service().await;

    let create_result = handle_create_schema(
        &svc,
        json!({
            "name": "RenameConflictTest",
            "fields": [
                { "name": "field_a", "type": "text", "protection": "user", "indexed": false },
                { "name": "field_b", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("Schema creation failed");
    let schema_id = create_result["schemaId"]
        .as_str()
        .expect("schemaId missing");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "rename_fields": [{ "from": "field_a", "to": "field_b" }]
        }),
    )
    .await;

    let err = result.expect_err("Renaming to an existing field name should fail");
    assert!(
        err.to_string()
            .contains("cannot rename to an existing field"),
        "the precise own-field collision message is reported: {err}"
    );
}

#[tokio::test]
async fn test_rename_field_migrates_node_data() {
    use crate::services::CreateNodeParams;

    let (svc, _tmp) = create_test_service().await;

    // Create a schema type
    let create_result = handle_create_schema(
        &svc,
        json!({
            "name": "DataMigrateTest",
            "fields": [
                { "name": "old_field", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("Schema creation failed");
    let schema_id = create_result["schemaId"]
        .as_str()
        .expect("schemaId missing")
        .to_string();

    // Create a node instance with data in old_field
    let node_params = CreateNodeParams {
        id: None,
        node_type: schema_id.clone(),
        content: "test node".to_string(),
        parent_id: None,
        position: crate::services::InsertPositionOwned::End,
        properties: serde_json::json!({
            &schema_id: { "old_field": "my_value" }
        }),
        lifecycle_status: None,
    };
    let node_id = svc
        .create_node_with_parent(node_params)
        .await
        .expect("create_node_with_parent failed");

    // Rename the field
    handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "rename_fields": [{ "from": "old_field", "to": "new_field" }]
        }),
    )
    .await
    .expect("rename_fields should succeed");

    // Verify the node data was migrated
    let node = svc
        .get_node(&node_id)
        .await
        .expect("get_node failed")
        .expect("node not found");

    let ns_props = node.properties.get(&schema_id);
    assert!(
        ns_props.is_some(),
        "Namespaced properties should exist after rename"
    );
    let ns_props = ns_props.unwrap();
    assert_eq!(
        ns_props.get("new_field").and_then(|v| v.as_str()),
        Some("my_value"),
        "Value should be migrated to new_field"
    );
    assert!(
        ns_props.get("old_field").is_none(),
        "old_field should be removed after rename"
    );
}

// ============================================================================
// Protection-level enforcement: Core/System fields must survive remove_fields
// and rename_fields, and a malformed rename destination must never persist
// ============================================================================

#[tokio::test]
async fn test_update_schema_remove_fields_rejects_core_protected_field() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "remove_fields": ["status"]
        }),
    )
    .await;

    let err = result
        .expect_err("removing a Core-protected field must be rejected")
        .to_string();
    assert!(
        err.contains("status") && err.contains("core"),
        "error should name the field and its protection level: {err}"
    );

    let schema = svc
        .get_schema_node("task")
        .await
        .expect("get_schema_node should succeed")
        .expect("core task schema should exist");
    assert!(
        schema.fields.iter().any(|f| f.name == "status"),
        "status must survive a rejected removal: {:?}",
        schema.fields.iter().map(|f| &f.name).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn test_update_schema_remove_fields_rejects_system_protected_field() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "ai-chat",
            "remove_fields": ["last_active"]
        }),
    )
    .await;

    let err = result
        .expect_err("removing a System-protected field must be rejected")
        .to_string();
    assert!(
        err.contains("last_active") && err.contains("system"),
        "error should name the field and its protection level: {err}"
    );

    let schema = svc
        .get_schema_node("ai-chat")
        .await
        .expect("get_schema_node should succeed")
        .expect("core ai-chat schema should exist");
    assert!(
        schema.fields.iter().any(|f| f.name == "last_active"),
        "System-protected field must survive a rejected removal"
    );
}

/// The positive-path counterpart to the two tests above: the guard is
/// field-level, not schema-level — a User-protected field must remain
/// removable even on a schema NodeSpace ships.
#[tokio::test]
async fn test_update_schema_remove_fields_allows_user_protected_field_on_core_schema() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "remove_fields": ["priority"],
            // Removing a field is destructive, and a core Play triggers on
            // `task` (ADR-079), so the impact guard asks for confirmation.
            // That guard is not what this test is about — it asserts the
            // *field-protection* rule, so confirm and let it through.
            "force": true
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "removing a User-protected field, even on a core schema, must still succeed: {:?}",
        result
    );

    let schema = svc
        .get_schema_node("task")
        .await
        .expect("get_schema_node should succeed")
        .expect("core task schema should exist");
    assert!(
        !schema.fields.iter().any(|f| f.name == "priority"),
        "priority should have been removed"
    );
}

/// A batch mixing an allowed removal with a forbidden one must reject the
/// whole call rather than applying the allowed half before hitting the
/// protected one — the same all-or-nothing guarantee `update_schema` already
/// gives the protection and play-impact checks.
#[tokio::test]
async fn test_update_schema_remove_fields_rejects_whole_batch_when_one_field_is_protected() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "remove_fields": ["priority", "status"]
        }),
    )
    .await;

    assert!(
        result.is_err(),
        "a batch containing a protected field must be rejected entirely"
    );

    let schema = svc
        .get_schema_node("task")
        .await
        .expect("get_schema_node should succeed")
        .expect("core task schema should exist");
    let field_names: Vec<&str> = schema.fields.iter().map(|f| f.name.as_str()).collect();
    assert!(
        field_names.contains(&"priority"),
        "priority must survive — the batch must not partially apply: {field_names:?}"
    );
    assert!(
        field_names.contains(&"status"),
        "status must survive: {field_names:?}"
    );
}

#[tokio::test]
async fn test_update_schema_rename_fields_rejects_core_protected_field_and_preserves_node_data() {
    use crate::services::CreateNodeParams;

    let (svc, _tmp) = create_test_service().await;

    // A real task instance with a real status value — a bypassed check would
    // migrate this exact value to the rejected destination key.
    let node_params = CreateNodeParams {
        id: None,
        node_type: "task".to_string(),
        content: "test task".to_string(),
        parent_id: None,
        position: crate::services::InsertPositionOwned::End,
        properties: serde_json::json!({
            "task": { "status": "open" }
        }),
        lifecycle_status: None,
    };
    let node_id = svc
        .create_node_with_parent(node_params)
        .await
        .expect("create_node_with_parent failed");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "rename_fields": [{ "from": "status", "to": "state" }]
        }),
    )
    .await;

    let err = result
        .expect_err("renaming a Core-protected field must be rejected")
        .to_string();
    assert!(
        err.contains("status") && err.contains("core"),
        "error should name the field and its protection level: {err}"
    );

    // Schema definition unchanged.
    let schema = svc
        .get_schema_node("task")
        .await
        .expect("get_schema_node should succeed")
        .expect("core task schema should exist");
    assert!(
        schema.fields.iter().any(|f| f.name == "status"),
        "status must survive a rejected rename"
    );
    assert!(
        !schema.fields.iter().any(|f| f.name == "state"),
        "the rejected destination name must not appear in the schema"
    );

    // Node data untouched — the migration must never have run.
    let node = svc
        .get_node(&node_id)
        .await
        .expect("get_node failed")
        .expect("node not found");
    let task_props = TaskProps::of(&node);
    assert!(
        task_props.exists(),
        "task-namespaced properties should exist"
    );
    assert_eq!(
        task_props.status(),
        Some("open"),
        "status value must be untouched by a rejected rename"
    );
    assert!(
        !task_props.has_field("state"),
        "no data should have been migrated to the rejected destination key"
    );
}

/// A display-only relabel (`from == to` with `friendlyName` set) is still a
/// modification of a protected field's definition and must be rejected the
/// same way an identity rename is.
#[tokio::test]
async fn test_update_schema_rename_fields_rejects_friendly_name_only_relabel_of_core_field() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "rename_fields": [{ "from": "status", "to": "status", "friendlyName": "State" }]
        }),
    )
    .await;

    let err = result
        .expect_err("relabeling a Core-protected field must be rejected")
        .to_string();
    assert!(
        err.contains("status") && err.contains("core"),
        "error should name the field and its protection level: {err}"
    );

    let schema = svc
        .get_schema_node("task")
        .await
        .expect("get_schema_node should succeed")
        .expect("core task schema should exist");
    let status_field = schema
        .fields
        .iter()
        .find(|f| f.name == "status")
        .expect("status field should still exist");
    assert_eq!(
        status_field.friendly_name, "Status",
        "friendly_name must be unchanged by a rejected relabel"
    );
}

/// A malformed destination name must be rejected before the rename is
/// applied, with the destination-specific message, rather than surfacing from
/// the final field-list validation.
#[tokio::test]
async fn test_update_schema_rename_fields_validates_destination_grammar_before_persisting() {
    use crate::services::CreateNodeParams;

    let (svc, _tmp) = create_test_service().await;

    handle_create_schema(
        &svc,
        json!({
            "name": "Venue",
            "fields": [
                { "name": "capacity", "type": "number", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("create_schema should succeed");

    // A real venue instance, so a bypassed check would be visible in node
    // data too, not just the schema definition.
    let node_params = CreateNodeParams {
        id: None,
        node_type: "venue".to_string(),
        content: "test venue".to_string(),
        parent_id: None,
        position: crate::services::InsertPositionOwned::End,
        properties: serde_json::json!({ "venue": { "capacity": 100 } }),
        lifecycle_status: None,
    };
    let node_id = svc
        .create_node_with_parent(node_params)
        .await
        .expect("create_node_with_parent failed");

    // A space is not valid field-name grammar — this is the exact kind of
    // malformed destination a caller can send.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "venue",
            "rename_fields": [{ "from": "capacity", "to": "max capacity" }]
        }),
    )
    .await;

    let err = result
        .expect_err("a malformed destination name must be rejected")
        .to_string();
    assert!(
        err.contains("max capacity"),
        "error should name the bad destination: {err}"
    );

    // The schema must not have been rewritten with the bad name.
    let schema = svc
        .get_schema_node("venue")
        .await
        .expect("get_schema_node should succeed")
        .expect("venue schema should exist");
    let field_names: Vec<&str> = schema.fields.iter().map(|f| f.name.as_str()).collect();
    assert!(
        field_names.contains(&"capacity"),
        "capacity must survive a rejected rename: {field_names:?}"
    );
    assert!(
        !field_names.iter().any(|n| n.contains("max capacity")),
        "the malformed destination name must never reach the schema: {field_names:?}"
    );

    // Node data must not have been migrated to the bad key either.
    let node = svc
        .get_node(&node_id)
        .await
        .expect("get_node failed")
        .expect("node not found");
    let props = node
        .properties
        .get("venue")
        .expect("venue-namespaced properties should exist");
    assert_eq!(
        props.get("capacity").and_then(|v| v.as_i64()),
        Some(100),
        "capacity value must be untouched by a rejected rename"
    );
    assert!(
        props.get("max capacity").is_none(),
        "no data should have been migrated to the rejected destination key"
    );

    // A subsequent, valid update on the same schema must still succeed —
    // proving the schema was never left wedged on the rejected name.
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "venue",
            "add_fields": [
                { "name": "address", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("a schema untouched by the rejected rename should accept a further update");
}

#[tokio::test]
async fn test_rename_field_friendly_name_only_updates_label_without_migrating_data() {
    use crate::services::CreateNodeParams;

    let (svc, _tmp) = create_test_service().await;

    let create_result = handle_create_schema(
        &svc,
        json!({
            "name": "DisplayRenameTest",
            "fields": [
                { "name": "priority", "type": "text", "protection": "user", "indexed": false, "friendlyName": "Priority" }
            ]
        }),
    )
    .await
    .expect("Schema creation failed");
    let schema_id = create_result["schemaId"]
        .as_str()
        .expect("schemaId missing")
        .to_string();

    let node_params = CreateNodeParams {
        id: None,
        node_type: schema_id.clone(),
        content: "test node".to_string(),
        parent_id: None,
        position: crate::services::InsertPositionOwned::End,
        properties: serde_json::json!({
            &schema_id: { "priority": "high" }
        }),
        lifecycle_status: None,
    };
    let node_id = svc
        .create_node_with_parent(node_params)
        .await
        .expect("create_node_with_parent failed");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "rename_fields": [{ "from": "priority", "to": "priority", "friendlyName": "Urgency Level" }]
        }),
    )
    .await;
    assert!(
        result.is_ok(),
        "display-only rename should succeed: {:?}",
        result
    );
    assert_eq!(result.unwrap()["fieldsRenamed"], serde_json::json!(1));

    // The schema definition's label changed, but the storage key did not.
    let schema = svc
        .get_schema_node(&schema_id)
        .await
        .expect("get_schema_node failed")
        .expect("schema not found");
    let field = schema
        .get_field("priority")
        .expect("field 'priority' (the name) must still exist — only the label changed");
    assert_eq!(field.friendly_name, "Urgency Level");
    assert_eq!(field.name, "priority", "name must be unchanged");

    // No node property data was touched.
    let node = svc
        .get_node(&node_id)
        .await
        .expect("get_node failed")
        .expect("node not found");
    let ns_props = node
        .properties
        .get(&schema_id)
        .expect("namespaced properties should still exist");
    assert_eq!(
        ns_props.get("priority").and_then(|v| v.as_str()),
        Some("high"),
        "node property data must be completely untouched by a display-only rename"
    );
}

/// `SchemaField::friendly_name` is documented as always populated in
/// storage, with every reader assuming so unconditionally. An explicit
/// empty-string `friendlyName` on a display-only rename must never persist
/// blank — it must fall back to the same derived label
/// `apply_friendly_name_defaults` would produce for an omitted value on
/// create/`add_fields`, not skip validation just because it arrived through
/// a different code path.
#[tokio::test]
async fn test_rename_field_friendly_name_empty_string_derives_a_label_instead_of_persisting_blank()
{
    let (svc, _tmp) = create_test_service().await;

    let create_result = handle_create_schema(
        &svc,
        json!({
            "name": "BlankLabelTest",
            "fields": [
                { "name": "due_date", "type": "date", "protection": "user", "indexed": false, "friendlyName": "Original Label" }
            ]
        }),
    )
    .await
    .expect("Schema creation failed");
    let schema_id = create_result["schemaId"]
        .as_str()
        .expect("schemaId missing");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "rename_fields": [{ "from": "due_date", "to": "due_date", "friendlyName": "" }]
        }),
    )
    .await;
    assert!(
        result.is_ok(),
        "an empty-string friendlyName must not be rejected outright — it derives a label \
         instead: {:?}",
        result
    );

    let schema = svc
        .get_schema_node(schema_id)
        .await
        .expect("get_schema_node failed")
        .expect("schema not found");
    let field = schema.get_field("due_date").expect("field must exist");
    assert!(
        !field.friendly_name.trim().is_empty(),
        "friendly_name must never be persisted blank"
    );
    assert_eq!(
        field.friendly_name, "Due date",
        "an empty-string friendlyName derives the same label an omitted one would"
    );
}

/// Same guard, exercised with a whitespace-only value — `"   "` is not
/// caught by `Option::is_none()` any more than `""` is, and both must be
/// treated identically (derive, don't persist).
#[tokio::test]
async fn test_rename_field_friendly_name_whitespace_only_derives_a_label_instead_of_persisting_blank(
) {
    let (svc, _tmp) = create_test_service().await;

    let create_result = handle_create_schema(
        &svc,
        json!({
            "name": "WhitespaceLabelTest",
            "fields": [
                { "name": "due_date", "type": "date", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("Schema creation failed");
    let schema_id = create_result["schemaId"]
        .as_str()
        .expect("schemaId missing");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "rename_fields": [{ "from": "due_date", "to": "due_date", "friendlyName": "   " }]
        }),
    )
    .await;
    assert!(result.is_ok(), "got: {:?}", result);

    let schema = svc
        .get_schema_node(schema_id)
        .await
        .expect("get_schema_node failed")
        .expect("schema not found");
    let field = schema.get_field("due_date").expect("field must exist");
    assert!(
        !field.friendly_name.trim().is_empty(),
        "friendly_name must never be persisted as whitespace-only"
    );
}

/// A derived label from an empty-string relabel must still disambiguate
/// against a sibling field's existing label, exactly like
/// `apply_friendly_name_defaults` does for an omitted value on create.
#[tokio::test]
async fn test_rename_field_friendly_name_empty_string_disambiguates_against_a_sibling_field() {
    let (svc, _tmp) = create_test_service().await;

    // "due_date" derives to "Due date"; pre-seed a second field that already
    // holds that exact label so the fallback must disambiguate, not collide.
    let create_result = handle_create_schema(
        &svc,
        json!({
            "name": "CollidingLabelTest",
            "fields": [
                { "name": "due_date", "type": "date", "protection": "user", "indexed": false, "friendlyName": "Something Else" },
                { "name": "dueDate", "type": "date", "protection": "user", "indexed": false, "friendlyName": "Due date" }
            ]
        }),
    )
    .await
    .expect("Schema creation failed");
    let schema_id = create_result["schemaId"]
        .as_str()
        .expect("schemaId missing");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "rename_fields": [{ "from": "due_date", "to": "due_date", "friendlyName": "" }]
        }),
    )
    .await;
    assert!(result.is_ok(), "got: {:?}", result);

    let schema = svc
        .get_schema_node(schema_id)
        .await
        .expect("get_schema_node failed")
        .expect("schema not found");
    let field = schema.get_field("due_date").expect("field must exist");
    assert_ne!(
        field.friendly_name, "Due date",
        "the derived label collides with the sibling field's label and must be disambiguated"
    );
    assert!(
        field.friendly_name.starts_with("Due date"),
        "expected a disambiguated form of the derived label, got: {:?}",
        field.friendly_name
    );
}

#[tokio::test]
async fn test_rename_field_from_equals_to_with_no_friendly_name_is_rejected() {
    let (svc, _tmp) = create_test_service().await;

    let create_result = handle_create_schema(
        &svc,
        json!({
            "name": "NoOpRenameTest",
            "fields": [
                { "name": "status", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("Schema creation failed");
    let schema_id = create_result["schemaId"]
        .as_str()
        .expect("schemaId missing");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "rename_fields": [{ "from": "status", "to": "status" }]
        }),
    )
    .await;

    assert!(
        result.is_err(),
        "from == to with no friendly_name changes nothing and must be rejected"
    );
}

#[tokio::test]
async fn test_rename_field_friendly_name_only_field_not_found_returns_error() {
    let (svc, _tmp) = create_test_service().await;

    let create_result = handle_create_schema(
        &svc,
        json!({
            "name": "DisplayRenameMissingFieldTest",
            "fields": [
                { "name": "existing", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("Schema creation failed");
    let schema_id = create_result["schemaId"]
        .as_str()
        .expect("schemaId missing");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "rename_fields": [{ "from": "does_not_exist", "to": "does_not_exist", "friendlyName": "Label" }]
        }),
    )
    .await;

    assert!(
        result.is_err(),
        "a display-only rename of a nonexistent field must fail"
    );
}

#[tokio::test]
async fn test_rename_field_combined_identity_and_friendly_name_rename() {
    use crate::services::CreateNodeParams;

    let (svc, _tmp) = create_test_service().await;

    let create_result = handle_create_schema(
        &svc,
        json!({
            "name": "CombinedRenameTest",
            "fields": [
                { "name": "old_name", "type": "text", "protection": "user", "indexed": false, "friendlyName": "Old Name" }
            ]
        }),
    )
    .await
    .expect("Schema creation failed");
    let schema_id = create_result["schemaId"]
        .as_str()
        .expect("schemaId missing")
        .to_string();

    // A real node instance, so the combined path's data-migration half (not
    // just the schema-definition half) is actually exercised.
    let node_params = CreateNodeParams {
        id: None,
        node_type: schema_id.clone(),
        content: "test node".to_string(),
        parent_id: None,
        position: crate::services::InsertPositionOwned::End,
        properties: serde_json::json!({
            &schema_id: { "old_name": "my_value" }
        }),
        lifecycle_status: None,
    };
    let node_id = svc
        .create_node_with_parent(node_params)
        .await
        .expect("create_node_with_parent failed");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "rename_fields": [{ "from": "old_name", "to": "new_name", "friendlyName": "Brand New Label" }]
        }),
    )
    .await;
    assert!(
        result.is_ok(),
        "a combined identity + display rename should succeed in one entry: {:?}",
        result
    );

    let schema = svc
        .get_schema_node(&schema_id)
        .await
        .expect("get_schema_node failed")
        .expect("schema not found");
    let field = schema
        .get_field("new_name")
        .expect("field must exist under its new name");
    assert_eq!(field.friendly_name, "Brand New Label");
    assert!(
        schema.get_field("old_name").is_none(),
        "old_name must no longer exist"
    );

    // The identity-rename half of the combined path must migrate node data
    // exactly like a plain rename does — the friendly_name update riding
    // along in the same entry must not short-circuit it.
    let node = svc
        .get_node(&node_id)
        .await
        .expect("get_node failed")
        .expect("node not found");
    let ns_props = node
        .properties
        .get(&schema_id)
        .expect("namespaced properties should exist after the combined rename");
    assert_eq!(
        ns_props.get("new_name").and_then(|v| v.as_str()),
        Some("my_value"),
        "node data must be migrated to the new key by the combined rename+relabel path"
    );
    assert!(
        ns_props.get("old_name").is_none(),
        "old_name must be removed from node properties after the combined rename"
    );
}

// ============================================================================
// Description subtree tests
// ============================================================================

#[tokio::test]
async fn test_create_schema_stores_description_as_child_subtree() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "description": "Tracks money owed by clients for goods or services rendered.",
            "fields": []
        }),
    )
    .await
    .expect("create_schema should succeed");

    let schema_id = result["schemaId"].as_str().expect("schemaId missing");
    assert_eq!(schema_id, "invoice");

    // Description must NOT be stored in properties
    let node = svc
        .get_node(schema_id)
        .await
        .expect("get_node failed")
        .expect("schema node not found");
    assert!(
        node.properties.get("description").is_none(),
        "description should not be in properties (it is stored as child text nodes)"
    );

    // Description must be stored as child text node(s)
    let children = svc
        .get_children(schema_id)
        .await
        .expect("get_children failed");
    assert!(
        !children.is_empty(),
        "Schema should have child description nodes"
    );

    // The child content should contain the description text
    let combined: String = children
        .iter()
        .map(|c| c.content.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        combined.contains("money owed") || combined.contains("clients"),
        "Description text should appear in children: {:?}",
        combined
    );
}

#[tokio::test]
async fn test_create_schema_description_not_in_properties() {
    let (svc, _tmp) = create_test_service().await;

    handle_create_schema(
        &svc,
        json!({
            "name": "Campaign",
            "description": "Organizes outreach into phases and channels.",
            "fields": []
        }),
    )
    .await
    .expect("create_schema should succeed");

    let node = svc
        .get_node("campaign")
        .await
        .expect("get_node failed")
        .expect("schema node not found");

    // properties.description must be absent
    assert!(
        node.properties.get("description").is_none(),
        "description must not be written to properties"
    );
}

#[tokio::test]
async fn test_update_schema_replaces_description_subtree() {
    let (svc, _tmp) = create_test_service().await;

    handle_create_schema(
        &svc,
        json!({
            "name": "Contact",
            "description": "Original description.",
            "fields": []
        }),
    )
    .await
    .expect("create_schema should succeed");

    let initial_children = svc
        .get_children("contact")
        .await
        .expect("get_children failed");
    assert!(
        !initial_children.is_empty(),
        "Schema should have initial description children"
    );
    let initial_ids: std::collections::HashSet<String> =
        initial_children.iter().map(|c| c.id.clone()).collect();

    // Update description
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "contact",
            "description": "Updated description with new content."
        }),
    )
    .await
    .expect("update_schema should succeed");

    let updated_children = svc
        .get_children("contact")
        .await
        .expect("get_children failed");
    assert!(
        !updated_children.is_empty(),
        "Schema should still have description children after update"
    );

    // None of the original child IDs should survive — replace_description_subtree must
    // delete the full old subtree before creating a new one.
    for child in &updated_children {
        assert!(
            !initial_ids.contains(&child.id),
            "Stale child node {:?} should have been deleted by replace_description_subtree",
            child.id
        );
    }

    // The combined text should reflect the new description
    let combined: String = updated_children
        .iter()
        .map(|c| c.content.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        combined.contains("Updated description") || combined.contains("new content"),
        "Updated description should appear in children: {:?}",
        combined
    );
}

#[tokio::test]
async fn test_schema_get_aggregated_content_returns_description_text() {
    use crate::behaviors::{NodeBehavior, SchemaNodeBehavior};

    let (svc, _tmp) = create_test_service().await;

    handle_create_schema(
        &svc,
        json!({
            "name": "Billing",
            "description": "Tracks invoices and payment records for clients.",
            "fields": []
        }),
    )
    .await
    .expect("create_schema should succeed");

    let schema_node = svc
        .get_node("billing")
        .await
        .expect("get_node failed")
        .expect("schema node not found");

    let behavior = SchemaNodeBehavior;
    let aggregated = behavior.get_aggregated_content(&schema_node, &*svc).await;

    assert!(
        aggregated.is_some(),
        "get_aggregated_content should return Some when description subtree exists"
    );
    let text = aggregated.unwrap();
    assert!(
        text.contains("invoices") || text.contains("payment"),
        "Aggregated content should include description text for semantic search: {:?}",
        text
    );
}

// ============================================================================
// Malformed `fields` entries — error must LOCATE the bad entry
// ============================================================================
//
// An LLM is the primary caller of create_schema, and it repairs a rejected call
// from the error text alone. Serde's whole-payload error names only the absent
// key ("missing field `type`") with no position, so the model cannot tell which
// array element to fix; observed behaviour is that it mutates an element that
// was already correct and degrades the arguments on every retry. These tests
// pin the properties that make the error repairable: which entry, what is
// missing, and an instruction not to disturb the rest.

#[tokio::test]
async fn test_create_schema_missing_field_type_names_the_offending_entry() {
    let (svc, _tmp) = create_test_service().await;

    // Second entry lacks "type" — the exact shape observed in the agent logs.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Project",
            "fields": [
                { "name": "project_name", "type": "text", "required": true },
                { "name": "status", "required": true }
            ]
        }),
    )
    .await;

    let err = result.expect_err("field missing 'type' must be rejected");
    let msg = err.to_string();

    assert!(
        msg.contains("fields[1]"),
        "error must identify WHICH entry is malformed, not just the absent key: {msg}"
    );
    assert!(
        msg.contains("status"),
        "error should name the offending entry so the caller can match it: {msg}"
    );
    assert!(
        msg.contains("\"type\""),
        "error must say which key is missing: {msg}"
    );
    assert!(
        !msg.contains("fields[0]"),
        "the well-formed entry must not be implicated — blaming it is what drives \
         the caller to corrupt a correct field on retry: {msg}"
    );
}

#[tokio::test]
async fn test_create_schema_malformed_fields_error_preserves_correct_entries() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Project",
            "fields": [
                { "name": "project_name", "type": "text" },
                { "type": "text" }
            ]
        }),
    )
    .await;

    let msg = result
        .expect_err("field missing 'name' must be rejected")
        .to_string();

    // Without this instruction the observed failure mode is a retry that drops
    // `name` from the entry that already had one.
    assert!(
        msg.contains("leave every other field exactly as it was"),
        "error must tell the caller to correct only the listed entries: {msg}"
    );
    assert!(
        msg.contains("fields[1]"),
        "error must locate the entry missing 'name': {msg}"
    );
}

#[tokio::test]
async fn test_create_schema_reports_every_malformed_entry_at_once() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Project",
            "fields": [
                { "name": "a" },
                { "name": "b", "type": "text" },
                { "type": "number" }
            ]
        }),
    )
    .await;

    let msg = result
        .expect_err("malformed entries must be rejected")
        .to_string();

    // Reporting one problem per round-trip would take as many retries as there
    // are bad entries, and each retry is an opportunity to corrupt a good one.
    assert!(
        msg.contains("fields[0]") && msg.contains("fields[2]"),
        "every malformed entry must be reported in a single error: {msg}"
    );
    assert!(
        !msg.contains("fields[1]"),
        "the valid entry must not be reported: {msg}"
    );
}

#[tokio::test]
async fn test_create_schema_rejects_blank_field_name_not_just_absent_key() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Project",
            "fields": [{ "name": "   ", "type": "text" }]
        }),
    )
    .await;

    let msg = result
        .expect_err("a whitespace-only field name is not a usable name")
        .to_string();
    assert!(
        msg.contains("fields[0]") && msg.contains("\"name\""),
        "blank name must be reported like an absent one: {msg}"
    );
}

#[tokio::test]
async fn test_create_schema_reports_non_object_field_entry() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Project",
            "fields": ["status"]
        }),
    )
    .await;

    let msg = result
        .expect_err("a bare string is not a field definition")
        .to_string();
    assert!(
        msg.contains("fields[0]") && msg.contains("not an object"),
        "error must explain that the entry is the wrong shape entirely: {msg}"
    );
}

#[tokio::test]
async fn test_create_schema_snake_case_core_values_rejected() {
    let (svc, _tmp) = create_test_service().await;

    // The tool schema declares "coreValues" (camelCase). A caller that sends
    // the snake_case Rust field name instead must be rejected with an error
    // naming the unknown key, not silently produce an enum with no values.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "fields": [
                {
                    "name": "status",
                    "type": "enum",
                    "core_values": [
                        { "value": "pending", "label": "Pending" },
                        { "value": "paid", "label": "Paid" }
                    ]
                }
            ]
        }),
    )
    .await;

    let msg = result
        .expect_err("core_values is not a recognized key on a schema field")
        .to_string();
    assert!(
        msg.contains("core_values"),
        "error must name the unknown field so the caller can correct it: {msg}"
    );
}

#[tokio::test]
async fn test_create_schema_enum_field_with_core_values_succeeds() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "fields": [
                {
                    "name": "status",
                    "type": "enum",
                    "coreValues": [
                        { "value": "pending", "label": "Pending" },
                        { "value": "paid", "label": "Paid" }
                    ]
                }
            ]
        }),
    )
    .await;

    let val = result.expect("enum field with coreValues should succeed end to end");
    assert_eq!(val["schemaId"], "invoice");
    let fields = val["fields"].as_array().expect("fields array");
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0]["name"], "status");
    let core_values = fields[0]["coreValues"]
        .as_array()
        .expect("coreValues array");
    assert_eq!(core_values.len(), 2);
    assert_eq!(core_values[0]["value"], "pending");
}

#[tokio::test]
async fn test_create_schema_with_well_formed_fields_is_unaffected() {
    let (svc, _tmp) = create_test_service().await;

    // The locating pass must only ever turn an error into a better error — it
    // must not reject a payload that previously succeeded.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Equipment",
            "fields": [
                { "name": "replacement_cost", "type": "number" },
                { "name": "checked_out_on", "type": "date" }
            ]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "well-formed fields must still create the schema: {:?}",
        result
    );
}

/// A payload with no `fields` array at all must be rejected by the missing-fields
/// check with an actionable error — not intercepted by `describe_malformed_fields`'s
/// entry-locating pass (which only fires when `fields` is present and malformed),
/// and not silently accepted as an empty-fields schema (ADR-063: `description`
/// is no longer parsed into fields).
#[tokio::test]
async fn test_create_schema_without_fields_key_is_rejected() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Venue",
            "description": "contact email and capacity number"
        }),
    )
    .await;

    let msg = result
        .expect_err("create_schema with no 'fields' key must be rejected")
        .to_string();
    assert!(
        msg.contains("fields"),
        "error must name the missing 'fields' parameter: {msg}"
    );
}

#[tokio::test]
async fn test_update_schema_locates_malformed_add_fields_entry() {
    let (svc, _tmp) = create_test_service().await;

    handle_create_schema(
        &svc,
        json!({
            "name": "Album",
            "fields": [{ "name": "artist", "type": "text" }]
        }),
    )
    .await
    .expect("setup create_schema failed");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "album",
            "add_fields": [{ "name": "released" }]
        }),
    )
    .await;

    let msg = result
        .expect_err("add_fields entry missing 'type' must be rejected")
        .to_string();
    assert!(
        msg.contains("add_fields[0]"),
        "update_schema must locate the bad entry using its own key name: {msg}"
    );
    assert!(
        msg.contains("released"),
        "error should name the offending entry: {msg}"
    );
}

// ============================================================================
// Missing top-level `name` — the grammar cannot enforce it, so the error must
// ============================================================================
//
// Tool-call arguments are NOT constrained to the tool's JSON schema on this
// stack. llama.cpp emits `tool-create-schema ::= ("create_schema") gemma4-dict`
// where `gemma4-dict` is any well-formed JSON object, so `required: ["name",
// "fields"]` is never enforced during sampling. Upstream states this outright:
// "Gemma 4 only forces the structure, not the arguments", because
// `json-schema-to-grammar.cpp` "only produces rules for JSON and not Gemma's fc
// notation" (ggml-org/llama.cpp discussion 21839).
//
// Measured on the locked model: 17 of 17 failing create_schema calls in one run
// began `{"fields":[…]}` — complete, correct fields array, no top-level `name`.
// Serde's message for that is a bare "missing field `name`", and the model
// re-sent the identical payload until the duplicate-call guard broke the loop.

#[tokio::test]
async fn test_create_schema_missing_name_says_what_to_add_and_where() {
    let (svc, _tmp) = create_test_service().await;

    // The exact payload shape observed live, fields and all.
    let result = handle_create_schema(
        &svc,
        json!({
            "fields": [
                {
                    "coreValues": [
                        { "label": "Drafting", "value": "drafting" },
                        { "label": "Signed Off", "value": "signed_off" }
                    ],
                    "friendlyName": "Status",
                    "name": "status",
                    "type": "enum"
                },
                { "name": "estimated_days", "type": "number", "unique": false }
            ]
        }),
    )
    .await;

    let err = result.expect_err("a payload with no top-level name must be rejected");
    let msg = err.to_string();

    assert!(
        msg.contains("\"name\""),
        "error must name the missing key: {msg}"
    );
    assert!(
        msg.to_lowercase().contains("top-level"),
        "error must say WHERE the key goes — the model's failure mode is putting it \
         in the fields array instead: {msg}"
    );
    assert!(
        msg.contains("Ticket"),
        "error should carry a worked example of the value's shape: {msg}"
    );
    // The whole point: the model must learn its fields survived, so it extends
    // the call rather than rewriting it.
    assert!(
        msg.contains("status") && msg.contains("estimated_days"),
        "error must reflect back the fields that were accepted, so the caller adds \
         one key instead of rebuilding the payload: {msg}"
    );
    assert!(
        !msg.contains("missing field `name`"),
        "the bare serde message is what the model demonstrably cannot act on; it \
         must be replaced, not appended to: {msg}"
    );
}

#[tokio::test]
async fn test_create_schema_empty_name_is_rejected_like_a_missing_one() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({ "name": "   ", "fields": [{ "name": "amount", "type": "number" }] }),
    )
    .await;

    let msg = result
        .expect_err("a blank name must be rejected")
        .to_string();
    assert!(
        msg.contains("\"name\""),
        "a whitespace-only name must get the same actionable message as an absent \
         one, not a different downstream error: {msg}"
    );
}

/// Malformed entries are reported BEFORE the missing top-level key: those are
/// what the caller must rebuild, whereas a missing `name` is a one-key addition
/// to an otherwise-correct call. Reporting them together would ask for both at
/// once, which is what drives a full rewrite.
#[tokio::test]
async fn test_create_schema_reports_field_problems_before_missing_name() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(&svc, json!({ "fields": [{ "name": "status" }] })).await;

    let msg = result.expect_err("both problems present").to_string();
    assert!(
        msg.contains("fields[0]"),
        "the field-level problem must be reported first: {msg}"
    );
}

/// A well-formed call is untouched — this check only ever converts one error
/// into a better one, never rejects something that would have succeeded.
#[tokio::test]
async fn test_create_schema_with_name_still_succeeds() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Feature Write-up",
            "fields": [{ "name": "estimated_days", "type": "number" }]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "a complete call must be unaffected: {result:?}"
    );
}

// ============================================================================
// An informationless field entry must not fail an otherwise-correct call
// ============================================================================
//
// Observed live: on the retry that had just CORRECTLY repaired a missing
// top-level `name`, the model appended `{"description":null,"name":null}` to a
// fields array whose other two entries were complete. The call was rejected for
// that entry; the next attempt added a stray `field_values` key; the one after
// abandoned create_schema and called create_node against a type that had never
// been created. One entry carrying no information cost the whole chain.

#[tokio::test]
async fn test_create_schema_ignores_an_all_null_field_entry() {
    let (svc, _tmp) = create_test_service().await;

    // The exact payload observed live, including the null entry.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Feature Write-up",
            "fields": [
                {
                    "coreValues": [
                        { "label": "Drafting", "value": "drafting" },
                        { "label": "Signed Off", "value": "signed_off" }
                    ],
                    "friendlyName": "Status",
                    "name": "status",
                    "type": "enum"
                },
                { "name": "estimated_days", "type": "number" },
                { "description": null, "name": null }
            ]
        }),
    )
    .await;

    let value = result.expect("an all-null entry must not fail the call");
    let fields = value["fields"]
        .as_array()
        .expect("fields array in the response");
    assert_eq!(
        fields.len(),
        2,
        "the informationless entry must be dropped, not stored: {fields:?}"
    );
}

#[tokio::test]
async fn test_create_schema_ignores_an_empty_field_entry() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Venue",
            "fields": [{ "name": "capacity", "type": "number" }, {}]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "an empty object declares nothing and must be dropped like an all-null \
         entry: {result:?}"
    );
}

/// The narrowness is the point: an entry with a real name but no type is a
/// genuine mistake the caller must see. Dropping it would silently discard a
/// field the user asked for.
#[tokio::test]
async fn test_create_schema_still_reports_a_named_entry_missing_its_type() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Venue",
            "fields": [{ "name": "capacity", "type": "number" }, { "name": "city" }]
        }),
    )
    .await;

    let msg = result
        .expect_err("a named entry with no type is a real error")
        .to_string();
    assert!(
        msg.contains("city"),
        "the offending entry must still be named: {msg}"
    );
}

/// Dropping an informationless entry must not renumber the entries that remain.
/// The whole value of the per-entry check is telling the caller WHICH element to
/// fix; a position that points at an element the caller got right sends it to
/// rewrite working input, which is the degrading-retry loop these errors exist
/// to break.
#[tokio::test]
async fn test_create_schema_reports_the_position_the_caller_actually_sent() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Venue",
            "fields": [
                { "description": null, "name": null },
                { "type": "number" }
            ]
        }),
    )
    .await;

    let msg = result
        .expect_err("the second entry has no name")
        .to_string();
    assert!(
        msg.contains("fields[1]"),
        "the malformed entry was sent at index 1 and must be reported there: {msg}"
    );
    assert!(
        !msg.contains("fields[0]"),
        "index 0 is the entry that gets dropped — reporting it points the caller \
         at something it did not get wrong: {msg}"
    );
}

/// An array of nothing but informationless entries is a caller that never
/// declared a single field. Dropping them all leaves `fields: []`, which
/// `handle_create_schema` reads as a deliberate fieldless (relationship-only)
/// schema and creates one — a silent wrong success where the caller gets no
/// signal to retry and the user gets a type that holds nothing.
#[tokio::test]
async fn test_create_schema_rejects_a_fields_array_of_only_null_entries() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Feature Write-up",
            "fields": [{ "description": null, "name": null }]
        }),
    )
    .await;

    let msg = result
        .expect_err("a fields array declaring nothing must be rejected, not emptied")
        .to_string();
    assert!(
        msg.contains("fields[0]"),
        "the caller must be told which entry declared nothing: {msg}"
    );
}

/// An explicitly empty `fields: []` stays valid — a relationship-only schema is
/// a deliberate choice, and it is only the *collapse* of a non-empty array to
/// empty that has to be caught.
#[tokio::test]
async fn test_create_schema_still_accepts_an_explicitly_empty_fields_array() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(&svc, json!({ "name": "Tag", "fields": [] })).await;

    assert!(
        result.is_ok(),
        "an explicitly empty fields array is a deliberate relationship-only \
         schema: {result:?}"
    );
}

/// A null `name` reaches serde as `invalid type: null, expected a string` —
/// which names neither the key nor what to do — unless it is treated as absent.
/// A model that writes `"name": null` inside a field entry writes it at the top
/// level too.
#[tokio::test]
async fn test_create_schema_null_name_gets_the_actionable_message() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({ "name": null, "fields": [{ "name": "amount", "type": "number" }] }),
    )
    .await;

    let msg = result
        .expect_err("a null name must be rejected")
        .to_string();
    assert!(
        msg.contains("top-level"),
        "a null name must get the same actionable guidance as an absent one: {msg}"
    );
    assert!(
        !msg.contains("invalid type: null"),
        "the bare serde type error is what this check exists to replace: {msg}"
    );
}

/// The same for a name of the wrong type entirely — serde's message for it does
/// not name the key either.
#[tokio::test]
async fn test_create_schema_non_string_name_gets_the_actionable_message() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({ "name": 42, "fields": [{ "name": "amount", "type": "number" }] }),
    )
    .await;

    let msg = result
        .expect_err("a numeric name must be rejected")
        .to_string();
    assert!(
        msg.contains("\"name\"") && msg.contains("top-level"),
        "a wrongly-typed name must be reported by key, with the shape it needs: {msg}"
    );
}

/// A null `name` one level down, inside a field entry that carries other real
/// values, is the same defect: it is not informationless (so it is not dropped)
/// and it is not a string (so it must be reported by position).
#[tokio::test]
async fn test_create_schema_reports_a_null_field_name() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Venue",
            "fields": [{ "name": null, "type": "number" }]
        }),
    )
    .await;

    let msg = result
        .expect_err("a null field name is a real error")
        .to_string();
    assert!(
        msg.contains("fields[0]") && msg.contains("\"name\""),
        "a null field name must be located like an absent one: {msg}"
    );
}

/// `add_fields` is `fields` under another name and takes the same treatment.
/// Leaving it unpatched reproduced, on `update_schema`, the exact failure
/// `create_schema` was fixed for.
#[tokio::test]
async fn test_update_schema_ignores_an_all_null_add_fields_entry() {
    let (svc, _tmp) = create_test_service().await;

    handle_create_schema(
        &svc,
        json!({
            "name": "Venue",
            "fields": [{ "name": "capacity", "type": "number" }]
        }),
    )
    .await
    .expect("seed schema");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "venue",
            "add_fields": [
                { "name": "city", "type": "text" },
                { "description": null, "name": null }
            ]
        }),
    )
    .await;

    let value = result.expect("an informationless entry must not fail the batch");
    assert_eq!(
        value["fieldsAdded"], 1,
        "only the real field is added: {value:?}"
    );
}

// ============================================================================
// title_template resolution is owned by validate_template_tokens
// ============================================================================
//
// There is deliberately no second, pre-deserialization check for this rule.
// A hand-rolled scanner disagreed with the authority on real inputs — it waved
// through "{a} {b" (unclosed) and prescribed a fix for "{} {b}" that still
// failed on the empty placeholder — handing the caller a confident but wrong
// repair instruction, which is worse than a terse correct one.

#[tokio::test]
async fn test_create_schema_title_template_all_placeholders_defined_succeeds() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Equipment",
            "fields": [
                { "name": "equipment", "type": "text" },
                { "name": "status", "type": "text" }
            ],
            "title_template": "{equipment} ({status})"
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "a template whose placeholders all resolve must create: {:?}",
        result
    );
}

#[tokio::test]
async fn test_create_schema_title_template_unclosed_placeholder_rejected() {
    let (svc, _tmp) = create_test_service().await;

    // The case a hand-rolled pre-check silently passed: scanning for '{' and
    // taking the next '}' finds none, skips the token, and reports nothing.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Equipment",
            "fields": [{ "name": "equipment", "type": "text" }],
            "title_template": "{equipment} {status"
        }),
    )
    .await;

    let msg = result
        .expect_err("an unclosed placeholder must be rejected")
        .to_string();
    // Assert the AUTHORITY's exact phrasing, not just the word "unclosed".
    //
    // On this input a pre-check and the authority agree on the OUTCOME — both
    // reject — so an outcome assertion cannot tell which one spoke, and cannot
    // detect a second validator being reintroduced. Pinning the exact wording
    // at least catches a reintroduction that rewords the error, which is the
    // most this input can guarantee. The empty-placeholder test below is the
    // one that genuinely fails on a reintroduced pre-check.
    assert!(
        msg.contains("contains an unclosed '{' placeholder"),
        "the authority's own message must be what reaches the caller: {msg}"
    );
}

#[tokio::test]
async fn test_create_schema_title_template_empty_placeholder_rejected() {
    let (svc, _tmp) = create_test_service().await;

    // This is the ratchet: it fails if a second, hand-rolled title_template
    // validator is ever reintroduced ahead of the authority.
    //
    // `fields` MUST stay empty. A pre-check that scans for placeholders and
    // prescribes the missing ones would report `status` here and return its own
    // message, which does not contain the authority's "empty" wording — so this
    // assertion fails and the reintroduction is caught. Define `status` in
    // `fields` and the placeholder resolves, the pre-check falls silent, the
    // authority runs anyway, and the test passes either way — blind to the
    // very thing it exists to catch.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Equipment",
            "fields": [],
            "title_template": "{} {status}"
        }),
    )
    .await;

    let msg = result
        .expect_err("an empty placeholder must be rejected")
        .to_string();
    assert!(
        msg.contains("contains an empty '{}' placeholder"),
        "the authority must reject on the empty placeholder, and its own message \
         must be what reaches the caller — a different message here means a \
         second validator spoke first: {msg}"
    );
}

#[tokio::test]
async fn test_update_schema_title_template_may_reference_preexisting_fields() {
    let (svc, _tmp) = create_test_service().await;

    handle_create_schema(
        &svc,
        json!({
            "name": "Gear",
            "fields": [{ "name": "label", "type": "text" }]
        }),
    )
    .await
    .expect("setup create_schema failed");

    // update_schema deliberately does NOT get the title_template pre-check: the
    // template may reference fields already on the stored schema, which the
    // payload alone cannot see. Pre-checking here would reject a valid call.
    let result = handle_update_schema(
        &svc,
        json!({ "schema_id": "gear", "title_template": "{label}" }),
    )
    .await;

    assert!(
        result.is_ok(),
        "a template referencing an existing stored field must be accepted: {:?}",
        result
    );
}

// ============================================================================
// create_schema with an explicit empty `fields` array
// ============================================================================

/// An explicit empty array is a deliberate choice (e.g. a relationship-only
/// schema) and must be accepted — only a wholly absent `fields` key is
/// rejected. `description` is stored for semantic discovery only; it is not
/// parsed into fields (ADR-063).
#[tokio::test]
async fn test_create_schema_with_explicit_empty_fields_succeeds() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Venue",
            "description": "contact email and capacity number",
            "fields": []
        }),
    )
    .await;

    let val = result.expect("explicit empty fields array should succeed");
    assert_eq!(val["schemaId"], "venue");
    assert_eq!(
        val["fields"]
            .as_array()
            .expect("fields should be an array")
            .len(),
        0,
        "description must not be parsed into fields"
    );

    // The schema must be readable back from storage, not merely returned.
    let stored = svc
        .get_schema_node("venue")
        .await
        .expect("get_schema_node should succeed");
    assert!(
        stored.is_some(),
        "Schema should be persisted and retrievable"
    );
}

/// The reserved-core-property shadowing warning must fire on explicit `fields`
/// (moved there from the deleted description-inference route, ADR-063) and
/// survive all the way into the response JSON.
#[tokio::test]
async fn test_create_schema_reserved_property_warning_reaches_response() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [{ "name": "status", "type": "text" }]
        }),
    )
    .await
    .expect("create_schema should succeed");

    let warnings = result["warnings"]
        .as_array()
        .expect("warnings should be present in the response when a field collides");
    assert!(
        warnings.iter().any(|w| {
            let w = w.as_str().unwrap_or_default();
            w.contains("status") && w.contains("reserved core property")
        }),
        "Expected a reserved-core-property warning for 'status', got {warnings:?}"
    );

    // The field itself is stored verbatim — the warning does not rewrite it.
    let stored = svc
        .get_schema_node("ticket")
        .await
        .expect("get_schema_node should succeed")
        .expect("schema should be persisted");
    assert!(
        stored.fields.iter().any(|f| f.name == "status"),
        "Field name should be stored as given, not rewritten"
    );
}

/// A field added to a built-in type goes in its `custom_fields`, under its own
/// name (ADR-112 sections 1 and 4): `fields` is the shipped list and is not
/// touched, and no prefix is asked for or accepted.
#[tokio::test]
async fn test_update_schema_core_type_adds_to_custom_fields() {
    let (svc, _tmp) = create_test_service().await;
    let before = svc.get_schema_node("task").await.unwrap().unwrap();

    handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "add_fields": [{ "name": "effort", "type": "number" }]
        }),
    )
    .await
    .expect("adding a field to a core schema should succeed");

    let stored = svc.get_schema_node("task").await.unwrap().unwrap();
    assert_eq!(
        stored
            .custom_fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        ["effort"]
    );
    assert_eq!(
        stored.fields.iter().map(|f| &f.name).collect::<Vec<_>>(),
        before.fields.iter().map(|f| &f.name).collect::<Vec<_>>(),
        "the shipped list must not change"
    );

    let prefixed = handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "add_fields": [{ "name": "team:effort", "type": "number" }]
        }),
    )
    .await
    .expect_err("a name with a prefix is not a field name")
    .to_string();
    assert!(prefixed.contains("team:effort"), "{prefixed}");
}

/// A generic update of the schema node cannot change either list (ADR-112
/// section 4): `update_schema` is the only writer.
#[tokio::test]
async fn test_a_generic_node_update_cannot_change_custom_fields() {
    use crate::models::NodeUpdate;
    let (svc, _tmp) = create_test_service().await;
    let task = svc.get_node("task").await.unwrap().unwrap();
    let mut properties = task.properties.clone();
    properties["customFields"] = json!([{ "name": "effort", "type": "number" }]);
    let err = svc
        .update_node(
            "task",
            task.version,
            NodeUpdate::new().with_properties(properties),
        )
        .await
        .expect_err("a generic update must not declare a field")
        .to_string();
    assert!(
        err.contains("can only be changed with update_schema"),
        "{err}"
    );
    assert!(svc
        .get_schema_node("task")
        .await
        .unwrap()
        .unwrap()
        .custom_fields
        .is_empty());
}

/// Adding, renaming and removing a custom field address `custom_fields`, and
/// a rename moves the stored values (ADR-112, Neutral).
#[tokio::test]
async fn test_update_schema_renames_and_removes_a_custom_field() {
    let (svc, _tmp) = create_test_service().await;
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "add_fields": [{ "name": "effort", "type": "number" }]
        }),
    )
    .await
    .unwrap();
    let node_id = svc
        .create_node(crate::models::Node::new(
            "task".to_string(),
            "A task".to_string(),
            json!({ "effort": 5 }),
        ))
        .await
        .unwrap();

    handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "rename_fields": [{ "from": "effort", "to": "effort_points" }],
            // A rename is destructive and a core Play triggers on `task`
            // (ADR-079), so confirm past the impact guard.
            "force": true
        }),
    )
    .await
    .expect("renaming a custom field should succeed");
    let stored = svc.get_schema_node("task").await.unwrap().unwrap();
    assert_eq!(
        stored
            .custom_fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        ["effort_points"]
    );
    assert!(stored.get_field("effort").is_none());
    // The rename moved the stored value to the new key (ADR-112, Neutral).
    let node = svc.get_node(&node_id).await.unwrap().unwrap();
    assert_eq!(TaskProps::of(&node).field("effort_points"), 5);
    assert!(!TaskProps::of(&node).has_field("effort"));

    handle_update_schema(
        &svc,
        json!({ "schema_id": "task", "remove_fields": ["effort_points"], "force": true }),
    )
    .await
    .expect("removing a custom field should succeed");
    let stored = svc.get_schema_node("task").await.unwrap().unwrap();
    assert!(stored.custom_fields.is_empty());
}

/// A shipped field is not the user's to remove or rename, whatever list a
/// call addresses.
#[tokio::test]
async fn test_update_schema_cannot_remove_a_shipped_field_of_a_core_type() {
    let (svc, _tmp) = create_test_service().await;
    let err = handle_update_schema(
        &svc,
        json!({ "schema_id": "task", "remove_fields": ["status"] }),
    )
    .await
    .expect_err("status is core")
    .to_string();
    assert!(err.contains("status") && err.contains("core"), "{err}");
}

/// A custom field named like a declared field or a relationship in the chain
/// is refused, and so is the declared name that would meet an existing custom
/// field, in both directions (ADR-112 section 5).
#[tokio::test]
async fn test_a_custom_field_name_never_equals_a_declared_name_in_its_chain() {
    let (svc, _tmp) = create_test_service().await;

    // A declared field of the type itself.
    let err = handle_update_schema(
        &svc,
        json!({ "schema_id": "task", "add_fields": [{ "name": "status", "type": "text" }] }),
    )
    .await
    .expect_err("'status' is declared by task")
    .to_string();
    assert!(err.contains("status"), "{err}");

    // A declared field of a type above: `issue` extends `task`.
    let err = handle_update_schema(
        &svc,
        json!({ "schema_id": "issue", "add_fields": [{ "name": "due_date", "type": "text" }] }),
    )
    .await
    .expect_err("'due_date' is declared by task, which issue extends")
    .to_string();
    assert!(err.contains("due_date"), "{err}");

    // A relationship of the chain.
    let err = handle_update_schema(
        &svc,
        json!({ "schema_id": "task", "add_fields": [{ "name": "blocks", "type": "text" }] }),
    )
    .await
    .expect_err("'blocks' is a relationship of task")
    .to_string();
    assert!(err.contains("blocks"), "{err}");

    // A custom field on a type above, then the same name declared below.
    handle_update_schema(
        &svc,
        json!({ "schema_id": "task", "add_fields": [{ "name": "effort", "type": "number" }] }),
    )
    .await
    .unwrap();
    let err = handle_update_schema(
        &svc,
        json!({ "schema_id": "issue", "add_fields": [{ "name": "effort", "type": "number" }] }),
    )
    .await
    .expect_err("'effort' is a custom field of task, which issue extends")
    .to_string();
    assert!(err.contains("effort"), "{err}");

    // A user type extending a built-in one cannot declare it either.
    let err = handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "extends": "task",
            "fields": [{ "name": "effort", "type": "number" }]
        }),
    )
    .await
    .expect_err("'effort' is a custom field of task")
    .to_string();
    assert!(err.contains("effort"), "{err}");

    // And the other direction: a field a subtype declares blocks the same
    // name as a custom field of its base.
    handle_update_schema(
        &svc,
        json!({ "schema_id": "issue", "add_fields": [{ "name": "severity_note", "type": "text" }] }),
    )
    .await
    .unwrap();
    let err = handle_update_schema(
        &svc,
        json!({ "schema_id": "task", "add_fields": [{ "name": "severity_note", "type": "text" }] }),
    )
    .await
    .expect_err("'severity_note' is a custom field of issue, which extends task")
    .to_string();
    assert!(err.contains("severity_note"), "{err}");
}

/// The agent, the UI and the CLI cannot declare a `system` field through
/// `update_schema`, and cannot change or remove one an extension declared
/// (ADR-112 section 12).
#[tokio::test]
async fn test_a_system_custom_field_is_declared_by_extension_code_only() {
    use crate::models::schema::{SchemaFieldType, SchemaProtectionLevel};
    let (svc, _tmp) = create_test_service().await;
    let system = || SchemaField {
        name: "maintained_state".to_string(),
        friendly_name: "Auth status".to_string(),
        field_type: SchemaFieldType::Text,
        protection: SchemaProtectionLevel::System,
        ..Default::default()
    };

    // Refused through the user-facing path, with the call changing nothing.
    let err = handle_update_schema(
        &svc,
        json!({
            "schema_id": "person",
            "add_fields": [{ "name": "maintained_state", "type": "text", "protection": "system" }]
        }),
    )
    .await
    .expect_err("a caller cannot declare a system field")
    .to_string();
    assert!(err.contains("system"), "{err}");
    assert!(svc
        .get_schema_node("person")
        .await
        .unwrap()
        .unwrap()
        .custom_fields
        .is_empty());

    // Declared through the extension path; declaring it again is a no-op.
    declare_system_custom_fields(&svc, "person", vec![system()])
        .await
        .unwrap();
    declare_system_custom_fields(&svc, "person", vec![system()])
        .await
        .unwrap();
    let stored = svc.get_schema_node("person").await.unwrap().unwrap();
    assert_eq!(stored.custom_fields.len(), 1);
    assert_eq!(
        stored.custom_fields[0].protection,
        SchemaProtectionLevel::System
    );

    // Not changeable or removable through the user-facing path.
    for params in [
        json!({ "schema_id": "person", "remove_fields": ["maintained_state"], "force": true }),
        json!({
            "schema_id": "person",
            "rename_fields": [{ "from": "maintained_state", "to": "state" }],
            "force": true
        }),
        json!({
            "schema_id": "person",
            "rename_fields": [{ "from": "maintained_state", "to": "maintained_state", "friendlyName": "X" }],
            "force": true
        }),
    ] {
        let err = handle_update_schema(&svc, params)
            .await
            .expect_err("a system field is not the caller's to change")
            .to_string();
        assert!(
            err.contains("maintained_state") && err.contains("system"),
            "{err}"
        );
    }
    assert_eq!(
        svc.get_schema_node("person")
            .await
            .unwrap()
            .unwrap()
            .custom_fields
            .len(),
        1
    );

    // A name the chain already declares is refused and nothing is declared.
    let clash = SchemaField {
        name: "email".to_string(),
        ..system()
    };
    let err = declare_system_custom_fields(&svc, "person", vec![clash])
        .await
        .expect_err("'email' is a declared field of person")
        .to_string();
    assert!(err.contains("email"), "{err}");
}

/// A user-defined type declares every field in `fields` under its own name: bare names are the
/// convention there, so neither adding nor renaming to one is rejected.
#[tokio::test]
async fn test_update_schema_user_defined_type_allows_bare_names() {
    let (svc, _tmp) = create_test_service().await;

    handle_create_schema(
        &svc,
        json!({
            "name": "Venue",
            "fields": [{ "name": "capacity", "type": "number" }]
        }),
    )
    .await
    .expect("create_schema should succeed");

    handle_update_schema(
        &svc,
        json!({
            "schema_id": "venue",
            "add_fields": [{ "name": "address", "type": "text" }],
            "rename_fields": [{ "from": "capacity", "to": "seats" }]
        }),
    )
    .await
    .expect("bare names on a user-defined type should be accepted");

    let stored = svc
        .get_schema_node("venue")
        .await
        .expect("get_schema_node should succeed")
        .expect("venue schema should exist");
    let names: Vec<&str> = stored.fields.iter().map(|f| f.name.as_str()).collect();
    assert!(
        names.contains(&"seats") && names.contains(&"address"),
        "Expected bare 'seats' and 'address', got {names:?}"
    );
}

// ============================================================================
// Unknown-field rejection (acceptance criterion)
// ============================================================================

/// `update_schema` is `create_schema`'s sibling — same silent-discard risk the
/// `coreValues` incident exposed on `create_schema` — so it must reject an
/// unknown top-level key through the real dispatch path rather than ignore it.
#[tokio::test]
async fn test_update_schema_rejects_unknown_field() {
    let (svc, _tmp) = create_test_service().await;

    handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "fields": [{ "name": "status", "type": "text" }]
        }),
    )
    .await
    .expect("create_schema should succeed");

    let err = handle_update_schema(&svc, json!({ "schema_id": "invoice", "addFields": [] }))
        .await
        .expect_err("update_schema with an unknown key must be rejected, not ignored");

    let msg = err.to_string();
    assert!(
        msg.contains("addFields"),
        "expected error naming unknown field `addFields`, got: {msg}"
    );
}

/// `additional_constraints` no longer exists as a param — the description-
/// inference route it configured was deleted (ADR-063). An unknown top-level
/// key by that name must be rejected the same as any other unknown key.
#[tokio::test]
async fn test_create_schema_rejects_additional_constraints_as_unknown_field() {
    let (svc, _tmp) = create_test_service().await;

    let err = handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "description": "An invoice",
            "fields": [],
            "additional_constraints": {
                "requiredFields": ["status"]
            }
        }),
    )
    .await
    .expect_err("additional_constraints must be rejected as an unknown field, not accepted");

    let msg = err.to_string();
    assert!(
        msg.contains("additional_constraints"),
        "expected error naming unknown field `additional_constraints`, got: {msg}"
    );
}

// ============================================================================
// relationship targetType existence validation
// ============================================================================
//
// TARGET_TYPE_MUST_EXIST (skill_rules.rs) already tells the model this in
// prose; these tests cover the structural backstop added to
// validate_relationship_targets so a relationship pointing at a type
// that doesn't exist fails loudly instead of persisting a dangling reference.

#[tokio::test]
async fn test_create_schema_rejects_relationship_to_nonexistent_target_type() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "fields": [
                { "name": "amount", "type": "number", "protection": "user", "indexed": false }
            ],
            "relationships": [
                { "name": "billed_to", "targetType": "customer", "direction": "out", "cardinality": "one", "reverseName": "invoices", "reverseCardinality": "many" }
            ]
        }),
    )
    .await;

    let err = result.expect_err(
        "a relationship targeting a type that doesn't exist yet must be rejected, not persisted",
    );
    let msg = err.to_string();
    assert!(
        msg.contains("customer"),
        "error should name the missing target type: {msg}"
    );
}

/// No node may reference an AI chat (ADR-061 §8), so no declared relationship
/// may target one — a provenance-style link back to the producing chat cannot
/// even be modelled.
#[tokio::test]
async fn test_create_schema_rejects_relationship_targeting_ai_chat() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Finding",
            "fields": [
                { "name": "summary", "type": "text", "protection": "user", "indexed": false }
            ],
            "relationships": [
                { "name": "source_chat", "targetType": "ai-chat", "direction": "out", "cardinality": "one", "reverseName": "findings", "reverseCardinality": "many" }
            ]
        }),
    )
    .await;

    let err = result.expect_err("a relationship targeting ai-chat must be rejected");
    assert!(err.to_string().contains("ai-chat"), "{err}");
}

#[tokio::test]
async fn test_create_schema_with_relationship_to_existing_target_type_succeeds() {
    let (svc, _tmp) = create_test_service().await;

    create_base_schema(&svc, "Customer", &["first_name"]).await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "fields": [
                { "name": "amount", "type": "number", "protection": "user", "indexed": false }
            ],
            "relationships": [
                { "name": "billed_to", "targetType": "customer", "direction": "out", "cardinality": "one", "reverseName": "invoices", "reverseCardinality": "many" }
            ]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "a relationship targeting an existing schema should succeed: {:?}",
        result
    );
}

#[tokio::test]
async fn test_create_schema_relationship_with_no_target_type_succeeds() {
    let (svc, _tmp) = create_test_service().await;

    // targetType is optional (Option<String>) — omitting it entirely is the
    // documented escape hatch for "the type doesn't exist yet" and must not
    // be treated as an invalid target.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "fields": [
                { "name": "amount", "type": "number", "protection": "user", "indexed": false }
            ],
            "relationships": [
                { "name": "billed_to", "direction": "out", "cardinality": "one", "reverseName": "invoices", "reverseCardinality": "many" }
            ]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "a relationship with no targetType should not be treated as an invalid target: {:?}",
        result
    );
}

#[tokio::test]
async fn test_update_schema_add_relationships_rejects_nonexistent_target_type() {
    let (svc, _tmp) = create_test_service().await;

    let invoice_id = create_base_schema(&svc, "Invoice", &["amount"]).await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": invoice_id,
            "add_relationships": [
                { "name": "billed_to", "targetType": "customer", "direction": "out", "cardinality": "one", "reverseName": "invoices", "reverseCardinality": "many" }
            ]
        }),
    )
    .await;

    let err = result.expect_err(
        "update_schema add_relationships targeting a nonexistent type must be rejected",
    );
    let msg = err.to_string();
    assert!(
        msg.contains("customer"),
        "error should name the missing target type: {msg}"
    );
}

#[tokio::test]
async fn test_update_schema_add_relationships_to_existing_target_type_succeeds() {
    let (svc, _tmp) = create_test_service().await;

    let invoice_id = create_base_schema(&svc, "Invoice", &["amount"]).await;
    create_base_schema(&svc, "Customer", &["first_name"]).await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": invoice_id,
            "add_relationships": [
                { "name": "billed_to", "targetType": "customer", "direction": "out", "cardinality": "one", "reverseName": "invoices", "reverseCardinality": "many" }
            ]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "add_relationships targeting an existing schema should succeed: {:?}",
        result
    );
}

// ============================================================================
// required reverse fields
// ============================================================================
//
// A relationship is stored once — one row between the two schema nodes — but
// read from both ends, so a declaration naming only the forward half leaves
// the stored edge half-declared: the target's side had to synthesize a label
// ("Invoice (Customer)" where the modeled answer is "Invoices") and carried no
// cardinality at all. Naming the inverse is a modeling decision only the
// author can make, so both halves are required rather than derived.

/// The corrected example matters as much as the rejection: an agent repairing
/// the call has only the error text to work from, so it must carry a payload
/// that would be accepted.
fn assert_reverse_field_error(msg: &str, expect_named: &[&str]) {
    for field in expect_named {
        assert!(
            msg.contains(field),
            "error must name the missing field '{field}': {msg}"
        );
    }
    assert!(
        msg.contains("Corrected:"),
        "error must show a corrected example: {msg}"
    );
    assert!(
        msg.contains("\"reverseName\":\"...\"") && msg.contains("\"reverseCardinality\":\"many\""),
        "the corrected example must include both reverse keys: {msg}"
    );
}

#[tokio::test]
async fn create_schema_rejects_a_relationship_without_reverse_name() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Customer", &["first_name"]).await;

    let err = handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "fields": [{ "name": "amount", "type": "number" }],
            "relationships": [
                { "name": "billed_to", "targetType": "customer", "direction": "out", "cardinality": "one", "reverseCardinality": "many" }
            ]
        }),
    )
    .await
    .expect_err("a relationship without reverseName must be rejected");

    let msg = err.to_string();
    assert_reverse_field_error(&msg, &["reverseName", "billed_to"]);
    assert!(
        !msg.contains("\"reverseCardinality\" and"),
        "only the genuinely missing field should be reported: {msg}"
    );
    // The rejection must not leave a half-created schema behind.
    assert!(
        svc.get_schema_node("invoice").await.unwrap().is_none(),
        "a rejected create must persist no schema node"
    );
}

#[tokio::test]
async fn create_schema_rejects_a_relationship_without_reverse_cardinality() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Customer", &["first_name"]).await;

    let err = handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "fields": [{ "name": "amount", "type": "number" }],
            "relationships": [
                { "name": "billed_to", "targetType": "customer", "direction": "out", "cardinality": "one", "reverseName": "invoices" }
            ]
        }),
    )
    .await
    .expect_err("a relationship without reverseCardinality must be rejected");

    assert_reverse_field_error(&err.to_string(), &["reverseCardinality", "billed_to"]);
    assert!(svc.get_schema_node("invoice").await.unwrap().is_none());
}

/// A null or blank value is the same defect as an absent key from the caller's
/// side, and must produce the same actionable error rather than being stored
/// as an empty reverse name.
#[tokio::test]
async fn create_schema_rejects_null_or_blank_reverse_fields() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Customer", &["first_name"]).await;

    for reverse_name in [json!(null), json!("   ")] {
        let err = handle_create_schema(
            &svc,
            json!({
                "name": "Invoice",
                "fields": [{ "name": "amount", "type": "number" }],
                "relationships": [{
                    "name": "billed_to",
                    "targetType": "customer",
                    "direction": "out",
                    "cardinality": "one",
                    "reverseName": reverse_name,
                    "reverseCardinality": "many"
                }]
            }),
        )
        .await
        .expect_err("a null or blank reverseName must be rejected");

        assert_reverse_field_error(&err.to_string(), &["reverseName"]);
    }
}

/// The error names the offending entry by position, so a caller repairing a
/// multi-relationship payload knows which one to fix.
#[tokio::test]
async fn create_schema_names_the_offending_relationship_entry() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Customer", &["first_name"]).await;
    create_base_schema(&svc, "Vendor", &["name"]).await;

    let err = handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "fields": [{ "name": "amount", "type": "number" }],
            "relationships": [
                { "name": "billed_to", "targetType": "customer", "direction": "out", "cardinality": "one", "reverseName": "invoices", "reverseCardinality": "many" },
                { "name": "supplied_by", "targetType": "vendor", "direction": "out", "cardinality": "one" }
            ]
        }),
    )
    .await
    .expect_err("the second relationship is missing both reverse fields");

    let msg = err.to_string();
    assert!(
        msg.contains("supplied_by") && msg.contains("entry 1"),
        "error must identify the offending entry by name and position: {msg}"
    );
    assert!(
        !msg.contains("billed_to"),
        "the well-formed relationship must not be implicated: {msg}"
    );
}

/// An untyped relationship (no `targetType`) is a documented shape, so the
/// message must read correctly without a target type name rather than printing
/// a placeholder where one belongs.
#[tokio::test]
async fn create_schema_reverse_error_reads_correctly_without_a_target_type() {
    let (svc, _tmp) = create_test_service().await;

    let err = handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "fields": [{ "name": "amount", "type": "number" }],
            "relationships": [
                { "name": "related", "direction": "out", "cardinality": "many" }
            ]
        }),
    )
    .await
    .expect_err("a relationship without reverse fields must be rejected");

    let msg = err.to_string();
    assert_reverse_field_error(&msg, &["reverseName", "reverseCardinality"]);
    assert!(
        !msg.contains("<targetType>"),
        "the message must not print a placeholder where a type name belongs: {msg}"
    );
    assert!(
        !msg.contains("\"targetType\""),
        "the corrected example must omit targetType when the caller sent none: {msg}"
    );
}

#[tokio::test]
async fn update_schema_rejects_an_added_relationship_without_reverse_fields() {
    let (svc, _tmp) = create_test_service().await;
    let invoice_id = create_base_schema(&svc, "Invoice", &["amount"]).await;
    create_base_schema(&svc, "Customer", &["first_name"]).await;

    let err = handle_update_schema(
        &svc,
        json!({
            "schema_id": invoice_id,
            "add_relationships": [
                { "name": "billed_to", "targetType": "customer", "direction": "out", "cardinality": "one" }
            ]
        }),
    )
    .await
    .expect_err("update_schema must apply the same reverse-field rule as create");

    assert_reverse_field_error(&err.to_string(), &["reverseName", "reverseCardinality"]);

    // The rejection leaves the schema untouched — no partial declaration.
    let schema = svc
        .get_schema_node("invoice")
        .await
        .unwrap()
        .expect("invoice schema");
    assert!(
        schema.relationships.is_empty(),
        "a rejected add_relationships must declare nothing"
    );
}

/// The end-to-end property the requirement exists for: a relationship declared
/// with both fields is readable from the TARGET's end by the declared
/// `reverseName`, with the declared `reverseCardinality` reported as the
/// inbound group's cardinality.
#[tokio::test]
async fn declared_reverse_fields_govern_the_inbound_group() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Customer", &["first_name"]).await;

    handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "fields": [{ "name": "amount", "type": "number" }],
            "relationships": [
                { "name": "billed_to", "targetType": "customer", "direction": "out", "cardinality": "one", "reverseName": "invoices", "reverseCardinality": "many" }
            ]
        }),
    )
    .await
    .expect("a fully declared relationship must be accepted");

    for (id, node_type) in [("c1", "customer"), ("i1", "invoice")] {
        svc.store()
            .create_node(
                crate::models::Node::new_with_id(
                    id.to_string(),
                    node_type.to_string(),
                    id.to_string(),
                    json!({}),
                ),
                None,
                None,
            )
            .await
            .unwrap();
    }
    svc.create_relationship("i1", "billed_to", "c1", json!({}))
        .await
        .unwrap();

    let inbound = crate::ops::rel_ops::get_node_relationships(&svc, "c1")
        .await
        .unwrap();
    let group = inbound
        .groups
        .iter()
        .find(|g| g.relationship_name == "billed_to" && g.direction == "in")
        .expect("the customer must see the inbound group");

    assert_eq!(
        group.reverse_name, "invoices",
        "the inbound group is labeled by the declared reverseName, not a synthesized name"
    );
    assert_eq!(
        group.cardinality,
        crate::models::schema::RelationshipCardinality::Many,
        "the declared reverseCardinality governs the inbound side"
    );
    assert_eq!(group.count, 1);
    assert_eq!(group.related[0].id, "i1");
}

// ============================================================================
// self-referential relationships
// ============================================================================
//
// A relationship whose targetType names the schema being created is the one
// target that cannot dangle — it is guaranteed to resolve the moment the call
// commits. Rejecting it was a false positive, and it is a routine modelling
// shape (supersedes on an ADR, blocks on a task, parent on a category). These
// tests pin both halves: self-reference is accepted, and every other target
// keeps the existing dangling-reference guard unchanged.

#[tokio::test]
async fn test_create_schema_accepts_self_referential_relationship() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "ADR",
            "fields": [
                { "name": "status", "type": "text", "protection": "user", "indexed": false }
            ],
            "relationships": [
                { "name": "supersedes", "targetType": "adr", "direction": "out", "cardinality": "one", "reverseName": "superseded_by", "reverseCardinality": "one" }
            ]
        }),
    )
    .await
    .expect("a relationship targeting the schema being created must be accepted");

    assert_eq!(result["schemaId"], "adr");

    // The declaration actually landed — not merely accepted and dropped.
    let schema = svc
        .get_schema_node("adr")
        .await
        .expect("get_schema_node failed")
        .expect("schema should exist");
    let rel = find_relationship(&schema, "supersedes")
        .expect("self-referential declaration should be persisted");
    assert_eq!(rel.target_type.as_deref(), Some("adr"));
}

#[tokio::test]
async fn test_create_schema_accepts_self_reference_alongside_existing_target() {
    let (svc, _tmp) = create_test_service().await;

    create_base_schema(&svc, "Ticket", &["title"]).await;

    // Mixed batch: the self-reference is exempt from the lookup, the other
    // target still goes through it.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "ADR",
            "fields": [
                { "name": "status", "type": "text", "protection": "user", "indexed": false }
            ],
            "relationships": [
                { "name": "supersedes", "targetType": "adr", "direction": "out", "cardinality": "one", "reverseName": "superseded_by", "reverseCardinality": "one" },
                { "name": "decides", "targetType": "ticket", "direction": "out", "cardinality": "many", "reverseName": "decided_by", "reverseCardinality": "one" }
            ]
        }),
    )
    .await
    .expect("self-reference alongside an existing target should be accepted");

    assert_eq!(result["schemaId"], "adr");

    let schema = svc
        .get_schema_node("adr")
        .await
        .expect("get_schema_node failed")
        .expect("schema should exist");
    assert_eq!(schema.relationships.len(), 2);
}

#[tokio::test]
async fn test_create_schema_self_reference_reverse_edge_resolves() {
    let (svc, _tmp) = create_test_service().await;

    // The forward/reverse pair a self-referential type actually needs. Both
    // declarations point at the same schema and must both persist with their
    // own direction.
    handle_create_schema(
        &svc,
        json!({
            "name": "ADR",
            "fields": [
                { "name": "status", "type": "text", "protection": "user", "indexed": false }
            ],
            "relationships": [
                { "name": "supersedes", "targetType": "adr", "direction": "out", "cardinality": "one", "reverseName": "superseded_by", "reverseCardinality": "one" },
                { "name": "superseded_by", "targetType": "adr", "direction": "in", "cardinality": "one", "reverseName": "supersedes", "reverseCardinality": "one" }
            ]
        }),
    )
    .await
    .expect("a self-referential forward/reverse pair must be accepted");

    let schema = svc
        .get_schema_node("adr")
        .await
        .expect("get_schema_node failed")
        .expect("schema should exist");

    let forward =
        find_relationship(&schema, "supersedes").expect("forward edge should be persisted");
    let reverse =
        find_relationship(&schema, "superseded_by").expect("reverse edge should be persisted");

    assert_eq!(forward.target_type.as_deref(), Some("adr"));
    assert_eq!(reverse.target_type.as_deref(), Some("adr"));
    assert_ne!(
        forward.direction, reverse.direction,
        "the two edges of a self-referential pair must keep distinct directions"
    );
}

#[tokio::test]
async fn test_create_schema_self_reference_uses_normalized_schema_id() {
    let (svc, _tmp) = create_test_service().await;

    // The exemption keys off the schema ID (kebab-case of the name), which is
    // also the only string a later lookup could resolve. A multi-word name
    // must therefore self-reference by its normalized ID.
    handle_create_schema(
        &svc,
        json!({
            "name": "Design Decision",
            "fields": [
                { "name": "status", "type": "text", "protection": "user", "indexed": false }
            ],
            "relationships": [
                { "name": "supersedes", "targetType": "design-decision", "direction": "out", "cardinality": "one", "reverseName": "superseded_by", "reverseCardinality": "one" }
            ]
        }),
    )
    .await
    .expect("self-reference by normalized schema ID must be accepted");

    let schema = svc
        .get_schema_node("design-decision")
        .await
        .expect("get_schema_node failed")
        .expect("schema should exist");
    assert_eq!(
        find_relationship(&schema, "supersedes")
            .expect("declaration should be persisted")
            .target_type
            .as_deref(),
        Some("design-decision")
    );
}

#[tokio::test]
async fn test_create_schema_self_reference_by_display_name_is_rejected() {
    let (svc, _tmp) = create_test_service().await;

    // "Design Decision" is not a schema ID and never resolves through a
    // lookup, so it must still be rejected — the exemption is for the ID the
    // call is actually creating, not for anything resembling the name.
    let err = handle_create_schema(
        &svc,
        json!({
            "name": "Design Decision",
            "fields": [
                { "name": "status", "type": "text", "protection": "user", "indexed": false }
            ],
            "relationships": [
                { "name": "supersedes", "targetType": "Design Decision", "direction": "out", "cardinality": "one", "reverseName": "superseded_by", "reverseCardinality": "one" }
            ]
        }),
    )
    .await
    .expect_err("a targetType that is not the schema ID must still be rejected");

    assert!(
        err.to_string().contains("Design Decision"),
        "error should name the unresolvable target: {err}"
    );
    assert!(
        svc.get_schema_node("design-decision")
            .await
            .expect("get_schema_node failed")
            .is_none(),
        "a rejected create must persist no schema node"
    );
}

#[tokio::test]
async fn test_punctuation_only_name_does_not_make_the_exemption_vacuous() {
    let (svc, _tmp) = create_test_service().await;

    // "!!!" survives the trim().is_empty() check but normalizes to "", so an
    // unguarded exemption would accept `targetType: ""` as self-reference.
    // Nothing can ever resolve that id, so the call must still be rejected —
    // and by the targetType error, not a later, vaguer one.
    let err = handle_create_schema(
        &svc,
        json!({
            "name": "!!!",
            "fields": [
                { "name": "status", "type": "text", "protection": "user", "indexed": false }
            ],
            "relationships": [
                { "name": "supersedes", "targetType": "", "direction": "out", "cardinality": "one", "reverseName": "superseded_by", "reverseCardinality": "one" }
            ]
        }),
    )
    .await
    .expect_err("an unresolvable empty targetType must be rejected");

    assert!(
        err.to_string().contains("not an existing schema"),
        "the targetType guard should fire, not a later error: {err}"
    );
}

#[tokio::test]
async fn test_self_referential_declaration_writes_a_self_loop_row() {
    let (svc, _tmp) = create_test_service().await;

    // Every other test here reads declarations back through
    // `get_schema_declarations`, which selects only the `properties` column —
    // so `target_type` comes from the serialized declaration JSON and the
    // stored `out_node` is never observed. This queries the relationship row
    // directly, because `set_schema_declarations` writes
    // `out_node = target_type ?? schema_id`, and a self-referential
    // declaration is the one shape where that yields `in_node == out_node`.
    // Nothing above this layer can tell a correct self-loop from an `out_node`
    // written as something else entirely.
    handle_create_schema(
        &svc,
        json!({
            "name": "ADR",
            "fields": [
                { "name": "status", "type": "text", "protection": "user", "indexed": false }
            ],
            "relationships": [
                { "name": "supersedes", "targetType": "adr", "direction": "out", "cardinality": "one", "reverseName": "superseded_by", "reverseCardinality": "one" },
                { "name": "superseded_by", "targetType": "adr", "direction": "in", "cardinality": "one", "reverseName": "supersedes", "reverseCardinality": "one" }
            ]
        }),
    )
    .await
    .expect("self-referential create should succeed");

    let conn = svc
        .store()
        .read()
        .await
        .expect("failed to open a read connection");
    // Declaration rows only. The schema's description subtree also hangs off
    // 'adr' via a built-in `has_child` edge, which is structural hierarchy
    // rather than a declaration — the production reader excludes the built-in
    // names for the same reason.
    let mut rows = conn
        .query(
            "SELECT in_node, out_node, relationship_type FROM relationship \
             WHERE in_node = 'adr' AND relationship_type NOT IN \
             ('has_child', 'mentions', 'member_of', 'has_role') \
             ORDER BY relationship_type",
            (),
        )
        .await
        .expect("failed to query relationship rows");

    let mut stored: Vec<(String, String, String)> = Vec::new();
    while let Some(row) = rows.next().await.expect("row read failed") {
        stored.push((
            row.get(0).expect("in_node"),
            row.get(1).expect("out_node"),
            row.get(2).expect("relationship_type"),
        ));
    }

    // ORDER BY relationship_type — "superseded_by" sorts before "supersedes".
    let expected: Vec<(String, String, String)> = vec![
        ("adr".into(), "adr".into(), "superseded_by".into()),
        ("adr".into(), "adr".into(), "supersedes".into()),
    ];
    assert_eq!(
        stored, expected,
        "both edges must be stored as self-loops (in_node == out_node == 'adr'), \
         distinguished only by relationship_type"
    );
}

#[tokio::test]
async fn test_self_reference_does_not_bypass_the_already_exists_check() {
    let (svc, _tmp) = create_test_service().await;

    create_base_schema(&svc, "ADR", &["status"]).await;

    // The self-reference exemption skips only the target lookup. Re-creating a
    // schema that already exists must still be rejected by the duplicate check
    // that runs immediately after validation.
    let err = handle_create_schema(
        &svc,
        json!({
            "name": "ADR",
            "fields": [
                { "name": "status", "type": "text", "protection": "user", "indexed": false }
            ],
            "relationships": [
                { "name": "supersedes", "targetType": "adr", "direction": "out", "cardinality": "one", "reverseName": "superseded_by", "reverseCardinality": "one" }
            ]
        }),
    )
    .await
    .expect_err("re-creating an existing schema must still be rejected");

    assert!(
        err.to_string().contains("already exists"),
        "the duplicate-schema rejection must still fire: {err}"
    );
}

#[tokio::test]
async fn test_update_schema_accepts_self_referential_relationship() {
    let (svc, _tmp) = create_test_service().await;

    let adr_id = create_base_schema(&svc, "ADR", &["status"]).await;

    handle_update_schema(
        &svc,
        json!({
            "schema_id": adr_id,
            "add_relationships": [
                { "name": "supersedes", "targetType": adr_id, "direction": "out", "cardinality": "one", "reverseName": "superseded_by", "reverseCardinality": "one" }
            ]
        }),
    )
    .await
    .expect("add_relationships targeting the schema being edited must be accepted");

    let schema = svc
        .get_schema_node(&adr_id)
        .await
        .expect("get_schema_node failed")
        .expect("schema should exist");
    assert_eq!(
        find_relationship(&schema, "supersedes")
            .expect("self-referential declaration should be persisted")
            .target_type
            .as_deref(),
        Some(adr_id.as_str())
    );
}

// ============================================================================
// a rejected create persists nothing
// ============================================================================
//
// Exempting self-reference must not weaken the guarantee the pre-check stands
// in for: `handle_create_schema` is not atomic, so every rejection has to
// return before the first write. These pin that for each rejection reason.

#[tokio::test]
async fn test_rejected_create_persists_no_schema_node() {
    // (relationships, why, expected_in_error) — every declaration-level
    // rejection reason. `expected_in_error` pins WHICH rejection fired: without
    // it, a future change that made every case fail for one unrelated reason
    // (a new required parameter, say) would leave this test green while
    // covering none of the reasons it was written for.
    let cases: Vec<(serde_json::Value, &str, &str)> = vec![
        (
            json!([
                { "name": "has_child", "targetType": "adr", "direction": "out", "cardinality": "many", "reverseName": "parent", "reverseCardinality": "one" }
            ]),
            "reserved built-in relationship name",
            "reserved for a built-in structural relationship",
        ),
        (
            json!([
                { "name": "decides", "targetType": "ticket", "direction": "out", "cardinality": "one", "reverseName": "decided_by", "reverseCardinality": "one" }
            ]),
            "target type that does not exist",
            "targets 'ticket', which is not an existing schema",
        ),
        (
            json!([
                { "name": "supersedes", "targetType": "adrr", "direction": "out", "cardinality": "one", "reverseName": "superseded_by", "reverseCardinality": "one" }
            ]),
            "typo'd targetType that is neither the pending schema nor an existing one",
            "targets 'adrr', which is not an existing schema",
        ),
        (
            json!([
                { "name": "supersedes", "targetType": "adr", "direction": "out", "cardinality": "one", "reverseName": "superseded_by", "reverseCardinality": "one" },
                { "name": "decides", "targetType": "ticket", "direction": "out", "cardinality": "one", "reverseName": "decided_by", "reverseCardinality": "one" }
            ]),
            "a valid self-reference batched with an invalid target",
            "targets 'ticket', which is not an existing schema",
        ),
    ];

    for (relationships, why, expected_in_error) in cases {
        let (svc, _tmp) = create_test_service().await;

        let result = handle_create_schema(
            &svc,
            json!({
                "name": "ADR",
                "fields": [
                    { "name": "status", "type": "text", "protection": "user", "indexed": false }
                ],
                "relationships": relationships,
            }),
        )
        .await;

        let err = result
            .err()
            .unwrap_or_else(|| panic!("create should be rejected for {why}"));
        let msg = err.to_string();
        assert!(
            msg.contains(expected_in_error),
            "rejection for {why} should name its own reason \
             (expected {expected_in_error:?}), got: {msg}"
        );
        assert!(
            svc.get_schema_node("adr")
                .await
                .expect("get_schema_node failed")
                .is_none(),
            "no schema node may be written when a create is rejected for {why}"
        );
    }
}

// ============================================================================
// friendly_name write-boundary defaulting
// ============================================================================

#[tokio::test]
async fn test_create_schema_derives_friendly_name_when_omitted() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "fields": [
                { "name": "due_date", "type": "date", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("create_schema should succeed");

    assert_eq!(
        result["fields"][0]["friendlyName"], "Due date",
        "friendly_name omitted on input must be derived from `name` at the write boundary: {result:?}"
    );

    // The derived value is what actually landed in storage, not just what the
    // create_schema response echoes back.
    let schema = svc
        .get_schema_node("invoice")
        .await
        .expect("get_schema_node failed")
        .expect("schema should exist");
    assert_eq!(schema.fields[0].friendly_name, "Due date");
}

#[tokio::test]
async fn test_create_schema_respects_explicit_friendly_name() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Invoice",
            "fields": [
                {
                    "name": "due_date",
                    "friendlyName": "Payment due",
                    "type": "date",
                    "protection": "user",
                    "indexed": false
                }
            ]
        }),
    )
    .await
    .expect("create_schema should succeed");

    assert_eq!(
        result["fields"][0]["friendlyName"], "Payment due",
        "an explicit friendlyName must not be overwritten by the derived default: {result:?}"
    );
}

#[tokio::test]
async fn test_update_schema_add_fields_derives_friendly_name_when_omitted() {
    let (svc, _tmp) = create_test_service().await;
    let schema_id = create_base_schema(&svc, "Invoice", &["amount"]).await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "add_fields": [
                { "name": "due_date", "type": "date", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;
    assert!(
        result.is_ok(),
        "update_schema add_fields should succeed: {result:?}"
    );

    let schema = svc
        .get_schema_node(&schema_id)
        .await
        .expect("get_schema_node failed")
        .expect("schema should exist");
    let due_date = schema
        .get_field("due_date")
        .expect("due_date field should have been added");
    assert_eq!(
        due_date.friendly_name, "Due date",
        "add_fields must derive friendly_name the same way create_schema does"
    );
}

#[tokio::test]
async fn test_update_schema_add_fields_respects_explicit_friendly_name() {
    let (svc, _tmp) = create_test_service().await;
    let schema_id = create_base_schema(&svc, "Invoice", &["amount"]).await;

    handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "add_fields": [
                {
                    "name": "due_date",
                    "friendlyName": "Payment due",
                    "type": "date",
                    "protection": "user",
                    "indexed": false
                }
            ]
        }),
    )
    .await
    .expect("update_schema add_fields should succeed");

    let schema = svc
        .get_schema_node(&schema_id)
        .await
        .expect("get_schema_node failed")
        .expect("schema should exist");
    assert_eq!(
        schema.get_field("due_date").unwrap().friendly_name,
        "Payment due"
    );
}

/// `storyPoints` humanized for display derives the exact
/// same text ("Story points") as an existing `story_points` field:
/// different storage keys, same display label. The write boundary must
/// disambiguate the derived value rather than let it collide.
#[tokio::test]
async fn test_update_schema_add_fields_disambiguates_friendly_name_colliding_with_existing_field() {
    let (svc, _tmp) = create_test_service().await;

    for name in ["story_points", "storyPoints"] {
        handle_update_schema(
            &svc,
            json!({
                "schema_id": "task",
                "add_fields": [
                    { "name": name, "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("update_schema add_fields should succeed");
    }

    let schema = svc
        .get_schema_node("task")
        .await
        .expect("get_schema_node failed")
        .expect("task schema should exist");

    let existing = schema.get_field("story_points").expect("the first field");
    let added = schema
        .get_field("storyPoints")
        .expect("the second field should have been added");

    assert_eq!(existing.friendly_name, "Story points");
    assert_ne!(
        added.friendly_name, existing.friendly_name,
        "a derived friendly_name that collides with an existing field's must be disambiguated, \
         not silently duplicated: got {:?}",
        added.friendly_name
    );
    // The field name is the disambiguator, so the collision is legible, not
    // just different.
    assert!(
        added.friendly_name.contains("storyPoints"),
        "expected the field name to disambiguate the label, got {:?}",
        added.friendly_name
    );
}

/// Self-collision within a single batch: two brand-new fields whose derived
/// labels would otherwise be identical must not collide with each other,
/// even though neither has an "existing" field to conflict with.
#[tokio::test]
async fn test_create_schema_disambiguates_friendly_name_colliding_within_same_batch() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Employee",
            "fields": [
                { "name": "employee_name", "type": "text", "protection": "user", "indexed": false },
                { "name": "employeeName", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("create_schema should succeed");

    let fields = result["fields"].as_array().expect("fields array");
    let labels: Vec<&str> = fields
        .iter()
        .map(|f| f["friendlyName"].as_str().unwrap())
        .collect();
    assert_ne!(
        labels[0], labels[1],
        "two distinct fields deriving the same label within one batch must be disambiguated: {labels:?}"
    );
}

/// An explicit friendly_name is the caller's deliberate choice, even if it
/// collides with another field — collision disambiguation only ever touches
/// a value this function itself derived.
#[tokio::test]
async fn test_update_schema_add_fields_does_not_rewrite_an_explicit_colliding_friendly_name() {
    let (svc, _tmp) = create_test_service().await;

    handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "add_fields": [
                {
                    "name": "state",
                    "friendlyName": "Status",
                    "type": "text",
                    "protection": "user",
                    "indexed": false
                }
            ]
        }),
    )
    .await
    .expect("update_schema add_fields should succeed");

    let schema = svc
        .get_schema_node("task")
        .await
        .expect("get_schema_node failed")
        .expect("task schema should exist");
    assert_eq!(
        schema.get_field("state").unwrap().friendly_name,
        "Status",
        "an explicitly-supplied friendly_name must never be silently rewritten"
    );
}

#[test]
fn field_rename_rejects_unknown_field() {
    let args = json!({ "from": "old_name", "to": "new_name", "toName": "new_name" });
    let err = serde_json::from_value::<FieldRename>(args).unwrap_err();
    assert!(
        err.to_string().contains("toName"),
        "expected error naming `toName`, got: {err}"
    );
}

// ============================================================================
// enum edge fields — end-to-end through the handlers
// ============================================================================
//
// `validate_edge_field_declarations` has its own unit tests; these cover the
// two CALL SITES that wire it in (`handle_create_schema` /
// `handle_update_schema`). Without them a refactor could drop either wiring and
// every other test would still pass.

/// A relationship declaring one enum edge field with the given coreValues.
fn rel_with_enum_edge_field(core_values: serde_json::Value) -> serde_json::Value {
    json!({
        "name": "granted_on",
        "targetType": "widget",
        "direction": "out",
        "cardinality": "many",
        "reverseName": "grants",
        "reverseCardinality": "many",
        "edgeFields": [{ "name": "access", "type": "enum", "coreValues": core_values }]
    })
}

#[tokio::test]
async fn create_schema_accepts_a_well_formed_enum_edge_field() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &["label"]).await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Grant",
            "fields": [{ "name": "note", "type": "text", "protection": "user", "indexed": false }],
            "relationships": [rel_with_enum_edge_field(json!([
                {"value": "owner", "label": "Owner"},
                {"value": "viewer", "label": "Viewer"}
            ]))]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "a well-formed enum edge field should be accepted: {result:?}"
    );
}

#[tokio::test]
async fn create_schema_rejects_an_enum_edge_field_without_core_values() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &["label"]).await;

    let err = handle_create_schema(
        &svc,
        json!({
            "name": "Grant",
            "fields": [{ "name": "note", "type": "text", "protection": "user", "indexed": false }],
            "relationships": [{
                "name": "granted_on",
                "targetType": "widget",
                "direction": "out",
                "cardinality": "many",
                "reverseName": "grants",
                "reverseCardinality": "many",
                "edgeFields": [{ "name": "access", "type": "enum" }]
            }]
        }),
    )
    .await
    .expect_err("an enum edge field with no coreValues must be rejected at create time");

    let msg = err.to_string();
    assert!(
        msg.contains("access") && msg.contains("coreValues"),
        "error should name the field and coreValues, got: {msg}"
    );
}

#[tokio::test]
async fn create_schema_rejects_an_enum_edge_field_default_outside_the_set() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &["label"]).await;

    let err = handle_create_schema(
        &svc,
        json!({
            "name": "Grant",
            "fields": [{ "name": "note", "type": "text", "protection": "user", "indexed": false }],
            "relationships": [{
                "name": "granted_on",
                "targetType": "widget",
                "direction": "out",
                "cardinality": "many",
                "reverseName": "grants",
                "reverseCardinality": "many",
                "edgeFields": [{
                    "name": "access",
                    "type": "enum",
                    "default": "admin",
                    "coreValues": [{"value": "owner", "label": "Owner"}]
                }]
            }]
        }),
    )
    .await
    .expect_err("a default outside the declared set must be rejected at create time");

    assert!(err.to_string().contains("admin"), "got: {err}");
}

#[tokio::test]
async fn update_schema_rejects_an_enum_edge_field_without_core_values() {
    // The `handle_update_schema` wiring — a relationship ADDED by an edit must
    // be validated the same way one declared at create time is.
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &["label"]).await;
    let schema_id = create_base_schema(&svc, "Grant", &["note"]).await;

    let err = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "add_relationships": [{
                "name": "granted_on",
                "targetType": "widget",
                "direction": "out",
                "cardinality": "many",
                "reverseName": "grants",
                "reverseCardinality": "many",
                "edgeFields": [{ "name": "access", "type": "enum" }]
            }]
        }),
    )
    .await
    .expect_err("an enum edge field with no coreValues must be rejected at update time");

    let msg = err.to_string();
    assert!(
        msg.contains("access") && msg.contains("coreValues"),
        "error should name the field and coreValues, got: {msg}"
    );
}

#[tokio::test]
async fn update_schema_accepts_a_well_formed_enum_edge_field() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &["label"]).await;
    let schema_id = create_base_schema(&svc, "Grant", &["note"]).await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": schema_id,
            "add_relationships": [rel_with_enum_edge_field(json!([
                {"value": "owner", "label": "Owner"},
                {"value": "viewer", "label": "Viewer"}
            ]))]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "a well-formed enum edge field should be accepted on update: {result:?}"
    );
}

#[tokio::test]
async fn schema_declaring_an_edge_field_on_a_builtin_relationship_is_rejected() {
    // Documents the limit the ENUM_EDGE_FIELDS guidance warns about: a builtin
    // structural name cannot be declared at all, so it can never carry an edge
    // field. Rejected by the reserved-name guard before edge-field validation
    // is reached — asserted here so the guidance and the behavior stay in step.
    let (svc, _tmp) = create_test_service().await;

    let err = handle_create_schema(
        &svc,
        json!({
            "name": "Grant",
            "fields": [{ "name": "note", "type": "text", "protection": "user", "indexed": false }],
            "relationships": [{
                "name": "member_of",
                "targetType": "collection",
                "direction": "out",
                "cardinality": "many",
                "reverseName": "members",
                "reverseCardinality": "many",
                "edgeFields": [{
                    "name": "access",
                    "type": "enum",
                    "coreValues": [{"value": "owner", "label": "Owner"}]
                }]
            }]
        }),
    )
    .await
    .expect_err("a builtin relationship name must be rejected as a declaration");

    assert!(
        err.to_string().contains("reserved"),
        "error should say the name is reserved, got: {err}"
    );
}

// ============================================================================
// add_field_values (ADR-076)
// ============================================================================

#[tokio::test]
async fn test_add_field_values_appends_to_extensible_core_field() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "add_field_values": [{
                "field": "status",
                "values": [{"value": "backlog", "label": "Backlog"}]
            }]
        }),
    )
    .await
    .expect("add_field_values on an extensible Core field should succeed");

    assert_eq!(result["fieldValuesAdded"], json!(1));

    let schema = svc
        .get_schema_node("task")
        .await
        .expect("get_schema_node should succeed")
        .expect("task schema should exist");
    let status = schema.get_field("status").expect("status field exists");
    let user_values: Vec<&str> = status
        .user_values
        .as_ref()
        .unwrap()
        .iter()
        .map(|ev| ev.value.as_str())
        .collect();
    assert_eq!(user_values, vec!["backlog"]);
    // core_values must be untouched — add_field_values never writes there.
    let core_values: Vec<&str> = status
        .core_values
        .as_ref()
        .unwrap()
        .iter()
        .map(|ev| ev.value.as_str())
        .collect();
    assert_eq!(
        core_values,
        vec![
            "open",
            "in_progress",
            "needs_input",
            "in_review",
            "done",
            "cancelled"
        ]
    );
}

#[tokio::test]
async fn test_add_field_values_rejects_non_extensible_field() {
    let (svc, _tmp) = create_test_service().await;

    // "due_date" is a real task field but declared without extensible: true
    // (and isn't even an enum) — the gate must reject it on extensible alone.
    let schema = svc
        .get_schema_node("task")
        .await
        .unwrap()
        .expect("task schema should exist");
    let due_date = schema.get_field("due_date").expect("due_date field exists");
    assert_ne!(
        due_date.extensible,
        Some(true),
        "test assumes due_date is not extensible"
    );

    let err = handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "add_field_values": [{
                "field": "due_date",
                "values": [{"value": "someday", "label": "Someday"}]
            }]
        }),
    )
    .await
    .expect_err("add_field_values on a non-extensible field must be rejected");

    assert!(
        err.to_string().contains("due_date") && err.to_string().contains("extensible"),
        "error should name the field and say it isn't extensible: {err}"
    );

    // Nothing should have been written.
    let schema = svc.get_schema_node("task").await.unwrap().unwrap();
    let due_date = schema.get_field("due_date").unwrap();
    assert!(due_date.user_values.as_ref().is_none_or(|v| v.is_empty()));
}

#[tokio::test]
async fn test_add_field_values_rejects_collision_with_core_values() {
    let (svc, _tmp) = create_test_service().await;

    let err = handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "add_field_values": [{
                "field": "status",
                "values": [{"value": "done", "label": "Finished"}]
            }]
        }),
    )
    .await
    .expect_err("a value colliding with an existing core_values entry must be rejected");

    assert!(
        err.to_string().contains("done"),
        "error should name the colliding value: {err}"
    );
}

#[tokio::test]
async fn test_add_field_values_rejects_collision_with_existing_user_values() {
    let (svc, _tmp) = create_test_service().await;

    handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "add_field_values": [{
                "field": "status",
                "values": [{"value": "backlog", "label": "Backlog"}]
            }]
        }),
    )
    .await
    .expect("first add_field_values should succeed");

    // A second, independently-authored bundle tries to add the same bare
    // value with different intended semantics — must fail loudly rather than
    // silently merge or shadow the first bundle's entry.
    let err = handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "add_field_values": [{
                "field": "status",
                "values": [{"value": "backlog", "label": "Not Started Yet"}]
            }]
        }),
    )
    .await
    .expect_err("a value colliding with an existing user_values entry must be rejected");

    assert!(
        err.to_string().contains("backlog"),
        "error should name the colliding value: {err}"
    );
}

#[tokio::test]
async fn test_add_field_values_rejects_duplicate_within_same_call() {
    let (svc, _tmp) = create_test_service().await;

    let err = handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "add_field_values": [{
                "field": "status",
                "values": [
                    {"value": "backlog", "label": "Backlog"},
                    {"value": "backlog", "label": "Backlog Again"}
                ]
            }]
        }),
    )
    .await
    .expect_err("duplicate values within one add_field_values call must be rejected");

    assert!(err.to_string().contains("backlog"));

    // Nothing should have been written — the whole call is rejected.
    let schema = svc.get_schema_node("task").await.unwrap().unwrap();
    let status = schema.get_field("status").unwrap();
    assert!(status.user_values.as_ref().is_none_or(|v| v.is_empty()));
}

#[tokio::test]
async fn test_add_field_values_rejects_non_enum_field_even_if_extensible() {
    // user_values/core_values are only ever read by get_enum_values /
    // get_enum_value_strings, which both gate on the field being an `enum` —
    // add_field_values must reject a non-enum field even if it were somehow
    // marked extensible: true, rather than silently writing values nothing
    // surfaces or validates against.
    let (svc, _tmp) = create_test_service().await;

    handle_create_schema(
        &svc,
        json!({
            "name": "Widget",
            "fields": [{
                "name": "note",
                "type": "text",
                "protection": "user",
                "extensible": true
            }]
        }),
    )
    .await
    .expect("create_schema with an extensible string field should succeed");

    let err = handle_update_schema(
        &svc,
        json!({
            "schema_id": "widget",
            "add_field_values": [{
                "field": "note",
                "values": [{"value": "x", "label": "X"}]
            }]
        }),
    )
    .await
    .expect_err("add_field_values on a non-enum field must be rejected even if extensible");

    assert!(
        err.to_string().contains("note") && err.to_string().contains("enum"),
        "error should name the field and say it must be an enum: {err}"
    );
}

#[tokio::test]
async fn test_add_field_values_rejects_unknown_field() {
    let (svc, _tmp) = create_test_service().await;

    let err = handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "add_field_values": [{
                "field": "nonexistent",
                "values": [{"value": "x", "label": "X"}]
            }]
        }),
    )
    .await
    .expect_err("add_field_values on a nonexistent field must be rejected");

    assert!(err.to_string().contains("nonexistent"));
}

#[tokio::test]
async fn test_add_field_values_does_not_require_namespace_prefix_on_core_type() {
    // ADR-063's field-name prefix requirement does not apply to add_field_values
    // — it adds values to an existing field, not a new field. A bare value
    // string like "backlog" on task.status (a core type) must be accepted.
    let (svc, _tmp) = create_test_service().await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "task",
            "add_field_values": [{
                "field": "status",
                "values": [{"value": "triage", "label": "Triage"}]
            }]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "a bare (unprefixed) enum value on a core type's extensible field should be accepted: \
         {result:?}"
    );
}

// ============================================================================
// extends — schema layer (ADR-078)
// ============================================================================

/// Read a schema's persisted `extends` target straight from the hydrated
/// declarations, so these tests assert on what actually landed in the
/// relationship table rather than on the handler's own return value.
async fn persisted_extends_target(svc: &Arc<NodeService>, schema_id: &str) -> Option<String> {
    let schema = svc
        .get_schema_node(schema_id)
        .await
        .expect("schema lookup failed")
        .expect("schema should exist");
    schema.extends
}

#[tokio::test]
async fn test_create_schema_with_extends_persists_the_edge() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "extends": "ticket",
            "fields": [
                { "name": "severity", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    assert!(result.is_ok(), "extends should be accepted: {result:?}");
    assert_eq!(
        persisted_extends_target(&svc, "bug").await.as_deref(),
        Some("ticket"),
        "the extends edge should be persisted as a schema declaration"
    );
}

#[tokio::test]
async fn test_extends_edge_direction_is_child_to_parent() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("create with extends should succeed");

    // Direction is load-bearing for both closure queries: in_node is the
    // declaring (child) schema, out_node the target (parent). Reading the
    // declaration back from the child is what proves it.
    assert_eq!(
        persisted_extends_target(&svc, "bug").await.as_deref(),
        Some("ticket")
    );
    assert_eq!(
        persisted_extends_target(&svc, "ticket").await,
        None,
        "the parent must not itself report an extends target"
    );
}

#[tokio::test]
async fn test_create_schema_extends_nonexistent_parent_rejected() {
    let (svc, _tmp) = create_test_service().await;

    let result = handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "nope", "fields": [] }),
    )
    .await;

    let err = result.expect_err("extending a nonexistent schema should be rejected");
    assert!(
        format!("{err:?}").contains("does not exist"),
        "error should name the missing target: {err:?}"
    );
}

#[tokio::test]
async fn test_schema_cannot_extend_itself() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Thing", &["a"]).await;

    let result =
        handle_update_schema(&svc, json!({ "schema_id": "thing", "extends": "thing" })).await;

    let err = result.expect_err("a self-extend should be rejected");
    assert!(
        format!("{err:?}").contains("cannot extend itself"),
        "self-extend should be named directly, not reported as a cycle: {err:?}"
    );
}

#[tokio::test]
async fn test_direct_extends_cycle_rejected() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Alpha", &["a"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Beta", "extends": "alpha", "fields": [] }),
    )
    .await
    .expect("beta extends alpha should succeed");

    // alpha extends beta would close the loop: alpha -> beta -> alpha.
    let result =
        handle_update_schema(&svc, json!({ "schema_id": "alpha", "extends": "beta" })).await;

    let err = result.expect_err("a direct cycle should be rejected");
    assert!(
        format!("{err:?}").contains("cycle"),
        "error should name the cycle: {err:?}"
    );
}

#[tokio::test]
async fn test_transitive_extends_cycle_through_two_intermediates_rejected() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Root", &["a"]).await;
    for (child, parent) in [("Mid1", "root"), ("Mid2", "mid1"), ("Leaf", "mid2")] {
        handle_create_schema(
            &svc,
            json!({ "name": child, "extends": parent, "fields": [] }),
        )
        .await
        .unwrap_or_else(|e| panic!("{child} extends {parent} should succeed: {e:?}"));
    }

    // root -> leaf closes a loop spanning three intermediates.
    let result =
        handle_update_schema(&svc, json!({ "schema_id": "root", "extends": "leaf" })).await;

    let err = result.expect_err("a transitive cycle should be rejected");
    assert!(
        format!("{err:?}").contains("cycle"),
        "error should name the cycle: {err:?}"
    );
}

#[tokio::test]
async fn test_redeclaring_an_inherited_field_rejected() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "extends": "ticket",
            "fields": [
                { "name": "status", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    let err = result.expect_err("redeclaring an inherited field should be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("status") && msg.contains("additive"),
        "error should name the field and the additive-only rule: {msg}"
    );
}

#[tokio::test]
async fn test_redeclaring_a_field_inherited_from_a_grandparent_rejected() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Root", &["shared"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Mid", "extends": "root", "fields": [] }),
    )
    .await
    .expect("mid extends root should succeed");

    // The collision is two levels up, so this only fails if the check runs
    // against the full resolved effective set rather than the parent's own
    // directly-declared fields.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Leaf",
            "extends": "mid",
            "fields": [
                { "name": "shared", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    let err = result.expect_err("a grandparent field collision should be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("shared"),
        "error should name the colliding field: {msg}"
    );
    // "root" is the actual DECLARING schema — "mid" merely inherits it
    // without redeclaring. The error must name the true owner (via
    // `resolve_field_owners`'s owner map), not the immediate parent
    // unconditionally.
    assert!(
        msg.contains("root") && !msg.contains("'mid'"),
        "error should blame the schema that actually declares 'shared' (root), not the \
         immediate parent (mid) it's merely inherited through: {msg}"
    );
}

#[tokio::test]
async fn test_extends_allows_a_genuinely_new_field() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;

    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "extends": "ticket",
            "fields": [
                { "name": "severity", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "a non-colliding field on an extending schema should be accepted: {result:?}"
    );
}

#[tokio::test]
async fn test_user_declared_extends_relationship_rejected() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;

    // The shape an agent would infer from how every other relationship is
    // declared — and the one that must be refused, with a pointer to the key.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "fields": [],
            "relationships": [{
                "name": "extends",
                "targetType": "ticket",
                "direction": "out",
                "cardinality": "one",
                "reverseName": "extended_by",
                "reverseCardinality": "many"
            }]
        }),
    )
    .await;

    let err = result.expect_err("a hand-declared extends relationship should be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("reserved") && msg.contains("extends"),
        "error should explain the name is reserved: {msg}"
    );
}

#[tokio::test]
async fn test_user_declared_extended_by_reverse_name_rejected() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;

    // Reserved on the reverse side too: a declaration whose *inverse* is
    // named extended_by would make the type-system edge ambiguous.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "fields": [],
            "relationships": [{
                "name": "specializes",
                "targetType": "ticket",
                "direction": "out",
                "cardinality": "one",
                "reverseName": "extended_by",
                "reverseCardinality": "many"
            }]
        }),
    )
    .await;

    assert!(
        result.is_err(),
        "extended_by should be reserved as a reverse name too"
    );
}

#[tokio::test]
async fn test_update_schema_retargets_extends() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Alpha", &["a"]).await;
    create_base_schema(&svc, "Beta", &["b"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Child", "extends": "alpha", "fields": [] }),
    )
    .await
    .expect("child extends alpha should succeed");

    handle_update_schema(&svc, json!({ "schema_id": "child", "extends": "beta" }))
        .await
        .expect("re-targeting extends should succeed");

    assert_eq!(
        persisted_extends_target(&svc, "child").await.as_deref(),
        Some("beta"),
        "the extends edge should now point at the new parent"
    );
}

#[tokio::test]
async fn test_update_without_extends_leaves_the_edge_untouched() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("create with extends should succeed");

    // An update that touches no declaration must leave the edge alone.
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "add_fields": [
                { "name": "severity", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("unrelated update should succeed");

    assert_eq!(
        persisted_extends_target(&svc, "bug").await.as_deref(),
        Some("ticket"),
        "an unrelated update must not clear the extends edge"
    );
}

#[tokio::test]
async fn test_resolve_effective_fields_composes_the_chain() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Root", &["root_field"]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Mid",
            "extends": "root",
            "fields": [
                { "name": "mid_field", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("mid extends root should succeed");
    handle_create_schema(
        &svc,
        json!({
            "name": "Leaf",
            "extends": "mid",
            "fields": [
                { "name": "leaf_field", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("leaf extends mid should succeed");

    let fields = resolve_effective_fields(&svc, "leaf")
        .await
        .expect("effective field resolution should succeed");
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();

    for expected in ["leaf_field", "mid_field", "root_field"] {
        assert!(
            names.contains(&expected),
            "effective fields should include '{expected}' from the chain, got {names:?}"
        );
    }
    // Nearest scope first — the ordering property-bucket reads depend on.
    assert_eq!(names.first(), Some(&"leaf_field"));
}

#[tokio::test]
async fn test_effective_fields_see_a_parent_enum_value_added_later() {
    let (svc, _tmp) = create_test_service().await;

    handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [{
                "name": "state",
                "type": "enum",
                "protection": "user",
                "indexed": false,
                "extensible": true,
                "coreValues": [{ "value": "open", "label": "Open" }]
            }]
        }),
    )
    .await
    .expect("ticket creation should succeed");
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("bug extends ticket should succeed");

    // Append to the PARENT's vocabulary, touching the child not at all.
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "add_field_values": [{
                "field": "state",
                "values": [{ "value": "blocked", "label": "Blocked" }]
            }]
        }),
    )
    .await
    .expect("add_field_values on the parent should succeed");

    // Resolution reads parents live, so the child sees it without a rewrite.
    let fields = resolve_effective_fields(&svc, "bug")
        .await
        .expect("effective field resolution should succeed");
    let state = fields
        .iter()
        .find(|f| f.name == "state")
        .expect("inherited enum field should resolve");
    let values: Vec<&str> = state
        .core_values
        .iter()
        .flatten()
        .chain(state.user_values.iter().flatten())
        .map(|ev| ev.value.as_str())
        .collect();

    assert!(
        values.contains(&"blocked"),
        "a value appended to the parent should be visible to the child on next resolution, \
         got {values:?}"
    );
}

#[tokio::test]
async fn test_unextended_schema_resolves_to_its_own_fields() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Standalone", &["one", "two"]).await;

    let fields = resolve_effective_fields(&svc, "standalone")
        .await
        .expect("resolution should succeed");
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();

    assert!(names.contains(&"one") && names.contains(&"two"));
    assert_eq!(
        persisted_extends_target(&svc, "standalone").await,
        None,
        "an unextended schema declares no extends edge"
    );
}

/// Pins the single-source-of-truth property this consolidation establishes:
/// `resolve_effective_fields` (this module, via the private `load_parent_map`
/// helper) and `NodeService::resolve_field_owners` (`services::node_service`,
/// via `resolve_type_chain`) are two independent call paths that both walk
/// the same `extends` chain and must resolve the exact same effective field
/// set for it. Before this consolidation they read the chain from two
/// different underlying sources (`get_all_schemas()`'s `extends` vs.
/// `get_extends_parent_map()`'s direct query) with
/// nothing guarding that the two stayed in agreement — a regression here
/// would mean the two walkers have silently diverged again.
#[tokio::test]
async fn test_resolve_effective_fields_agrees_with_resolve_field_owners_across_extends_chain() {
    let (svc, _tmp) = create_test_service().await;
    // Root's field carries attributes beyond just a name/type — `required`
    // and an enum vocabulary — so the equality check below has real surface
    // area to catch a divergence in anything other than which names resolve.
    handle_create_schema(
        &svc,
        json!({
            "name": "Root",
            "fields": [{
                "name": "root_field",
                "type": "enum",
                "protection": "user",
                "indexed": false,
                "required": true,
                "extensible": true,
                "coreValues": [{ "value": "open", "label": "Open" }]
            }]
        }),
    )
    .await
    .expect("root creation should succeed");
    handle_create_schema(
        &svc,
        json!({
            "name": "Mid",
            "extends": "root",
            "fields": [
                { "name": "mid_field", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("mid extends root should succeed");
    handle_create_schema(
        &svc,
        json!({
            "name": "Leaf",
            "extends": "mid",
            "fields": [
                { "name": "leaf_field", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("leaf extends mid should succeed");

    let via_schema_layer = resolve_effective_fields(&svc, "leaf")
        .await
        .expect("resolve_effective_fields should succeed");
    let (via_node_service, _owners, chain) = svc
        .resolve_field_owners("leaf")
        .await
        .expect("resolve_field_owners should succeed");

    let mut schema_layer_names: Vec<&str> =
        via_schema_layer.iter().map(|f| f.name.as_str()).collect();
    let mut node_service_names: Vec<&str> =
        via_node_service.iter().map(|f| f.name.as_str()).collect();
    schema_layer_names.sort_unstable();
    node_service_names.sort_unstable();

    assert_eq!(
        schema_layer_names,
        vec!["leaf_field", "mid_field", "root_field"],
        "sanity: the full 3-level chain's fields should all resolve"
    );
    assert_eq!(
        schema_layer_names, node_service_names,
        "resolve_effective_fields (schema layer, load_parent_map) and \
         resolve_field_owners (NodeService, resolve_type_chain) must resolve \
         the exact same effective FIELD NAME set for the same extends chain — \
         they are two independent walkers over what must be the same edges"
    );
    assert_eq!(
        chain,
        vec!["leaf", "mid", "root"],
        "resolve_field_owners's own chain, nearest-first, should match the \
         extends edges load_parent_map resolves against"
    );

    // Name agreement alone would miss a divergence in anything ELSE a
    // resolved field carries (field_type, protection, required, indexed,
    // core_values, ...) — e.g. one path picking up a same-named field from a
    // different chain scope than the other, which the name-only check above
    // cannot distinguish from a genuine match. Compare every attribute via
    // each field's own serialized form: `SchemaField` doesn't derive
    // `PartialEq` (it lives in `nodespace-types`, shared far more broadly
    // than this test), so this reuses `Serialize` instead of adding one just
    // for this assertion, and it automatically covers any field added to
    // `SchemaField` later with no change needed here.
    fn sorted_field_json(fields: &[SchemaField]) -> Vec<serde_json::Value> {
        let mut values: Vec<serde_json::Value> = fields
            .iter()
            .map(|f| serde_json::to_value(f).expect("SchemaField should serialize"))
            .collect();
        values.sort_by(|a, b| {
            a.get("name")
                .and_then(serde_json::Value::as_str)
                .cmp(&b.get("name").and_then(serde_json::Value::as_str))
        });
        values
    }

    assert_eq!(
        sorted_field_json(&via_schema_layer),
        sorted_field_json(&via_node_service),
        "resolve_effective_fields and resolve_field_owners must agree on every \
         attribute of each resolved field, not merely which names resolve — a \
         match on names alone could still hide the two paths disagreeing on \
         field_type/protection/required/core_values/etc."
    );
}

// ============================================================================
// ADR-078 write-time collision enforcement: add_fields-only updates, and
// relationships (both create_schema and update_schema)
// ============================================================================

fn widget_relationship(name: &str, target: &str, reverse_name: &str) -> serde_json::Value {
    json!({
        "name": name,
        "targetType": target,
        "direction": "out",
        "cardinality": "many",
        "reverseName": reverse_name,
        "reverseCardinality": "one"
    })
}

#[tokio::test]
async fn test_add_fields_only_call_rejects_a_redeclared_inherited_field() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("bug extends ticket should succeed");

    // A SECOND, separate call — with no `extends` key at all — must still be
    // checked against the parent's effective field set.
    // `validate_no_field_redeclaration` was previously only reached from
    // schema creation with `extends` and from re-targeting `extends` on
    // update; a plain `add_fields`-only call on an already-extending schema
    // skipped it entirely and could silently shadow an inherited field.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "add_fields": [
                { "name": "status", "type": "number", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    let err = result.expect_err(
        "an add_fields-only call must reject a field already declared by the extends chain",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("status") && msg.contains("additive"),
        "error should name the field and the additive-only rule: {msg}"
    );
}

#[tokio::test]
async fn test_add_fields_only_call_rejects_a_field_inherited_from_a_grandparent() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Root", &["shared"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Mid", "extends": "root", "fields": [] }),
    )
    .await
    .expect("mid extends root should succeed");
    handle_create_schema(
        &svc,
        json!({ "name": "Leaf", "extends": "mid", "fields": [] }),
    )
    .await
    .expect("leaf extends mid should succeed");

    // The collision is two levels up, so this only fails if the add_fields-only
    // ancestor check resolves the full effective set rather than just the
    // immediate parent's own directly-declared fields.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "leaf",
            "add_fields": [
                { "name": "shared", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    let err =
        result.expect_err("an add_fields-only grandparent field collision should be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("shared") && msg.contains("additive"),
        "error should name the colliding field and the additive-only rule — otherwise this test \
         can't tell a real grandparent-chain check from one that silently degraded to \
         immediate-parent-only and happened to fail for an unrelated reason: {msg}"
    );
    // "root" is the actual DECLARING schema — "mid" merely inherits it
    // without redeclaring. The error must name the true owner (via
    // `resolve_field_owners`'s owner map), not the immediate parent
    // unconditionally.
    assert!(
        msg.contains("root") && !msg.contains("'mid'"),
        "error should blame the schema that actually declares 'shared' (root), not the \
         immediate parent (mid) it's merely inherited through: {msg}"
    );
}

#[tokio::test]
async fn test_add_fields_only_call_still_allows_a_genuinely_new_field() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("bug extends ticket should succeed");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "add_fields": [
                { "name": "severity", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "a non-colliding field added via an add_fields-only call should still be accepted: \
         {result:?}"
    );
}

#[tokio::test]
async fn test_add_fields_call_that_also_retargets_extends_is_checked_against_the_new_parent_not_the_old_one(
) {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Old Parent", &["status"]).await;
    create_base_schema(&svc, "New Parent", &["other_field"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Child", "extends": "old-parent", "fields": [] }),
    )
    .await
    .expect("child extends old_parent should succeed");

    // A single call that BOTH adds a field colliding with the OLD parent AND
    // re-targets `extends` onto a NEW, non-colliding parent must succeed:
    // by the time this call finishes, "child" no longer extends
    // "old-parent", so "status" is no longer inherited from anywhere. This
    // is the case the `params.extends.is_some()` skip in the `add_fields`
    // ancestor gate exists for — the `extends` re-target block re-checks the
    // fully-merged field list against the NEW parent instead.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "child",
            "extends": "new-parent",
            "add_fields": [
                { "name": "status", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "adding a field colliding only with the OLD parent, while re-targeting extends onto a \
         non-colliding NEW parent in the same call, should succeed: {result:?}"
    );
    assert_eq!(
        persisted_extends_target(&svc, "child").await.as_deref(),
        Some("new-parent"),
        "the extends edge should now point at the new parent"
    );
}

#[tokio::test]
async fn test_add_fields_call_that_also_retargets_extends_still_rejects_a_collision_with_the_new_parent(
) {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Old Parent", &["a"]).await;
    create_base_schema(&svc, "New Parent", &["shared"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Child", "extends": "old-parent", "fields": [] }),
    )
    .await
    .expect("child extends old_parent should succeed");

    // The flip side of the test above: a field colliding with the NEW parent
    // must still be rejected, even though the collision has nothing to do
    // with the OLD parent this call is moving away from.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "child",
            "extends": "new-parent",
            "add_fields": [
                { "name": "shared", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    let err = result.expect_err(
        "a field colliding with the NEW parent must be rejected even when combined with an \
         extends re-target in the same call",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("shared") && msg.contains("additive"),
        "error should name the colliding field and the additive-only rule: {msg}"
    );
}

#[tokio::test]
async fn test_extends_retarget_rejects_a_field_inherited_from_the_new_parents_grandparent() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Root", &["shared"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "New Parent", "extends": "root", "fields": [] }),
    )
    .await
    .expect("new_parent extends root should succeed");
    create_base_schema(&svc, "Old Parent", &["a"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Child", "extends": "old-parent", "fields": [] }),
    )
    .await
    .expect("child extends old_parent should succeed");

    // The collision is two levels up the NEW parent's chain — "new-parent"
    // itself declares no fields, only inherits "shared" from "root" — so
    // this only fails if the re-target gate's `validate_no_field_redeclaration`
    // call resolves the new parent's full effective set rather than just its
    // own directly-declared fields. It also only tells correct blame from
    // buggy blame at THIS call site if the assertion below checks that the
    // error names "root", not "new-parent": a wrong-blame regression here
    // would still name a real schema (just the wrong one) and could
    // otherwise hide behind this test's field/additive-only checks alone.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "child",
            "extends": "new-parent",
            "add_fields": [
                { "name": "shared", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    let err = result.expect_err(
        "a field colliding with the NEW parent's grandparent must be rejected on re-target",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("shared") && msg.contains("additive"),
        "error should name the colliding field and the additive-only rule: {msg}"
    );
    // "root" is the actual DECLARING schema — "new-parent" merely inherits
    // it without redeclaring. The error must name the true owner (via
    // `resolve_field_owners`'s owner map), not the immediate new parent
    // unconditionally.
    assert!(
        msg.contains("root") && !msg.contains("'new-parent'"),
        "error should blame the schema that actually declares 'shared' (root), not the \
         immediate new parent (new_parent) it's merely inherited through: {msg}"
    );
}

#[tokio::test]
async fn test_create_schema_rejects_a_relationship_colliding_with_an_inherited_relationship() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(&svc, json!({ "name": "Widget", "fields": [] }))
        .await
        .expect("widget schema should be created");
    handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [],
            "relationships": [widget_relationship("widgets", "widget", "tickets")]
        }),
    )
    .await
    .expect("ticket schema should be created");

    // `resolve_relationships`'s own doc comment claims "nearest-first,
    // first-declared wins" on a name collision, but before this fix no write
    // path actually rejected the collision at write time — only reserved
    // built-in names and dangling targets were checked.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "extends": "ticket",
            "fields": [],
            "relationships": [widget_relationship("widgets", "widget", "bugs")]
        }),
    )
    .await;

    let err = result.expect_err(
        "a relationship name colliding with one the extends chain already declares must be \
         rejected",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("widgets") && msg.contains("additive"),
        "error should name the relationship and the additive-only rule: {msg}"
    );
}

#[tokio::test]
async fn test_base_type_cannot_add_a_field_a_subtype_declares() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "extends": "ticket",
            "fields": [
                { "name": "severity", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("bug extends ticket should succeed");

    let err = handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "add_fields": [
                { "name": "severity", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect_err("a base type must not add a field name its subtype declares");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("severity") && msg.contains("bug") && msg.contains("additive"),
        "error should name the field and the subtype: {msg}"
    );

    handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "add_fields": [
                { "name": "priority", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("an unclaimed name is still accepted");
}

#[tokio::test]
async fn test_base_type_cannot_add_a_relationship_a_subtype_declares() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(&svc, json!({ "name": "Widget", "fields": [] }))
        .await
        .expect("widget schema should be created");
    handle_create_schema(&svc, json!({ "name": "Ticket", "fields": [] }))
        .await
        .expect("ticket schema should be created");
    handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "extends": "ticket",
            "fields": [],
            "relationships": [widget_relationship("widgets", "widget", "bugs")]
        }),
    )
    .await
    .expect("bug extends ticket should succeed");

    let err = handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "add_relationships": [widget_relationship("widgets", "widget", "tickets")]
        }),
    )
    .await
    .expect_err("a base type must not add a relationship name its subtype declares");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("widgets") && msg.contains("bug") && msg.contains("additive"),
        "error should name the relationship and the subtype: {msg}"
    );
}

#[tokio::test]
async fn test_add_relationships_only_call_rejects_a_redeclared_inherited_relationship() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(&svc, json!({ "name": "Widget", "fields": [] }))
        .await
        .expect("widget schema should be created");
    handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [],
            "relationships": [widget_relationship("widgets", "widget", "tickets")]
        }),
    )
    .await
    .expect("ticket schema should be created");
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("bug extends ticket should succeed");

    // A SECOND, separate call — with no `extends` key — must still be
    // checked against the ancestor chain's effective relationship set.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "add_relationships": [widget_relationship("widgets", "widget", "bugs")]
        }),
    )
    .await;

    let err = result.expect_err(
        "an add_relationships-only call must reject a relationship already declared by the \
         extends chain",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("widgets") && msg.contains("additive"),
        "error should name the relationship and the additive-only rule: {msg}"
    );
}

#[tokio::test]
async fn test_add_relationships_only_call_rejects_a_relationship_inherited_from_a_grandparent() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(&svc, json!({ "name": "Widget", "fields": [] }))
        .await
        .expect("widget schema should be created");
    handle_create_schema(
        &svc,
        json!({
            "name": "Root",
            "fields": [],
            "relationships": [widget_relationship("widgets", "widget", "roots")]
        }),
    )
    .await
    .expect("root schema should be created");
    handle_create_schema(
        &svc,
        json!({ "name": "Mid", "extends": "root", "fields": [] }),
    )
    .await
    .expect("mid extends root should succeed");
    handle_create_schema(
        &svc,
        json!({ "name": "Leaf", "extends": "mid", "fields": [] }),
    )
    .await
    .expect("leaf extends mid should succeed");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "leaf",
            "add_relationships": [widget_relationship("widgets", "widget", "leaves")]
        }),
    )
    .await;

    let err = result.expect_err(
        "an add_relationships-only grandparent relationship collision should be rejected",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("widgets") && msg.contains("additive"),
        "error should name the colliding relationship and the additive-only rule — otherwise \
         this test can't tell a real grandparent-chain check from one that silently degraded \
         to immediate-parent-only and happened to fail for an unrelated reason: {msg}"
    );
    // "root" is the actual DECLARING schema — "mid" merely inherits it
    // without redeclaring. The error must name the true owner (via
    // `resolve_relationships`'s owner map), not the immediate parent
    // unconditionally.
    assert!(
        msg.contains("root") && !msg.contains("'mid'"),
        "error should blame the schema that actually declares 'widgets' (root), not the \
         immediate parent (mid) it's merely inherited through: {msg}"
    );
}

#[tokio::test]
async fn test_add_relationships_only_call_still_allows_a_genuinely_new_relationship() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(&svc, json!({ "name": "Widget", "fields": [] }))
        .await
        .expect("widget schema should be created");
    handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [],
            "relationships": [widget_relationship("widgets", "widget", "tickets")]
        }),
    )
    .await
    .expect("ticket schema should be created");
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("bug extends ticket should succeed");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "add_relationships": [widget_relationship("gadgets", "widget", "bug_gadgets")]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "a non-colliding relationship added via an add_relationships-only call should still be \
         accepted: {result:?}"
    );
    // The declaration write is a full replace, and the parent is not among
    // the schema's `relationships`: it has to be written back with them.
    assert_eq!(
        persisted_extends_target(&svc, "bug").await.as_deref(),
        Some("ticket"),
        "adding a relationship must not clear the extends edge"
    );

    handle_update_schema(
        &svc,
        json!({ "schema_id": "bug", "remove_relationships": ["gadgets"] }),
    )
    .await
    .expect("removing the relationship should succeed");
    let bug = svc.get_schema_node("bug").await.unwrap().unwrap();
    assert!(bug.relationships.is_empty());
    assert_eq!(
        bug.extends.as_deref(),
        Some("ticket"),
        "removing a relationship must not clear the extends edge"
    );
}

/// The declaration write is a full replace, so a list that leaves the parent
/// out (a schema's `relationships` does) would delete the `extends` edge. The
/// write refuses it: a parent is re-targeted, never cleared.
#[tokio::test]
async fn test_a_declaration_write_that_drops_the_parent_is_refused() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;
    create_base_schema(&svc, "Incident", &["impact"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("bug extends ticket should succeed");

    let bug = svc.get_schema_node("bug").await.unwrap().unwrap();
    let err = svc
        .set_schema_relationships("bug", &bug.relationships)
        .await
        .expect_err("a declaration set without the parent must be refused");
    assert!(err.to_string().contains("extends"), "{err}");
    assert_eq!(
        persisted_extends_target(&svc, "bug").await.as_deref(),
        Some("ticket")
    );

    // The full set, parent included, is accepted, and may re-target it.
    svc.set_schema_relationships("bug", &crate::models::schema_node::to_declarations(&bug))
        .await
        .expect("the full declaration set is accepted");
    svc.set_schema_relationships("bug", &[extends_chain::extends_declaration("incident")])
        .await
        .expect("re-targeting the parent is accepted");
    assert_eq!(
        persisted_extends_target(&svc, "bug").await.as_deref(),
        Some("incident")
    );
}

#[tokio::test]
async fn test_extends_retarget_rejects_a_relationship_colliding_with_the_new_parent() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(&svc, json!({ "name": "Widget", "fields": [] }))
        .await
        .expect("widget schema should be created");
    handle_create_schema(
        &svc,
        json!({
            "name": "Alpha",
            "fields": [],
            "relationships": [widget_relationship("widgets", "widget", "alphas")]
        }),
    )
    .await
    .expect("alpha schema should be created");
    handle_create_schema(&svc, json!({ "name": "Beta", "fields": [] }))
        .await
        .expect("beta schema should be created");
    handle_create_schema(
        &svc,
        json!({
            "name": "Child",
            "extends": "beta",
            "fields": [],
            "relationships": [widget_relationship("widgets", "widget", "children")]
        }),
    )
    .await
    .expect("child extending beta, declaring its own 'widgets' relationship, should succeed");

    // Re-targeting onto alpha — which already declares 'widgets' — must be
    // rejected even though `add_relationships` isn't part of this call: the
    // collision is between the schema's EXISTING own relationship and the
    // new parent's, checked with the same fully-merged-list posture the
    // field redeclaration check already uses for a re-target.
    let result =
        handle_update_schema(&svc, json!({ "schema_id": "child", "extends": "alpha" })).await;

    let err = result.expect_err(
        "retargeting extends onto a parent that already declares a relationship this schema \
         owns must be rejected",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("widgets") && msg.contains("additive"),
        "error should name the colliding relationship and the additive-only rule: {msg}"
    );
}

#[tokio::test]
async fn test_remove_relationships_cannot_clear_extends() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(&svc, json!({ "name": "Widget", "fields": [] }))
        .await
        .expect("widget schema should be created");
    handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [],
            "relationships": [widget_relationship("widgets", "widget", "tickets")]
        }),
    )
    .await
    .expect("ticket schema should be created");
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("bug extends ticket should succeed");

    // `remove_relationships` is a generic by-name removal over the same
    // relationship-table-backed declaration list `extends` is stored in.
    // Naming it here must not be a back door around
    // `UpdateSchemaParams::extends`'s documented contract that the edge can
    // be re-targeted but never cleared — even when paired with an addition
    // that would only be legal once detached, the whole call must be
    // rejected before anything is persisted.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "remove_relationships": ["extends"],
            "add_relationships": [widget_relationship("widgets", "widget", "bugs")]
        }),
    )
    .await;

    let err = result.expect_err("remove_relationships: [\"extends\"] must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("extends") && msg.contains("remove_relationships"),
        "error should name the relationship and explain it can't be removed this way: {msg}"
    );
    assert_eq!(
        persisted_extends_target(&svc, "bug").await.as_deref(),
        Some("ticket"),
        "a rejected call must leave the extends edge untouched"
    );
}

#[tokio::test]
async fn test_remove_relationships_cannot_clear_extends_via_reverse_name() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("bug extends ticket should succeed");

    // The reverse spelling must be rejected too — `extended_by` names the
    // same type-system edge from the other end.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "remove_relationships": ["extended_by"]
        }),
    )
    .await;

    let err = result.expect_err("remove_relationships: [\"extended_by\"] must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("extended_by"),
        "error should name the rejected reverse spelling: {msg}"
    );
    assert_eq!(
        persisted_extends_target(&svc, "bug").await.as_deref(),
        Some("ticket"),
        "a rejected call must leave the extends edge untouched"
    );
}

#[tokio::test]
async fn test_remove_relationships_cannot_clear_extends_via_add_fields_collision() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("bug extends ticket should succeed");

    // Same attempted back door on the field path: pairing the (rejected)
    // `extends` removal with an `add_fields` entry that would only be legal
    // once detached from "ticket" must not somehow let the removal through.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "remove_relationships": ["extends"],
            "add_fields": [
                { "name": "status", "type": "number", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    let err = result.expect_err("remove_relationships: [\"extends\"] must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("extends") && msg.contains("remove_relationships"),
        "error should name the relationship and explain it can't be removed this way: {msg}"
    );
    assert_eq!(
        persisted_extends_target(&svc, "bug").await.as_deref(),
        Some("ticket"),
        "a rejected call must leave the extends edge untouched"
    );
}

#[tokio::test]
async fn test_remove_relationships_rejects_a_builtin_structural_name() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(&svc, json!({ "name": "Widget", "fields": [] }))
        .await
        .expect("widget schema should be created");

    // Built-in structural relationships (`has_child`, …) are never stored as
    // declarations, so naming one here would otherwise be a silent no-op.
    // Reject it instead, the same way `add_relationships` rejects a
    // hand-declared relationship using a built-in name.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "widget",
            "remove_relationships": ["has_child"]
        }),
    )
    .await;

    let err = result.expect_err("remove_relationships: [\"has_child\"] must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("has_child") && msg.contains("reserved"),
        "error should name the reserved built-in and explain why: {msg}"
    );
}

/// `ticket` declares `widgets`; `bug` extends it and declares `owner` itself.
async fn ticket_and_bug_with_relationships(svc: &Arc<NodeService>) {
    handle_create_schema(svc, json!({ "name": "Widget", "fields": [] }))
        .await
        .expect("widget schema should be created");
    handle_create_schema(
        svc,
        json!({
            "name": "Ticket",
            "fields": [],
            "relationships": [widget_relationship("widgets", "widget", "tickets")]
        }),
    )
    .await
    .expect("ticket schema should be created");
    handle_create_schema(
        svc,
        json!({
            "name": "Bug",
            "extends": "ticket",
            "fields": [],
            "relationships": [widget_relationship("owner", "widget", "owned_bugs")]
        }),
    )
    .await
    .expect("bug extends ticket should succeed");
}

#[tokio::test]
async fn test_remove_relationships_rejects_an_inherited_name_naming_its_owner() {
    let (svc, _tmp) = create_test_service().await;
    ticket_and_bug_with_relationships(&svc).await;

    // A schema's definition lists inherited relationships, so this is the
    // removal an agent actually attempts; it used to remove nothing, silently.
    let err = handle_update_schema(
        &svc,
        json!({ "schema_id": "bug", "remove_relationships": ["widgets"] }),
    )
    .await
    .expect_err("removing an inherited relationship from the child must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("widgets") && msg.contains("inherited") && msg.contains("ticket"),
        "error should say the relationship is inherited and name the declaring schema: {msg}"
    );

    let ticket = svc.get_schema_node("ticket").await.unwrap().unwrap();
    assert!(
        ticket.relationships.iter().any(|r| r.name == "widgets"),
        "the ancestor's declaration must be untouched"
    );
}

#[tokio::test]
async fn test_remove_relationships_rejects_an_undeclared_name_listing_own_names() {
    let (svc, _tmp) = create_test_service().await;
    ticket_and_bug_with_relationships(&svc).await;

    let err = handle_update_schema(
        &svc,
        json!({ "schema_id": "bug", "remove_relationships": ["ownr"] }),
    )
    .await
    .expect_err("removing an undeclared relationship must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("ownr") && msg.contains("owner") && !msg.contains("widgets"),
        "error should name the missing relationship and list only the schema's own: {msg}"
    );
}

/// The rejection happens before any mutation: a list mixing a removable own
/// name with an inherited one removes neither.
#[tokio::test]
async fn test_remove_relationships_mixed_list_is_rejected_whole() {
    let (svc, _tmp) = create_test_service().await;
    ticket_and_bug_with_relationships(&svc).await;

    handle_update_schema(
        &svc,
        json!({ "schema_id": "bug", "remove_relationships": ["owner", "widgets"] }),
    )
    .await
    .expect_err("a list containing an inherited name must be rejected");

    let bug = svc.get_schema_node("bug").await.unwrap().unwrap();
    assert!(
        bug.relationships.iter().any(|r| r.name == "owner"),
        "the own relationship in the rejected list must not have been removed"
    );
}

#[tokio::test]
async fn test_remove_relationships_still_removes_an_own_declaration() {
    let (svc, _tmp) = create_test_service().await;
    ticket_and_bug_with_relationships(&svc).await;

    let result = handle_update_schema(
        &svc,
        json!({ "schema_id": "bug", "remove_relationships": ["owner"] }),
    )
    .await
    .expect("removing an own relationship must succeed");
    assert_eq!(result["relationshipsRemoved"], json!(1), "{result}");

    let bug = svc.get_schema_node("bug").await.unwrap().unwrap();
    assert!(!bug.relationships.iter().any(|r| r.name == "owner"));
}

// ============================================================================
// ADR-078 write-time collision enforcement: cross-domain (field vs.
// relationship) redeclaration
// ============================================================================

#[tokio::test]
async fn test_create_schema_field_colliding_with_inherited_relationship_rejected() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [],
            "relationships": [widget_relationship("widgets", "widget", "tickets")]
        }),
    )
    .await
    .expect("ticket schema should be created");

    // "widgets" is a RELATIONSHIP on the ancestor; declaring it as a FIELD
    // here must be rejected just as readily as declaring it as another
    // relationship would be.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "extends": "ticket",
            "fields": [
                { "name": "widgets", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    let err =
        result.expect_err("a field name colliding with an inherited relationship must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("widgets") && msg.contains("additive"),
        "error should name the colliding name and the additive-only rule: {msg}"
    );
}

#[tokio::test]
async fn test_create_schema_relationship_colliding_with_inherited_field_rejected() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    create_base_schema(&svc, "Ticket", &["status"]).await;

    // "status" is a FIELD on the ancestor; declaring it as a RELATIONSHIP
    // here must be rejected just as readily as declaring it as another
    // field would be.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "extends": "ticket",
            "fields": [],
            "relationships": [widget_relationship("status", "widget", "bugs")]
        }),
    )
    .await;

    let err =
        result.expect_err("a relationship name colliding with an inherited field must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("status") && msg.contains("additive"),
        "error should name the colliding name and the additive-only rule: {msg}"
    );
}

#[tokio::test]
async fn test_add_fields_only_call_rejects_a_field_colliding_with_an_inherited_relationship() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [],
            "relationships": [widget_relationship("widgets", "widget", "tickets")]
        }),
    )
    .await
    .expect("ticket schema should be created");
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("bug extends ticket should succeed");

    // A SECOND, separate call — with no `extends` key — must still be
    // checked against the ancestor chain's effective RELATIONSHIP set, not
    // just its field set.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "add_fields": [
                { "name": "widgets", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    let err = result.expect_err(
        "an add_fields-only call must reject a field colliding with an inherited relationship",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("widgets") && msg.contains("additive"),
        "error should name the colliding name and the additive-only rule: {msg}"
    );
}

#[tokio::test]
async fn test_add_relationships_only_call_rejects_a_relationship_colliding_with_an_inherited_field()
{
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    create_base_schema(&svc, "Ticket", &["status"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("bug extends ticket should succeed");

    // A SECOND, separate call — with no `extends` key — must still be
    // checked against the ancestor chain's effective FIELD set, not just its
    // relationship set.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "add_relationships": [widget_relationship("status", "widget", "bugs")]
        }),
    )
    .await;

    let err = result.expect_err(
        "an add_relationships-only call must reject a relationship colliding with an inherited \
         field",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("status") && msg.contains("additive"),
        "error should name the colliding name and the additive-only rule: {msg}"
    );
}

#[tokio::test]
async fn test_extends_retarget_rejects_a_field_colliding_with_the_new_parents_relationship() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Alpha",
            "fields": [],
            "relationships": [widget_relationship("widgets", "widget", "alphas")]
        }),
    )
    .await
    .expect("alpha schema should be created");
    handle_create_schema(&svc, json!({ "name": "Beta", "fields": [] }))
        .await
        .expect("beta schema should be created");
    handle_create_schema(
        &svc,
        json!({
            "name": "Child",
            "extends": "beta",
            "fields": [
                { "name": "widgets", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("child extending beta, declaring its own 'widgets' field, should succeed");

    // Re-targeting onto alpha — which declares 'widgets' as a RELATIONSHIP —
    // must be rejected even though the collision is cross-domain (this
    // schema's own FIELD vs. the new parent's relationship).
    let result =
        handle_update_schema(&svc, json!({ "schema_id": "child", "extends": "alpha" })).await;

    let err = result.expect_err(
        "retargeting extends onto a parent that declares a relationship colliding with this \
         schema's own field must be rejected",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("widgets") && msg.contains("additive"),
        "error should name the colliding name and the additive-only rule: {msg}"
    );
}

#[tokio::test]
async fn test_extends_retarget_is_not_falsely_rejected_by_the_schemas_own_extends_bookkeeping_row()
{
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "OldParent", &[]).await;
    // "extends" is not a reserved core property — only RELATIONSHIP
    // declarations reject that name (it is NodeSpace's own type-system
    // bookkeeping name, synthesized from the schema's `extends` key rather
    // than declared directly). An ordinary field named "extends" is legal.
    create_base_schema(&svc, "NewParent", &["extends"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Child", "extends": "oldparent", "fields": [] }),
    )
    .await
    .expect("child extending oldparent should succeed");

    // Child's own `relationships` list now carries the synthesized "extends"
    // bookkeeping row targeting oldparent — it is not replaced with the new
    // parent's until after the redeclaration checks run. Re-targeting to
    // newparent must not compare that internal bookkeeping row against
    // newparent's ordinary field also named "extends": it is not a real
    // relationship declaration and must never be treated as one.
    let result = handle_update_schema(
        &svc,
        json!({ "schema_id": "child", "extends": "newparent" }),
    )
    .await;

    assert!(
        result.is_ok(),
        "an extends re-target must not be rejected by comparing the schema's own internal \
         extends bookkeeping relationship row against an ordinary field the new parent \
         happens to name \"extends\": {result:?}"
    );
}

// ============================================================================
// ADR-078 write-time collision enforcement: same-schema (no extends at all)
// field/relationship collision
// ============================================================================

#[tokio::test]
async fn test_create_schema_rejects_a_field_and_relationship_sharing_a_name_with_no_extends() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;

    // No extends anywhere — the collision is between this schema's OWN
    // field and its OWN relationship, declared in the same call.
    let result = handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "fields": [
                { "name": "owner", "type": "text", "protection": "user", "indexed": false }
            ],
            "relationships": [widget_relationship("owner", "widget", "owned_bugs")]
        }),
    )
    .await;

    let err = result.expect_err(
        "a field and a relationship sharing a name on the same schema, with no extends \
         involved, must be rejected",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("owner"),
        "error should name the colliding name: {msg}"
    );
}

#[tokio::test]
async fn test_add_fields_rejects_a_name_already_used_by_an_existing_relationship_no_extends() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "fields": [],
            "relationships": [widget_relationship("owner", "widget", "owned_bugs")]
        }),
    )
    .await
    .expect("bug schema should be created");

    // No extends parent at all — the ancestor-chain check has nothing to
    // run against, so only the same-schema check can catch this.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "add_fields": [
                { "name": "owner", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    let err = result.expect_err(
        "add_fields must reject a name already used by this schema's own relationship, even \
         with no extends parent",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("owner"),
        "error should name the colliding name: {msg}"
    );
}

#[tokio::test]
async fn test_add_relationships_rejects_a_name_already_used_by_an_existing_field_no_extends() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    create_base_schema(&svc, "Bug", &["owner"]).await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "add_relationships": [widget_relationship("owner", "widget", "owned_bugs")]
        }),
    )
    .await;

    let err = result.expect_err(
        "add_relationships must reject a name already used by this schema's own field, even \
         with no extends parent",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("owner"),
        "error should name the colliding name: {msg}"
    );
}

#[tokio::test]
async fn test_add_fields_and_add_relationships_in_the_same_call_rejects_a_shared_name() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    create_base_schema(&svc, "Bug", &[]).await;

    // Neither `add_fields` nor `add_relationships` collides with anything
    // that exists BEFORE this call — the collision is between the two new
    // declarations, both introduced in the SAME request. Only checking the
    // final merged state (after both are folded in) catches this.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "add_fields": [
                { "name": "owner", "type": "text", "protection": "user", "indexed": false }
            ],
            "add_relationships": [widget_relationship("owner", "widget", "owned_bugs")]
        }),
    )
    .await;

    let err = result.expect_err(
        "an add_fields and add_relationships pair introducing the same name in one call must \
         be rejected",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("owner"),
        "error should name the colliding name: {msg}"
    );
}

// ============================================================================
// ADR-078 write-time collision enforcement: rename_fields destination names
// ============================================================================

#[tokio::test]
async fn test_rename_fields_rejects_a_destination_colliding_with_an_inherited_relationship() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [],
            "relationships": [widget_relationship("owner", "widget", "owned_tickets")]
        }),
    )
    .await
    .expect("ticket schema should be created");
    handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "extends": "ticket",
            "fields": [
                { "name": "notes", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("bug extends ticket should succeed");

    // Without an ancestor-chain check on the rename path, this previously
    // succeeded with no error, silently shadowing ticket's inherited
    // relationship — exactly the ambiguity ADR-078 exists to prevent.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "rename_fields": [{ "from": "notes", "to": "owner" }]
        }),
    )
    .await;

    let err = result.expect_err(
        "renaming a field to a name an ancestor already declares as a relationship must be \
         rejected, not silently succeed",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("owner"),
        "error should name the colliding destination: {msg}"
    );

    // Confirm the rename genuinely did not apply.
    let schema = svc
        .get_schema_node("bug")
        .await
        .unwrap()
        .expect("bug schema should still exist");
    assert!(
        schema.fields.iter().any(|f| f.name == "notes"),
        "field should still be named 'notes' after the rejected rename: {:?}",
        schema.fields
    );
}

#[tokio::test]
async fn test_rename_fields_rejects_a_destination_colliding_with_an_existing_relationship_before_migrating(
) {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "fields": [
                { "name": "notes", "type": "text", "protection": "user", "indexed": false }
            ],
            "relationships": [widget_relationship("owner", "widget", "owned_bugs")]
        }),
    )
    .await
    .expect("bug schema should be created");

    // Without a pre-Phase-1 check, `rename_schema_field` would migrate every
    // node's data and rewrite the schema definition BEFORE the end-of-call
    // same-schema collision check ran — a rejection that looks like nothing
    // happened, but the rename would already be durably applied.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "rename_fields": [{ "from": "notes", "to": "owner" }]
        }),
    )
    .await;

    let err = result.expect_err(
        "renaming a field to a name this schema's own relationship already uses must be \
         rejected before any data migrates, not accepted and only caught afterward",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("owner"),
        "error should name the colliding destination: {msg}"
    );

    // The critical assertion: no partial write. The field must still exist
    // under its original name.
    let schema = svc
        .get_schema_node("bug")
        .await
        .unwrap()
        .expect("bug schema should still exist");
    assert!(
        schema.fields.iter().any(|f| f.name == "notes"),
        "field should still be named 'notes' — the rename must not have partially applied: {:?}",
        schema.fields
    );
}

#[tokio::test]
async fn test_rename_fields_still_allows_a_genuinely_new_destination_name() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [],
            "relationships": [widget_relationship("owner", "widget", "owned_tickets")]
        }),
    )
    .await
    .expect("ticket schema should be created");
    handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "extends": "ticket",
            "fields": [
                { "name": "notes", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("bug extends ticket should succeed");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "rename_fields": [{ "from": "notes", "to": "comments" }]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "renaming to a non-colliding destination should still succeed: {result:?}"
    );
}

#[tokio::test]
async fn test_rename_fields_rejects_a_destination_colliding_with_a_same_call_add_relationships() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "fields": [
                { "name": "notes", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("bug schema should be created");

    // "owner" doesn't exist anywhere before this call — the collision is
    // between the rename's destination and a relationship this SAME call
    // also adds. Combining a rename with other field/relationship changes in
    // one call is exactly what the agent-facing skill docs recommend, so
    // this shape is expected to be common, not an edge case.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "rename_fields": [{ "from": "notes", "to": "owner" }],
            "add_relationships": [widget_relationship("owner", "widget", "owned_bugs")]
        }),
    )
    .await;

    let err = result.expect_err(
        "a rename destination colliding with a relationship added in the SAME call must be \
         rejected before the rename migrates any data",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("owner"),
        "error should name the colliding destination: {msg}"
    );

    let schema = svc
        .get_schema_node("bug")
        .await
        .unwrap()
        .expect("bug schema should still exist");
    assert!(
        schema.fields.iter().any(|f| f.name == "notes"),
        "field should still be named 'notes' — the rename must not have partially applied: {:?}",
        schema.fields
    );
}

#[tokio::test]
async fn test_rename_fields_rejects_a_destination_colliding_with_a_same_call_add_fields() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Bug", &["notes"]).await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "rename_fields": [{ "from": "notes", "to": "extra" }],
            "add_fields": [
                { "name": "extra", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;

    let err = result.expect_err(
        "a rename destination colliding with a field added in the SAME call must be rejected \
         before the rename migrates any data",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("extra"),
        "error should name the colliding destination: {msg}"
    );

    let schema = svc
        .get_schema_node("bug")
        .await
        .unwrap()
        .expect("bug schema should still exist");
    assert!(
        schema.fields.iter().any(|f| f.name == "notes"),
        "field should still be named 'notes' — the rename must not have partially applied: {:?}",
        schema.fields
    );
}

#[tokio::test]
async fn test_rename_fields_checks_the_new_parent_when_combined_with_extends_retarget() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    create_base_schema(&svc, "OldParent", &[]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "NewParent",
            "fields": [],
            "relationships": [widget_relationship("owner", "widget", "owned_by_new_parent")]
        }),
    )
    .await
    .expect("new_parent schema should be created");
    handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "extends": "oldparent",
            "fields": [
                { "name": "notes", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("bug extends oldparent should succeed");

    // The collision is with new_parent's relationship, not oldparent's
    // (empty) declarations — the rename destination check must validate
    // against the parent this call is retargeting TO, not the one it's
    // leaving.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "rename_fields": [{ "from": "notes", "to": "owner" }],
            "extends": "newparent"
        }),
    )
    .await;

    let err = result.expect_err(
        "a rename destination colliding with the NEW parent (being retargeted to in the same \
         call) must be rejected before the rename migrates any data",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("owner"),
        "error should name the colliding destination: {msg}"
    );

    let schema = svc
        .get_schema_node("bug")
        .await
        .unwrap()
        .expect("bug schema should still exist");
    assert!(
        schema.fields.iter().any(|f| f.name == "notes"),
        "field should still be named 'notes' — the rename must not have partially applied: {:?}",
        schema.fields
    );
}

#[tokio::test]
async fn test_rename_fields_allows_a_destination_colliding_only_with_the_abandoned_old_parent() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "OldParent",
            "fields": [],
            "relationships": [widget_relationship("owner", "widget", "owned_by_old_parent")]
        }),
    )
    .await
    .expect("old_parent schema should be created");
    create_base_schema(&svc, "NewParent", &[]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "extends": "oldparent",
            "fields": [
                { "name": "notes", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("bug extends oldparent should succeed");

    // "owner" only collides with oldparent — the parent this call is
    // simultaneously LEAVING. Checking against it (rather than newparent,
    // which has no such collision) would wrongly reject an otherwise-valid
    // request.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "rename_fields": [{ "from": "notes", "to": "owner" }],
            "extends": "newparent"
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "a rename destination colliding only with the OLD parent being abandoned in the same \
         call must not be rejected: {result:?}"
    );
}

#[tokio::test]
async fn test_rename_fields_allows_a_destination_freed_by_the_same_calls_remove_relationships() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Widget", &[]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "fields": [
                { "name": "notes", "type": "text", "protection": "user", "indexed": false }
            ],
            "relationships": [widget_relationship("owner", "widget", "owned_bugs")]
        }),
    )
    .await
    .expect("bug schema should be created");

    // "owner" collides with bug's OWN relationship, but that relationship is
    // ALSO being removed by this same call — the destination check must see
    // relationships as they'll stand AFTER remove_relationships applies, not
    // the pre-call snapshot.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "remove_relationships": ["owner"],
            "rename_fields": [{ "from": "notes", "to": "owner" }]
        }),
    )
    .await;

    assert!(
        result.is_ok(),
        "a rename destination freed by this same call's remove_relationships must not be \
         rejected: {result:?}"
    );
}

#[tokio::test]
async fn test_rename_fields_combined_with_a_nonexistent_extends_target_does_not_migrate_data() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Bug", &["notes"]).await;

    // The rename destination check must not trust an unvalidated
    // `params.extends` target: a nonexistent schema resolves to an empty
    // ancestor chain rather than erroring (a missing schema "contributes
    // nothing" to chain resolution), so without validating the target
    // first, this would let the rename commit before the later
    // `validate_extends_target` call in the retarget block ever runs.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "rename_fields": [{ "from": "notes", "to": "comments" }],
            "extends": "does_not_exist"
        }),
    )
    .await;

    let err = result.expect_err(
        "a rename_fields call combined with a nonexistent extends target must be rejected",
    );
    let msg = format!("{err:?}");
    assert!(
        msg.contains("does_not_exist"),
        "error should name the invalid target: {msg}"
    );

    let schema = svc
        .get_schema_node("bug")
        .await
        .unwrap()
        .expect("bug schema should still exist");
    assert!(
        schema.fields.iter().any(|f| f.name == "notes"),
        "field should still be named 'notes' — the rename must not have partially applied \
         before the invalid extends target was caught: {:?}",
        schema.fields
    );
}

#[tokio::test]
async fn test_rename_fields_combined_with_a_self_extend_does_not_migrate_data() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Bug", &["notes"]).await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "rename_fields": [{ "from": "notes", "to": "comments" }],
            "extends": "bug"
        }),
    )
    .await;

    let err =
        result.expect_err("a rename_fields call combined with a self-extend must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("itself") || msg.to_lowercase().contains("cannot extend"),
        "error should describe the self-extend: {msg}"
    );

    let schema = svc
        .get_schema_node("bug")
        .await
        .unwrap()
        .expect("bug schema should still exist");
    assert!(
        schema.fields.iter().any(|f| f.name == "notes"),
        "field should still be named 'notes' — the rename must not have partially applied \
         before the self-extend was caught: {:?}",
        schema.fields
    );
}

#[tokio::test]
async fn test_rename_fields_combined_with_a_blank_extends_does_not_migrate_data() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Bug", &["notes"]).await;

    // A blank "extends" value must not be pre-filtered into "no retarget,
    // fall back to the old parent" — it is exactly the input
    // `validate_extends_target` itself rejects, and that rejection must
    // land before the rename is applied.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "rename_fields": [{ "from": "notes", "to": "comments" }],
            "extends": ""
        }),
    )
    .await;

    result.expect_err("a rename_fields call combined with a blank extends must be rejected");

    let schema = svc
        .get_schema_node("bug")
        .await
        .unwrap()
        .expect("bug schema should still exist");
    assert!(
        schema.fields.iter().any(|f| f.name == "notes"),
        "field should still be named 'notes' — the rename must not have partially applied \
         before the blank extends value was caught: {:?}",
        schema.fields
    );
}

#[tokio::test]
async fn test_display_only_rename_combined_with_an_invalid_extends_does_not_relabel() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "fields": [
                {
                    "name": "notes",
                    "type": "text",
                    "protection": "user",
                    "indexed": false,
                    "friendlyName": "Notes"
                }
            ]
        }),
    )
    .await
    .expect("bug schema should be created");

    // The batch contains ONLY a display-only rename (from == to, with
    // friendlyName) — no identity rename. The relabel
    // changes the stored definition too, so the invalid extends target must be
    // validated before it is applied here too, not just when the batch also
    // renames a field's name.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "bug",
            "rename_fields": [{ "from": "notes", "to": "notes", "friendlyName": "New Label" }],
            "extends": "does_not_exist"
        }),
    )
    .await;

    result.expect_err(
        "a display-only rename combined with an invalid extends target must be rejected",
    );

    let schema = svc
        .get_schema_node("bug")
        .await
        .unwrap()
        .expect("bug schema should still exist");
    let field = schema
        .fields
        .iter()
        .find(|f| f.name == "notes")
        .expect("notes field should still exist");
    assert_eq!(
        field.friendly_name, "Notes",
        "friendly_name must not have been changed before the invalid extends target was caught"
    );
}

// ============================================================================
// Concurrent schema-definition writers
//
// `handle_update_schema` and `update_schema_field_friendly_name` both build
// a whole new `fields` array from a schema they read, then overwrite the
// stored one. A rename committing between that read and that write must not
// be silently reverted: the rename has already rekeyed every instance's
// data, so a reverted definition would disagree with the data for the whole
// type. Either the second writer sees the rename, or it is rejected.
//
// Multi-thread runtime + spawned tasks: a current_thread `join!` never
// interleaves inside the window, so it would pass against the buggy code.
// ============================================================================

const RACE_ITERATIONS: usize = 50;

async fn create_race_schema(svc: &Arc<NodeService>, i: usize) -> String {
    let result = handle_create_schema(
        svc,
        json!({
            "name": format!("RaceType{i}"),
            "fields": [
                { "name": "priority", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("race schema creation failed");
    result["schemaId"]
        .as_str()
        .expect("schemaId missing")
        .to_string()
}

/// A rename that reported success must be what the stored definition says.
async fn assert_rename_survived(svc: &Arc<NodeService>, schema_id: &str, context: &str) {
    let schema = svc.get_schema_node(schema_id).await.unwrap().unwrap();
    let names: Vec<&str> = schema.fields.iter().map(|f| f.name.as_str()).collect();
    assert!(
        names.contains(&"urgency") && !names.contains(&"priority"),
        "{context}: rename reported success but the definition was reverted: {names:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_update_schema_cannot_revert_a_committed_rename() {
    let (svc, _tmp) = create_test_service().await;

    for i in 0..RACE_ITERATIONS {
        let schema_id = create_race_schema(&svc, i).await;

        let rename = tokio::spawn({
            let svc = Arc::clone(&svc);
            let schema_id = schema_id.clone();
            async move {
                svc.rename_schema_field(&schema_id, "priority", "urgency")
                    .await
            }
        });
        let update = tokio::spawn({
            let svc = Arc::clone(&svc);
            let schema_id = schema_id.clone();
            async move {
                handle_update_schema(
                    &svc,
                    json!({
                        "schema_id": schema_id,
                        "add_fields": [
                            { "name": "notes", "type": "text", "protection": "user", "indexed": false }
                        ]
                    }),
                )
                .await
            }
        });
        let rename = rename.await.unwrap();
        let update = update.await.unwrap();

        let schema = svc.get_schema_node(&schema_id).await.unwrap().unwrap();
        if rename.is_ok() {
            assert_rename_survived(&svc, &schema_id, &format!("iteration {i}")).await;
        }
        match update {
            Ok(_) => assert!(
                schema.fields.iter().any(|f| f.name == "notes"),
                "iteration {i}: add_fields reported success but 'notes' is missing"
            ),
            Err(e) => {
                assert!(
                    e.to_string().contains("changed concurrently"),
                    "iteration {i}: the only acceptable update_schema failure here is the \
                     concurrent-change rejection: {e}"
                );
                assert!(
                    !schema.fields.iter().any(|f| f.name == "notes"),
                    "iteration {i}: a rejected update_schema must write nothing"
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_friendly_name_update_cannot_revert_a_committed_rename() {
    let (svc, _tmp) = create_test_service().await;

    for i in 0..RACE_ITERATIONS {
        let schema_id = create_race_schema(&svc, i).await;

        let rename = tokio::spawn({
            let svc = Arc::clone(&svc);
            let schema_id = schema_id.clone();
            async move {
                svc.rename_schema_field(&schema_id, "priority", "urgency")
                    .await
            }
        });
        let relabel = tokio::spawn({
            let svc = Arc::clone(&svc);
            let schema_id = schema_id.clone();
            async move {
                svc.update_schema_field_friendly_name(&schema_id, "priority", "Importance")
                    .await
            }
        });
        let rename = rename.await.unwrap();
        let relabel = relabel.await.unwrap();

        if rename.is_ok() {
            assert_rename_survived(&svc, &schema_id, &format!("iteration {i}")).await;
        }
        // The other direction: a relabel that reported success must not be
        // reverted by the rename. It only succeeds if it ran first, so the
        // label now sits on whatever the field is called after the rename.
        match relabel {
            Ok(()) => {
                let schema = svc.get_schema_node(&schema_id).await.unwrap().unwrap();
                assert!(
                    schema
                        .fields
                        .iter()
                        .any(|f| f.friendly_name == "Importance"),
                    "iteration {i}: relabel reported success but its label was reverted: {:?}",
                    schema.fields
                );
            }
            Err(e) => assert!(
                e.to_string().contains("not found"),
                "iteration {i}: a relabel may only lose the race by finding the field \
                 already renamed: {e}"
            ),
        }
    }
}

// ============================================================================
// delete_node schema guard — core schemas, and schemas reached via the subtree
// ============================================================================
//
// The direct-target `extends` / declaration cases live in
// tests/it/schema_relationship_declarations_test.rs.

async fn delete_by_id(
    svc: &Arc<NodeService>,
    id: &str,
) -> Result<crate::models::DeleteResult, crate::services::NodeServiceError> {
    let node = svc
        .get_node(id)
        .await
        .expect("node lookup failed")
        .expect("node should exist");
    svc.delete_node(id, node.version).await
}

/// Create a text node and nest each schema under it, so deleting the text node
/// reaches the schemas through the `has_child` subtree rather than as the target.
///
/// A schema is always a root — every write path refuses to give one a parent —
/// so this can only be built by dropping the `structure_has_child_insert` trigger and
/// inserting the edge raw. It stands in for a database where the invariant was
/// somehow broken, which is what `delete_subtree_atomic`'s defensive scan over
/// the whole subtree is for.
async fn nest_schemas_under_text(svc: &Arc<NodeService>, schema_ids: &[&str]) -> String {
    use crate::services::{CreateNodeParams, InsertPositionOwned};

    let holder = svc
        .create_node_with_parent(CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: "holder".to_string(),
            parent_id: None,
            position: InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        })
        .await
        .expect("holder creation failed");
    let db = svc.store().write().await;
    db.execute("DROP TRIGGER structure_has_child_insert", ())
        .await
        .expect("dropping the structural-rule edge trigger failed");
    for (i, id) in schema_ids.iter().enumerate() {
        db.execute(
            "INSERT INTO relationship (id, in_node, out_node, relationship_type, properties, version, created_at, modified_at) \
             VALUES (?1, ?2, ?3, 'has_child', json_object('order', ?4), 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            libsql::params![uuid::Uuid::new_v4().to_string(), holder.clone(), *id, (i + 1) as f64],
        )
        .await
        .unwrap_or_else(|e| panic!("nesting {id} under the holder failed: {e}"));
    }
    holder
}

#[tokio::test]
async fn test_delete_core_schema_refused() {
    let (svc, _tmp) = create_test_service().await;

    let err = delete_by_id(&svc, "task")
        .await
        .expect_err("deleting a core schema must be refused");
    assert!(err.to_string().contains("schema_is_core"), "{err}");
    assert!(svc.get_node("task").await.unwrap().is_some());
}

#[tokio::test]
async fn test_delete_refused_when_subtree_contains_an_extended_schema() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("bug schema creation failed");
    let holder = nest_schemas_under_text(&svc, &["ticket"]).await;

    let err = delete_by_id(&svc, &holder)
        .await
        .expect_err("a subtree holding an extended schema must not be deletable");
    assert!(err.to_string().contains("schema_has_declarations"), "{err}");
    assert!(svc.get_node("ticket").await.unwrap().is_some());
    assert!(svc.get_node(&holder).await.unwrap().is_some());
}

#[tokio::test]
async fn test_delete_refused_when_subtree_contains_a_core_schema() {
    let (svc, _tmp) = create_test_service().await;
    let holder = nest_schemas_under_text(&svc, &["task"]).await;

    let err = delete_by_id(&svc, &holder)
        .await
        .expect_err("a subtree holding a core schema must not be deletable");
    assert!(err.to_string().contains("schema_is_core"), "{err}");
    assert!(svc.get_node("task").await.unwrap().is_some());
}

#[tokio::test]
async fn test_delete_allowed_when_subtree_holds_an_unreferenced_schema() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Ticket", &["status"]).await;
    let holder = nest_schemas_under_text(&svc, &["ticket"]).await;

    delete_by_id(&svc, &holder)
        .await
        .expect("a schema nothing depends on goes with its container");
    assert!(svc.get_node("ticket").await.unwrap().is_none());
}

// ============================================================================
// update_schema: re-declaring a field over existing instance values
// ============================================================================

/// Create a `Ticket` schema declaring `points` as a string.
async fn create_ticket_with_string_points(svc: &Arc<NodeService>) {
    handle_create_schema(
        svc,
        json!({
            "name": "Ticket",
            "fields": [
                { "name": "points", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("Ticket schema creation failed");
}

/// Create a node of `node_type` holding `points` in its own bucket.
async fn create_node_with_points(svc: &Arc<NodeService>, node_type: &str, points: Value) -> String {
    svc.create_node_with_parent(crate::services::CreateNodeParams {
        id: None,
        node_type: node_type.to_string(),
        content: "a ticket".to_string(),
        parent_id: None,
        position: crate::services::InsertPositionOwned::End,
        properties: json!({ node_type: { "points": points } }),
        lifecycle_status: None,
    })
    .await
    .expect("create_node_with_parent failed")
}

/// A content-only edit — the write a conflicting re-declaration would break.
async fn edit_content(svc: &Arc<NodeService>, node_id: &str) -> Result<Node, NodeServiceError> {
    let node = svc.get_node(node_id).await.unwrap().expect("node exists");
    svc.update_node(
        node_id,
        node.version,
        NodeUpdate {
            content: Some("edited".to_string()),
            ..Default::default()
        },
    )
    .await
}

fn number_points() -> Value {
    json!({ "name": "points", "type": "number", "protection": "user", "indexed": false })
}

fn expect_conflict(result: Result<Value, MarkdownError>, field_type: &str, conflicts: usize) {
    let msg = result
        .expect_err("re-declaring over incompatible values must be refused")
        .to_string();
    assert!(
        msg.contains("field 'points'"),
        "error names the field: {msg}"
    );
    assert!(
        msg.contains(&format!("type '{field_type}'")),
        "error names the new type: {msg}"
    );
    assert!(
        msg.contains(&format!("{conflicts} existing node")),
        "error counts the conflicting nodes: {msg}"
    );
}

#[tokio::test]
async fn test_redeclare_field_type_in_same_call_rejected_over_incompatible_values() {
    let (svc, _tmp) = create_test_service().await;
    create_ticket_with_string_points(&svc).await;
    let node_id = create_node_with_points(&svc, "ticket", json!("large")).await;
    create_node_with_points(&svc, "ticket", json!("small")).await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "remove_fields": ["points"],
            "add_fields": [number_points()]
        }),
    )
    .await;
    expect_conflict(result, "number", 2);

    // The refusal left the schema as it was, so the node stays editable.
    let schema = svc.get_schema_node("ticket").await.unwrap().unwrap();
    assert_eq!(
        schema.get_field("points").unwrap().field_type,
        crate::models::SchemaFieldType::Text
    );
    edit_content(&svc, &node_id)
        .await
        .expect("a content-only edit still succeeds");
}

#[tokio::test]
async fn test_redeclare_field_type_in_separate_calls_rejected_over_incompatible_values() {
    let (svc, _tmp) = create_test_service().await;
    create_ticket_with_string_points(&svc).await;
    create_node_with_points(&svc, "ticket", json!("large")).await;

    handle_update_schema(
        &svc,
        json!({ "schema_id": "ticket", "remove_fields": ["points"] }),
    )
    .await
    .expect("removing the field alone succeeds");

    let result = handle_update_schema(
        &svc,
        json!({ "schema_id": "ticket", "add_fields": [number_points()] }),
    )
    .await;
    expect_conflict(result, "number", 1);
}

#[tokio::test]
async fn test_redeclare_enum_excluding_a_stored_value_rejected() {
    let (svc, _tmp) = create_test_service().await;
    create_ticket_with_string_points(&svc).await;
    create_node_with_points(&svc, "ticket", json!("large")).await;
    create_node_with_points(&svc, "ticket", json!("small")).await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "remove_fields": ["points"],
            "add_fields": [{
                "name": "points", "type": "enum", "protection": "user", "indexed": false,
                "userValues": [{ "value": "small", "label": "Small" }]
            }]
        }),
    )
    .await;
    // Only "large" falls outside the new values list.
    expect_conflict(result, "enum", 1);
}

#[tokio::test]
async fn test_redeclare_field_type_succeeds_when_no_value_conflicts() {
    let (svc, _tmp) = create_test_service().await;
    create_ticket_with_string_points(&svc).await;
    let null_node = create_node_with_points(&svc, "ticket", json!(null)).await;

    // Only a null is stored under the name.
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "remove_fields": ["points"],
            "add_fields": [number_points()]
        }),
    )
    .await
    .expect("a null doesn't conflict with the new type");
    edit_content(&svc, &null_node)
        .await
        .expect("the node stays editable");

    // Every stored value satisfies the new declaration.
    let number_node = create_node_with_points(&svc, "ticket", json!(3)).await;
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "remove_fields": ["points"],
            "add_fields": [{
                "name": "points", "type": "number", "protection": "user", "indexed": false,
                "friendlyName": "Story points"
            }]
        }),
    )
    .await
    .expect("compatible values don't conflict");
    edit_content(&svc, &number_node)
        .await
        .expect("the node stays editable");

    // No value stored under the name at all.
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "add_fields": [
                { "name": "estimate", "type": "number", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("a name no node holds doesn't conflict");
}

#[tokio::test]
async fn test_redeclare_field_type_checks_subtype_instances() {
    let (svc, _tmp) = create_test_service().await;
    create_ticket_with_string_points(&svc).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("Bug extends Ticket");
    // Only a subtype instance holds the value — under the `ticket` bucket,
    // its declaring schema's (ADR-078).
    let bug_id = create_node_with_points(&svc, "bug", json!("large")).await;
    let bug = svc.get_node(&bug_id).await.unwrap().unwrap();
    assert_eq!(bug.properties["ticket"]["points"], json!("large"));

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "remove_fields": ["points"],
            "add_fields": [number_points()]
        }),
    )
    .await;
    expect_conflict(result, "number", 1);
}

#[tokio::test]
async fn test_redeclare_field_type_sees_a_subtype_bucket_shadowing_the_base_one() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(&svc, json!({ "name": "Ticket", "fields": [] }))
        .await
        .unwrap();
    // `points` starts as Bug's own field, so its value sits in the `bug`
    // bucket and stays there once Bug drops the declaration.
    handle_create_schema(
        &svc,
        json!({
            "name": "Bug",
            "extends": "ticket",
            "fields": [
                { "name": "points", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("Bug extends Ticket");
    create_node_with_points(&svc, "bug", json!("large")).await;
    handle_update_schema(
        &svc,
        json!({ "schema_id": "bug", "remove_fields": ["points"] }),
    )
    .await
    .expect("Bug drops points");

    // Nearest scope wins on write, so declaring `points` on Ticket would have
    // the bug node's leftover string validated against `number`.
    let result = handle_update_schema(
        &svc,
        json!({ "schema_id": "ticket", "add_fields": [number_points()] }),
    )
    .await;
    expect_conflict(result, "number", 1);
}

#[tokio::test]
async fn test_rename_onto_a_name_with_leftover_values_rejected() {
    let (svc, _tmp) = create_test_service().await;
    create_ticket_with_string_points(&svc).await;
    let node_id = create_node_with_points(&svc, "ticket", json!("large")).await;
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "remove_fields": ["points"],
            "add_fields": [
                { "name": "score", "type": "number", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("dropping points and adding score succeeds");

    // The node holds no `score`, so the rename leaves its old `points`
    // string in place under a field now declared `number`.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "rename_fields": [{ "from": "score", "to": "points" }]
        }),
    )
    .await;
    expect_conflict(result, "number", 1);

    // The whole rename rolled back.
    let schema = svc.get_schema_node("ticket").await.unwrap().unwrap();
    assert!(schema.get_field("score").is_some());
    assert!(schema.get_field("points").is_none());
    edit_content(&svc, &node_id)
        .await
        .expect("the node stays editable");
}

#[tokio::test]
async fn test_rename_over_a_leftover_value_the_migration_replaces_succeeds() {
    let (svc, _tmp) = create_test_service().await;
    create_ticket_with_string_points(&svc).await;
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "add_fields": [
                { "name": "score", "type": "number", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .unwrap();
    // The node holds both names; dropping `points` leaves its string behind.
    let node_id = svc
        .create_node_with_parent(crate::services::CreateNodeParams {
            id: None,
            node_type: "ticket".to_string(),
            content: "a ticket".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({ "ticket": { "points": "large", "score": 5 } }),
            lifecycle_status: None,
        })
        .await
        .unwrap();
    handle_update_schema(
        &svc,
        json!({ "schema_id": "ticket", "remove_fields": ["points"] }),
    )
    .await
    .unwrap();

    // The migration overwrites the leftover with the node's `score`, so
    // nothing incompatible remains under `points`.
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "rename_fields": [{ "from": "score", "to": "points" }]
        }),
    )
    .await
    .expect("a leftover the migration replaces doesn't conflict");
    let node = svc.get_node(&node_id).await.unwrap().unwrap();
    assert_eq!(node.properties["ticket"]["points"], json!(5));
    edit_content(&svc, &node_id)
        .await
        .expect("the node stays editable");
}

#[tokio::test]
async fn test_extends_retarget_onto_a_leftover_bucket_rejected() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(&svc, json!({ "name": "Alpha", "fields": [] }))
        .await
        .unwrap();
    create_ticket_with_string_points(&svc).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Bug", "extends": "ticket", "fields": [] }),
    )
    .await
    .expect("Bug extends Ticket");
    let bug_id = create_node_with_points(&svc, "bug", json!("large")).await;

    // Moving Bug off Ticket leaves its `ticket` bucket behind, out of scope —
    // so Ticket's own type change no longer sees the bug node.
    handle_update_schema(&svc, json!({ "schema_id": "bug", "extends": "alpha" }))
        .await
        .expect("re-target to Alpha");
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "remove_fields": ["points"],
            "add_fields": [number_points()]
        }),
    )
    .await
    .expect("no Ticket instance holds a conflicting value any more");

    // Moving back brings the leftover string under a `number` declaration.
    let result =
        handle_update_schema(&svc, json!({ "schema_id": "bug", "extends": "ticket" })).await;
    let msg = result.as_ref().unwrap_err().to_string();
    assert!(
        msg.contains(&bug_id),
        "error names an offending node: {msg}"
    );
    assert!(
        msg.contains(r#"{"bug": {}, "ticket": {"points": null}}"#),
        "error gives the payload that clears the dormant value: {msg}"
    );
    let clear = json!({ "bug": {}, "ticket": { "points": null } });
    expect_conflict(result, "number", 1);

    assert_eq!(
        persisted_extends_target(&svc, "bug").await.as_deref(),
        Some("alpha"),
        "the refused re-target left the edge where it was"
    );
    edit_content(&svc, &bug_id)
        .await
        .expect("the node stays editable");

    // Following the error's advice clears the value the re-target tripped on.
    let bug = svc.get_node(&bug_id).await.unwrap().unwrap();
    svc.update_node(
        &bug_id,
        bug.version,
        NodeUpdate {
            properties: Some(clear),
            ..Default::default()
        },
    )
    .await
    .expect("the advised update is accepted");
    handle_update_schema(&svc, json!({ "schema_id": "bug", "extends": "ticket" }))
        .await
        .expect("with the leftover cleared the re-target succeeds");
    edit_content(&svc, &bug_id)
        .await
        .expect("the node stays editable under Ticket");
}

#[tokio::test]
async fn test_extends_retarget_checks_ancestor_fields_on_grandchild_instances() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(&svc, json!({ "name": "Alpha", "fields": [] }))
        .await
        .unwrap();
    // Ticket declares `points`; Mid sits between it and the re-targeted Bug,
    // and the value lives on an instance of Bug's own subtype.
    create_ticket_with_string_points(&svc).await;
    for (name, parent) in [("Mid", "ticket"), ("Bug", "mid"), ("Crit", "bug")] {
        handle_create_schema(
            &svc,
            json!({ "name": name, "extends": parent, "fields": [] }),
        )
        .await
        .unwrap_or_else(|e| panic!("{name} extends {parent}: {e}"));
    }
    create_node_with_points(&svc, "crit", json!("large")).await;

    handle_update_schema(&svc, json!({ "schema_id": "bug", "extends": "alpha" }))
        .await
        .expect("re-target to Alpha");
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "remove_fields": ["points"],
            "add_fields": [number_points()]
        }),
    )
    .await
    .expect("the crit node is out of Ticket's scope");

    let result = handle_update_schema(&svc, json!({ "schema_id": "bug", "extends": "mid" })).await;
    expect_conflict(result, "number", 1);
}

#[tokio::test]
async fn test_required_field_without_default_rejected_over_nodes_lacking_it() {
    let (svc, _tmp) = create_test_service().await;
    create_ticket_with_string_points(&svc).await;
    create_node_with_points(&svc, "ticket", json!("large")).await;

    let required = |default: Option<Value>| {
        let mut field = json!({
            "name": "estimate", "type": "number", "protection": "user", "indexed": false,
            "required": true
        });
        if let Some(default) = default {
            field["default"] = default;
        }
        field
    };

    let msg = handle_update_schema(
        &svc,
        json!({ "schema_id": "ticket", "add_fields": [required(None)] }),
    )
    .await
    .expect_err("every existing node lacks the new required field")
    .to_string();
    assert!(
        msg.contains("required field 'estimate'") && msg.contains("1 existing node has"),
        "{msg}"
    );

    handle_update_schema(
        &svc,
        json!({ "schema_id": "ticket", "add_fields": [required(Some(json!(1)))] }),
    )
    .await
    .expect("a default covers nodes lacking the field");

    // A re-target onto a parent declaring a required field is held to the
    // same rule.
    handle_create_schema(
        &svc,
        json!({
            "name": "Sized",
            "fields": [{
                "name": "size", "type": "text", "protection": "user", "indexed": false,
                "required": true
            }]
        }),
    )
    .await
    .unwrap();
    let msg = handle_update_schema(&svc, json!({ "schema_id": "ticket", "extends": "sized" }))
        .await
        .expect_err("the ticket node has no size")
        .to_string();
    assert!(msg.contains("required field 'size'"), "{msg}");
}

/// A saved query that filters on a field is named by the schema write itself,
/// so a caller that is not the agent's tool is held the same way: a removal
/// or rename of that field is refused with the list and changes nothing until
/// `force` is given. A relabel keeps the key, and a field nothing names is not
/// held.
#[tokio::test]
async fn test_update_schema_holds_a_change_a_saved_query_names() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [
                { "name": "state", "type": "text" },
                { "name": "note", "type": "text" },
                { "name": "owner", "type": "text" }
            ]
        }),
    )
    .await
    .expect("Ticket schema creation failed");
    svc.create_node(Node::new(
        "query".to_string(),
        "Open tickets".to_string(),
        json!({
            "target_type": "ticket",
            "filters": [{
                "type": "property", "operator": "equals",
                "property": "state", "value": "open"
            }]
        }),
    ))
    .await
    .unwrap();
    let field_names = |svc: Arc<NodeService>| async move {
        svc.get_schema_node("ticket")
            .await
            .unwrap()
            .unwrap()
            .fields
            .into_iter()
            .map(|f| f.name)
            .collect::<Vec<_>>()
    };

    // A rename: refused with the list, the first sentence carrying it.
    let rename = json!({
        "schema_id": "ticket",
        "rename_fields": [{ "from": "state", "to": "stage" }]
    });
    let refused = handle_update_schema(&svc, rename.clone())
        .await
        .expect_err("a rename a saved query names is held");
    let msg = refused.to_string();
    let first_sentence = msg.split(". ").next().unwrap();
    assert!(
        first_sentence.contains("saved query \"Open tickets\" (filter on state, field `state`)"),
        "{msg}"
    );
    assert!(msg.contains("force=true"), "{msg}");
    assert_eq!(
        field_names(svc.clone()).await,
        ["state", "note", "owner"],
        "a refusal changes nothing"
    );

    // A removal is held the same way.
    let removal = json!({ "schema_id": "ticket", "remove_fields": ["state"] });
    let refused = handle_update_schema(&svc, removal)
        .await
        .expect_err("a removal a saved query names is held");
    assert!(refused.to_string().contains("Open tickets"), "{refused}");

    // A relabel keeps the key, and a field nothing names goes freely.
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "rename_fields": [{ "from": "state", "to": "state", "friendlyName": "Where it is" }]
        }),
    )
    .await
    .expect("a relabel is not held");
    handle_update_schema(
        &svc,
        json!({ "schema_id": "ticket", "remove_fields": ["note"] }),
    )
    .await
    .expect("a field nothing names is not held");

    // Agreed, the rename goes through.
    let mut forced = rename;
    forced["force"] = json!(true);
    handle_update_schema(&svc, forced)
        .await
        .expect("an agreed rename is applied");
    assert_eq!(field_names(svc.clone()).await, ["stage", "owner"]);
}

/// A seeded `User`-protected field of a built-in type is the user's to
/// change, so it is held for what names it rather than refused outright, and
/// a `Core`-protected one is refused whatever is agreed.
#[tokio::test]
async fn test_update_schema_holds_a_user_field_of_a_built_in_type_for_what_names_it() {
    let (svc, _tmp) = create_test_service().await;
    svc.create_node(Node::new(
        "query".to_string(),
        "Urgent tasks".to_string(),
        json!({
            "target_type": "task",
            "filters": [{
                "type": "property", "operator": "equals",
                "property": "priority", "value": "high"
            }]
        }),
    ))
    .await
    .unwrap();

    let removal = json!({ "schema_id": "task", "remove_fields": ["priority"] });
    let held = handle_update_schema(&svc, removal.clone())
        .await
        .expect_err("a field a saved query names is held");
    // A caller tells this refusal from the others by its variant, not its
    // text: the agent keeps the change for the user's agreement by it.
    assert!(
        matches!(held, crate::markdown::MarkdownError::NeedsAgreement(_)),
        "{held:?}"
    );
    // The seeded plays that trigger on a task and the saved query are one
    // refusal, one agreement.
    let held = held.to_string();
    assert!(
        held.contains("Not applied: this change would leave saved query")
            && held.contains("saved query \"Urgent tasks\" (filter on priority")
            && held.contains(", and it would affect")
            && held.contains("active play(s)")
            && held.ends_with("repeat the call with force=true."),
        "{held}"
    );

    // Not asked to agree to what is refused anyway, with or without `force`.
    let core = handle_update_schema(
        &svc,
        json!({ "schema_id": "task", "remove_fields": ["status"] }),
    )
    .await
    .expect_err("a core-protected field is refused");
    assert!(
        core.to_string().contains("protected") && !core.to_string().contains("force=true"),
        "{core}"
    );

    let mut forced = removal;
    forced["force"] = json!(true);
    handle_update_schema(&svc, forced)
        .await
        .expect("an agreed removal of a user-protected field is applied");

    let core = handle_update_schema(
        &svc,
        json!({ "schema_id": "task", "remove_fields": ["status"], "force": true }),
    )
    .await
    .expect_err("a core-protected field is refused whatever is agreed");
    assert!(core.to_string().contains("protected"), "{core}");
}

/// A removal the title template names is refused outright, even when a saved
/// query names the field too: the caller is not asked to agree to it first.
/// Setting a template that does not name it in the same call is what works.
#[tokio::test]
async fn test_update_schema_removal_a_template_names_is_refused_not_held() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [
                { "name": "state", "type": "text" },
                { "name": "owner", "type": "text" }
            ],
            "title_template": "{state}"
        }),
    )
    .await
    .expect("Ticket schema creation failed");
    svc.create_node(Node::new(
        "query".to_string(),
        "Open tickets".to_string(),
        json!({
            "target_type": "ticket",
            "filters": [{
                "type": "property", "operator": "equals",
                "property": "state", "value": "open"
            }]
        }),
    ))
    .await
    .unwrap();

    let refused = handle_update_schema(
        &svc,
        json!({ "schema_id": "ticket", "remove_fields": ["state"] }),
    )
    .await
    .expect_err("the title template names the field")
    .to_string();
    assert!(
        refused.contains("title template") && !refused.contains("force=true"),
        "{refused}"
    );

    // With the template moved off the field in the same call, the removal is
    // a hold for the saved query, and agreed it is applied.
    let removal = json!({
        "schema_id": "ticket",
        "remove_fields": ["state"],
        "title_template": "{owner}"
    });
    let held = handle_update_schema(&svc, removal.clone())
        .await
        .expect_err("the saved query still names the field")
        .to_string();
    assert!(held.contains("Open tickets"), "{held}");
    let mut forced = removal;
    forced["force"] = json!(true);
    handle_update_schema(&svc, forced)
        .await
        .expect("an agreed removal with the template moved is applied");
}

/// The list in a refusal is capped, with the rest counted, since it is one
/// sentence a person reads.
#[tokio::test]
async fn test_update_schema_hold_lists_a_capped_number_of_references() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(
        &svc,
        json!({ "name": "Ticket", "fields": [{ "name": "state", "type": "text" }] }),
    )
    .await
    .expect("Ticket schema creation failed");
    for n in 0..12 {
        svc.create_node(Node::new(
            "query".to_string(),
            format!("Open tickets {n}"),
            json!({
                "target_type": "ticket",
                "filters": [{
                    "type": "property", "operator": "equals",
                    "property": "state", "value": "open"
                }]
            }),
        ))
        .await
        .unwrap();
    }

    let held = handle_update_schema(
        &svc,
        json!({ "schema_id": "ticket", "remove_fields": ["state"] }),
    )
    .await
    .expect_err("twelve saved queries name the field")
    .to_string();
    assert_eq!(held.matches("saved query \"").count(), 10, "{held}");
    assert!(
        held.contains("2 more naming a field that is gone"),
        "{held}"
    );
}

/// Removing a templated field and declaring it again in the same call is how
/// its type is changed, and leaves the template naming a field that exists.
#[tokio::test]
async fn test_update_schema_removal_with_the_field_added_again_is_not_refused() {
    let (svc, _tmp) = create_test_service().await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Ticket",
            "fields": [{ "name": "state", "type": "text" }],
            "title_template": "{state}"
        }),
    )
    .await
    .expect("Ticket schema creation failed");

    handle_update_schema(
        &svc,
        json!({
            "schema_id": "ticket",
            "remove_fields": ["state"],
            "add_fields": [{ "name": "state", "type": "number" }]
        }),
    )
    .await
    .expect("a field removed and added again keeps the template valid");
}

// ============================================================================
// A refused update_schema leaves nothing applied, renames included
// ============================================================================

async fn create_notes_schema_with_one_node(svc: &Arc<NodeService>) -> (String, String) {
    use crate::services::CreateNodeParams;

    handle_create_schema(
        svc,
        json!({
            "name": "Memo",
            "fields": [
                { "name": "notes", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("schema creation");
    let node_id = svc
        .create_node_with_parent(CreateNodeParams {
            id: None,
            node_type: "memo".to_string(),
            content: "memo".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({ "memo": { "notes": "kept" } }),
            lifecycle_status: None,
        })
        .await
        .expect("node creation");
    ("memo".to_string(), node_id)
}

async fn assert_memo_untouched(svc: &Arc<NodeService>, node_id: &str) {
    let schema = svc.get_schema_node("memo").await.unwrap().unwrap();
    assert!(schema.get_field("notes").is_some(), "{:?}", schema.fields);
    assert!(schema.get_field("remarks").is_none(), "{:?}", schema.fields);
    let node = svc.get_node(node_id).await.unwrap().unwrap();
    assert_eq!(node.properties["memo"]["notes"], json!("kept"));
    assert!(node.properties["memo"].get("remarks").is_none());
}

#[tokio::test]
async fn test_rename_with_a_later_refused_relationship_target_applies_nothing_and_retries() {
    let (svc, _tmp) = create_test_service().await;
    let (_, node_id) = create_notes_schema_with_one_node(&svc).await;

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "memo",
            "rename_fields": [{ "from": "notes", "to": "remarks" }],
            "add_relationships": [widget_relationship("about", "does-not-exist", "memos")]
        }),
    )
    .await;
    assert!(
        result.is_err(),
        "unknown relationship target must be refused"
    );
    assert_memo_untouched(&svc, &node_id).await;

    // The same rename retried without the refused change succeeds.
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "memo",
            "rename_fields": [{ "from": "notes", "to": "remarks" }]
        }),
    )
    .await
    .expect("the rename succeeds once the refusal is fixed");
    let node = svc.get_node(&node_id).await.unwrap().unwrap();
    assert_eq!(node.properties["memo"]["remarks"], json!("kept"));
}

#[tokio::test]
async fn test_rename_with_a_later_refused_add_field_applies_nothing_and_retries() {
    let (svc, _tmp) = create_test_service().await;
    let (_, node_id) = create_notes_schema_with_one_node(&svc).await;

    // `add_fields` carries an entry whose name is not a valid field name.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "memo",
            "rename_fields": [{ "from": "notes", "to": "remarks" }],
            "add_fields": [
                { "name": "remarks_extra", "type": "text", "protection": "user", "indexed": false },
                { "name": "bad name", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;
    assert!(result.is_err(), "invalid added field must be refused");
    assert_memo_untouched(&svc, &node_id).await;

    handle_update_schema(
        &svc,
        json!({
            "schema_id": "memo",
            "rename_fields": [{ "from": "notes", "to": "remarks" }],
            "add_fields": [
                { "name": "remarks_extra", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await
    .expect("retry with the add_fields fixed succeeds");
}

#[tokio::test]
async fn test_rename_rolls_back_when_an_in_transaction_check_refuses_the_call() {
    let (svc, _tmp) = create_test_service().await;
    let (_, node_id) = create_notes_schema_with_one_node(&svc).await;

    // The node holds a `score` value that the added number field would reject;
    // that check runs inside the write group, after the rename's data
    // migration.
    let node = svc.get_node(&node_id).await.unwrap().unwrap();
    // Written past the closed-bucket check: a leftover value is what a removed
    // field leaves behind, and no write can introduce one now.
    let _ = node;
    svc.store()
        .update_node(
            &node_id,
            crate::models::NodeUpdate {
                properties: Some(json!({ "memo": { "notes": "kept", "score": "not-a-number" } })),
                ..Default::default()
            },
            None,
            Default::default(),
        )
        .await
        .expect("seed a leftover value");

    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "memo",
            "rename_fields": [{ "from": "notes", "to": "remarks" }],
            "add_fields": [
                { "name": "score", "type": "number", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;
    assert!(result.is_err(), "incompatible stored value must be refused");
    assert_memo_untouched(&svc, &node_id).await;
}

async fn node_with_props(svc: &Arc<NodeService>, node_type: &str, props: Value) -> String {
    use crate::services::CreateNodeParams;
    svc.create_node_with_parent(CreateNodeParams {
        id: None,
        node_type: node_type.to_string(),
        content: "node".to_string(),
        parent_id: None,
        position: crate::services::InsertPositionOwned::End,
        properties: props,
        lifecycle_status: None,
    })
    .await
    .expect("node creation")
}

#[tokio::test]
async fn test_rename_chain_a_to_b_to_c_succeeds() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Chain", &["a"]).await;
    let id = node_with_props(&svc, "chain", json!({ "a": "va" })).await;

    handle_update_schema(
        &svc,
        json!({
            "schema_id": "chain",
            "rename_fields": [{ "from": "a", "to": "b" }, { "from": "b", "to": "c" }]
        }),
    )
    .await
    .expect("a chain of renames applies in order");

    let schema = svc.get_schema_node("chain").await.unwrap().unwrap();
    assert!(schema.get_field("c").is_some() && schema.get_field("a").is_none());
    let node = svc.get_node(&id).await.unwrap().unwrap();
    assert_eq!(node.properties["chain"]["c"], json!("va"));
}

#[tokio::test]
async fn test_rename_may_reuse_a_name_an_earlier_entry_freed() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Reuse", &["a", "c"]).await;
    let id = node_with_props(&svc, "reuse", json!({ "a": "va", "c": "vc" })).await;

    handle_update_schema(
        &svc,
        json!({
            "schema_id": "reuse",
            "rename_fields": [{ "from": "a", "to": "b" }, { "from": "c", "to": "a" }]
        }),
    )
    .await
    .expect("a→b then c→a reuses the freed name");

    let node = svc.get_node(&id).await.unwrap().unwrap();
    assert_eq!(node.properties["reuse"]["b"], json!("va"));
    assert_eq!(node.properties["reuse"]["a"], json!("vc"));
    assert!(node.properties["reuse"].get("c").is_none());
}

#[tokio::test]
async fn test_rename_from_the_same_source_twice_is_refused_up_front() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Fanout", &["a"]).await;
    let id = node_with_props(&svc, "fanout", json!({ "a": "va" })).await;

    // a->b, a->c: the duplicate source is refused before any mutation.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "fanout",
            "rename_fields": [{ "from": "a", "to": "b" }, { "from": "a", "to": "c" }]
        }),
    )
    .await;
    assert!(result.is_err(), "renaming one source twice must be refused");

    let schema = svc.get_schema_node("fanout").await.unwrap().unwrap();
    assert!(schema.get_field("a").is_some());
    assert!(schema.get_field("b").is_none() && schema.get_field("c").is_none());
    let node = svc.get_node(&id).await.unwrap().unwrap();
    assert_eq!(node.properties["fanout"]["a"], json!("va"));
    assert!(node.properties["fanout"].get("b").is_none());
}

#[tokio::test]
async fn test_two_renames_to_the_same_destination_are_refused_up_front() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Merge", &["a", "c"]).await;
    let id = node_with_props(&svc, "merge", json!({ "a": "va", "c": "vc" })).await;

    // a->b, c->b: the duplicate destination is refused before any mutation.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "merge",
            "rename_fields": [{ "from": "a", "to": "b" }, { "from": "c", "to": "b" }]
        }),
    )
    .await;
    assert!(result.is_err(), "two sources onto one name must be refused");

    let schema = svc.get_schema_node("merge").await.unwrap().unwrap();
    assert!(schema.get_field("a").is_some() && schema.get_field("c").is_some());
    assert!(schema.get_field("b").is_none());
    let node = svc.get_node(&id).await.unwrap().unwrap();
    assert_eq!(node.properties["merge"]["a"], json!("va"));
    assert_eq!(node.properties["merge"]["c"], json!("vc"));
    assert!(node.properties["merge"].get("b").is_none());
}

#[tokio::test]
async fn test_second_rename_refused_in_transaction_rolls_back_the_first() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Parentish", &["a", "c"]).await;
    handle_create_schema(
        &svc,
        json!({
            "name": "Childish",
            "extends": "parentish",
            "fields": [{ "name": "taken", "type": "text", "protection": "user", "indexed": false }]
        }),
    )
    .await
    .expect("child schema");
    let id = node_with_props(&svc, "parentish", json!({ "a": "va", "c": "vc" })).await;

    // The first rename is fine; the second collides with a descendant's own
    // field, a check that runs inside the transaction after the first has
    // already migrated data.
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "parentish",
            "rename_fields": [{ "from": "a", "to": "b" }, { "from": "c", "to": "taken" }]
        }),
    )
    .await;
    assert!(result.is_err(), "descendant collision must be refused");

    let schema = svc.get_schema_node("parentish").await.unwrap().unwrap();
    assert!(schema.get_field("a").is_some() && schema.get_field("b").is_none());
    assert!(schema.get_field("c").is_some());
    let node = svc.get_node(&id).await.unwrap().unwrap();
    assert_eq!(node.properties["parentish"]["a"], json!("va"));
    assert_eq!(node.properties["parentish"]["c"], json!("vc"));
    assert!(node.properties["parentish"].get("b").is_none());
}

#[tokio::test]
async fn test_rename_migrates_descendant_instances_and_rolls_back_with_a_refusal() {
    let (svc, _tmp) = create_test_service().await;
    create_base_schema(&svc, "Base", &["notes"]).await;
    handle_create_schema(
        &svc,
        json!({ "name": "Sub", "extends": "base", "fields": [] }),
    )
    .await
    .expect("sub schema");
    let sub_id = node_with_props(&svc, "sub", json!({ "notes": "kept" })).await;

    // Refused inside the transaction (a stored value the added number field
    // rejects), after the descendant's data was migrated.
    let node = svc.get_node(&sub_id).await.unwrap().unwrap();
    // Written past the closed-bucket check: a leftover value is what a removed
    // field leaves behind, and no write can introduce one now.
    let _ = node;
    svc.store()
        .update_node(
            &sub_id,
            crate::models::NodeUpdate {
                properties: Some(json!({ "base": { "notes": "kept", "score": "not-a-number" } })),
                ..Default::default()
            },
            None,
            Default::default(),
        )
        .await
        .expect("seed a leftover value");
    let result = handle_update_schema(
        &svc,
        json!({
            "schema_id": "base",
            "rename_fields": [{ "from": "notes", "to": "remarks" }],
            "add_fields": [
                { "name": "score", "type": "number", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await;
    assert!(result.is_err());
    let node = svc.get_node(&sub_id).await.unwrap().unwrap();
    assert_eq!(node.properties["base"]["notes"], json!("kept"));
    assert!(node.properties["base"].get("remarks").is_none());

    // Without the refused change the descendant's data migrates.
    handle_update_schema(
        &svc,
        json!({
            "schema_id": "base",
            "rename_fields": [{ "from": "notes", "to": "remarks" }]
        }),
    )
    .await
    .expect("rename succeeds");
    let node = svc.get_node(&sub_id).await.unwrap().unwrap();
    assert_eq!(node.properties["base"]["remarks"], json!("kept"));
    assert!(node.properties["base"].get("notes").is_none());
}
