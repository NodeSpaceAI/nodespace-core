//! The `get_node_context`, `delete_relationship` and `update_relationship`
//! tools, and `create_relationship`'s `edge_data`: a node read with what its
//! paths reach and the skills attached along the way, a skill detached again,
//! and a skill link's offered mark set and removed, through the production
//! `GraphToolExecutor::execute` surface against a real store (ADR-094 §2 and
//! §3), and their place in the tool registry and the seeded skills.

use std::sync::Arc;

use nodespace_agent::local_agent::tools::{GraphToolExecutor, Tool};
use nodespace_agent::skill_pipeline::{seed_tool_nodes, skill_seeds};
use nodespace_agent::{AgentToolExecutor, ToolResult};
use nodespace_core::db::SqliteStore;
use nodespace_core::models::{
    Node, NodeUpdate, SkillFields, SKILL_APPLIES_TO, SKILL_APPLIES_TO_OFFERED, SKILL_ATTACHED_TO,
};
use nodespace_core::ops::OpsError;
use nodespace_core::services::NodeService;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::RwLock;

async fn make_executor() -> (GraphToolExecutor, Arc<NodeService>, TempDir) {
    let tmp = TempDir::new().unwrap();
    let mut store: Arc<SqliteStore> =
        Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
    let ns = Arc::new(NodeService::new(&mut store).await.unwrap());
    let executor = GraphToolExecutor {
        node_service: Some(ns.clone()),
        embedding_service: Arc::new(RwLock::new(None)),
        inference_engine: None,
        playbook_lifecycle: None,
    };
    (executor, ns, tmp)
}

async fn call(executor: &GraphToolExecutor, tool: &str, args: Value) -> ToolResult {
    executor
        .execute(tool, args)
        .await
        .unwrap_or_else(|e| panic!("{tool} must return a tool result: {e}"))
}

/// The error a tool call is refused with.
async fn refusal(executor: &GraphToolExecutor, tool: &str, args: Value) -> String {
    match executor.execute(tool, args).await {
        Ok(result) => panic!("{tool} must be refused: {}", result.result),
        Err(e) => e.to_string(),
    }
}

struct Fixture {
    project: String,
    task: String,
    skill: String,
}

/// A project with one task, the task with one checkbox, and a skill attached
/// to the project.
async fn seed(ns: &Arc<NodeService>) -> Fixture {
    let create = |node_type: &str, content: &str| {
        let node = Node::new(node_type.to_string(), content.to_string(), json!({}));
        async move { ns.create_node(node).await.expect("the node is created") }
    };
    let project = create("project", "Apollo").await;
    let task = create("task", "Write the spec").await;
    ns.create_relationship(&project, "tasks", &task, json!({}))
        .await
        .unwrap();
    let checkbox = create("checkbox", "- [ ] Draft it").await;
    ns.create_relationship(&task, "has_child", &checkbox, json!({}))
        .await
        .unwrap();

    let skill = ns
        .create_node(
            SkillFields::new("Project standards.", &["get_node"], 2).into_node("Standards"),
        )
        .await
        .unwrap();
    let step = create("text", "Name things plainly.").await;
    ns.create_relationship(&skill, "has_child", &step, json!({}))
        .await
        .unwrap();
    ns.create_relationship(&skill, SKILL_ATTACHED_TO, &project, json!({}))
        .await
        .unwrap();
    Fixture {
        project,
        task,
        skill,
    }
}

/// The entry of a context read for the path `names`. A task's read starts
/// with the context paths its type ships with, so an entry is found by path.
fn path_entry<'a>(context: &'a Value, names: &[&str]) -> &'a Value {
    context["paths"]
        .as_array()
        .expect("paths")
        .iter()
        .find(|entry| entry["path"] == json!(names))
        .unwrap_or_else(|| panic!("the read followed no path {names:?}: {context}"))
}

/// The paths a context read followed, each as its names.
fn paths_followed(context: &Value) -> Vec<Value> {
    context["paths"]
        .as_array()
        .expect("paths")
        .iter()
        .map(|entry| entry["path"].clone())
        .collect()
}

