//! What a node merge announces, as a client holding a page needs it: the
//! survivor's merged properties, every edge the merge re-points or drops, and
//! the loser's archiving, all after commit. A client that applies the events
//! to the tree it holds ends up with the tree the database holds.

use super::*;
use crate::db::events::{DomainEvent, EventEnvelope};
use crate::db::SqliteStore;
use crate::services::InsertPosition;
use serde_json::json;
use std::collections::HashMap;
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

async fn node(
    service: &NodeService,
    node_type: &str,
    props: Value,
    parent: Option<&str>,
) -> String {
    let id = service
        .create_node(Node::new(node_type.to_string(), String::new(), props))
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

async fn text(service: &NodeService, parent: Option<&str>) -> String {
    node(service, "text", json!({}), parent).await
}

fn bare(id: &str) -> String {
    id.strip_prefix("node:").unwrap_or(id).to_string()
}

fn drain(rx: &mut Receiver<EventEnvelope>) -> Vec<DomainEvent> {
    let mut events = Vec::new();
    while let Ok(envelope) = rx.try_recv() {
        events.push(envelope.event);
    }
    events
}

/// `(kind, type, from, to)` for every relationship event, in order.
fn edge_events(events: &[DomainEvent]) -> Vec<(&'static str, String, String, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            DomainEvent::RelationshipCreated { relationship } => Some((
                "created",
                relationship.relationship_type.clone(),
                bare(&relationship.from_id),
                bare(&relationship.to_id),
            )),
            DomainEvent::RelationshipUpdated { relationship } => Some((
                "updated",
                relationship.relationship_type.clone(),
                bare(&relationship.from_id),
                bare(&relationship.to_id),
            )),
            DomainEvent::RelationshipDeleted {
                from_id,
                to_id,
                relationship_type,
                ..
            } => Some((
                "deleted",
                relationship_type.clone(),
                bare(from_id),
                bare(to_id),
            )),
            _ => None,
        })
        .collect()
}

fn updated_node<'a>(events: &'a [DomainEvent], id: &str) -> Option<&'a Node> {
    events.iter().rev().find_map(|event| match event {
        DomainEvent::NodeUpdated { node_id, node, .. } if node_id == id => Some(node),
        _ => None,
    })
}

/// A page's tree as a client builds it from `has_child` events alone: each
/// child's parent and order key.
#[derive(Default)]
struct EventTree(HashMap<String, (String, f64)>);

impl EventTree {
    fn apply(&mut self, events: &[DomainEvent]) {
        for event in events {
            match event {
                DomainEvent::RelationshipCreated { relationship }
                | DomainEvent::RelationshipUpdated { relationship }
                    if relationship.relationship_type == "has_child" =>
                {
                    let order = relationship.properties["order"].as_f64().unwrap();
                    self.0.insert(
                        bare(&relationship.to_id),
                        (bare(&relationship.from_id), order),
                    );
                }
                DomainEvent::RelationshipDeleted {
                    from_id,
                    to_id,
                    relationship_type,
                    ..
                // A stale delete, for an edge the child already left, is a
                // no-op, as the client's tree treats it.
                } if relationship_type == "has_child"
                    && self.0.get(&bare(to_id)).map(|(p, _)| p) == Some(&bare(from_id)) =>
                {
                    self.0.remove(&bare(to_id));
                }
                _ => {}
            }
        }
    }

    fn children(&self, parent: &str) -> Vec<String> {
        let mut children: Vec<(&String, f64)> = self
            .0
            .iter()
            .filter(|(_, (p, _))| p == parent)
            .map(|(child, (_, order))| (child, *order))
            .collect();
        children.sort_by(|a, b| a.1.total_cmp(&b.1));
        children.into_iter().map(|(c, _)| c.clone()).collect()
    }
}

async fn stored_children(service: &NodeService, parent: &str) -> Vec<String> {
    service
        .get_children(parent)
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.id)
        .collect()
}

