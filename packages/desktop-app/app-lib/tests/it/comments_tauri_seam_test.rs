//! The comment commands through the real Tauri command layer: each
//! `#[tauri::command]` handler → `GrpcClient` → gRPC → a real headless
//! `nodespaced` → real SQLite.

use nodespace_app_lib::commands::comments::{
    create_comment, delete_comment, delete_merged_node, edit_comment, get_comment_target,
    get_highlights, get_root_comments, reply_to_comment,
};
use nodespace_app_lib::commands::nodes::{create_node, get_node, CreateNodeInput};
use nodespace_app_lib::services::GrpcClient;
use nodespace_app_lib::types::CommentRange;
use nodespace_app_test_support::{SpawnedDaemon, TauriTestApp, DAEMON_CONNECT_TIMEOUT};
use serde_json::json;
use tauri::State;

/// Create a text node, under `parent` when given, after its other children.
async fn text(state: &State<'_, GrpcClient>, content: &str, parent: Option<&str>) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    let input: CreateNodeInput = serde_json::from_value(json!({
        "id": id,
        "nodeType": "text",
        "content": content,
        "parentId": parent,
        "insertPosition": parent.map(|_| json!({"type": "end"})),
        "properties": {},
    }))
    .expect("a valid create input");
    create_node(state.clone(), input)
        .await
        .expect("create_node failed");
    id
}

async fn version(state: &State<'_, GrpcClient>, id: &str) -> i64 {
    get_node(state.clone(), id.to_string())
        .await
        .expect("get_node failed")
        .expect("node should exist")["version"]
        .as_i64()
        .expect("a version")
}

async fn comment(state: &State<'_, GrpcClient>, target: &str, content: &str) -> String {
    create_comment(state.clone(), target.to_string(), content.to_string(), None)
        .await
        .expect("create_comment failed")
        .id
}

#[tokio::test]
async fn a_pages_comments_come_root_first_in_outline_order_naming_their_node() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();

    let root = text(&state, "the page", None).await;
    let first = text(&state, "first child", Some(&root)).await;
    let grandchild = text(&state, "under the first", Some(&first)).await;
    let second = text(&state, "second child", Some(&root)).await;
    let elsewhere = text(&state, "another page", None).await;

    // Written latest-node first, so creation order is the reverse of the
    // outline's.
    let on_second = comment(&state, &second, "on the second").await;
    let on_grandchild = comment(&state, &grandchild, "on the grandchild").await;
    let on_first = comment(&state, &first, "on the first").await;
    let on_root = comment(&state, &root, "on the page").await;
    comment(&state, &elsewhere, "elsewhere").await;

    let threads = get_root_comments(state.clone(), root.clone())
        .await
        .expect("get_root_comments failed");
    let found: Vec<(String, String)> = threads
        .iter()
        .map(|t| (t.comment.id.clone(), t.target_id.clone()))
        .collect();
    assert_eq!(
        found,
        vec![
            (on_root, root),
            (on_first, first),
            (on_grandchild, grandchild),
            (on_second, second),
        ]
    );
    let wire = serde_json::to_value(&threads[0]).unwrap();
    assert!(wire.get("targetId").is_some(), "camelCase on the wire");
}

/// A comment on a selection is written with its start, end and quote in one
/// command and stored widened to whole formatting units; the node's
/// highlights come back with its displayed text, in camel case.
#[tokio::test]
async fn a_selection_is_commented_on_and_its_highlight_read_back() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let node = text(&state, "meet **two-factor** desk", None).await;

    // "meet two-factor desk": the selection "meet two" ends inside the bold.
    let selection = CommentRange {
        start: 0,
        end: 8,
        quote: "meet two".to_string(),
    };
    let created = create_comment(
        state.clone(),
        node.clone(),
        "Why?".to_string(),
        Some(selection),
    )
    .await
    .expect("create_comment failed");

    let found = get_highlights(state.clone(), node.clone())
        .await
        .expect("get_highlights failed");
    assert_eq!(
        found.displayed_text.as_deref(),
        Some("meet two-factor desk")
    );
    assert_eq!(found.highlights.len(), 1);
    assert_eq!(found.highlights[0].comment_id, created.id);
    let widened = CommentRange {
        start: 0,
        end: 15,
        quote: "meet two-factor".to_string(),
    };
    assert_eq!(found.highlights[0].range, widened);
    assert_eq!(found.highlights[0].highlight.as_ref(), Some(&widened));
    let wire = serde_json::to_value(&found).unwrap();
    assert!(wire.get("displayedText").is_some(), "camelCase on the wire");
}

