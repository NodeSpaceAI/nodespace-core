//! What a hierarchy write announces, as a client holding a page needs it: an
//! edge the client does not hold arrives as a creation, a position change on
//! an edge it holds as an update, a replaced edge as a deletion, and a tree
//! read names the same order keys the events do.

use super::*;
use crate::db::events::{DomainEvent, EventEnvelope};
use crate::db::SqliteStore;
use crate::services::InsertPosition;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::broadcast::Receiver;

async fn test_service() -> (Arc<NodeService>, TempDir) {
    let temp_dir = TempDir::new().unwrap();
    let mut store = Arc::new(
        SqliteStore::new(temp_dir.path().join("test.db"))
            .await
            .unwrap(),
    );
    let service = Arc::new(NodeService::new(&mut store).await.unwrap());
    (service, temp_dir)
}

async fn text(service: &NodeService, content: &str, parent: Option<&str>) -> String {
    let id = service
        .create_node(Node::new(
            "text".to_string(),
            content.to_string(),
            json!({}),
        ))
        .await
        .unwrap();
    if let Some(parent) = parent {
        service
            .create_parent_edge(&id, parent, InsertPosition::End)
            .await
            .unwrap();
    }
    id
}

async fn version(service: &NodeService, id: &str) -> i64 {
    service.get_node(id).await.unwrap().unwrap().version
}

/// `(kind, parent, child)` for every `has_child` event waiting on `rx`.
fn edge_events(rx: &mut Receiver<EventEnvelope>) -> Vec<(&'static str, String, String)> {
    let bare = |id: &str| id.strip_prefix("node:").unwrap_or(id).to_string();
    let mut seen = Vec::new();
    while let Ok(envelope) = rx.try_recv() {
        match envelope.event {
            DomainEvent::RelationshipCreated { relationship }
                if relationship.relationship_type == "has_child" =>
            {
                seen.push((
                    "created",
                    bare(&relationship.from_id),
                    bare(&relationship.to_id),
                ));
            }
            DomainEvent::RelationshipUpdated { relationship }
                if relationship.relationship_type == "has_child" =>
            {
                seen.push((
                    "updated",
                    bare(&relationship.from_id),
                    bare(&relationship.to_id),
                ));
            }
            DomainEvent::RelationshipDeleted {
                from_id,
                to_id,
                relationship_type,
                ..
            } if relationship_type == "has_child" => {
                seen.push(("deleted", bare(&from_id), bare(&to_id)));
            }
            _ => {}
        }
    }
    seen
}

#[tokio::test]
async fn a_move_to_a_new_parent_announces_a_new_edge_and_the_replaced_one() {
    let (service, _temp) = test_service().await;
    let page = text(&service, "page", None).await;
    let item = text(&service, "item", Some(&page)).await;
    let heading = text(&service, "heading", Some(&page)).await;

    let mut rx = service.subscribe_to_events();
    let v = version(&service, &item).await;
    service
        .move_node(&item, v, Some(&heading), InsertPosition::End)
        .await
        .unwrap();

    assert_eq!(
        edge_events(&mut rx),
        vec![
            ("created", heading.clone(), item.clone()),
            ("deleted", page.clone(), item.clone()),
        ]
    );
}

#[tokio::test]
async fn a_root_moved_under_a_parent_announces_a_new_edge() {
    let (service, _temp) = test_service().await;
    let page = text(&service, "page", None).await;
    let loose = text(&service, "loose", None).await;

    let mut rx = service.subscribe_to_events();
    let v = version(&service, &loose).await;
    service
        .move_node(&loose, v, Some(&page), InsertPosition::End)
        .await
        .unwrap();

    assert_eq!(edge_events(&mut rx), vec![("created", page, loose)]);
}

#[tokio::test]
async fn a_move_within_the_same_parent_announces_an_update() {
    let (service, _temp) = test_service().await;
    let page = text(&service, "page", None).await;
    let first = text(&service, "first", Some(&page)).await;
    text(&service, "second", Some(&page)).await;

    let mut rx = service.subscribe_to_events();
    let v = version(&service, &first).await;
    service
        .move_node(&first, v, Some(&page), InsertPosition::End)
        .await
        .unwrap();

    assert_eq!(edge_events(&mut rx), vec![("updated", page, first)]);
}

#[tokio::test]
async fn placing_a_child_already_under_the_parent_announces_an_update() {
    let (service, _temp) = test_service().await;
    let page = text(&service, "page", None).await;
    let first = text(&service, "first", Some(&page)).await;
    let second = text(&service, "second", Some(&page)).await;

    let mut rx = service.subscribe_to_events();
    service
        .create_parent_edge(&first, &page, InsertPosition::After(&second))
        .await
        .unwrap();

    assert_eq!(edge_events(&mut rx), vec![("updated", page, first)]);
}