/// The case the issue was seen with: a node with a child merged into its
/// sibling. The child moves under the survivor, the loser leaves the page and
/// is announced archived.
#[tokio::test]
async fn merging_a_node_into_its_sibling_announces_the_moved_child_and_the_loser_leaving() {
    let (service, _temp) = test_service().await;
    let page = text(&service, None).await;
    let loser = text(&service, Some(&page)).await;
    let survivor = text(&service, Some(&page)).await;
    let child = text(&service, Some(&loser)).await;

    let mut rx = service.subscribe_to_events();
    service.merge_nodes(&survivor, &loser, None).await.unwrap();
    let events = drain(&mut rx);

    assert_eq!(
        edge_events(&events),
        vec![
            (
                "created",
                "has_child".into(),
                survivor.clone(),
                child.clone()
            ),
            ("deleted", "has_child".into(), loser.clone(), child.clone()),
            ("deleted", "has_child".into(), page.clone(), loser.clone()),
        ]
    );
    let archived = updated_node(&events, &loser).expect("the loser's archiving is announced");
    assert!(!crate::governance::participates(archived));
}

/// Applying the merge's events to the tree a client built from earlier
/// events gives the stored tree, in the stored order, under every parent the
/// merge touched. The loser's children follow the survivor's own, in their
/// order: keeping their keys would tie them with the survivor's children,
/// leaving no stored order to show.
#[tokio::test]
async fn a_tree_built_from_the_events_matches_the_stored_tree_after_a_merge() {
    let (service, _temp) = test_service().await;
    let mut rx = service.subscribe_to_events();
    let page = text(&service, None).await;
    let survivor = text(&service, None).await;
    let loser = text(&service, Some(&page)).await;
    let other = text(&service, Some(&page)).await;
    let mut own = Vec::new();
    let mut moved = Vec::new();
    for _ in 0..2 {
        own.push(text(&service, Some(&survivor)).await);
        moved.push(text(&service, Some(&loser)).await);
    }
    let mut tree = EventTree::default();
    tree.apply(&drain(&mut rx));

    service.merge_nodes(&survivor, &loser, None).await.unwrap();
    tree.apply(&drain(&mut rx));

    for parent in [&page, &survivor, &loser, &other] {
        assert_eq!(
            tree.children(parent),
            stored_children(&service, parent).await,
            "children of {parent}"
        );
    }
    let expected: Vec<String> = own.iter().chain(&moved).cloned().collect();
    assert_eq!(stored_children(&service, &survivor).await, expected);
    // The root survivor took the loser's place on the page.
    assert_eq!(tree.0.get(&survivor).map(|(p, _)| p), Some(&page));
    assert!(!tree.0.contains_key(&loser));
}

/// A merge that copies properties onto the survivor announces its new
/// version with what changed.
#[tokio::test]
async fn a_merge_announces_the_survivors_merged_properties() {
    let (service, _temp) = test_service().await;
    let survivor = node(
        &service,
        "person",
        json!({"person": {"first_name": "Ada"}}),
        None,
    )
    .await;
    let loser = node(
        &service,
        "person",
        json!({"person": {"first_name": "Ada", "last_name": "Lovelace"}}),
        None,
    )
    .await;
    let mut rx = service.subscribe_to_events();

    service.merge_nodes(&survivor, &loser, None).await.unwrap();
    let events = drain(&mut rx);

    let stored = service.get_node(&survivor).await.unwrap().unwrap();
    let announced = updated_node(&events, &survivor).expect("the survivor's change is announced");
    assert_eq!(announced.version, stored.version);
    assert_eq!(announced.properties, stored.properties);
    let changed = events
        .iter()
        .find_map(|event| match event {
            DomainEvent::NodeUpdated {
                node_id,
                changed_properties,
                ..
            } if node_id == &survivor => Some(changed_properties.clone()),
            _ => None,
        })
        .unwrap();
    assert!(
        changed.iter().any(|c| c.key.contains("last_name")),
        "changed: {changed:?}"
    );
}