#[tokio::test]
async fn comments_and_replies_are_written_edited_and_deleted() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let page = text(&state, "commented on", None).await;

    let created = create_comment(state.clone(), page.clone(), "Looks right".to_string(), None)
        .await
        .expect("create_comment failed");
    assert_eq!(created.node_type, "comment");
    let reply = reply_to_comment(state.clone(), created.id.clone(), "Agreed".to_string())
        .await
        .expect("reply_to_comment failed");
    assert_eq!(reply.node_type, "comment-reply");

    let edited = edit_comment(
        state.clone(),
        created.id.clone(),
        "Looks right now".to_string(),
        Some(created.version),
    )
    .await
    .expect("edit_comment failed");
    assert_eq!(edited.content, "Looks right now");
    assert_eq!(edited.version, created.version + 1);
    let stale = edit_comment(
        state.clone(),
        created.id.clone(),
        "late".to_string(),
        Some(created.version),
    )
    .await
    .expect_err("an edit at a stale version is refused");
    assert_eq!(stale.code, "VERSION_CONFLICT", "{stale:?}");

    let threads = get_root_comments(state.clone(), page.clone())
        .await
        .expect("get_root_comments failed");
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].comment.content, "Looks right now");
    assert_eq!(threads[0].replies[0].id, reply.id);

    let deleted = delete_comment(state.clone(), created.id.clone(), Some(edited.version))
        .await
        .expect("delete_comment failed");
    assert_eq!(deleted.id, created.id);
    assert_eq!(deleted.deleted_count, 2, "the comment and its reply");
    assert!(get_root_comments(state.clone(), page)
        .await
        .expect("get_root_comments failed")
        .is_empty());
}

#[tokio::test]
async fn a_comment_and_a_reply_lead_to_the_comment_and_its_node() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let page = text(&state, "commented on", None).await;
    let on_page = comment(&state, &page, "a note").await;
    let reply = reply_to_comment(state.clone(), on_page.clone(), "a reply".to_string())
        .await
        .expect("reply_to_comment failed");

    for id in [&on_page, &reply.id] {
        let target = get_comment_target(state.clone(), id.clone())
            .await
            .expect("get_comment_target failed");
        assert_eq!(target.comment_id, on_page);
        assert_eq!(target.target_id, page);
    }
    let refused = get_comment_target(state.clone(), page.clone())
        .await
        .expect_err("a node that is not a comment has no comment target");
    assert_eq!(refused.code, "INVALID_ARGUMENT", "{refused:?}");
}

#[tokio::test]
async fn deleting_a_merged_node_moves_its_comments_to_the_survivor() {
    let daemon = SpawnedDaemon::spawn();
    let harness = TauriTestApp::connect(&daemon, DAEMON_CONNECT_TIMEOUT).await;
    let state = harness.client_state();
    let page = text(&state, "the page", None).await;
    let survivor = text(&state, "kept", Some(&page)).await;
    let merged = text(&state, "merged", Some(&page)).await;
    let on_merged = comment(&state, &merged, "moves with the merge").await;

    let result = delete_merged_node(
        state.clone(),
        merged.clone(),
        version(&state, &merged).await,
        survivor.clone(),
    )
    .await
    .expect("delete_merged_node failed");
    assert!(result.existed);
    assert_eq!(result.deleted_count, 1);
    assert!(get_node(state.clone(), merged)
        .await
        .expect("get_node failed")
        .is_none());

    let threads = get_root_comments(state.clone(), page)
        .await
        .expect("get_root_comments failed");
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].comment.id, on_merged);
    assert_eq!(threads[0].target_id, survivor);
}
