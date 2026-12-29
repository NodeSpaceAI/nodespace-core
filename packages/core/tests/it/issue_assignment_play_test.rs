//! The seeded issue assignment Play, end to end.
//!
//! Starting an issue nobody holds assigns it to the current person, where the
//! Play is switched on. These drive the seeded Play against the real `issue`
//! and `person` schemas, with the engine running.

use anyhow::Result;
use nodespace_core::db::events::WriteContext;
use nodespace_core::db::SqliteStore;
use nodespace_core::extensions::{CurrentPerson, DataExtensions};
use nodespace_core::models::{Node, NodeUpdate};
use nodespace_core::playbook::core_plays::ISSUE_ASSIGNMENT_PLAY_ID;
use nodespace_core::playbook::seeded::switch_seeded_play_on_once;
use nodespace_core::playbook::PlaybookEngine;
use nodespace_core::services::NodeService;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::watch;

/// The person another build names as current, settable mid-test.
struct SignedIn(Mutex<Option<String>>);

impl CurrentPerson for SignedIn {
    fn current_person(&self, _database: &Path) -> Option<String> {
        self.0.lock().unwrap().clone()
    }
}

struct Harness {
    service: Arc<NodeService>,
    signed_in: Arc<SignedIn>,
    shutdown: watch::Sender<bool>,
    engine: tokio::task::JoinHandle<Result<()>>,
    _dir: TempDir,
}

