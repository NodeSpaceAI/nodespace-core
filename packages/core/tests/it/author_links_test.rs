//! The author links (`created_by`, `modified_by`) once a node records them:
//! a query filters by them like any relationship, the relationship panel
//! does not list them, and a merge of two people moves them to the survivor.

use anyhow::Result;
use nodespace_core::db::SqliteStore;
use nodespace_core::extensions::{DataExtensions, WriteAuthor};
use nodespace_core::models::{Node, NodeUpdate};
use nodespace_core::ops::query_ops::{execute_query, ExecuteQueryInput};
use nodespace_core::ops::rel_ops::get_node_relationships;
use nodespace_core::services::NodeService;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// The build's author: whoever the test has signed in, or nobody.
#[derive(Default)]
struct SignedIn(Mutex<Option<String>>);

impl SignedIn {
    fn sign_in(&self, person: &str) {
        *self.0.lock().unwrap() = Some(person.to_string());
    }
}

impl WriteAuthor for SignedIn {
    fn author(&self, _database: &Path) -> Option<String> {
        self.0.lock().unwrap().clone()
    }
}

struct Fixture {
    svc: Arc<NodeService>,
    signed_in: Arc<SignedIn>,
    /// The local person, whom the `current_person` anchor names.
    me: String,
    _tmp: TempDir,
}

async fn fixture() -> Result<Fixture> {
    let tmp = TempDir::new()?;
    let mut store = Arc::new(SqliteStore::new(tmp.path().join("authors.db")).await?);
    let signed_in = Arc::new(SignedIn::default());
    let svc = NodeService::new_with_extensions(
        &mut store,
        &DataExtensions::none().write_author(signed_in.clone()),
    )
    .await?;
    let me = svc.get_local_person().await?.expect("a local person").id;
    Ok(Fixture {
        svc: Arc::new(svc),
        signed_in,
        me,
        _tmp: tmp,
    })
}

async fn person(svc: &NodeService, first_name: &str) -> Result<String> {
    Ok(svc
        .create_node(Node::new(
            "person".to_string(),
            String::new(),
            json!({ "person": { "first_name": first_name } }),
        ))
        .await?)
}

async fn task(svc: &NodeService, content: &str) -> Result<String> {
    Ok(svc
        .create_node(Node::new(
            "task".to_string(),
            content.to_string(),
            json!({ "task": { "status": "open" } }),
        ))
        .await?)
}

async fn edit(svc: &NodeService, id: &str, content: &str) -> Result<()> {
    let version = svc.get_node(id).await?.expect("node").version;
    svc.update_node(
        id,
        version,
        NodeUpdate::new().with_content(content.to_string()),
    )
    .await?;
    Ok(())
}

async fn rename(svc: &NodeService, id: &str, last_name: &str) -> Result<()> {
    let version = svc.get_node(id).await?.expect("node").version;
    svc.update_node(
        id,
        version,
        NodeUpdate::new().with_properties(json!({ "person": { "last_name": last_name } })),
    )
    .await?;
    Ok(())
}