#[tokio::test]
async fn get_node_context_returns_the_node_what_its_paths_reach_and_the_attached_skills() {
    let (executor, ns, _tmp) = make_executor().await;
    let fixture = seed(&ns).await;

    let result = call(
        &executor,
        "get_node_context",
        json!({
            "id": format!("nodespace://{}", fixture.task),
            "paths": [["project"]],
            "format": "json",
        }),
    )
    .await;
    assert!(!result.is_error, "{}", result.result);
    let context = &result.result;

    assert_eq!(context["node"]["title"], "Write the spec");
    let task_version = ns.get_node(&fixture.task).await.unwrap().unwrap().version;
    assert_eq!(context["node"]["node_version"], task_version);
    // The body holds the checkbox, so it is not listed again beside it.
    assert!(context["node"].get("checkboxes").is_none(), "{context}");
    let checkboxes = context["node"]["body"]["children"]
        .as_array()
        .expect("items");
    assert_eq!(checkboxes.len(), 1);
    assert_eq!(checkboxes[0]["content"], "- [ ] Draft it");

    let to_project = path_entry(context, &["project"]);
    assert_eq!(to_project["count"], 1);
    assert_eq!(
        to_project["nodes"][0]["id"],
        format!("nodespace://{}", fixture.project)
    );

    let skills = context["skills"].as_array().expect("skills");
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0]["name"], "Standards");
    assert_eq!(
        skills[0]["attached_to"],
        json!([format!("nodespace://{}", fixture.project)])
    );
    assert!(skills[0]["instructions"]
        .as_str()
        .is_some_and(|body| body.contains("Name things plainly.")));

    // The path asked for is one `task` ships with as a context path, so it
    // is followed once, and a read given no path is the same read.
    let shipped = [json!(["project"])];
    assert_eq!(paths_followed(context), shipped);
    let unasked = call(&executor, "get_node_context", json!({ "id": fixture.task })).await;
    assert_eq!(paths_followed(&unasked.result), shipped);
    assert_eq!(unasked.result["skills"], context["skills"]);
    assert_eq!(unasked.result["version"], context["version"]);

    // A node of a type with no context paths comes back alone.
    let note = ns
        .create_node(Node::new(
            "text".to_string(),
            "A note".to_string(),
            json!({}),
        ))
        .await
        .unwrap();
    let alone = call(&executor, "get_node_context", json!({ "id": note })).await;
    assert_eq!(alone.result["paths"], json!([]));
    assert_eq!(alone.result["skills"], json!([]));

    // An item is ticked by the id and version the read gave for it, and the
    // version it gave is refused once the item has changed.
    let tick = json!({
        "id": checkboxes[0]["id"],
        "content": "- [x] Draft it",
        "version": checkboxes[0]["node_version"],
    });
    let ticked = call(&executor, "update_node", tick.clone()).await;
    assert!(!ticked.is_error, "{}", ticked.result);
    let mut untick = tick;
    untick["content"] = json!("- [ ] Draft it");
    let stale = executor
        .execute("update_node", untick)
        .await
        .expect_err("a version the item has moved past is refused");
    assert!(
        stale.to_string().contains("has changed since it was read"),
        "{stale}"
    );
}

#[tokio::test]
async fn get_node_context_says_which_path_name_does_not_apply() {
    let (executor, ns, _tmp) = make_executor().await;
    let fixture = seed(&ns).await;

    let result = call(
        &executor,
        "get_node_context",
        json!({ "id": fixture.task, "paths": [["project", "sponsor"]] }),
    )
    .await;
    assert!(result.is_error, "expected a tool error: {}", result.result);
    let message = result.result["error"].as_str().expect("an error message");
    assert!(
        message.contains("path 'project.sponsor'") && message.contains("'sponsor' is not declared"),
        "{message}"
    );
}

#[tokio::test]
async fn delete_relationship_detaches_a_skill_from_the_next_read() {
    let (executor, ns, _tmp) = make_executor().await;
    let fixture = seed(&ns).await;
    let read = || {
        call(
            &executor,
            "get_node_context",
            json!({ "id": fixture.project }),
        )
    };
    assert_eq!(read().await.result["skills"].as_array().unwrap().len(), 1);

    let args = json!({
        "from_id": format!("nodespace://{}", fixture.skill),
        "to_id": fixture.project,
        "relationship_type": "attached_to",
    });
    let detached = call(&executor, "delete_relationship", args.clone()).await;
    assert!(!detached.is_error, "{}", detached.result);
    assert_eq!(detached.result["deleted"], true);
    assert_eq!(
        detached.result["from_id"],
        format!("nodespace://{}", fixture.skill)
    );
    assert_eq!(read().await.result["skills"], json!([]));

    // Removing a link that is already gone changes nothing and succeeds.
    // The result says nothing was removed, so no deletion is reported.
    let again = call(&executor, "delete_relationship", args).await;
    assert!(!again.is_error, "{}", again.result);
    assert_eq!(again.result["deleted"], false);
    assert!(again.result["note"]
        .as_str()
        .is_some_and(|note| note.contains("nothing was removed")));
}

/// The skill's `applies_to` link to `task` as stored: its attributes, or
/// `None` when there is no such link.
async fn applies_to_task(ns: &Arc<NodeService>, skill: &str) -> Option<Value> {
    ns.store()
        .get_relationship_record(skill, "task", SKILL_APPLIES_TO)
        .await
        .unwrap()
        .map(|record| record.properties)
}

/// The skills whose `applies_to` link to `task` carries the offered mark, as
/// the store reads them when a request brings `task` into play.
async fn offered_for_task(ns: &Arc<NodeService>) -> Vec<String> {
    ns.store()
        .get_flagged_edge_targets(SKILL_APPLIES_TO, SKILL_APPLIES_TO_OFFERED)
        .await
        .unwrap()
        .into_iter()
        .filter(|(_, types)| types.iter().any(|t| t == "task"))
        .map(|(skill, _)| skill)
        .collect()
}

#[tokio::test]
async fn create_relationship_links_a_skill_to_a_type_with_the_offered_mark() {
    let (executor, ns, _tmp) = make_executor().await;
    let fixture = seed(&ns).await;

    let created = call(
        &executor,
        "create_relationship",
        json!({
            "from_id": fixture.skill,
            "relationship_type": "applies_to",
            "to_id": "task",
            "edge_data": { "offered": true },
        }),
    )
    .await;
    assert!(!created.is_error, "{}", created.result);
    assert_eq!(
        applies_to_task(&ns, &fixture.skill).await,
        Some(json!({ "offered": true }))
    );
    assert_eq!(offered_for_task(&ns).await, vec![fixture.skill.clone()]);
}

