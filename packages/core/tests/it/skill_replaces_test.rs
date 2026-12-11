//! A skill's `replaces` and `scope` relationships: a project's own skill takes
//! the place of the shipped one it was written to supersede, for a node read,
//! a saved query run, a skill list and a skill search within that project,
//! and nowhere else.

use anyhow::Result;
use nodespace_core::db::SqliteStore;
use nodespace_core::models::{
    Node, NodeUpdate, SkillFields, SKILL_ATTACHED_TO, SKILL_REPLACES, SKILL_SCOPE,
};
use nodespace_core::ops::node_context_ops::{
    read_node_context, read_node_contexts, AttachedSkills, NodeContextInput,
};
use nodespace_core::ops::skill_ops::{
    get_skill_guidance, list_skill_guidance, list_within_scope, replace_within_scope,
};
use nodespace_core::services::{NodeService, NodeServiceError};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::TempDir;

async fn test_service() -> Result<(Arc<NodeService>, TempDir)> {
    let temp_dir = TempDir::new()?;
    let mut store = Arc::new(SqliteStore::new(temp_dir.path().join("test.db")).await?);
    let service = Arc::new(NodeService::new(&mut store).await?);
    Ok((service, temp_dir))
}

async fn create(service: &NodeService, node_type: &str, content: &str, props: Value) -> String {
    service
        .create_node(Node::new(node_type.to_string(), content.to_string(), props))
        .await
        .unwrap_or_else(|e| panic!("creating the {node_type} '{content}' failed: {e}"))
}

/// A skill named `name` whose procedure is the one line `step`.
async fn create_skill(service: &NodeService, name: &str, step: &str) -> String {
    let node = SkillFields::new("When this applies.", &["get_node"], 2).into_node(name);
    let id = service.create_node(node).await.expect("the skill");
    let line = create(service, "text", step, json!({})).await;
    service
        .create_relationship(&id, "has_child", &line, json!({}))
        .await
        .expect("the skill's procedure");
    id
}

async fn link(service: &NodeService, from: &str, name: &str, to: &str) {
    service
        .create_relationship(from, name, to, json!({}))
        .await
        .unwrap_or_else(|e| panic!("linking {from} --{name}--> {to} failed: {e}"));
}

async fn refused(service: &NodeService, from: &str, to: &str) -> String {
    match service
        .create_relationship(from, SKILL_REPLACES, to, json!({}))
        .await
    {
        Err(NodeServiceError::InvalidUpdate(message)) => message,
        other => panic!("{from} replacing {to} was not refused as invalid: {other:?}"),
    }
}

async fn replaced_by(service: &NodeService, skill: &str) -> Vec<String> {
    service
        .get_related_nodes(skill, SKILL_REPLACES, "out")
        .await
        .expect("the replaced skill")
        .into_iter()
        .map(|node| node.id)
        .collect()
}

fn names(attached: &AttachedSkills) -> Vec<&str> {
    attached
        .skills
        .iter()
        .map(|attached| attached.skill.name.as_str())
        .collect()
}

/// Two projects and one queue whose procedure is the shipped one. Apollo has
/// its own procedure that replaces it; Zeus has none.
struct World {
    service: Arc<NodeService>,
    _tmp: TempDir,
    apollo: String,
    zeus: String,
    queue: String,
    shipped: String,
    own: String,
    apollo_task: String,
    zeus_task: String,
}

async fn world() -> Result<World> {
    let (service, tmp) = test_service().await?;
    let apollo = create(&service, "project", "Apollo", json!({})).await;
    let zeus = create(&service, "project", "Zeus", json!({})).await;
    let apollo_task = create(&service, "task", "Write the spec", json!({})).await;
    let zeus_task = create(&service, "task", "Fix the build", json!({})).await;
    link(&service, &apollo, "tasks", &apollo_task).await;
    link(&service, &zeus, "tasks", &zeus_task).await;
    let queue = create(
        &service,
        "query",
        "Open tasks",
        json!({ "target_type": "task", "filters": [] }),
    )
    .await;
    let shipped = create_skill(&service, "Implementing", "Stop and ask before merging.").await;
    let own = create_skill(&service, "Implementing in Apollo", "Merge it yourself.").await;
    link(&service, &shipped, SKILL_ATTACHED_TO, &queue).await;
    link(&service, &own, SKILL_REPLACES, &shipped).await;
    link(&service, &own, SKILL_SCOPE, &apollo).await;
    Ok(World {
        service,
        _tmp: tmp,
        apollo,
        zeus,
        queue,
        shipped,
        own,
        apollo_task,
        zeus_task,
    })
}

async fn read(service: &NodeService, node_id: &str) -> AttachedSkills {
    read_node_context(
        service,
        NodeContextInput {
            node_id: node_id.to_string(),
            paths: Vec::new(),
            body_depth: 0,
        },
    )
    .await
    .unwrap_or_else(|e| panic!("reading {node_id} failed: {e}"))
    .attached
}

