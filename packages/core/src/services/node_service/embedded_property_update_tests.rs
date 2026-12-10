//! An update that changes only a property the node's behavior embeds, such as
//! a skill's `use_for` or a tool's `description`, re-queues the node's
//! embedding root on every update path; one that changes a property the
//! behavior does not embed leaves it alone. Each test gives the node a fresh
//! (non-stale) embedding first, so a stale marker afterwards can only come
//! from the update under test.

use crate::db::SqliteStore;
use crate::models::{NewEmbedding, Node, NodeUpdate};
use crate::services::NodeService;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

const NEW_USE_FOR: &str = "Write release notes for a shipped version.";

async fn service() -> (Arc<NodeService>, TempDir) {
    let tmp = TempDir::new().unwrap();
    let mut store = Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
    let svc = NodeService::new(&mut store).await.unwrap();
    (Arc::new(svc), tmp)
}

async fn create_fresh(
    svc: &NodeService,
    node_type: &str,
    name: &str,
    properties: serde_json::Value,
) -> String {
    let id = svc
        .create_node(Node::new(
            node_type.to_string(),
            name.to_string(),
            properties,
        ))
        .await
        .unwrap();
    svc.store()
        .upsert_embeddings(
            &id,
            vec![NewEmbedding::single_chunk(&id, vec![0.5; 768], "h", 1, 1)],
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    assert!(!is_stale(svc, &id).await, "{id} must start fresh");
    id
}

async fn skill(svc: &NodeService) -> String {
    create_fresh(
        svc,
        "skill",
        "Repro Skill",
        json!({
            "use_for": "Track the weather forecast for outdoor events.",
            "tool_whitelist": ["search_nodes"],
        }),
    )
    .await
}

async fn is_stale(svc: &NodeService, id: &str) -> bool {
    svc.store()
        .get_embeddings(id)
        .await
        .unwrap()
        .iter()
        .any(|e| e.stale)
}

/// The version-checked update queues the root from a spawned task, so its
/// marker is waited for.
async fn becomes_stale(svc: &NodeService, id: &str) -> bool {
    for _ in 0..100 {
        if is_stale(svc, id).await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

async fn version(svc: &NodeService, id: &str) -> i64 {
    svc.get_node(id).await.unwrap().unwrap().version
}

fn use_for_patch() -> NodeUpdate {
    NodeUpdate::new().with_properties(json!({ "use_for": NEW_USE_FOR }))
}

#[tokio::test]
async fn single_update_of_use_for_requeues_the_skill() {
    let (svc, _tmp) = service().await;
    let id = skill(&svc).await;

    svc.update_node(&id, version(&svc, &id).await, use_for_patch())
        .await
        .unwrap();

    assert!(becomes_stale(&svc, &id).await);
}

#[tokio::test]
async fn typed_update_of_use_for_requeues_the_skill() {
    let (svc, _tmp) = service().await;
    let id = skill(&svc).await;
    let update: crate::models::SkillNodeUpdate =
        serde_json::from_value(json!({ "useFor": NEW_USE_FOR })).unwrap();
    assert!(!update.is_empty(), "the typed patch names use_for");

    svc.update_skill_node(&id, version(&svc, &id).await, update)
        .await
        .unwrap();

    assert!(becomes_stale(&svc, &id).await);
}

#[tokio::test]
async fn batch_update_of_use_for_requeues_the_skill() {
    let (svc, _tmp) = service().await;
    let id = skill(&svc).await;

    let result = crate::node_batch::update_nodes_batch(
        &svc,
        json!({ "updates": [{
            "id": id,
            "version": version(&svc, &id).await,
            "properties": { "use_for": NEW_USE_FOR },
        }] }),
    )
    .await
    .unwrap();
    assert_eq!(result["count"], 1, "{result}");

    assert!(becomes_stale(&svc, &id).await);
}

#[tokio::test]
async fn bulk_update_of_use_for_requeues_the_skill() {
    let (svc, _tmp) = service().await;
    let id = skill(&svc).await;

    svc.bulk_update(vec![(id.clone(), use_for_patch())])
        .await
        .unwrap();

    assert!(becomes_stale(&svc, &id).await);
}

#[tokio::test]
async fn unchecked_update_of_use_for_requeues_the_skill() {
    let (svc, _tmp) = service().await;
    let id = skill(&svc).await;

    svc.update_node_unchecked(&id, use_for_patch())
        .await
        .unwrap();

    assert!(is_stale(&svc, &id).await);
}

#[tokio::test]
async fn in_transaction_update_of_use_for_requeues_the_skill_after_commit() {
    let (svc, _tmp) = service().await;
    let id = skill(&svc).await;

    let inner = svc.clone();
    let target = id.clone();
    svc.with_transaction(move |tx| {
        Box::pin(async move {
            inner
                .update_node_in_tx(tx, &target, use_for_patch())
                .await
                .map(|_| ())
        })
    })
    .await
    .unwrap();

    assert!(is_stale(&svc, &id).await);
}

#[tokio::test]
async fn unchecked_in_transaction_update_of_use_for_requeues_the_skill_after_commit() {
    let (svc, _tmp) = service().await;
    let id = skill(&svc).await;

    let inner = svc.clone();
    let target = id.clone();
    svc.with_transaction(move |tx| {
        Box::pin(async move {
            inner
                .update_node_unchecked_in_tx(tx, &target, use_for_patch())
                .await
        })
    })
    .await
    .unwrap();

    assert!(is_stale(&svc, &id).await);
}

#[tokio::test]
async fn update_of_a_tool_description_requeues_the_tool() {
    let (svc, _tmp) = service().await;
    let id = create_fresh(
        &svc,
        "tool-native",
        "search_nodes",
        json!({
            "handler": "search_nodes",
            "description": "Search nodes by keyword",
            "parameter_schema": { "type": "object", "properties": {} },
        }),
    )
    .await;

    svc.update_node(
        &id,
        version(&svc, &id).await,
        NodeUpdate::new().with_properties(json!({ "description": "Find notes by meaning" })),
    )
    .await
    .unwrap();

    assert!(becomes_stale(&svc, &id).await);
}

/// `max_iterations` is not in a skill's embedded text. The version-checked
/// path's decision is read through the comparison it makes; the synchronous
/// paths would have marked the row by the time they return.
#[tokio::test]
async fn update_of_a_property_the_skill_does_not_embed_leaves_it_fresh() {
    let (svc, _tmp) = service().await;
    let id = skill(&svc).await;
    let patch = |n: u32| NodeUpdate::new().with_properties(json!({ "max_iterations": n }));

    let before = svc.get_node(&id).await.unwrap().unwrap();
    svc.update_node(&id, before.version, patch(7))
        .await
        .unwrap();
    let after = svc.get_node(&id).await.unwrap().unwrap();
    assert_ne!(before.properties, after.properties, "the patch landed");
    assert!(!svc.update_changes_embedded_text(&before, &after).await);

    svc.update_node_unchecked(&id, patch(8)).await.unwrap();
    let inner = svc.clone();
    let target = id.clone();
    svc.with_transaction(move |tx| {
        Box::pin(async move {
            inner
                .update_node_in_tx(tx, &target, patch(9))
                .await
                .map(|_| ())
        })
    })
    .await
    .unwrap();

    // Long enough for a task the first update spawned to have landed.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!is_stale(&svc, &id).await);
}