#[tokio::test]
async fn update_relationship_sets_and_removes_the_offered_mark() {
    let (executor, ns, _tmp) = make_executor().await;
    let fixture = seed(&ns).await;
    let created = call(
        &executor,
        "create_relationship",
        json!({
            "from_id": fixture.skill,
            "relationship_type": "applies_to",
            "to_id": "task",
        }),
    )
    .await;
    assert!(!created.is_error, "{}", created.result);
    assert_eq!(offered_for_task(&ns).await, Vec::<String>::new());

    let update = |edge_data: Value| {
        call(
            &executor,
            "update_relationship",
            json!({
                "from_id": format!("nodespace://{}", fixture.skill),
                "relationship_type": "applies_to",
                "to_id": "task",
                "edge_data": edge_data,
            }),
        )
    };

    let marked = update(json!({ "offered": true })).await;
    assert!(!marked.is_error, "{}", marked.result);
    assert_eq!(marked.result["updated"], true);
    assert_eq!(marked.result["previous_edge_data"], json!({}));
    assert_eq!(marked.result["edge_data"], json!({ "offered": true }));
    assert_eq!(offered_for_task(&ns).await, vec![fixture.skill.clone()]);

    // An empty object names nothing to change, so the mark stays.
    let unchanged = update(json!({})).await;
    assert!(!unchanged.is_error, "{}", unchanged.result);
    assert_eq!(offered_for_task(&ns).await, vec![fixture.skill.clone()]);

    let unmarked = update(json!({ "offered": null })).await;
    assert!(!unmarked.is_error, "{}", unmarked.result);
    assert_eq!(
        unmarked.result["previous_edge_data"],
        json!({ "offered": true })
    );
    assert_eq!(applies_to_task(&ns, &fixture.skill).await, Some(json!({})));
    assert_eq!(offered_for_task(&ns).await, Vec::<String>::new());

    // A link that does not exist is not created by an update.
    let missing = refusal(
        &executor,
        "update_relationship",
        json!({
            "from_id": fixture.skill,
            "relationship_type": "applies_to",
            "to_id": "issue",
            "edge_data": { "offered": true },
        }),
    )
    .await;
    assert!(missing.contains("does not exist"), "{missing}");
}

/// An update changes only the attributes it names: no agent tool shows a
/// link's attributes, so a whole replacement would erase ones the model never
/// saw, such as the order a child is kept in or another attribute on a skill
/// link.
#[tokio::test]
async fn update_relationship_keeps_the_attributes_it_does_not_name() {
    let (executor, ns, _tmp) = make_executor().await;
    let fixture = seed(&ns).await;
    ns.create_relationship(
        &fixture.skill,
        SKILL_APPLIES_TO,
        "task",
        json!({ "weight": 3 }),
    )
    .await
    .unwrap();

    let marked = call(
        &executor,
        "update_relationship",
        json!({
            "from_id": fixture.skill,
            "relationship_type": "applies_to",
            "to_id": "task",
            "edge_data": { "offered": true },
        }),
    )
    .await;
    assert!(!marked.is_error, "{}", marked.result);
    assert_eq!(
        applies_to_task(&ns, &fixture.skill).await,
        Some(json!({ "weight": 3, "offered": true }))
    );

    // A child's order lives on its has_child edge.
    let order = |ns: Arc<NodeService>, parent: String, child: String| async move {
        ns.store()
            .get_relationship_record(&parent, &child, "has_child")
            .await
            .unwrap()
            .expect("the child edge exists")
            .properties["order"]
            .clone()
    };
    let child = ns
        .get_children(&fixture.task)
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("the task has its checkbox")
        .id;
    let before = order(ns.clone(), fixture.task.clone(), child.clone()).await;
    assert!(before.is_number(), "{before}");

    let noted = call(
        &executor,
        "update_relationship",
        json!({
            "from_id": fixture.task,
            "relationship_type": "has_child",
            "to_id": child,
            "edge_data": { "note": "first" },
        }),
    )
    .await;
    assert!(!noted.is_error, "{}", noted.result);
    assert_eq!(
        order(ns.clone(), fixture.task.clone(), child.clone()).await,
        before
    );
}

/// A mark that is not a boolean is refused, on create and on update, with
/// the message the CLI is given for the same write: the daemon answers it
/// with the `OpsError` the store's refusal becomes, and the agent reaches the
/// same validation through the same operations, so the two cannot drift apart.
#[tokio::test]
async fn a_mark_that_is_not_a_boolean_is_refused_as_the_cli_is() {
    let (executor, ns, _tmp) = make_executor().await;
    let fixture = seed(&ns).await;
    let not_a_boolean = json!({ "offered": "true" });

    let store_message = ns
        .create_relationship(
            &fixture.skill,
            SKILL_APPLIES_TO,
            "task",
            not_a_boolean.clone(),
        )
        .await
        .map_err(OpsError::from)
        .expect_err("the store refuses a string mark")
        .to_string();
    assert!(store_message.contains("is a boolean"), "{store_message}");
    assert_eq!(applies_to_task(&ns, &fixture.skill).await, None);

    let args = json!({
        "from_id": fixture.skill,
        "relationship_type": "applies_to",
        "to_id": "task",
        "edge_data": not_a_boolean,
    });
    let message = refusal(&executor, "create_relationship", args.clone()).await;
    assert!(message.contains(&store_message), "{message}");
    assert_eq!(applies_to_task(&ns, &fixture.skill).await, None);

    ns.create_relationship(&fixture.skill, SKILL_APPLIES_TO, "task", json!({}))
        .await
        .unwrap();
    let store_message = ns
        .update_relationship_properties(&fixture.skill, SKILL_APPLIES_TO, "task", not_a_boolean)
        .await
        .map_err(OpsError::from)
        .expect_err("the store refuses a string mark")
        .to_string();
    let message = refusal(&executor, "update_relationship", args).await;
    assert!(message.contains(&store_message), "{message}");
    assert_eq!(applies_to_task(&ns, &fixture.skill).await, Some(json!({})));
}

