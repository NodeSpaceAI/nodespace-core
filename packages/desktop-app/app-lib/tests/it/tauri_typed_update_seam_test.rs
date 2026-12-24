//! ADR-048 priority flow 8 — typed updates and insert positions through the
//! REAL Tauri command layer.
//!
//! Drives the task tri-state clear/set/no-change, the typed updates of the
//! core types, and InsertPosition on both create and move through the
//! `#[tauri::command]` functions themselves against a real daemon. With one
//! adapter (ADR-103) this is the contract test: the Tauri seam alone.
//!
//! The command under test receives the JSON the frontend sends. The frontend
//! test `seam-wire-fixtures.test.ts` records that JSON (the shared node
//! store's typed updates and the backend adapter's own calls) in
//! `tests/fixtures/frontend-wire.json`; each test here sends one recorded
//! call through Tauri's own command dispatch, so the command name, the
//! argument names and the shape of every field are the frontend's. Only the
//! node id and version, which the frontend has no way to know, are filled in.
//! Tests that build a node first use the typed command structs for that setup.

use nodespace_app_lib::commands::nodes::{
    create_node, get_children, get_node, update_node, update_skill_node, CreateNodeInput,
};
use nodespace_app_lib::types::{NodeUpdate, SkillNodeUpdate};
use nodespace_app_test_support::{IpcTestApp, SpawnedDaemon, TauriTestApp, DAEMON_CONNECT_TIMEOUT};
use serde_json::{json, Value};

const SOURCE: &str = include_str!("tauri_typed_update_seam_test.rs");

const FIXTURE: &str = include_str!("../fixtures/frontend-wire.json");

fn recorded_calls() -> serde_json::Map<String, Value> {
    match serde_json::from_str(FIXTURE).expect("frontend-wire.json is JSON") {
        Value::Object(map) => map,
        other => panic!("frontend-wire.json must be an object, got {other}"),
    }
}

/// An app whose command handler is the real one for each command a test sends.
async fn ipc_app(daemon: &SpawnedDaemon) -> IpcTestApp {
    IpcTestApp::connect(
        daemon,
        DAEMON_CONNECT_TIMEOUT,
        tauri::generate_handler![
            nodespace_app_lib::commands::nodes::create_node,
            nodespace_app_lib::commands::nodes::move_node,
            nodespace_app_lib::commands::nodes::update_node,
            nodespace_app_lib::commands::nodes::update_task_node,
            nodespace_app_lib::commands::nodes::update_person_node,
            nodespace_app_lib::commands::nodes::update_query_node,
            nodespace_app_lib::commands::nodes::update_play_node,
            nodespace_app_lib::commands::nodes::update_collection_node,
            nodespace_app_lib::commands::nodes::update_skill_node,
            nodespace_app_lib::commands::nodes::update_database_settings_node,
            nodespace_app_lib::commands::nodes::update_issue_node,
            nodespace_app_lib::commands::nodes::update_project_node,
            nodespace_app_lib::commands::nodes::update_software_project_node,
            nodespace_app_lib::commands::nodes::update_spec_node,
            nodespace_app_lib::commands::nodes::update_decision_node,
        ],
    )
    .await
}

/// Sends the frontend's recorded call `case` and returns the reply. `fill`
/// names the arguments the frontend cannot know (a node id, a version, a
/// parent); each must already be in the recorded call, as a dotted path.
fn send(app: &IpcTestApp, case: &str, fill: &[(&str, Value)]) -> Value {
    let calls = recorded_calls();
    let call = calls
        .get(case)
        .unwrap_or_else(|| panic!("no recorded frontend call `{case}`"));
    let command = call["command"].as_str().expect("a command name");
    let mut args = call["args"].clone();
    for (path, value) in fill {
        let mut slot = &mut args;
        for part in path.split('.') {
            slot = slot
                .get_mut(part)
                .unwrap_or_else(|| panic!("`{case}` has no argument `{path}`"));
        }
        *slot = value.clone();
    }
    app.invoke(command, args)
        .unwrap_or_else(|e| panic!("`{case}` ({command}) failed: {e}"))
}

fn version_of(node: &Value) -> i64 {
    node["version"].as_i64().expect("version must be a number")
}

