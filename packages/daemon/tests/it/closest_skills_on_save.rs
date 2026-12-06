//! Saving a skill returns the skills closest to it
//! ([Saving a skill returns its closest skills for review](nodespace://6b18516f-3b82-4989-99d8-c0470d431f04)).
//!
//! Every test goes through `CreateNode` and `UpdateNode`, the operations that
//! save a skill. The tests that compare need the locked embedding model on
//! disk and are ignored by default, like the other live tests; run them with
//! `.tools/bin/cargo-nextest nextest run -p nodespace-daemon --test it closest_skills_on_save:: --run-ignored all`.

use std::sync::Arc;

use nodespace_core::services::{
    EmbeddingProcessor, EmbeddingScheduler, NodeAccessor, NodeEmbeddingService,
};
use nodespace_core::{NodeService as CoreNodeService, SqliteStore};
use nodespace_daemon::nodespace::node_service_server::NodeService;
use nodespace_daemon::nodespace::{
    CreateNodeRequest, GetNodeRequest, NodeResponse, SkillComparison, UpdateNodeRequest,
};
use nodespace_daemon::services::embeddings_service::EmbeddingReady;
use nodespace_daemon::NodeServiceImpl;
use nodespace_nlp_engine::{EmbeddingConfig, EmbeddingService};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::RwLock;
use tonic::Request;

/// The model the daemon is given.
enum Model {
    /// None: the daemon has no embedding service at all.
    Absent,
    /// An embedding service whose model is not loaded.
    NotLoaded,
    /// The locked model, loaded from disk.
    Loaded,
}

/// A daemon on a fresh database, or `None` when `Model::Loaded` was asked
/// for and the model is not on disk.
async fn daemon(model: Model) -> Option<(NodeServiceImpl, TempDir)> {
    let tempdir = TempDir::new().unwrap();
    let mut store = Arc::new(SqliteStore::new(tempdir.path().join("db")).await.unwrap());
    let node_service = Arc::new(CoreNodeService::new(&mut store).await.unwrap());
    let scheduler = Arc::new(EmbeddingScheduler::new());

    let nlp = match model {
        Model::Absent => None,
        Model::NotLoaded => Some(EmbeddingService::new(EmbeddingConfig::default()).unwrap()),
        Model::Loaded => {
            let mut nlp = EmbeddingService::new(EmbeddingConfig::default()).unwrap();
            if nlp.initialize().is_err() || !nlp.is_initialized() {
                eprintln!("SKIP: the embedding model is not on disk");
                return None;
            }
            Some(nlp)
        }
    };
    let embedding_state = match nlp {
        None => None,
        Some(nlp) => {
            let node_accessor: Arc<dyn NodeAccessor> = node_service.clone();
            let embedding_service = Arc::new(NodeEmbeddingService::new(
                Arc::new(nlp),
                store.clone(),
                node_accessor,
                node_service.behaviors().clone(),
            ));
            let processor = Arc::new(
                EmbeddingProcessor::new(
                    embedding_service.clone(),
                    scheduler.clone(),
                    String::new(),
                )
                .unwrap(),
            );
            Some(EmbeddingReady {
                embedding_service,
                processor,
            })
        }
    };

    let service = NodeServiceImpl::new(
        node_service,
        Arc::new(RwLock::new(embedding_state)),
        scheduler,
    );
    Some((service, tempdir))
}

async fn create(
    service: &NodeServiceImpl,
    node_type: &str,
    name: &str,
    properties: serde_json::Value,
) -> NodeResponse {
    service
        .create_node(Request::new(CreateNodeRequest {
            compare_skills: true,
            node_type: node_type.into(),
            content: name.into(),
            properties: properties.to_string(),
            ..Default::default()
        }))
        .await
        .expect("the save goes through")
        .into_inner()
}

async fn create_skill(
    service: &NodeServiceImpl,
    name: &str,
    properties: serde_json::Value,
) -> NodeResponse {
    create(service, "skill", name, properties).await
}

async fn update(service: &NodeServiceImpl, id: &str, request: UpdateNodeRequest) -> NodeResponse {
    service
        .update_node(Request::new(UpdateNodeRequest {
            node_id: id.into(),
            compare_skills: true,
            ..request
        }))
        .await
        .expect("the save goes through")
        .into_inner()
}

