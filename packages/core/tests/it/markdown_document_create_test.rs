//! `node_ops::create_document_node` takes a markdown document: the first line is the
//! node's title, front matter is its properties and the rest is parsed into
//! child nodes by the importer's parser.

use nodespace_core::db::SqliteStore;
use nodespace_core::markdown::prepare_nodes_from_markdown;
use nodespace_core::ops::node_ops::{create_document_node, create_node, CreateNodeInput};
use nodespace_core::ops::OpsError;
use nodespace_core::schema::handle_create_schema;
use nodespace_core::services::{InsertPositionOwned, NodeService};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::TempDir;

async fn test_service() -> (Arc<NodeService>, TempDir) {
    let temp_dir = TempDir::new().expect("tempdir creation failed");
    let mut store = Arc::new(
        SqliteStore::new(temp_dir.path().join("test.db"))
            .await
            .expect("SqliteStore init failed"),
    );
    let node_service = Arc::new(
        NodeService::new(&mut store)
            .await
            .expect("NodeService init failed"),
    );
    (node_service, temp_dir)
}

fn input(node_type: &str, content: &str) -> CreateNodeInput {
    CreateNodeInput {
        id: None,
        node_type: node_type.to_string(),
        content: content.to_string(),
        parent_id: None,
        position: InsertPositionOwned::End,
        properties: json!({}),
        collections: Vec::new(),
        collection_ids: Vec::new(),
        lifecycle_status: None,
        relationships: Vec::new(),
    }
}

/// The (type, content) of a node's children, in order.
async fn children(svc: &NodeService, id: &str) -> Vec<(String, String)> {
    svc.get_children(id)
        .await
        .unwrap()
        .into_iter()
        .map(|n| (n.node_type, n.content))
        .collect()
}

/// A stored property: where the node keeps it, under the bucket of `bucket`.
async fn property(svc: &NodeService, id: &str, bucket: &str, key: &str) -> Value {
    let node = svc.get_node(id).await.unwrap().unwrap();
    node.properties
        .get(bucket)
        .and_then(|b| b.get(key))
        .cloned()
        .unwrap_or(Value::Null)
}

const BODY: &str = "Some text.\n\n## Steps\n\n1. one\n2. two\n\n```rust\nfn main() {}\n```";

#[tokio::test]
async fn a_decision_takes_a_title_and_a_parsed_body() {
    let (svc, _tmp) = test_service().await;
    let out = create_document_node(
        &svc,
        input("decision", &format!("# Pick a store\n\n{BODY}")),
    )
    .await
    .unwrap();

    let root = svc.get_node(&out.node_id).await.unwrap().unwrap();
    assert_eq!(root.node_type, "decision");
    assert_eq!(root.content, "Pick a store");

    // The same text imported as a file gives the same children, in order.
    let expected: Vec<(String, String)> = prepare_nodes_from_markdown(BODY, Some("r".to_string()))
        .unwrap()
        .into_iter()
        .map(|n| (n.node_type, n.content))
        .collect();
    let types: Vec<&str> = expected.iter().map(|(t, _)| t.as_str()).collect();
    assert!(
        types.contains(&"header")
            && types.contains(&"ordered-list")
            && types.contains(&"code-block")
    );

    let mut stored = Vec::new();
    for child in svc.get_descendants(&out.node_id).await.unwrap() {
        stored.push((child.node_type, child.content));
    }
    assert_eq!(stored.len(), expected.len());
    for pair in &expected {
        assert!(stored.contains(pair), "missing {pair:?}");
    }
    let top: Vec<String> = children(&svc, &out.node_id)
        .await
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    assert_eq!(top[0], "text");
}

