//! The `offered` marks the built-in skills ship on their `applies_to` links
//! (spec "Types bring their marked skills", section "Marked shipped skills";
//! nodespace://915b668f-932b-488b-bb2f-9f37a2b910f7).
//!
//! The database is seeded the way the daemon seeds one on every open, and the
//! marks are read back from the store, which is what skill search reads.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use nodespace_agent::skill_pipeline::{link_seeded_skills, seed_skill_nodes, skill_seeds};
use nodespace_core::db::SqliteStore;
use nodespace_core::markdown::prepare_nodes_from_template;
use nodespace_core::models::{SKILL_APPLIES_TO, SKILL_APPLIES_TO_OFFERED};
use nodespace_core::services::NodeService;
use serde_json::json;
use tempfile::TempDir;

/// The marked shipped links, as the spec lists them: (skill title, type).
const MARKED: &[(&str, &str)] = &[
    ("Creating an Issue", "issue"),
    ("Implementing an Issue", "issue"),
    ("Reviewing an Issue", "issue"),
    ("Addressing Review Findings", "issue"),
    ("Completing an Issue", "issue"),
    ("Instrumenting a Change", "issue"),
    ("Shipping a Change", "issue"),
    ("Writing a Spec", "spec"),
    ("Splitting a Spec into Issues", "spec"),
    ("Recording a Decision", "decision"),
    ("Authoring a Skill", "skill"),
    ("Play Authoring", "play"),
];

async fn open_store() -> (Arc<NodeService>, TempDir) {
    let tmp = TempDir::new().unwrap();
    let mut store = Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
    let ns = Arc::new(NodeService::new(&mut store).await.unwrap());
    (ns, tmp)
}

async fn seed_skills(ns: &NodeService) {
    let groups: Vec<_> = seed_skill_nodes()
        .iter()
        .map(|template| prepare_nodes_from_template(template).expect("the seed parses"))
        .collect();
    ns.seed_nodes_from_templates(groups).await.unwrap();
}

/// What a daemon does to the built-in skills on every open.
async fn open(ns: &NodeService) {
    seed_skills(ns).await;
    link_seeded_skills(ns).await.unwrap();
}

/// Every marked `applies_to` link in the store, as (skill title, type).
async fn marked_links(ns: &NodeService) -> BTreeSet<(String, String)> {
    let flagged: HashMap<String, Vec<String>> = ns
        .store()
        .get_flagged_edge_targets(SKILL_APPLIES_TO, SKILL_APPLIES_TO_OFFERED)
        .await
        .unwrap();
    let mut marked = BTreeSet::new();
    for (skill_id, targets) in flagged {
        let title = skill_seeds()
            .iter()
            .find(|seed| seed.id == skill_id)
            .map(|seed| seed.title.to_string())
            .unwrap_or(skill_id);
        for target in targets {
            marked.insert((title.clone(), target));
        }
    }
    marked
}

fn expected() -> BTreeSet<(String, String)> {
    MARKED
        .iter()
        .map(|(title, ty)| (title.to_string(), ty.to_string()))
        .collect()
}

fn seed(title: &str) -> &'static nodespace_agent::skill_pipeline::SkillSeed {
    skill_seeds()
        .iter()
        .find(|seed| seed.title == title)
        .unwrap_or_else(|| panic!("{title} is not a built-in skill"))
}

/// The skill files mark exactly the links the spec lists, each one a link the file
/// makes. No shipped skill is marked for task.
#[test]
fn the_skill_files_mark_the_links_the_spec_lists() {
    let mut in_files = BTreeSet::new();
    for seed in skill_seeds() {
        for target in seed.offered_for {
            assert!(
                seed.applies_to.contains(target),
                "{} is marked for {target} but not linked to it",
                seed.title
            );
            in_files.insert((seed.title.to_string(), target.to_string()));
        }
    }
    assert_eq!(in_files, expected());
    assert!(!in_files.iter().any(|(_, ty)| ty == "task"));
}

/// A new database carries the marks the spec lists and no other, however many
/// times it is opened.
#[tokio::test]
async fn a_new_database_carries_the_shipped_marks_and_no_other() {
    let (ns, _tmp) = open_store().await;
    for _open in 0..2 {
        open(&ns).await;
        assert_eq!(marked_links(&ns).await, expected());
    }
}

/// A database whose shipped links were made before the marks shipped gets
/// them on its next open. A mark the user put on an unmarked shipped link is
/// kept, and a shipped mark the user took off comes back, as a removed link
/// does.
#[tokio::test]
async fn an_existing_database_gets_the_marks_on_open() {
    let (ns, _tmp) = open_store().await;
    seed_skills(&ns).await;
    // The links as an earlier build made them: every one unmarked. One also
    // carries a value of its own, such as another build's edge field.
    let writing = seed("Writing a Spec");
    for seed in skill_seeds() {
        for target in seed.applies_to {
            let edge = if seed.id == writing.id && *target == "spec" {
                json!({ "weight": 3 })
            } else {
                json!({})
            };
            ns.create_relationship(seed.id, SKILL_APPLIES_TO, target, edge)
                .await
                .unwrap();
        }
    }
    assert!(marked_links(&ns).await.is_empty());

    link_seeded_skills(&ns).await.unwrap();
    assert_eq!(marked_links(&ns).await, expected());
    // Marking the link keeps what else it holds.
    let record = ns
        .store()
        .get_relationship_record(writing.id, "spec", SKILL_APPLIES_TO)
        .await
        .unwrap()
        .expect("Writing a Spec is linked to spec");
    assert_eq!(record.properties["weight"], json!(3));

    let editing = seed("Editing an Issue");
    let completing = seed("Completing an Issue");
    ns.update_relationship_properties(
        editing.id,
        SKILL_APPLIES_TO,
        "issue",
        json!({ SKILL_APPLIES_TO_OFFERED: true }),
    )
    .await
    .unwrap();
    ns.update_relationship_properties(
        completing.id,
        SKILL_APPLIES_TO,
        "issue",
        json!({ SKILL_APPLIES_TO_OFFERED: false }),
    )
    .await
    .unwrap();

    open(&ns).await;
    let mut with_users_mark = expected();
    with_users_mark.insert(("Editing an Issue".to_string(), "issue".to_string()));
    assert_eq!(marked_links(&ns).await, with_users_mark);
}
