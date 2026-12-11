//! The shipped workflow as seeded data (ADR-092 §8, ADR-094): the procedure
//! skills, the queues they are attached to, and what a task carries at each
//! stage.
//!
//! The database is seeded the way the daemon seeds one and the engine is
//! running, so the seeded rules are live. The two procedures are driven
//! through `GraphToolExecutor::execute`, step by step as their bodies say, so
//! a step the tools cannot perform fails here.

use std::sync::Arc;
use std::time::Duration;

use nodespace_agent::local_agent::tools::GraphToolExecutor;
use nodespace_agent::skill_pipeline::{
    link_seeded_skills, seed_skill_nodes, seed_tool_nodes, shipped_attached_to_for, skill_seeds,
    ANSWERING_A_QUESTION_SKILL_ID, ASKING_THE_USER_SKILL_ID, IMPLEMENTING_AN_ISSUE_SKILL_ID,
};
use nodespace_agent::skill_rules::{rule_text, RuleForm};
use nodespace_agent::{AgentToolExecutor, ToolResult};
use nodespace_core::behaviors::NodeBehaviorRegistry;
use nodespace_core::db::SqliteStore;
use nodespace_core::markdown::{prepare_nodes_from_template, NodeTemplate, SeedTier};
use nodespace_core::models::{Node, NodeUpdate, SkillFields, SKILL_APPLIES_TO, SKILL_ATTACHED_TO};
use nodespace_core::services::query_service::core_queries::{
    core_query_templates, AWAITING_REVIEW_QUERY_ID, CHANGES_REQUESTED_QUERY_ID,
    DECISIONS_BY_STATUS_QUERY_ID, READY_ISSUES_QUERY_ID, READY_TO_MERGE_QUERY_ID,
    SPECS_BY_STATUS_QUERY_ID,
};
use nodespace_core::services::{CreateNodeParams, InsertPositionOwned, NodeService};
use nodespace_core::PlaybookEngine;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::{watch, RwLock};

const IMPLEMENTING: &str = "Implementing an Issue";
const REVIEWING: &str = "Reviewing an Issue";
const ADDRESSING: &str = "Addressing Review Findings";
const CREATING: &str = "Creating an Issue";
const ANSWERING: &str = "Answering a Question";
const SETTING_UP: &str = "Setting Up Agents and Repositories";
const SETTING_UP_STANDARDS: &str = "Setting Up Project Standards";

struct Harness {
    executor: GraphToolExecutor,
    ns: Arc<NodeService>,
    _tmp: TempDir,
    _shutdown: watch::Sender<bool>,
}

/// What a daemon does to the skill and tool tables on every open.
async fn seed_agent_tables(ns: &NodeService) {
    let groups: Vec<_> = seed_skill_nodes()
        .iter()
        .chain(seed_tool_nodes().iter())
        .map(|template| prepare_nodes_from_template(template).expect("the seed parses"))
        .collect();
    ns.seed_nodes_from_templates(groups).await.unwrap();
    link_seeded_skills(ns).await.unwrap();
}

async fn start() -> Harness {
    let tmp = TempDir::new().unwrap();
    let mut store = Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
    let ns = Arc::new(NodeService::new(&mut store).await.unwrap());
    seed_agent_tables(&ns).await;

    let (shutdown, rx) = watch::channel(false);
    let engine = Arc::new(PlaybookEngine::new(Arc::clone(&ns)));
    ns.set_playbook_lifecycle(engine.lifecycle().clone());
    tokio::spawn(async move { engine.start(rx).await });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let executor = GraphToolExecutor {
        node_service: Some(ns.clone()),
        embedding_service: Arc::new(RwLock::new(None)),
        inference_engine: None,
        playbook_lifecycle: None,
    };
    Harness {
        executor,
        ns,
        _tmp: tmp,
        _shutdown: shutdown,
    }
}

impl Harness {
    async fn call(&self, tool: &str, args: Value) -> ToolResult {
        self.executor
            .execute(tool, args)
            .await
            .unwrap_or_else(|e| panic!("{tool} must return a tool result: {e}"))
    }

    /// A call that must succeed.
    async fn ok(&self, tool: &str, args: Value) -> Value {
        let result = self.call(tool, args).await;
        assert!(!result.is_error, "{tool} failed: {}", result.result);
        result.result
    }

    /// A call that must be refused: what the model is told.
    async fn refused(&self, tool: &str, args: Value) -> String {
        match self.executor.execute(tool, args).await {
            Ok(result) => {
                assert!(result.is_error, "{tool} was not refused: {}", result.result);
                result.result.to_string()
            }
            Err(error) => error.to_string(),
        }
    }

    async fn create(&self, node_type: &str, content: &str, mut props: Value) -> String {
        // An issue goes to review only with its pull request recorded (a core
        // Play), so each one made here records one unless the test sets it.
        if node_type == "issue" && props.get("pull_request").is_none() {
            props["pull_request"] = json!({ "title": "PR 7", "url": "https://example.com/pull/7" });
        }
        self.ns
            .create_node(Node::new(node_type.to_string(), content.to_string(), props))
            .await
            .unwrap_or_else(|e| panic!("creating the {node_type} '{content}' failed: {e}"))
    }

    async fn child(&self, parent: &str, node_type: &str, content: &str) -> String {
        self.ns
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: node_type.to_string(),
                content: content.to_string(),
                parent_id: Some(parent.to_string()),
                position: InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap_or_else(|e| panic!("placing '{content}' under {parent} failed: {e}"))
    }

    /// A section beneath `parent`: a `## ` header named for it, as the
    /// procedures write it, and a text node under it for each item. Written
    /// through the tools, so a step the tools cannot perform fails here.
    async fn section(&self, parent: &str, name: &str, items: &[&str]) -> String {
        let header = self
            .ok(
                "create_node",
                json!({
                    "node_type": "header",
                    "parent_id": uri(parent),
                    "content": format!("## {name}")
                }),
            )
            .await["id"]
            .as_str()
            .expect("create_node returns the id")
            .trim_start_matches("nodespace://")
            .to_string();
        for item in items {
            self.ok(
                "create_node",
                json!({ "node_type": "text", "parent_id": uri(&header), "content": item }),
            )
            .await;
        }
        header
    }

    async fn link(&self, from: &str, name: &str, to: &str) {
        self.ns
            .create_relationship(from, name, to, json!({}))
            .await
            .unwrap_or_else(|e| panic!("linking {from} -{name}-> {to} failed: {e}"));
    }

    async fn set(&self, id: &str, properties: Value) {
        let version = self.ns.get_node(id).await.unwrap().unwrap().version;
        self.ns
            .update_node(id, version, NodeUpdate::new().with_properties(properties))
            .await
            .unwrap_or_else(|e| panic!("updating {id} failed: {e}"));
    }

    async fn context(&self, id: &str) -> Value {
        self.ok("get_node_context", json!({ "id": uri(id) })).await
    }

    /// The ready issues: the seeded "Ready issues" queue, run as the rule for
    /// listing them says to run it.
    async fn ready_issues(&self, limit: usize) -> Value {
        self.ok(
            "run_query",
            json!({ "query": "Ready issues", "limit": limit }),
        )
        .await
    }

    /// The questions waiting on the user, found by the search the rule for
    /// taking one carries.
    async fn waiting_questions(&self, limit: usize) -> Value {
        let mut args = recipe("task-question-take");
        args["limit"] = json!(limit);
        self.ok("search_nodes", args).await
    }

    /// Each node of a search result read as `get_node_context` reads it, in
    /// the shape a run of a saved query with context had: the node's fields
    /// with its `paths`, `skills` and `version`, and every skill once.
    async fn with_context(&self, listed: &Value) -> Value {
        self.with_context_paths(listed, json!([])).await
    }

    /// [`Harness::with_context`], following `paths` beside the ones the type
    /// declares.
    async fn with_context_paths(&self, listed: &Value, paths: Value) -> Value {
        let mut items = Vec::new();
        let mut skills: Vec<Value> = Vec::new();
        for node in listed["nodes"].as_array().expect("nodes") {
            let read = self
                .ok(
                    "get_node_context",
                    json!({ "id": node["id"], "paths": paths, "format": "json" }),
                )
                .await;
            let mut row = read["node"].clone();
            row["paths"] = read["paths"].clone();
            row["skills"] = read["skills"].clone();
            row["version"] = read["version"].clone();
            for skill in read["skills"].as_array().expect("skills") {
                if !skills.iter().any(|seen| seen["name"] == skill["name"]) {
                    skills.push(skill.clone());
                }
            }
            items.push(row);
        }
        json!({ "count": items.len(), "items": items, "skills": skills })
    }

    /// The stored status of a task or an issue. An issue keeps its status in
    /// its own bucket, since it declares the field again to add statuses.
    async fn status(&self, task: &str) -> String {
        let node = self.ns.get_node(task).await.unwrap().unwrap();
        ["issue", "task"]
            .iter()
            .find_map(|bucket| node.properties[*bucket]["status"].as_str())
            .unwrap()
            .to_string()
    }
}

/// The arguments of the search a rule carries: the first JSON object in the
/// rule's text for the in-app agent.
fn recipe(rule: &str) -> Value {
    let text = rule_text(rule, RuleForm::Agent).unwrap_or_else(|| panic!("no rule {rule}"));
    let start = text.find('{').expect("the rule carries a search");
    let mut depth = 0;
    for (offset, c) in text[start..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return serde_json::from_str(&text[start..start + offset + 1])
                        .unwrap_or_else(|e| panic!("{rule}: the search is not JSON: {e}"));
                }
            }
            _ => {}
        }
    }
    panic!("{rule}: the search is not closed")
}

struct Work {
    project: String,
    spec: String,
    task_decision: String,
    spec_decision: String,
    task: String,
}

/// An issue of a software project under an approved spec, with a decision
/// linked from the issue and another from its spec, and a two-item checklist.
async fn planned_issue(h: &Harness) -> Work {
    let project = h.create("software-project", "Apollo", json!({})).await;
    let spec = h.create("spec", "Export", json!({})).await;
    h.child(&spec, "checkbox", "- [ ] Exports finish in a second")
        .await;
    h.set(&spec, json!({ "spec_status": "approved" })).await;

    let task_decision = h.create("decision", "Rows are streamed", json!({})).await;
    let spec_decision = h.create("decision", "CSV only", json!({})).await;
    h.link(&spec, "decisions", &spec_decision).await;

    let task = h.create("issue", "Stream the rows", json!({})).await;
    h.child(&task, "checkbox", "- [ ] Rows are streamed").await;
    h.child(&task, "checkbox", "- [ ] A test covers 10,000 rows")
        .await;
    h.link(&project, "tasks", &task).await;
    h.link(&spec, "issues", &task).await;
    h.link(&task, "decisions", &task_decision).await;

    Work {
        project,
        spec,
        task_decision,
        spec_decision,
        task,
    }
}

/// An id without the `nodespace://` scheme a tool result names it with.
fn bare(id: &str) -> String {
    id.strip_prefix("nodespace://").unwrap_or(id).to_string()
}

fn uri(id: &str) -> String {
    format!("nodespace://{id}")
}

/// Every checkbox in a node's body, read with format "json", in document
/// order: the issue's checklist wherever it sits under it.
fn body_checkboxes(node: &Value) -> Vec<Value> {
    fn walk(rows: &Value, found: &mut Vec<Value>) {
        for row in rows.as_array().into_iter().flatten() {
            if row["type"] == "checkbox" {
                found.push(row.clone());
            }
            walk(&row["children"], found);
        }
    }
    let mut found = Vec::new();
    walk(&node["body"]["children"], &mut found);
    found
}

fn skill_names(read: &Value) -> Vec<&str> {
    read["skills"]
        .as_array()
        .expect("skills")
        .iter()
        .map(|skill| skill["name"].as_str().unwrap())
        .collect()
}

