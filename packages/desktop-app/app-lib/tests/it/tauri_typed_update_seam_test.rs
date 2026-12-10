//! ADR-048 priority flow 8 — typed updates and insert positions through the
//! REAL Tauri command layer.
//!
//! Drives the task tri-state clear/set/no-change, the typed updates of the
//! core types, and InsertPosition on both create and move through the
//! `#[tauri::command]` functions themselves against a real daemon. With one
//! adapter (ADR-103) this is the contract test: the Tauri seam alone.

use nodespace_app_lib::commands::nodes::{
    create_node, get_children, get_node, move_node, update_collection_node,
    update_database_settings_node, update_node, update_person_node, update_play_node,
    update_query_node, update_skill_node, update_task_node, CreateNodeInput, InsertPositionInput,
};
use nodespace_app_lib::types::{
    CollectionNodeUpdate, DatabaseSettingsNodeUpdate, NodeUpdate, PersonNodeUpdate, PlayNodeUpdate,
    Priority, QueryNodeUpdate, SkillNodeUpdate, TaskNodeUpdate, TaskStatus,
};
use nodespace_app_test_support::{SpawnedDaemon, TauriTestApp, DAEMON_CONNECT_TIMEOUT};
use serde_json::json;

fn text_input(id: &str, content: &str, parent_id: Option<String>) -> CreateNodeInput {
    CreateNodeInput {
        id: id.to_string(),
        node_type: "text".to_string(),
        content: content.to_string(),
        parent_id,
        insert_position: None,
        properties: json!({}),
        collection_id: None,
        compare_skills: false,
    }
}

fn task_input(id: &str) -> CreateNodeInput {
    CreateNodeInput {
        id: id.to_string(),
        node_type: "task".to_string(),
        content: "contract task".to_string(),
        parent_id: None,
        insert_position: None,
        properties: json!({}),
        collection_id: None,
        compare_skills: false,
    }
}

/// create → update task fields with tri-state clear/set/no-change → read back matches
#[tokio::test]
async fn task_tri_state_update_clear_set_no_change_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();

    let id = uuid::Uuid::new_v4().to_string();
    create_node(state.clone(), task_input(&id))
        .await
        .expect("create task failed");

    // Set: priority -> "high", status -> in_progress.
    let updated = update_task_node(
        state.clone(),
        id.clone(),
        1,
        TaskNodeUpdate {
            priority: Some(Some(Priority::High)),
            status: Some(TaskStatus::InProgress),
            ..Default::default()
        },
    )
    .await
    .expect("update_task_node (set) failed");
    assert_eq!(updated["priority"], json!("high"));
    assert_eq!(updated["status"], json!("in_progress"));
    let version_after_set = updated["version"]
        .as_i64()
        .expect("version must be a number");

    // Clear: priority -> None must round-trip to "no priority", not the
    // literal string "null" or an unset-vs-cleared ambiguity — the exact
    // regression the tri-state encoding exists to prevent.
    let cleared = update_task_node(
        state.clone(),
        id.clone(),
        version_after_set,
        TaskNodeUpdate {
            priority: Some(None),
            ..Default::default()
        },
    )
    .await
    .expect("update_task_node (clear) failed");
    assert!(
        cleared["priority"].is_null(),
        "cleared priority must be null, got: {:?}",
        cleared["priority"]
    );
    // No-change: status must still be in_progress — clearing priority must
    // not have touched a field the update didn't mention.
    assert_eq!(cleared["status"], json!("in_progress"));
}