#[tokio::test]
async fn the_titles_heading_marker_is_stripped_in_every_shape() {
    let (svc, _tmp) = test_service().await;
    for first_line in ["# Title", "## Title", "###### Title", "Title"] {
        let out = create_document_node(&svc, input("spec", &format!("{first_line}\n\nbody")))
            .await
            .unwrap();
        let root = svc.get_node(&out.node_id).await.unwrap().unwrap();
        assert_eq!(root.content, "Title", "first line {first_line:?}");
        assert_eq!(
            children(&svc, &out.node_id).await,
            vec![("text".to_string(), "body".to_string())]
        );
    }
    // A setext heading is split as the importer splits it: its first line is
    // the title.
    let out = create_document_node(&svc, input("spec", "Title\n=====\n\nbody"))
        .await
        .unwrap();
    let root = svc.get_node(&out.node_id).await.unwrap().unwrap();
    assert_eq!(root.content, "Title");
}

/// What an import of `line` gives its one node: the type and content.
fn imported(line: &str) -> (String, String) {
    let nodes = prepare_nodes_from_markdown(line, None).unwrap();
    assert_eq!(nodes.len(), 1, "{line:?} is one block");
    (nodes[0].node_type.clone(), nodes[0].content.clone())
}

async fn created_as(svc: &Arc<NodeService>, node_type: &str, content: &str) -> (String, String) {
    let out = create_document_node(svc, input(node_type, content))
        .await
        .unwrap();
    let node = svc.get_node(&out.node_id).await.unwrap().unwrap();
    assert_eq!(out.node_type, node.node_type, "the result names the type");
    assert!(svc.get_children(&out.node_id).await.unwrap().is_empty());
    (node.node_type, node.content)
}

#[tokio::test]
async fn a_single_block_given_as_text_takes_the_type_an_import_gives_it() {
    let (svc, _tmp) = test_service().await;
    let lines = [
        "## Context",
        "- [ ] item",
        "- [x] done",
        "> a quote",
        "```rust\nfn a() {}\n```",
        "1. first",
        "| a | b |\n|---|---|\n| 1 | 2 |",
        "---",
        "- item",
    ];
    for line in lines {
        let expected = imported(line);
        assert_eq!(created_as(&svc, "text", line).await, expected, "{line:?}");
    }
    assert_eq!(imported("## Context").0, "header");
    assert_eq!(imported("- [ ] item").0, "checkbox");
    assert_eq!(imported("- item"), ("text".to_string(), "item".to_string()));
}

#[tokio::test]
async fn a_caller_property_reaches_the_write_for_the_node_a_single_text_block_becomes() {
    let (svc, _tmp) = test_service().await;
    // A header declares no `nope` field, so the closed type refuses it by
    // name: the caller's property was carried onto the parsed node.
    let mut request = input("text", "## Context");
    request.properties = json!({ "nope": 1 });
    let err = create_document_node(&svc, request).await.unwrap_err();
    assert!(err.to_string().contains("'nope'"), "{err}");
    assert!(err.to_string().contains("header"), "{err}");
}

#[tokio::test]
async fn a_single_text_block_with_properties_that_are_not_an_object_is_refused() {
    let (svc, _tmp) = test_service().await;
    let mut request = input("text", "## Context");
    request.properties = json!("nope");
    let err = create_document_node(&svc, request).await.unwrap_err();
    assert!(matches!(err, OpsError::InvalidParams(_)), "{err:?}");
}

#[tokio::test]
async fn a_plain_line_given_as_text_stays_text_as_given() {
    let (svc, _tmp) = test_service().await;
    assert_eq!(
        created_as(&svc, "text", "Just a line").await,
        ("text".to_string(), "Just a line".to_string())
    );
}

#[tokio::test]
async fn a_single_block_given_as_another_document_type_keeps_the_type() {
    let (svc, _tmp) = test_service().await;
    for (content, title) in [
        ("# Title", "Title"),
        ("### Deep title", "Deep title"),
        ("Just a title", "Just a title"),
        ("two lines\nof one paragraph", "two lines\nof one paragraph"),
    ] {
        for node_type in ["task", "decision", "issue"] {
            assert_eq!(
                created_as(&svc, node_type, content).await,
                (node_type.to_string(), title.to_string()),
                "{node_type} {content:?}"
            );
        }
    }
    // The first line of a document of several blocks is stored the same way.
    let out = create_document_node(&svc, input("task", "# Title\n\nbody"))
        .await
        .unwrap();
    assert_eq!(
        svc.get_node(&out.node_id).await.unwrap().unwrap().content,
        "Title"
    );
}