/// The ids each of a read's paths reached, keyed by the dotted path.
fn reached(paths: &Value) -> Vec<(String, Vec<String>)> {
    paths
        .as_array()
        .expect("paths")
        .iter()
        .map(|group| {
            let path: Vec<&str> = group["path"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap())
                .collect();
            let ids = group["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|node| node["id"].as_str().unwrap().to_string())
                .collect();
            (path.join("."), ids)
        })
        .collect()
}

#[tokio::test]
async fn the_procedures_are_seeded_with_their_links() {
    let h = start().await;
    // A second open changes nothing.
    seed_agent_tables(&h.ns).await;

    let titles = [
        "Writing a Spec",
        "Splitting a Spec into Issues",
        "Asking the User",
        "Explaining",
        IMPLEMENTING,
        REVIEWING,
        ADDRESSING,
        "Completing an Issue",
        "Recording a Decision",
        "Authoring a Skill",
        CREATING,
        ANSWERING,
        "Diagnosing a Bug",
        "Prototyping",
        "Researching",
        "Deprecating and Migrating",
        "Shipping a Change",
        "Instrumenting a Change",
        SETTING_UP,
        SETTING_UP_STANDARDS,
    ];
    for title in titles {
        let seed = skill_seeds()
            .iter()
            .find(|seed| seed.title == title)
            .unwrap_or_else(|| panic!("{title} is not a built-in skill"));
        assert!(uuid::Uuid::parse_str(seed.id).is_ok(), "{title}");

        let node = h.ns.get_node(seed.id).await.unwrap().expect(title);
        assert_eq!(node.node_type, "skill");
        assert_eq!(node.content, title);
        assert!(
            !h.ns.get_children(seed.id).await.unwrap().is_empty(),
            "{title} has no body"
        );
        // Asking the User and Explaining are about no type.
        if title != "Asking the User" && title != "Explaining" {
            assert!(!seed.applies_to.is_empty(), "{title} is linked to no type");
        }

        for (relationship, named) in [
            (SKILL_APPLIES_TO, seed.applies_to),
            (SKILL_ATTACHED_TO, seed.attached_to),
        ] {
            let links =
                h.ns.store()
                    .get_edge_targets_by_source(&[seed.id.to_string()], relationship)
                    .await
                    .unwrap();
            let mut linked = links.get(seed.id).cloned().unwrap_or_default();
            linked.sort();
            let mut named: Vec<String> = named.iter().map(|id| id.to_string()).collect();
            named.sort();
            assert_eq!(linked, named, "{title} {relationship}");
        }
    }

    let attached = |title: &str| {
        skill_seeds()
            .iter()
            .find(|seed| seed.title == title)
            .unwrap()
            .attached_to
    };
    // Each stage of an issue's work carries the procedure of its queue.
    assert_eq!(attached(IMPLEMENTING), [READY_ISSUES_QUERY_ID]);
    assert_eq!(attached(REVIEWING), [AWAITING_REVIEW_QUERY_ID]);
    assert_eq!(attached(ADDRESSING), [CHANGES_REQUESTED_QUERY_ID]);
    assert_eq!(attached("Writing a Spec"), [SPECS_BY_STATUS_QUERY_ID]);
    assert_eq!(
        attached("Splitting a Spec into Issues"),
        [SPECS_BY_STATUS_QUERY_ID]
    );
    assert_eq!(attached("Asking the User"), [SPECS_BY_STATUS_QUERY_ID]);
    // The procedures of work that is not a node of its own are attached to
    // nothing: they are found by what they are for.
    assert!(attached(CREATING).is_empty());
    assert!(attached(ANSWERING).is_empty());
    // A design question comes up while a spec is written, and a proposed
    // decision waits on the facts that settle it; a defect typed in by hand
    // is diagnosed by what the procedure is for.
    assert!(attached("Diagnosing a Bug").is_empty());
    assert_eq!(attached("Prototyping"), [SPECS_BY_STATUS_QUERY_ID]);
    assert_eq!(attached("Researching"), [DECISIONS_BY_STATUS_QUERY_ID]);
    // Deprecating hands its sequence to the spec, where Splitting a Spec into
    // Issues slices it, and Shipping starts where the review ends.
    assert_eq!(
        attached("Deprecating and Migrating"),
        [SPECS_BY_STATUS_QUERY_ID]
    );
    assert_eq!(attached("Shipping a Change"), [READY_TO_MERGE_QUERY_ID]);
    assert!(attached("Instrumenting a Change").is_empty());
    // Setting NodeSpace up is asked for in words, not reached from a queue.
    assert!(attached(SETTING_UP).is_empty());
    // Project standards setup is asked for in words; nothing is attached in advance.
    assert!(attached(SETTING_UP_STANDARDS).is_empty());
    // No other built-in is attached to anything.
    let attached_titles = [
        IMPLEMENTING,
        REVIEWING,
        ADDRESSING,
        "Writing a Spec",
        "Splitting a Spec into Issues",
        "Asking the User",
        "Prototyping",
        "Researching",
        "Deprecating and Migrating",
        "Shipping a Change",
    ];
    for seed in skill_seeds() {
        if !attached_titles.contains(&seed.title) {
            assert!(seed.attached_to.is_empty(), "{}", seed.title);
        }
    }
}

/// Every procedure the planning skills depend on reaches an agent with the
/// work, or is named by a skill that does: attached to a board or a queue,
/// and so on down the chain.
#[test]
fn every_planning_skill_arrives_with_the_work() {
    let body = |title: &str| {
        skill_seeds()
            .iter()
            .find(|seed| seed.title == title)
            .unwrap_or_else(|| panic!("{title} is not a built-in skill"))
            .body
    };
    let attached = |title: &str| {
        !skill_seeds()
            .iter()
            .find(|seed| seed.title == title)
            .unwrap()
            .attached_to
            .is_empty()
    };
    for title in [
        "Writing a Spec",
        "Splitting a Spec into Issues",
        "Prototyping",
        "Researching",
    ] {
        assert!(attached(title), "{title} is attached to no queue");
        assert!(
            body(title).contains("Asking the User"),
            "{title} does not name Asking the User"
        );
    }
    // The review and fix procedures reach an agent with the work: each is
    // attached to the queue of its stage. Diagnosing a Bug asks the user the
    // same way, and the implementing one names the one that takes over when
    // a review sends findings back.
    assert!(
        body("Diagnosing a Bug").contains("Asking the User"),
        "Diagnosing a Bug does not name Asking the User"
    );
    for title in [REVIEWING, ADDRESSING] {
        assert!(attached(title), "{title} is attached to no queue");
    }
    assert!(
        body(IMPLEMENTING).contains(ADDRESSING),
        "Implementing an Issue does not name {ADDRESSING}"
    );
    // Asking the User is attached, and names Explaining.
    assert!(attached("Asking the User"));
    assert!(
        body("Asking the User").contains("Explaining"),
        "Asking the User does not name Explaining"
    );
}

/// An adapted skill speaks NodeSpace and nothing else: no harness skill
/// tool, slash command, relative file link, issue tracker or label.
#[test]
fn the_planning_skills_name_no_harness_tracker_or_link() {
    let planning = [
        "Writing a Spec",
        "Splitting a Spec into Issues",
        "Asking the User",
        "Explaining",
        IMPLEMENTING,
        REVIEWING,
        ADDRESSING,
        "Diagnosing a Bug",
        "Prototyping",
        "Researching",
        "Deprecating and Migrating",
        "Shipping a Change",
        "Instrumenting a Change",
    ];
    // Built from fragments so this list is not itself a hit for a checker.
    let forbidden = [
        "Skill tool",
        "slash command",
        "](",
        ".md",
        "GitHub",
        "issue tracker",
        // A tracker's labels, put on an issue. An enum value's label, the
        // word the app shows for a status, is named in these skills.
        "labels",
        "label to",
        "labelled",
        "labeled",
        "Linear",
        "Jira",
        "ready-for-agent",
        "setup-matt",
    ];
    for title in planning {
        let seed = skill_seeds()
            .iter()
            .find(|seed| seed.title == title)
            .unwrap();
        // What each audience reads: the rules are rendered into both forms.
        for (form, text) in [
            ("agent", seed.template().markdown_content),
            ("external", seed.external_body()),
        ] {
            // A slash command is a word that opens with a slash.
            for word in text.split_whitespace() {
                assert!(
                    !(word.starts_with('/') && word.len() > 1),
                    "{title} ({form}) names a slash command: {word}"
                );
            }
            for needle in forbidden {
                assert!(
                    !text.contains(needle),
                    "{title} ({form}) contains {needle:?}"
                );
            }
            // A skill that was replaced is named by no one.
            for gone in [
                "Writing a Plan",
                "Breaking a Plan into Tasks",
                "Splitting a Plan into Tasks",
                "Reviewing a Plan",
                "Splitting into Issues",
                "Creating a Task",
                "Implementing a Task",
                "Reviewing a Task",
                "Completing a Task",
            ] {
                assert!(!text.contains(gone), "{title} ({form}) names {gone:?}");
            }
        }
    }

    // The splitting steps name the relationships the tools write.
    let splitting = skill_seeds()
        .iter()
        .find(|seed| seed.title == "Splitting a Spec into Issues")
        .unwrap();
    let rendered = splitting.template().markdown_content;
    for needle in ["\"issues\"", "\"blocks\"", "\"issue\"", "\"header\""] {
        assert!(rendered.contains(needle), "splitting never names {needle}");
    }
}

/// A spec carries the procedures for working it, and the splitting
/// procedure's steps can be followed through the tools: issues that link the
/// spec, each with a brief and its own checklist, the later one blocked by
/// the first, and only the first one ready.
#[tokio::test]
async fn a_spec_is_split_into_linked_issues_with_briefs_and_checklists() {
    let h = start().await;
    let spec = h.create("spec", "Export", json!({})).await;
    h.child(&spec, "checkbox", "- [ ] Exports finish in a second")
        .await;
    let spec_read = h.context(&spec).await;
    let mut on_spec = skill_names(&spec_read);
    on_spec.sort_unstable();
    assert_eq!(
        on_spec,
        [
            "Asking the User",
            "Deprecating and Migrating",
            "Prototyping",
            "Splitting a Spec into Issues",
            "Writing a Spec"
        ],
        "a spec carries the spec-writing and splitting procedures, asking the user, prototyping and deprecating"
    );
    h.set(&spec, json!({ "spec_status": "approved" })).await;

    // An issue starts only against a software project, so the slices belong
    // to one.
    let repository = h.create("software-project", "Apollo", json!({})).await;

    // Each slice, in dependency order: the issue, its brief, its checklist,
    // its links.
    let mut issues = Vec::new();
    for (title, criterion) in [
        ("Stream the rows", "- [ ] Rows are streamed"),
        (
            "Offer the export in the menu",
            "- [ ] The menu offers the export",
        ),
    ] {
        let created = h
            .ok(
                "create_node",
                json!({ "node_type": "issue", "content": title }),
            )
            .await;
        let issue = created["id"]
            .as_str()
            .unwrap()
            .trim_start_matches("nodespace://")
            .to_string();
        for (section, item) in [
            ("Behaviour", "Rows are written as they are read"),
            ("Interfaces", "The exporter takes a row source"),
            ("Out of scope", "Other formats"),
        ] {
            h.section(&issue, section, &[item]).await;
        }
        h.ok(
            "create_node",
            json!({ "node_type": "checkbox", "parent_id": uri(&issue), "content": criterion }),
        )
        .await;
        for (owner, relationship) in [(&spec, "issues"), (&repository, "tasks")] {
            h.ok(
                "create_relationship",
                json!({
                    "from_id": uri(owner),
                    "relationship_type": relationship,
                    "to_id": uri(&issue)
                }),
            )
            .await;
        }
        issues.push(issue);
    }
    h.ok(
        "create_relationship",
        json!({
            "from_id": uri(&issues[0]),
            "relationship_type": "blocks",
            "to_id": uri(&issues[1])
        }),
    )
    .await;

    // Each issue is its own checklist beneath a brief, and is linked to the
    // spec.
    for issue in &issues {
        let children = h.ns.get_children(issue).await.unwrap();
        assert_eq!(
            children
                .iter()
                .filter(|c| c.node_type == "checkbox")
                .count(),
            1
        );
        // The brief is three header sections, each with a text node beneath.
        let sections: Vec<_> = children
            .iter()
            .filter(|c| c.node_type == "header")
            .collect();
        assert_eq!(sections.len(), 3);
        for section in sections {
            assert!(section.content.starts_with("## "), "{}", section.content);
            let items = h.ns.get_children(&section.id).await.unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].node_type, "text");
        }
        let read = h
            .ok(
                "get_node_context",
                json!({ "id": uri(issue), "paths": [["spec"]] }),
            )
            .await;
        let paths = reached(&read["paths"]);
        assert!(
            paths.contains(&("spec".to_string(), vec![uri(&spec)])),
            "{read}"
        );
    }

    // Readiness is the search, not a mark: only the unblocked issue is listed.
    let run = h.with_context(&h.ready_issues(10).await).await;
    let listed: Vec<&str> = run["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect();
    assert_eq!(listed, [uri(&issues[0])], "{run}");
}

/// The "Ready issues" queue, read with context, hands over the top issue
/// whole with Implementing an Issue, the procedure attached to the queue.
/// Started, the issue leaves the queue and its procedure; in review it carries
/// the review procedure.
#[tokio::test]
async fn a_ready_issue_is_read_whole_with_the_implementing_procedure() {
    let h = start().await;
    let work = planned_issue(&h).await;

    let run = h.with_context(&h.ready_issues(1).await).await;
    assert_eq!(run["count"], 1, "{run}");
    let item = &run["items"][0];
    assert_eq!(item["id"], uri(&work.task));

    // Its governing nodes: the paths the task and issue schemas are seeded
    // with, the task's first.
    assert_eq!(
        reached(&item["paths"]),
        [
            ("project".to_string(), vec![uri(&work.project)]),
            ("spec".to_string(), vec![uri(&work.spec)]),
            ("decisions".to_string(), vec![uri(&work.task_decision)]),
            ("spec.decisions".to_string(), vec![uri(&work.spec_decision)]),
        ]
    );
    // The spec comes with its criteria.
    assert_eq!(
        item["paths"][1]["nodes"][0]["checkboxes"][0]["content"],
        "- [ ] Exports finish in a second"
    );
    // The implementing procedure comes with it, from the queue it is in.
    assert_eq!(skill_names(&run), [IMPLEMENTING], "{run}");
    let queued = h
        .ok(
            "run_query",
            json!({ "query": "Ready issues", "with_context": true, "limit": 1 }),
        )
        .await;
    assert_eq!(queued["items"][0]["id"], uri(&work.task), "{queued}");
    assert_eq!(skill_names(&queued), [IMPLEMENTING], "{queued}");

    // Started: it leaves the queue, and carries no procedure.
    h.ok(
        "update_task_status",
        json!({ "id": uri(&work.task), "status": "in_progress", "version": item["node_version"] }),
    )
    .await;
    assert_eq!(h.ready_issues(10).await["count"], 0);
    let started = h.context(&work.task).await;
    assert!(skill_names(&started).is_empty(), "{started}");

    // In review, an issue is in the Awaiting review queue, so it carries the
    // review procedure.
    h.ok(
        "update_task_status",
        json!({ "id": uri(&work.task), "status": "in_review" }),
    )
    .await;
    assert_eq!(skill_names(&h.context(&work.task).await), [REVIEWING]);
}

