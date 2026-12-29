#![cfg(feature = "nlp")]
//! A type a request brings into play offers the skills whose `applies_to`
//! link to it is marked (nodespace://915b668f-932b-488b-bb2f-9f37a2b910f7).
//!
//! End to end through `find_skills` and `find_skill_guidance`, with the real
//! embedding model and every core schema embedded, so a type is brought into
//! play the way a real request brings it. Reading a node searches nothing, so
//! that test loads no model. The offered skills here are named
//! and described so that their own text does not match the requests: each
//! can reach a result only through its type.

use anyhow::Result;
use nodespace_core::{
    db::SqliteStore,
    models::{Node, SkillFields, SKILL_APPLIES_TO, SKILL_APPLIES_TO_OFFERED},
    ops::node_context_ops::{read_node_context, NodeContextInput},
    ops::skill_ops::{find_skill_guidance, find_skills, FindSkillsInput, FindSkillsOutput},
    services::{embedding_service::NodeEmbeddingService, NodeAccessor, NodeService},
};
use nodespace_nlp_engine::{EmbeddingConfig as NlpConfig, EmbeddingService};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::TempDir;

/// Names the `decision` type, so it is in play whatever the schema search
/// scores.
const DECISION_REQUEST: &str = "record a decision: we use SQLite for local storage";
/// Names the `issue` type, a subtype of `task`.
const ISSUE_REQUEST: &str = "file an issue: the app crashes on startup";
/// Names no type and matches none of the marked types.
const UNRELATED_REQUEST: &str = "what is on my calendar this afternoon";

struct Env {
    nodes: Arc<NodeService>,
    /// `None` for a test that searches nothing: it loads no model.
    embeddings: Option<Arc<NodeEmbeddingService>>,
    _dir: TempDir,
}

impl Env {
    async fn without_model() -> Result<Self> {
        let dir = TempDir::new()?;
        let mut store = Arc::new(SqliteStore::new(dir.path().join("test.db")).await?);
        let nodes = NodeService::new(&mut store).await?;
        Ok(Self {
            nodes: Arc::new(nodes),
            embeddings: None,
            _dir: dir,
        })
    }

    async fn new() -> Result<Self> {
        let mut env = Self::without_model().await?;
        let config = NlpConfig::default();
        // Without the model file `initialize` still succeeds, in a stub mode
        // that returns zero vectors, so the file is checked first.
        nodespace_test_prerequisites::require_ok(
            "the nomic-embed-text-v1.5 embedding model",
            config.resolve_model_path(),
        );
        let mut nlp = EmbeddingService::new(config)?;
        nlp.initialize()
            .expect("the embedding model must load from ~/.nodespace/models/");
        let accessor: Arc<dyn NodeAccessor> = env.nodes.clone();
        let embeddings = NodeEmbeddingService::new(
            Arc::new(nlp),
            env.nodes.store().clone(),
            accessor,
            env.nodes.behaviors().clone(),
        );
        for schema in env.nodes.get_all_schemas().await? {
            embeddings.embed_root_node(&schema.envelope.id).await?;
        }
        env.embeddings = Some(Arc::new(embeddings));
        // Skills whose own text matches the requests, so each request has
        // matched skills of its own.
        env.skill(
            "Node Creation",
            "Create a new record, entry or note of any type the user names.",
        )
        .await?;
        env.skill(
            "Graph Editing",
            "Update a record that already exists: set one of its fields, its status or its title.",
        )
        .await?;
        env.skill(
            "Research & Search",
            "Find records already stored and answer questions about them.",
        )
        .await?;
        Ok(env)
    }

    async fn skill(&self, name: &str, use_for: &str) -> Result<Node> {
        let mut node = SkillFields::new(use_for, &["create_node"], 2).into_node(name);
        node.title = Some(name.to_string());
        self.nodes.create_node(node.clone()).await?;
        if let Some(embeddings) = &self.embeddings {
            embeddings.embed_root_node(&node.id).await?;
        }
        Ok(self.nodes.get_node(&node.id).await?.expect("skill exists"))
    }

