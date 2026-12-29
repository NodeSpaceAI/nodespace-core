//! What the seeded spec and decision rules do, against a running
//! engine (ADR-092 §6).
//!
//! Nothing here installs a rule: these drive the Plays every database is
//! seeded with. Every rule is a `reject`, and a reject rule whose condition
//! resolves to nothing is indistinguishable from a working one until the
//! write it should veto is attempted. So each rule is exercised both ways:
//! the write it must refuse, and the write beside it that it must let
//! through. A refusal is matched on the rule's own message, so a write
//! refused by a different rule does not pass for the one under test.

use anyhow::Result;
use nodespace_core::db::SqliteStore;
use nodespace_core::models::{Node, NodeUpdate};
use nodespace_core::playbook::core_plays::{
    CORE_PLAY_IDS, ISSUE_CRITERIA_PLAY_ID, SPEC_APPROVAL_PLAY_ID, SUPERSEDED_LOCK_PLAY_ID,
    TASK_BLOCKERS_PLAY_ID, TASK_NEEDS_INPUT_PLAY_ID, TASK_SPEC_PLAY_ID,
};
use nodespace_core::schema::handle_create_schema;
use nodespace_core::services::{
    CreateNodeParams, InsertPositionOwned, NewNodeLink, NewRelationship, NodeService,
    NodeServiceError,
};
use nodespace_core::PlaybookEngine;
use nodespace_test_builders::TaskProps;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::watch;

// A fragment of each rule's message, enough to tell the rules apart.
const SPEC_NEEDS_CRITERIA: &str = "cannot be approved until it has success criteria";
const TASK_SPEC_NOT_APPROVED: &str = "none of its specs is approved";
const TASK_IS_BLOCKED: &str = "blocked by a task that is not finished";
const ISSUE_HAS_UNCHECKED_ITEM: &str = "its checklist has an unchecked item";
const ISSUE_NEEDS_CRITERIA: &str = "cannot be marked done without acceptance criteria";
const IS_LOCKED: &str = "is locked as the record of what was agreed";
const ISSUE_NEEDS_PROJECT: &str = "not linked to a software project";
const ISSUE_NEEDS_PULL_REQUEST: &str = "has no pull request recorded";
const CANNOT_BE_REINSTATED: &str = "cannot be reinstated";