/// A saved query's run hands over the skills attached to the query, once,
/// beside its nodes; a query with none attached has no `skills` key.
#[tokio::test]
async fn run_query_returns_the_skills_attached_to_the_query() {
    let (executor, ns, _tmp) = make_executor().await;
    let fixture = seed(&ns).await;
    let queue = ns
        .create_node(Node::new(
            "query".to_string(),
            "All tasks".to_string(),
            json!({ "target_type": "task", "filters": [] }),
        ))
        .await
        .unwrap();

    let bare = call(&executor, "run_query", json!({ "query": "All tasks" })).await;
    assert_eq!(bare.result["count"], 1);
    assert!(bare.result.get("skills").is_none(), "{}", bare.result);

    ns.create_relationship(&fixture.skill, SKILL_ATTACHED_TO, &queue, json!({}))
        .await
        .unwrap();
    let run = call(&executor, "run_query", json!({ "query": "All tasks" })).await;
    let skills = run.result["skills"].as_array().expect("skills");
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0]["name"], "Standards");
    assert_eq!(
        skills[0]["attached_to"],
        json!([format!("nodespace://{queue}")])
    );
    assert!(skills[0]["instructions"]
        .as_str()
        .is_some_and(|body| body.contains("Name things plainly.")));
}

/// A schema's context paths are declared through `update_schema`, and a
/// context read then follows them unasked. The read's version is returned
/// with it, and alone when only it is asked for (ADR-094 §2 and §7).
#[tokio::test]
async fn get_node_context_follows_the_types_context_paths_and_returns_a_version() {
    let (executor, ns, _tmp) = make_executor().await;
    let fixture = seed(&ns).await;

    let refused = call(
        &executor,
        "update_schema",
        json!({ "schema_id": "task", "add_context_paths": ["sponsor"] }),
    )
    .await;
    assert!(refused.is_error, "{}", refused.result);
    assert!(
        refused.result["error"]
            .as_str()
            .is_some_and(|message| message.contains("Context path 'sponsor'")),
        "{}",
        refused.result
    );
    // One `task` ships with is already declared.
    let already = call(
        &executor,
        "update_schema",
        json!({ "schema_id": "task", "add_context_paths": ["project"] }),
    )
    .await;
    assert!(already.is_error, "{}", already.result);
    let declared = call(
        &executor,
        "update_schema",
        json!({ "schema_id": "task", "add_context_paths": ["project.tasks"] }),
    )
    .await;
    assert!(!declared.is_error, "{}", declared.result);
    assert_eq!(declared.result["contextPathsAdded"], 1);

    let read = call(&executor, "get_node_context", json!({ "id": fixture.task })).await;
    assert!(!read.is_error, "{}", read.result);
    // The paths it ships with, then the one declared here.
    assert_eq!(paths_followed(&read.result).len(), 2);
    assert_eq!(
        path_entry(&read.result, &["project", "tasks"])["nodes"][0]["id"],
        format!("nodespace://{}", fixture.task)
    );
    assert_eq!(read.result["skills"][0]["name"], "Standards");
    let version = read.result["version"].as_str().expect("a version");
    assert!(!version.is_empty());

    let alone = call(
        &executor,
        "get_node_context",
        json!({ "id": fixture.task, "version_only": true }),
    )
    .await;
    assert_eq!(alone.result, json!({ "version": version }));

    // The project changed, so the task's read has moved on.
    let project = ns.get_node(&fixture.project).await.unwrap().unwrap();
    ns.update_node(
        &fixture.project,
        project.version,
        nodespace_core::models::NodeUpdate::new().with_content("Apollo 2".to_string()),
    )
    .await
    .unwrap();
    let after = call(
        &executor,
        "get_node_context",
        json!({ "id": fixture.task, "version_only": true }),
    )
    .await;
    assert_ne!(after.result["version"], json!(version));
}