    async fn link(&self, skill: &Node, type_id: &str, offered: bool) -> Result<()> {
        let edge = if offered {
            json!({ SKILL_APPLIES_TO_OFFERED: true })
        } else {
            json!({})
        };
        self.nodes
            .create_relationship(&skill.id, SKILL_APPLIES_TO, type_id, edge)
            .await?;
        Ok(())
    }

    fn embeddings(&self) -> &Arc<NodeEmbeddingService> {
        self.embeddings
            .as_ref()
            .expect("a search needs the environment with the model")
    }

    async fn find(&self, query: &str, limit: usize) -> FindSkillsOutput {
        find_skills(
            self.embeddings(),
            &self.nodes,
            FindSkillsInput {
                query: query.to_string(),
                limit: Some(limit),
            },
        )
        .await
        .expect("find_skills succeeds")
    }
}

fn ids(entries: &[Value]) -> Vec<&str> {
    entries.iter().filter_map(|e| e["id"].as_str()).collect()
}

fn offered_for<'a>(output: &'a FindSkillsOutput, skill: &Node) -> Option<&'a str> {
    output
        .offered
        .iter()
        .find(|e| e["id"] == json!(skill.id))
        .map(|e| e["offered_for"].as_str().expect("offered_for is a type id"))
}

#[tokio::test]
async fn a_marked_link_offers_the_skill_and_removing_the_mark_stops_it() -> Result<()> {
    let env = Env::new().await?;
    let archive = env
        .skill(
            "Quarterly Archive Procedure",
            "Move last quarter's finished records into the archive folder.",
        )
        .await?;
    env.link(&archive, "decision", true).await?;

    let output = env.find(DECISION_REQUEST, 1).await;
    assert!(
        !ids(&output.skills).contains(&archive.id.as_str()),
        "the skill's own text must not place it, or this proves nothing: {:?}",
        ids(&output.skills)
    );
    assert_eq!(offered_for(&output, &archive), Some("decision"));
    let entry = &output.offered[0];
    assert_eq!(entry["kind"], json!("skill"));
    assert_eq!(entry["schemas_linked"], json!(true));
    assert_eq!(entry["schema_metadata"][0]["type_id"], json!("decision"));

    // Removing the mark keeps the link and stops the offer.
    env.nodes
        .update_relationship_properties(&archive.id, SKILL_APPLIES_TO, "decision", json!({}))
        .await?;
    let output = env.find(DECISION_REQUEST, 1).await;
    assert!(output.offered.is_empty(), "{:?}", ids(&output.offered));
    Ok(())
}

#[tokio::test]
async fn an_unmarked_link_offers_nothing() -> Result<()> {
    let env = Env::new().await?;
    let archive = env
        .skill(
            "Quarterly Archive Procedure",
            "Move last quarter's finished records into the archive folder.",
        )
        .await?;
    env.link(&archive, "decision", false).await?;

    let output = env.find(DECISION_REQUEST, 1).await;
    assert!(!ids(&output.skills).contains(&archive.id.as_str()));
    assert!(output.offered.is_empty(), "{:?}", ids(&output.offered));
    Ok(())
}

#[tokio::test]
async fn at_most_two_skills_are_offered_and_they_fit_best() -> Result<()> {
    let env = Env::new().await?;
    let mut marked = Vec::new();
    for (name, use_for) in [
        (
            "Quarterly Archive Procedure",
            "Move last quarter's finished records into the archive folder.",
        ),
        (
            "Team Lunch Orders",
            "Collect everyone's lunch order on Fridays.",
        ),
        (
            "Office Plant Watering",
            "Water the plants in the office on Mondays.",
        ),
        (
            "Parking Permit Renewal",
            "Renew the staff parking permits each spring.",
        ),
    ] {
        let skill = env.skill(name, use_for).await?;
        env.link(&skill, "decision", true).await?;
        marked.push(skill);
    }

    let output = env.find(DECISION_REQUEST, 1).await;
    let offered = ids(&output.offered);
    assert_eq!(offered.len(), 2, "{offered:?}");

    // Every skill scored, so each marked skill's fit to the request is known.
    let all = env.find(DECISION_REQUEST, 10).await;
    let score = |id: &str| {
        all.skills
            .iter()
            .find(|e| e["id"] == json!(id))
            .expect("scored")["confidence"]
            .as_f64()
            .expect("confidence")
    };
    let mut by_fit: Vec<&str> = marked
        .iter()
        .map(|skill| skill.id.as_str())
        .filter(|id| !ids(&output.skills).contains(id))
        .collect();
    assert!(
        by_fit.len() > 2,
        "more marked skills than places must be left to compete"
    );
    by_fit.sort_by(|a, b| score(b).partial_cmp(&score(a)).unwrap());
    assert_eq!(offered, by_fit[..2].to_vec());
    Ok(())
}