/// Retry `attempt` every 25ms until it returns `Ok`, or panic after 5s with
/// the last `Err`. The engine learns of changes from the event bus
/// asynchronously, so a test waits for the effect it expects instead of
/// sleeping a fixed time.
pub(crate) async fn eventually<T, E, F, Fut>(what: &str, mut attempt: F) -> T
where
    E: std::fmt::Debug,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let last = match attempt().await {
            Ok(value) => return value,
            Err(e) => e,
        };
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}; last result: {last:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub(crate) struct Harness {
    pub(crate) service: Arc<NodeService>,
    _tmp: TempDir,
    shutdown: watch::Sender<bool>,
    engine: tokio::task::JoinHandle<Result<()>>,
}

impl Harness {
    /// Open a fresh database and start the engine, so the seeded invariant
    /// rules are live on the write path.
    pub(crate) async fn start() -> Result<Self> {
        let tmp = TempDir::new()?;
        let mut store = Arc::new(SqliteStore::new(tmp.path().join("test.db")).await?);
        let service = Arc::new(NodeService::new(&mut store).await?);

        let (shutdown, rx) = watch::channel(false);
        let engine = Arc::new(PlaybookEngine::new(Arc::clone(&service)));
        service.set_playbook_lifecycle(engine.lifecycle().clone());
        let engine = tokio::spawn(async move { engine.start(rx).await });

        let harness = Self {
            service,
            _tmp: tmp,
            shutdown,
            engine,
        };
        harness.wait_until_rules_are_live().await?;
        Ok(harness)
    }

    /// Wait for the engine to have loaded the seeded rules, by attempting a
    /// write one of them refuses. A probe that gets through (the engine is not
    /// ready yet) is deleted again.
    async fn wait_until_rules_are_live(&self) -> Result<()> {
        eventually("the seeded rules to be live", || async {
            let spec = self
                .try_create("spec", "Readiness probe", json!({}))
                .await
                .map_err(|e| e.to_string())?;
            let result = self.set(&spec, json!({ "spec_status": "approved" })).await;
            let live = rejected(&result, SPEC_NEEDS_CRITERIA);
            if let Ok(Some(node)) = self.service.get_node(&spec).await {
                let _ = self.service.delete_node(&spec, node.version).await;
            }
            if live {
                Ok(())
            } else {
                Err(format!("the probe approval was not refused: {result:?}"))
            }
        })
        .await;
        Ok(())
    }

    pub(crate) async fn stop(self) {
        let _ = self.shutdown.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.engine).await;
    }

    pub(crate) async fn try_create(
        &self,
        node_type: &str,
        content: &str,
        properties: Value,
    ) -> Result<String, NodeServiceError> {
        self.service
            .create_node(Node::new(
                node_type.to_string(),
                content.to_string(),
                properties,
            ))
            .await
    }

    pub(crate) async fn create(&self, node_type: &str, properties: Value) -> Result<String> {
        Ok(self
            .try_create(node_type, &format!("A {node_type}"), properties)
            .await?)
    }

    /// An open task as a user creates it: no spec, no checklist.
    pub(crate) async fn task(&self) -> Result<String> {
        self.create("task", json!({ "status": "open" })).await
    }

    /// An open issue with no spec, no project and no checklist.
    pub(crate) async fn issue(&self) -> Result<String> {
        self.create("issue", json!({ "status": "open" })).await
    }

    /// A child of `parent`, placed directly under it.
    pub(crate) async fn child(
        &self,
        parent: &str,
        node_type: &str,
        content: &str,
    ) -> Result<String> {
        let id = self.try_create(node_type, content, json!({})).await?;
        self.link(parent, "has_child", &id).await?;
        Ok(id)
    }

    pub(crate) async fn link(&self, source: &str, name: &str, target: &str) -> Result<()> {
        self.service
            .create_relationship(source, name, target, json!({}))
            .await?;
        Ok(())
    }

    /// Apply `properties` to `id` with the version just read.
    pub(crate) async fn set(&self, id: &str, properties: Value) -> Result<Node, NodeServiceError> {
        let node = self.service.get_node(id).await?.expect("node exists");
        self.service
            .update_node(
                id,
                node.version,
                NodeUpdate::default().with_properties(properties),
            )
            .await
    }

    pub(crate) async fn set_status(
        &self,
        id: &str,
        status: &str,
    ) -> Result<Node, NodeServiceError> {
        self.set(id, json!({ "status": status })).await
    }

    /// Archive `id`, which takes it out of every rule's reads (ADR-087).
    pub(crate) async fn archive(&self, id: &str) -> Result<()> {
        let node = self.service.get_node(id).await?.expect("node exists");
        self.service
            .update_node(
                id,
                node.version,
                NodeUpdate::new().with_lifecycle_status("archived".to_string()),
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn set_content(&self, id: &str, content: &str) -> Result<()> {
        let node = self.service.get_node(id).await?.expect("node exists");
        self.service
            .update_node(
                id,
                node.version,
                NodeUpdate::default().with_content(content.to_string()),
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn field(
        &self,
        id: &str,
        node_type: &str,
        field: &str,
    ) -> Result<Option<Value>> {
        let node = self.service.get_node(id).await?.expect("node exists");
        Ok(node
            .properties
            .get(node_type)
            .and_then(|bucket| bucket.get(field))
            .filter(|v| !v.is_null())
            .cloned())
    }

    /// A spec with one criterion, approved.
    pub(crate) async fn approved_spec(&self) -> Result<String> {
        let spec = self.create("spec", json!({})).await?;
        self.child(&spec, "checkbox", "- [ ] It works").await?;
        self.set(&spec, json!({ "spec_status": "approved" }))
            .await?;
        Ok(spec)
    }

    /// An open issue that can start and go to review: in a software project,
    /// with its pull request recorded.
    pub(crate) async fn startable_issue(&self) -> Result<String> {
        let issue = self
            .create(
                "issue",
                json!({
                    "status": "open",
                    "pull_request": { "title": "PR 7", "url": "https://example.com/pull/7" }
                }),
            )
            .await?;
        let project = self.create("software-project", json!({})).await?;
        self.link(&project, "tasks", &issue).await?;
        Ok(issue)
    }

    /// An approved spec and a startable issue linked to it: the starting
    /// point each issue test narrows from. The issue has no checklist yet.
    pub(crate) async fn traced_task(&self) -> Result<Lineage> {
        let spec = self.approved_spec().await?;
        let task = self.startable_issue().await?;
        self.link(&spec, "issues", &task).await?;
        Ok(Lineage { spec, task })
    }
}

pub(crate) struct Lineage {
    pub(crate) spec: String,
    pub(crate) task: String,
}

/// Whether `result` is a refusal by the rule whose message holds `fragment`.
fn rejected<T: std::fmt::Debug>(result: &Result<T, NodeServiceError>, fragment: &str) -> bool {
    matches!(
        result,
        Err(NodeServiceError::PlayRuleRejected { message, .. }) if message.contains(fragment)
    )
}

#[track_caller]
fn assert_rejected<T: std::fmt::Debug>(
    result: Result<T, NodeServiceError>,
    fragment: &str,
    why: &str,
) {
    assert!(
        rejected(&result, fragment),
        "{why}: expected a refusal saying '{fragment}', got {result:?}"
    );
}

// ---------------------------------------------------------------------------
// Seeding
// ---------------------------------------------------------------------------

/// Every database is seeded with the model rules, under their fixed ids,
/// switched on.
#[tokio::test]
async fn the_model_plays_are_seeded_with_fixed_ids_and_enabled() -> Result<()> {
    let h = Harness::start().await?;
    for id in [
        SPEC_APPROVAL_PLAY_ID,
        TASK_BLOCKERS_PLAY_ID,
        ISSUE_CRITERIA_PLAY_ID,
        SUPERSEDED_LOCK_PLAY_ID,
        TASK_SPEC_PLAY_ID,
        TASK_NEEDS_INPUT_PLAY_ID,
    ] {
        assert!(CORE_PLAY_IDS.contains(&id));
        let play = h
            .service
            .get_node(id)
            .await?
            .unwrap_or_else(|| panic!("play {id} is seeded"));
        assert_eq!(play.node_type, "play");
        assert_eq!(play.properties["play"]["enabled"], json!(true), "{id}");
        assert!(
            play.properties["play"]["rules"]
                .as_array()
                .is_some_and(|rules| !rules.is_empty()),
            "{id} carries its rules"
        );
    }
    h.stop().await;
    Ok(())
}

/// A user's edit to a seeded Play survives a restart (ADR-072): reopening
/// the database reconciles the seed table and leaves an edited Play alone.
#[tokio::test]
async fn a_users_edit_to_a_seeded_play_survives_a_restart() -> Result<()> {
    let tmp = TempDir::new()?;
    let db_path = tmp.path().join("test.db");

    {
        let mut store = Arc::new(SqliteStore::new(db_path.clone()).await?);
        let service = Arc::new(NodeService::new(&mut store).await?);
        // Switch one rule off, and reword another's description.
        for (id, patch) in [
            (ISSUE_CRITERIA_PLAY_ID, json!({ "enabled": false })),
            (
                TASK_BLOCKERS_PLAY_ID,
                json!({ "description": "Our team's wording." }),
            ),
        ] {
            let play = service.get_node(id).await?.expect("seeded");
            service
                .update_node(
                    id,
                    play.version,
                    NodeUpdate::default().with_properties(patch),
                )
                .await?;
        }
    }

    let mut store = Arc::new(SqliteStore::new(db_path).await?);
    let service = Arc::new(NodeService::new(&mut store).await?);
    let criteria = service
        .get_node(ISSUE_CRITERIA_PLAY_ID)
        .await?
        .expect("still there");
    assert_eq!(criteria.properties["play"]["enabled"], json!(false));
    let blockers = service
        .get_node(TASK_BLOCKERS_PLAY_ID)
        .await?
        .expect("still there");
    assert_eq!(
        blockers.properties["play"]["description"],
        json!("Our team's wording.")
    );
    // An untouched Play is still as shipped, and none is duplicated.
    let spec_play = service
        .get_node(TASK_SPEC_PLAY_ID)
        .await?
        .expect("still there");
    assert_eq!(spec_play.properties["play"]["enabled"], json!(true));
    let mut ids: Vec<String> = service
        .query_nodes_by_type("play", true)
        .await?
        .into_iter()
        .map(|play| play.id)
        .collect();
    ids.sort();
    let mut expected: Vec<String> = CORE_PLAY_IDS.iter().map(|id| id.to_string()).collect();
    expected.sort();
    assert_eq!(ids, expected);
    Ok(())
}

/// A rule the user switched off no longer refuses anything.
#[tokio::test]
async fn a_play_switched_off_stops_rejecting() -> Result<()> {
    let h = Harness::start().await?;
    let task = h.issue().await?;
    h.child(&task, "checkbox", "- [ ] Not met yet").await?;
    assert_rejected(
        h.set_status(&task, "done").await,
        ISSUE_HAS_UNCHECKED_ITEM,
        "the rule is on",
    );

    h.set(ISSUE_CRITERIA_PLAY_ID, json!({ "enabled": false }))
        .await?;
    eventually("the switched-off rule to stop rejecting", || async {
        h.set_status(&task, "done").await
    })
    .await;
    h.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Spec approval
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_spec_with_no_checkbox_child_cannot_be_approved() -> Result<()> {
    let h = Harness::start().await?;

    // No children at all.
    let bare = h.create("spec", json!({})).await?;
    assert_rejected(
        h.set(&bare, json!({ "spec_status": "approved" })).await,
        SPEC_NEEDS_CRITERIA,
        "a spec with no children",
    );

    // Children, but no checkbox among them. A text node that merely starts
    // with the checkbox prefix is not a checkbox, and a checkbox nested
    // deeper is ordinary content: only direct children count.
    let notes_only = h.create("spec", json!({})).await?;
    let note = h
        .child(&notes_only, "text", "- [ ] text, not a checkbox")
        .await?;
    h.child(&note, "checkbox", "- [x] nested one level down")
        .await?;
    assert_rejected(
        h.set(&notes_only, json!({ "spec_status": "approved" }))
            .await,
        SPEC_NEEDS_CRITERIA,
        "a spec whose only checkbox is nested deeper",
    );

    // One criterion directly under the spec, met or not: it can be approved.
    let ready = h.create("spec", json!({})).await?;
    h.child(&ready, "text", "Background").await?;
    h.child(&ready, "checkbox", "- [ ] It works").await?;
    h.set(&ready, json!({ "spec_status": "approved" })).await?;
    assert_eq!(
        h.field(&ready, "spec", "spec_status").await?,
        Some(json!("approved"))
    );

    // The rule is about approval only: a criterion-less spec can still be
    // edited and superseded.
    h.set(&bare, json!({ "objective": "Still a draft" }))
        .await?;
    h.set(&bare, json!({ "spec_status": "superseded" })).await?;
    h.stop().await;
    Ok(())
}

/// A reject rule must fail closed on data shape. `bulk_create` applies no
/// schema defaults, so an imported spec can carry no `spec_status` at all,
/// which is a draft. An unguarded read of it would fail the condition and
/// let the approval through.
#[tokio::test]
async fn a_spec_with_no_status_does_not_count_as_approved() -> Result<()> {
    let h = Harness::start().await?;
    let spec = h
        .service
        .bulk_create(vec![Node::new(
            "spec".to_string(),
            "Imported spec".to_string(),
            json!({ "objective": "Imported without a status" }),
        )])
        .await?
        .remove(0);
    let issue = h.startable_issue().await?;
    h.link(&spec, "issues", &issue).await?;

    assert_rejected(
        h.set_status(&issue, "in_progress").await,
        TASK_SPEC_NOT_APPROVED,
        "a spec with no spec_status is not approved",
    );
    h.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// An issue under a spec
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_fully_traced_issue_moves_through_every_status() -> Result<()> {
    let h = Harness::start().await?;
    let l = h.traced_task().await?;
    assert_eq!(
        h.field(&l.spec, "spec", "spec_status").await?,
        Some(json!("approved"))
    );
    h.child(&l.task, "checkbox", "- [x] It works").await?;
    for status in ["in_progress", "in_review", "done"] {
        h.set_status(&l.task, status).await?;
    }
    h.stop().await;
    Ok(())
}

/// A type that extends `task` is held to the task rules. A subtype can fail
/// by its status change never reaching the task-scoped rule. The checklist
/// rule reads issues, so a task subtype is not held to it, while a type that
/// extends `issue` is.
#[tokio::test]
async fn a_task_subtype_is_held_to_the_task_rules() -> Result<()> {
    let h = Harness::start().await?;
    for (name, extends) in [("Ticket", "task"), ("Bug", "issue")] {
        handle_create_schema(
            &h.service,
            json!({
                "name": name,
                "extends": extends,
                "fields": [{ "name": "estimate", "type": "number" }]
            }),
        )
        .await
        .map_err(|e| anyhow::anyhow!("{name} schema: {e}"))?;
    }
    // The engine learns of a new subtype from the schema's event: wait until
    // a ticket's status change is held to the task rules.
    let blocker = h.task().await?;
    let blocked = h.create("ticket", json!({ "status": "open" })).await?;
    h.link(&blocker, "blocks", &blocked).await?;
    eventually("the engine to know the ticket subtype", || async {
        let result = h.set_status(&blocked, "in_progress").await;
        if rejected(&result, TASK_IS_BLOCKED) {
            return Ok(());
        }
        if result.is_ok() {
            let _ = h.set_status(&blocked, "open").await;
        }
        Err(format!("{result:?}"))
    })
    .await;

    let ticket = h.create("ticket", json!({ "status": "open" })).await?;
    h.child(&ticket, "checkbox", "- [ ] Not met yet").await?;
    h.set_status(&ticket, "done").await?;

    let bug = h.create("bug", json!({ "status": "open" })).await?;
    h.child(&bug, "checkbox", "- [ ] Not met yet").await?;
    eventually("the engine to know the bug subtype", || async {
        let result = h.set_status(&bug, "done").await;
        if rejected(&result, ISSUE_HAS_UNCHECKED_ITEM) {
            return Ok(());
        }
        if result.is_ok() {
            let _ = h.set_status(&bug, "open").await;
        }
        Err(format!("{result:?}"))
    })
    .await;
    h.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Task blockers
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_blocked_task_cannot_start_or_be_put_in_review() -> Result<()> {
    let h = Harness::start().await?;
    let blocker = h.task().await?;
    let blocked = h.task().await?;
    h.link(&blocker, "blocks", &blocked).await?;

    for status in ["in_progress", "in_review"] {
        assert_rejected(
            h.set_status(&blocked, status).await,
            TASK_IS_BLOCKED,
            &format!("moving a blocked task to {status}"),
        );
    }
    // A blocker that has only been started still blocks.
    h.set_status(&blocker, "in_progress").await?;
    assert_rejected(
        h.set_status(&blocked, "in_progress").await,
        TASK_IS_BLOCKED,
        "a blocker in progress is not finished",
    );

    // Finishing the blocker is what lets the blocked task move.
    h.set_status(&blocker, "done").await?;
    h.set_status(&blocked, "in_progress").await?;
    h.set_status(&blocked, "in_review").await?;
    h.stop().await;
    Ok(())
}

#[tokio::test]
async fn a_cancelled_blocker_no_longer_blocks() -> Result<()> {
    let h = Harness::start().await?;
    let finished = h.task().await?;
    let abandoned = h.task().await?;
    let blocked = h.task().await?;
    h.link(&finished, "blocks", &blocked).await?;
    h.link(&abandoned, "blocks", &blocked).await?;
    h.set_status(&finished, "done").await?;

    // One blocker is done, the other still open.
    assert_rejected(
        h.set_status(&blocked, "in_review").await,
        TASK_IS_BLOCKED,
        "one of two blockers is still open",
    );
    h.set_status(&abandoned, "cancelled").await?;
    h.set_status(&blocked, "in_review").await?;
    h.stop().await;
    Ok(())
}

/// The rule guards starting only: a blocked task may wait in `open`, and may
/// be abandoned.
#[tokio::test]
async fn a_blocked_task_can_be_cancelled() -> Result<()> {
    let h = Harness::start().await?;
    let blocker = h.task().await?;
    let blocked = h.task().await?;
    h.link(&blocker, "blocks", &blocked).await?;
    h.set_status(&blocked, "cancelled").await?;
    h.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Task spec (ADR-097)
// ---------------------------------------------------------------------------

/// An issue that links no spec is ordinary work: it starts with nothing
/// set on it (ADR-097 §6).
#[tokio::test]
async fn an_issue_with_no_spec_starts_with_nothing_set() -> Result<()> {
    let h = Harness::start().await?;
    let task = h.startable_issue().await?;
    h.set_status(&task, "in_progress").await?;
    h.stop().await;
    Ok(())
}

/// A linked spec that is still a draft holds the issue. The refusal says
/// what to do next, cancelling is still allowed, and the issue starts once
/// the spec is approved.
#[tokio::test]
async fn an_issue_with_a_draft_spec_cannot_start() -> Result<()> {
    let h = Harness::start().await?;
    let task = h.startable_issue().await?;
    let spec = h.create("spec", json!({})).await?;
    h.link(&spec, "issues", &task).await?;
    let refused = h.set_status(&task, "in_progress").await;
    let Err(NodeServiceError::PlayRuleRejected { message, .. }) = refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert!(message.contains(TASK_SPEC_NOT_APPROVED), "{message}");
    assert!(message.contains("Writing a Spec"), "{message}");
    assert!(message.contains("nodespace "), "{message}");
    assert!(message.contains("do not retry"), "{message}");
    assert!(message.contains("ask the user to approve"), "{message}");

    let abandoned = h.startable_issue().await?;
    h.link(&spec, "issues", &abandoned).await?;
    h.set_status(&abandoned, "cancelled").await?;

    h.child(&spec, "checkbox", "- [ ] It works").await?;
    h.set(&spec, json!({ "spec_status": "approved" })).await?;
    h.set_status(&task, "in_progress").await?;
    h.stop().await;
    Ok(())
}

/// An issue that links several specs starts when any one of them is approved
/// (ADR-097 §2), and not while all of them are drafts.
#[tokio::test]
async fn an_issue_with_several_specs_starts_when_one_is_approved() -> Result<()> {
    let h = Harness::start().await?;
    let task = h.startable_issue().await?;
    let first = h.create("spec", json!({})).await?;
    let second = h.create("spec", json!({})).await?;
    h.link(&first, "issues", &task).await?;
    h.link(&second, "issues", &task).await?;
    assert_rejected(
        h.set_status(&task, "in_progress").await,
        TASK_SPEC_NOT_APPROVED,
        "both specs are drafts",
    );

    h.child(&second, "checkbox", "- [ ] It works").await?;
    h.set(&second, json!({ "spec_status": "approved" })).await?;
    h.set_status(&task, "in_progress").await?;
    h.stop().await;
    Ok(())
}

/// The rule is the user's: switched off, or edited to say nothing, it no
/// longer refuses anything (ADR-072).
#[tokio::test]
async fn the_spec_play_switched_off_or_emptied_stops_rejecting() -> Result<()> {
    let h = Harness::start().await?;
    let task = h.startable_issue().await?;
    let spec = h.create("spec", json!({})).await?;
    h.link(&spec, "issues", &task).await?;
    assert_rejected(
        h.set_status(&task, "in_progress").await,
        TASK_SPEC_NOT_APPROVED,
        "the rule is on",
    );

    h.set(TASK_SPEC_PLAY_ID, json!({ "enabled": false }))
        .await?;
    eventually("the switched-off rule to stop rejecting", || async {
        h.set_status(&task, "in_progress").await
    })
    .await;
    h.set_status(&task, "open").await?;

    // Switched back on, the rule rejects again. Waiting for that makes the
    // emptying below observable: the write only succeeds once the engine has
    // dropped the rules.
    h.set(TASK_SPEC_PLAY_ID, json!({ "enabled": true })).await?;
    eventually("the switched-on rule to reject again", || async {
        let result = h.set_status(&task, "in_progress").await;
        if rejected(&result, TASK_SPEC_NOT_APPROVED) {
            return Ok(());
        }
        if result.is_ok() {
            let _ = h.set_status(&task, "open").await;
        }
        Err(format!("{result:?}"))
    })
    .await;

    h.set(TASK_SPEC_PLAY_ID, json!({ "rules": [] })).await?;
    eventually("the emptied rule to stop rejecting", || async {
        h.set_status(&task, "in_progress").await
    })
    .await;
    h.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Issue criteria
// ---------------------------------------------------------------------------

/// A plain task is a to-do, and the criteria rule reads issues only: it moves
/// through every status, and it can be marked done with an unchecked checkbox
/// directly under it or under its Acceptance Criteria heading. A plain task
/// cannot be linked to a spec at all
/// (`a_plain_task_cannot_be_linked_to_a_spec_or_a_decision`), so the rule for
/// an issue under a spec with no checklist never reaches one either.
#[tokio::test]
async fn a_plain_task_is_done_whatever_its_checkboxes_say() -> Result<()> {
    let h = Harness::start().await?;
    let task = h.task().await?;
    for status in ["in_progress", "in_review", "done", "cancelled", "open"] {
        h.set_status(&task, status).await?;
    }

    h.child(&task, "checkbox", "- [ ] Buy milk").await?;
    h.set_status(&task, "done").await?;

    let under_heading = h.task().await?;
    let heading = h
        .child(&under_heading, "header", "## Acceptance Criteria")
        .await?;
    h.child(&heading, "checkbox", "- [ ] Not met yet").await?;
    h.set_status(&under_heading, "done").await?;
    h.stop().await;
    Ok(())
}

/// An issue with one unchecked checkbox child cannot move to `done`; the
/// checklist guards finishing only, and checking the item lets it close.
#[tokio::test]
async fn an_issue_is_held_at_done_until_its_checklist_is_complete() -> Result<()> {
    let h = Harness::start().await?;
    let issue = h.issue().await?;
    let item = h.child(&issue, "checkbox", "- [ ] It works").await?;
    assert_rejected(
        h.set_status(&issue, "done").await,
        ISSUE_HAS_UNCHECKED_ITEM,
        "an issue with an unchecked item",
    );
    for status in ["cancelled", "open"] {
        h.set_status(&issue, status).await?;
    }

    // Checking the item is what lets it close: the rule reads the
    // checkbox's derived `checked`, which follows its content.
    h.set_content(&item, "- [x] It works").await?;
    h.set_status(&issue, "done").await?;
    h.stop().await;
    Ok(())
}

/// Only direct checkbox children are criteria. A note that starts with the
/// checkbox prefix is not one, and a checkbox nested deeper is ordinary
/// content.
#[tokio::test]
async fn only_direct_checkbox_children_are_criteria() -> Result<()> {
    let h = Harness::start().await?;
    let task = h.issue().await?;
    let note = h.child(&task, "text", "- [ ] text, not a checkbox").await?;
    h.child(&note, "checkbox", "- [ ] nested one level down")
        .await?;
    h.set_status(&task, "done").await?;

    // Among several items, one unchecked is enough to hold the task.
    let listed = h.issue().await?;
    h.child(&listed, "checkbox", "- [x] First").await?;
    h.child(&listed, "text", "A note between them").await?;
    h.child(&listed, "checkbox", "- [ ] Second").await?;
    assert_rejected(
        h.set_status(&listed, "done").await,
        ISSUE_HAS_UNCHECKED_ITEM,
        "one unchecked item among several",
    );
    h.stop().await;
    Ok(())
}

/// A criterion can sit under a heading of its own. An unchecked checkbox under
/// `## Acceptance Criteria` holds the issue open, and the refusal names the
/// heading; checking it lets the task close.
#[tokio::test]
async fn an_unchecked_checkbox_under_an_acceptance_criteria_heading_holds_an_issue_open(
) -> Result<()> {
    let h = Harness::start().await?;
    let task = h.issue().await?;
    let heading = h.child(&task, "header", "## Acceptance Criteria").await?;
    let item = h.child(&heading, "checkbox", "- [ ] It works").await?;
    assert_rejected(
        h.set_status(&task, "done").await,
        "`## Acceptance Criteria` heading",
        "an unchecked criterion under the heading",
    );
    assert_rejected(
        h.set_status(&task, "done").await,
        ISSUE_HAS_UNCHECKED_ITEM,
        "an unchecked criterion under the heading",
    );

    h.set_content(&item, "- [x] It works").await?;
    h.set_status(&task, "done").await?;
    h.stop().await;
    Ok(())
}

/// The heading matches at any level and in any letter case, and `AC` matches
/// as well. Text that merely contains the words is another heading.
#[tokio::test]
async fn the_acceptance_criteria_heading_matches_at_any_level_and_case() -> Result<()> {
    let h = Harness::start().await?;
    for heading in [
        "# Acceptance Criteria",
        "#### acceptance criteria",
        "## ACCEPTANCE CRITERIA",
        "### AC",
        "## ac",
        "## Ac ",
    ] {
        let task = h.issue().await?;
        let section = h.child(&task, "header", heading).await?;
        h.child(&section, "checkbox", "- [ ] Open").await?;
        assert_rejected(
            h.set_status(&task, "done").await,
            ISSUE_HAS_UNCHECKED_ITEM,
            heading,
        );
    }
    for heading in [
        "## Notes",
        "## Acceptance Criteria Draft",
        "## Not AC",
        "## ACs",
    ] {
        let task = h.issue().await?;
        let section = h.child(&task, "header", heading).await?;
        h.child(&section, "checkbox", "- [ ] Open").await?;
        h.set_status(&task, "done").await?;
    }
    h.stop().await;
    Ok(())
}

/// The `checklist` query condition reads the checklist the finishing rule
/// reads: for each heading, an issue whose only checkbox (unchecked) sits under
/// it is listed by the condition exactly when the rule holds the issue open,
/// and each case's expected answer is pinned so neither side can drift with
/// the other. An archived checkbox or heading is no part of either. A task
/// with a checkbox directly under it is listed too, and one with none is not.
#[tokio::test]
async fn the_checklist_query_condition_reads_the_heading_the_rule_reads() -> Result<()> {
    use nodespace_core::ops::query_ops::{execute_query_nodes, ExecuteQueryInput};

    let h = Harness::start().await?;
    let mut cases: Vec<(String, String, bool)> = Vec::new();
    for (heading, counts) in [
        ("# Acceptance Criteria", true),
        ("#### acceptance criteria", true),
        ("## ACCEPTANCE CRITERIA", true),
        ("### AC", true),
        ("## ac", true),
        ("## Ac ", true),
        ("##AC", true),
        ("##\tAcceptance Criteria", true),
        ("## AC\u{a0}", true),
        ("##\u{2003}acceptance criteria\u{3000}", true),
        ("## Notes", false),
        ("## Acceptance Criteria Draft", false),
        ("## Not AC", false),
        ("## ACs", false),
        ("Acceptance Criteria", false),
    ] {
        let task = h.issue().await?;
        let section = h.child(&task, "header", heading).await?;
        h.child(&section, "checkbox", "- [ ] Open").await?;
        cases.push((format!("{heading:?}"), task, counts));
    }

    // Archived: a direct checkbox, a checkbox under the heading, and the
    // heading itself.
    let archived_direct = h.issue().await?;
    let item = h.child(&archived_direct, "checkbox", "- [ ] Open").await?;
    h.archive(&item).await?;
    cases.push(("an archived direct checkbox".into(), archived_direct, false));
    let archived_item = h.issue().await?;
    let section = h
        .child(&archived_item, "header", "## Acceptance Criteria")
        .await?;
    let item = h.child(&section, "checkbox", "- [ ] Open").await?;
    h.archive(&item).await?;
    cases.push((
        "an archived checkbox under the heading".into(),
        archived_item,
        false,
    ));
    let archived_heading = h.issue().await?;
    let section = h
        .child(&archived_heading, "header", "## Acceptance Criteria")
        .await?;
    h.child(&section, "checkbox", "- [ ] Open").await?;
    h.archive(&section).await?;
    cases.push(("an archived heading".into(), archived_heading, false));

    let direct = h.issue().await?;
    h.child(&direct, "checkbox", "- [ ] Open").await?;
    let none = h.issue().await?;
    h.child(&none, "text", "Notes").await?;

    let input: ExecuteQueryInput = serde_json::from_value(json!({
        "target_type": "issue",
        "filters": [{ "type": "checklist", "operator": "exists" }],
        "limit": 100
    }))?;
    let listed: Vec<String> = execute_query_nodes(&h.service, input)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .into_iter()
        .map(|node| node.id)
        .collect();
    assert!(listed.contains(&direct), "a direct checkbox is a checklist");
    assert!(!listed.contains(&none), "a text child is not a checklist");

    for (case, task, counts) in cases {
        let held_open = match h.set_status(&task, "done").await {
            Ok(_) => false,
            Err(e) if e.to_string().contains(ISSUE_HAS_UNCHECKED_ITEM) => true,
            Err(e) => panic!("{case}: refused for another reason: {e}"),
        };
        assert_eq!(held_open, counts, "{case}: the rule's answer");
        assert_eq!(listed.contains(&task), counts, "{case}: the query's answer");
    }
    h.stop().await;
    Ok(())
}

/// Both places count together: a met criterion under the heading does not
/// excuse an open one directly under the issue, nor the other way round, and a
/// header that is not the Acceptance Criteria heading holds nothing open.
#[tokio::test]
async fn criteria_directly_under_an_issue_and_under_the_heading_both_count() -> Result<()> {
    let h = Harness::start().await?;
    let task = h.issue().await?;
    let notes = h.child(&task, "header", "## Notes").await?;
    h.child(&notes, "checkbox", "- [ ] Not a criterion").await?;
    let heading = h.child(&task, "header", "## Acceptance Criteria").await?;
    h.child(&heading, "checkbox", "- [x] Met").await?;
    h.child(&heading, "text", "A note under the heading")
        .await?;
    let direct = h.child(&task, "checkbox", "- [ ] Open, directly").await?;
    assert_rejected(
        h.set_status(&task, "done").await,
        ISSUE_HAS_UNCHECKED_ITEM,
        "an open criterion directly under the task",
    );
    h.set_content(&direct, "- [x] Open, directly").await?;
    h.set_status(&task, "done").await?;
    h.stop().await;
    Ok(())
}

/// A task linked to a spec needs a criterion to finish, and one under the
/// heading is one. An empty heading, or a checkbox under another heading, is
/// not.
#[tokio::test]
async fn a_checkbox_under_the_heading_satisfies_the_need_for_criteria() -> Result<()> {
    let h = Harness::start().await?;
    let l = h.traced_task().await?;
    h.set_status(&l.task, "in_progress").await?;
    let empty = h.child(&l.task, "header", "## Acceptance Criteria").await?;
    let other = h.child(&l.task, "header", "## Notes").await?;
    h.child(&other, "checkbox", "- [x] Not a criterion").await?;
    assert_rejected(
        h.set_status(&l.task, "done").await,
        ISSUE_NEEDS_CRITERIA,
        "an empty heading and a checkbox under another heading",
    );
    h.child(&empty, "checkbox", "- [x] It works").await?;
    h.set_status(&l.task, "done").await?;
    h.stop().await;
    Ok(())
}

/// A spec's success criteria are found in the same two places.
#[tokio::test]
async fn a_spec_with_a_checkbox_under_the_heading_can_be_approved() -> Result<()> {
    let h = Harness::start().await?;

    let elsewhere = h.create("spec", json!({})).await?;
    let notes = h.child(&elsewhere, "header", "## Notes").await?;
    h.child(&notes, "checkbox", "- [ ] Not a criterion").await?;
    h.child(&elsewhere, "header", "## Acceptance Criteria")
        .await?;
    assert_rejected(
        h.set(&elsewhere, json!({ "spec_status": "approved" }))
            .await,
        SPEC_NEEDS_CRITERIA,
        "a spec whose only checkbox is under another heading",
    );

    let ready = h.create("spec", json!({})).await?;
    let heading = h.child(&ready, "header", "## Acceptance Criteria").await?;
    h.child(&heading, "checkbox", "- [ ] It works").await?;
    h.set(&ready, json!({ "spec_status": "approved" })).await?;
    assert_eq!(
        h.field(&ready, "spec", "spec_status").await?,
        Some(json!("approved"))
    );
    h.stop().await;
    Ok(())
}

#[tokio::test]
async fn an_issue_under_a_spec_needs_a_checklist_to_finish() -> Result<()> {
    let h = Harness::start().await?;

    let l = h.traced_task().await?;
    h.set_status(&l.task, "in_progress").await?;
    assert_rejected(
        h.set_status(&l.task, "done").await,
        ISSUE_NEEDS_CRITERIA,
        "an issue under a spec with no checklist",
    );
    // A note is not a criterion.
    h.child(&l.task, "text", "Looks fine to me").await?;
    assert_rejected(
        h.set_status(&l.task, "done").await,
        ISSUE_NEEDS_CRITERIA,
        "an issue with a note and no checkbox",
    );
    h.child(&l.task, "checkbox", "- [x] It works").await?;
    h.set_status(&l.task, "done").await?;

    // A task links no spec, so it needs no checklist.
    let plain = h.task().await?;
    h.set_status(&plain, "done").await?;
    h.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Superseded lock
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_superseded_spec_is_locked() -> Result<()> {
    let h = Harness::start().await?;
    let spec = h.approved_spec().await?;

    // An approved spec can still be edited, and can be superseded.
    h.set(&spec, json!({ "objective": "Clarified" })).await?;
    h.set(&spec, json!({ "spec_status": "superseded" })).await?;

    for field in ["objective", "boundaries"] {
        assert_rejected(
            h.set(&spec, json!({ field: "Rewritten afterwards" })).await,
            IS_LOCKED,
            &format!("editing a superseded spec's {field}"),
        );
    }
    for status in ["draft", "approved"] {
        assert_rejected(
            h.set(&spec, json!({ "spec_status": status })).await,
            CANNOT_BE_REINSTATED,
            &format!("moving a superseded spec back to {status}"),
        );
    }
    assert_eq!(
        h.field(&spec, "spec", "objective").await?,
        Some(json!("Clarified")),
        "a refused edit leaves the field as it was"
    );
    h.stop().await;
    Ok(())
}

/// Clearing the status is leaving `superseded` too: a cleared status reads
/// as the default, and the field locks would no longer hold. The flat write
/// path the CLI and the agent use can name `null`, so the lock must refuse
/// it there, for each of the two types.
#[tokio::test]
async fn a_superseded_status_cannot_be_cleared() -> Result<()> {
    let h = Harness::start().await?;
    for (node_type, status_field, editable) in [
        ("spec", "spec_status", Some("objective")),
        ("decision", "decision_status", None),
    ] {
        let node = h.create(node_type, json!({})).await?;
        h.set(&node, json!({ status_field: "superseded" })).await?;

        assert_rejected(
            h.set(&node, json!({ status_field: null })).await,
            CANNOT_BE_REINSTATED,
            &format!("clearing a superseded {node_type}'s status"),
        );
        assert_eq!(
            h.field(&node, node_type, status_field).await?,
            Some(json!("superseded"))
        );
        // The lock still holds afterwards.
        if let Some(field) = editable {
            assert_rejected(
                h.set(&node, json!({ field: "Rewritten afterwards" })).await,
                IS_LOCKED,
                &format!("editing a superseded {node_type} after the refused clear"),
            );
        }

        // A status that was never superseded can be cleared: the rule is
        // about leaving `superseded`, not about the field.
        let draft = h.create(node_type, json!({})).await?;
        h.set(&draft, json!({ status_field: null })).await?;
    }
    h.stop().await;
    Ok(())
}

/// One write that edits a field and supersedes is refused like an edit made
/// afterwards: the lock reads the status as the write leaves it. Superseding
/// is a write of its own.
#[tokio::test]
async fn editing_and_superseding_in_one_write_is_refused() -> Result<()> {
    let h = Harness::start().await?;
    let spec = h.create("spec", json!({})).await?;
    assert_rejected(
        h.set(
            &spec,
            json!({ "objective": "Last word", "spec_status": "superseded" }),
        )
        .await,
        IS_LOCKED,
        "editing and superseding together",
    );
    h.set(&spec, json!({ "objective": "Last word" })).await?;
    h.set(&spec, json!({ "spec_status": "superseded" })).await?;
    h.stop().await;
    Ok(())
}

/// A decision's status is its only field, so its lock is the status rule.
#[tokio::test]
async fn a_superseded_decision_cannot_be_reinstated() -> Result<()> {
    let h = Harness::start().await?;
    let decision = h.create("decision", json!({})).await?;
    assert_eq!(
        h.field(&decision, "decision", "decision_status").await?,
        Some(json!("proposed"))
    );

    // Accepting needs an open linked issue; the other moves are free.
    let issue = h.startable_issue().await?;
    h.link(&issue, "decisions", &decision).await?;
    h.set(&decision, json!({ "decision_status": "accepted" }))
        .await?;
    h.set(&decision, json!({ "decision_status": "proposed" }))
        .await?;
    h.set(&decision, json!({ "decision_status": "superseded" }))
        .await?;

    for status in ["proposed", "accepted"] {
        assert_rejected(
            h.set(&decision, json!({ "decision_status": status })).await,
            CANNOT_BE_REINSTATED,
            &format!("moving a superseded decision back to {status}"),
        );
    }
    h.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Decision status gates
// ---------------------------------------------------------------------------

const CANNOT_BE_ACCEPTED: &str = "cannot be accepted until an issue";
const CANNOT_BE_IN_EFFECT: &str = "cannot be put in effect while an issue";
const CANNOT_BE_CREATED_ACCEPTED: &str = "cannot be created as accepted unless an issue";
const CANNOT_BE_CREATED_IN_EFFECT: &str = "cannot be created as in_effect while an issue";

/// A decision is accepted only while an issue linked to it is open. A spec
/// linking the decision (the other relationship named `decisions`) does not
/// count, and a done or cancelled issue does not either.
#[tokio::test]
async fn a_decision_is_accepted_only_with_an_open_linked_issue() -> Result<()> {
    let h = Harness::start().await?;
    let decision = h.create("decision", json!({})).await?;

    assert_rejected(
        h.set(&decision, json!({ "decision_status": "accepted" }))
            .await,
        CANNOT_BE_ACCEPTED,
        "accepting a decision with nothing linked",
    );

    // A spec linking the decision is a different relationship (`specs`).
    let spec = h.create("spec", json!({})).await?;
    h.link(&spec, "decisions", &decision).await?;
    assert_rejected(
        h.set(&decision, json!({ "decision_status": "accepted" }))
            .await,
        CANNOT_BE_ACCEPTED,
        "accepting a decision that only a spec links",
    );

    let done = h.create("issue", json!({ "status": "cancelled" })).await?;
    h.link(&done, "decisions", &decision).await?;
    assert_rejected(
        h.set(&decision, json!({ "decision_status": "accepted" }))
            .await,
        CANNOT_BE_ACCEPTED,
        "accepting a decision whose only issue is cancelled",
    );

    let open = h.create("issue", json!({})).await?;
    h.link(&open, "decisions", &decision).await?;
    h.set(&decision, json!({ "decision_status": "accepted" }))
        .await?;
    assert_eq!(
        h.field(&decision, "decision", "decision_status").await?,
        Some(json!("accepted"))
    );
    h.stop().await;
    Ok(())
}

/// A decision goes in effect once its linked issues are finished, straight
/// from proposed when it has none, and can go back to accepted.
#[tokio::test]
async fn a_decision_goes_in_effect_only_when_its_linked_work_is_finished() -> Result<()> {
    let h = Harness::start().await?;

    // The standing-rule path: no task, proposed straight to in_effect.
    let rule = h.create("decision", json!({})).await?;
    h.set(&rule, json!({ "decision_status": "in_effect" }))
        .await?;

    let decision = h.create("decision", json!({})).await?;
    let issue = h.create("issue", json!({})).await?;
    h.link(&issue, "decisions", &decision).await?;
    // Linked from a spec as well: only the issue counts.
    let spec = h.create("spec", json!({})).await?;
    h.link(&spec, "decisions", &decision).await?;
    h.set(&decision, json!({ "decision_status": "accepted" }))
        .await?;

    assert_rejected(
        h.set(&decision, json!({ "decision_status": "in_effect" }))
            .await,
        CANNOT_BE_IN_EFFECT,
        "putting a decision in effect while its issue is open",
    );

    h.set_status(&issue, "done").await?;
    h.set(&decision, json!({ "decision_status": "in_effect" }))
        .await?;

    // More work is filed: back to accepted.
    let more = h.create("issue", json!({})).await?;
    h.link(&more, "decisions", &decision).await?;
    h.set(&decision, json!({ "decision_status": "accepted" }))
        .await?;
    h.stop().await;
    Ok(())
}

impl Harness {
    /// Create a decision with `status`, linked in the same create from each
    /// of `issues` through the issue's `decisions` relationship.
    async fn try_create_decision(
        &self,
        status: &str,
        issues: &[&str],
    ) -> Result<String, NodeServiceError> {
        self.service
            .create_node_in_collections(
                Node::new(
                    "decision".to_string(),
                    "A decision".to_string(),
                    json!({ "decision_status": status }),
                ),
                Vec::new(),
                decision_links(issues),
            )
            .await
    }

    /// [`Self::try_create_decision`] placed under `parent` in the same
    /// create: the parented path a create with a parent takes.
    async fn try_create_decision_under(
        &self,
        parent: &str,
        status: &str,
        issues: &[&str],
    ) -> Result<String, NodeServiceError> {
        self.service
            .create_placed_node_in_collections(
                CreateNodeParams {
                    id: None,
                    node_type: "decision".to_string(),
                    content: "A decision".to_string(),
                    parent_id: Some(parent.to_string()),
                    position: InsertPositionOwned::End,
                    properties: json!({ "decision_status": status }),
                    lifecycle_status: None,
                },
                Vec::new(),
                decision_links(issues),
            )
            .await
            .map(|(id, _)| id)
    }

    /// How many decisions exist.
    async fn decision_count(&self) -> Result<usize> {
        Ok(self
            .service
            .query_nodes_by_type("decision", true)
            .await?
            .len())
    }
}

/// Links from each of `issues` to a decision being created, through the
/// issue's `decisions` relationship.
fn decision_links(issues: &[&str]) -> Vec<NewNodeLink> {
    issues
        .iter()
        .map(|issue| NewNodeLink {
            relationship: NewRelationship {
                name: "decisions".to_string(),
                target_id: issue.to_string(),
                edge_data: json!({}),
            },
            new_node_is_target: true,
        })
        .collect()
}

/// A decision created under a parent is held to the same rules, read once
/// its parent edge and links are in place.
#[tokio::test]
async fn a_decision_created_under_a_parent_is_held_to_the_status_rules() -> Result<()> {
    let h = Harness::start().await?;
    let parent = h.create("text", json!({})).await?;
    let open = h.create("issue", json!({ "status": "open" })).await?;

    assert_rejected(
        h.try_create_decision_under(&parent, "accepted", &[]).await,
        CANNOT_BE_CREATED_ACCEPTED,
        "creating an accepted decision under a parent with nothing linked",
    );
    assert_rejected(
        h.try_create_decision_under(&parent, "in_effect", &[&open])
            .await,
        CANNOT_BE_CREATED_IN_EFFECT,
        "creating a decision in effect under a parent with an open issue linked",
    );
    let decision = h
        .try_create_decision_under(&parent, "accepted", &[&open])
        .await?;
    assert_eq!(
        h.field(&decision, "decision", "decision_status").await?,
        Some(json!("accepted"))
    );
    h.stop().await;
    Ok(())
}

/// A decision created already accepted is held to the acceptance rule, which
/// reads the issues the same create links.
#[tokio::test]
async fn a_decision_is_created_accepted_only_with_an_open_linked_issue() -> Result<()> {
    let h = Harness::start().await?;
    let before = h.decision_count().await?;

    assert_rejected(
        h.try_create_decision("accepted", &[]).await,
        CANNOT_BE_CREATED_ACCEPTED,
        "creating an accepted decision with nothing linked",
    );
    let done = h.create("issue", json!({ "status": "done" })).await?;
    assert_rejected(
        h.try_create_decision("accepted", &[&done]).await,
        CANNOT_BE_CREATED_ACCEPTED,
        "creating an accepted decision whose only issue is done",
    );
    assert_eq!(
        h.decision_count().await?,
        before,
        "a refused create leaves nothing behind"
    );

    let open = h.create("issue", json!({ "status": "open" })).await?;
    let decision = h.try_create_decision("accepted", &[&done, &open]).await?;
    assert_eq!(
        h.field(&decision, "decision", "decision_status").await?,
        Some(json!("accepted"))
    );
    h.stop().await;
    Ok(())
}

/// A decision created already in effect is held to the in-effect rule, which
/// reads the issues the same create links. A standing rule with nothing
/// linked is created in effect.
#[tokio::test]
async fn a_decision_is_created_in_effect_only_when_its_linked_work_is_finished() -> Result<()> {
    let h = Harness::start().await?;

    h.try_create_decision("in_effect", &[]).await?;

    let open = h.create("issue", json!({ "status": "open" })).await?;
    let done = h.create("issue", json!({ "status": "done" })).await?;
    assert_rejected(
        h.try_create_decision("in_effect", &[&done, &open]).await,
        CANNOT_BE_CREATED_IN_EFFECT,
        "creating a decision in effect while a linked issue is open",
    );
    h.try_create_decision("in_effect", &[&done]).await?;
    h.stop().await;
    Ok(())
}

/// A decision created proposed is not checked, and moves on through the
/// status rules as before.
#[tokio::test]
async fn a_decision_created_proposed_moves_on_through_the_status_rules() -> Result<()> {
    let h = Harness::start().await?;
    let decision = h.try_create_decision("proposed", &[]).await?;
    assert_rejected(
        h.set(&decision, json!({ "decision_status": "accepted" }))
            .await,
        CANNOT_BE_ACCEPTED,
        "accepting a decision with nothing linked",
    );
    let issue = h.create("issue", json!({ "status": "open" })).await?;
    h.link(&issue, "decisions", &decision).await?;
    h.set(&decision, json!({ "decision_status": "accepted" }))
        .await?;
    h.set_status(&issue, "done").await?;
    h.set(&decision, json!({ "decision_status": "in_effect" }))
        .await?;
    h.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// An issue starts only against a software project
// ---------------------------------------------------------------------------

impl Harness {
    /// A project of `node_type` (`software-project` or `project`) that
    /// `task` belongs to, through the project's `tasks` link.
    async fn project_of(&self, node_type: &str, task: &str) -> Result<String> {
        let project = self.create(node_type, json!({})).await?;
        self.link(&project, "tasks", task).await?;
        Ok(project)
    }
}

/// An issue with no software project, itself or through its parent task, is
/// refused `in_progress`, and the refusal says what to link.
#[tokio::test]
async fn an_issue_with_no_software_project_cannot_start() -> Result<()> {
    let h = Harness::start().await?;

    let bare = h.issue().await?;
    let refused = h.set_status(&bare, "in_progress").await;
    assert_rejected(refused, ISSUE_NEEDS_PROJECT, "an issue with no project");
    let refused = h.set_status(&bare, "in_progress").await;
    assert!(
        refused.as_ref().err().is_some_and(|e| e
            .to_string()
            .contains("Link the issue to a software project")),
        "the refusal says what to link: {refused:?}"
    );

    // A parent that has no project either.
    let parent = h.task().await?;
    let child = h.issue().await?;
    h.link(&parent, "has_child", &child).await?;
    assert_rejected(
        h.set_status(&child, "in_progress").await,
        ISSUE_NEEDS_PROJECT,
        "an issue whose parent has no project",
    );

    // Moves that do not start the work are free.
    h.set_status(&bare, "cancelled").await?;
    h.stop().await;
    Ok(())
}

/// A software project linked to the issue, or to its parent task, lets it
/// start.
#[tokio::test]
async fn an_issue_linked_to_a_software_project_can_start() -> Result<()> {
    let h = Harness::start().await?;

    let own = h.issue().await?;
    h.project_of("software-project", &own).await?;
    h.set_status(&own, "in_progress").await?;

    let parent = h.task().await?;
    h.project_of("software-project", &parent).await?;
    let child = h.issue().await?;
    h.link(&parent, "has_child", &child).await?;
    h.set_status(&child, "in_progress").await?;
    h.stop().await;
    Ok(())
}

/// A plain project has no repository, so it does not satisfy the rule, itself
/// or through the parent.
#[tokio::test]
async fn an_issue_linked_only_to_a_plain_project_cannot_start() -> Result<()> {
    let h = Harness::start().await?;

    let own = h.issue().await?;
    h.project_of("project", &own).await?;
    assert_rejected(
        h.set_status(&own, "in_progress").await,
        ISSUE_NEEDS_PROJECT,
        "an issue linked to a plain project",
    );

    let parent = h.task().await?;
    h.project_of("project", &parent).await?;
    let child = h.issue().await?;
    h.link(&parent, "has_child", &child).await?;
    assert_rejected(
        h.set_status(&child, "in_progress").await,
        ISSUE_NEEDS_PROJECT,
        "an issue whose parent is linked to a plain project",
    );
    h.stop().await;
    Ok(())
}

/// Only the direct parent is read, and a plain task is never checked.
#[tokio::test]
async fn the_project_rule_reads_one_level_and_leaves_plain_tasks_alone() -> Result<()> {
    let h = Harness::start().await?;

    let grandparent = h.task().await?;
    h.project_of("software-project", &grandparent).await?;
    let parent = h.task().await?;
    h.link(&grandparent, "has_child", &parent).await?;
    let child = h.issue().await?;
    h.link(&parent, "has_child", &child).await?;
    assert_rejected(
        h.set_status(&child, "in_progress").await,
        ISSUE_NEEDS_PROJECT,
        "an issue whose project sits two levels up",
    );

    // A plain task with no project starts as before.
    let plain = h.task().await?;
    h.set_status(&plain, "in_progress").await?;
    // An issue under a page, with no project, is refused.
    let page = h.create("text", json!({})).await?;
    let under_page = h.issue().await?;
    h.link(&page, "has_child", &under_page).await?;
    assert_rejected(
        h.set_status(&under_page, "in_progress").await,
        ISSUE_NEEDS_PROJECT,
        "an issue under a node that is not a task",
    );
    h.stop().await;
    Ok(())
}

/// A type that extends `software-project` is a software project for the
/// rule, itself or through the parent task.
#[tokio::test]
async fn a_software_project_subtype_satisfies_the_project_rule() -> Result<()> {
    let h = Harness::start().await?;
    handle_create_schema(
        &h.service,
        json!({ "name": "Repository", "extends": "software-project", "fields": [] }),
    )
    .await
    .map_err(|e| anyhow::anyhow!("repository schema: {e}"))?;

    // The engine learns of a new subtype from the schema's event: wait until
    // a linked issue can start.
    let own = h.issue().await?;
    h.project_of("repository", &own).await?;
    eventually("the engine to know the repository subtype", || async {
        let result = h.set_status(&own, "in_progress").await;
        if result.is_err() {
            let _ = h.set_status(&own, "open").await;
        }
        result.map(|_| ()).map_err(|e| e.to_string())
    })
    .await;

    let parent = h.task().await?;
    h.project_of("repository", &parent).await?;
    let child = h.issue().await?;
    h.link(&parent, "has_child", &child).await?;
    h.set_status(&child, "in_progress").await?;
    h.stop().await;
    Ok(())
}

/// An issue with no project link is refused, and the refusal names the
/// project link and how to fix it; making the link lets the issue start.
#[tokio::test]
async fn an_issue_with_no_project_link_is_refused_and_says_how_to_fix_it() -> Result<()> {
    let h = Harness::start().await?;
    let arrived = h.issue().await?;

    let refused = h.set_status(&arrived, "in_progress").await;
    assert!(
        refused.as_ref().err().is_some_and(|e| {
            let text = e.to_string();
            text.contains(ISSUE_NEEDS_PROJECT)
                && text.contains("Link the issue to a software project")
                && text.contains("`tasks`")
        }),
        "the refusal names the project link and how to make it: {refused:?}"
    );

    h.project_of("software-project", &arrived).await?;
    h.set_status(&arrived, "in_progress").await?;
    h.stop().await;
    Ok(())
}

/// The rule fires on a status change, not on creation: an issue created
/// already `in_progress` with no project is not refused. Moving it out and
/// back is a status change, and is refused.
#[tokio::test]
async fn an_issue_created_in_progress_without_a_project_is_not_refused() -> Result<()> {
    let h = Harness::start().await?;
    let created = h
        .create("issue", json!({ "status": "in_progress" }))
        .await?;
    assert_eq!(
        h.field(&created, "issue", "status").await?,
        Some(json!("in_progress"))
    );

    h.set(&created, pull_request()).await?;
    h.set_status(&created, "in_review").await?;
    assert_rejected(
        h.set_status(&created, "in_progress").await,
        ISSUE_NEEDS_PROJECT,
        "starting it again without a project",
    );
    h.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// An issue goes to review only once its pull request is recorded
// ---------------------------------------------------------------------------

fn pull_request() -> Value {
    json!({ "pull_request": { "title": "PR 7", "url": "https://example.com/pull/7" } })
}

/// An issue with no pull_request is refused `in_review` and
/// `ready_to_merge`, and the refusal says to record the pull request first.
#[tokio::test]
async fn an_issue_without_a_pull_request_cannot_go_to_review_or_merge() -> Result<()> {
    let h = Harness::start().await?;
    let issue = h.issue().await?;
    h.set_status(&issue, "in_progress").await.ok();

    for status in ["in_review", "ready_to_merge"] {
        let refused = h.set_status(&issue, status).await;
        assert_rejected(
            refused,
            ISSUE_NEEDS_PULL_REQUEST,
            &format!("moving an issue with no pull request to {status}"),
        );
    }
    let refused = h.set_status(&issue, "in_review").await;
    assert!(
        refused.as_ref().err().is_some_and(|e| e
            .to_string()
            .contains("Record the pull request on the issue first")),
        "the refusal says to record the pull request first: {refused:?}"
    );

    // Moves that are not into review are free.
    h.set_status(&issue, "cancelled").await?;
    h.stop().await;
    Ok(())
}

/// An issue that records its pull request moves to `in_review` and
/// `ready_to_merge`; clearing the field takes the permission away again.
#[tokio::test]
async fn an_issue_with_a_pull_request_goes_to_review_and_merge() -> Result<()> {
    let h = Harness::start().await?;
    let issue = h.issue().await?;
    h.set(&issue, pull_request()).await?;
    h.set_status(&issue, "in_review").await?;
    h.set_status(&issue, "ready_to_merge").await?;

    let cleared = h.issue().await?;
    h.set(&cleared, pull_request()).await?;
    h.set(&cleared, json!({ "pull_request": null })).await?;
    assert_rejected(
        h.set_status(&cleared, "in_review").await,
        ISSUE_NEEDS_PULL_REQUEST,
        "an issue whose pull request was cleared",
    );
    h.stop().await;
    Ok(())
}

/// A plain task is not checked: the rule is registered against `issue`.
#[tokio::test]
async fn a_plain_task_goes_to_review_without_a_pull_request() -> Result<()> {
    let h = Harness::start().await?;
    let task = h.task().await?;
    h.set_status(&task, "in_review").await?;
    h.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// The rules beside the parent-task roll-up
// ---------------------------------------------------------------------------

async fn wait_for_status(h: &Harness, id: &str, status: &str) -> bool {
    for _ in 0..80 {
        // An issue keeps its status in its own bucket, a plain task in `task`.
        let task = h.field(id, "task", "status").await.ok().flatten();
        let issue = h.field(id, "issue", "status").await.ok().flatten();
        if task.or(issue) == Some(json!(status)) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

/// The roll-up completes a parent by writing its status, and that write is
/// held to the rules like any other. When a rule refuses it the roll-up is
/// declined, not broken: the parent stays as it was, the roll-up Play is not
/// suspended, and it goes on completing the parents it may.
#[tokio::test]
async fn a_roll_up_the_rules_refuse_leaves_the_roll_up_play_running() -> Result<()> {
    use nodespace_core::playbook::core_plays::PARENT_TASK_COMPLETION_PLAY_ID;

    let h = Harness::start().await?;

    // A parent under a spec, with no checklist of its own: the criteria
    // rule refuses to finish it.
    let l = h.traced_task().await?;
    let governed_child = h.task().await?;
    h.link(&l.task, "has_child", &governed_child).await?;
    h.set_status(&governed_child, "done").await?;

    // A plain parent, completed after the refusal: only a Play that is
    // still running rolls it up.
    let plain_parent = h.task().await?;
    let plain_child = h.task().await?;
    h.link(&plain_parent, "has_child", &plain_child).await?;
    h.set_status(&plain_child, "done").await?;
    assert!(
        wait_for_status(&h, &plain_parent, "done").await,
        "the roll-up must still complete a parent no rule refuses"
    );

    assert_eq!(
        h.field(&l.task, "issue", "status").await?,
        Some(json!("open")),
        "the refused parent stays as it was"
    );
    let play = h
        .service
        .get_node(PARENT_TASK_COMPLETION_PLAY_ID)
        .await?
        .expect("seeded");
    assert_eq!(play.properties["play"]["enabled"], json!(true));
    assert!(
        play.properties["play"]
            .get("suspended_reason")
            .is_none_or(|v| v.is_null()),
        "a refused write must not suspend the roll-up: {}",
        play.properties["play"]
    );
    h.stop().await;
    Ok(())
}

/// In a `for_each`, a refusal declines that item alone. A team's own Play
/// starts every issue of a spec when the spec is approved; one of the issues
/// is blocked, so the blocker rule refuses it. The other issues are still
/// started, and the Play keeps running.
#[tokio::test]
async fn a_refused_item_does_not_stop_the_rest_of_a_for_each() -> Result<()> {
    let h = Harness::start().await?;
    let play = h
        .try_create(
            "play",
            "Start a spec's issues when it is approved",
            json!({
                "enabled": true,
                "rules": [{
                    "name": "start-issues-of-an-approved-spec",
                    "description": "Start every issue of a spec once the spec is approved",
                    "class": "reactive",
                    "trigger": {
                        "type": "graph_event",
                        "on": "property_changed",
                        "select": { "target_type": "spec" },
                        "property_key": "spec.spec_status"
                    },
                    "conditions": [{
                        "expr": "node.spec_status == 'approved'",
                        "description": "The spec is approved"
                    }],
                    "actions": [{
                        "action_type": "update_node",
                        "description": "Start the issue",
                        "for_each": "trigger.node.issues",
                        "params": {
                            "node_id": "{item.id}",
                            "properties": { "status": "in_progress" }
                        }
                    }]
                }]
            }),
        )
        .await?;
    // The engine learns of the new Play from its event: approve throwaway
    // specs until one of them gets its issue started.
    eventually("the new Play to be live", || async {
        let spec = h.create("spec", json!({})).await?;
        h.child(&spec, "checkbox", "- [ ] It works").await?;
        let issue = h.startable_issue().await?;
        h.link(&spec, "issues", &issue).await?;
        h.set(&spec, json!({ "spec_status": "approved" })).await?;
        if wait_for_status(&h, &issue, "in_progress").await {
            Ok(())
        } else {
            Err(anyhow::anyhow!("the probe spec's issue was not started"))
        }
    })
    .await;

    let spec = h.create("spec", json!({})).await?;
    h.child(&spec, "checkbox", "- [ ] It works").await?;
    let blocker = h.task().await?;
    let mut issues = Vec::new();
    for _ in 0..3 {
        let issue = h.startable_issue().await?;
        h.link(&spec, "issues", &issue).await?;
        issues.push(issue);
    }
    // The issue in the middle is blocked, so whichever order the items come
    // in, a free issue follows a refused one or the refused one is last.
    let (first, blocked, last) = (&issues[0], &issues[1], &issues[2]);
    h.link(&blocker, "blocks", blocked).await?;
    // The same with the blocked issue first and last in creation order.
    let edge_spec = h.create("spec", json!({})).await?;
    h.child(&edge_spec, "checkbox", "- [ ] It works").await?;
    let mut edge_issues = Vec::new();
    for _ in 0..3 {
        let issue = h.startable_issue().await?;
        h.link(&edge_spec, "issues", &issue).await?;
        edge_issues.push(issue);
    }
    h.link(&blocker, "blocks", &edge_issues[0]).await?;
    h.link(&blocker, "blocks", &edge_issues[2]).await?;

    h.set(&spec, json!({ "spec_status": "approved" })).await?;
    for free in [first, last] {
        assert!(
            wait_for_status(&h, free, "in_progress").await,
            "an issue the rules allow must be started although another was refused"
        );
    }
    h.set(&edge_spec, json!({ "spec_status": "approved" }))
        .await?;
    assert!(
        wait_for_status(&h, &edge_issues[1], "in_progress").await,
        "the issue between two refused ones must be started"
    );

    for refused in [blocked, &edge_issues[0], &edge_issues[2]] {
        assert_eq!(
            h.field(refused, "issue", "status").await?,
            Some(json!("open")),
            "a blocked issue stays as it was"
        );
    }
    let stored = h.service.get_node(&play).await?.expect("the play");
    assert!(
        stored.properties["play"]
            .get("suspended_reason")
            .is_none_or(|v| v.is_null()),
        "a refused item must not suspend the Play: {}",
        stored.properties["play"]
    );
    h.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// The model's links and when work began
// ---------------------------------------------------------------------------

/// An issue reaches its decisions, and a decision the one it replaces, through
/// declared relationships that read from both ends.
#[tokio::test]
async fn decisions_link_to_specs_issues_and_each_other() -> Result<()> {
    let h = Harness::start().await?;
    let spec = h.create("spec", json!({})).await?;
    let issue = h.issue().await?;
    let old = h.create("decision", json!({})).await?;
    let new = h.create("decision", json!({})).await?;
    h.link(&spec, "decisions", &new).await?;
    h.link(&issue, "decisions", &new).await?;
    h.link(&new, "supersedes", &old).await?;

    let reached = |from: &str, name: &str| {
        let service = Arc::clone(&h.service);
        let from = from.to_string();
        let name = name.to_string();
        async move {
            let output = nodespace_core::ops::rel_ops::get_related_nodes(
                &service,
                nodespace_core::ops::rel_ops::GetRelatedInput {
                    node_id: from,
                    relationship_name: name,
                    direction: "out".to_string(),
                },
            )
            .await
            .expect("the relationship resolves");
            output
                .related_nodes
                .iter()
                .filter_map(|n| n["id"].as_str().map(str::to_string))
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(reached(&new, "specs").await, std::slice::from_ref(&spec));
    assert_eq!(reached(&new, "issues").await, std::slice::from_ref(&issue));
    assert_eq!(
        reached(&old, "superseded_by").await,
        std::slice::from_ref(&new)
    );
    assert_eq!(reached(&issue, "decisions").await, [new]);
    h.stop().await;
    Ok(())
}

/// A spec's work is an issue and a decision is carried out by an issue: a
/// plain task is refused at both links, and the refusal says why.
#[tokio::test]
async fn a_plain_task_cannot_be_linked_to_a_spec_or_a_decision() -> Result<()> {
    let h = Harness::start().await?;
    let spec = h.create("spec", json!({})).await?;
    let decision = h.create("decision", json!({})).await?;
    let task = h.task().await?;
    let issue = h.issue().await?;

    let refused = h
        .service
        .create_relationship(&spec, "issues", &task, json!({}))
        .await
        .expect_err("a spec's work is an issue");
    let message = refused.to_string();
    assert!(message.contains("A spec's work is an issue"), "{message}");

    // The task has no `decisions` or `spec` link to write from its own side.
    for (from, name, to) in [(&task, "decisions", &decision), (&task, "spec", &spec)] {
        let refused = h
            .service
            .create_relationship(from, name, to, json!({}))
            .await
            .expect_err("a plain task declares neither link");
        let message = refused.to_string();
        assert!(
            message.contains(&format!("'{name}' not defined in schema 'task'")),
            "{message}"
        );
    }

    // The same links from an issue are accepted.
    h.service
        .create_relationship(&spec, "issues", &issue, json!({}))
        .await?;
    h.service
        .create_relationship(&issue, "decisions", &decision, json!({}))
        .await?;
    h.stop().await;
    Ok(())
}

/// `started_at` is stamped on the first move to `in_progress` or
/// `in_review`, and only then.
#[tokio::test]
async fn started_at_is_stamped_on_the_first_start() -> Result<()> {
    let h = Harness::start().await?;
    let today = chrono::Local::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string();
    let started = |id: &str| {
        let id = id.to_string();
        let h = &h;
        async move { h.field(&id, "task", "started_at").await }
    };

    // An open task has not started.
    let task = h.task().await?;
    assert_eq!(started(&task).await?, None);
    h.set_status(&task, "in_progress").await?;
    assert_eq!(started(&task).await?, Some(json!(today)));

    // A task put straight into review was started too.
    let reviewed = h.task().await?;
    h.set_status(&reviewed, "in_review").await?;
    assert_eq!(started(&reviewed).await?, Some(json!(today)));

    // Finishing or cancelling a task that never started stamps nothing.
    for status in ["done", "cancelled"] {
        let skipped = h.task().await?;
        h.set_status(&skipped, status).await?;
        assert_eq!(started(&skipped).await?, None, "{status}");
    }

    // Only the first start is recorded: a date already there is kept through
    // a later start, and a write that names its own date keeps that one.
    let restarted = h
        .create(
            "task",
            json!({
                "status": "open",
                "started_at": "2026-01-02"
            }),
        )
        .await?;
    h.set_status(&restarted, "in_progress").await?;
    h.set_status(&restarted, "open").await?;
    h.set_status(&restarted, "in_review").await?;
    assert_eq!(started(&restarted).await?, Some(json!("2026-01-02")));

    let explicit = h.task().await?;
    h.set(
        &explicit,
        json!({ "status": "in_progress", "started_at": "2026-02-03" }),
    )
    .await?;
    assert_eq!(started(&explicit).await?, Some(json!("2026-02-03")));

    // A task created already started is stamped as it is created, on the
    // single-node path and on the batch and hierarchy ones.
    // Creation is not a move: the status rules, the spec rule among them,
    // guard a change of status, so a task can be created already started
    // with no spec. The gate's dry run is meant to refuse it a repository
    // write all the same.
    let born_started = h.create("task", json!({ "status": "in_progress" })).await?;
    assert_eq!(started(&born_started).await?, Some(json!(today)));

    let batch = h
        .service
        .bulk_create(vec![Node::new(
            "task".to_string(),
            "Batch".to_string(),
            json!({ "task": { "status": "in_review" } }),
        )])
        .await?
        .remove(0);
    assert_eq!(started(&batch).await?, Some(json!(today)));

    let row = |id: &str, status: &str| {
        (
            id.to_string(),
            "task".to_string(),
            "Imported".to_string(),
            None,
            1.0,
            json!({ "status": status }),
        )
    };
    let (imported, trusted, unstarted) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    h.service
        .bulk_create_hierarchy(vec![row(&imported, "in_progress"), row(&unstarted, "open")])
        .await?;
    h.service
        .bulk_create_hierarchy_trusted(vec![row(&trusted, "in_review")])
        .await?;
    assert_eq!(started(&imported).await?, Some(json!(today)));
    assert_eq!(started(&trusted).await?, Some(json!(today)));
    assert_eq!(started(&unstarted).await?, None);
    h.stop().await;
    Ok(())
}

/// A change applied from another device keeps the dates its sender sent:
/// a write with `skip_date_stamps` stamps neither `started_at` nor
/// `completed_at`, on an update or a create. That flag alone decides it: a
/// write that skips every other rule (the author links among them, as core's
/// seeding does) and an ordinary write still stamp.
#[tokio::test]
async fn a_replicated_write_keeps_the_dates_it_was_sent_with() -> Result<()> {
    let h = Harness::start().await?;
    let today = chrono::Local::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string();
    let applying =
        h.service
            .with_client("apply")
            .with_write_context(nodespace_core::db::WriteContext {
                skip_date_stamps: true,
                ..Default::default()
            });
    let apply = |id: &str, properties: Value| {
        let id = id.to_string();
        let applying = &applying;
        async move {
            let node = applying.get_node(&id).await?.expect("node exists");
            applying
                .update_node(
                    &id,
                    node.version,
                    NodeUpdate::default().with_properties(properties),
                )
                .await
        }
    };
    let dates = |id: &str| {
        let id = id.to_string();
        let h = &h;
        async move {
            Ok::<_, anyhow::Error>((
                h.field(&id, "task", "started_at").await?,
                h.field(&id, "task", "completed_at").await?,
            ))
        }
    };

    // The sender's dates arrive with the move and are kept as sent.
    let task = h.task().await?;
    apply(
        &task,
        json!({ "status": "done", "started_at": "2026-01-02", "completed_at": "2026-01-03" }),
    )
    .await?;
    assert_eq!(
        dates(&task).await?,
        (Some(json!("2026-01-02")), Some(json!("2026-01-03")))
    );

    // A move that arrives without dates gets none of this device's.
    let bare = h.task().await?;
    apply(&bare, json!({ "status": "in_progress" })).await?;
    apply(&bare, json!({ "status": "done" })).await?;
    assert_eq!(dates(&bare).await?, (None, None));

    // A task created already done by a replicated write is not stamped.
    let created = applying
        .create_node_with_parent(CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "Arrived done".to_string(),
            parent_id: None,
            position: InsertPositionOwned::End,
            properties: json!({ "status": "done" }),
            lifecycle_status: None,
        })
        .await?;
    assert_eq!(dates(&created).await?, (None, None));

    // An ordinary write on this device still stamps.
    let local = h.task().await?;
    h.set_status(&local, "done").await?;
    assert_eq!(dates(&local).await?, (None, Some(json!(today))));

    // So does a write that skips every other rule but keeps the date stamps.
    let unsigned = h
        .service
        .with_write_context(nodespace_core::db::WriteContext {
            skip_playbook_triggers: true,
            skip_invariant_rules: true,
            skip_author_links: true,
            skip_date_stamps: false,
            keep_given_times: false,
        });
    let seeded_like = h.task().await?;
    let node = unsigned.get_node(&seeded_like).await?.expect("node exists");
    unsigned
        .update_node(
            &seeded_like,
            node.version,
            NodeUpdate::default().with_properties(json!({ "status": "in_progress" })),
        )
        .await?;
    assert_eq!(dates(&seeded_like).await?, (Some(json!(today)), None));
    h.stop().await;
    Ok(())
}

/// `completed_at` is stamped on the first move to `done`, and only then, on
/// every write path that stamps `started_at`.
#[tokio::test]
async fn completed_at_is_stamped_on_the_first_finish() -> Result<()> {
    let h = Harness::start().await?;
    let today = chrono::Local::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string();
    let completed = |id: &str| {
        let id = id.to_string();
        let h = &h;
        async move { h.field(&id, "task", "completed_at").await }
    };

    // Through the update path: open, started, then done.
    let task = h.task().await?;
    for status in ["in_progress", "in_review", "cancelled", "open"] {
        h.set_status(&task, status).await?;
        assert_eq!(completed(&task).await?, None, "{status}");
    }
    h.set_status(&task, "done").await?;
    assert_eq!(completed(&task).await?, Some(json!(today)));

    // A task finished straight from open is stamped too.
    let straight = h.task().await?;
    h.set_status(&straight, "done").await?;
    assert_eq!(completed(&straight).await?, Some(json!(today)));

    // Only the first finish is recorded: a date already there is kept
    // through a reopen and a later finish, and a write that names its own
    // date keeps that one. A reopen leaves the date as it is.
    let refinished = h
        .create(
            "task",
            json!({ "status": "open", "completed_at": "2026-01-02" }),
        )
        .await?;
    h.set_status(&refinished, "done").await?;
    h.set_status(&refinished, "in_progress").await?;
    assert_eq!(completed(&refinished).await?, Some(json!("2026-01-02")));
    h.set_status(&refinished, "done").await?;
    assert_eq!(completed(&refinished).await?, Some(json!("2026-01-02")));

    let explicit = h.task().await?;
    h.set(
        &explicit,
        json!({ "status": "done", "completed_at": "2026-02-03" }),
    )
    .await?;
    assert_eq!(completed(&explicit).await?, Some(json!("2026-02-03")));

    // A task created already done is stamped as it is created, on the
    // single-node path and on the batch and hierarchy ones.
    let born_done = h.create("task", json!({ "status": "done" })).await?;
    assert_eq!(completed(&born_done).await?, Some(json!(today)));

    let batch = h
        .service
        .bulk_create(vec![Node::new(
            "task".to_string(),
            "Batch".to_string(),
            json!({ "task": { "status": "done" } }),
        )])
        .await?
        .remove(0);
    assert_eq!(completed(&batch).await?, Some(json!(today)));

    let row = |id: &str, status: &str| {
        (
            id.to_string(),
            "task".to_string(),
            "Imported".to_string(),
            None,
            1.0,
            json!({ "status": status }),
        )
    };
    let (imported, trusted, unfinished) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    h.service
        .bulk_create_hierarchy(vec![
            row(&imported, "done"),
            row(&unfinished, "in_progress"),
        ])
        .await?;
    h.service
        .bulk_create_hierarchy_trusted(vec![row(&trusted, "done")])
        .await?;
    assert_eq!(completed(&imported).await?, Some(json!(today)));
    assert_eq!(completed(&trusted).await?, Some(json!(today)));
    assert_eq!(completed(&unfinished).await?, None);
    h.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Needs input and waiting_on
// ---------------------------------------------------------------------------

/// Moving a task or an issue to `needs_input`, or creating one in
/// `needs_input`, is refused when it names nobody in `waiting_on`. Once
/// `waiting_on` names a person, the move succeeds, naming another person
/// replaces the first, `assignee` is untouched, and `started_at` is not
/// stamped.
#[tokio::test]
async fn needs_input_requires_waiting_on_and_replaces_person() -> Result<()> {
    let h = Harness::start().await?;
    let person = |first: &str, last: &str| {
        Node::new(
            "person".to_string(),
            String::new(),
            json!({ "first_name": first, "last_name": last }),
        )
    };
    let alice = h.service.create_node(person("Alice", "One")).await?;
    let bob = h.service.create_node(person("Bob", "Two")).await?;
    let owner = h.service.create_node(person("Carol", "Owner")).await?;

    // Creating in needs_input with no waiting_on is refused for both task and issue,
    // while creating in needs_input with waiting_on linked in the same create succeeds.
    for node_type in ["task", "issue"] {
        assert_rejected(
            h.service
                .create_node(Node::new(
                    node_type.to_string(),
                    "Born waiting".to_string(),
                    json!({ "status": "needs_input" }),
                ))
                .await,
            "waiting_on",
            &format!("creating a {node_type} in needs_input without waiting_on"),
        );
        let (created_waiting, _) = h
            .service
            .create_placed_node_in_collections(
                CreateNodeParams {
                    id: None,
                    node_type: node_type.to_string(),
                    content: format!("Born waiting with person ({node_type})"),
                    parent_id: None,
                    position: InsertPositionOwned::End,
                    properties: json!({ "status": "needs_input" }),
                    lifecycle_status: None,
                },
                Vec::new(),
                vec![NewNodeLink {
                    relationship: NewRelationship {
                        name: "waiting_on".to_string(),
                        target_id: alice.clone(),
                        edge_data: json!({}),
                    },
                    new_node_is_target: false,
                }],
            )
            .await?;
        let stored = h.service.get_node(&created_waiting).await?.unwrap();
        let status_bucket = if node_type == "issue" {
            "issue"
        } else {
            "task"
        };
        assert_eq!(stored.properties[status_bucket]["status"], "needs_input");
    }

    // Moving an existing task or issue to needs_input without waiting_on is refused.
    for node_type in ["task", "issue"] {
        let item = h.create(node_type, json!({})).await?;
        h.link(&owner, "tasks", &item).await?;
        assert_rejected(
            h.set_status(&item, "needs_input").await,
            "waiting_on",
            &format!("moving a {node_type} to needs_input without waiting_on"),
        );

        // Link waiting_on to Alice, then move to needs_input: succeeds and
        // does not stamp started_at.
        h.link(&item, "waiting_on", &alice).await?;
        h.set_status(&item, "needs_input").await?;
        let stored = h.service.get_node(&item).await?.unwrap();
        assert_eq!(TaskProps::of(&stored).field("started_at"), &json!(null));
        let status_bucket = if node_type == "issue" {
            "issue"
        } else {
            "task"
        };
        assert_eq!(stored.properties[status_bucket]["status"], "needs_input");

        // Naming Bob replaces Alice (cardinality One), and assignee stays Carol.
        let created = h
            .service
            .create_relationship(&item, "waiting_on", &bob, json!({}))
            .await?;
        assert_eq!(created.replaced.len(), 1);
        assert_eq!(created.replaced[0].target_id, alice);
        let waiting: Vec<String> = h
            .service
            .get_related_nodes(&item, "waiting_on", "out")
            .await?
            .into_iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(waiting, vec![bob.clone()]);
        let assignees: Vec<String> = h
            .service
            .get_related_nodes(&item, "tasks", "in")
            .await?
            .into_iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(assignees, vec![owner.clone()]);
    }

    h.stop().await;
    Ok(())
}

/// Taking `needs_input` is not starting the work: an issue whose spec is still
/// a draft, that is blocked by an unfinished task, and that has no software
/// project can still move to `needs_input` once `waiting_on` names a person,
/// while moving it to `in_progress` is still refused.
#[tokio::test]
async fn unapproved_spec_and_blockers_do_not_block_needs_input() -> Result<()> {
    let h = Harness::start().await?;
    let alice = h
        .service
        .create_node(Node::new(
            "person".to_string(),
            String::new(),
            json!({ "first_name": "Alice", "last_name": "One" }),
        ))
        .await?;
    let draft_spec = h.create("spec", json!({})).await?;
    let blocker = h.task().await?;
    // Issue has a draft spec, an unfinished blocker, and no software project.
    let issue = h.create("issue", json!({})).await?;
    h.link(&draft_spec, "issues", &issue).await?;
    h.link(&blocker, "blocks", &issue).await?;

    // Without waiting_on, needs_input is refused for that one reason.
    assert_rejected(
        h.set_status(&issue, "needs_input").await,
        "waiting_on",
        "only missing waiting_on refuses needs_input",
    );

    // With waiting_on, needs_input succeeds despite draft spec, blocker, and no project.
    h.link(&issue, "waiting_on", &alice).await?;
    h.set_status(&issue, "needs_input").await?;
    let stored = h.service.get_node(&issue).await?.unwrap();
    assert_eq!(stored.properties["issue"]["status"], "needs_input");

    // Returning to in_progress is still refused as any start is.
    assert!(
        h.set_status(&issue, "in_progress").await.is_err(),
        "returning to in_progress is still guarded by the start rules"
    );

    h.stop().await;
    Ok(())
}