/// A field a clear removed: absent, or null.
fn is_gone(node: &Value, field: &str) -> bool {
    node.get(field).is_none_or(Value::is_null)
}

/// One token of Rust source, enough to find `send(&app, "case"` call sites.
#[derive(Debug, PartialEq)]
enum Tok {
    Ident(String),
    Str(String),
    Punct(char),
}

/// Splits Rust source into identifiers, string literals (ordinary and raw) and
/// punctuation. Line and block comments are dropped, so a name that only a
/// comment or a string mentions is never taken for a call.
fn tokenize(src: &str) -> Vec<Tok> {
    let b: Vec<char> = src.chars().collect();
    let at = |i: usize| b.get(i).copied();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == '/' && at(i + 1) == Some('/') {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && at(i + 1) == Some('*') {
            let mut depth = 1;
            i += 2;
            while i < b.len() && depth > 0 {
                if b[i] == '/' && at(i + 1) == Some('*') {
                    depth += 1;
                    i += 2;
                } else if b[i] == '*' && at(i + 1) == Some('/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if c == 'r' && matches!(at(i + 1), Some('"') | Some('#')) && {
            let mut j = i + 1;
            while at(j) == Some('#') {
                j += 1;
            }
            at(j) == Some('"')
        } {
            let mut j = i + 1;
            let mut hashes = 0;
            while at(j) == Some('#') {
                hashes += 1;
                j += 1;
            }
            j += 1;
            let start = j;
            while j < b.len() && !(b[j] == '"' && (0..hashes).all(|k| at(j + 1 + k) == Some('#'))) {
                j += 1;
            }
            out.push(Tok::Str(b[start..j.min(b.len())].iter().collect()));
            i = j + 1 + hashes;
        } else if c == '"' {
            let mut j = i + 1;
            let mut text = String::new();
            while j < b.len() && b[j] != '"' {
                if b[j] == '\\' && j + 1 < b.len() {
                    text.push(b[j]);
                    j += 1;
                }
                text.push(b[j]);
                j += 1;
            }
            out.push(Tok::Str(text));
            i = j + 1;
        } else if c == '\'' && at(i + 1) == Some('\\') {
            // An escaped char literal such as '\n' or '\''.
            i += 3;
            while i < b.len() && b[i - 1] != '\'' {
                i += 1;
            }
        } else if c == '\'' && at(i + 2) == Some('\'') {
            i += 3;
        } else if c.is_alphanumeric() || c == '_' {
            let start = i;
            while i < b.len() && (b[i].is_alphanumeric() || b[i] == '_') {
                i += 1;
            }
            out.push(Tok::Ident(b[start..i].iter().collect()));
        } else {
            if !c.is_whitespace() {
                out.push(Tok::Punct(c));
            }
            i += 1;
        }
    }
    out
}

/// The names of the recorded calls `src` sends: the string after
/// `send(&app,` at a real call site (not the definition, not a comment, not
/// text inside a string).
fn sent_cases_in(src: &str) -> Vec<String> {
    let toks = tokenize(src);
    let mut cases = Vec::new();
    for (i, w) in toks.windows(6).enumerate() {
        if let [Tok::Ident(f), Tok::Punct('('), Tok::Punct('&'), Tok::Ident(a), Tok::Punct(','), Tok::Str(name)] =
            w
        {
            let defined = i > 0 && toks[i - 1] == Tok::Ident("fn".to_string());
            if f == "send" && a == "app" && !defined {
                cases.push(name.clone());
            }
        }
    }
    cases
}

fn sent_cases() -> Vec<String> {
    sent_cases_in(SOURCE)
}

/// The call-site check is not fooled by a name in a comment (line, trailing or
/// block), in a string or in a raw string, nor by the definition of `send`.
#[test]
fn the_call_site_check_reads_only_real_calls() {
    let src = r##"
        // send(&app, "line_comment", &[]);
        /* send(&app, "block_comment", &[]); */
        fn send(app: &IpcTestApp, case: &str) {}
        fn test() {
            send(&app, "real_call", &[]); // send(&app, "trailing_comment", &[]);
            let s = "send(&app, \"in_string\", &[])";
            let r = r#"send(&app, "in_raw_string", &[])"#;
            send(
                &app ,
                "real_multiline_call",
                &[],
            );
        }
    "##;
    assert_eq!(
        sent_cases_in(src),
        vec!["real_call".to_string(), "real_multiline_call".to_string()]
    );
}

/// A recorded call that no test in this file sends would pin nothing, and a
/// test cannot send a call the frontend does not record.
#[test]
fn every_recorded_frontend_call_is_sent_by_a_seam_test() {
    let sent = sent_cases();
    let recorded = recorded_calls();
    for case in recorded.keys() {
        assert!(
            sent.contains(case),
            "no seam test sends the recorded frontend call `{case}`"
        );
    }
    for case in &sent {
        assert!(
            recorded.contains_key(case),
            "a seam test sends `{case}`, which the frontend test does not record"
        );
    }
}

/// Creates a node of `node_type` with `properties`, as a test's setup.
async fn create_typed(
    state: &tauri::State<'_, nodespace_app_lib::services::GrpcClient>,
    node_type: &str,
    content: &str,
    properties: Value,
) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    create_node(
        state.clone(),
        CreateNodeInput {
            id: id.clone(),
            node_type: node_type.to_string(),
            content: content.to_string(),
            parent_id: None,
            insert_position: None,
            properties,
            collection_id: None,
            compare_skills: false,
        },
    )
    .await
    .unwrap_or_else(|e| panic!("create {node_type} failed: {}", e.message));
    id
}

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
#[tokio::test(flavor = "multi_thread")]
async fn task_tri_state_update_clear_set_no_change_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

    let id = uuid::Uuid::new_v4().to_string();
    create_node(state.clone(), task_input(&id))
        .await
        .expect("create task failed");

    // Set: priority -> "high", status -> in_progress.
    let updated = send(
        &app,
        "task_set",
        &[("id", json!(id)), ("version", json!(1))],
    );
    assert_eq!(updated["priority"], json!("high"));
    assert_eq!(updated["status"], json!("in_progress"));
    assert_eq!(updated["dueDate"], json!("2026-12-24"));
    assert_eq!(updated["startedAt"], json!("2026-12-01"));
    assert_eq!(updated["completedAt"], json!("2026-12-20"));
    let version_after_set = version_of(&updated);

    // Clear: priority -> None must round-trip to "no priority", not the
    // literal string "null" or an unset-vs-cleared ambiguity — the exact
    // regression the tri-state encoding exists to prevent.
    let cleared = send(
        &app,
        "task_clear",
        &[("id", json!(id)), ("version", json!(version_after_set))],
    );
    assert!(
        cleared["priority"].is_null(),
        "cleared priority must be null, got: {:?}",
        cleared["priority"]
    );
    // The date clears: each date is gone, not left as it was.
    for field in ["dueDate", "startedAt", "completedAt"] {
        assert!(is_gone(&cleared, field), "cleared {field} must be gone");
    }
    // No-change: status must still be in_progress — clearing priority must
    // not have touched a field the update didn't mention.
    assert_eq!(cleared["status"], json!("in_progress"));
}