/// create → typed person update → read back carries typed fields and the templated title
#[tokio::test]
async fn person_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();

    let id = uuid::Uuid::new_v4().to_string();
    create_node(
        state.clone(),
        CreateNodeInput {
            id: id.clone(),
            node_type: "person".to_string(),
            content: String::new(),
            parent_id: None,
            insert_position: None,
            properties: json!({ "first_name": "Ada" }),
            collection_id: None,
            compare_skills: false,
        },
    )
    .await
    .expect("create person failed");

    let updated = update_person_node(
        state.clone(),
        id.clone(),
        1,
        PersonNodeUpdate {
            last_name: Some(Some("Lovelace".to_string())),
            email: Some(Some("ada@example.com".to_string())),
            ..Default::default()
        },
    )
    .await
    .expect("update_person_node (set) failed");
    assert_eq!(updated["firstName"], json!("Ada"));
    assert_eq!(updated["lastName"], json!("Lovelace"));
    assert_eq!(updated["email"], json!("ada@example.com"));
    assert_eq!(updated["title"], json!("Ada Lovelace"));
    assert_eq!(updated["properties"], json!({}));
    let version = updated["version"]
        .as_i64()
        .expect("version must be a number");

    let cleared = update_person_node(
        state.clone(),
        id.clone(),
        version,
        PersonNodeUpdate {
            email: Some(None),
            ..Default::default()
        },
    )
    .await
    .expect("update_person_node (clear) failed");
    assert!(
        cleared.get("email").is_none(),
        "cleared email must be absent"
    );
    assert_eq!(cleared["lastName"], json!("Lovelace"));
}

/// create → typed query update → read back carries typed fields
#[tokio::test]
async fn query_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();

    let id = uuid::Uuid::new_v4().to_string();
    create_node(
        state.clone(),
        CreateNodeInput {
            id: id.clone(),
            node_type: "query".to_string(),
            content: "Open tasks".to_string(),
            parent_id: None,
            insert_position: None,
            collection_id: None,
            compare_skills: false,
            properties: json!({
                "target_type": "task",
                "filters": [],
                "generated_by": "user",
                "view_config": { "lastView": "table" },
            }),
        },
    )
    .await
    .expect("create query failed");

    let update: QueryNodeUpdate = serde_json::from_value(json!({
        "filters": [
            { "type": "property", "operator": "equals", "property": "status", "value": "open" }
        ],
        "viewConfig": { "lastView": "kanban", "kanban": { "groupBy": "status" } },
    }))
    .unwrap();
    let updated = update_query_node(state.clone(), id.clone(), 1, update)
        .await
        .expect("update_query_node (set) failed");
    assert_eq!(updated["targetType"], json!("task"));
    assert_eq!(updated["filters"][0]["property"], json!("status"));
    assert_eq!(updated["viewConfig"]["kanban"]["groupBy"], json!("status"));
    assert_eq!(updated["properties"], json!({}));
    let version = updated["version"]
        .as_i64()
        .expect("version must be a number");

    let cleared = update_query_node(
        state.clone(),
        id.clone(),
        version,
        serde_json::from_value(json!({ "viewConfig": null })).unwrap(),
    )
    .await
    .expect("update_query_node (clear) failed");
    assert!(
        cleared.get("viewConfig").is_none(),
        "cleared viewConfig must be absent"
    );

    let reread = get_node(state.clone(), id.clone())
        .await
        .expect("get_node failed")
        .expect("query must exist");
    assert_eq!(reread["filters"][0]["value"], json!("open"));
}

/// create → typed play update → read back carries typed fields
#[tokio::test]
async fn play_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();

    let id = uuid::Uuid::new_v4().to_string();
    create_node(
        state.clone(),
        CreateNodeInput {
            id: id.clone(),
            node_type: "play".to_string(),
            content: "Greet new tasks".to_string(),
            parent_id: None,
            insert_position: None,
            properties: json!({ "rules": [] }),
            collection_id: None,
            compare_skills: false,
        },
    )
    .await
    .expect("create play failed");

    let update: PlayNodeUpdate = serde_json::from_value(json!({
        "rules": [{
            "name": "greet",
            "description": "Test rule",
            "trigger": {
                "type": "graph_event",
                "on": "node_created",
                "select": { "target_type": "task" }
            },
            "conditions": [{ "expr": "node.content == 'hello'", "description": "Test condition" }],
            "actions": []
        }],
        "description": "Greets new tasks",
    }))
    .unwrap();
    let updated = update_play_node(state.clone(), id.clone(), 1, update)
        .await
        .expect("update_play_node (set) failed");
    assert_eq!(updated["rules"][0]["name"], json!("greet"));
    assert_eq!(
        updated["rules"][0]["trigger"]["select"],
        json!({ "target_type": "task" })
    );
    assert_eq!(updated["description"], json!("Greets new tasks"));
    assert_eq!(updated["properties"], json!({}));
    let version = updated["version"]
        .as_i64()
        .expect("version must be a number");

    let cleared = update_play_node(
        state.clone(),
        id.clone(),
        version,
        serde_json::from_value(json!({ "description": null })).unwrap(),
    )
    .await
    .expect("update_play_node (clear) failed");
    assert!(
        cleared.get("description").is_none(),
        "cleared description must be absent"
    );

    let reread = get_node(state.clone(), id.clone())
        .await
        .expect("get_node failed")
        .expect("play must exist");
    assert_eq!(reread["rules"][0]["name"], json!("greet"));
}