fn names(comparison: &SkillComparison) -> Vec<&str> {
    comparison.closest.iter().map(|s| s.name.as_str()).collect()
}

fn assert_not_compared(response: &NodeResponse) {
    let comparison = response
        .skill_comparison
        .as_ref()
        .expect("saving a skill's text returns a comparison");
    let reason = comparison
        .unavailable
        .as_deref()
        .expect("the comparison says it could not run");
    assert!(reason.contains("not loaded"), "reason: {reason}");
    assert!(comparison.closest.is_empty());
}

#[tokio::test]
async fn without_a_model_a_skill_is_saved_and_the_comparison_says_it_could_not_run() {
    for model in [Model::Absent, Model::NotLoaded] {
        let (service, _dir) = daemon(model).await.unwrap();
        let created = create_skill(
            &service,
            "Invoice Chasing",
            json!({ "use_for": "Chase an unpaid invoice" }),
        )
        .await;
        assert_not_compared(&created);

        let stored = service
            .get_node(Request::new(GetNodeRequest {
                node_id: created.node_id.clone(),
            }))
            .await
            .expect("the skill was saved")
            .into_inner();
        assert_eq!(stored.node_data.unwrap().content, "Invoice Chasing");

        let updated = update(
            &service,
            &created.node_id,
            UpdateNodeRequest {
                properties: Some(json!({ "not_for": "Send a new invoice" }).to_string()),
                ..Default::default()
            },
        )
        .await;
        assert_not_compared(&updated);
    }
}