impl Harness {
    async fn new() -> Result<Self> {
        let dir = TempDir::new()?;
        let signed_in = Arc::new(SignedIn(Mutex::new(None)));
        let service = open(dir.path(), &signed_in).await?;
        let (shutdown, shutdown_rx) = watch::channel(false);
        let engine = Arc::new(PlaybookEngine::new(Arc::clone(&service)));
        service.set_playbook_lifecycle(engine.lifecycle().clone());
        let task = tokio::spawn(async move {
            engine.start(shutdown_rx).await?;
            Ok(())
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        Ok(Self {
            service,
            signed_in,
            shutdown,
            engine: task,
            _dir: dir,
        })
    }

    async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), self.engine).await;
    }

    /// Switch the assignment Play on, as a user would.
    async fn switch_on(&self) -> Result<()> {
        let play = self
            .service
            .get_node(ISSUE_ASSIGNMENT_PLAY_ID)
            .await?
            .expect("seeded");
        self.service
            .update_node(
                ISSUE_ASSIGNMENT_PLAY_ID,
                play.version,
                NodeUpdate::default().with_properties(json!({ "enabled": true })),
            )
            .await?;
        // The engine installs the play from the update event.
        tokio::time::sleep(Duration::from_millis(100)).await;
        Ok(())
    }

    async fn create(&self, node_type: &str, properties: Value) -> Result<String> {
        Ok(self
            .service
            .create_node(Node::new(
                node_type.to_string(),
                format!("A {node_type}"),
                properties,
            ))
            .await?)
    }

    /// An open issue linked to a software project, so the project rule lets
    /// it start.
    async fn issue(&self) -> Result<String> {
        let issue = self.create("issue", json!({ "status": "open" })).await?;
        let project = self.create("software-project", json!({})).await?;
        self.service
            .create_relationship(&project, "tasks", &issue, json!({}))
            .await?;
        Ok(issue)
    }

    /// A person, named by its fields: a person takes no content.
    async fn person(&self, first_name: &str) -> Result<String> {
        Ok(self
            .service
            .create_node(Node::new(
                "person".to_string(),
                String::new(),
                json!({ "first_name": first_name }),
            ))
            .await?)
    }

    async fn assign(&self, person: &str, task: &str) -> Result<()> {
        self.service
            .create_relationship(person, "tasks", task, json!({}))
            .await?;
        Ok(())
    }

    async fn set_status(&self, id: &str, status: &str) -> Result<()> {
        set_status_with(&self.service, id, status).await
    }

    /// The people assigned to `task`: the person ends of `tasks` edges into
    /// it (a project's `tasks` edge into it is its project, not an assignee).
    async fn assignees(&self, task: &str) -> Result<Vec<String>> {
        Ok(self
            .service
            .get_related_nodes(task, "tasks", "in")
            .await?
            .into_iter()
            .filter(|n| n.node_type == "person")
            .map(|n| n.id)
            .collect())
    }

    /// Wait until `task` has an assignee, or give up and return what it has.
    async fn settled_assignees(&self, task: &str) -> Result<Vec<String>> {
        for _ in 0..80 {
            let assignees = self.assignees(task).await?;
            if !assignees.is_empty() {
                return Ok(assignees);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        self.assignees(task).await
    }

    /// Wait until the engine has handled every change made so far, by
    /// starting a control issue after them and waiting for the Play to assign
    /// it. The engine handles changes in the order they are made, so once the
    /// control is assigned, a change made before it that would have assigned
    /// someone has done so. Needs the Play switched on.
    async fn settle(&self) -> Result<()> {
        let control = self.issue().await?;
        self.set_status(&control, "in_progress").await?;
        assert!(
            !self.settled_assignees(&control).await?.is_empty(),
            "the control issue was never assigned, so the engine did not run"
        );
        Ok(())
    }

    async fn local_person(&self) -> Result<String> {
        Ok(self
            .service
            .get_local_person()
            .await?
            .expect("a database seeds its local person")
            .id)
    }
}

async fn open(dir: &Path, signed_in: &Arc<SignedIn>) -> Result<Arc<NodeService>> {
    let mut store = Arc::new(SqliteStore::new(dir.join("test.db")).await?);
    Ok(Arc::new(
        NodeService::new_with_extensions(
            &mut store,
            &DataExtensions::none().current_person(signed_in.clone()),
        )
        .await?,
    ))
}

async fn set_status_with(service: &NodeService, id: &str, status: &str) -> Result<()> {
    let node = service.get_node(id).await?.expect("node exists");
    service
        .update_node(
            id,
            node.version,
            NodeUpdate::default().with_properties(json!({ "status": status })),
        )
        .await?;
    Ok(())
}

/// A play's switch, as a play node stores it: under its type's namespace.
fn play_enabled(play: &Node) -> bool {
    play.properties["play"]["enabled"] == json!(true)
}

#[tokio::test]
async fn the_play_is_seeded_off_and_starting_an_issue_then_assigns_nobody() -> Result<()> {
    let h = Harness::new().await?;
    let play = h
        .service
        .get_node(ISSUE_ASSIGNMENT_PLAY_ID)
        .await?
        .expect("seeded");
    assert!(!play_enabled(&play), "{:?}", play.properties);

    let issue = h.issue().await?;
    h.set_status(&issue, "in_progress").await?;
    // With the Play off there is no control issue to wait on, so this waits
    // for longer than a switched-on Play takes to assign one.
    tokio::time::sleep(Duration::from_millis(800)).await;

    assert!(h.assignees(&issue).await?.is_empty());
    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn starting_an_unassigned_issue_assigns_it_to_the_local_person() -> Result<()> {
    let h = Harness::new().await?;
    h.switch_on().await?;
    let issue = h.issue().await?;

    h.set_status(&issue, "in_progress").await?;

    assert_eq!(
        h.settled_assignees(&issue).await?,
        [h.local_person().await?]
    );
    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn where_another_build_supplies_the_current_person_the_play_assigns_them() -> Result<()> {
    let h = Harness::new().await?;
    h.switch_on().await?;
    let ada = h.person("Ada").await?;
    *h.signed_in.0.lock().unwrap() = Some(ada.clone());
    let issue = h.issue().await?;

    h.set_status(&issue, "in_progress").await?;

    assert_eq!(h.settled_assignees(&issue).await?, [ada]);
    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn starting_an_issue_assigned_to_someone_else_leaves_its_assignee() -> Result<()> {
    let h = Harness::new().await?;
    h.switch_on().await?;
    let grace = h.person("Grace").await?;
    let issue = h.issue().await?;
    h.assign(&grace, &issue).await?;

    h.set_status(&issue, "in_progress").await?;
    h.settle().await?;

    assert_eq!(h.assignees(&issue).await?, [grace]);
    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_refused_status_change_assigns_nobody() -> Result<()> {
    let h = Harness::new().await?;
    h.switch_on().await?;
    // No software project: the issue project rule refuses the start.
    let issue = h.create("issue", json!({ "status": "open" })).await?;

    let refused = h.set_status(&issue, "in_progress").await;
    assert!(refused.is_err(), "the start should be refused");
    h.settle().await?;

    assert!(h.assignees(&issue).await?.is_empty());
    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn the_play_never_assigns_a_plain_task() -> Result<()> {
    let h = Harness::new().await?;
    h.switch_on().await?;
    let task = h.create("task", json!({ "status": "open" })).await?;

    h.set_status(&task, "in_progress").await?;
    h.settle().await?;

    assert!(h.assignees(&task).await?.is_empty());
    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_start_applied_from_another_device_assigns_nobody() -> Result<()> {
    let h = Harness::new().await?;
    h.switch_on().await?;
    let issue = h.issue().await?;
    let applying = h
        .service
        .with_client("apply")
        .with_write_context(WriteContext {
            skip_playbook_triggers: true,
            skip_invariant_rules: true,
            skip_author_links: true,
            skip_date_stamps: true,
            keep_given_times: false,
        });

    set_status_with(&applying, &issue, "in_progress").await?;
    h.settle().await?;

    assert!(h.assignees(&issue).await?.is_empty());
    h.shutdown().await;
    Ok(())
}

/// Switching the Play on is an edit to a seeded node, which reopening the
/// database keeps.
#[tokio::test]
async fn switching_the_play_on_is_kept_across_restarts() -> Result<()> {
    let dir = TempDir::new()?;
    let signed_in = Arc::new(SignedIn(Mutex::new(None)));
    {
        let service = open(dir.path(), &signed_in).await?;
        let play = service
            .get_node(ISSUE_ASSIGNMENT_PLAY_ID)
            .await?
            .expect("seeded");
        service
            .update_node(
                ISSUE_ASSIGNMENT_PLAY_ID,
                play.version,
                NodeUpdate::default().with_properties(json!({ "enabled": true })),
            )
            .await?;
    }

    let reopened = open(dir.path(), &signed_in).await?;
    let play = reopened
        .get_node(ISSUE_ASSIGNMENT_PLAY_ID)
        .await?
        .expect("seeded");
    assert!(play_enabled(&play), "{:?}", play.properties);
    Ok(())
}

// ---------------------------------------------------------------------------
// Switching the Play on once, for an app that embeds core.
// ---------------------------------------------------------------------------

/// The switch a user makes: an ordinary edit of the Play.
async fn user_sets_switch(service: &NodeService, on: bool) -> Result<()> {
    let play = service
        .get_node(ISSUE_ASSIGNMENT_PLAY_ID)
        .await?
        .expect("seeded");
    service
        .update_node(
            ISSUE_ASSIGNMENT_PLAY_ID,
            play.version,
            NodeUpdate::default().with_properties(json!({ "enabled": on })),
        )
        .await?;
    Ok(())
}

async fn stored_play(service: &NodeService) -> Result<Node> {
    Ok(service
        .get_node(ISSUE_ASSIGNMENT_PLAY_ID)
        .await?
        .expect("seeded"))
}

/// A shipped change to the Play, as a later release would carry: the
/// description changes, so the Play's shipped version changes with it.
async fn refresh_with_a_shipped_change(service: &NodeService) -> Result<()> {
    use nodespace_core::markdown::prepare_nodes_from_template;
    use nodespace_core::playbook::core_plays::core_play_templates;
    let mut template = core_play_templates()
        .into_iter()
        .find(|t| t.id == ISSUE_ASSIGNMENT_PLAY_ID)
        .expect("a core play");
    template.root_properties["description"] = json!("A description a later release ships.");
    service
        .seed_nodes_from_templates(vec![prepare_nodes_from_template(&template)?])
        .await?;
    Ok(())
}

#[tokio::test]
async fn the_operation_switches_the_seeded_play_on() -> Result<()> {
    let dir = TempDir::new()?;
    let signed_in = Arc::new(SignedIn(Mutex::new(None)));
    let service = open(dir.path(), &signed_in).await?;
    assert!(!play_enabled(&stored_play(&service).await?));

    assert!(switch_seeded_play_on_once(&service, ISSUE_ASSIGNMENT_PLAY_ID).await?);

    assert!(play_enabled(&stored_play(&service).await?));
    Ok(())
}

#[tokio::test]
async fn a_second_call_changes_nothing() -> Result<()> {
    let dir = TempDir::new()?;
    let signed_in = Arc::new(SignedIn(Mutex::new(None)));
    let service = open(dir.path(), &signed_in).await?;
    assert!(switch_seeded_play_on_once(&service, ISSUE_ASSIGNMENT_PLAY_ID).await?);
    let version = stored_play(&service).await?.version;

    assert!(!switch_seeded_play_on_once(&service, ISSUE_ASSIGNMENT_PLAY_ID).await?);

    assert_eq!(stored_play(&service).await?.version, version);
    Ok(())
}

/// The user switches it off after the app switched it on: a later call, a
/// restart and a shipped-change refresh all leave it off.
#[tokio::test]
async fn a_play_the_user_switched_off_stays_off() -> Result<()> {
    let dir = TempDir::new()?;
    let signed_in = Arc::new(SignedIn(Mutex::new(None)));
    {
        let service = open(dir.path(), &signed_in).await?;
        assert!(switch_seeded_play_on_once(&service, ISSUE_ASSIGNMENT_PLAY_ID).await?);
        user_sets_switch(&service, false).await?;

        assert!(!switch_seeded_play_on_once(&service, ISSUE_ASSIGNMENT_PLAY_ID).await?);
        assert!(!play_enabled(&stored_play(&service).await?));
        refresh_with_a_shipped_change(&service).await?;
        assert!(!play_enabled(&stored_play(&service).await?));
    }

    let reopened = open(dir.path(), &signed_in).await?;
    assert!(!play_enabled(&stored_play(&reopened).await?));
    assert!(!switch_seeded_play_on_once(&reopened, ISSUE_ASSIGNMENT_PLAY_ID).await?);
    assert!(!play_enabled(&stored_play(&reopened).await?));
    Ok(())
}

/// A user who switched it off before the app ever called the operation is
/// not overridden by the first call.
#[tokio::test]
async fn a_play_the_user_edited_before_the_first_call_is_left_alone() -> Result<()> {
    let dir = TempDir::new()?;
    let signed_in = Arc::new(SignedIn(Mutex::new(None)));
    let service = open(dir.path(), &signed_in).await?;
    // The user opens the switch and closes it again: an edit either way.
    user_sets_switch(&service, true).await?;
    user_sets_switch(&service, false).await?;

    assert!(!switch_seeded_play_on_once(&service, ISSUE_ASSIGNMENT_PLAY_ID).await?);

    assert!(!play_enabled(&stored_play(&service).await?));
    Ok(())
}

/// Once on through the operation, it stays on across restarts and across a
/// shipped change to the Play, which would otherwise put the shipped switch
/// back.
#[tokio::test]
async fn a_play_switched_on_stays_on_across_restarts_and_refreshes() -> Result<()> {
    let dir = TempDir::new()?;
    let signed_in = Arc::new(SignedIn(Mutex::new(None)));
    {
        let service = open(dir.path(), &signed_in).await?;
        assert!(switch_seeded_play_on_once(&service, ISSUE_ASSIGNMENT_PLAY_ID).await?);
        refresh_with_a_shipped_change(&service).await?;
        assert!(play_enabled(&stored_play(&service).await?));
    }

    for _ in 0..2 {
        let reopened = open(dir.path(), &signed_in).await?;
        assert!(play_enabled(&stored_play(&reopened).await?));
        assert!(!switch_seeded_play_on_once(&reopened, ISSUE_ASSIGNMENT_PLAY_ID).await?);
    }
    Ok(())
}

#[tokio::test]
async fn the_operation_refuses_a_node_that_is_not_a_seeded_play() -> Result<()> {
    let dir = TempDir::new()?;
    let signed_in = Arc::new(SignedIn(Mutex::new(None)));
    let service = open(dir.path(), &signed_in).await?;
    let own = service
        .create_node(Node::new("play".to_string(), "Mine".to_string(), json!({})))
        .await?;

    assert!(switch_seeded_play_on_once(&service, &own).await.is_err());
    assert!(switch_seeded_play_on_once(&service, "no-such-play")
        .await
        .is_err());
    Ok(())
}

/// The Play, switched on through the operation, does its work.
#[tokio::test]
async fn a_play_switched_on_through_the_operation_assigns_a_started_issue() -> Result<()> {
    let h = Harness::new().await?;
    assert!(switch_seeded_play_on_once(&h.service, ISSUE_ASSIGNMENT_PLAY_ID).await?);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let issue = h.issue().await?;

    h.set_status(&issue, "in_progress").await?;

    assert_eq!(
        h.settled_assignees(&issue).await?,
        [h.local_person().await?]
    );
    h.shutdown().await;
    Ok(())
}

/// A Play the user archived is off for good: archiving does not edit its
/// fields, so only the call itself can tell.
#[tokio::test]
async fn an_archived_play_is_not_switched_on() -> Result<()> {
    let dir = TempDir::new()?;
    let signed_in = Arc::new(SignedIn(Mutex::new(None)));
    let service = open(dir.path(), &signed_in).await?;
    let play = stored_play(&service).await?;
    service
        .update_node(
            ISSUE_ASSIGNMENT_PLAY_ID,
            play.version,
            NodeUpdate::new()
                .with_lifecycle_status(nodespace_core::governance::ARCHIVED.to_string()),
        )
        .await?;

    assert!(!switch_seeded_play_on_once(&service, ISSUE_ASSIGNMENT_PLAY_ID).await?);

    assert!(!play_enabled(&stored_play(&service).await?));
    Ok(())
}

/// A seeded Play that already ships on is left untouched, not written as an
/// edit: it would otherwise stop taking shipped changes for nothing.
#[tokio::test]
async fn a_seeded_play_that_is_already_on_is_not_written() -> Result<()> {
    use nodespace_core::playbook::core_plays::ISSUE_PROJECT_PLAY_ID;
    let dir = TempDir::new()?;
    let signed_in = Arc::new(SignedIn(Mutex::new(None)));
    let service = open(dir.path(), &signed_in).await?;
    let before = service
        .get_node(ISSUE_PROJECT_PLAY_ID)
        .await?
        .expect("seeded");

    assert!(!switch_seeded_play_on_once(&service, ISSUE_PROJECT_PLAY_ID).await?);

    let after = service
        .get_node(ISSUE_PROJECT_PLAY_ID)
        .await?
        .expect("seeded");
    assert_eq!(after.version, before.version);
    assert_ne!(after.properties["_seed"]["config_modified"], json!(true));
    Ok(())
}