/// The ids a query returns, sorted.
async fn query(svc: &Arc<NodeService>, target_type: &str, filters: Value) -> Result<Vec<String>> {
    let input: ExecuteQueryInput = serde_json::from_value(json!({
        "target_type": target_type,
        "filters": filters,
    }))?;
    let output = execute_query(svc, input)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut ids: Vec<String> = output
        .nodes
        .iter()
        .filter_map(|node| node.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    ids.sort();
    Ok(ids)
}

fn sorted(ids: &[&String]) -> Vec<String> {
    let mut ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
    ids.sort();
    ids
}

async fn related(svc: &NodeService, id: &str, relationship: &str) -> Result<Vec<String>> {
    let mut ids: Vec<String> = svc
        .get_related_nodes(id, relationship, "out")
        .await?
        .into_iter()
        .map(|node| node.id)
        .collect();
    ids.sort();
    Ok(ids)
}

/// A query filters by who created a node and who last modified it, with the
/// current-person anchor or a person's id, negated, from the person's end by
/// the reverse names, and through a related filter on the person's fields.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_filters_by_who_created_and_modified_a_node() -> Result<()> {
    let f = fixture().await?;
    let grace = person(&f.svc, "Grace").await?;

    f.signed_in.sign_in(&f.me);
    let mine = task(&f.svc, "mine").await?;
    let mine_edited_by_grace = task(&f.svc, "mine, edited by Grace").await?;
    f.signed_in.sign_in(&grace);
    let graces = task(&f.svc, "Grace's").await?;
    edit(&f.svc, &mine_edited_by_grace, "mine, now edited by Grace").await?;

    let created_by_me = json!([{
        "type": "relationship", "operator": "equals",
        "path": ["created_by"], "anchor": "current_person"
    }]);
    assert_eq!(
        query(&f.svc, "task", created_by_me).await?,
        sorted(&[&mine, &mine_edited_by_grace])
    );

    let modified_by_me = json!([{
        "type": "relationship", "operator": "equals",
        "path": ["modified_by"], "anchor": "current_person"
    }]);
    assert_eq!(
        query(&f.svc, "task", modified_by_me).await?,
        sorted(&[&mine])
    );

    let modified_by_grace = json!([{
        "type": "relationship", "operator": "equals",
        "path": ["modified_by"], "node_id": grace
    }]);
    assert_eq!(
        query(&f.svc, "task", modified_by_grace).await?,
        sorted(&[&graces, &mine_edited_by_grace])
    );

    let not_created_by_me = json!([{
        "type": "relationship", "operator": "equals",
        "path": ["created_by"], "anchor": "current_person", "negate": true
    }]);
    assert_eq!(
        query(&f.svc, "task", not_created_by_me).await?,
        sorted(&[&graces])
    );

    let created_by_a_grace = json!([{
        "type": "related", "operator": "equals", "path": ["created_by"],
        "filter": {
            "type": "property", "operator": "equals",
            "property": "first_name", "value": "Grace"
        }
    }]);
    assert_eq!(
        query(&f.svc, "task", created_by_a_grace).await?,
        sorted(&[&graces])
    );

    // From the person's end: who created this task.
    let creator_of_graces = json!([{
        "type": "relationship", "operator": "equals",
        "path": ["created"], "node_id": graces
    }]);
    assert_eq!(
        query(&f.svc, "person", creator_of_graces).await?,
        sorted(&[&grace])
    );
    Ok(())
}

/// The relationship panel lists neither author link, on the node it records
/// the authors of nor on the person who wrote it.
#[tokio::test(flavor = "multi_thread")]
async fn the_relationship_panel_lists_no_author_link() -> Result<()> {
    let f = fixture().await?;
    f.signed_in.sign_in(&f.me);
    let note = task(&f.svc, "authored").await?;
    assert_eq!(
        related(&f.svc, &note, "created_by").await?,
        std::slice::from_ref(&f.me)
    );
    assert_eq!(
        related(&f.svc, &note, "modified_by").await?,
        std::slice::from_ref(&f.me)
    );

    for id in [&note, &f.me] {
        let panel = get_node_relationships(&f.svc, id)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        for group in &panel.groups {
            assert!(
                !["created_by", "modified_by", "created", "modified"]
                    .contains(&group.relationship_name.as_str()),
                "{id} lists the group {}",
                group.relationship_name
            );
            let other = if *id == note { &f.me } else { &note };
            assert!(
                group.related.iter().all(|node| node.id != *other),
                "{id}'s group {} lists the author link's far end",
                group.relationship_name
            );
        }
    }
    Ok(())
}