#[tokio::test]
async fn a_save_that_does_not_ask_is_not_compared() {
    let (service, _dir) = daemon(Model::NotLoaded).await.unwrap();
    let created = service
        .create_node(Request::new(CreateNodeRequest {
            node_type: "skill".into(),
            content: "Invoice Chasing".into(),
            properties: json!({ "use_for": "Chase an unpaid invoice" }).to_string(),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(created.skill_comparison, None);

    let updated = service
        .update_node(Request::new(UpdateNodeRequest {
            node_id: created.node_id,
            properties: Some(json!({ "use_for": "Chase an overdue invoice" }).to_string()),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(updated.skill_comparison, None);
}

#[tokio::test]
async fn only_a_save_of_a_skills_text_returns_a_comparison() {
    let (service, _dir) = daemon(Model::NotLoaded).await.unwrap();

    let note = create(&service, "text", "A note about invoices", json!({})).await;
    assert_eq!(note.skill_comparison, None, "a note is not a skill");

    let skill = create_skill(
        &service,
        "Invoice Chasing",
        json!({ "use_for": "Chase an unpaid invoice" }),
    )
    .await;
    let tools_only = update(
        &service,
        &skill.node_id,
        UpdateNodeRequest {
            properties: Some(json!({ "max_iterations": 4 }).to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        tools_only.skill_comparison, None,
        "a save that leaves the name, use_for and not_for alone is not compared"
    );

    for request in [
        UpdateNodeRequest {
            content: Some("Chasing Invoices".into()),
            ..Default::default()
        },
        UpdateNodeRequest {
            properties: Some(json!({ "use_for": "Chase an overdue invoice" }).to_string()),
            ..Default::default()
        },
        UpdateNodeRequest {
            properties: Some(json!({ "not_for": "Send a new invoice" }).to_string()),
            ..Default::default()
        },
    ] {
        let saved = update(&service, &skill.node_id, request).await;
        assert_not_compared(&saved);
    }
}

#[tokio::test]
#[ignore = "requires the locked nomic-embed-text-v1.5 GGUF on disk"]
async fn creating_a_skill_lists_the_closest_skills_of_its_role() {
    let Some((service, _dir)) = daemon(Model::Loaded).await else {
        return;
    };

    let twin = create_skill(
        &service,
        "Invoice Reminders",
        json!({
            "use_for": "Remind a client that an invoice is unpaid and overdue",
            "not_for": "Write a new invoice",
        }),
    )
    .await;
    create_skill(
        &service,
        "Overdue Invoice Chaser",
        json!({ "use_for": "Chase a client about an unpaid overdue invoice" }),
    )
    .await;
    let archived = create_skill(
        &service,
        "Retired Dunning",
        json!({ "use_for": "Chase a client about an unpaid overdue invoice" }),
    )
    .await;
    update(
        &service,
        &archived.node_id,
        UpdateNodeRequest {
            lifecycle_status: Some("archived".into()),
            ..Default::default()
        },
    )
    .await;
    create_skill(
        &service,
        "Overdue Invoice Procedure",
        json!({
            "use_for": "Chase a client about an unpaid overdue invoice",
            "role": "procedure",
        }),
    )
    .await;
    // More skills of the same role than the list holds.
    for (name, use_for) in [
        (
            "Garden Planting",
            "Plan which vegetables to sow in the garden",
        ),
        ("Recipe Collecting", "Save a recipe to cook later"),
        ("Trip Booking", "Book a flight and a hotel for a trip"),
        ("Meeting Notes", "Write up the notes of a meeting"),
    ] {
        create_skill(&service, name, json!({ "use_for": use_for })).await;
    }

    let created = create_skill(
        &service,
        "Invoice Chasing",
        json!({ "use_for": "Chase a client about an unpaid overdue invoice" }),
    )
    .await;
    let comparison = created
        .skill_comparison
        .expect("a created skill is compared");
    assert_eq!(comparison.unavailable, None);

    let listed = names(&comparison);
    assert_eq!(listed.len(), 5, "five closest: {listed:?}");
    assert_eq!(
        listed[0], "Overdue Invoice Chaser",
        "the same use_for is the closest: {listed:?}"
    );
    assert!(!listed.contains(&"Retired Dunning"), "archived: {listed:?}");
    assert!(
        !listed.contains(&"Overdue Invoice Procedure"),
        "another role: {listed:?}"
    );
    assert!(!listed.contains(&"Invoice Chasing"), "itself: {listed:?}");
    assert!(
        comparison
            .closest
            .windows(2)
            .all(|pair| pair[0].similarity >= pair[1].similarity),
        "ordered by similarity: {comparison:?}"
    );

    let reminders = comparison
        .closest
        .iter()
        .find(|skill| skill.id == twin.node_id)
        .expect("the close invoice skill is listed");
    assert_eq!(reminders.name, "Invoice Reminders");
    assert_eq!(
        reminders.use_for,
        "Remind a client that an invoice is unpaid and overdue"
    );
    assert_eq!(reminders.not_for.as_deref(), Some("Write a new invoice"));
    assert!(reminders.similarity > 0.0 && reminders.similarity < 1.0);
}

#[tokio::test]
#[ignore = "requires the locked nomic-embed-text-v1.5 GGUF on disk"]
async fn changing_a_skills_text_lists_against_the_text_just_saved() {
    let Some((service, _dir)) = daemon(Model::Loaded).await else {
        return;
    };

    create_skill(
        &service,
        "Invoice Reminders",
        json!({ "use_for": "Remind a client that an invoice is unpaid and overdue" }),
    )
    .await;
    create_skill(
        &service,
        "Garden Planting",
        json!({ "use_for": "Plan which vegetables to sow in the garden this spring" }),
    )
    .await;
    let skill = create_skill(
        &service,
        "Invoice Chasing",
        json!({ "use_for": "Remind a client that an invoice is unpaid and overdue" }),
    )
    .await;
    assert_eq!(
        names(skill.skill_comparison.as_ref().unwrap())[0],
        "Invoice Reminders"
    );

    // No embedding has been indexed in between: the list is of the text
    // this save wrote.
    let changed = update(
        &service,
        &skill.node_id,
        UpdateNodeRequest {
            properties: Some(
                json!({ "use_for": "Plan which vegetables to sow in the garden this spring" })
                    .to_string(),
            ),
            ..Default::default()
        },
    )
    .await;
    let comparison = changed
        .skill_comparison
        .expect("a changed use_for is compared");
    assert_eq!(names(&comparison)[0], "Garden Planting");

    let renamed = update(
        &service,
        &skill.node_id,
        UpdateNodeRequest {
            content: Some("Garden Sowing".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        names(renamed.skill_comparison.as_ref().unwrap())[0],
        "Garden Planting"
    );

    let not_for = update(
        &service,
        &skill.node_id,
        UpdateNodeRequest {
            properties: Some(json!({ "not_for": "Buy seeds" }).to_string()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        names(not_for.skill_comparison.as_ref().unwrap())[0],
        "Garden Planting"
    );
}