/// create → typed person update → read back carries typed fields and the templated title
#[tokio::test(flavor = "multi_thread")]
async fn person_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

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

    let updated = send(
        &app,
        "person_set",
        &[("id", json!(id)), ("version", json!(1))],
    );
    assert_eq!(updated["firstName"], json!("Ada"));
    assert_eq!(updated["lastName"], json!("Lovelace"));
    assert_eq!(updated["email"], json!("ada@example.com"));
    assert_eq!(updated["title"], json!("Ada Lovelace"));
    assert_eq!(updated["properties"], json!({}));
    let version = updated["version"]
        .as_i64()
        .expect("version must be a number");

    let cleared = send(
        &app,
        "person_clear",
        &[("id", json!(id)), ("version", json!(version))],
    );
    for field in ["firstName", "lastName", "email"] {
        assert!(is_gone(&cleared, field), "cleared {field} must be gone");
    }
}

/// create → typed query update → read back carries typed fields
#[tokio::test(flavor = "multi_thread")]
async fn query_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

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

    let updated = send(
        &app,
        "query_set",
        &[("id", json!(id)), ("version", json!(1))],
    );
    assert_eq!(updated["targetType"], json!("issue"));
    assert_eq!(updated["generatedBy"], json!("ai"));
    assert_eq!(updated["filters"][0]["property"], json!("status"));
    assert_eq!(updated["viewConfig"]["kanban"]["groupBy"], json!("status"));
    assert_eq!(updated["sorting"][0]["field"], json!("status"));
    assert_eq!(updated["limit"], json!(25));
    assert_eq!(updated["generatorContext"], json!("made by hand"));
    assert_eq!(updated["properties"], json!({}));
    let version = updated["version"]
        .as_i64()
        .expect("version must be a number");

    let cleared = send(
        &app,
        "query_clear",
        &[("id", json!(id)), ("version", json!(version))],
    );
    for field in ["sorting", "generatorContext", "viewConfig"] {
        assert!(is_gone(&cleared, field), "cleared {field} must be gone");
    }
    assert_ne!(
        cleared["limit"],
        json!(25),
        "cleared limit must not stay 25"
    );

    let reread = get_node(state.clone(), id.clone())
        .await
        .expect("get_node failed")
        .expect("query must exist");
    assert_eq!(reread["filters"][0]["value"], json!("open"));
}