#[tokio::test]
async fn a_single_block_that_cannot_be_a_title_is_refused_for_a_named_record() {
    let (svc, _tmp) = test_service().await;
    for content in ["- [ ] item", "- item", "> quote", "---", "1. one"] {
        let err = create_document_node(&svc, input("task", content))
            .await
            .unwrap_err();
        assert!(matches!(err, OpsError::InvalidParams(_)), "{content:?}");
    }
}

#[tokio::test]
async fn a_single_block_given_as_a_type_that_is_not_a_document_type_is_stored_as_given() {
    let (svc, _tmp) = test_service().await;
    for (node_type, content) in [
        ("quote-block", "## not a header"),
        ("code-block", "- [ ] not a checkbox"),
        ("header", "## kept"),
    ] {
        assert_eq!(
            created_as(&svc, node_type, content).await,
            (node_type.to_string(), content.to_string())
        );
    }
}

#[tokio::test]
async fn the_markup_types_keep_multi_line_content_as_one_node() {
    let (svc, _tmp) = test_service().await;
    let cases = [
        ("code-block", "```rust\nfn a() {}\n```\n\n```\nsecond\n```"),
        ("quote-block", "> one\n\ntwo"),
        ("table", "| a | b |\n|---|---|\n| 1 | 2 |\n\nafter"),
    ];
    for (node_type, content) in cases {
        let out = create_document_node(&svc, input(node_type, content))
            .await
            .unwrap();
        let root = svc.get_node(&out.node_id).await.unwrap().unwrap();
        assert_eq!(root.content, content, "{node_type}");
        assert!(
            svc.get_children(&out.node_id).await.unwrap().is_empty(),
            "{node_type}"
        );
    }
    // A document type on the other side of the list splits the same text.
    let out = create_document_node(&svc, input("text", "one\n\ntwo"))
        .await
        .unwrap();
    assert_eq!(
        svc.get_node(&out.node_id).await.unwrap().unwrap().content,
        "one"
    );
}

#[tokio::test]
async fn a_type_named_by_a_title_template_still_rejects_content() {
    let (svc, _tmp) = test_service().await;
    let result = create_document_node(&svc, input("person", "Ann\n\nbody")).await;
    assert!(result.is_err(), "a person takes no content");
}

#[tokio::test]
async fn front_matter_sets_a_declared_field_and_an_invalid_value_creates_nothing() {
    let (svc, _tmp) = test_service().await;
    let out = create_document_node(
        &svc,
        input(
            "decision",
            "---\ndecision_status: accepted\n---\n# Pick\n\nbody",
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        property(&svc, &out.node_id, "decision", "decision_status").await,
        json!("accepted")
    );
    assert_eq!(
        svc.get_node(&out.node_id).await.unwrap().unwrap().content,
        "Pick"
    );
    assert_eq!(
        children(&svc, &out.node_id).await,
        vec![("text".to_string(), "body".to_string())]
    );
    let before = svc
        .query_nodes_by_type("decision", true)
        .await
        .unwrap()
        .len();

    let err = create_document_node(
        &svc,
        input(
            "decision",
            "---\ndecision_status: maybe\n---\n# Pick\n\nbody",
        ),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("decision_status"),
        "the field's own message: {err}"
    );
    assert_eq!(
        svc.query_nodes_by_type("decision", true)
            .await
            .unwrap()
            .len(),
        before,
        "nothing was created"
    );
    // Nor a stray body: the invalid root is rejected before any child lands.
    assert_eq!(
        svc.query_nodes_by_type("text", true).await.unwrap().len(),
        1
    );
}

/// A front matter key the type does not declare is refused, naming the key
/// and the type, and nothing is created: no key is turned into a field.
#[tokio::test]
async fn an_undeclared_key_is_refused_and_nothing_is_created() {
    let (svc, _tmp) = test_service().await;
    let before = svc
        .query_nodes_by_type("decision", true)
        .await
        .unwrap()
        .len();
    let doc = "---\nauthor: ann\n---\n# T\n\nbody";
    let err = create_document_node(&svc, input("decision", doc))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("'author' is not a field of the type 'decision'"),
        "{err}"
    );
    assert_eq!(
        svc.query_nodes_by_type("decision", true)
            .await
            .unwrap()
            .len(),
        before
    );
}