/// A team's standard is a skill the user attaches to a project. Every task
/// of that project carries it, with nothing seeded changed.
#[tokio::test]
async fn a_skill_attached_to_a_project_comes_with_each_of_its_tasks() {
    let h = start().await;
    let work = planned_issue(&h).await;
    // A small change: ready with a checklist of its own and no spec.
    let second = h.create("task", "Document the export", json!({})).await;
    h.child(&second, "checkbox", "- [ ] The guide covers it")
        .await;
    h.link(&work.project, "tasks", &second).await;

    let standard =
        h.ns.create_node(
            SkillFields::new("Naming conventions for Apollo.", &["get_node"], 2)
                .into_node("Apollo Naming"),
        )
        .await
        .unwrap();
    h.child(&standard, "text", "Name things plainly.").await;
    h.link(&standard, SKILL_ATTACHED_TO, &work.project).await;

    // The ready issue carries its queue's procedure beside the standard; the
    // plain task is in no queue.
    for (task, skills) in [
        (&work.task, vec![IMPLEMENTING, "Apollo Naming"]),
        (&second, vec!["Apollo Naming"]),
    ] {
        let read = h.ok("get_node_context", json!({ "id": uri(task) })).await;
        assert_eq!(skill_names(&read), skills);
    }
    // A task of no project does not.
    let other = h.create("task", "Unrelated", json!({})).await;
    h.child(&other, "checkbox", "- [ ] Done").await;
    let read = h.ok("get_node_context", json!({ "id": uri(&other) })).await;
    assert!(skill_names(&read).is_empty(), "{read}");
}

/// "Implementing an Issue" and then "Reviewing an Issue", each step made as its
/// body says and with the versions the reads returned, under the live rules.
/// The work is a code change, so it is an issue, which the procedures are
/// written against, and step 6 records where it landed.
#[tokio::test]
async fn the_two_procedures_can_be_followed_step_by_step_through_the_tools() {
    let h = start().await;
    let work = planned_issue(&h).await;
    let task = uri(&work.task);

    // -- Implementing --
    // Step 1: list what is ready, take nothing; the user chooses, and the
    // chosen task is read with what governs it.
    let listed = h.ready_issues(10).await;
    assert_eq!(listed["nodes"][0]["id"], task, "{listed}");
    assert_eq!(h.status(&work.task).await, "open", "listing starts nothing");
    let run = h.with_context(&h.ready_issues(1).await).await;
    let item = &run["items"][0];
    assert_eq!(item["id"], task);

    // Step 2: start it with the version read. The same version is refused
    // afterwards: the task has moved.
    let start = json!({ "id": task, "status": "in_progress", "version": item["node_version"] });
    h.ok("update_task_status", start.clone()).await;
    let second_start = h.refused("update_task_status", start).await;
    assert!(
        second_start.contains("has changed since it was read"),
        "{second_start}"
    );
    assert_eq!(h.status(&work.task).await, "in_progress");

    // Step 5: tick each item with the version read, and post its evidence
    // as a comment on the checkbox, with no node written under it.
    let checkboxes = body_checkboxes(item);
    for checkbox in &checkboxes {
        let text = checkbox["content"].as_str().unwrap();
        h.ok(
            "update_node",
            json!({
                "id": checkbox["id"],
                "content": text.replacen("- [ ] ", "- [x] ", 1),
                "version": checkbox["node_version"],
            }),
        )
        .await;
        h.ok(
            "add_comment",
            json!({
                "node_id": checkbox["id"],
                "content": "cargo test export:: printed 4 passed",
            }),
        )
        .await;
        let under = h
            .ok(
                "get_node",
                json!({ "id": checkbox["id"], "format": "markdown" }),
            )
            .await;
        let markdown = under["markdown"].as_str().unwrap_or_default();
        assert!(!markdown.contains("printed 4 passed"), "{under}");
    }

    // Step 6: the pull request and the commits.
    h.ok(
        "update_node",
        json!({ "id": task, "field_values": {
            "pull_request": { "title": "Stream the export", "url": "https://example.com/pr/7" },
            "commits": [{ "title": "Stream rows", "url": "https://example.com/c/abc" }],
        } }),
    )
    .await;

    // Step 7: read the version now, and move it to review with it.
    let now = h.ok("get_node_context", json!({ "id": task })).await;
    h.ok(
        "update_task_status",
        json!({ "id": task, "status": "in_review", "version": now["node"]["node_version"] }),
    )
    .await;
    assert_eq!(h.status(&work.task).await, "in_review");

    // -- Reviewing --
    // Step 1: take a task awaiting review.
    let run = h
        .ok(
            "run_query",
            json!({ "query": "Awaiting review", "with_context": true, "limit": 1 }),
        )
        .await;
    let item = &run["items"][0];
    assert_eq!(item["id"], task);
    assert_eq!(skill_names(&run), [REVIEWING]);
    assert_eq!(
        item["properties"]["pull_request"]["url"], "https://example.com/pr/7",
        "{item}"
    );

    // Step 3: the checklist, and each item's evidence from the comments on
    // its checkbox, read with the issue's own comments in one call.
    let read = h
        .ok("get_node", json!({ "id": task, "format": "markdown" }))
        .await;
    let markdown = read["markdown"].as_str().unwrap_or_default();
    assert!(markdown.contains("- [x] Rows are streamed"), "{read}");
    let read = h
        .ok("get_node", json!({ "id": task, "comments": true }))
        .await;
    let evidence: Vec<&Value> = read["comments"].as_array().unwrap().iter().collect();
    assert_eq!(evidence.len(), checkboxes.len(), "{read}");
    for (comment, checkbox) in evidence.iter().zip(&checkboxes) {
        assert_eq!(comment["node_id"], checkbox["id"], "{read}");
        assert_eq!(comment["content"], "cargo test export:: printed 4 passed");
    }

    // Step 9: the outcome, as a comment on the issue, readable back through
    // `get_node` with `comments=true`.
    h.ok(
        "add_comment",
        json!({ "node_id": task, "content": "Review note (abc1234 Stream rows): both items hold." }),
    )
    .await;
    let with_comments = h
        .ok("get_node", json!({ "id": task, "comments": true }))
        .await;
    assert_eq!(
        with_comments["comments"][0]["content"],
        "Review note (abc1234 Stream rows): both items hold.",
        "{with_comments}"
    );
    assert_eq!(
        with_comments["comments"][0]["node_id"], task,
        "{with_comments}"
    );

    // Step 9: an issue that passed is ready to merge, not done, with the
    // version this read returned. It is listed to be landed, and is no
    // longer awaiting review.
    h.ok(
        "update_task_status",
        json!({ "id": task, "status": "ready_to_merge", "version": item["node_version"] }),
    )
    .await;
    assert_eq!(h.status(&work.task).await, "ready_to_merge");
    let awaiting = h
        .ok("run_query", json!({ "query": "Awaiting review" }))
        .await;
    assert_eq!(awaiting["count"], 0, "{awaiting}");
    let landing = h
        .ok("run_query", json!({ "query": "Ready to merge" }))
        .await;
    assert_eq!(landing["nodes"][0]["id"], task, "{landing}");

    // The change landed: done is set then.
    h.set(&work.task, json!({ "status": "done" })).await;
    assert_eq!(h.status(&work.task).await, "done");
}

/// `update_task_status` holds a status to the node's own type: an issue takes
/// the two statuses it adds to a task's, and a plain task refuses them, with
/// the statuses a task has named.
#[tokio::test]
async fn update_task_status_takes_an_issues_own_statuses_on_an_issue_only() {
    let h = start().await;
    let issue = h.create("issue", "Stream the rows", json!({})).await;
    let task = h.create("task", "Book the venue", json!({})).await;

    for status in [
        "in_review",
        "changes_requested",
        "in_review",
        "ready_to_merge",
    ] {
        h.ok(
            "update_task_status",
            json!({ "id": uri(&issue), "status": status }),
        )
        .await;
        assert_eq!(h.status(&issue).await, status);
    }

    for status in ["changes_requested", "ready_to_merge"] {
        let refused = h
            .refused(
                "update_task_status",
                json!({ "id": uri(&task), "status": status }),
            )
            .await;
        assert!(
            refused.contains("Must be one of: open, in_progress, in_review, done, cancelled"),
            "{refused}"
        );
        assert_eq!(h.status(&task).await, "open");
    }
    // A value neither type has is refused on an issue with the issue's values.
    let refused = h
        .refused(
            "update_task_status",
            json!({ "id": uri(&issue), "status": "triage" }),
        )
        .await;
    assert!(refused.contains("ready_to_merge"), "{refused}");
}

/// Writing a Spec, step by step through the tools: the spec is created without
/// a status and so is a draft, each criterion is an unchecked checkbox under
/// it, and approving one with no criterion is rejected. Approval is the
/// user's, so nothing here sets it before the criteria are in.
#[tokio::test]
async fn a_spec_is_written_as_a_draft_with_checkbox_criteria() {
    let h = start().await;
    let created = h
        .ok(
            "create_node",
            json!({
                "node_type": "spec",
                "content": "Export",
                "field_values": {
                    "objective": "Let a user export a project as CSV",
                    "boundaries": "Never include archived records"
                }
            }),
        )
        .await;
    let spec = created["id"]
        .as_str()
        .expect("create_node returns the id")
        .trim_start_matches("nodespace://")
        .to_string();
    let stored = h.ns.get_node(&spec).await.unwrap().unwrap();
    assert_eq!(stored.properties["spec"]["spec_status"], "draft");

    // The spec has no criterion yet, so an approval is rejected.
    let version = stored.version;
    let rejected = h
        .refused(
            "update_node",
            json!({
                "id": uri(&spec),
                "version": version,
                "field_values": { "spec_status": "approved" }
            }),
        )
        .await;
    assert!(rejected.to_lowercase().contains("checkbox"), "{rejected}");

    for criterion in [
        "- [ ] The export finishes in under a second for 10,000 rows",
        "- [ ] Archived records are left out",
    ] {
        h.ok(
            "create_node",
            json!({ "node_type": "checkbox", "parent_id": uri(&spec), "content": criterion }),
        )
        .await;
    }
    // The sections are ordinary nodes beside the criteria, not criteria.
    for (section, items) in [
        (
            "User stories",
            &["As a user, I want to export a project, so that I can share it"][..],
        ),
        (
            "Testing decisions",
            &[
                "Tested at: the export command",
                "Only visible behaviour is checked",
            ][..],
        ),
        ("Out of scope", &["Other formats"][..]),
    ] {
        h.section(&spec, section, items).await;
    }
    let children = h.ns.get_children(&spec).await.unwrap();
    let criteria: Vec<_> = children
        .iter()
        .filter(|c| c.node_type == "checkbox")
        .collect();
    assert_eq!(criteria.len(), 2);
    assert!(criteria.iter().all(|c| c.content.starts_with("- [ ] ")));
    assert_eq!(
        children.iter().filter(|c| c.node_type == "header").count(),
        3
    );
    let still_draft = h.ns.get_node(&spec).await.unwrap().unwrap();
    assert_eq!(still_draft.properties["spec"]["spec_status"], "draft");

    // With its criteria in, and its sections beside them, it can be
    // approved: the user's call, made here as the user's write.
    h.ok(
        "update_node",
        json!({
            "id": uri(&spec),
            "version": still_draft.version,
            "field_values": { "spec_status": "approved" }
        }),
    )
    .await;
}

/// Only direct checkbox children are a checklist. A checkbox beneath a
/// section header is content: it is no criterion for readiness, and an
/// unticked one does not stop the direct checklist closing the task.
#[tokio::test]
async fn a_checkbox_beneath_a_section_is_not_a_checklist_item() {
    let h = start().await;

    // An issue whose only checkbox sits under a header has no checklist, so
    // it is not ready.
    let hidden = h.create("issue", "Hidden checklist", json!({})).await;
    let repository = h.create("software-project", "Apollo", json!({})).await;
    h.link(&repository, "tasks", &hidden).await;
    let section = h.section(&hidden, "Acceptance", &[]).await;
    h.child(&section, "checkbox", "- [ ] Not a criterion").await;
    let run = h.ready_issues(10).await;
    assert_eq!(run["count"], 0, "{run}");

    // With a direct checklist it is ready, and the nested gap does not stop
    // it being closed once the direct item is ticked.
    h.child(&hidden, "checkbox", "- [x] The change landed")
        .await;
    let run = h.ready_issues(10).await;
    assert_eq!(run["nodes"][0]["id"], uri(&hidden), "{run}");
    for status in ["in_progress", "in_review", "done"] {
        h.ok(
            "update_task_status",
            json!({ "id": uri(&hidden), "status": status }),
        )
        .await;
    }
    assert_eq!(h.status(&hidden).await, "done");
}

/// The sections a procedure writes are read back whole by the rule the
/// reading procedures include, in order, which a context read does not do.
#[tokio::test]
async fn a_specs_sections_are_read_back_with_the_markdown_read() {
    let h = start().await;
    let spec = h.create("spec", "Export", json!({})).await;
    h.child(&spec, "checkbox", "- [ ] Exports finish in a second")
        .await;
    h.section(
        &spec,
        "Testing decisions",
        &["Tested at: the export command"],
    )
    .await;
    h.section(&spec, "Out of scope", &["Other formats"]).await;

    let read = h
        .ok(
            "get_node",
            json!({ "id": uri(&spec), "format": "markdown" }),
        )
        .await;
    let text = read.to_string();
    for needle in [
        "## Testing decisions",
        "Tested at: the export command",
        "## Out of scope",
        "Other formats",
    ] {
        assert!(text.contains(needle), "{needle} missing from {text}");
    }
    assert!(
        text.find("## Testing decisions") < text.find("## Out of scope"),
        "{text}"
    );
}