/// create → typed play update → read back carries typed fields
#[tokio::test(flavor = "multi_thread")]
async fn play_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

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

    let updated = send(
        &app,
        "play_set",
        &[("id", json!(id)), ("version", json!(1))],
    );
    assert_eq!(updated["rules"][0]["name"], json!("greet"));
    assert_eq!(
        updated["rules"][0]["trigger"]["select"],
        json!({ "target_type": "task" })
    );
    assert_eq!(updated["description"], json!("Greets new tasks"));
    assert_eq!(updated["enabled"], json!(false));
    assert_eq!(updated["properties"], json!({}));
    let version = updated["version"]
        .as_i64()
        .expect("version must be a number");

    let cleared = send(
        &app,
        "play_clear",
        &[("id", json!(id)), ("version", json!(version))],
    );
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
#[tokio::test(flavor = "multi_thread")]
async fn collection_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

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

    let updated = send(
        &app,
        "collection_set",
        &[("id", json!(id)), ("version", json!(1))],
    );
    assert_eq!(updated["description"], json!("Accounts we bill"));
    assert_eq!(updated["content"], json!("contract-clients"));
    assert_eq!(updated["properties"], json!({}));
    let version = updated["version"]
        .as_i64()
        .expect("version must be a number");

    let cleared = send(
        &app,
        "collection_clear",
        &[("id", json!(id)), ("version", json!(version))],
    );
    assert!(
        cleared.get("description").is_none(),
        "cleared description must be absent"
    );
}

/// create → typed skill update → read back carries typed fields
#[tokio::test(flavor = "multi_thread")]
async fn skill_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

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

    let updated = send(
        &app,
        "skill_set",
        &[("id", json!(id)), ("version", json!(1))],
    )["node"]
        .clone();
    assert_eq!(updated["useFor"], json!("Update a record"));
    assert_eq!(updated["notFor"], json!("Delete records"));
    assert_eq!(updated["toolWhitelist"], json!(["update_node", "get_node"]));
    assert_eq!(updated["maxIterations"], json!(4));
    assert_eq!(updated["role"], json!("procedure"));
    assert_eq!(updated["properties"], json!({}));
    let version = updated["version"]
        .as_i64()
        .expect("version must be a number");

    let cleared = send(
        &app,
        "skill_clear",
        &[("id", json!(id)), ("version", json!(version))],
    )["node"]
        .clone();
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
#[tokio::test(flavor = "multi_thread")]
async fn skill_saves_return_the_closest_skills_when_asked() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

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

    let use_for = send(
        &app,
        "skill_change_use_for",
        &[("id", json!(id)), ("version", json!(2))],
    );
    assert!(
        !use_for["skillComparison"].is_null(),
        "a typed save that changes use_for and asks gets a comparison"
    );
    assert_eq!(
        use_for["node"]["useFor"],
        json!("File and submit an expense report")
    );

    let renamed = send(
        &app,
        "update_node_rename_comparing_skills",
        &[("id", json!(id)), ("version", json!(3))],
    );
    assert!(
        !renamed["skillComparison"].is_null(),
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
#[tokio::test(flavor = "multi_thread")]
async fn database_settings_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

    let id = "database-settings-singleton".to_string();
    let settings = get_node(state.clone(), id.clone())
        .await
        .expect("get_node failed")
        .expect("the settings singleton must exist");
    assert_eq!(settings["requiredExtensions"], json!([]));
    assert_eq!(settings["captureEnabled"], json!(false));
    assert_eq!(settings["providers"], json!([]));
    let version = settings["version"]
        .as_i64()
        .expect("version must be a number");

    let updated = send(
        &app,
        "database_settings_set",
        &[("id", json!(id)), ("version", json!(version))],
    );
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

    let cleared = send(
        &app,
        "database_settings_clear",
        &[("id", json!(id)), ("version", json!(version))],
    );
    assert_eq!(cleared["requiredExtensions"], json!([]));
    assert_eq!(cleared["captureEnabled"], json!(false));
    assert_eq!(cleared["providers"], json!([]));
}