#[tokio::test]
async fn placing_a_child_under_a_new_parent_announces_the_new_edge_and_the_replaced_one() {
    let (service, _temp) = test_service().await;
    let page = text(&service, "page", None).await;
    let item = text(&service, "item", Some(&page)).await;
    let heading = text(&service, "heading", Some(&page)).await;

    let mut rx = service.subscribe_to_events();
    service
        .create_parent_edge(&item, &heading, InsertPosition::End)
        .await
        .unwrap();

    assert_eq!(
        edge_events(&mut rx),
        vec![
            ("created", heading.clone(), item.clone()),
            ("deleted", page.clone(), item.clone()),
        ]
    );
}

#[tokio::test]
async fn a_batch_move_announces_each_new_edge_and_each_replaced_one() {
    let (service, _temp) = test_service().await;
    let page = text(&service, "page", None).await;
    let a = text(&service, "a", Some(&page)).await;
    let b = text(&service, "b", Some(&page)).await;
    let heading = text(&service, "heading", Some(&page)).await;
    let batch = vec![
        (a.clone(), version(&service, &a).await),
        (b.clone(), version(&service, &b).await),
    ];

    let mut rx = service.subscribe_to_events();
    service
        .move_children_to_parent(&heading, &batch)
        .await
        .unwrap();

    assert_eq!(
        edge_events(&mut rx),
        vec![
            ("created", heading.clone(), a.clone()),
            ("deleted", page.clone(), a.clone()),
            ("created", heading.clone(), b.clone()),
            ("deleted", page.clone(), b.clone()),
        ]
    );
}

fn row(
    id: &str,
    parent: Option<&str>,
    order: f64,
) -> (
    String,
    String,
    String,
    Option<String>,
    f64,
    serde_json::Value,
) {
    (
        id.to_string(),
        "text".to_string(),
        id.to_string(),
        parent.map(str::to_string),
        order,
        json!({}),
    )
}

const SECTION: &str = "0b8f0c6e-6d0a-4b57-9d4e-5a4e0f1c2a01";
const LINE: &str = "0b8f0c6e-6d0a-4b57-9d4e-5a4e0f1c2a02";
const DOCUMENT: &str = "0b8f0c6e-6d0a-4b57-9d4e-5a4e0f1c2a03";
const BODY: &str = "0b8f0c6e-6d0a-4b57-9d4e-5a4e0f1c2a04";

#[tokio::test]
async fn a_bulk_insert_under_an_existing_node_announces_only_the_edges_that_attach_it() {
    let (service, _temp) = test_service().await;
    let page = text(&service, "page", None).await;

    let mut rx = service.subscribe_to_events();
    service
        .bulk_create_hierarchy(vec![
            row(SECTION, Some(&page), 7.0),
            row(LINE, Some(SECTION), 1.0),
        ])
        .await
        .unwrap();

    // What is nested in the attached row is read by whoever is shown it.
    assert_eq!(
        edge_events(&mut rx),
        vec![("created", page.clone(), SECTION.to_string())]
    );
}

#[tokio::test]
async fn a_bulk_insert_of_a_new_tree_announces_no_edges() {
    let (service, _temp) = test_service().await;

    let mut rx = service.subscribe_to_events();
    service
        .bulk_create_hierarchy(vec![
            row(DOCUMENT, None, 1.0),
            row(BODY, Some(DOCUMENT), 1.0),
        ])
        .await
        .unwrap();

    assert_eq!(edge_events(&mut rx), vec![]);
}

#[tokio::test]
async fn a_tree_read_names_each_childs_stored_order_key() {
    let (service, _temp) = test_service().await;
    let page = text(&service, "page", None).await;
    let a = text(&service, "a", Some(&page)).await;
    let b = text(&service, "b", Some(&page)).await;
    let nested = text(&service, "nested", Some(&a)).await;
    // Moving the last child first gives keys that are not positions 1..n.
    let v = version(&service, &b).await;
    service
        .move_node(&b, v, Some(&page), InsertPosition::Beginning)
        .await
        .unwrap();

    let tree = service.get_children_tree(&page).await.unwrap();

    assert!(tree.get("siblingOrder").is_none(), "the root has no edge");
    let children = tree["children"].as_array().unwrap();
    assert_eq!(children[0]["id"], json!(b));
    assert_eq!(children[1]["id"], json!(a));
    for (child, parent) in [
        (&children[0], &page),
        (&children[1], &page),
        (&children[1]["children"][0], &a),
    ] {
        let id = child["id"].as_str().unwrap();
        let stored = service
            .store
            .get_subtree_with_relationships(parent)
            .await
            .unwrap()
            .1
            .into_iter()
            .find(|rel| rel.out_node == id)
            .unwrap()
            .order();
        assert_eq!(child["siblingOrder"], json!(stored), "child {id}");
    }
    assert_eq!(children[1]["children"][0]["id"], json!(nested));
    assert_ne!(
        children[0]["siblingOrder"],
        json!(1.0),
        "the moved child's key is not its position"
    );
}