/// create → typed collection update → read back carries the typed description
#[tokio::test]
async fn collection_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();

    let id = uuid::Uuid::new_v4().to_string();
    create_node(
        state.clone(),
        CreateNodeInput {
            id: id.clone(),
            node_type: "collection".to_string(),
            content: "contract-clients".to_string(),
            parent_id: None,
            insert_position: None,
            properties: json!({}),
            collection_id: None,
            compare_skills: false,
        },
    )
    .await
    .expect("create collection failed");

    let updated = update_collection_node(
        state.clone(),
        id.clone(),
        1,
        CollectionNodeUpdate {
            description: Some(Some("Accounts we bill".to_string())),
        },
    )
    .await
    .expect("update_collection_node (set) failed");
    assert_eq!(updated["description"], json!("Accounts we bill"));
    assert_eq!(updated["content"], json!("contract-clients"));
    assert_eq!(updated["properties"], json!({}));
    let version = updated["version"]
        .as_i64()
        .expect("version must be a number");

    let cleared = update_collection_node(
        state.clone(),
        id.clone(),
        version,
        CollectionNodeUpdate {
            description: Some(None),
        },
    )
    .await
    .expect("update_collection_node (clear) failed");
    assert!(
        cleared.get("description").is_none(),
        "cleared description must be absent"
    );
}

/// create → typed skill update → read back carries typed fields
#[tokio::test]
async fn skill_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();

    let id = uuid::Uuid::new_v4().to_string();
    create_node(
        state.clone(),
        CreateNodeInput {
            id: id.clone(),
            node_type: "skill".to_string(),
            content: "Contract Skill".to_string(),
            parent_id: None,
            insert_position: None,
            collection_id: None,
            compare_skills: false,
            properties: json!({
                "use_for": "Update a record",
                "tool_whitelist": ["update_node"],
                "not_for": "Delete records",
            }),
        },
    )
    .await
    .expect("create skill failed");

    let updated = update_skill_node(
        state.clone(),
        id.clone(),
        1,
        SkillNodeUpdate {
            tool_whitelist: Some(vec!["update_node".to_string(), "get_node".to_string()]),
            max_iterations: Some(Some(4)),
            ..Default::default()
        },
        false,
    )
    .await
    .expect("update_skill_node (set) failed")
    .node;
    assert_eq!(updated["useFor"], json!("Update a record"));
    assert_eq!(updated["notFor"], json!("Delete records"));
    assert_eq!(updated["toolWhitelist"], json!(["update_node", "get_node"]));
    assert_eq!(updated["maxIterations"], json!(4));
    assert_eq!(updated["properties"], json!({}));
    let version = updated["version"]
        .as_i64()
        .expect("version must be a number");

    let cleared = update_skill_node(
        state.clone(),
        id.clone(),
        version,
        SkillNodeUpdate {
            not_for: Some(None),
            max_iterations: Some(None),
            ..Default::default()
        },
        false,
    )
    .await
    .expect("update_skill_node (clear) failed")
    .node;
    assert!(
        cleared.get("notFor").is_none(),
        "cleared not_for must be absent"
    );
    // A cleared number reads as the schema's default.
    assert_eq!(cleared["maxIterations"], json!(2));
    assert_eq!(cleared["toolWhitelist"], json!(["update_node", "get_node"]));
}