/// A run with context returns each item as a context read returns it, with
/// every skill once: the one attached to the query the item matches, and the
/// one attached to a node the item's context paths reach (ADR-094 §4).
#[tokio::test]
async fn run_query_with_context_returns_each_item_with_its_skills() {
    let (executor, ns, _tmp) = make_executor().await;
    let fixture = seed(&ns).await;
    let second = ns
        .create_node(Node::new(
            "task".to_string(),
            "Review the spec".to_string(),
            json!({}),
        ))
        .await
        .unwrap();
    ns.create_relationship(&fixture.project, "tasks", &second, json!({}))
        .await
        .unwrap();
    let queue = ns
        .create_node(Node::new(
            "query".to_string(),
            "All tasks".to_string(),
            json!({
                "target_type": "task",
                "filters": [],
                "sorting": [{ "field": "created_at", "direction": "asc" }]
            }),
        ))
        .await
        .unwrap();
    let procedure = ns
        .create_node(SkillFields::new("How to work a task.", &[], 2).into_node("Implementing"))
        .await
        .unwrap();
    ns.create_relationship(&procedure, SKILL_ATTACHED_TO, &queue, json!({}))
        .await
        .unwrap();

    // `task` ships with the path to its project as a context path.
    let run = call(
        &executor,
        "run_query",
        json!({ "query": "All tasks", "with_context": true }),
    )
    .await;
    assert!(!run.is_error, "{}", run.result);
    assert_eq!(run.result["count"], 2);
    assert!(run.result.get("nodes").is_none(), "{}", run.result);
    assert!(run.result.get("limit_reached").is_none(), "{}", run.result);

    let items = run.result["items"].as_array().expect("items");
    assert_eq!(items[0]["title"], "Write the spec");
    assert!(
        items[0]["body"]["markdown"]
            .as_str()
            .is_some_and(|body| body.contains("- [ ] Draft it")),
        "{}",
        items[0]
    );
    assert!(items[0]["node_version"].is_i64(), "{}", items[0]);
    assert_eq!(items[1]["title"], "Review the spec");
    for item in items {
        assert_eq!(
            path_entry(item, &["project"])["nodes"][0]["id"],
            format!("nodespace://{}", fixture.project)
        );
        assert!(item["version"].as_str().is_some_and(|v| !v.is_empty()));
        // An item names its skills and what each was reached through; the
        // procedures themselves are listed once, below.
        assert_eq!(
            item["skills"],
            json!([
                {
                    "id": format!("nodespace://{procedure}"),
                    "attached_to": [],
                    "matched_queries": [
                        { "id": format!("nodespace://{queue}"), "title": "All tasks" }
                    ]
                },
                {
                    "id": format!("nodespace://{}", fixture.skill),
                    "attached_to": [format!("nodespace://{}", fixture.project)]
                }
            ])
        );
    }
    assert_ne!(items[0]["version"], items[1]["version"]);

    let skills = run.result["skills"].as_array().expect("skills");
    let names: Vec<&str> = skills.iter().filter_map(|s| s["name"].as_str()).collect();
    assert_eq!(names, ["Implementing", "Standards"]);
    assert!(skills[1]["instructions"]
        .as_str()
        .is_some_and(|body| body.contains("Name things plainly.")));

    // The limit applies to the items.
    let one = call(
        &executor,
        "run_query",
        json!({ "query": "All tasks", "with_context": true, "limit": 1 }),
    )
    .await;
    assert_eq!(one.result["count"], 1);
    assert!(one.result["limit_reached"].is_string(), "{}", one.result);
}

/// Each tool is in the registry with the command that does the same from a
/// shell, its seeded node records that command, and a seeded skill offers it.
#[test]
fn both_tools_are_registered_seeded_and_offered() {
    for (name, command, is_write) in [
        ("get_node_context", "nodespace node get", false),
        ("run_query", "nodespace query run", false),
        ("delete_relationship", "nodespace relationship delete", true),
        ("update_relationship", "nodespace relationship update", true),
    ] {
        let tool = Tool::from_name(name).unwrap_or_else(|| panic!("{name} is in the registry"));
        assert_eq!(tool.cli_command(), Some(command));
        assert_eq!(tool.is_write(), is_write, "{name}");
        assert!(!tool.removes_user_data(), "{name}");
        assert!(!tool.duplicate_is_destructive(), "{name}");

        let seeded = seed_tool_nodes()
            .into_iter()
            .find(|seed| seed.title == name)
            .unwrap_or_else(|| panic!("{name} has a seeded tool node"));
        assert_eq!(seeded.root_properties["cli_command"], command);

        assert!(
            skill_seeds()
                .iter()
                .any(|skill| skill.tools.contains(&name)),
            "no seeded skill offers {name}, so the built-in agent could never call it"
        );
    }
}

/// A task written as an issue is: a Behaviour section with its text, and an
/// Acceptance Criteria heading with two criteria under it, the second with a
/// sub-point under it. Returns the task and the two criteria.
async fn seed_sectioned_task(ns: &Arc<NodeService>) -> (String, [String; 2]) {
    let create = |node_type: &str, content: &str| {
        let node = Node::new(node_type.to_string(), content.to_string(), json!({}));
        async move { ns.create_node(node).await.expect("the node is created") }
    };
    let under = |parent: String, child: String| async move {
        ns.create_relationship(&parent, "has_child", &child, json!({}))
            .await
            .unwrap();
    };
    let task = create("task", "Export the report").await;
    let behaviour = create("header", "## Behaviour").await;
    under(task.clone(), behaviour.clone()).await;
    let text = create("text", "Exports write one CSV per sheet.").await;
    under(behaviour, text).await;
    let criteria = create("header", "## Acceptance Criteria").await;
    under(task.clone(), criteria.clone()).await;
    let first = create("checkbox", "- [ ] Each sheet is a CSV").await;
    under(criteria.clone(), first.clone()).await;
    let second = create("checkbox", "- [ ] An empty sheet is skipped").await;
    under(criteria, second.clone()).await;
    let point = create("text", "A sheet with only a header row is empty.").await;
    under(second.clone(), point).await;
    (task, [first, second])
}