#[tokio::test]
async fn a_skill_marked_for_task_is_offered_for_an_issue() -> Result<()> {
    let env = Env::new().await?;
    let standup = env
        .skill(
            "Weekly Standup Notes",
            "Write up what each person said at the Monday standup.",
        )
        .await?;
    env.link(&standup, "task", true).await?;

    let output = env.find(ISSUE_REQUEST, 1).await;
    assert!(!ids(&output.skills).contains(&standup.id.as_str()));
    assert_eq!(offered_for(&output, &standup), Some("issue"));
    Ok(())
}

#[tokio::test]
async fn an_external_agent_receives_the_offered_skill_with_its_search_result() -> Result<()> {
    let env = Env::new().await?;
    let archive = env
        .skill(
            "Quarterly Archive Procedure",
            "Move last quarter's finished records into the archive folder.",
        )
        .await?;
    env.link(&archive, "decision", true).await?;

    let guidance = find_skill_guidance(
        env.embeddings(),
        &env.nodes,
        FindSkillsInput {
            query: DECISION_REQUEST.to_string(),
            limit: Some(1),
        },
    )
    .await?;
    let skill = guidance
        .skills
        .iter()
        .find(|s| s.id == archive.id)
        .expect("the offered skill is in the result");
    assert_eq!(skill.offered_for.as_deref(), Some("decision"));
    assert!(skill.confidence.is_some());
    assert!(guidance
        .skills
        .iter()
        .filter(|s| s.id != archive.id)
        .all(|s| s.offered_for.is_none()));
    assert!(guidance.schemas.iter().any(|s| s.id == "decision"));
    Ok(())
}

#[tokio::test]
async fn reading_a_type_or_a_record_adds_no_skill_through_the_type() -> Result<()> {
    let env = Env::without_model().await?;
    let archive = env
        .skill(
            "Quarterly Archive Procedure",
            "Move last quarter's finished records into the archive folder.",
        )
        .await?;
    env.link(&archive, "decision", true).await?;
    let record = Node::new(
        "decision".to_string(),
        "Use SQLite for local storage".to_string(),
        json!({}),
    );
    let record_id = env.nodes.create_node(record).await?;

    for node_id in [record_id, "decision".to_string()] {
        let context = read_node_context(
            &env.nodes,
            NodeContextInput {
                node_id: node_id.clone(),
                paths: Vec::new(),
                body_depth: 0,
            },
        )
        .await?;
        assert!(
            context.attached.skills.is_empty(),
            "reading {node_id} returned {:?}",
            context
                .attached
                .skills
                .iter()
                .map(|s| &s.skill.name)
                .collect::<Vec<_>>()
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_request_with_no_marked_type_in_play_is_unchanged() -> Result<()> {
    let env = Env::new().await?;
    let archive = env
        .skill(
            "Quarterly Archive Procedure",
            "Move last quarter's finished records into the archive folder.",
        )
        .await?;
    env.link(&archive, "decision", false).await?;
    let before = env.find(UNRELATED_REQUEST, 3).await;

    env.nodes
        .update_relationship_properties(
            &archive.id,
            SKILL_APPLIES_TO,
            "decision",
            json!({ SKILL_APPLIES_TO_OFFERED: true }),
        )
        .await?;
    let after = env.find(UNRELATED_REQUEST, 3).await;

    assert!(after.offered.is_empty(), "{:?}", ids(&after.offered));
    assert_eq!(after.skills, before.skills);
    Ok(())
}