/// Each save of a skill through the command layer that asks for the closest
/// skills and changes the skill's name, use_for or not_for returns a
/// comparison: on create, on the typed update and on a rename through the
/// generic update. A save that does not ask, or that changes something else,
/// returns none. The daemon here may have no embedding model, so the
/// comparison can be the "could not run" kind; either kind is returned.
#[tokio::test]
async fn skill_saves_return_the_closest_skills_when_asked() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();

    let skill_input = |id: &str, compare_skills: bool| CreateNodeInput {
        id: id.to_string(),
        node_type: "skill".to_string(),
        content: "Comparison Skill".to_string(),
        parent_id: None,
        insert_position: None,
        collection_id: None,
        compare_skills,
        properties: json!({
            "use_for": "File an expense report",
            "tool_whitelist": ["update_node"],
        }),
    };

    let unasked_id = uuid::Uuid::new_v4().to_string();
    let unasked = create_node(state.clone(), skill_input(&unasked_id, false))
        .await
        .expect("create skill (not asking) failed");
    assert!(
        unasked.skill_comparison.is_none(),
        "a create that does not ask gets no comparison"
    );

    let id = uuid::Uuid::new_v4().to_string();
    let created = create_node(state.clone(), skill_input(&id, true))
        .await
        .expect("create skill (asking) failed");
    assert!(
        created.skill_comparison.is_some(),
        "a create of a skill that asks gets a comparison"
    );

    let tools_only = update_skill_node(
        state.clone(),
        id.clone(),
        1,
        SkillNodeUpdate {
            tool_whitelist: Some(vec!["get_node".to_string()]),
            ..Default::default()
        },
        true,
    )
    .await
    .expect("update_skill_node (tools) failed");
    assert!(
        tools_only.skill_comparison.is_none(),
        "a save that changes only the tools gets no comparison"
    );

    let use_for = update_skill_node(
        state.clone(),
        id.clone(),
        2,
        SkillNodeUpdate {
            use_for: Some("File and submit an expense report".to_string()),
            ..Default::default()
        },
        true,
    )
    .await
    .expect("update_skill_node (use_for) failed");
    assert!(
        use_for.skill_comparison.is_some(),
        "a typed save that changes use_for and asks gets a comparison"
    );
    assert_eq!(
        use_for.node["useFor"],
        json!("File and submit an expense report")
    );

    let renamed = update_node(
        state.clone(),
        id.clone(),
        3,
        NodeUpdate {
            content: Some("Expense Reports".to_string()),
            ..Default::default()
        },
        true,
    )
    .await
    .expect("update_node (rename) failed");
    assert!(
        renamed.skill_comparison.is_some(),
        "a rename that asks gets a comparison"
    );

    let renamed_unasked = update_node(
        state.clone(),
        id.clone(),
        4,
        NodeUpdate {
            content: Some("Expense Report Filing".to_string()),
            ..Default::default()
        },
        false,
    )
    .await
    .expect("update_node (rename, not asking) failed");
    assert!(
        renamed_unasked.skill_comparison.is_none(),
        "a rename that does not ask gets no comparison"
    );
    assert_eq!(renamed_unasked.node["version"], json!(5));
}