/// An edge other than `has_child` is announced under its row id: removed from
/// the loser, then added on the survivor.
#[tokio::test]
async fn a_merge_announces_a_repointed_link_under_its_row_id() {
    let (service, _temp) = test_service().await;
    let survivor = text(&service, None).await;
    let loser = text(&service, None).await;
    let note = text(&service, None).await;
    service.create_mention(&note, &loser).await.unwrap();
    let mut rx = service.subscribe_to_events();

    service.merge_nodes(&survivor, &loser, None).await.unwrap();
    let events = drain(&mut rx);

    assert_eq!(
        edge_events(&events),
        vec![
            ("deleted", "mentions".into(), note.clone(), loser.clone()),
            ("created", "mentions".into(), note.clone(), survivor.clone()),
        ]
    );
    let ids: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            DomainEvent::RelationshipCreated { relationship } => Some(relationship.id.as_str()),
            DomainEvent::RelationshipDeleted { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(ids[0], ids[1]);
}

/// A merge that fails after its edges were re-pointed (here, closing a
/// conflict record that does not exist) rolls back and announces nothing:
/// the events wait for the commit.
#[tokio::test]
async fn a_merge_that_rolls_back_announces_nothing() {
    let (service, _temp) = test_service().await;
    let page = text(&service, None).await;
    let loser = text(&service, Some(&page)).await;
    let survivor = text(&service, Some(&page)).await;
    text(&service, Some(&loser)).await;
    let mut rx = service.subscribe_to_events();

    service
        .merge_nodes(&survivor, &loser, Some("no-such-conflict"))
        .await
        .expect_err("the conflict record does not exist");

    assert!(drain(&mut rx).is_empty());
    assert!(crate::governance::participates(
        &service.get_node(&loser).await.unwrap().unwrap()
    ));
}

/// A survivor that is the loser's parent: the edge between them is dropped,
/// and the loser's children follow the survivor's other children rather than
/// sorting by the loser's own place among them.
#[tokio::test]
async fn merging_a_child_into_its_parent_places_its_children_last() {
    let (service, _temp) = test_service().await;
    let mut rx = service.subscribe_to_events();
    let survivor = text(&service, None).await;
    let loser = text(&service, Some(&survivor)).await;
    let sibling = text(&service, Some(&survivor)).await;
    let moved = text(&service, Some(&loser)).await;
    let mut tree = EventTree::default();
    tree.apply(&drain(&mut rx));

    service.merge_nodes(&survivor, &loser, None).await.unwrap();
    tree.apply(&drain(&mut rx));

    assert_eq!(
        stored_children(&service, &survivor).await,
        vec![sibling.clone(), moved.clone()]
    );
    assert_eq!(tree.children(&survivor), vec![sibling, moved]);
    assert!(!tree.0.contains_key(&loser));
}

/// A survivor that is the loser's direct child takes the loser's place, and
/// the loser's other children follow it.
#[tokio::test]
async fn merging_a_parent_into_its_child_places_the_other_children_under_it() {
    let (service, _temp) = test_service().await;
    let mut rx = service.subscribe_to_events();
    let page = text(&service, None).await;
    let loser = text(&service, Some(&page)).await;
    let survivor = text(&service, Some(&loser)).await;
    let own = text(&service, Some(&survivor)).await;
    let other = text(&service, Some(&loser)).await;
    let mut tree = EventTree::default();
    tree.apply(&drain(&mut rx));

    service.merge_nodes(&survivor, &loser, None).await.unwrap();
    tree.apply(&drain(&mut rx));

    for parent in [&page, &survivor, &loser] {
        assert_eq!(
            tree.children(parent),
            stored_children(&service, parent).await,
            "children of {parent}"
        );
    }
    assert_eq!(stored_children(&service, &survivor).await, vec![own, other]);
    assert_eq!(stored_children(&service, &page).await, vec![survivor]);
}

/// A re-pointed edge that breaks a `cardinality: one` declaration is evicted
/// in the same merge: it is announced created on the survivor, then deleted
/// under the same row id, so a consumer that keys edges by id drops it.
#[tokio::test]
async fn an_edge_evicted_for_cardinality_is_announced_deleted_after_its_repoint() {
    let (service, _temp) = test_service().await;
    for (id, name) in [("widget", "Widget"), ("gadget", "Gadget")] {
        service
            .store()
            .create_node(
                Node::new_with_id(
                    id.to_string(),
                    "schema".to_string(),
                    name.to_string(),
                    json!({ "fields": [] }),
                ),
                None,
                None,
            )
            .await
            .unwrap();
    }
    let declarations: Vec<crate::models::schema::SchemaRelationship> =
        serde_json::from_value(json!([{
            "name": "primary_widget",
            "targetType": "widget",
            "direction": "out",
            "cardinality": "one",
            "reverseName": "gadgets",
            "reverseCardinality": "many"
        }]))
        .unwrap();
    service
        .set_schema_relationships("gadget", &declarations)
        .await
        .unwrap();
    let survivor = node(&service, "gadget", json!({}), None).await;
    let loser = node(&service, "gadget", json!({}), None).await;
    let kept = node(&service, "widget", json!({}), None).await;
    let evicted = node(&service, "widget", json!({}), None).await;
    for (from, to) in [(&survivor, &kept), (&loser, &evicted)] {
        service
            .create_relationship(from, "primary_widget", to, json!({}))
            .await
            .unwrap();
    }
    let mut rx = service.subscribe_to_events();

    let outcome = service.merge_nodes(&survivor, &loser, None).await.unwrap();
    let events = drain(&mut rx);

    assert_eq!(outcome.edges_dropped, 1, "{outcome:?}");
    let widget_events: Vec<(&str, String, String)> = events
        .iter()
        .filter_map(|event| match event {
            DomainEvent::RelationshipCreated { relationship }
                if relationship.relationship_type == "primary_widget" =>
            {
                Some((
                    "created",
                    relationship.id.clone(),
                    bare(&relationship.from_id),
                ))
            }
            DomainEvent::RelationshipDeleted {
                id,
                from_id,
                relationship_type,
                ..
            } if relationship_type == "primary_widget" => {
                Some(("deleted", id.clone(), bare(from_id)))
            }
            _ => None,
        })
        .collect();
    let kinds: Vec<(&str, String)> = widget_events
        .iter()
        .map(|(kind, _, from)| (*kind, from.clone()))
        .collect();
    assert_eq!(
        kinds,
        vec![
            ("deleted", loser.clone()),
            ("created", survivor.clone()),
            ("deleted", survivor.clone()),
        ]
    );
    assert!(
        widget_events
            .iter()
            .all(|(_, id, _)| id == &widget_events[0].1),
        "{widget_events:?}"
    );
}

/// A root survivor that takes the loser's parent stops being a root, and its
/// title follows: the survivor is announced with the title the merge commits.
#[tokio::test]
async fn a_survivor_that_stops_being_a_root_is_announced_with_its_new_title() {
    let (service, _temp) = test_service().await;
    let page = text(&service, None).await;
    let loser = text(&service, Some(&page)).await;
    let survivor = service
        .create_node(Node::new(
            "text".to_string(),
            "A root of its own".to_string(),
            json!({}),
        ))
        .await
        .unwrap();
    let title_before = service.get_node(&survivor).await.unwrap().unwrap().title;
    let mut rx = service.subscribe_to_events();

    service.merge_nodes(&survivor, &loser, None).await.unwrap();
    let events = drain(&mut rx);

    let stored = service.get_node(&survivor).await.unwrap().unwrap();
    assert_ne!(
        stored.title, title_before,
        "the fixture must change the title"
    );
    let announced = updated_node(&events, &survivor).expect("the survivor is announced");
    assert_eq!(announced.title, stored.title);
}
