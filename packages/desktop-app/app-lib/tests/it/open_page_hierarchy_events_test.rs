//! What a window holding a page receives when another client rearranges it:
//! the production watcher against a real daemon. The page adds an edge only
//! from `relationship:created` and re-sorts one it holds from
//! `relationship:updated`, comparing the order key with the keys its tree read
//! named, so both have to cross this seam.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use nodespace_app_lib::commands::nodes::{
    create_node, get_children_tree, move_node, CreateNodeInput, InsertPositionInput,
};
use nodespace_app_lib::watcher;
use nodespace_app_test_support::{
    hold_connect_mutex_and_socket_env, SpawnedDaemon, TauriTestApp, DAEMON_CONNECT_TIMEOUT,
};
use serde_json::{json, Value};
use tauri::Listener;
use tokio_util::sync::CancellationToken;

/// `(event name, parent, child, order)` of every `has_child` event seen.
type Seen = Arc<Mutex<Vec<(String, String, String, Option<f64>)>>>;

fn text_input(id: &str, parent_id: Option<&str>) -> CreateNodeInput {
    CreateNodeInput {
        id: id.to_string(),
        node_type: "text".to_string(),
        content: id.to_string(),
        parent_id: parent_id.map(str::to_string),
        insert_position: None,
        properties: json!({}),
        collection_id: None,
        compare_skills: false,
    }
}

async fn wait_for_events(seen: &Seen, count: usize) -> Vec<(String, String, String, Option<f64>)> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        {
            let mut seen = seen.lock().unwrap();
            if seen.len() >= count {
                return std::mem::take(&mut *seen);
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {count} events; saw {:?}",
            seen.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn child_ids_and_orders(tree: &Value) -> Vec<(String, f64)> {
    tree["children"]
        .as_array()
        .expect("children")
        .iter()
        .map(|c| {
            (
                c["id"].as_str().expect("id").to_string(),
                c["siblingOrder"].as_f64().expect("siblingOrder"),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_page_holding_window_learns_of_moves_and_reorders_by_another_client() {
    let daemon = SpawnedDaemon::spawn();
    let window = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let other = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = window.client_state();
    let handle = window.handle();
    let _socket_guard = hold_connect_mutex_and_socket_env(&daemon).await;

    let page = uuid::Uuid::new_v4().to_string();
    let heading = uuid::Uuid::new_v4().to_string();
    let items: Vec<String> = (0..3).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    create_node(other.client_state(), text_input(&page, None))
        .await
        .expect("create page");
    for id in &items {
        create_node(other.client_state(), text_input(id, Some(&page)))
            .await
            .expect("create item");
    }

    let seen: Seen = Arc::default();
    for name in [
        "relationship:created",
        "relationship:updated",
        "relationship:deleted",
    ] {
        let seen = seen.clone();
        handle.listen(name, move |event| {
            let v: Value = serde_json::from_str(event.payload()).expect("event payload");
            if v["relationshipType"] == "has_child" {
                let bare = |key: &str| {
                    let id = v[key].as_str().expect("endpoint");
                    id.strip_prefix("node:").unwrap_or(id).to_string()
                };
                seen.lock().unwrap().push((
                    name.to_string(),
                    bare("fromId"),
                    bare("toId"),
                    v["properties"]["order"].as_f64(),
                ));
            }
        });
    }
    let cancel_token = CancellationToken::new();
    let watcher_handle = tokio::spawn(watcher::run(
        handle.clone(),
        (*state).clone(),
        cancel_token.child_token(),
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Reorder: the last item goes first. Its announced key places it ahead of
    // the keys a tree read gives its siblings.
    move_node(
        other.client_state(),
        items[2].clone(),
        1,
        Some(page.clone()),
        Some(InsertPositionInput::Beginning),
    )
    .await
    .expect("reorder");
    let reorder = wait_for_events(&seen, 1).await;
    let tree = get_children_tree(state.clone(), page.clone())
        .await
        .expect("tree");
    let stored = child_ids_and_orders(&tree);
    assert_eq!(stored[0].0, items[2]);
    assert_eq!(
        reorder,
        vec![(
            "relationship:updated".to_string(),
            page.clone(),
            items[2].clone(),
            Some(stored[0].1),
        )]
    );

    // A heading is added and an item moved under it: a new edge, then the
    // removal of the old one.
    create_node(other.client_state(), text_input(&heading, Some(&page)))
        .await
        .expect("create heading");
    wait_for_events(&seen, 1).await;
    move_node(
        other.client_state(),
        items[0].clone(),
        1,
        Some(heading.clone()),
        None,
    )
    .await
    .expect("move under heading");
    let moved = wait_for_events(&seen, 2).await;
    let tree = get_children_tree(state.clone(), heading.clone())
        .await
        .expect("tree");
    assert_eq!(
        moved,
        vec![
            (
                "relationship:created".to_string(),
                heading.clone(),
                items[0].clone(),
                Some(child_ids_and_orders(&tree)[0].1),
            ),
            (
                "relationship:deleted".to_string(),
                page.clone(),
                items[0].clone(),
                None,
            ),
        ]
    );

    cancel_token.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), watcher_handle).await;
}