/// typed database-settings update → read back carries the typed list. The list is cleared again before the daemon
/// goes away, so nothing later opens a database that requires an extension.
#[tokio::test]
async fn database_settings_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();

    let id = "database-settings-singleton".to_string();
    let settings = get_node(state.clone(), id.clone())
        .await
        .expect("get_node failed")
        .expect("the settings singleton must exist");
    assert_eq!(settings["requiredExtensions"], json!([]));
    assert_eq!(settings["captureEnabled"], json!(false));
    assert_eq!(settings["captureContent"], json!("metadata_only"));
    assert_eq!(settings["providers"], json!([]));
    let version = settings["version"]
        .as_i64()
        .expect("version must be a number");

    let updated = update_database_settings_node(
        state.clone(),
        id.clone(),
        version,
        DatabaseSettingsNodeUpdate {
            required_extensions: Some(Some(vec!["contract-fixture".to_string()])),
            capture_enabled: Some(Some(true)),
            providers: Some(Some(vec![nodespace_types::ProviderConfig {
                id: "0b1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d".to_string(),
                name: "Local".to_string(),
                base_url: "http://127.0.0.1:1/v1".to_string(),
                api_key: String::new(),
                model: "m".to_string(),
                routing_ok: Default::default(),
            }])),
            ..Default::default()
        },
    )
    .await
    .expect("update_database_settings_node (set) failed");
    assert_eq!(updated["requiredExtensions"], json!(["contract-fixture"]));
    assert_eq!(updated["captureEnabled"], json!(true));
    assert_eq!(
        updated["providers"][0]["base_url"],
        json!("http://127.0.0.1:1/v1")
    );
    assert_eq!(updated["properties"], json!({}));
    let version = updated["version"]
        .as_i64()
        .expect("version must be a number");

    let cleared = update_database_settings_node(
        state.clone(),
        id.clone(),
        version,
        DatabaseSettingsNodeUpdate {
            required_extensions: Some(None),
            capture_enabled: Some(None),
            providers: Some(None),
            ..Default::default()
        },
    )
    .await
    .expect("update_database_settings_node (clear) failed");
    assert_eq!(cleared["requiredExtensions"], json!([]));
    assert_eq!(cleared["captureEnabled"], json!(false));
    assert_eq!(cleared["providers"], json!([]));
}

/// createNode honors an explicit InsertPosition the same way move/reorder do
#[tokio::test]
async fn create_node_insert_position_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();

    let parent_id = uuid::Uuid::new_v4().to_string();
    let first_id = uuid::Uuid::new_v4().to_string();
    let second_id = uuid::Uuid::new_v4().to_string();

    create_node(state.clone(), text_input(&parent_id, "parent", None))
        .await
        .expect("create parent failed");
    create_node(
        state.clone(),
        text_input(&first_id, "first", Some(parent_id.clone())),
    )
    .await
    .expect("create first failed");

    let mut second_input = text_input(&second_id, "inserted-before-first", Some(parent_id.clone()));
    second_input.insert_position = Some(InsertPositionInput::Beginning);
    create_node(state.clone(), second_input)
        .await
        .expect("create second (Beginning) failed");

    let children = get_children(state.clone(), parent_id)
        .await
        .expect("get_children failed");
    let child_ids: Vec<String> = children
        .iter()
        .map(|n| n["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(child_ids, vec![second_id, first_id]);
}

/// moveNode honors an explicit InsertPosition
#[tokio::test]
async fn move_node_insert_position_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();

    let parent_a_id = uuid::Uuid::new_v4().to_string();
    let parent_b_id = uuid::Uuid::new_v4().to_string();
    let staying_id = uuid::Uuid::new_v4().to_string();
    let moving_id = uuid::Uuid::new_v4().to_string();

    create_node(state.clone(), text_input(&parent_a_id, "parent-a", None))
        .await
        .expect("create parent-a failed");
    create_node(state.clone(), text_input(&parent_b_id, "parent-b", None))
        .await
        .expect("create parent-b failed");
    create_node(
        state.clone(),
        text_input(&moving_id, "moving", Some(parent_a_id.clone())),
    )
    .await
    .expect("create moving failed");
    create_node(
        state.clone(),
        text_input(&staying_id, "staying", Some(parent_b_id.clone())),
    )
    .await
    .expect("create staying failed");

    move_node(
        state.clone(),
        moving_id.clone(),
        1,
        Some(parent_b_id.clone()),
        Some(InsertPositionInput::Beginning),
    )
    .await
    .expect("move_node failed");

    let children = get_children(state.clone(), parent_b_id)
        .await
        .expect("get_children failed");
    let child_ids: Vec<String> = children
        .iter()
        .map(|n| n["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(child_ids, vec![moving_id, staying_id]);
}