/// createNode honors an explicit InsertPosition the same way move/reorder do
#[tokio::test(flavor = "multi_thread")]
async fn create_node_insert_position_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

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

    send(
        &app,
        "create_node_insert_beginning",
        &[
            ("node.id", json!(second_id)),
            ("node.parentId", json!(parent_id)),
        ],
    );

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
#[tokio::test(flavor = "multi_thread")]
async fn move_node_insert_position_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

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

    send(
        &app,
        "move_node_insert_beginning",
        &[
            ("nodeId", json!(moving_id)),
            ("version", json!(1)),
            ("newParentId", json!(parent_b_id)),
        ],
    );

    let children = get_children(state.clone(), parent_b_id)
        .await
        .expect("get_children failed");
    let child_ids: Vec<String> = children
        .iter()
        .map(|n| n["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(child_ids, vec![moving_id, staying_id]);
}

/// A create with no parent and no position: the frontend sends explicit nulls,
/// and the node lands at the root.
#[tokio::test(flavor = "multi_thread")]
async fn create_node_with_null_parent_and_position_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

    let id = uuid::Uuid::new_v4().to_string();
    send(&app, "create_node_root_defaults", &[("node.id", json!(id))]);

    let created = get_node(state.clone(), id.clone())
        .await
        .expect("get_node failed")
        .expect("the node must exist");
    assert_eq!(created["content"], json!("at the root"));
}

/// A move to the root: the frontend sends explicit nulls for the parent and
/// the position.
#[tokio::test(flavor = "multi_thread")]
async fn move_node_to_root_with_null_parent_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

    let parent_id = uuid::Uuid::new_v4().to_string();
    let child_id = uuid::Uuid::new_v4().to_string();
    create_node(state.clone(), text_input(&parent_id, "parent", None))
        .await
        .expect("create parent failed");
    create_node(
        state.clone(),
        text_input(&child_id, "child", Some(parent_id.clone())),
    )
    .await
    .expect("create child failed");

    send(
        &app,
        "move_node_to_root",
        &[("nodeId", json!(child_id)), ("version", json!(1))],
    );

    let children = get_children(state.clone(), parent_id)
        .await
        .expect("get_children failed");
    assert!(children.is_empty(), "the moved node left its parent");
}

/// An issue's typed update: the fields it shares with a task, and its pull
/// request and commits. The update crosses a second JSON hop (the command
/// re-encodes it for the daemon), so a clear read back from the daemon covers
/// both hops.
#[tokio::test(flavor = "multi_thread")]
async fn issue_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

    let id = create_typed(&state, "issue", "contract issue", json!({})).await;

    let updated = send(
        &app,
        "issue_set",
        &[("id", json!(id)), ("version", json!(1))],
    );
    assert_eq!(updated["status"], json!("in_review"));
    assert_eq!(updated["priority"], json!("high"));
    assert_eq!(updated["dueDate"], json!("2026-12-24"));
    assert_eq!(updated["startedAt"], json!("2026-12-01"));
    assert_eq!(updated["completedAt"], json!("2026-12-20"));
    assert_eq!(
        updated["pullRequest"],
        json!({ "title": "PR 7", "url": "https://example.com/pull/7" })
    );
    assert_eq!(updated["commits"][0]["title"], json!("PR 7"));
    let version = version_of(&updated);

    let cleared = send(
        &app,
        "issue_clear",
        &[("id", json!(id)), ("version", json!(version))],
    );
    for field in [
        "priority",
        "dueDate",
        "startedAt",
        "completedAt",
        "pullRequest",
        "commits",
    ] {
        assert!(is_gone(&cleared, field), "cleared {field} must be gone");
    }
    assert_eq!(cleared["status"], json!("in_review"));
}