/// A real spec is several kilobytes of sections. The markdown read returns
/// all of it, the last section and a gap in a spec's failure modes included,
/// and an issue's brief reads back the same way.
#[tokio::test]
async fn a_long_record_is_read_back_whole_with_its_last_section() {
    let h = start().await;
    let spec = h.create("spec", "Export", json!({})).await;
    let stories: Vec<String> = (1..=40)
        .map(|n| {
            format!(
                "As user {n}, I want to export project {n} as a CSV file, so that I can \
                 share it with the people I work with"
            )
        })
        .collect();
    let story_refs: Vec<&str> = stories.iter().map(String::as_str).collect();
    h.section(&spec, "User stories", &story_refs).await;
    h.section(&spec, "Out of scope", &["Other formats"]).await;
    h.child(&spec, "checkbox", "- [ ] The last criterion").await;

    let text = h
        .ok(
            "get_node",
            json!({ "id": uri(&spec), "format": "markdown" }),
        )
        .await
        .to_string();
    assert!(text.len() > 4_000, "the fixture must exceed the search cut");
    for needle in [
        "As user 40",
        "## Out of scope",
        "Other formats",
        "The last criterion",
    ] {
        assert!(text.contains(needle), "{needle} cut from the read");
    }
    assert!(!text.contains("[truncated]"), "{text}");

    let failures = h
        .section(&spec, "Failure modes", &["A write fails half way"])
        .await;
    h.child(&failures, "checkbox", "- [ ] GAP: wide rows are untested")
        .await;
    let issue = h.create("issue", "Stream the rows", json!({})).await;
    h.section(&issue, "Behaviour", &["Rows are written as they are read"])
        .await;
    for (id, needles) in [
        (
            &spec,
            [
                "## Failure modes",
                "A write fails half way",
                "GAP: wide rows are untested",
            ],
        ),
        (
            &issue,
            [
                "## Behaviour",
                "Rows are written as they are read",
                "Behaviour",
            ],
        ),
    ] {
        let text = h
            .ok("get_node", json!({ "id": uri(id), "format": "markdown" }))
            .await
            .to_string();
        for needle in needles {
            assert!(text.contains(needle), "{needle} missing from {text}");
        }
    }
}

/// A review that finds an item unmet unticks it, says why beneath it, and
/// sends the task back, where it carries the implementing procedure again.
#[tokio::test]
async fn a_review_that_fails_sends_the_task_back_to_the_implementer() {
    let h = start().await;
    let work = planned_issue(&h).await;
    let task = uri(&work.task);
    for checkbox in h.ns.get_children(&work.task).await.unwrap() {
        let ticked = checkbox.content.replacen("- [ ] ", "- [x] ", 1);
        h.ns.update_node(
            &checkbox.id,
            checkbox.version,
            NodeUpdate::new().with_content(ticked),
        )
        .await
        .unwrap();
    }
    h.set(&work.task, json!({ "status": "in_progress" })).await;
    h.set(&work.task, json!({ "status": "in_review" })).await;

    let read = h
        .ok("get_node_context", json!({ "id": task, "format": "json" }))
        .await;
    let unmet = &body_checkboxes(&read["node"])[1];
    h.ok(
        "update_node",
        json!({ "id": unmet["id"], "content": "- [ ] A test covers 10,000 rows" }),
    )
    .await;
    h.ok(
        "create_node",
        json!({ "node_type": "text", "parent_id": unmet["id"], "content": "The test stops at 100 rows." }),
    )
    .await;
    h.ok(
        "update_task_status",
        json!({ "id": task, "status": "in_progress", "version": read["node"]["node_version"] }),
    )
    .await;

    assert_eq!(h.status(&work.task).await, "in_progress");
    let back = h.ok("get_node_context", json!({ "id": task })).await;
    assert!(skill_names(&back).is_empty(), "{back}");
    // And it cannot be finished while the item is unticked.
    let done = h
        .refused(
            "update_task_status",
            json!({ "id": task, "status": "done" }),
        )
        .await;
    assert!(done.contains("unchecked item"), "{done}");
}

/// ADR-072: an edit to a seeded skill's body is kept by the next open, and a
/// reset restores what ships.
#[tokio::test]
async fn an_edited_procedure_survives_an_open_and_a_reset_restores_it() {
    let h = start().await;
    let body = |h: &Harness| {
        let ns = h.ns.clone();
        async move {
            ns.get_children(IMPLEMENTING_AN_ISSUE_SKILL_ID)
                .await
                .unwrap()
                .into_iter()
                .map(|line| line.content)
                .collect::<Vec<_>>()
        }
    };
    let shipped = body(&h).await;

    let first =
        h.ns.get_children(IMPLEMENTING_AN_ISSUE_SKILL_ID)
            .await
            .unwrap()[0]
            .clone();
    h.ns.update_node(
        &first.id,
        first.version,
        NodeUpdate::new().with_content("Our team pairs on every task.".to_string()),
    )
    .await
    .unwrap();

    seed_agent_tables(&h.ns).await;
    assert_eq!(body(&h).await[0], "Our team pairs on every task.");

    let template = seed_skill_nodes()
        .into_iter()
        .find(|template| template.id == IMPLEMENTING_AN_ISSUE_SKILL_ID)
        .unwrap();
    h.ns.reset_seed_node(
        &prepare_nodes_from_template(&template).unwrap(),
        false,
        true,
    )
    .await
    .unwrap();
    assert_eq!(body(&h).await, shipped);
}

/// ADR-072: a procedure the user detached from a board stays detached across
/// an open, including one that replaces the skill's config, and a reset of
/// its links restores it.
#[tokio::test]
async fn a_detached_procedure_stays_detached_and_a_reset_restores_it() {
    let h = start().await;
    let attached = |h: &Harness| {
        let ns = h.ns.clone();
        async move {
            let mut targets = ns.current_links(ASKING_THE_USER_SKILL_ID).await.unwrap();
            targets.sort();
            targets
        }
    };
    let shipped = vec![SPECS_BY_STATUS_QUERY_ID.to_string()];
    assert_eq!(attached(&h).await, shipped);

    h.ns.delete_relationship(
        ASKING_THE_USER_SKILL_ID,
        SKILL_ATTACHED_TO,
        SPECS_BY_STATUS_QUERY_ID,
    )
    .await
    .unwrap();

    // A restart, and a config reset that rewrites the skill's `_seed`.
    seed_agent_tables(&h.ns).await;
    let template = seed_skill_nodes()
        .into_iter()
        .find(|template| template.id == ASKING_THE_USER_SKILL_ID)
        .unwrap();
    h.ns.reset_seed_node(
        &prepare_nodes_from_template(&template).unwrap(),
        true,
        false,
    )
    .await
    .unwrap();
    seed_agent_tables(&h.ns).await;
    assert!(attached(&h).await.is_empty());

    let links = shipped_attached_to_for(ASKING_THE_USER_SKILL_ID).unwrap();
    assert!(h.ns.reset_links(links).await.unwrap());
    assert_eq!(attached(&h).await, shipped);
    seed_agent_tables(&h.ns).await;
    assert_eq!(attached(&h).await, shipped);
}

/// "Creating an Issue" and "Answering a Question", each step made as its body
/// says, through the tools: a task created outside a spec is ready as it is
/// created, a task with no checklist is not, and a question that blocks a
/// task is the person's to answer, which releases it with its status and
/// assignee as they were (ADR-099).
#[tokio::test]
async fn creating_a_task_and_answering_a_question_can_be_followed_through_the_tools() {
    let h = start().await;
    let project = h.create("software-project", "Apollo", json!({})).await;

    // Creating, steps 1 and 2: look for it built and for a decision that
    // declined it. Nothing is found, and what was searched is said.
    for node_type in ["task", "spec", "decision"] {
        h.ok(
            "search_nodes",
            json!({ "query": "retry the upload", "node_type": node_type }),
        )
        .await;
    }

    // Steps 6 to 8: the issue, its brief, its checklist and its project.
    let created = h
        .ok(
            "create_node",
            json!({ "node_type": "issue", "content": "An upload retries on a dropped connection" }),
        )
        .await;
    let issue = bare(created["id"].as_str().unwrap());
    h.ok(
        "create_node",
        json!({
            "node_type": "text", "parent_id": issue,
            "content": "Uploads resume after a dropped connection. Out of scope: resumable chunks.",
        }),
    )
    .await;
    h.ok(
        "create_node",
        json!({
            "node_type": "checkbox", "parent_id": issue,
            "content": "- [ ] A dropped upload is retried up to three times",
        }),
    )
    .await;
    h.ok(
        "create_relationship",
        json!({ "from_id": uri(&project), "relationship_type": "tasks", "to_id": issue }),
    )
    .await;

    // It is ready the moment it exists.
    let ready = h.ready_issues(1).await;
    assert_eq!(ready["nodes"][0]["id"], uri(&issue), "{ready}");

    // A task typed by hand has no checklist, so it is not ready.
    let by_hand = h
        .create("task", "Look at the export timeout", json!({}))
        .await;
    let ready = h.ready_issues(10).await;
    assert_eq!(ready["count"], 1, "{ready}");
    assert!(!ready.to_string().contains(&by_hand), "{ready}");

    // A question the issue's owner needs answered by the user: a task
    // assigned to them that blocks the issue.
    let me = h.ns.get_local_person().await.unwrap().unwrap().id;
    let question = bare(
        h.ok(
            "create_node",
            json!({ "node_type": "task", "content": "Is three retries enough, or is it five?" }),
        )
        .await["id"]
            .as_str()
            .unwrap(),
    );
    h.ok(
        "create_relationship",
        json!({ "from_id": uri(&me), "relationship_type": "tasks", "to_id": question }),
    )
    .await;
    h.ok(
        "create_relationship",
        json!({ "from_id": question, "relationship_type": "blocks", "to_id": issue }),
    )
    .await;

    // The stopped issue is no longer ready and has not changed.
    assert_eq!(h.status(&issue).await, "open");
    let ready = h.ready_issues(10).await;
    assert_eq!(ready["count"], 0, "{ready}");

    // Answering, steps 1 to 3: the question is the user's; the search finds
    // it and a context read of it brings back the task it blocks. The answer
    // is recorded under it and it is completed.
    let found = h.waiting_questions(1).await;
    assert_eq!(found["nodes"][0]["id"], uri(&question), "{found}");
    let waiting = h.with_context_paths(&found, json!([["blocks"]])).await;
    let item = &waiting["items"][0];
    assert_eq!(item["id"], uri(&question), "{waiting}");
    assert!(
        reached(&item["paths"])
            .iter()
            .any(|(path, ids)| path == "blocks" && ids.contains(&uri(&issue))),
        "the task it blocks comes back: {waiting}"
    );
    h.ok(
        "create_node",
        json!({ "node_type": "text", "parent_id": question, "content": "Five." }),
    )
    .await;
    h.ok(
        "update_task_status",
        json!({ "id": uri(&question), "status": "done", "version": item["node_version"] }),
    )
    .await;

    // The issue is ready again, with nothing else changed on it.
    assert_eq!(h.status(&issue).await, "open");
    let ready = h.ready_issues(1).await;
    assert_eq!(ready["nodes"][0]["id"], uri(&issue), "{ready}");
    let waiting = h.waiting_questions(10).await;
    assert_eq!(waiting["count"], 0, "{waiting}");
}

/// The text of a finding, as a reviewer writes it and then decides it.
const UNDECIDED: &str = "- [ ] Finding (spec, high): rows are not streamed.";
const TO_FIX: &str =
    "- [ ] Finding (spec, high): rows are not streamed. Decision: fix. Reason: spec item one.";
const FIXED: &str =
    "- [x] Finding (spec, high): rows are not streamed. Decision: fix. Reason: spec item one.";

/// The heading a review writes its findings under, made under `issue`.
async fn findings_heading(h: &Harness, issue: &str) -> String {
    h.child(issue, "header", "## Review Findings").await
}

/// Tick both checklist items of a planned work item and move it into review.
async fn into_review(h: &Harness, work: &Work) {
    into_review_node(h, &work.task).await;
}

/// Tick every checklist item of `id` and move it into review.
async fn into_review_node(h: &Harness, id: &str) {
    for checkbox in h.ns.get_children(id).await.unwrap() {
        let ticked = checkbox.content.replacen("- [ ] ", "- [x] ", 1);
        h.ns.update_node(
            &checkbox.id,
            checkbox.version,
            NodeUpdate::new().with_content(ticked),
        )
        .await
        .unwrap();
    }
    h.set(id, json!({ "status": "in_progress" })).await;
    h.set(id, json!({ "status": "in_review" })).await;
}