/// A key the type declares as a custom field is stored under its own name,
/// whatever JSON type it has.
#[tokio::test]
async fn a_declared_custom_field_in_front_matter_is_stored_by_its_name() {
    let (svc, _tmp) = test_service().await;
    for (name, field_type) in [
        ("author", "text"),
        ("count", "number"),
        ("draft", "boolean"),
    ] {
        nodespace_core::schema::handle_update_schema(
            &svc,
            json!({
                "schema_id": "decision",
                "add_fields": [{ "name": name, "type": field_type }]
            }),
        )
        .await
        .unwrap();
    }
    let doc = "---\nauthor: ann\ncount: 3\ndraft: true\n_secret: 9\n---\n# T\n\nbody";
    let out = create_document_node(&svc, input("decision", doc))
        .await
        .unwrap();
    let id = &out.node_id;
    assert_eq!(property(&svc, id, "decision", "author").await, json!("ann"));
    assert_eq!(property(&svc, id, "decision", "count").await, json!(3));
    assert_eq!(property(&svc, id, "decision", "draft").await, json!(true));
    // Reserved: left out, not renamed.
    assert_eq!(property(&svc, id, "decision", "_secret").await, Value::Null);
    // No node was made for the block.
    assert_eq!(
        children(&svc, id).await,
        vec![("text".to_string(), "body".to_string())]
    );
}

#[tokio::test]
async fn front_matter_without_a_title_is_refused() {
    let (svc, _tmp) = test_service().await;
    let err = create_document_node(&svc, input("decision", "---\na: 1\n---\n"))
        .await
        .unwrap_err();
    assert!(matches!(err, OpsError::InvalidParams(_)), "{err}");
}

async fn refused(svc: &Arc<NodeService>, node_type: &str, content: &str) -> OpsError {
    create_document_node(svc, input(node_type, content))
        .await
        .expect_err(&format!("{content:?} is refused"))
}

async fn node_count(svc: &NodeService) -> usize {
    let mut n = 0;
    for t in ["decision", "text", "task", "issue"] {
        n += svc.query_nodes_by_type(t, true).await.unwrap().len();
    }
    n
}

/// Only the document entry point splits: the generic create stores the content
/// as given, which is what the editor and the agent tools rely on.
#[tokio::test]
async fn the_generic_create_does_not_split_a_multi_block_node() {
    let (svc, _tmp) = test_service().await;
    for node_type in ["text", "task", "decision"] {
        let content = "# Title\n\n- a\n- b\n\n---\nk: v\n---";
        let out = create_node(&svc, input(node_type, content)).await.unwrap();
        let root = svc.get_node(&out.node_id).await.unwrap().unwrap();
        assert_eq!(root.content, content, "{node_type}");
        assert!(svc.get_children(&out.node_id).await.unwrap().is_empty());
    }
    let with_fm = "---\nauthor: ann\n---\n# T\n\nbody";
    let out = create_node(&svc, input("text", with_fm)).await.unwrap();
    assert_eq!(
        svc.get_node(&out.node_id).await.unwrap().unwrap().content,
        with_fm
    );
}

#[tokio::test]
async fn a_first_line_that_starts_another_block_is_refused_and_nothing_is_created() {
    let (svc, _tmp) = test_service().await;
    for doc in [
        "```rust\nx\n```\n\nbody",
        "| a | b |\n|---|---|\n| 1 | 2 |\n\nbody",
        "1. x\n\nbody",
        "> q\n\nbody",
        "- a\n\nbody",
        "- [ ] t\n\nbody",
        "---\n\nbody",
    ] {
        let err = refused(&svc, "decision", doc).await;
        assert!(matches!(err, OpsError::InvalidParams(_)), "{doc:?}: {err}");
        assert!(err.to_string().contains("title"), "{doc:?}: {err}");
    }
    assert_eq!(node_count(&svc).await, 0);
}