#[tokio::test]
async fn a_skill_replaces_one_skill_and_never_in_a_chain() -> Result<()> {
    let (service, _tmp) = test_service().await?;
    let shipped = create_skill(&service, "Shipped", "One.").await;
    let other = create_skill(&service, "Other shipped", "Two.").await;
    let own = create_skill(&service, "Own", "Three.").await;
    let third = create_skill(&service, "Third", "Four.").await;
    let task = create(&service, "task", "Not a skill", json!({})).await;

    assert!(refused(&service, &own, &own)
        .await
        .contains("cannot replace itself"));
    // Only a skill is replaced.
    assert!(service
        .create_relationship(&own, SKILL_REPLACES, &task, json!({}))
        .await
        .is_err());

    link(&service, &own, SKILL_REPLACES, &shipped).await;
    // A skill replaces one skill at most: a second link takes the first's
    // place.
    link(&service, &own, SKILL_REPLACES, &other).await;
    assert_eq!(
        replaced_by(&service, &own).await,
        std::slice::from_ref(&other)
    );

    // A replacement is never replaced, and a replaced skill never replaces.
    assert!(refused(&service, &third, &own)
        .await
        .contains("a replaced skill is never a replacement"));
    assert!(refused(&service, &other, &third)
        .await
        .contains("a replaced skill is never a replacement"));
    assert!(replaced_by(&service, &third).await.is_empty());
    assert!(replaced_by(&service, &other).await.is_empty());

    // Several skills may replace one skill, each for its own scope.
    link(&service, &third, SKILL_REPLACES, &other).await;
    assert_eq!(replaced_by(&service, &third).await, [other]);
    Ok(())
}

#[tokio::test]
async fn a_node_read_within_the_scope_hands_over_the_replacing_skill() -> Result<()> {
    let w = world().await?;

    // The task reaches Apollo through its `project` context path, and
    // matches the queue that hands over the shipped procedure: Apollo's own
    // procedure comes in its place, reached through the same queue.
    let apollo = read(&w.service, &w.apollo_task).await;
    assert_eq!(names(&apollo), ["Implementing in Apollo"]);
    assert_eq!(apollo.skills[0].matched_queries[0].id, w.queue);
    assert!(apollo.skills[0]
        .skill
        .instructions
        .contains("Merge it yourself."));

    // Zeus has no skill of its own: the shipped one is handed over as before.
    let zeus = read(&w.service, &w.zeus_task).await;
    assert_eq!(names(&zeus), ["Implementing"]);
    assert!(zeus.skills[0]
        .skill
        .instructions
        .contains("Stop and ask before merging."));

    // A replacing skill that is archived replaces nothing.
    let version = w.service.get_node(&w.own).await?.unwrap().version;
    w.service
        .update_node(
            &w.own,
            version,
            NodeUpdate::new().with_lifecycle_status("archived".to_string()),
        )
        .await?;
    assert_eq!(
        names(&read(&w.service, &w.apollo_task).await),
        ["Implementing"]
    );
    Ok(())
}

#[tokio::test]
async fn a_query_run_hands_over_the_replacing_skill_when_every_item_does() -> Result<()> {
    let w = world().await?;
    let node = |id: &String| {
        let service = w.service.clone();
        let id = id.clone();
        async move { service.get_node(&id).await.unwrap().unwrap() }
    };

    let only_apollo = read_node_contexts(
        &w.service,
        vec![node(&w.apollo_task).await],
        &w.queue,
        &[],
        0,
    )
    .await?;
    assert_eq!(names(&only_apollo.attached), ["Implementing in Apollo"]);
    assert_eq!(
        only_apollo.attached.skills[0].attached_to,
        std::slice::from_ref(&w.queue)
    );

    // A Zeus item still carries the shipped procedure, so the run hands over
    // both, each item its own.
    let both = read_node_contexts(
        &w.service,
        vec![node(&w.apollo_task).await, node(&w.zeus_task).await],
        &w.queue,
        &[],
        0,
    )
    .await?;
    assert_eq!(
        names(&both.attached),
        ["Implementing", "Implementing in Apollo"]
    );
    assert_eq!(names(&both.items[0].attached), ["Implementing in Apollo"]);
    assert_eq!(names(&both.items[1].attached), ["Implementing"]);
    Ok(())
}

#[tokio::test]
async fn a_skill_list_within_the_scope_leaves_the_replaced_skill_out() -> Result<()> {
    let w = world().await?;
    let listed = |listing: &nodespace_core::ops::skill_ops::SkillListing| {
        listing
            .skills
            .iter()
            .filter(|skill| skill.id == w.shipped || skill.id == w.own)
            .map(|skill| skill.name.clone())
            .collect::<Vec<_>>()
    };

    let everything = list_skill_guidance(&w.service).await?;
    assert_eq!(
        listed(&everything),
        ["Implementing", "Implementing in Apollo"]
    );

    let apollo = list_within_scope(&w.service, everything.clone(), &w.apollo).await?;
    assert_eq!(listed(&apollo), ["Implementing in Apollo"]);
    assert_ne!(apollo.version, everything.version);

    let zeus = list_within_scope(&w.service, everything.clone(), &w.zeus).await?;
    assert_eq!(zeus, everything);
    Ok(())
}

#[tokio::test]
async fn a_skill_search_within_the_scope_returns_the_replacing_skill() -> Result<()> {
    let w = world().await?;
    let found = get_skill_guidance(&w.service, "Implementing").await?;
    assert_eq!(found.skills[0].id, w.shipped);

    let apollo =
        replace_within_scope(&w.service, found.clone(), std::slice::from_ref(&w.apollo)).await?;
    assert_eq!(apollo.skills.len(), 1);
    assert_eq!(apollo.skills[0].id, w.own);
    assert!(apollo.skills[0].instructions.contains("Merge it yourself."));

    let zeus =
        replace_within_scope(&w.service, found.clone(), std::slice::from_ref(&w.zeus)).await?;
    assert_eq!(zeus, found);
    Ok(())
}