#[tokio::test]
async fn get_node_context_returns_the_body_with_every_section_and_criterion() {
    let (executor, ns, _tmp) = make_executor().await;
    let (task, [first, second]) = seed_sectioned_task(&ns).await;

    // No parameter: the whole body, as markdown with each node's id and
    // version above it.
    let read = call(&executor, "get_node_context", json!({ "id": task })).await;
    assert!(!read.is_error, "{}", read.result);
    let body = &read.result["node"]["body"];
    let markdown = body["markdown"].as_str().expect("markdown");
    for expected in [
        "## Behaviour",
        "Exports write one CSV per sheet.",
        "## Acceptance Criteria",
        "- [ ] Each sheet is a CSV",
        "- [ ] An empty sheet is skipped",
        "A sheet with only a header row is empty.",
    ] {
        assert!(
            markdown.contains(expected),
            "{expected} missing: {markdown}"
        );
    }
    let second_version = ns.get_node(&second).await.unwrap().unwrap().version;
    assert!(
        markdown.contains(&format!("<!-- {second} v{second_version} -->")),
        "{markdown}"
    );
    assert_eq!(body["node_count"], 6);
    assert!(body.get("depth_reached").is_none(), "{body}");
    assert!(body.get("limit_reached").is_none(), "{body}");

    // As nested nodes, each criterion with the id and version a tick names.
    let json_read = call(
        &executor,
        "get_node_context",
        json!({ "id": task, "format": "json" }),
    )
    .await;
    let sections = json_read.result["node"]["body"]["children"]
        .as_array()
        .expect("sections");
    assert_eq!(sections.len(), 2);
    assert_eq!(sections[0]["content"], "## Behaviour");
    let items = sections[1]["children"].as_array().expect("criteria");
    assert_eq!(items[0]["id"], format!("nodespace://{first}"));
    assert_eq!(items[1]["node_version"], second_version);
    assert_eq!(
        items[1]["children"][0]["content"],
        "A sheet with only a header row is empty."
    );
    // The form changes nothing that was read.
    assert_eq!(json_read.result["version"], read.result["version"]);
}

#[tokio::test]
async fn get_node_context_reads_the_body_to_a_depth_or_leaves_it_out() {
    let (executor, ns, _tmp) = make_executor().await;
    let (task, _) = seed_sectioned_task(&ns).await;

    // Depth 1: the headings alone, and the read says it was cut.
    let shallow = call(
        &executor,
        "get_node_context",
        json!({ "id": task, "depth": 1 }),
    )
    .await;
    let body = &shallow.result["node"]["body"];
    let markdown = body["markdown"].as_str().expect("markdown");
    assert!(markdown.contains("## Acceptance Criteria"), "{markdown}");
    assert!(!markdown.contains("Each sheet is a CSV"), "{markdown}");
    assert_eq!(body["node_count"], 2);
    assert!(body["depth_reached"].is_string(), "{body}");

    // No children: no body at all.
    let bare = call(
        &executor,
        "get_node_context",
        json!({ "id": task, "no_children": true }),
    )
    .await;
    assert!(!bare.is_error, "{}", bare.result);
    assert!(bare.result["node"].get("body").is_none(), "{}", bare.result);

    // What node get refuses, the tool refuses with a message the model reads.
    for (args, says) in [
        (
            json!({ "id": task, "depth": 2, "no_children": true }),
            "cannot both",
        ),
        (json!({ "id": task, "depth": 0 }), "takes 1 to 50"),
        (json!({ "id": task, "depth": 51 }), "takes 1 to 50"),
        (
            json!({ "id": task, "format": "xml" }),
            "\"markdown\" or \"json\"",
        ),
    ] {
        let refused = call(&executor, "get_node_context", args.clone()).await;
        assert!(refused.is_error, "{args} was accepted: {}", refused.result);
        let message = refused.result["error"].as_str().unwrap_or_default();
        assert!(message.contains(says), "{args}: {message}");
    }
}

#[tokio::test]
async fn get_node_context_version_moves_with_a_change_anywhere_in_the_body() {
    let (executor, ns, _tmp) = make_executor().await;
    let (task, [_, second]) = seed_sectioned_task(&ns).await;
    let version = |mut args: Value| {
        let executor = &executor;
        async move {
            args["version_only"] = json!(true);
            let read = call(executor, "get_node_context", args).await;
            read.result["version"]
                .as_str()
                .expect("version")
                .to_string()
        }
    };
    let whole = version(json!({ "id": task })).await;
    let bare = version(json!({ "id": task, "no_children": true })).await;

    // The sub-point under a criterion, three levels below the task.
    let point = ns.get_children(&second).await.unwrap().remove(0);
    ns.update_node(
        &point.id,
        point.version,
        NodeUpdate::new().with_content("A sheet of blank rows is empty.".to_string()),
    )
    .await
    .unwrap();

    assert_ne!(version(json!({ "id": task })).await, whole);
    // A read that left the body out did not read the change.
    assert_eq!(
        version(json!({ "id": task, "no_children": true })).await,
        bare
    );
}