#[tokio::test]
async fn front_matter_that_does_not_parse_is_refused_and_nothing_is_created() {
    let (svc, _tmp) = test_service().await;
    for doc in [
        "---\n1: a\n---\n# T\n\nbody",
        "---\na: 1\na: 2\n---\n# T\n\nbody",
        "---\na: [1\n---\n# T\n\nbody",
        "---\n- a\n- b\n---\n# T\n\nbody",
        "---\n\nbody\n\n---\n\nmore",
    ] {
        let err = refused(&svc, "decision", doc).await;
        assert!(err.to_string().contains("front matter"), "{doc:?}: {err}");
    }
    assert_eq!(node_count(&svc).await, 0);
}

#[tokio::test]
async fn an_explicit_property_wins_over_a_front_matter_key() {
    let (svc, _tmp) = test_service().await;
    let mut request = input("decision", "---\ndecision_status: accepted\n---\n# T");
    request.properties = json!({"decision_status": "proposed"});
    let out = create_document_node(&svc, request).await.unwrap();
    assert_eq!(
        property(&svc, &out.node_id, "decision", "decision_status").await,
        json!("proposed")
    );
}

#[tokio::test]
async fn properties_that_are_not_an_object_are_refused_with_front_matter() {
    let (svc, _tmp) = test_service().await;
    let mut request = input("decision", "---\na: 1\n---\n# T");
    request.properties = json!("nope");
    let err = create_document_node(&svc, request).await.unwrap_err();
    assert!(matches!(err, OpsError::InvalidParams(_)), "{err}");
    assert_eq!(node_count(&svc).await, 0);
}

#[tokio::test]
async fn a_subtype_is_gated_by_the_type_it_extends() {
    let (svc, _tmp) = test_service().await;
    handle_create_schema(
        &svc,
        json!({"name": "Adr", "extends": "decision", "fields": []}),
    )
    .await
    .unwrap();
    handle_create_schema(&svc, json!({"name": "Ticket", "fields": []}))
        .await
        .unwrap();
    let doc = "# T\n\nbody";

    // `issue` extends `task`, `adr` extends `decision`: both split.
    for node_type in ["issue", "adr"] {
        let out = create_document_node(&svc, input(node_type, doc))
            .await
            .unwrap();
        assert_eq!(
            svc.get_node(&out.node_id).await.unwrap().unwrap().content,
            "T",
            "{node_type}"
        );
        assert_eq!(svc.get_children(&out.node_id).await.unwrap().len(), 1);
    }
    // A user type that extends no document type keeps its content.
    let out = create_document_node(&svc, input("ticket", doc))
        .await
        .unwrap();
    assert_eq!(
        svc.get_node(&out.node_id).await.unwrap().unwrap().content,
        doc
    );
}

#[tokio::test]
async fn a_document_over_the_node_cap_or_the_size_cap_is_refused() {
    let (svc, _tmp) = test_service().await;
    let many = format!("# T\n\n{}", "p\n\n".repeat(1000));
    let err = refused(&svc, "decision", &many).await;
    assert!(
        err.to_string().contains("exceeding the maximum of 1000"),
        "{err}"
    );

    let huge = format!("# T\n\n{}", "x".repeat(1_000_001));
    let err = refused(&svc, "decision", &huge).await;
    assert!(err.to_string().contains("maximum size"), "{err}");
    assert_eq!(node_count(&svc).await, 0);
}