/// Move `id` to `status`, and return the refusal when a rule stops it.
async fn try_status(h: &Harness, id: &str, status: &str) -> Result<(), String> {
    let version = h.ns.get_node(id).await.unwrap().unwrap().version;
    h.ns.update_node(
        id,
        version,
        NodeUpdate::new().with_properties(json!({ "status": status })),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

async fn rewrite(h: &Harness, id: &str, content: &str) {
    let version = h.ns.get_node(id).await.unwrap().unwrap().version;
    h.ns.update_node(
        id,
        version,
        NodeUpdate::new().with_content(content.to_string()),
    )
    .await
    .unwrap();
}

/// The review flow of an issue, through the rules and the queues: a finding
/// with no decision keeps it in review, a finding decided fix sends it back
/// and keeps it out of review and out of ready to merge until it is fixed,
/// and each stage's queue lists it alone with its own procedure.
#[tokio::test]
async fn an_issue_moves_through_review_by_its_findings() {
    let h = start().await;
    let work = planned_issue(&h).await;
    let issue = uri(&work.task);
    into_review(&h, &work).await;

    // A finding that has no decision stops the issue leaving review, in
    // either direction.
    let findings = findings_heading(&h, &work.task).await;
    let finding = h.child(&findings, "checkbox", UNDECIDED).await;
    for status in ["changes_requested", "ready_to_merge"] {
        let refused = try_status(&h, &work.task, status).await.unwrap_err();
        assert!(refused.contains("no decision"), "{status}: {refused}");
    }
    // Done is held by the findings rule too: a ticked finding with no
    // decision is refused for that alone.
    rewrite(
        &h,
        &finding,
        "- [x] Finding (spec, high): rows are not streamed.",
    )
    .await;
    let refused = try_status(&h, &work.task, "done").await.unwrap_err();
    assert!(refused.contains("no decision"), "done: {refused}");
    // A finding that quotes the word is still undecided: only the three
    // decision tokens decide one.
    rewrite(
        &h,
        &finding,
        "- [ ] Finding (spec, high): the spec says \"Decision: \" is required.",
    )
    .await;
    let refused = try_status(&h, &work.task, "ready_to_merge")
        .await
        .unwrap_err();
    assert!(refused.contains("no decision"), "quoted: {refused}");
    rewrite(&h, &finding, UNDECIDED).await;
    assert_eq!(h.status(&work.task).await, "in_review");

    // Decided fix, it can be sent back, and is then in Changes requested
    // alone, with the procedure for addressing the findings.
    rewrite(&h, &finding, TO_FIX).await;
    try_status(&h, &work.task, "changes_requested")
        .await
        .unwrap();
    let back = h
        .ok(
            "run_query",
            json!({ "query": "Changes requested", "with_context": true, "limit": 1 }),
        )
        .await;
    assert_eq!(back["items"][0]["id"], issue, "{back}");
    // It carries the addressing procedure alone, and a sent-back issue is
    // not ready to be started again.
    assert_eq!(skill_names(&back), [ADDRESSING], "{back}");
    assert_eq!(h.ready_issues(10).await["count"], 0);
    for queue in ["Awaiting review", "Ready to merge"] {
        let run = h.ok("run_query", json!({ "query": queue })).await;
        assert_eq!(run["count"], 0, "{queue}: {run}");
    }

    // Neither review nor merge while the fix is open.
    for status in ["in_review", "ready_to_merge"] {
        let refused = try_status(&h, &work.task, status).await.unwrap_err();
        assert!(refused.contains("decided fix"), "{status}: {refused}");
    }
    assert_eq!(h.status(&work.task).await, "changes_requested");

    // Fixed, it goes back to review, and is awaiting review alone.
    rewrite(&h, &finding, FIXED).await;
    try_status(&h, &work.task, "in_review").await.unwrap();
    let awaiting = h
        .ok("run_query", json!({ "query": "Awaiting review" }))
        .await;
    assert_eq!(awaiting["nodes"][0]["id"], issue, "{awaiting}");
    let changes = h
        .ok("run_query", json!({ "query": "Changes requested" }))
        .await;
    assert_eq!(changes["count"], 0, "{changes}");

    // A deferred finding is settled, so it holds nothing back, and the
    // issue is ready to merge, listed to be landed and no longer awaiting.
    h.child(
        &findings,
        "checkbox",
        "- [x] Finding (standards, low): a name. Decision: defer. Reason: renamed later.",
    )
    .await;
    try_status(&h, &work.task, "ready_to_merge").await.unwrap();
    let landing = h
        .ok("run_query", json!({ "query": "Ready to merge" }))
        .await;
    assert_eq!(landing["nodes"][0]["id"], issue, "{landing}");
    let awaiting = h
        .ok("run_query", json!({ "query": "Awaiting review" }))
        .await;
    assert_eq!(awaiting["count"], 0, "{awaiting}");

    // The landing is the team's: done is set when the change lands, and an
    // unfixed finding could not have got here.
    try_status(&h, &work.task, "done").await.unwrap();
}

/// A suggestion is a comment on the issue, not a checkbox, so it is not a
/// finding: it needs no decision and holds neither the move out of review nor
/// the one to done. A finding that also states its severity is still read as a
/// finding.
#[tokio::test]
async fn a_suggestion_does_not_hold_the_issue_in_review() {
    let h = start().await;
    let work = planned_issue(&h).await;
    into_review(&h, &work).await;

    h.ok(
        "add_comment",
        json!({
            "node_id": uri(&work.task),
            "content": "Suggestion (change): rename `rows` to `streamed_rows`. Principle: names say intent.",
        }),
    )
    .await;
    // A reviewer's finding with its severity opens the same way and still
    // needs its decision.
    let findings = findings_heading(&h, &work.task).await;
    let finding = h
        .child(
            &findings,
            "checkbox",
            "- [ ] Finding (change, high, important): rows are not streamed. Principle: bound memory.",
        )
        .await;
    let refused = try_status(&h, &work.task, "ready_to_merge")
        .await
        .unwrap_err();
    assert!(refused.contains("no decision"), "{refused}");

    rewrite(
        &h,
        &finding,
        "- [x] Finding (change, high, important): rows are not streamed. Principle: bound memory. Decision: defer. Reason: size medium, needs its own investigation.",
    )
    .await;
    try_status(&h, &work.task, "ready_to_merge").await.unwrap();
    try_status(&h, &work.task, "done").await.unwrap();
}

/// A finding decided fix cannot be skipped on the way to done either. The
/// criteria rule does not read the Review Findings heading, so the findings
/// rule refuses it; once the finding is fixed and checked, done is allowed.
#[tokio::test]
async fn an_unfixed_finding_cannot_reach_done() {
    let h = start().await;
    let work = planned_issue(&h).await;
    into_review(&h, &work).await;
    let findings = findings_heading(&h, &work.task).await;
    let finding = h.child(&findings, "checkbox", TO_FIX).await;
    try_status(&h, &work.task, "changes_requested")
        .await
        .unwrap();
    let refused = try_status(&h, &work.task, "done").await.unwrap_err();
    assert!(refused.contains("unchecked finding"), "{refused}");

    rewrite(&h, &finding, FIXED).await;
    try_status(&h, &work.task, "done").await.unwrap();
}

/// The Review Findings heading is matched at any level and in any letter
/// case, and a finding under any other heading, such as the Acceptance
/// Criteria one, is not read by the findings rule.
#[tokio::test]
async fn the_findings_heading_is_matched_by_its_words_alone() {
    let h = start().await;
    let work = planned_issue(&h).await;
    into_review(&h, &work).await;

    let findings = h.child(&work.task, "header", "#### review findings").await;
    let finding = h.child(&findings, "checkbox", UNDECIDED).await;
    let refused = try_status(&h, &work.task, "ready_to_merge")
        .await
        .unwrap_err();
    assert!(refused.contains("no decision"), "{refused}");
    rewrite(&h, &finding, FIXED).await;

    // Ticked with no decision: under the Review Findings heading this would
    // be refused, and under the Acceptance Criteria heading it is a ticked
    // criterion.
    let criteria = h
        .child(&work.task, "header", "## Acceptance Criteria")
        .await;
    h.child(
        &criteria,
        "checkbox",
        "- [x] Finding (spec, high): rows are not streamed.",
    )
    .await;
    try_status(&h, &work.task, "ready_to_merge").await.unwrap();
    try_status(&h, &work.task, "done").await.unwrap();
}

/// A finding is read under the Review Findings heading only. A checkbox
/// directly under the issue, such as a finding written there before the
/// heading, is a checklist item: the findings rule does not read it, and the
/// criteria rule still keeps the issue from done while it is unchecked.
#[tokio::test]
async fn a_finding_directly_under_the_issue_is_a_checklist_item() {
    let h = start().await;
    let work = planned_issue(&h).await;
    into_review(&h, &work).await;

    // Ticked with no decision: under the heading this would be refused.
    let direct = h
        .child(
            &work.task,
            "checkbox",
            "- [x] Finding (spec, high): rows are not streamed.",
        )
        .await;
    try_status(&h, &work.task, "ready_to_merge").await.unwrap();

    // Unchecked, it holds done as any checklist item does.
    rewrite(&h, &direct, TO_FIX).await;
    let refused = try_status(&h, &work.task, "done").await.unwrap_err();
    assert!(
        refused.contains("unchecked item") && !refused.contains("finding"),
        "{refused}"
    );
    rewrite(&h, &direct, FIXED).await;
    try_status(&h, &work.task, "done").await.unwrap();
}

/// The review rules are written against `issue`: a plain task is touched by
/// none of them, whatever its checkboxes say, and goes from review to done.
#[tokio::test]
async fn a_plain_task_is_touched_by_none_of_the_review_rules() {
    let h = start().await;
    let plain = h.create("task", "Stream the rows", json!({})).await;
    h.child(&plain, "checkbox", "- [ ] Rows are streamed").await;
    let work = Work {
        task: plain,
        ..planned_issue(&h).await
    };
    into_review(&h, &work).await;

    let findings = findings_heading(&h, &work.task).await;
    h.child(&findings, "checkbox", TO_FIX).await;
    h.child(&findings, "checkbox", UNDECIDED).await;

    // Moves the findings rules guard on an issue are free on a task.
    try_status(&h, &work.task, "in_progress").await.unwrap();
    try_status(&h, &work.task, "in_review").await.unwrap();
    let awaiting = h
        .ok("run_query", json!({ "query": "Awaiting review" }))
        .await;
    assert_eq!(awaiting["count"], 0, "the queue lists issues: {awaiting}");
    try_status(&h, &work.task, "done").await.unwrap();
}

/// What the decision guidance tells an agent about a status, in both forms:
/// an issue is linked before a decision is accepted, a decision with nothing
/// left to do goes straight to in effect, and a refusal is read and followed.
#[test]
fn the_decision_guidance_states_the_two_status_paths() {
    let rendered = |title: &str| {
        let seed = skill_seeds().iter().find(|s| s.title == title).unwrap();
        [seed.template().markdown_content, seed.external_body()]
    };

    for text in rendered("Recording a Decision") {
        assert!(
            text.contains("link or file the issue that carries it out first"),
            "{text}"
        );
        assert!(
            text.contains("straight from Proposed to In effect, and needs no issue"),
            "{text}"
        );
        assert!(
            text.contains("read the refusal message and follow it"),
            "{text}"
        );
        // Following a refusal never costs real work without the user.
        assert!(text.contains("needs the user's agreement"), "{text}");
    }

    // A declined request files no work, so its decision is never accepted.
    for text in rendered(CREATING) {
        assert!(
            text.contains("straight from Proposed to In effect"),
            "{text}"
        );
        assert!(!text.contains("decision_status=accepted"), "{text}");
        assert!(!text.contains(r#""decision_status": "accepted""#), "{text}");
    }

    for form in [RuleForm::Agent, RuleForm::SkillMd] {
        let accept = rule_text("decision-accept", form).unwrap();
        let link = accept.find("decisions").expect("it links the issue");
        let status = accept.find("accepted").expect("it accepts");
        assert!(link < status, "the issue is linked first: {accept}");
        assert!(accept.contains("only then"), "{accept}");
    }
    // The link runs from the issue to the decision.
    let accept = rule_text("decision-accept", RuleForm::Agent).unwrap();
    assert!(
        accept.contains(r#"from_id the issue's id, relationship_type "decisions""#),
        "{accept}"
    );
    let accept = rule_text("decision-accept", RuleForm::SkillMd).unwrap();
    assert!(
        accept.contains("--from <issue-id> --type decisions --to <decision-id>"),
        "{accept}"
    );

    // Existing work is found by title: an issue among the issues, and the
    // task a question stops among the tasks, which lists issues too.
    for (rule, kind) in [
        ("decision-task-find", "issue"),
        ("task-create-find-built", "issue"),
        ("task-question-create", "task"),
    ] {
        let text = rule_text(rule, RuleForm::SkillMd).unwrap();
        assert!(
            text.contains(&format!(
                "nodespace node query --type {kind} --title-contains"
            )),
            "{text}"
        );
    }
}

/// When nobody is named to answer a question, the procedure turns to the
/// person the stopped task is `created_by`, and asks the user when that link
/// is blank, as it is in every database with no author. It never names the
/// task creator relationship, which no schema declares.
#[test]
fn a_question_with_no_named_owner_goes_to_created_by_or_the_user() {
    for form in [RuleForm::Agent, RuleForm::SkillMd] {
        let text = rule_text("task-question-create", form).unwrap();
        assert!(text.contains("created_by"), "{text}");
        assert!(text.contains("ask the user who owes the answer"), "{text}");
        assert!(!text.contains("creator"), "{text}");
    }
    let skill = skill_seeds()
        .iter()
        .find(|seed| seed.id == ANSWERING_A_QUESTION_SKILL_ID)
        .expect("Answering a Question is seeded")
        .body;
    assert!(skill.contains("created_by"), "{skill}");
    assert!(skill.contains("ask the user who owes it"), "{skill}");
    assert!(!skill.contains("creator"), "{skill}");
}

/// `nodespace search` with a query ranks by meaning, so it never returns a
/// node of a type that is not embedded. No built-in skill sends an agent
/// outside the app to look for one that way.
#[test]
fn no_skill_searches_by_meaning_for_a_type_that_is_not_embedded() {
    let behaviors = NodeBehaviorRegistry::new();
    let mut searched = 0;
    for seed in skill_seeds() {
        let body = seed.external_body();
        for command in body.split("`nodespace search \"").skip(1) {
            let command = command.split('`').next().unwrap();
            let (query, flags) = command.split_once('"').expect("the query is closed");
            if query.is_empty() || query == "*" {
                continue;
            }
            for node_type in flags
                .split("--type ")
                .skip(1)
                .filter_map(|f| f.split_whitespace().next())
                .filter(|t| !t.starts_with('<'))
            {
                searched += 1;
                let node = Node::new(node_type.to_string(), "Title".to_string(), json!({}));
                let behavior = behaviors
                    .get(node_type)
                    .unwrap_or_else(|| panic!("{}: no type {node_type}", seed.title));
                assert!(
                    behavior.get_embeddable_content(&node).is_some(),
                    "{}: `nodespace search` never returns a {node_type}",
                    seed.title
                );
            }
        }
    }
    assert!(searched > 0, "no search command was read");
}

/// The status values the decision guidance names pass core's rules in the
/// order it gives them: accepted needs a linked open task, and a standing
/// rule goes in effect with none.
#[tokio::test]
async fn the_decision_status_calls_pass_the_rules_in_the_order_the_guidance_gives() {
    let h = start().await;
    let accepted = recipe("decision-accept");
    let in_effect = recipe("decision-in-effect");
    let set = |id: &str, values: &Value| json!({ "id": uri(id), "field_values": values });

    let rule = h
        .create("decision", "Sessions are server-side", json!({}))
        .await;
    let refusal = h.refused("update_node", set(&rule, &accepted)).await;
    assert!(refusal.contains("Link an issue"), "{refusal}");
    h.ok("update_node", set(&rule, &in_effect)).await;

    let pending = h
        .create("decision", "Exports are streamed", json!({}))
        .await;
    let task = h.create("issue", "Stream the export", json!({})).await;
    // The in-app search the guidance gives for the issue finds it.
    let found = h
        .ok(
            "search_nodes",
            json!({ "query": "Stream the export", "node_type": "issue" }),
        )
        .await;
    assert!(found.to_string().contains(&task), "{found}");
    h.ok(
        "create_relationship",
        json!({ "from_id": uri(&task), "relationship_type": "decisions", "to_id": uri(&pending) }),
    )
    .await;
    let refusal = h.refused("update_node", set(&pending, &in_effect)).await;
    assert!(refusal.contains("not finished"), "{refusal}");
    h.ok("update_node", set(&pending, &accepted)).await;
}

/// What each delivery procedure must say, read from the body an agent gets
/// (agent and external form alike).
#[test]
fn the_delivery_procedures_state_what_they_are_held_to() {
    let rendered = |title: &str| {
        let seed = skill_seeds().iter().find(|s| s.title == title).unwrap();
        [seed.template().markdown_content, seed.external_body()]
    };

    for text in rendered(IMPLEMENTING) {
        // The user chooses; nothing is started on the agent's own.
        assert!(
            text.contains("you do not take an issue on your own"),
            "{text}"
        );
        assert!(text.contains("stop until the user chooses"), "{text}");
        // Test-first, one item at a time, and bulk test writing named as not
        // this; the evidence shows both runs.
        assert!(text.contains("write one failing test"), "{text}");
        assert!(text.contains("see it fail"), "{text}");
        assert!(
            text.contains("Writing all the tests first and the code afterwards is not this"),
            "{text}"
        );
        assert!(
            text.contains("the failing run, then the passing run"),
            "{text}"
        );
        // The full suite once, and bounded fix attempts.
        assert!(
            text.contains("run the project's whole test suite once"),
            "{text}"
        );
        assert!(text.contains("three at most"), "{text}");
        assert!(text.contains("a single rerun"), "{text}");
        // The body is read as a document before any planning.
        assert!(
            text.contains("every criterion, as a document before you plan anything"),
            "{text}"
        );
        // The work ends when the review has passed, and the merge is the
        // user's, a step after it.
        assert!(text.contains("does not finish your work"), "{text}");
        assert!(
            text.contains("ends only when the review has passed"),
            "{text}"
        );
        let review = text.find("STAY WITH IT THROUGH THE REVIEW").unwrap();
        let merge = text.find("THE MERGE IS THE USER'S").unwrap();
        assert!(review < merge, "{text}");
    }

    for text in rendered("Completing an Issue") {
        // The landed commit is recorded before done, and the branch commits
        // do not stand in for it.
        let commit = text.find("RECORD THE COMMIT THAT LANDED").unwrap();
        let done = text.find("MARK IT DONE").unwrap();
        assert!(commit < done, "{text}");
        assert!(text.contains("after a squash merge"), "{text}");
        assert!(text.contains("written whole"), "{text}");
        // A spec's criteria are not ticked.
        assert!(
            text.contains("The spec's own criteria are not ticked"),
            "{text}"
        );
    }

    for text in rendered(REVIEWING) {
        // A different session: how the reviewer tells is written down.
        assert!(text.contains("you implemented it: stop"), "{text}");
        assert!(text.contains("ticked an item"), "{text}");
        // Two separate passes, with the audit's five marks.
        assert!(text.contains("PASS ONE, AGAINST THE SPEC"), "{text}");
        assert!(text.contains("PASS TWO, AGAINST THE STANDARDS"), "{text}");
        assert!(text.contains("never merged"), "{text}");
        for mark in ["done", "partial", "not done", "changed", "unverifiable"] {
            assert!(text.contains(mark), "the audit has no mark {mark:?}");
        }
        assert!(text.contains("did not ask for"), "{text}");
        // A weakened check is the user's, as restore or keep.
        assert!(text.contains("restore or keep"), "{text}");
        assert!(text.contains("never decided by you"), "{text}");
        // A decision per finding, before any fix.
        assert!(text.contains("fix, defer or reject"), "{text}");
        // An issue with no spec has what it is reviewed against.
        assert!(text.contains("An issue with no spec"), "{text}");
        // An issue that passed is not done.
        assert!(text.contains("ready to merge and not done"), "{text}");
        // Review notes and suggestions are comments on the issue, not text
        // nodes under it, and a re-review reads earlier notes from comments.
        assert!(
            text.contains("as a comment on the issue, opening with \"Review note (\""),
            "{text}"
        );
        assert!(
            text.contains("post it as a comment on the issue that opens with \"Suggestion (\""),
            "{text}"
        );
        assert!(
            text.contains("issue's comments already hold a review note"),
            "{text}"
        );
        assert!(
            text.contains("comment on the issue that opens with \"Re-review note (\""),
            "{text}"
        );
        assert!(
            !text.contains("as a note directly under the issue"),
            "{text}"
        );
        assert!(
            !text.contains("text node directly under the issue"),
            "{text}"
        );
        assert!(!text.contains("text node under the issue"), "{text}");
    }
    let [reviewing_agent, reviewing_cli] = rendered(REVIEWING);
    assert!(
        reviewing_agent.contains("Call add_comment"),
        "{reviewing_agent}"
    );
    assert!(
        reviewing_agent.contains("comments=true"),
        "{reviewing_agent}"
    );
    assert!(
        reviewing_cli.contains("nodespace comment add <issue-id>"),
        "{reviewing_cli}"
    );
    assert!(
        reviewing_cli.contains("nodespace node get <issue-id> --comments"),
        "{reviewing_cli}"
    );
    let reviewing_seed = skill_seeds().iter().find(|s| s.title == REVIEWING).unwrap();
    assert!(
        reviewing_seed.tools.contains(&"add_comment"),
        "Reviewing an Issue must whitelist add_comment"
    );

    for text in rendered(ADDRESSING) {
        assert!(text.contains("before any fix"), "{text}");
        assert!(
            text.contains("do not review the issue again yourself"),
            "{text}"
        );
        assert!(text.contains("`in_review`"), "{text}");
        // Re-review notes and suggestions live in the issue's comments.
        assert!(
            text.contains("post a re-review note as a comment on the issue, opening with \"Re-review note (\""),
            "{text}"
        );
        assert!(
            text.contains("Comments on the issue that open with \"Suggestion (\""),
            "{text}"
        );
        assert!(
            !text.contains("text node directly under the issue"),
            "{text}"
        );
        assert!(
            !text.contains("Text nodes that open with Suggestion"),
            "{text}"
        );
    }
    let [addressing_agent, addressing_cli] = rendered(ADDRESSING);
    assert!(
        addressing_agent.contains("Call add_comment"),
        "{addressing_agent}"
    );
    assert!(
        addressing_agent.contains("comments=true"),
        "{addressing_agent}"
    );
    assert!(
        addressing_cli.contains("nodespace comment add <issue-id>"),
        "{addressing_cli}"
    );
    assert!(
        addressing_cli.contains("nodespace node get <issue-id> --comments"),
        "{addressing_cli}"
    );
    let addressing_seed = skill_seeds()
        .iter()
        .find(|s| s.title == ADDRESSING)
        .unwrap();
    assert!(
        addressing_seed.tools.contains(&"add_comment"),
        "Addressing Review Findings must whitelist add_comment"
    );

    // An item's evidence is a comment on its checkbox in every procedure that
    // writes or reads it, and no step writes it as a node under the item.
    for title in [
        IMPLEMENTING,
        "Shipping a Change",
        ADDRESSING,
        REVIEWING,
        "Completing an Issue",
        "Diagnosing a Bug",
    ] {
        let [agent, cli] = rendered(title);
        for text in [&agent, &cli] {
            assert!(text.contains("as a comment on"), "{title}: {text}");
            for under in [
                "evidence under it",
                "evidence under the item",
                "evidence under each item",
                "evidence under the issue",
                "directly beneath the item",
                "no evidence under it",
                "no run beneath it",
                "left under the item",
                "create_node with node_type \"text\", parent_id the item",
                "--parent <checkbox-id>",
            ] {
                assert!(!text.contains(under), "{title} says {under:?}: {text}");
            }
            assert!(!text.contains("written beneath it"), "{title}: {text}");
            assert!(
                !text.contains("add a section to that issue"),
                "{title}: {text}"
            );
        }
    }
    for title in [
        IMPLEMENTING,
        "Shipping a Change",
        ADDRESSING,
        REVIEWING,
        "Diagnosing a Bug",
    ] {
        let seed = skill_seeds().iter().find(|s| s.title == title).unwrap();
        assert!(
            seed.tools.contains(&"add_comment"),
            "{title} must whitelist add_comment"
        );
        assert!(
            seed.tools.contains(&"get_node"),
            "{title} must whitelist get_node"
        );
    }
    for title in [IMPLEMENTING, "Shipping a Change", ADDRESSING] {
        let [agent, cli] = rendered(title);
        assert!(
            agent.contains("call add_comment with node_id the item's id"),
            "{title}: {agent}"
        );
        assert!(
            cli.contains("nodespace comment add <checkbox-id>"),
            "{title}: {cli}"
        );
    }
    for title in [REVIEWING, ADDRESSING] {
        let [agent, cli] = rendered(title);
        assert!(
            agent.contains("item's evidence is a comment on its checkbox"),
            "{title}: {agent}"
        );
        assert!(
            cli.contains("item's evidence is a comment on its checkbox"),
            "{title}: {cli}"
        );
    }
}

// ---------------------------------------------------------------------------
// The lists a procedure carries as filters
// ---------------------------------------------------------------------------

/// The removed saved queries, as they were defined.
const REMOVED_QUEUES: &str = include_str!("../../../core/tests/fixtures/removed_task_queues.json");

/// One of the lists core no longer seeds, saved as an ordinary query with the
/// title it had, so what it returned can be compared with the search a rule
/// carries in its place.
async fn save_removed_queue(h: &Harness, title: &str) -> String {
    let definitions: Value = serde_json::from_str(REMOVED_QUEUES).unwrap();
    let definition = &definitions[title];
    let target_type = ready_list_type(title).unwrap_or(&definition["target_type"]);
    let template = NodeTemplate {
        id: uuid::Uuid::new_v4().to_string(),
        title: title.to_string(),
        markdown_content: String::new(),
        root_node_type: "query".to_string(),
        root_properties: json!({
            "target_type": target_type,
            "filters": definition["filters"],
            "sorting": definition["sorting"],
            "limit": null,
            "generated_by": "user",
            "view_config": null,
        }),
        child_node_type: None,
        tier: SeedTier::System,
    };
    let id = template.id.clone();
    let nodes = prepare_nodes_from_template(&template).unwrap();
    h.ns.seed_nodes_from_templates(vec![nodes]).await.unwrap();
    id
}

/// The ids a saved query returns, in order, and the ids a search returns.
async fn ids_of_saved(h: &Harness, query: &str) -> Vec<String> {
    let run = h
        .ok("run_query", json!({ "query": query, "limit": 50 }))
        .await;
    ids_of(&run)
}

fn ids_of(result: &Value) -> Vec<String> {
    result["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .map(|node| node["id"].as_str().unwrap().to_string())
        .collect()
}

/// The type a removed list's search runs over now, where it changed: the
/// ready work is issues, with the filters and sort "Ready tasks" had.
fn ready_list_type(title: &str) -> Option<&'static Value> {
    static ISSUE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    (title == "Ready tasks").then(|| ISSUE.get_or_init(|| json!("issue")))
}

/// The `--filters` and `--sorting` arguments of the command a rule gives an
/// agent outside the app.
fn cli_recipe(rule: &str) -> (Value, Value) {
    let text = rule_text(rule, RuleForm::SkillMd).unwrap_or_else(|| panic!("no rule {rule}"));
    let argument = |flag: &str| -> Value {
        let start = text
            .find(flag)
            .unwrap_or_else(|| panic!("{rule} has no {flag}"))
            + flag.len();
        let end = start + text[start..].find('\'').expect("the argument is quoted");
        serde_json::from_str(&text[start..end])
            .unwrap_or_else(|e| panic!("{rule}: {flag} is not JSON: {e}"))
    };
    (argument("--filters '"), argument("--sorting '"))
}

/// The checklist condition of "Ready issues": a checkbox directly under the
/// task or under its Acceptance Criteria heading.
fn has_checklist() -> Value {
    json!({ "type": "checklist", "operator": "exists" })
}

/// The removed "Ready tasks" list with the one change "Ready issues" makes
/// to it: its checklist condition, which read only the checkboxes directly
/// under a task, reads its Acceptance Criteria heading too.
fn ready_definition(removed: &Value) -> Value {
    let mut definition = removed["Ready tasks"].clone();
    let filters = definition["filters"].as_array_mut().expect("filters");
    let direct = filters
        .iter_mut()
        .find(|filter| filter["path"] == json!(["has_child"]))
        .expect("the removed list reads the checkboxes under a task");
    *direct = has_checklist();
    definition
}

/// The seeded "Ready issues" queue is the removed "Ready tasks" list over
/// `issue`, with its own checklist condition, and the rule for
/// listing ready issues runs the queue in both forms and carries none of its
/// conditions.
#[test]
fn ready_issues_is_the_removed_list_and_the_rule_runs_it() {
    let removed: Value = serde_json::from_str(REMOVED_QUEUES).unwrap();
    let definition = ready_definition(&removed);
    let seeded = core_query_templates()
        .into_iter()
        .find(|template| template.id == READY_ISSUES_QUERY_ID)
        .expect("Ready issues is seeded")
        .root_properties;
    assert_eq!(seeded["target_type"], "issue");
    assert_eq!(seeded["filters"], definition["filters"]);
    assert_eq!(seeded["sorting"], definition["sorting"]);

    for form in [RuleForm::Agent, RuleForm::SkillMd] {
        let text = rule_text("task-implement-list", form).unwrap();
        assert!(text.contains("\"Ready issues\""), "{text}");
        for condition in ["blocked_by", "\"checklist\"", "\"permitted\"", "sorting"] {
            assert!(
                !text.contains(condition),
                "{form:?} carries {condition}: {text}"
            );
        }
    }
    assert!(rule_text("task-implement-list", RuleForm::Agent)
        .unwrap()
        .contains("run_query"));
    assert!(rule_text("task-implement-list", RuleForm::SkillMd)
        .unwrap()
        .contains("nodespace query run \"Ready issues\""));
}

/// Both forms of the rule for taking a question carry the definition the
/// removed "Waiting on you" list had: the same filters and sort, as exact
/// JSON, and read the question with its context in a second step.
#[test]
fn the_question_rule_carries_the_removed_list_as_exact_json() {
    let removed: Value = serde_json::from_str(REMOVED_QUEUES).unwrap();
    let rule = "task-question-take";
    let definition = &removed["Waiting on you"];
    let args = recipe(rule);
    assert_eq!(args["node_type"], definition["target_type"]);
    assert_eq!(args["filters"], definition["filters"]);
    assert_eq!(args["sorting"], definition["sorting"]);
    assert_eq!(args["limit"], 1);

    let (filters, sorting) = cli_recipe(rule);
    assert_eq!(filters, definition["filters"], "(command)");
    assert_eq!(sorting, definition["sorting"], "(command)");
    let command = rule_text(rule, RuleForm::SkillMd).unwrap();
    assert!(
        command.contains("nodespace query --type task "),
        "{command}"
    );
    assert!(command.contains("--limit 1"), "{command}");

    // A question is read with its context in a second step.
    assert!(rule_text(rule, RuleForm::Agent)
        .unwrap()
        .contains("get_node_context"));
    assert!(rule_text(rule, RuleForm::SkillMd)
        .unwrap()
        .contains("nodespace node get"));
}

/// On a seeded fixture "Ready issues" returns the issues the removed "Ready
/// tasks" filters return, in the same order: a blocked issue, one the rules
/// would refuse and a plain task are left out.
#[tokio::test]
async fn ready_issues_returns_what_the_removed_list_returned() {
    let h = start().await;
    let saved = save_removed_queue(&h, "Ready tasks").await;
    // An issue is started only in a software project.
    let project = h.create("software-project", "Core", json!({})).await;
    let ready = |name: &'static str, props: Value| {
        let h = &h;
        let project = project.clone();
        async move {
            let id = h.create("issue", name, props).await;
            h.child(&id, "checkbox", "- [ ] It works").await;
            h.link(&project, "tasks", &id).await;
            id
        }
    };

    // Ready, in priority order and then by age.
    let low = ready("low", json!({ "priority": "low" })).await;
    let first_high = ready("first high", json!({ "priority": "high" })).await;
    let highest = ready("highest", json!({ "priority": "highest" })).await;
    let second_high = ready("second high", json!({ "priority": "high" })).await;
    // Ready: its only blocker is finished.
    let finished = ready("finished blocker", json!({ "priority": "low" })).await;
    let freed = ready("freed", json!({ "priority": "low" })).await;
    h.link(&finished, "blocks", &freed).await;
    h.set(&finished, json!({ "status": "cancelled" })).await;

    // Not ready: a blocker that is unfinished.
    let blocker = ready("blocker", json!({ "priority": "low" })).await;
    let blocked = ready("blocked", json!({ "priority": "highest" })).await;
    h.link(&blocker, "blocks", &blocked).await;
    // Not ready: the rules would refuse the start, because the issue links a
    // spec that is only a draft.
    let refused = h
        .create(
            "issue",
            "refused by a rule",
            json!({ "priority": "highest" }),
        )
        .await;
    h.child(&refused, "checkbox", "- [ ] It works").await;
    let refusing_spec = h.create("spec", "Not approved", json!({})).await;
    h.link(&refusing_spec, "issues", &refused).await;
    // Not ready: started, and with no checklist.
    let started = ready("started", json!({ "priority": "highest" })).await;
    h.set(&started, json!({ "status": "in_progress" })).await;
    let bare_task = h.create("issue", "no checklist", json!({})).await;
    h.child(&bare_task, "text", "Notes").await;
    h.link(&project, "tasks", &bare_task).await;
    // Not listed: a plain task, however ready.
    let plain_task = h
        .create("task", "plain task", json!({ "priority": "highest" }))
        .await;
    h.child(&plain_task, "checkbox", "- [ ] It works").await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let by_search = ids_of(&h.ready_issues(50).await);
    let by_query = ids_of_saved(&h, &saved).await;
    assert_eq!(by_search, by_query, "the queue and the removed list differ");

    // Most urgent first, and within one priority the oldest first. A task
    // that blocks another is itself ready, and one whose blocker was
    // cancelled is ready; the cancelled blocker is not.
    let expected: Vec<String> = [&highest, &first_high, &second_high, &low, &freed, &blocker]
        .iter()
        .map(|id| uri(id))
        .collect();
    assert_eq!(by_search, expected);
    for left_out in [
        &finished,
        &blocked,
        &refused,
        &started,
        &bare_task,
        &plain_task,
    ] {
        assert!(!by_search.contains(&uri(left_out)), "{left_out} is listed");
    }
}

/// "Ready issues" lists an open issue whose checklist sits under its
/// Acceptance Criteria heading, at any level and in any case, as it lists one
/// whose checklist sits directly under it. A checkbox under any other heading
/// is not a checklist, and a blocked issue stays off the list.
#[tokio::test]
async fn ready_issues_reads_the_acceptance_criteria_heading() {
    let h = start().await;
    // An issue is started only once it is in a software project, so each one
    // here is in one and only its checklist decides whether it is listed.
    let repository = h.create("software-project", "Apollo", json!({})).await;
    let under_heading = |name: &'static str, node_type: &'static str, heading: &'static str| {
        let h = &h;
        let repository = repository.clone();
        async move {
            let id = h.create(node_type, name, json!({})).await;
            h.link(&repository, "tasks", &id).await;
            let header = h.child(&id, "header", heading).await;
            h.child(&header, "checkbox", "- [ ] It works").await;
            id
        }
    };

    let criteria = under_heading("criteria", "issue", "## Acceptance Criteria").await;
    let short = under_heading("short", "issue", "#### ac").await;
    let elsewhere = under_heading("elsewhere", "issue", "## Notes").await;
    let draft = under_heading("draft", "issue", "## Acceptance Criteria Draft").await;
    let direct = h.create("issue", "direct", json!({})).await;
    h.link(&repository, "tasks", &direct).await;
    h.child(&direct, "checkbox", "- [ ] It works").await;
    let blocked = under_heading("blocked", "issue", "## Acceptance Criteria").await;
    h.link(&direct, "blocks", &blocked).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let by_search = ids_of(&h.ready_issues(50).await);
    for listed in [&criteria, &short, &direct] {
        assert!(by_search.contains(&uri(listed)), "{listed} is not listed");
    }
    for left_out in [&elsewhere, &draft, &blocked] {
        assert!(!by_search.contains(&uri(left_out)), "{left_out} is listed");
    }
}

/// The same for "Waiting on you": the open questions assigned to the user
/// that block another task, most urgent first, and the second step reads the
/// task a question blocks.
#[tokio::test]
async fn the_waiting_search_returns_what_the_removed_list_returned() {
    let h = start().await;
    let saved = save_removed_queue(&h, "Waiting on you").await;
    let me = h.ns.get_local_person().await.unwrap().unwrap().id;
    let teammate = h
        .create(
            "person",
            "",
            json!({ "first_name": "Sam", "last_name": "Other" }),
        )
        .await;
    let work = h.create("task", "The work", json!({})).await;

    let question = |name: &'static str, props: Value, owner: String| {
        let h = &h;
        let work = work.clone();
        async move {
            let id = h.create("task", name, props).await;
            h.link(&owner, "tasks", &id).await;
            h.link(&id, "blocks", &work).await;
            id
        }
    };
    let later = question("later", json!({ "priority": "low" }), me.clone()).await;
    let urgent = question("urgent", json!({ "priority": "highest" }), me.clone()).await;
    // Not mine, finished, and not a question at all.
    let theirs = question("theirs", json!({}), teammate.clone()).await;
    let answered = question("answered", json!({}), me.clone()).await;
    h.set(&answered, json!({ "status": "done" })).await;
    let plain = h.create("task", "my own work", json!({})).await;
    h.link(&me, "tasks", &plain).await;

    let by_search = ids_of(&h.waiting_questions(50).await);
    let by_query = ids_of_saved(&h, &saved).await;
    assert_eq!(
        by_search, by_query,
        "the search and the removed list differ"
    );
    assert_eq!(by_search, [uri(&urgent), uri(&later)]);
    for left_out in [&theirs, &answered, &plain] {
        assert!(!by_search.contains(&uri(left_out)), "{left_out} is listed");
    }

    // The second step: the question read with its context brings back the
    // task it blocks.
    let read = h
        .with_context_paths(&h.waiting_questions(1).await, json!([["blocks"]]))
        .await;
    assert_eq!(read["items"][0]["id"], uri(&urgent), "{read}");
    assert!(
        reached(&read["items"][0]["paths"])
            .iter()
            .any(|(path, ids)| path == "blocks" && ids.contains(&uri(&work))),
        "{read}"
    );
}

/// Seeded skills whose text names a tool their `tools` list does not hold,
/// as they shipped before this check: each is a pair of skill title and tool.
/// A skill is not added here; one that is fixed is taken off.
/// Some entries are negative mentions (a prohibition such as "do NOT use
/// update_node"), not calls.
const NAMED_WITHOUT_BEING_LISTED: &[(&str, &str)] = &[
    ("Node Creation", "create_schema"),
    ("Node Creation", "update_schema"),
    ("Schema Creation", "create_node"),
    ("Schema Creation", "delete_node"),
    ("Play Authoring", "update_node"),
    ("Answering a Question", "update_node"),
    ("Authoring a Skill", "update_task_status"),
];

/// Each tool a seeded skill's text names is in its `tools` list, so a recipe
/// a skill carries cannot name a tool the skill is not allowed to call.
#[test]
fn a_skill_names_only_tools_in_its_list() {
    use nodespace_agent::local_agent::tools::Tool;
    use nodespace_core::ops::skill_ops::names_identifier;

    let mut lacking = Vec::new();
    let mut still_lacking = Vec::new();
    for seed in skill_seeds() {
        let body = seed.template().markdown_content;
        for tool in Tool::ALL {
            if names_identifier(&body, tool.name()) && !seed.tools.contains(&tool.name()) {
                if NAMED_WITHOUT_BEING_LISTED.contains(&(seed.title, tool.name())) {
                    still_lacking.push((seed.title, tool.name()));
                } else {
                    lacking.push(format!("{} / {}", seed.title, tool.name()));
                }
            }
        }
    }
    assert!(
        lacking.is_empty(),
        "these skills name a tool in their text that their `tools` list lacks: {lacking:#?}"
    );
    for pair in NAMED_WITHOUT_BEING_LISTED {
        assert!(
            still_lacking.contains(pair),
            "{pair:?} no longer lacks the tool: take it off the list above"
        );
    }
    // Each skill that runs a list lists the tool it calls: Implementing an
    // Issue runs the "Ready issues" queue, Answering a Question a search.
    for (title, tool) in [(IMPLEMENTING, "run_query"), (ANSWERING, "search_nodes")] {
        let seed = skill_seeds()
            .iter()
            .find(|seed| seed.title == title)
            .unwrap();
        assert!(seed.tools.contains(&tool), "{title}");
        assert!(seed.template().markdown_content.contains(tool), "{title}");
    }
}

/// Authoring a Skill says how to restore a built-in skill to its shipped
/// version for each of its readers: what the reset discards and that the user
/// confirms it first. The local agent has no terminal and a desktop chat's
/// NodeSpace tool runs only the graph commands, so neither runs the reset:
/// each is told to give the user the command.
#[test]
fn authoring_a_skill_says_how_to_restore_a_built_in_skill() {
    let seed = skill_seeds()
        .iter()
        .find(|seed| seed.title == "Authoring a Skill")
        .unwrap();
    let command = "`nodespace skill reset \"<skill name>\" --all`";
    for (form, text) in [
        ("agent", seed.template().markdown_content),
        ("external", seed.external_body()),
    ] {
        let step = text
            .split("\n\n")
            .find(|paragraph| paragraph.starts_with("RESTORE A BUILT-IN SKILL"))
            .unwrap_or_else(|| panic!("{form}: no reset step: {text}"));
        assert!(step.contains(command), "{form}: {step}");
        assert!(step.contains("discards every edit"), "{form}: {step}");
        assert!(step.contains("cannot be undone"), "{form}: {step}");
    }

    // The local agent hands the command over; the reset itself asks.
    let agent = rule_text("skill-authoring-reset", RuleForm::Agent).unwrap();
    assert!(agent.contains("give the user the command"), "{agent}");
    assert!(agent.contains("asks them to confirm"), "{agent}");

    // An outside agent skips the prompt with `--yes` only after the user's
    // yes, and hands the command over where it cannot run it.
    let external = rule_text("skill-authoring-reset", RuleForm::SkillMd).unwrap();
    assert!(
        external.contains("run it with `--yes` only once they say to"),
        "{external}"
    );
    assert!(external.contains("desktop chat"), "{external}");
    assert!(
        external.contains("give the user the command to run in a terminal"),
        "{external}"
    );
}

/// Setting Up Agents and Repositories installs software and writes other programs'
/// configuration, so in what each audience reads the rule to ask first comes
/// before the first step, and every step an agent outside the app runs that
/// installs, configures or writes waits for the user's yes.
#[test]
fn setting_up_asks_before_every_install_or_configuration() {
    let seed = skill_seeds()
        .iter()
        .find(|seed| seed.title == SETTING_UP)
        .unwrap();
    for (form, text, rule_form) in [
        ("agent", seed.template().markdown_content, RuleForm::Agent),
        ("external", seed.external_body(), RuleForm::SkillMd),
    ] {
        let ask = rule_text("setup-ask-first", rule_form).unwrap();
        let rule = text
            .find(ask)
            .unwrap_or_else(|| panic!("{form}: no ask-first rule"));
        let first_step = text.find("STEP 1,").expect("a first step");
        assert!(
            rule < first_step,
            "{form}: the ask-first rule follows a step"
        );
    }

    // What each audience runs itself that installs, configures or writes:
    // the outside agent's commands, and the local agent's write tools (the
    // machine commands it only hands to the user). In each step a yes comes
    // before every one of them.
    let external_writes: &[&str] = &[
        "skill install",
        "mcp install",
        "database use",
        "node update",
        "node create",
    ];
    let agent_writes: &[&str] = &["update_node", "create_node"];
    for (form, text, writes) in [
        ("external", seed.external_body(), external_writes),
        ("agent", seed.template().markdown_content, agent_writes),
    ] {
        let steps: Vec<&str> = text
            .split("\n\n")
            .filter(|paragraph| paragraph.starts_with("STEP "))
            .collect();
        assert_eq!(steps.len(), 5, "{form}: {text}");
        for step in steps {
            let first_yes = ["says yes", "say yes"]
                .iter()
                .filter_map(|phrase| step.find(phrase))
                .min();
            for write in writes {
                for (at, _) in step.match_indices(write) {
                    assert!(
                        first_yes.is_some_and(|yes| yes < at),
                        "{form}: `{write}` runs before the user says yes: {step}"
                    );
                }
            }
        }
    }

    // A repository link stores only an absolute URL, so both forms write the
    // remote in its HTTPS form: the form a clone over SSH prints is refused.
    for form in [RuleForm::Agent, RuleForm::SkillMd] {
        assert!(
            rule_text("setup-link-find", form)
                .unwrap()
                .contains("become `https://github.com/org/repo`"),
            "{form:?}"
        );
    }
    let link =
        |url: &str| nodespace_types::LinkValue::from_json(&json!({"title": "repo", "url": url}));
    assert!(link("https://github.com/org/repo").is_ok());
    assert!(link("git@github.com:org/repo.git").is_err());
}

/// Setting Up Project Standards drafts from the repository's guide and
/// documents, offers any shared workspace standards, updates existing project
/// standards in place, waits for the user's approval before any write, and
/// names no NodeSpace project, repository or development tool.
#[test]
fn setting_up_project_standards_guards_approval_reuse_update_and_neutrality() {
    let seed = skill_seeds()
        .iter()
        .find(|seed| seed.title == SETTING_UP_STANDARDS)
        .unwrap();
    assert!(
        seed.attached_to.is_empty(),
        "nothing is attached in advance"
    );
    assert!(
        seed.offered_for.is_empty(),
        "project standards setup is not offered by type mark"
    );

    let agent_body = seed.template().markdown_content;
    let external_body = seed.external_body();

    for (form, text, rule_form) in [
        ("agent", agent_body.as_str(), RuleForm::Agent),
        ("external", external_body.as_str(), RuleForm::SkillMd),
    ] {
        let ask = rule_text("standards-ask-first", rule_form).unwrap();
        let rule = text
            .find(ask)
            .unwrap_or_else(|| panic!("{form}: missing standards-ask-first rule"));
        let first_step = text.find("STEP 1,").expect("a first step");
        assert!(
            rule < first_step,
            "{form}: the approval-before-write rule must appear before STEP 1"
        );
        for phrase in [
            "own guide",
            "shared standards skill",
            "instead of adding a second set",
            "do not attach project standards to a node type",
        ] {
            assert!(
                text.to_lowercase().contains(&phrase.to_lowercase()),
                "{form}: missing required rule {phrase:?}"
            );
        }
    }

    let agent_writes: &[&str] = &["create_node", "update_node", "create_relationship"];
    let external_writes: &[&str] = &[
        "node create",
        "node update",
        "node edit",
        "relationship create",
    ];
    for (form, text, writes) in [
        ("agent", agent_body.as_str(), agent_writes),
        ("external", external_body.as_str(), external_writes),
    ] {
        let steps: Vec<&str> = text
            .split("\n\n")
            .filter(|paragraph| paragraph.starts_with("STEP "))
            .collect();
        assert_eq!(steps.len(), 7, "{form}: {text}");
        for step in steps {
            let first_yes = step.find("says yes");
            for write in writes {
                for (at, _) in step.match_indices(write) {
                    assert!(
                        first_yes.is_some_and(|yes| yes < at),
                        "{form}: `{write}` appears before the user says yes: {step}"
                    );
                }
            }
        }
    }

    // Shipped text names no NodeSpace project, repository or development tool.
    // Built from fragments where a literal would trip the sync-boundary checker.
    let forbidden_substrings = [
        "nodespace core",
        concat!("nodespace ", "sync"),
        "nodespace cloud",
        "nodespace website",
        "nodespace-core",
        concat!("nodespace-", "sync"),
        "nodespace-cloud",
        "nodespace-website",
        "claude.md",
        "agents.md",
        "github",
        "gitlab",
        "vitest",
        "playwright",
        "svelte",
        "typescript",
        "cargo",
        "claude",
        "codex",
        "linear",
        "jira",
    ];
    let forbidden_tokens = ["git", "bun", "rust", "npm", "pnpm", "yarn"];
    for (surface, text) in [
        ("title", seed.title),
        ("use_for", seed.use_for),
        ("not_for", seed.not_for.unwrap_or("")),
        ("agent", agent_body.as_str()),
        ("external", external_body.as_str()),
    ] {
        let lower = text.to_lowercase();
        for needle in forbidden_substrings {
            assert!(
                !lower.contains(needle),
                "{surface} names forbidden term {needle:?}"
            );
        }
        for token in lower.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
            assert!(
                !forbidden_tokens.contains(&token),
                "{surface} names forbidden tool token {token:?}"
            );
        }
    }
}

/// Following Setting Up Project Standards through the tools discovers an
/// existing shared standards skill, creates and attaches an approved project
/// standards skill (plus the approved shared skill), updates an existing
/// project standards skill in place without duplicating it, and returns the
/// approved standards when an issue of that project is read with its context.
#[tokio::test]
async fn setting_up_project_standards_can_be_followed_through_the_tools() {
    let h = start().await;

    // Every tool declared in the skill's whitelist must be offered on the
    // local model's tool surface (not withheld as a system-only tool).
    let seed = skill_seeds()
        .iter()
        .find(|seed| seed.title == SETTING_UP_STANDARDS)
        .unwrap();
    let offered: Vec<String> = h
        .executor
        .available_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|def| def.name)
        .collect();
    for tool in seed.tools {
        assert!(
            offered.iter().any(|name| name == tool),
            "{SETTING_UP_STANDARDS} whitelists `{tool}`, which is withheld from the model-facing tool surface ({offered:?})"
        );
    }

    let other_project = h
        .create(
            "software-project",
            "Billing Service",
            json!({"status": "active"}),
        )
        .await;
    let shared_standards = h
        .create(
            "skill",
            "Shared engineering standards",
            json!({
                "use_for": "Shared engineering rules handed over with every software project.",
                "role": "procedure",
                "tool_whitelist": [],
            }),
        )
        .await;
    h.child(
        &shared_standards,
        "text",
        "Every change carries a test covering the behaviour it changes.",
    )
    .await;
    h.link(&shared_standards, SKILL_ATTACHED_TO, &other_project)
        .await;

    let unattached_standards = h
        .create(
            "skill",
            "Company security standards",
            json!({
                "use_for": "Shared security standards for every software project.",
                "role": "procedure",
                "tool_whitelist": [],
            }),
        )
        .await;

    let target_project = h
        .create(
            "software-project",
            "Search API",
            json!({"status": "active"}),
        )
        .await;
    let issue = h
        .create("issue", "Add rate limiting", json!({"priority": "medium"}))
        .await;
    h.link(&target_project, "tasks", &issue).await;

    // Step 1: find the software projects in the workspace.
    let projects = h
        .ok("search_nodes", json!({"node_type": "software-project"}))
        .await;
    let project_ids: Vec<String> = projects["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n["id"].as_str().map(bare))
        .collect();
    assert!(project_ids.contains(&target_project), "{projects}");
    assert!(project_ids.contains(&other_project), "{projects}");

    // Step 2: target project has no attached skills yet; other project reveals
    // the shared standards skill to offer for attaching.
    let target_ctx = h.context(&target_project).await;
    assert!(skill_names(&target_ctx).is_empty(), "{target_ctx}");

    let other_ctx = h.context(&other_project).await;
    let offered_ids: Vec<String> = other_ctx["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["id"].as_str().map(bare))
        .collect();
    assert_eq!(offered_ids, vec![shared_standards.clone()]);

    let found_skills = h
        .ok(
            "search_nodes",
            json!({"node_type": "skill", "query": "standards"}),
        )
        .await;
    let found_skill_ids: Vec<String> = found_skills["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n["id"].as_str().map(bare))
        .collect();
    assert!(
        found_skill_ids.contains(&unattached_standards),
        "unattached shared standards skill not found by search_nodes: {found_skills}"
    );

    // Step 6 (after user approval): attach the shared standards skill and
    // create + attach the project's own standards skill.
    h.ok(
        "create_relationship",
        json!({
            "from_id": shared_standards,
            "relationship_type": SKILL_ATTACHED_TO,
            "to_id": target_project,
        }),
    )
    .await;
    let created = h
        .ok(
            "create_node",
            json!({
                "node_type": "skill",
                "content": "Search API standards",
                "field_values": {
                    "use_for": "The standards of the Search API project, handed over with the project.",
                    "role": "procedure",
                    "tool_whitelist": [],
                },
            }),
        )
        .await;
    let project_standards = bare(created["id"].as_str().unwrap());
    let rule_line = bare(
        h.ok(
            "create_node",
            json!({
                "node_type": "text",
                "parent_id": project_standards,
                "content": "Run the API contract suite before opening a review.",
            }),
        )
        .await["id"]
            .as_str()
            .unwrap(),
    );
    h.ok(
        "create_relationship",
        json!({
            "from_id": project_standards,
            "relationship_type": SKILL_ATTACHED_TO,
            "to_id": target_project,
        }),
    )
    .await;

    // Step 7: find an issue of the project and confirm get_node_context returns
    // both approved standards skills.
    let project_issues = h
        .ok(
            "get_related_nodes",
            json!({
                "id": target_project,
                "relationship_type": "tasks",
                "direction": "out",
            }),
        )
        .await;
    let found_issue = bare(project_issues["nodes"][0]["id"].as_str().unwrap());
    assert_eq!(found_issue, issue);

    let ctx = h.context(&issue).await;
    let names = skill_names(&ctx);
    assert!(
        names.contains(&"Shared engineering standards"),
        "shared standards missing from issue context: {names:?}"
    );
    assert!(
        names.contains(&"Search API standards"),
        "project standards missing from issue context: {names:?}"
    );

    // Updating existing standards changes the existing skill in place rather
    // than adding a second set.
    let existing = h.context(&target_project).await;
    assert_eq!(skill_names(&existing).len(), 2);
    let inspected = h
        .ok(
            "get_node_context",
            json!({"id": project_standards, "format": "json"}),
        )
        .await;
    assert!(inspected.to_string().contains(&rule_line), "{inspected}");

    h.ok(
        "update_node",
        json!({
            "id": rule_line,
            "content": "Run the API contract suite and load test before opening a review.",
        }),
    )
    .await;

    let after_update = h.context(&target_project).await;
    assert_eq!(
        skill_names(&after_update).len(),
        2,
        "updating standards must not add a second set"
    );

    let updated_ctx = h.context(&issue).await;
    let project_skill = updated_ctx["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"].as_str() == Some("Search API standards"))
        .expect("project standards still returned on issue context");
    assert!(
        project_skill.to_string().contains("load test"),
        "updated standards guidance must reach the issue context: {project_skill}"
    );
}