/// A project's typed update: status, priority and the two dates.
#[tokio::test(flavor = "multi_thread")]
async fn project_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

    let id = create_typed(&state, "project", "contract project", json!({})).await;

    let updated = send(
        &app,
        "project_set",
        &[("id", json!(id)), ("version", json!(1))],
    );
    assert_eq!(updated["status"], json!("active"));
    assert_eq!(updated["priority"], json!("high"));
    assert_eq!(updated["startDate"], json!("2026-12-01"));
    assert_eq!(updated["endDate"], json!("2026-12-31"));
    let version = version_of(&updated);

    let cleared = send(
        &app,
        "project_clear",
        &[("id", json!(id)), ("version", json!(version))],
    );
    for field in ["priority", "startDate", "endDate"] {
        assert!(is_gone(&cleared, field), "cleared {field} must be gone");
    }
    assert_eq!(cleared["status"], json!("active"));
}

/// A software project's typed update: a project's fields, its repository and
/// its checkout folder. Re-encoded for the daemon like an issue's.
#[tokio::test(flavor = "multi_thread")]
async fn software_project_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

    let id = create_typed(&state, "software-project", "contract software", json!({})).await;

    let updated = send(
        &app,
        "software_project_set",
        &[("id", json!(id)), ("version", json!(1))],
    );
    assert_eq!(updated["status"], json!("active"));
    assert_eq!(updated["priority"], json!("high"));
    assert_eq!(updated["startDate"], json!("2026-12-01"));
    assert_eq!(updated["endDate"], json!("2026-12-31"));
    assert_eq!(
        updated["repository"],
        json!({ "title": "apollo", "url": "https://example.com/apollo" })
    );
    assert_eq!(updated["checkoutPath"], json!("/work/apollo"));
    let version = version_of(&updated);

    let cleared = send(
        &app,
        "software_project_clear",
        &[("id", json!(id)), ("version", json!(version))],
    );
    for field in [
        "priority",
        "startDate",
        "endDate",
        "repository",
        "checkoutPath",
    ] {
        assert!(is_gone(&cleared, field), "cleared {field} must be gone");
    }
}

/// A spec's typed update: objective and boundaries (clearable) and its status.
#[tokio::test(flavor = "multi_thread")]
async fn spec_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

    let id = create_typed(&state, "spec", "contract spec", json!({})).await;

    let updated = send(
        &app,
        "spec_set",
        &[("id", json!(id)), ("version", json!(1))],
    );
    assert_eq!(updated["objective"], json!("Ship it"));
    assert_eq!(updated["boundaries"], json!("Do not touch the gate"));
    let version = version_of(&updated);

    let cleared = send(
        &app,
        "spec_clear",
        &[("id", json!(id)), ("version", json!(version))],
    );
    for field in ["objective", "boundaries"] {
        assert!(is_gone(&cleared, field), "cleared {field} must be gone");
    }
    assert_eq!(cleared["specStatus"], json!("draft"));

    // The status moves off its default: a status the update drops or never
    // delivers would leave the spec a draft.
    let superseded = send(
        &app,
        "spec_supersede",
        &[("id", json!(id)), ("version", json!(version_of(&cleared)))],
    );
    assert_eq!(superseded["specStatus"], json!("superseded"));
}

/// A decision's typed update: its status, which has no clear.
#[tokio::test(flavor = "multi_thread")]
async fn decision_typed_update_through_the_command_layer() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let app = ipc_app(&daemon).await;

    let id = create_typed(&state, "decision", "contract decision", json!({})).await;

    let updated = send(
        &app,
        "decision_set",
        &[("id", json!(id)), ("version", json!(1))],
    );
    assert_eq!(updated["decisionStatus"], json!("superseded"));
}