/// An item's evidence is a comment on its checkbox, two levels under the
/// issue: `get_node` with `comments=true` on the issue returns it beside the
/// issue's own comments, each naming the node it is on, as
/// `nodespace node get --comments` does. `comment_count` covers the node
/// alone.
#[tokio::test]
async fn get_node_comments_reads_the_evidence_on_each_checkbox_under_the_node() {
    let (executor, ns, _tmp) = make_executor().await;
    let (task, [first, second]) = seed_sectioned_task(&ns).await;
    for (node, content) in [
        (&task, "Review note (abc1234 Export): both items hold."),
        (&second, "cargo test empty_sheet printed 1 passed"),
        (&first, "cargo test one_csv_per_sheet printed 2 passed"),
    ] {
        let added = call(
            &executor,
            "add_comment",
            json!({ "node_id": node, "content": content }),
        )
        .await;
        assert!(!added.is_error, "{}", added.result);
    }

    let read = call(
        &executor,
        "get_node",
        json!({ "id": task, "comments": true }),
    )
    .await;
    assert!(!read.is_error, "{}", read.result);
    assert_eq!(
        read.result["comment_count"]["comments"], 1,
        "{}",
        read.result
    );
    let comments: Vec<(&str, &str)> = read.result["comments"]
        .as_array()
        .expect("comments")
        .iter()
        .map(|c| {
            (
                c["node_id"].as_str().unwrap(),
                c["content"].as_str().unwrap(),
            )
        })
        .collect();
    // In outline order: the issue's own, then each checkbox's in body order.
    assert_eq!(
        comments,
        [
            (
                format!("nodespace://{task}").as_str(),
                "Review note (abc1234 Export): both items hold."
            ),
            (
                format!("nodespace://{first}").as_str(),
                "cargo test one_csv_per_sheet printed 2 passed"
            ),
            (
                format!("nodespace://{second}").as_str(),
                "cargo test empty_sheet printed 1 passed"
            ),
        ]
    );
}

#[tokio::test]
async fn run_query_with_context_returns_each_items_body_as_get_node_context_does() {
    let (executor, ns, _tmp) = make_executor().await;
    let (task, _) = seed_sectioned_task(&ns).await;
    ns.create_node(Node::new(
        "query".to_string(),
        "All tasks".to_string(),
        json!({ "target_type": "task", "filters": [] }),
    ))
    .await
    .unwrap();

    let run = call(
        &executor,
        "run_query",
        json!({ "query": "All tasks", "with_context": true }),
    )
    .await;
    assert!(!run.is_error, "{}", run.result);
    let item = &run.result["items"][0];
    let read = call(&executor, "get_node_context", json!({ "id": task })).await;
    assert!(
        item["body"]["markdown"]
            .as_str()
            .is_some_and(|body| body.contains("- [ ] An empty sheet is skipped")),
        "{item}"
    );
    assert_eq!(item["body"], read.result["node"]["body"]);
    assert!(item.get("checkboxes").is_none(), "{item}");

    let bare = call(
        &executor,
        "run_query",
        json!({ "query": "All tasks", "with_context": true, "no_children": true }),
    )
    .await;
    assert!(
        bare.result["items"][0].get("body").is_none(),
        "{}",
        bare.result
    );

    // The body options read each item's body, so they need with_context.
    let refused = call(
        &executor,
        "run_query",
        json!({ "query": "All tasks", "depth": 2 }),
    )
    .await;
    assert!(refused.is_error, "{}", refused.result);
    assert!(
        refused.result["error"]
            .as_str()
            .is_some_and(|message| message.contains("with_context")),
        "{}",
        refused.result
    );
}

/// A task named `title` whose body is twenty paragraphs of 1,800
/// characters: more than a markdown read returns whole.
async fn seed_long_task(ns: &Arc<NodeService>, title: &str) -> String {
    let task = ns
        .create_node(Node::new("task".to_string(), title.to_string(), json!({})))
        .await
        .unwrap();
    for n in 0..20 {
        let text = ns
            .create_node(Node::new(
                "text".to_string(),
                format!("Paragraph {n}: {}", "x".repeat(1800)),
                json!({}),
            ))
            .await
            .unwrap();
        ns.create_relationship(&task, "has_child", &text, json!({}))
            .await
            .unwrap();
    }
    task
}

#[tokio::test]
async fn a_markdown_body_cut_at_the_cap_says_so() {
    let (executor, ns, _tmp) = make_executor().await;
    let task = seed_long_task(&ns, "Long task").await;

    let read = call(&executor, "get_node_context", json!({ "id": task })).await;
    let body = &read.result["node"]["body"];
    assert!(body["truncated"].is_string(), "{body}");
    assert!(
        !body["markdown"]
            .as_str()
            .expect("markdown")
            .contains("Paragraph 19"),
        "{body}"
    );

    // As nested nodes nothing is cut, and nothing is said.
    let whole = call(
        &executor,
        "get_node_context",
        json!({ "id": task, "format": "json" }),
    )
    .await;
    let body = &whole.result["node"]["body"];
    assert!(body.get("truncated").is_none(), "{body}");
    assert_eq!(body["children"].as_array().map(Vec::len), Some(20));

    // A short body is not marked.
    let (short, _) = seed_sectioned_task(&ns).await;
    let read = call(&executor, "get_node_context", json!({ "id": short })).await;
    assert!(
        read.result["node"]["body"].get("truncated").is_none(),
        "{}",
        read.result
    );
}