/// Merging two people moves the nodes the merged person created or last
/// modified to the survivor. The survivor keeps its own authors, and a
/// person node the merged person wrote is then written by the survivor.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_of_two_people_moves_the_author_links_to_the_survivor() -> Result<()> {
    let f = fixture().await?;
    let ada = person(&f.svc, "Ada").await?;
    let grace = person(&f.svc, "Grace").await?;

    // Ada creates Grace's duplicate and a note; Grace writes another note and
    // the survivor's own person node is written by the local person.
    f.signed_in.sign_in(&ada);
    let duplicate = person(&f.svc, "Ada (duplicate)").await?;
    let adas_note = task(&f.svc, "Ada's note").await?;
    f.signed_in.sign_in(&duplicate);
    let duplicates_note = task(&f.svc, "the duplicate's note").await?;
    edit(&f.svc, &adas_note, "Ada's note, edited by the duplicate").await?;
    f.signed_in.sign_in(&grace);
    rename(&f.svc, &ada, "Lovelace").await?;

    // The duplicate wrote the survivor's own node too.
    f.signed_in.sign_in(&duplicate);
    rename(&f.svc, &ada, "King").await?;
    assert_eq!(
        related(&f.svc, &ada, "modified_by").await?,
        std::slice::from_ref(&duplicate)
    );

    f.svc.merge_nodes(&ada, &duplicate, None).await?;

    // What the merged person wrote is now the survivor's.
    assert_eq!(
        related(&f.svc, &duplicates_note, "created_by").await?,
        std::slice::from_ref(&ada)
    );
    assert_eq!(
        related(&f.svc, &duplicates_note, "modified_by").await?,
        std::slice::from_ref(&ada)
    );
    assert_eq!(
        related(&f.svc, &adas_note, "created_by").await?,
        std::slice::from_ref(&ada)
    );
    assert_eq!(
        related(&f.svc, &adas_note, "modified_by").await?,
        std::slice::from_ref(&ada)
    );
    // Including the survivor's own node, which the merged person last
    // modified: the survivor modified it.
    assert_eq!(
        related(&f.svc, &ada, "modified_by").await?,
        std::slice::from_ref(&ada)
    );
    // The survivor had no creator, so it takes the merged person's: Ada,
    // who created the duplicate.
    assert_eq!(
        related(&f.svc, &ada, "created_by").await?,
        std::slice::from_ref(&ada)
    );

    // A query by author finds them under the survivor.
    let created_by_ada = json!([{
        "type": "relationship", "operator": "equals",
        "path": ["created_by"], "node_id": ada
    }]);
    assert_eq!(
        query(&f.svc, "task", created_by_ada).await?,
        sorted(&[&adas_note, &duplicates_note])
    );
    Ok(())
}

/// The merged person's own author links move to the survivor when it has
/// none of that kind, and give way to the survivor's own when it has one: a
/// node has at most one creator and one last modifier.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_keeps_one_creator_and_one_modifier_on_the_survivor() -> Result<()> {
    let f = fixture().await?;
    let grace = person(&f.svc, "Grace").await?;

    // The survivor has a creator and modifier of its own; the loser was
    // created by Grace.
    f.signed_in.sign_in(&f.me);
    let survivor = person(&f.svc, "Ada").await?;
    f.signed_in.sign_in(&grace);
    let loser = person(&f.svc, "Ada (duplicate)").await?;

    f.svc.merge_nodes(&survivor, &loser, None).await?;
    assert_eq!(
        related(&f.svc, &survivor, "created_by").await?,
        std::slice::from_ref(&f.me)
    );
    assert_eq!(
        related(&f.svc, &survivor, "modified_by").await?,
        std::slice::from_ref(&f.me)
    );

    // A survivor with no authors takes the loser's.
    f.signed_in.0.lock().unwrap().take();
    let unauthored = person(&f.svc, "Lin").await?;
    f.signed_in.sign_in(&grace);
    let authored = person(&f.svc, "Lin (duplicate)").await?;

    f.svc.merge_nodes(&unauthored, &authored, None).await?;
    assert_eq!(
        related(&f.svc, &unauthored, "created_by").await?,
        std::slice::from_ref(&grace)
    );
    assert_eq!(
        related(&f.svc, &unauthored, "modified_by").await?,
        std::slice::from_ref(&grace)
    );
    Ok(())
}

/// A merge of any two nodes keeps one creator and one last modifier on the
/// survivor, its own, and counts the loser's as dropped.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_of_two_tasks_keeps_the_survivors_authors() -> Result<()> {
    let f = fixture().await?;
    let grace = person(&f.svc, "Grace").await?;

    f.signed_in.sign_in(&f.me);
    let survivor = task(&f.svc, "the task").await?;
    f.signed_in.sign_in(&grace);
    let loser = task(&f.svc, "the same task").await?;

    let outcome = f.svc.merge_nodes(&survivor, &loser, None).await?;

    assert_eq!(
        related(&f.svc, &survivor, "created_by").await?,
        std::slice::from_ref(&f.me)
    );
    assert_eq!(
        related(&f.svc, &survivor, "modified_by").await?,
        std::slice::from_ref(&f.me)
    );
    assert_eq!(outcome.edges_dropped, 2, "the loser's two author links");
    assert_eq!(outcome.edges_repointed, 0);
    Ok(())
}