#[tokio::test]
async fn a_document_keeps_its_parent_position_and_collection() {
    let (svc, _tmp) = test_service().await;
    let parent = create_node(&svc, input("text", "Parent"))
        .await
        .unwrap()
        .node_id;
    let first = create_node(
        &svc,
        CreateNodeInput {
            parent_id: Some(parent.clone()),
            ..input("text", "First")
        },
    )
    .await
    .unwrap()
    .node_id;
    let doc = create_document_node(
        &svc,
        CreateNodeInput {
            parent_id: Some(parent.clone()),
            position: InsertPositionOwned::Beginning,
            ..input("decision", "# Doc\n\nbody")
        },
    )
    .await
    .unwrap();
    let kids: Vec<String> = svc
        .get_children(&parent)
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.id)
        .collect();
    assert_eq!(kids, vec![doc.node_id.clone(), first]);
    assert_eq!(svc.get_children(&doc.node_id).await.unwrap().len(), 1);

    // A root document can be filed into a collection; its body stays under it.
    let filed = create_document_node(
        &svc,
        CreateNodeInput {
            collections: vec!["docs".to_string()],
            ..input("decision", "# Filed\n\nbody")
        },
    )
    .await
    .unwrap();
    assert_eq!(filed.collection_ids.len(), 1);
    assert_eq!(svc.get_children(&filed.node_id).await.unwrap().len(), 1);
}

/// The root and the body are two writes: when the body cannot be written the
/// root is deleted again and the call fails.
#[tokio::test]
async fn a_body_that_cannot_be_written_leaves_no_root() {
    let (svc, tmp) = test_service().await;
    let db = libsql::Builder::new_local(tmp.path().join("test.db"))
        .build()
        .await
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "CREATE TRIGGER refuse_body BEFORE INSERT ON node \
             WHEN new.content = 'poisoned' \
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
            (),
        )
        .await
        .unwrap();

    let result = create_document_node(&svc, input("decision", "# Doc\n\nfine\n\npoisoned")).await;
    assert!(result.is_err(), "the body write fails the call");
    assert_eq!(node_count(&svc).await, 0, "no root is left behind");
}

/// What an agent that creates a document from a markdown source must end up
/// with: headings as header nodes that keep their prefix, numbered steps as
/// ordered-list nodes that keep theirs, and plain list items as text children
/// with no marker in front of them.
#[tokio::test]
async fn a_document_stores_headers_ordered_lists_and_unmarked_list_items() {
    let (svc, _tmp) = test_service().await;
    let doc = "# Leave policy\n\n## Entitlements\n\n- 11 public holidays\n- 20 days of annual leave\n\n## Applying\n\n1. Log in to the portal\n2. Pick the dates\n";
    let out = create_document_node(&svc, input("text", doc))
        .await
        .unwrap();

    let root = svc.get_node(&out.node_id).await.unwrap().unwrap();
    assert_eq!(root.content, "Leave policy");

    let nodes = svc.get_descendants(&out.node_id).await.unwrap();
    let mut headers: Vec<&str> = nodes
        .iter()
        .filter(|n| n.node_type == "header")
        .map(|n| n.content.as_str())
        .collect();
    headers.sort_unstable();
    assert_eq!(headers, vec!["## Applying", "## Entitlements"]);

    // A header's list items hang under it as text nodes with the marker gone.
    let entitlements = nodes
        .iter()
        .find(|n| n.content == "## Entitlements")
        .unwrap();
    let items = children(&svc, &entitlements.id).await;
    assert_eq!(
        items,
        vec![
            ("text".to_string(), "11 public holidays".to_string()),
            ("text".to_string(), "20 days of annual leave".to_string()),
        ]
    );

    // The numbered steps are ordered-list nodes carrying their prefix.
    let applying = nodes.iter().find(|n| n.content == "## Applying").unwrap();
    let steps = children(&svc, &applying.id).await;
    assert!(!steps.is_empty());
    assert!(steps
        .iter()
        .all(|(t, c)| t == "ordered-list" && c.starts_with("1. ")));

    // No text node anywhere carries typed markdown syntax.
    for n in nodes.iter().filter(|n| n.node_type == "text") {
        let c = n.content.trim_start();
        assert!(
            !(c.starts_with("- ")
                || c.starts_with("* ")
                || c.starts_with('#')
                || c.starts_with("1. ")),
            "typed syntax in text node: {:?}",
            n.content
        );
    }
}