#[tokio::test]
async fn run_query_with_context_leaves_out_the_bodies_past_its_budget() {
    let (executor, ns, _tmp) = make_executor().await;
    let mut tasks = Vec::new();
    for title in ["First", "Second", "Third"] {
        tasks.push(seed_long_task(&ns, title).await);
    }
    // A checkbox directly under the last task: left without its body, it
    // still carries its checkbox items.
    let checkbox = ns
        .create_node(Node::new(
            "checkbox".to_string(),
            "- [ ] Ship it".to_string(),
            json!({}),
        ))
        .await
        .unwrap();
    ns.create_relationship(&tasks[2], "has_child", &checkbox, json!({}))
        .await
        .unwrap();
    ns.create_node(Node::new(
        "query".to_string(),
        "Long tasks".to_string(),
        json!({
            "target_type": "task",
            "filters": [],
            "sorting": [{ "field": "created_at", "direction": "asc" }]
        }),
    ))
    .await
    .unwrap();

    let run = call(
        &executor,
        "run_query",
        json!({ "query": "Long tasks", "with_context": true }),
    )
    .await;
    assert!(!run.is_error, "{}", run.result);
    let items = run.result["items"].as_array().expect("items");
    assert_eq!(items.len(), 3);
    // The first item keeps its body; once the budget is spent, the rest go
    // without, and the result says from which item on.
    assert!(items[0]["body"]["markdown"].is_string(), "{}", items[0]);
    // Two bodies of about 16,000 characters each pass the budget, so the
    // cut starts at the second item.
    assert!(items[1].get("body").is_none(), "{}", items[1]);
    assert!(items[2].get("body").is_none(), "{}", items[2]);
    assert_eq!(items[2]["checkboxes"][0]["content"], "- [ ] Ship it");
    let note = run.result["bodies_left_out"].as_str().expect("a note");
    assert!(note.contains("from item 2 on"), "{note}");
    assert!(note.contains("get_node_context"), "{note}");

    // The first item keeps its body even when that body alone is over the
    // budget, as a body read as nested nodes can be.
    let json_run = call(
        &executor,
        "run_query",
        json!({ "query": "Long tasks", "with_context": true, "format": "json" }),
    )
    .await;
    let first = &json_run.result["items"][0];
    assert!(
        first["body"].to_string().chars().count() > 32_000,
        "the fixture no longer puts the first body over the budget"
    );
    assert_eq!(first["body"]["children"].as_array().map(Vec::len), Some(20));
    assert!(json_run.result["items"][1].get("body").is_none());

    // One item with its body is within the budget: nothing is left out.
    let one = call(
        &executor,
        "run_query",
        json!({ "query": "Long tasks", "with_context": true, "limit": 1 }),
    )
    .await;
    assert!(
        one.result.get("bodies_left_out").is_none(),
        "{}",
        one.result
    );
    assert!(one.result["items"][0]["body"].is_object(), "{}", one.result);
}

/// The model reads the markdown body and ticks an item by the id and version
/// in the comment above it: that pair is accepted by update_node, and refused
/// once the item has moved past it.
#[tokio::test]
async fn an_item_is_ticked_by_the_id_and_version_the_markdown_body_gives() {
    let (executor, ns, _tmp) = make_executor().await;
    let (task, [first, _]) = seed_sectioned_task(&ns).await;

    let read = call(&executor, "get_node_context", json!({ "id": task })).await;
    let markdown = read.result["node"]["body"]["markdown"]
        .as_str()
        .expect("markdown")
        .to_string();
    let mut comment = None;
    let mut found = None;
    for line in markdown.lines() {
        if let Some(inner) = line
            .strip_prefix("<!-- ")
            .and_then(|rest| rest.strip_suffix(" -->"))
        {
            comment = Some(inner.to_string());
        } else if line.trim_start() == "- [ ] Each sheet is a CSV" {
            found = comment.clone();
            break;
        }
    }
    let comment = found.unwrap_or_else(|| panic!("no comment above the item: {markdown}"));
    let (id, version) = comment.split_once(" v").expect("id and version");
    assert_eq!(id, first);

    let tick = json!({
        "id": id,
        "content": "- [x] Each sheet is a CSV",
        "version": version.parse::<i64>().expect("a version number"),
    });
    let ticked = call(&executor, "update_node", tick.clone()).await;
    assert!(!ticked.is_error, "{}", ticked.result);
    let mut untick = tick;
    untick["content"] = json!("- [ ] Each sheet is a CSV");
    let stale = executor
        .execute("update_node", untick)
        .await
        .expect_err("the version read is refused once the item has moved");
    assert!(
        stale.to_string().contains("has changed since it was read"),
        "{stale}"
    );
}

/// A read with no body keeps the node's own checkbox items, the one list
/// that carries them then.
#[tokio::test]
async fn a_read_without_the_body_keeps_the_nodes_checkbox_items() {
    let (executor, ns, _tmp) = make_executor().await;
    let fixture = seed(&ns).await;

    let bare = call(
        &executor,
        "get_node_context",
        json!({ "id": fixture.task, "no_children": true }),
    )
    .await;
    assert!(bare.result["node"].get("body").is_none(), "{}", bare.result);
    assert_eq!(
        bare.result["node"]["checkboxes"][0]["content"],
        "- [ ] Draft it"
    );
}
