#![cfg(feature = "nlp")]
//! Comprehensive tests for NodeEmbeddingService
//!
//! Tests cover:
//! - Root node detection
//! - Content aggregation
//! - Embedding generation
//! - Queue management
//! - Semantic search
//! - Error handling
//!
//! NOTE: This test file requires the embedding-service feature to be enabled
//! and a valid embedding model to be present for full end-to-end testing.
//! For now, we test the service structure and logic paths.

use anyhow::Result;
use nodespace_core::{
    db::SqliteStore,
    models::{EmbeddingConfig, Node},
    ops::search_ops,
    services::{embedding_service::NodeEmbeddingService, NodeService},
};
use nodespace_nlp_engine::{EmbeddingConfig as NlpConfig, EmbeddingService};
use serde_json::json;
use std::sync::Arc;
use tempfile::TempDir;

/// Test helper: Create a test NLP engine (uninitialized for testing)
fn create_test_nlp_engine() -> Arc<EmbeddingService> {
    let config = NlpConfig::default();
    Arc::new(EmbeddingService::new(config).unwrap())
}

/// Test helper: Create a unified test environment with shared database
///
/// Returns (NodeEmbeddingService, NodeService, Arc<SqliteStore>, TempDir)
/// Both services share the same database instance for proper test isolation.
async fn create_unified_test_env(
) -> Result<(NodeEmbeddingService, NodeService, Arc<SqliteStore>, TempDir)> {
    let temp_dir = TempDir::new()?;
    let db_path = temp_dir.path().join("test.db");
    let mut store = Arc::new(SqliteStore::new(db_path).await?);

    // Create NodeService first (it may set up schema)
    let node_service = NodeService::new(&mut store).await?;

    // Create embedding service using the SAME store (behavior-driven)
    let nlp_engine = create_test_nlp_engine();
    let node_accessor: Arc<dyn nodespace_core::services::NodeAccessor> =
        Arc::new(node_service.clone());
    let behaviors = node_service.behaviors().clone();
    let embedding_service =
        NodeEmbeddingService::new(nlp_engine, store.clone(), node_accessor, behaviors);

    Ok((embedding_service, node_service, store, temp_dir))
}

/// Test helper: Create a unified test environment with custom embedding config
async fn create_unified_test_env_with_config(
    config: EmbeddingConfig,
) -> Result<(NodeEmbeddingService, NodeService, Arc<SqliteStore>, TempDir)> {
    let temp_dir = TempDir::new()?;
    let db_path = temp_dir.path().join("test.db");
    let mut store = Arc::new(SqliteStore::new(db_path).await?);

    // Create NodeService first (it may set up schema)
    let node_service = NodeService::new(&mut store).await?;

    // Create embedding service with custom config using the SAME store
    let nlp_engine = create_test_nlp_engine();
    let node_accessor: Arc<dyn nodespace_core::services::NodeAccessor> =
        Arc::new(node_service.clone());
    let behaviors = node_service.behaviors().clone();
    let embedding_service = NodeEmbeddingService::with_config(
        nlp_engine,
        store.clone(),
        node_accessor,
        behaviors,
        config,
    );

    Ok((embedding_service, node_service, store, temp_dir))
}

/// Test helper: Create a test node via NodeService
async fn create_root_node(service: &NodeService, node_type: &str, content: &str) -> Result<Node> {
    let node = Node::new(node_type.to_string(), content.to_string(), json!({}));
    service.create_node(node.clone()).await?;
    let created = service
        .get_node(&node.id)
        .await?
        .expect("Node should exist");
    Ok(created)
}

/// Test helper: Create a child node under a parent
async fn create_child_node(
    service: &NodeService,
    parent_id: &str,
    node_type: &str,
    content: &str,
) -> Result<Node> {
    let node = Node::new(node_type.to_string(), content.to_string(), json!({}));
    service.create_node(node.clone()).await?;
    service
        .move_node_unchecked(
            &node.id,
            Some(parent_id),
            nodespace_core::services::InsertPosition::Beginning,
        )
        .await?;
    let created = service
        .get_node(&node.id)
        .await?
        .expect("Node should exist");
    Ok(created)
}

// =========================================================================
// Root Node Detection Tests
// =========================================================================

#[tokio::test]
async fn test_is_root_node_with_no_parent() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;

    let root = create_root_node(&node_service, "text", "Root content").await?;

    let is_root = embedding_service.is_root_node(&root.id).await?;
    assert!(is_root, "Node with no parent should be identified as root");
    Ok(())
}

#[tokio::test]
async fn test_is_root_node_with_parent() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;

    let root = create_root_node(&node_service, "text", "Root").await?;
    let child = create_child_node(&node_service, &root.id, "text", "Child").await?;

    let is_root = embedding_service.is_root_node(&child.id).await?;
    assert!(
        !is_root,
        "Node with parent should not be identified as root"
    );
    Ok(())
}

#[tokio::test]
async fn test_find_embedding_root_id_for_root_node() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;

    let root = create_root_node(&node_service, "text", "Root").await?;

    let found_root_id = embedding_service.find_embedding_root_id(&root.id).await?;
    assert_eq!(found_root_id, root.id, "Root should find itself");
    Ok(())
}

#[tokio::test]
async fn test_find_embedding_root_id_for_deep_child() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;

    // Create a tree: root -> child1 -> child2 -> child3
    let root = create_root_node(&node_service, "text", "Root").await?;
    let child1 = create_child_node(&node_service, &root.id, "text", "Child1").await?;
    let child2 = create_child_node(&node_service, &child1.id, "text", "Child2").await?;
    let child3 = create_child_node(&node_service, &child2.id, "text", "Child3").await?;

    let found_root_id = embedding_service.find_embedding_root_id(&child3.id).await?;
    assert_eq!(
        found_root_id, root.id,
        "Deep child should find correct root"
    );
    Ok(())
}

/// Behavior-driven embeddability test (replaces should_embed_root)
#[tokio::test]
async fn test_behavior_driven_embeddable_types() -> Result<()> {
    use nodespace_core::behaviors::NodeBehaviorRegistry;

    let registry = NodeBehaviorRegistry::new();

    // Types whose behaviors return Some from get_embeddable_content for non-empty content
    // table is now correctly embeddable (was excluded from EMBEDDABLE_NODE_TYPES)
    let embeddable_types = vec!["text", "header", "code-block", "schema", "table"];
    for node_type in embeddable_types {
        let behavior = registry.get(node_type).expect("behavior should exist");
        let node = Node::new(node_type.to_string(), "test content".to_string(), json!({}));
        assert!(
            behavior.get_embeddable_content(&node).is_some(),
            "{} should be embeddable",
            node_type
        );
    }
    Ok(())
}

/// Behavior-driven non-embeddability test (replaces should_embed_root)
#[tokio::test]
async fn test_behavior_driven_non_embeddable_types() -> Result<()> {
    use nodespace_core::behaviors::NodeBehaviorRegistry;

    let registry = NodeBehaviorRegistry::new();

    // Types whose behaviors always return None from get_embeddable_content
    let non_embeddable_types = vec![
        "task",
        "project",
        "person",
        "date",
        "collection",
        "query",
        "horizontal-line",
    ];
    for node_type in non_embeddable_types {
        let behavior = registry.get(node_type).expect("behavior should exist");
        let node = Node::new(node_type.to_string(), "test content".to_string(), json!({}));
        assert!(
            behavior.get_embeddable_content(&node).is_none(),
            "{} should not be embeddable",
            node_type
        );
    }
    Ok(())
}

// =========================================================================
// Behavior-Driven Content Extraction Tests
// =========================================================================

/// Test: behavior.get_aggregated_content() collects children for text nodes
#[tokio::test]
async fn test_behavior_aggregated_content_text_node() -> Result<()> {
    use nodespace_core::behaviors::{NodeBehavior, TextNodeBehavior};

    let (_embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;

    // Create tree: root -> child1, child2
    let root = create_root_node(&node_service, "text", "Root").await?;
    let _child1 = create_child_node(&node_service, &root.id, "text", "Child 1").await?;
    let _child2 = create_child_node(&node_service, &root.id, "text", "Child 2").await?;

    let behavior = TextNodeBehavior;
    let aggregated = behavior.get_aggregated_content(&root, &node_service).await;

    assert!(aggregated.is_some());
    let content = aggregated.unwrap();
    assert!(content.contains("Child 1"));
    assert!(content.contains("Child 2"));
    Ok(())
}

/// Test: behavior.get_aggregated_content() skips empty children
#[tokio::test]
async fn test_behavior_aggregated_content_skips_empty() -> Result<()> {
    use nodespace_core::behaviors::{NodeBehavior, TextNodeBehavior};

    let (_embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;

    let root = create_root_node(&node_service, "text", "Root").await?;
    let _empty_child = create_child_node(&node_service, &root.id, "text", "   ").await?;
    let _child = create_child_node(&node_service, &root.id, "text", "Child").await?;

    let behavior = TextNodeBehavior;
    let aggregated = behavior.get_aggregated_content(&root, &node_service).await;

    assert!(aggregated.is_some());
    let content = aggregated.unwrap();
    assert!(content.contains("Child"));
    // Empty child's whitespace content should not contribute
    assert!(!content.contains("   "));
    Ok(())
}

/// Test: non-embeddable task nodes don't produce embeddable content
#[tokio::test]
async fn test_behavior_task_not_embeddable() -> Result<()> {
    use nodespace_core::behaviors::{NodeBehavior, TaskNodeBehavior};

    let node = Node::new(
        "task".to_string(),
        "Do something".to_string(),
        json!({"task": {"status": "open"}}),
    );
    let behavior = TaskNodeBehavior;
    assert!(behavior.get_embeddable_content(&node).is_none());
    Ok(())
}

/// Test: table nodes are embeddable (bug fix)
#[tokio::test]
async fn test_behavior_table_is_embeddable() -> Result<()> {
    use nodespace_core::behaviors::{NodeBehavior, TableNodeBehavior};

    let node = Node::new(
        "table".to_string(),
        "| Col1 | Col2 |\n|------|------|\n| A | B |".to_string(),
        json!({}),
    );
    let behavior = TableNodeBehavior;
    assert!(behavior.get_embeddable_content(&node).is_some());
    Ok(())
}

// =========================================================================
// Queue Management Tests
// =========================================================================

#[tokio::test]
async fn test_queue_for_embedding_root_node() -> Result<()> {
    let (embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let root = create_root_node(&node_service, "text", "Content").await?;

    embedding_service.queue_for_embedding(&root.id).await?;

    // Check that stale marker was created
    let stale_ids = store.get_stale_embedding_root_ids(None, 0, 3).await?;
    assert!(stale_ids.contains(&root.id));
    Ok(())
}

#[tokio::test]
async fn test_queue_for_embedding_child_node() -> Result<()> {
    let (embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let root = create_root_node(&node_service, "text", "Root").await?;
    let child = create_child_node(&node_service, &root.id, "text", "Child").await?;

    // Queue the child
    embedding_service.queue_for_embedding(&child.id).await?;

    // Should have queued the root, not the child
    let stale_ids = store.get_stale_embedding_root_ids(None, 0, 3).await?;
    assert!(stale_ids.contains(&root.id));
    Ok(())
}

#[tokio::test]
async fn test_queue_for_embedding_non_embeddable() -> Result<()> {
    let (embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let task = create_root_node(&node_service, "task", "Do something").await?;

    embedding_service.queue_for_embedding(&task.id).await?;

    // Should not have queued non-embeddable type
    let stale_ids = store.get_stale_embedding_root_ids(None, 0, 3).await?;
    assert!(!stale_ids.contains(&task.id));
    Ok(())
}

/// A decision and a spec are embedding roots: queueing a line of the
/// body marks the root stale. A decision under a parent is not a root, so the
/// parent is queued and the decision is not.
#[tokio::test]
async fn test_decision_and_spec_are_queued_as_roots() -> Result<()> {
    let (embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    for node_type in ["decision", "spec"] {
        let root = create_root_node(&node_service, node_type, "Storage choice").await?;
        let body = create_child_node(&node_service, &root.id, "text", "Portability wins").await?;
        embedding_service.queue_for_embedding(&body.id).await?;
        let stale_ids = store.get_stale_embedding_root_ids(None, 0, 3).await?;
        assert!(
            stale_ids.contains(&root.id),
            "a {node_type} body edit must queue the {node_type}"
        );
        assert!(!stale_ids.contains(&body.id));
    }

    let parent = create_root_node(&node_service, "text", "Design notes").await?;
    let nested = create_child_node(&node_service, &parent.id, "decision", "Nested choice").await?;
    embedding_service.queue_for_embedding(&nested.id).await?;
    let stale_ids = store.get_stale_embedding_root_ids(None, 0, 3).await?;
    assert!(stale_ids.contains(&parent.id));
    assert!(!stale_ids.contains(&nested.id));
    Ok(())
}

#[tokio::test]
async fn test_queue_nodes_for_embedding_deduplicates_roots() -> Result<()> {
    let (embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let root = create_root_node(&node_service, "text", "Root").await?;
    let child1 = create_child_node(&node_service, &root.id, "text", "Child1").await?;
    let child2 = create_child_node(&node_service, &root.id, "text", "Child2").await?;

    // Queue multiple children of the same root
    let node_ids = vec![child1.id.as_str(), child2.id.as_str()];
    embedding_service
        .queue_nodes_for_embedding(&node_ids)
        .await?;

    // Should only queue root once. The queue also holds the core schemas a
    // fresh database seeds, so the count is of this tree's entries.
    let stale_ids = store.get_stale_embedding_root_ids(None, 0, 3).await?;
    assert_eq!(
        stale_ids.iter().filter(|id| **id == root.id).count(),
        1,
        "Should deduplicate to single root queue entry"
    );
    assert!(
        !stale_ids.contains(&child1.id) && !stale_ids.contains(&child2.id),
        "a child is never queued in its own right"
    );
    Ok(())
}

#[tokio::test]
async fn test_process_stale_embeddings_empty_queue() -> Result<()> {
    let (embedding_service, _node_service, _store, _temp_dir) = create_unified_test_env().await?;

    let processed = embedding_service.process_stale_embeddings(None).await?;
    assert_eq!(processed, 0, "Should process 0 items from empty queue");
    Ok(())
}

/// A root whose embedding failed every retry is embedded again after its
/// next edit. Without a model every attempt fails, as it does when inference
/// keeps failing, so this drives the real processor and edit path and
/// asserts the queue.
#[tokio::test]
async fn test_an_edit_gives_a_failed_root_a_fresh_retry_budget() -> Result<()> {
    let config = EmbeddingConfig {
        debounce_duration_secs: 0,
        ..EmbeddingConfig::default()
    };
    let max_retries = config.max_retries;
    let (embedding_service, node_service, store, _temp_dir) =
        create_unified_test_env_with_config(config).await?;
    let root = create_root_node(&node_service, "text", "Field notes").await?;
    embedding_service.queue_for_embedding(&root.id).await?;
    let queued = || async {
        store
            .get_stale_embedding_root_ids(None, 0, max_retries)
            .await
            .map(|ids| ids.contains(&root.id))
    };

    // Each pass fails the root once. The limit covers every seeded marker,
    // so the root is in every pass.
    for _ in 0..max_retries {
        assert!(queued().await?, "queued until its retries are used up");
        embedding_service
            .process_stale_embeddings(Some(10_000))
            .await?;
    }
    assert!(!queued().await?, "its retries are used up");

    node_service
        .update_node(
            &root.id,
            root.version,
            nodespace_core::models::NodeUpdate::new().with_content("Field notes, revised".into()),
        )
        .await?;

    // The edit queues the root from a spawned task.
    let mut requeued = false;
    for _ in 0..100 {
        if queued().await? {
            requeued = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(requeued, "an edit must queue the root again");
    let rows = store.get_embeddings(&root.id).await?;
    assert!(
        rows.iter()
            .all(|e| e.error_count == 0 && e.last_error.is_none()),
        "with a fresh retry budget: {rows:?}"
    );
    Ok(())
}

// =========================================================================
// Configuration Tests
// =========================================================================

/// The retry limit in the service's configuration decides how many failed
/// passes a root gets. Without a model every attempt fails, as it does when
/// inference keeps failing, so one pass with a limit of one uses the budget up.
#[tokio::test]
async fn test_the_configured_retry_limit_bounds_the_passes_over_a_failing_root() -> Result<()> {
    let config = EmbeddingConfig {
        debounce_duration_secs: 0,
        max_retries: 1,
        ..EmbeddingConfig::default()
    };
    let (embedding_service, node_service, store, _temp_dir) =
        create_unified_test_env_with_config(config).await?;
    let root = create_root_node(&node_service, "text", "Field notes").await?;
    embedding_service.queue_for_embedding(&root.id).await?;
    let queued = || async {
        store
            .get_stale_embedding_root_ids(None, 0, 1)
            .await
            .map(|ids| ids.contains(&root.id))
    };
    assert!(queued().await?, "queued before any pass");

    // A second pass finds nothing left to try once the limit is used up, so the
    // root is failed exactly once, not once per pass.
    for _ in 0..2 {
        embedding_service
            .process_stale_embeddings(Some(10_000))
            .await?;
    }

    assert!(!queued().await?, "one failed pass uses up a limit of one");
    let rows = store.get_embeddings(&root.id).await?;
    assert!(
        !rows.is_empty() && rows.iter().all(|e| e.error_count == 1),
        "the root failed once and was not tried again: {rows:?}"
    );
    Ok(())
}

// =========================================================================
// Edge Cases and Error Handling Tests
// =========================================================================

#[tokio::test]
async fn test_concurrent_queue_operations() -> Result<()> {
    use tokio::task::JoinSet;

    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let embedding_service = Arc::new(embedding_service);

    // Create multiple roots
    let mut root_ids = Vec::new();
    for i in 1..=5 {
        let root = create_root_node(&node_service, "text", &format!("Content {}", i)).await?;
        root_ids.push(root.id);
    }

    // Queue all concurrently
    let mut tasks = JoinSet::new();
    for root_id in root_ids {
        let svc = embedding_service.clone();
        tasks.spawn(async move { svc.queue_for_embedding(&root_id).await });
    }

    // Wait for all to complete
    let mut success_count = 0;
    while let Some(result) = tasks.join_next().await {
        if result.unwrap().is_ok() {
            success_count += 1;
        }
    }

    assert_eq!(
        success_count, 5,
        "All concurrent queue operations should succeed"
    );
    Ok(())
}

// =========================================================================
// Semantic Search / KNN Tests
// =========================================================================
// Note: These tests use mock embeddings to test the database-level KNN search
// functionality without requiring an initialized NLP engine.

#[tokio::test]
async fn test_knn_search_with_mock_embeddings() -> Result<()> {
    use nodespace_core::models::NewEmbedding;

    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    // Create test nodes
    let node1 = create_root_node(&node_service, "text", "First document about cats").await?;
    let node2 = create_root_node(&node_service, "text", "Second document about dogs").await?;
    let node3 = create_root_node(&node_service, "text", "Third document about birds").await?;

    // Create mock embeddings (768-dimensional vectors as used by nomic-embed-text)
    // We use simple patterns where similar content has similar vectors
    let mut vec1 = vec![0.0f32; 768];
    vec1[0] = 1.0; // "cats" direction
    vec1[1] = 0.5;

    let mut vec2 = vec![0.0f32; 768];
    vec2[0] = 0.9; // Similar to cats (dogs)
    vec2[1] = 0.6;

    let mut vec3 = vec![0.0f32; 768];
    vec3[0] = 0.1; // Different (birds)
    vec3[1] = 0.9;

    // Insert mock embeddings
    store
        .upsert_embeddings(
            &node1.id,
            vec![NewEmbedding {
                node_id: node1.id.clone(),
                vector: vec1.clone(),
                model_name: Some("test-model".to_string()),
                chunk_index: 0,
                chunk_start: 0,
                chunk_end: 100,
                total_chunks: 1,
                content_hash: "hash1".to_string(),
                token_count: 10,
            }],
            chrono::Utc::now(),
        )
        .await?;

    store
        .upsert_embeddings(
            &node2.id,
            vec![NewEmbedding {
                node_id: node2.id.clone(),
                vector: vec2,
                model_name: Some("test-model".to_string()),
                chunk_index: 0,
                chunk_start: 0,
                chunk_end: 100,
                total_chunks: 1,
                content_hash: "hash2".to_string(),
                token_count: 10,
            }],
            chrono::Utc::now(),
        )
        .await?;

    store
        .upsert_embeddings(
            &node3.id,
            vec![NewEmbedding {
                node_id: node3.id.clone(),
                vector: vec3,
                model_name: Some("test-model".to_string()),
                chunk_index: 0,
                chunk_start: 0,
                chunk_end: 100,
                total_chunks: 1,
                content_hash: "hash3".to_string(),
                token_count: 10,
            }],
            chrono::Utc::now(),
        )
        .await?;

    // Search with a query vector similar to node1 (cats)
    let results = store.search_embeddings(&vec1, 10, Some(0.5)).await?;

    // Should find results
    assert!(!results.is_empty(), "KNN search should return results");

    // First result should be node1 (exact match)
    assert_eq!(
        results[0].node_id, node1.id,
        "First result should be the exact match"
    );
    assert!(
        (results[0].max_similarity - 1.0).abs() < 0.001,
        "Exact match should have max_similarity ~1.0"
    );
    // For a single chunk document, density = 1/1 = 1.0, so score = max_similarity * 1.30
    assert!(
        (results[0].score - results[0].max_similarity * 1.3).abs() < 0.001,
        "Single chunk score should equal max_similarity * 1.3 (density boost with density=1.0)"
    );
    assert_eq!(
        results[0].matching_chunks, 1,
        "Should have 1 matching chunk"
    );

    // Second result should be node2 (similar to cats)
    if results.len() > 1 {
        assert_eq!(
            results[1].node_id, node2.id,
            "Second result should be the similar node"
        );
    }

    Ok(())
}

#[tokio::test]
async fn test_knn_search_respects_threshold() -> Result<()> {
    use nodespace_core::models::NewEmbedding;

    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let node1 = create_root_node(&node_service, "text", "Test document").await?;

    // Create a mock embedding
    let mut vec1 = vec![0.0f32; 768];
    vec1[0] = 1.0;
    vec1[1] = 0.5;

    store
        .upsert_embeddings(
            &node1.id,
            vec![NewEmbedding {
                node_id: node1.id.clone(),
                vector: vec1.clone(),
                model_name: Some("test-model".to_string()),
                chunk_index: 0,
                chunk_start: 0,
                chunk_end: 100,
                total_chunks: 1,
                content_hash: "hash1".to_string(),
                token_count: 10,
            }],
            chrono::Utc::now(),
        )
        .await?;

    // Create a query vector with some similarity but not high
    // This vector shares some components with vec1 but is different
    let mut query_vec = vec![0.0f32; 768];
    query_vec[0] = 0.3; // Some overlap with vec1
    query_vec[1] = 0.1;
    query_vec[2] = 0.9; // Different direction

    // Search with high threshold (0.9) - should find nothing since similarity is ~0.3
    let results = store.search_embeddings(&query_vec, 10, Some(0.9)).await?;
    assert!(
        results.is_empty(),
        "High threshold should filter out low-similarity results"
    );

    // Search with low threshold (0.1) - should find the node
    let results = store.search_embeddings(&query_vec, 10, Some(0.1)).await?;
    assert!(!results.is_empty(), "Low threshold should include results");

    Ok(())
}

#[tokio::test]
async fn test_knn_search_with_multiple_chunks() -> Result<()> {
    use nodespace_core::models::NewEmbedding;

    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let node1 =
        create_root_node(&node_service, "text", "Long document with multiple chunks").await?;

    // Create multiple chunk embeddings for the same node
    let mut vec_chunk1 = vec![0.0f32; 768];
    vec_chunk1[0] = 0.8;
    vec_chunk1[1] = 0.2;

    let mut vec_chunk2 = vec![0.0f32; 768];
    vec_chunk2[0] = 0.9;
    vec_chunk2[1] = 0.3;

    store
        .upsert_embeddings(
            &node1.id,
            vec![
                NewEmbedding {
                    node_id: node1.id.clone(),
                    vector: vec_chunk1,
                    model_name: Some("test-model".to_string()),
                    chunk_index: 0,
                    chunk_start: 0,
                    chunk_end: 500,
                    total_chunks: 2,
                    content_hash: "hash1".to_string(),
                    token_count: 100,
                },
                NewEmbedding {
                    node_id: node1.id.clone(),
                    vector: vec_chunk2.clone(),
                    model_name: Some("test-model".to_string()),
                    chunk_index: 1,
                    chunk_start: 500,
                    chunk_end: 1000,
                    total_chunks: 2,
                    content_hash: "hash1".to_string(),
                    token_count: 100,
                },
            ],
            chrono::Utc::now(),
        )
        .await?;

    // Query with vector similar to chunk2
    let results = store.search_embeddings(&vec_chunk2, 10, Some(0.5)).await?;

    // Should return only one result per node (grouped by node)
    assert_eq!(results.len(), 1, "Should group multiple chunks by node");

    // Should return the best similarity (from chunk2)
    assert!(
        results[0].max_similarity > 0.99,
        "Should return best chunk similarity"
    );

    // With 2 matching chunks out of 2 total (density=1.0), score should be boosted
    // Score = max_similarity * (1 + 0.3 * 1.0) = max_similarity * 1.30
    assert_eq!(
        results[0].matching_chunks, 2,
        "Should have both chunks counted"
    );
    // Score must reflect the density boost: max_sim * 1.30 (density=1.0)
    let expected_score = results[0].max_similarity * 1.30;
    assert!(
        (results[0].score - expected_score).abs() < 0.01,
        "Score should equal max_similarity * 1.30 for density=1.0, expected {:.4}, got {:.4}",
        expected_score,
        results[0].score
    );

    Ok(())
}

/// Test that match density ratio score formula is applied correctly
///
/// Validates formula: score = max_similarity * (1.0 + 0.3 * (matching_chunks / total_chunks))
///
/// Two documents with identical max_similarity but different total_chunks:
/// - Document A: 2 total chunks (density = matching/2)
/// - Document B: 5 total chunks (density = matching/5)
///
/// For the same number of matching chunks, Doc A has higher density and thus higher score.
#[tokio::test]
async fn test_multi_chunk_scoring_density_boost() -> Result<()> {
    use nodespace_core::models::NewEmbedding;

    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    // Document A: 2-chunk doc — both chunks aligned with query
    let doc_a = create_root_node(&node_service, "text", "Small precise document").await?;

    // Document B: 5-chunk doc — all chunks aligned with query, same similarity
    let doc_b = create_root_node(&node_service, "text", "Larger document same similarity").await?;

    // Query vector
    let mut query_vec = vec![0.0f32; 768];
    query_vec[0] = 1.0;

    // Doc A: 2 chunks, total_chunks=2, similarity ~0.80
    let chunks_a: Vec<NewEmbedding> = (0..2i32)
        .map(|i| {
            let mut vec = vec![0.0f32; 768];
            vec[0] = 0.80;
            vec[1] = 0.4 + (i as f32 * 0.05);
            NewEmbedding {
                node_id: doc_a.id.clone(),
                vector: vec,
                model_name: Some("test-model".to_string()),
                chunk_index: i,
                chunk_start: i * 200,
                chunk_end: (i + 1) * 200,
                total_chunks: 2,
                content_hash: "hash-a".to_string(),
                token_count: 100,
            }
        })
        .collect();
    store
        .upsert_embeddings(&doc_a.id, chunks_a, chrono::Utc::now())
        .await?;

    // Doc B: 5 chunks, total_chunks=5, same similarity ~0.80
    let chunks_b: Vec<NewEmbedding> = (0..5i32)
        .map(|i| {
            let mut vec = vec![0.0f32; 768];
            vec[0] = 0.80;
            vec[1] = 0.4 + (i as f32 * 0.05);
            NewEmbedding {
                node_id: doc_b.id.clone(),
                vector: vec,
                model_name: Some("test-model".to_string()),
                chunk_index: i,
                chunk_start: i * 200,
                chunk_end: (i + 1) * 200,
                total_chunks: 5,
                content_hash: "hash-b".to_string(),
                token_count: 100,
            }
        })
        .collect();
    store
        .upsert_embeddings(&doc_b.id, chunks_b, chrono::Utc::now())
        .await?;

    // Search
    let results = store.search_embeddings(&query_vec, 10, Some(0.5)).await?;

    assert!(
        results.len() >= 2,
        "Should return at least both documents, got {}",
        results.len()
    );

    let doc_a_result = results.iter().find(|r| r.node_id == doc_a.id);
    let doc_b_result = results.iter().find(|r| r.node_id == doc_b.id);

    assert!(doc_a_result.is_some(), "Document A should be in results");
    assert!(doc_b_result.is_some(), "Document B should be in results");

    let doc_a_result = doc_a_result.unwrap();
    let doc_b_result = doc_b_result.unwrap();

    // Verify the density formula is applied correctly for each doc
    // Doc A: matching/2 total chunks
    // Doc B: matching/5 total chunks
    let density_a = doc_a_result.matching_chunks as f64 / 2.0; // total_chunks=2
    let density_b = doc_b_result.matching_chunks as f64 / 5.0; // total_chunks=5
    let expected_score_a = doc_a_result.max_similarity * (1.0 + 0.3 * density_a);
    let expected_score_b = doc_b_result.max_similarity * (1.0 + 0.3 * density_b);

    assert!(
        (doc_a_result.score - expected_score_a).abs() < 0.01,
        "Doc A score should match density formula: expected {:.4}, got {:.4}",
        expected_score_a,
        doc_a_result.score
    );
    assert!(
        (doc_b_result.score - expected_score_b).abs() < 0.01,
        "Doc B score should match density formula: expected {:.4}, got {:.4}",
        expected_score_b,
        doc_b_result.score
    );

    // Both docs have same max_similarity and all chunks matching, but different total_chunks.
    // Doc A: density = 2/2 = 1.0 → boost = 1.30
    // Doc B: density = 5/5 = 1.0 → boost = 1.30
    // Both should get the same score (same density when all chunks match)
    assert!(
        (doc_a_result.score - doc_b_result.score).abs() < 0.05,
        "Docs with same max_sim and all-matching chunks (density=1.0) should score equally regardless of size: Doc A={:.3}, Doc B={:.3}",
        doc_a_result.score,
        doc_b_result.score,
    );

    Ok(())
}

/// Test that partial match density (density < 1.0) ranks below full density (density = 1.0)
///
/// Validates the key property of the density formula: a document with higher max_similarity
/// but low density (few matching chunks out of many total) should lose to a document with
/// lower max_similarity but perfect density (all chunks matching).
///
/// Setup:
/// - Doc A: 2 embeddings stored, total_chunks=2, max_sim=0.80 → density=1.0 → score ≈ 1.04
/// - Doc B: 2 embeddings stored, total_chunks=10, max_sim=0.85 → density=0.2 → score ≈ 0.90
///
/// Doc A wins despite lower max_sim because matching_chunks/total_chunks = 1.0 vs 0.2.
/// The total_chunks=10 is stored in the embedding field to simulate a large document
/// where only 2 of 10 chunks were indexed near the query vector.
#[tokio::test]
async fn test_partial_density_ranks_below_full_density() -> Result<()> {
    use nodespace_core::models::NewEmbedding;

    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    // Doc A: 2 chunks stored, total_chunks=2 (density will be 1.0)
    let doc_a = create_root_node(
        &node_service,
        "text",
        "Small precise document, full density",
    )
    .await?;
    // Doc B: 2 chunks stored, but total_chunks=10 (density will be 0.2)
    let doc_b = create_root_node(
        &node_service,
        "text",
        "Large document with sparse match, partial density",
    )
    .await?;

    // Query vector
    let mut query_vec = vec![0.0f32; 768];
    query_vec[0] = 1.0;

    // Doc A: max_sim ~0.80, density = 2/2 = 1.0 → score = 0.80 * 1.30 ≈ 1.04
    let chunks_a: Vec<NewEmbedding> = (0..2i32)
        .map(|i| {
            let mut vec = vec![0.0f32; 768];
            vec[0] = 0.80;
            vec[1] = 0.45 + (i as f32 * 0.05);
            NewEmbedding {
                node_id: doc_a.id.clone(),
                vector: vec,
                model_name: Some("test-model".to_string()),
                chunk_index: i,
                chunk_start: i * 200,
                chunk_end: (i + 1) * 200,
                total_chunks: 2, // All 2 chunks are stored → density = 2/2 = 1.0
                content_hash: "hash-a-partial".to_string(),
                token_count: 100,
            }
        })
        .collect();
    store
        .upsert_embeddings(&doc_a.id, chunks_a, chrono::Utc::now())
        .await?;

    // Doc B: max_sim ~0.85, but total_chunks=10 while only 2 are stored.
    // density = 2/10 = 0.2 → score = 0.85 * (1 + 0.3 * 0.2) = 0.85 * 1.06 ≈ 0.901
    let chunks_b: Vec<NewEmbedding> = (0..2i32)
        .map(|i| {
            let mut vec = vec![0.0f32; 768];
            vec[0] = 0.85;
            vec[1] = 0.45 + (i as f32 * 0.05);
            NewEmbedding {
                node_id: doc_b.id.clone(),
                vector: vec,
                model_name: Some("test-model".to_string()),
                chunk_index: i,
                chunk_start: i * 200,
                chunk_end: (i + 1) * 200,
                total_chunks: 10, // Only 2 of 10 chunks stored → density = 2/10 = 0.2
                content_hash: "hash-b-partial".to_string(),
                token_count: 100,
            }
        })
        .collect();
    store
        .upsert_embeddings(&doc_b.id, chunks_b, chrono::Utc::now())
        .await?;

    let results = store.search_embeddings(&query_vec, 10, Some(0.5)).await?;

    assert!(
        results.len() >= 2,
        "Should return at least both documents, got {}",
        results.len()
    );

    let doc_a_result = results.iter().find(|r| r.node_id == doc_a.id);
    let doc_b_result = results.iter().find(|r| r.node_id == doc_b.id);

    assert!(
        doc_a_result.is_some(),
        "Document A (full density) should be in results"
    );
    assert!(
        doc_b_result.is_some(),
        "Document B (partial density) should be in results"
    );

    let doc_a_result = doc_a_result.unwrap();
    let doc_b_result = doc_b_result.unwrap();

    // Verify the density values are as expected
    assert_eq!(
        doc_a_result.matching_chunks, 2,
        "Doc A should have 2 matching chunks"
    );
    // Doc B also returns 2 matching chunks (those are the only ones stored)
    assert_eq!(
        doc_b_result.matching_chunks, 2,
        "Doc B should have 2 matching chunks"
    );

    // Verify the formula gives the expected density for each doc
    // Doc A: density = 2/2 = 1.0
    let density_a = 2.0f64 / 2.0;
    let expected_score_a = doc_a_result.max_similarity * (1.0 + 0.3 * density_a);
    assert!(
        (doc_a_result.score - expected_score_a).abs() < 0.01,
        "Doc A score should reflect density=1.0: expected {:.4}, got {:.4}",
        expected_score_a,
        doc_a_result.score
    );

    // Doc B: density = 2/10 = 0.2
    let density_b = 2.0f64 / 10.0;
    let expected_score_b = doc_b_result.max_similarity * (1.0 + 0.3 * density_b);
    assert!(
        (doc_b_result.score - expected_score_b).abs() < 0.01,
        "Doc B score should reflect density=0.2: expected {:.4}, got {:.4}",
        expected_score_b,
        doc_b_result.score
    );

    // Doc A (full density, lower max_sim) must outrank Doc B (partial density, higher max_sim)
    assert!(
        doc_a_result.score > doc_b_result.score,
        "Full-density doc (score={:.4}) should outrank partial-density doc (score={:.4}) despite lower max_similarity",
        doc_a_result.score,
        doc_b_result.score
    );

    Ok(())
}

/// Test that threshold filters by composite score, not raw similarity
///
/// This test verifies that the threshold parameter filters results based on the
/// composite score (which includes breadth boost) rather than raw similarity.
///
/// A document with:
/// - raw max_similarity below the threshold
/// - but composite_score above the threshold (due to multiple matching chunks)
/// SHOULD be returned (this was the bug - it was being filtered out).
#[tokio::test]
async fn test_threshold_filters_by_composite_score_not_raw_similarity() -> Result<()> {
    use nodespace_core::models::NewEmbedding;

    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    // Create a document that will have multiple matching chunks
    let doc = create_root_node(
        &node_service,
        "text",
        "Multi-chunk document for threshold test",
    )
    .await?;

    // Create a normalized query vector (unit vector in first dimension)
    let mut query_vec = vec![0.0f32; 768];
    query_vec[0] = 1.0;

    // Create 5 chunks with carefully calculated similarity
    // For cosine similarity with query [1,0,0,...]:
    // cos(θ) = v[0] / ||v||
    // To get similarity ~0.68, we need v[0]/||v|| = 0.68
    // If v = [0.68, 0.73, 0, ...], ||v|| = sqrt(0.68^2 + 0.73^2) = sqrt(0.9953) ≈ 0.9976
    // cos(θ) = 0.68 / 0.9976 ≈ 0.682
    let chunks: Vec<NewEmbedding> = (0..5)
        .map(|i| {
            let mut vec = vec![0.0f32; 768];
            // Base component aligned with query
            vec[0] = 0.68;
            // Orthogonal component to control the magnitude (and thus similarity)
            // Higher orthogonal component = lower similarity
            vec[1] = 0.73 + (i as f32 * 0.02); // Slightly varying similarities

            NewEmbedding {
                node_id: doc.id.clone(),
                vector: vec,
                model_name: Some("test-model".to_string()),
                chunk_index: i,
                chunk_start: i * 200,
                chunk_end: (i + 1) * 200,
                total_chunks: 5,
                content_hash: "hash-787".to_string(),
                token_count: 100,
            }
        })
        .collect();

    store
        .upsert_embeddings(&doc.id, chunks, chrono::Utc::now())
        .await?;

    // First, get the document with a low threshold to see its actual scores
    let low_threshold_results = store.search_embeddings(&query_vec, 10, Some(0.3)).await?;
    assert!(
        !low_threshold_results.is_empty(),
        "Should find document with low threshold"
    );

    let result = &low_threshold_results[0];
    assert_eq!(result.node_id, doc.id);

    // Log the actual values for debugging
    println!(
        "Document scores - max_similarity: {:.4}, matching_chunks: {}, composite_score: {:.4}",
        result.max_similarity, result.matching_chunks, result.score
    );

    // Verify the composite score formula is applied correctly (density ratio)
    // With 5 matching chunks out of 5 total: density = 1.0
    // composite = max_similarity * (1.0 + 0.3 * 1.0) = max_similarity * 1.30
    let density = result.matching_chunks as f64 / 5.0; // total_chunks=5
    let expected_composite = result.max_similarity * (1.0 + 0.3 * density);
    assert!(
        (result.score - expected_composite).abs() < 0.01,
        "Composite score should match density formula: expected {}, got {}",
        expected_composite,
        result.score
    );

    // KEY TEST: Find a threshold between raw_similarity and composite_score
    // With 5/5 chunks, density = 1.0, density_factor = 1.30
    // If max_similarity = 0.68, composite = 0.68 * 1.30 ≈ 0.88
    // We choose a threshold between them
    let threshold = (result.max_similarity + result.score) / 2.0;

    println!(
        "Using threshold {:.4} (between raw {:.4} and composite {:.4})",
        threshold, result.max_similarity, result.score
    );

    // Verify our test setup: raw_similarity < threshold < composite_score
    assert!(
        result.max_similarity < threshold,
        "Test setup: raw_similarity ({}) should be below threshold ({})",
        result.max_similarity,
        threshold
    );
    assert!(
        result.score > threshold,
        "Test setup: composite_score ({}) should be above threshold ({})",
        result.score,
        threshold
    );

    // Now the actual test - search with the threshold
    let threshold_results = store
        .search_embeddings(&query_vec, 10, Some(threshold))
        .await?;

    // The document SHOULD be returned
    // OLD behavior (bug): document NOT returned because raw_similarity < threshold
    // NEW behavior (fix): document IS returned because composite_score > threshold
    assert!(
        !threshold_results.is_empty(),
        "Document with raw_similarity {:.4} and composite_score {:.4} should be returned with threshold {:.4}",
        result.max_similarity,
        result.score,
        threshold
    );

    let threshold_result = threshold_results.iter().find(|r| r.node_id == doc.id);
    assert!(
        threshold_result.is_some(),
        "Document should be in results because composite_score ({:.4}) > threshold ({:.4})",
        result.score,
        threshold
    );

    Ok(())
}

// =========================================================================
// Title inclusion in embeddings + title keyword boost tests
// =========================================================================

/// Test that title keyword boost is applied when a query term matches the node title
///
/// Uses mock embeddings to test Rust-side scoring logic without an NLP engine.
/// The boost is applied in semantic_search(), which is tested here via search_embeddings()
/// + manual score inspection.
#[tokio::test]
async fn test_title_keyword_boost_applied() -> Result<()> {
    use nodespace_core::models::NewEmbedding;
    use nodespace_core::services::embedding_service::TITLE_BOOST;

    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    // Doc with a title that matches likely query terms
    let mut titled_doc = Node::new(
        "text".to_string(),
        "Explains how data flows from backend to UI".to_string(),
        json!({}),
    );
    titled_doc.title = Some("Frontend State Persistence".to_string());
    node_service.create_node(titled_doc.clone()).await?;

    // Doc without a matching title but similar base similarity
    let untitled_doc = create_root_node(
        &node_service,
        "text",
        "Data persistence patterns and state management",
    )
    .await?;

    // Both docs get the same mock embedding vector (equal base similarity)
    let shared_vec: Vec<f32> = {
        let mut v = vec![0.0f32; 768];
        v[0] = 0.9;
        v[1] = 0.3;
        v
    };

    store
        .upsert_embeddings(
            &titled_doc.id,
            vec![NewEmbedding {
                node_id: titled_doc.id.clone(),
                vector: shared_vec.clone(),
                model_name: Some("test-model".to_string()),
                chunk_index: 0,
                chunk_start: 0,
                chunk_end: 100,
                total_chunks: 1,
                content_hash: "hash-titled".to_string(),
                token_count: 10,
            }],
            chrono::Utc::now(),
        )
        .await?;

    store
        .upsert_embeddings(
            &untitled_doc.id,
            vec![NewEmbedding {
                node_id: untitled_doc.id.clone(),
                vector: shared_vec.clone(),
                model_name: Some("test-model".to_string()),
                chunk_index: 0,
                chunk_start: 0,
                chunk_end: 100,
                total_chunks: 1,
                content_hash: "hash-untitled".to_string(),
                token_count: 10,
            }],
            chrono::Utc::now(),
        )
        .await?;

    // Retrieve raw scores from DB (no title boost applied here)
    let raw_results = store.search_embeddings(&shared_vec, 10, Some(0.5)).await?;

    assert!(
        raw_results.len() >= 2,
        "Both documents should be returned with low threshold"
    );

    // Both should have the same raw composite_score (identical vectors, single chunk)
    let raw_titled = raw_results.iter().find(|r| r.node_id == titled_doc.id);
    let raw_untitled = raw_results.iter().find(|r| r.node_id == untitled_doc.id);
    assert!(
        raw_titled.is_some(),
        "Titled doc should appear in raw results"
    );
    assert!(
        raw_untitled.is_some(),
        "Untitled doc should appear in raw results"
    );

    let raw_score_titled = raw_titled.unwrap().score;
    let raw_score_untitled = raw_untitled.unwrap().score;

    // Scores should be equal before boost (same vector, same chunk count)
    assert!(
        (raw_score_titled - raw_score_untitled).abs() < 0.001,
        "Raw scores should be equal before boost, got titled={}, untitled={}",
        raw_score_titled,
        raw_score_untitled
    );

    // Simulate what semantic_search does: apply title boost
    // Query term "persistence" appears in titled doc's title "Frontend State Persistence"
    let query_terms = ["persistence"];
    let titled_title = titled_doc.title.as_deref().unwrap_or("").to_lowercase();
    let has_title_match = query_terms
        .iter()
        .any(|t| titled_title.contains(&t.to_lowercase()));
    assert!(
        has_title_match,
        "Query term 'persistence' should match titled doc title"
    );

    let boosted_titled_score = raw_score_titled + TITLE_BOOST;
    let untouched_untitled_score = raw_score_untitled;

    assert!(
        boosted_titled_score > untouched_untitled_score,
        "Titled doc (score {}) should rank above untitled doc (score {}) after title boost",
        boosted_titled_score,
        untouched_untitled_score
    );

    // Verify the boost amount
    assert!(
        (boosted_titled_score - untouched_untitled_score - TITLE_BOOST).abs() < 0.001,
        "Boost should be exactly TITLE_BOOST ({})",
        TITLE_BOOST
    );

    Ok(())
}

// =========================================================================
// Hybrid Search Tests
// =========================================================================

/// Ids from the keyword half, in rank order.
async fn title_hits(store: &SqliteStore, query: &str) -> Result<Vec<String>> {
    Ok(store
        .bm25_search_titles(query, 50, false)
        .await?
        .into_iter()
        .map(|(id, _)| id)
        .collect())
}

/// The keyword half finds a root by a word in its title.
#[tokio::test]
async fn test_bm25_search_titles_finds_root_by_title() -> Result<()> {
    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let doc = create_root_node(
        &node_service,
        "text",
        "SharedNodeStore debounce persistence coordinator pattern",
    )
    .await?;
    let other = create_root_node(&node_service, "text", "Unrelated content about cats").await?;

    let hits = title_hits(&store, "persistence").await?;

    assert!(hits.contains(&doc.id), "should find the root by its title");
    assert!(
        !hits.contains(&other.id),
        "should not find an unrelated root"
    );

    Ok(())
}

/// A word that appears only in a child line is never matched: the child has no
/// title, and the keyword half does not walk from a child to its root. Covers a
/// child under a `text` root, a `task`, a `date` page and an `agent-guidance`
/// root — the last three are the non-embeddable roots whose children search
/// used to return bare.
#[tokio::test]
async fn test_bm25_search_titles_never_matches_child_lines() -> Result<()> {
    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    node_service.ensure_date_exists("2026-09-23").await?;
    let text_root = create_root_node(&node_service, "text", "Overview document").await?;
    let task_root = create_root_node(&node_service, "task", "Ship the release").await?;
    let guidance_root = create_root_node(&node_service, "agent-guidance", "Local agent").await?;

    let mut children = Vec::new();
    for parent in [
        text_root.id.as_str(),
        task_root.id.as_str(),
        "2026-09-23",
        guidance_root.id.as_str(),
    ] {
        children.push(
            create_child_node(
                &node_service,
                parent,
                "text",
                "clarification before deleting zebrawood",
            )
            .await?,
        );
    }

    let hits = title_hits(&store, "zebrawood clarification").await?;
    assert!(
        hits.is_empty(),
        "a word only in child lines must match nothing — neither the child nor its root: {hits:?}"
    );
    for child in &children {
        assert_eq!(child.title, None, "a child line must carry no title");
    }

    Ok(())
}

/// The embedding root is always the tree root, even under a non-embeddable
/// root: a line on a date page or under a task never becomes an embedding root
/// of its own, so it carries no vector and search never returns it bare.
#[tokio::test]
async fn test_embedding_root_is_tree_root_under_non_embeddable_roots() -> Result<()> {
    let (_embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;

    node_service.ensure_date_exists("2026-09-23").await?;
    let task = create_root_node(&node_service, "task", "Ship the release").await?;

    for root in ["2026-09-23", task.id.as_str()] {
        let child = create_child_node(&node_service, root, "text", "a journal line").await?;
        let grandchild = create_child_node(&node_service, &child.id, "text", "detail").await?;
        for id in [&child.id, &grandchild.id] {
            assert_eq!(node_service.get_embedding_root_id(id).await?, root);
        }
    }

    Ok(())
}

/// Title follows rootness across moves: indenting a root under a parent drops
/// its title (and its title-index row), and moving it back to root restores
/// both. Without this an indented document stays keyword-findable as a bare
/// child line.
#[tokio::test]
async fn test_move_rederives_title_from_rootness() -> Result<()> {
    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let parent = create_root_node(&node_service, "text", "Parent document").await?;
    let moved = create_root_node(&node_service, "text", "Quokka habitat notes").await?;
    assert_eq!(moved.title.as_deref(), Some("Quokka habitat notes"));
    assert_eq!(title_hits(&store, "quokka").await?, vec![moved.id.clone()]);

    node_service
        .move_node_unchecked(
            &moved.id,
            Some(&parent.id),
            nodespace_core::services::InsertPosition::End,
        )
        .await?;
    let indented = node_service.get_node(&moved.id).await?.expect("node");
    assert_eq!(indented.title, None, "an indented node carries no title");
    assert!(title_hits(&store, "quokka").await?.is_empty());

    node_service
        .move_node_unchecked(
            &moved.id,
            None,
            nodespace_core::services::InsertPosition::End,
        )
        .await?;
    let outdented = node_service.get_node(&moved.id).await?.expect("node");
    assert_eq!(outdented.title.as_deref(), Some("Quokka habitat notes"));
    assert_eq!(title_hits(&store, "quokka").await?, vec![moved.id.clone()]);

    Ok(())
}

/// The same through the relationship API: adding a `has_child` edge drops the
/// child's title, deleting it restores the title.
#[tokio::test]
async fn test_has_child_edge_rederives_title_from_rootness() -> Result<()> {
    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let parent = create_root_node(&node_service, "text", "Parent document").await?;
    let child = create_root_node(&node_service, "text", "Wombat burrow survey").await?;

    node_service
        .create_relationship(&parent.id, "has_child", &child.id, json!({}))
        .await?;
    assert_eq!(
        node_service.get_node(&child.id).await?.expect("node").title,
        None
    );
    assert!(title_hits(&store, "wombat").await?.is_empty());

    node_service
        .delete_relationship(&parent.id, "has_child", &child.id)
        .await?;
    assert_eq!(
        node_service
            .get_node(&child.id)
            .await?
            .expect("node")
            .title
            .as_deref(),
        Some("Wombat burrow survey")
    );
    assert_eq!(title_hits(&store, "wombat").await?, vec![child.id.clone()]);

    Ok(())
}

/// Roots that aren't embedded — a task, a date page, a user-defined record —
/// are found by their title.
#[tokio::test]
async fn test_bm25_search_titles_finds_task_date_and_record_titles() -> Result<()> {
    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let task = create_root_node(&node_service, "task", "Renew the Contoso contract").await?;
    node_service.ensure_date_exists("2026-09-23").await?;

    assert!(title_hits(&store, "Renew the Contoso contract")
        .await?
        .contains(&task.id));
    assert!(title_hits(&store, "2026-09-23")
        .await?
        .contains(&"2026-09-23".to_string()));

    Ok(())
}

/// A core schema carries its name as its title and is in the title index, but
/// the keyword half leaves it out: a type name is a common word, so "project
/// roadmap" must return the user's roadmap, not the Project schema.
#[tokio::test]
async fn test_core_schemas_are_titled_but_not_keyword_hits() -> Result<()> {
    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let task_schema = store.get_node("task").await?.expect("core task schema");
    assert_eq!(task_schema.title.as_deref(), Some("Task"));

    let roadmap = create_root_node(&node_service, "text", "Q3 project roadmap").await?;
    let hits = title_hits(&store, "project roadmap").await?;
    assert_eq!(
        hits,
        vec![roadmap.id],
        "only the user's document, never the schema"
    );

    Ok(())
}

/// A user-defined record is found by its name, by the keyword half and by
/// general search in the default scope — user-defined types are admitted to
/// `Knowledge` from the schema list at search time.
#[tokio::test]
async fn test_user_defined_record_is_found_by_title() -> Result<()> {
    let (embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let created = nodespace_core::schema::handle_create_schema(
        &node_service,
        json!({ "name": "Company", "fields": [{ "name": "industry", "type": "text" }] }),
    )
    .await?;
    let company_type = created["schemaId"].as_str().expect("schema id").to_string();
    let record = create_root_node(&node_service, &company_type, "Northwind Trading").await?;

    assert_eq!(
        title_hits(&store, "Northwind Trading").await?,
        vec![record.id.clone()]
    );

    let input = title_search_input("Northwind Trading", None);
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;
    assert!(
        output.matched_nodes.iter().any(|n| n.id == record.id),
        "the default scope admits a user-defined record"
    );

    Ok(())
}

/// Only a tree root carries an embedding: indenting a root under a parent
/// drops the embedding it had, so vector search can't return it bare.
#[tokio::test]
async fn test_indented_root_drops_its_embedding() -> Result<()> {
    use nodespace_core::models::NewEmbedding;

    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let parent = create_root_node(&node_service, "text", "Parent document").await?;
    let moved = create_root_node(&node_service, "text", "Standalone note").await?;
    store
        .upsert_embeddings(
            &moved.id,
            vec![NewEmbedding {
                node_id: moved.id.clone(),
                vector: vec![0.5f32; 768],
                model_name: Some("test-model".to_string()),
                chunk_index: 0,
                chunk_start: 0,
                chunk_end: 15,
                total_chunks: 1,
                content_hash: "hash".to_string(),
                token_count: 3,
            }],
            chrono::Utc::now(),
        )
        .await?;
    assert!(store.has_embeddings(&moved.id).await?);

    node_service
        .move_node_unchecked(
            &moved.id,
            Some(&parent.id),
            nodespace_core::services::InsertPosition::End,
        )
        .await?;

    assert!(
        !store.has_embeddings(&moved.id).await?,
        "a node that became a child must not keep its own embedding"
    );
    Ok(())
}

/// Hits come back in bm25 rank order: a root matching more query tokens ranks
/// above one matching fewer.
#[tokio::test]
async fn test_bm25_search_titles_ordered_by_rank() -> Result<()> {
    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    // Created weaker-first so insertion order can't masquerade as rank order.
    let weak = create_root_node(&node_service, "text", "Quarterly planning").await?;
    let strong = create_root_node(&node_service, "text", "Quarterly revenue forecast").await?;

    let hits = store
        .bm25_search_titles("quarterly revenue forecast", 50, false)
        .await?;
    let ids: Vec<&str> = hits.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, vec![strong.id.as_str(), weak.id.as_str()]);
    assert!(
        hits[0].1 < hits[1].1,
        "bm25 is negative, more negative = better: {hits:?}"
    );

    Ok(())
}

/// Test that the keyword half returns nothing when no title matches
#[tokio::test]
async fn test_bm25_search_titles_no_match_returns_empty() -> Result<()> {
    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let _doc = create_root_node(&node_service, "text", "cats and dogs").await?;

    assert!(title_hits(&store, "xyznonexistentterm123")
        .await?
        .is_empty());

    Ok(())
}

/// Test the hybrid tiering logic: intersection (tier 1) vs KNN-only (tier 2)
///
/// Verifies intersection signal by directly running BM25 and KNN independently
/// and checking which docs are in each set. This avoids model initialization.
#[tokio::test]
async fn test_hybrid_intersection_tier_signal() -> Result<()> {
    use nodespace_core::models::NewEmbedding;

    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    // Doc A: Has exact keyword "persistence" in content AND an embedding
    let doc_a = create_root_node(
        &node_service,
        "text",
        "persistence coordinator pattern for storing node changes",
    )
    .await?;

    // Doc B: Has embedding but no keyword match for "persistence"
    let doc_b = create_root_node(
        &node_service,
        "text",
        "SharedNodeStore debounce coordinator implementation details",
    )
    .await?;

    // Give both identical embedding vectors (same KNN similarity)
    let mut vec_same = vec![0.0f32; 768];
    vec_same[0] = 1.0;
    vec_same[1] = 0.5;

    for (node, hash) in [(&doc_a, "hash_a"), (&doc_b, "hash_b")] {
        store
            .upsert_embeddings(
                &node.id,
                vec![NewEmbedding {
                    node_id: node.id.clone(),
                    vector: vec_same.clone(),
                    model_name: Some("test-model".to_string()),
                    chunk_index: 0,
                    chunk_start: 0,
                    chunk_end: 100,
                    total_chunks: 1,
                    content_hash: hash.to_string(),
                    token_count: 10,
                }],
                chrono::Utc::now(),
            )
            .await?;
    }

    // Run both signals independently (mirrors the hybrid search parallel execution)
    let bm25_roots: std::collections::HashSet<String> = title_hits(&store, "persistence")
        .await?
        .into_iter()
        .collect();
    let knn_results = store.search_embeddings(&vec_same, 20, Some(0.1)).await?;
    let knn_ids: std::collections::HashSet<String> =
        knn_results.iter().map(|r| r.node_id.clone()).collect();

    // doc_a should be in BOTH (tier 1: intersection)
    assert!(
        bm25_roots.contains(&doc_a.id),
        "doc_a should be in BM25 results (has 'persistence' in its title)"
    );
    assert!(
        knn_ids.contains(&doc_a.id),
        "doc_a should be in KNN results (has embedding)"
    );

    // doc_b should be in KNN only (tier 2)
    assert!(
        !bm25_roots.contains(&doc_b.id),
        "doc_b should NOT be in BM25 results (no 'persistence' in its title)"
    );
    assert!(
        knn_ids.contains(&doc_b.id),
        "doc_b should be in KNN results (has embedding)"
    );

    // Intersection is exactly doc_a
    let intersection: std::collections::HashSet<&String> =
        bm25_roots.intersection(&knn_ids).collect();
    assert!(
        intersection.contains(&&doc_a.id),
        "doc_a should be in intersection (tier 1)"
    );
    assert!(
        !intersection.contains(&&doc_b.id),
        "doc_b should not be in intersection (tier 2 only)"
    );

    Ok(())
}

/// Test that BM25-only docs (tier 3) have no KNN embedding
///
/// Verifies that docs without embeddings appear only in BM25 results,
/// which the hybrid search will rank last (score=0.0).
#[tokio::test]
async fn test_hybrid_bm25_only_tier_has_no_knn_score() -> Result<()> {
    use nodespace_core::models::NewEmbedding;

    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    // Doc A: Has keyword match but NO embedding (BM25-only, tier 3)
    let doc_bm25_only = create_root_node(
        &node_service,
        "text",
        "database persistence coordinator pattern",
    )
    .await?;
    // Note: no embedding upserted → won't appear in KNN results

    // Doc B: Has embedding but no keyword match (KNN-only, tier 2)
    let doc_knn_only = create_root_node(
        &node_service,
        "text",
        "SharedNodeStore implementation with reactive state",
    )
    .await?;

    let mut vec_b = vec![0.0f32; 768];
    vec_b[0] = 0.9;
    vec_b[1] = 0.4;

    store
        .upsert_embeddings(
            &doc_knn_only.id,
            vec![NewEmbedding {
                node_id: doc_knn_only.id.clone(),
                vector: vec_b.clone(),
                model_name: Some("test-model".to_string()),
                chunk_index: 0,
                chunk_start: 0,
                chunk_end: 100,
                total_chunks: 1,
                content_hash: "hash_knn".to_string(),
                token_count: 10,
            }],
            chrono::Utc::now(),
        )
        .await?;

    // Run both signals
    let bm25_roots: std::collections::HashSet<String> = title_hits(&store, "persistence")
        .await?
        .into_iter()
        .collect();
    let knn_results = store.search_embeddings(&vec_b, 20, Some(0.1)).await?;
    let knn_ids: std::collections::HashSet<String> =
        knn_results.iter().map(|r| r.node_id.clone()).collect();

    // doc_bm25_only: in BM25 but NOT in KNN
    assert!(
        bm25_roots.contains(&doc_bm25_only.id),
        "doc_bm25_only should appear in BM25 results"
    );
    assert!(
        !knn_ids.contains(&doc_bm25_only.id),
        "doc_bm25_only should NOT appear in KNN results (no embedding)"
    );

    // doc_knn_only: in KNN but NOT in BM25
    assert!(
        knn_ids.contains(&doc_knn_only.id),
        "doc_knn_only should appear in KNN results"
    );
    assert!(
        !bm25_roots.contains(&doc_knn_only.id),
        "doc_knn_only should NOT appear in BM25 results (no 'persistence' in its title)"
    );

    Ok(())
}

/// Test that conceptual query with no keyword match returns only KNN results from BM25
///
/// Verifies that BM25 returns empty when query terms don't match content vocabulary,
/// while KNN can still find the doc by embedding similarity.
#[tokio::test]
async fn test_hybrid_conceptual_query_bm25_misses_knn_hits() -> Result<()> {
    use nodespace_core::models::NewEmbedding;

    let (_embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    // Doc with technical vocabulary — BM25 won't match "pattern for persisting changes"
    let doc = create_root_node(
        &node_service,
        "text",
        "SharedNodeStore debounce SimplePersistenceCoordinator reactive state",
    )
    .await?;

    let mut vec = vec![0.0f32; 768];
    vec[0] = 1.0;

    store
        .upsert_embeddings(
            &doc.id,
            vec![NewEmbedding {
                node_id: doc.id.clone(),
                vector: vec.clone(),
                model_name: Some("test-model".to_string()),
                chunk_index: 0,
                chunk_start: 0,
                chunk_end: 100,
                total_chunks: 1,
                content_hash: "hash1".to_string(),
                token_count: 10,
            }],
            chrono::Utc::now(),
        )
        .await?;

    // BM25 query uses different vocabulary than the document content → no match
    let bm25_roots = title_hits(&store, "pattern for persisting changes").await?;

    // KNN finds it via embedding similarity
    let knn_results = store.search_embeddings(&vec, 20, Some(0.1)).await?;
    let knn_ids: std::collections::HashSet<String> =
        knn_results.iter().map(|r| r.node_id.clone()).collect();

    // BM25 misses the doc (vocabulary mismatch)
    assert!(
        !bm25_roots.contains(&doc.id),
        "BM25 should not find doc with different vocabulary (this is the known weakness hybrid search addresses)"
    );

    // KNN finds it (embedding captures semantic similarity)
    assert!(
        knn_ids.contains(&doc.id),
        "KNN should find doc via embedding similarity (tier 2 fallback)"
    );

    Ok(())
}

// =========================================================================
// NodeAccessor Implementation Tests
// =========================================================================

/// Test: NodeAccessor implementation on NodeService works correctly
#[tokio::test]
async fn test_node_accessor_get_node() -> Result<()> {
    use nodespace_core::services::NodeAccessor;

    let (_embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let root = create_root_node(&node_service, "text", "Test content").await?;

    // Test NodeAccessor::get_node (call through trait explicitly to verify the impl)
    let accessor: &dyn NodeAccessor = &node_service;
    let found = accessor.get_node(&root.id).await?;
    assert!(found.is_some());
    assert_eq!(found.unwrap().content, "Test content");

    // Test NodeAccessor::get_node for missing node
    let missing = accessor.get_node("nonexistent").await?;
    assert!(missing.is_none());
    Ok(())
}

/// Test: NodeAccessor::get_children returns children sorted by order
#[tokio::test]
async fn test_node_accessor_get_children() -> Result<()> {
    use nodespace_core::services::NodeAccessor;

    let (_embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let root = create_root_node(&node_service, "text", "Root").await?;
    let _child1 = create_child_node(&node_service, &root.id, "text", "Child 1").await?;
    let _child2 = create_child_node(&node_service, &root.id, "text", "Child 2").await?;

    let children: Vec<Node> = NodeAccessor::get_children(&node_service, &root.id).await?;
    assert_eq!(children.len(), 2);
    Ok(())
}

/// Test: NodeAccessor::get_nodes batch fetch works
#[tokio::test]
async fn test_node_accessor_get_nodes_batch() -> Result<()> {
    use nodespace_core::services::NodeAccessor;

    let (_embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let root1 = create_root_node(&node_service, "text", "Node 1").await?;
    let root2 = create_root_node(&node_service, "text", "Node 2").await?;

    let ids: Vec<&str> = vec![root1.id.as_str(), root2.id.as_str()];
    let nodes = node_service.get_nodes(&ids).await?;
    assert_eq!(nodes.len(), 2);
    Ok(())
}

// ============================================================================
// search_ops::search_semantic — "*" / empty query enumerate behavior
// ============================================================================
//
// Before the fix, `search_ops::search_semantic` rejected `query: ""` outright
// ("query cannot be empty or whitespace") and had no special handling for
// `"*"` at all — a bare `"*"` was embedded and vector-searched like any other
// string, which has no defined similarity to real content and reliably
// returns zero matches. This is the CLI/gRPC-side counterpart to the
// agent-tool regression coverage in
// `packages/agent/tests/it/search_nodes_enumerate.rs`.

fn empty_search_input(
    query: &str,
    node_types: Option<Vec<String>>,
) -> search_ops::SearchSemanticInput {
    search_ops::SearchSemanticInput {
        query: query.to_string(),
        threshold: None,
        limit: None,
        collection_id: None,
        collection: None,
        exclude_collections: None,
        include_markdown: None,
        include_archived: None,
        scope: None,
        node_types,
        property_filters: None,
        include_edges: None,
        graph_boost: None,
        include_title_matches: None,
    }
}

/// Acceptance criterion: "create a node of type X out-of-band, then assert
/// `search_nodes` on type X finds it" — CLI/gRPC path, `query: "*"`.
#[tokio::test]
async fn test_search_semantic_wildcard_query_enumerates_out_of_band_node() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let invoice = create_root_node(&node_service, "invoice", "Some Invoice").await?;

    let input = empty_search_input("*", Some(vec!["invoice".to_string()]));
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;

    assert_eq!(output.count, 1);
    assert_eq!(output.nodes[0]["id"], invoice.id);
    Ok(())
}

/// Empty/whitespace queries must no longer be rejected — they must behave
/// identically to `"*"` (both mean "enumerate"), matching the agent-tool path.
#[tokio::test]
async fn test_search_semantic_empty_query_enumerates_same_as_wildcard() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    create_root_node(&node_service, "invoice", "Some Invoice").await?;

    let wildcard_out = search_ops::search_semantic(
        &node_service,
        &embedding_service,
        empty_search_input("*", Some(vec!["invoice".to_string()])),
    )
    .await?;
    let empty_out = search_ops::search_semantic(
        &node_service,
        &embedding_service,
        empty_search_input("", Some(vec!["invoice".to_string()])),
    )
    .await?;
    let whitespace_out = search_ops::search_semantic(
        &node_service,
        &embedding_service,
        empty_search_input("   ", Some(vec!["invoice".to_string()])),
    )
    .await?;

    assert_eq!(wildcard_out.count, 1);
    assert_eq!(empty_out.count, 1);
    assert_eq!(whitespace_out.count, 1);
    Ok(())
}

/// "How many invoices do we have?" — enumerate scoped to `node_types` must
/// count every pre-existing instance of that type, not just ones created
/// through this call, and must not be silently dropped by the default
/// `Knowledge` scope allowlist (which "invoice" and "task" are not part of).
#[tokio::test]
async fn test_search_semantic_enumerate_counts_all_instances_of_type() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    create_root_node(&node_service, "invoice", "Invoice A").await?;
    create_root_node(&node_service, "invoice", "Invoice B").await?;
    create_root_node(&node_service, "task", "Task A").await?;

    let output = search_ops::search_semantic(
        &node_service,
        &embedding_service,
        empty_search_input("*", Some(vec!["invoice".to_string()])),
    )
    .await?;

    assert_eq!(output.count, 2);
    Ok(())
}

/// A multi-entry `node_types` enumerate must count every instance of every
/// requested type, not just the ones that fit under a shared fetch cap. This
/// pins the fix for `enumerate_nodes` pushing each type down to its own DB
/// query (independently capped and merged) rather than fetching unfiltered
/// up to a shared cap and post-filtering by type.
///
/// Deliberately exceeds the 1,000-row page cap: with the pre-fix
/// shared-cap-then-post-filter behavior, the 1000-node unfiltered fetch is
/// dominated by "noise" nodes (of a type never requested), so almost none of
/// the 6 "invoice"/"task" nodes created *after* the noise would survive the
/// cap — this test fails against the pre-fix code, unlike a small fixture
/// which happens to pass either way since it never approaches the cap.
///
/// Relies on the enumerate query (`SELECT * FROM node WHERE node_type = ?`,
/// see `enumerate_nodes` / `SqliteStore::query_nodes`) returning rows in
/// insertion order — true today because the full-column `SELECT *`
/// projection is not covered by the `id TEXT PRIMARY KEY` autoindex, forcing
/// a rowid-order table scan rather than PK-lexicographic (UUID) order. If a
/// future optimization narrows that projection to only the columns the
/// autoindex covers, SQLite could switch back to the index and this
/// noise-first ordering trick would stop being reliable — the fix itself
/// wouldn't regress, but this test could start silently passing on both old
/// and new code again.
#[tokio::test]
async fn test_search_semantic_enumerate_multi_type_counts_every_type_past_fetch_cap() -> Result<()>
{
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    // Noise: created first, so a shared-cap unfiltered fetch (ordered by
    // insertion) would exhaust its cap on these before ever reaching the
    // invoice/task nodes below.
    for i in 0..1000 {
        create_root_node(&node_service, "text", &format!("Noise {i}")).await?;
    }

    create_root_node(&node_service, "invoice", "Invoice A").await?;
    create_root_node(&node_service, "invoice", "Invoice B").await?;
    create_root_node(&node_service, "invoice", "Invoice C").await?;
    create_root_node(&node_service, "task", "Task A").await?;
    create_root_node(&node_service, "task", "Task B").await?;
    create_root_node(&node_service, "task", "Task C").await?;

    let output = search_ops::search_semantic(
        &node_service,
        &embedding_service,
        empty_search_input("*", Some(vec!["invoice".to_string(), "task".to_string()])),
    )
    .await?;

    assert_eq!(
        output.count, 6,
        "expected 3 invoices + 3 tasks despite 1000 nodes of an unrequested type existing first"
    );
    Ok(())
}

/// End-to-end regression for the `property_filters` namespace/extends-chain
/// fix, through the full public `search_ops::search_semantic` enumerate
/// path — not just `SearchNodeFilters::matches` directly — so a bug in how
/// `enumerate_nodes` wires up the pre-resolved chains (as opposed to the
/// lookup primitive itself) would also be caught here.
///
/// `status` is declared on `ticket`; `bug` extends `ticket` without
/// redeclaring it, so a `bug` instance stores `status` in `ticket`'s bucket
/// (ADR-078), not its own. The filter names the bare field with no namespace
/// prefix, matching how `packages/agent/src/skill_pipeline.rs` documents
/// `property_filters` (`{"status": "done"}`). Before the fix, `matches` did
/// a flat top-level `properties.get("status")` against `bug`'s properties —
/// which never has a top-level `status` key at all — so this returned zero
/// matches regardless of which bug's status was queried.
#[tokio::test]
async fn test_search_semantic_enumerate_property_filter_finds_inherited_field() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    nodespace_core::schema::handle_create_schema(
        &node_service,
        json!({
            "name": "Ticket",
            "fields": [
                { "name": "status", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await?;
    nodespace_core::schema::handle_create_schema(
        &node_service,
        json!({
            "name": "Bug",
            "extends": "ticket",
            "fields": [
                { "name": "severity", "type": "text", "protection": "user", "indexed": false }
            ]
        }),
    )
    .await?;

    let open_bug = Node::new(
        "bug".to_string(),
        "Login button broken".to_string(),
        json!({ "status": "open", "severity": "high" }),
    );
    node_service.create_node(open_bug.clone()).await?;
    let closed_bug = Node::new(
        "bug".to_string(),
        "Typo in footer".to_string(),
        json!({ "status": "closed", "severity": "low" }),
    );
    node_service.create_node(closed_bug.clone()).await?;

    let mut input = empty_search_input("*", Some(vec!["bug".to_string()]));
    input.property_filters = Some(json!({ "status": "open" }));
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;

    assert_eq!(
        output.count,
        1,
        "expected only the open bug, got node ids {:?}",
        output
            .matched_nodes
            .iter()
            .map(|n| &n.id)
            .collect::<Vec<_>>()
    );
    assert_eq!(output.matched_nodes[0].id, open_bug.id);

    Ok(())
}

/// Regression for a narrower edge the namespace/extends-chain fix could
/// have broken: a `schema`-type node (a schema *definition*, not an instance
/// of a defined type) is deliberately exempt from namespacing entirely
/// (`node_type == "schema"` is special-cased out of
/// `NodeService::normalize_flat_properties_to_namespace`'s caller), so its
/// own fields (`isCore`, etc.) sit flat at the top level — `schema` has no
/// `extends` ancestry, so its resolved chain is `["schema"]`, and a schema
/// node's properties has no `"schema"` bucket at all. Before this PR,
/// `matches`'s flat top-level lookup found this by coincidence; a naive
/// namespace-bucket-only lookup would regress it. The default scope leaves
/// the built-in schemas out, so an `isCore: true` match is reachable only
/// through an explicit `node_types: ["schema"]`.
#[tokio::test]
async fn test_search_semantic_enumerate_property_filter_finds_schema_nodes_own_flat_field(
) -> Result<()> {
    let (embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let task_schema = store.get_node("task").await?.expect("core task schema");
    assert_eq!(task_schema.node_type, "schema");
    assert_eq!(task_schema.properties["isCore"], true);

    let created = nodespace_core::schema::handle_create_schema(
        &node_service,
        json!({ "name": "Widget", "fields": [] }),
    )
    .await?;
    let widget_schema_id = created["schemaId"].as_str().expect("schema id").to_string();

    let mut input = empty_search_input("*", Some(vec!["schema".to_string()]));
    input.property_filters = Some(json!({ "isCore": true }));
    // Every core schema, so which ones a default page holds is not in play.
    input.limit = Some(1000);
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;

    let matched_ids: Vec<&str> = output.matched_nodes.iter().map(|n| n.id.as_str()).collect();
    assert!(
        matched_ids.contains(&"task"),
        "expected the core `task` schema (isCore: true) among matches, got {:?}",
        matched_ids
    );
    assert!(
        !matched_ids.contains(&widget_schema_id.as_str()),
        "the user-defined `{widget_schema_id}` schema (isCore: false) must not match isCore: true, got {:?}",
        matched_ids
    );

    Ok(())
}

/// A search that names no type leaves the built-in schemas out and keeps
/// user-defined ones; a search that names `schema` returns both. Every schema
/// is embedded for skill and schema retrieval, and with the built-in schemas
/// in the default scope an ordinary search answered with type definitions
/// ("Checkbox", "Horizontal Line") ahead of the user's notes.
///
/// This runs through the enumerate path, which applies the same scope filter
/// as a query and needs no embedding model. The ranking of a real query over
/// embedded schemas is pinned by `default_scope_schema_search_live_test`.
#[tokio::test]
async fn test_search_semantic_default_scope_leaves_core_schemas_out_and_keeps_user_schemas(
) -> Result<()> {
    let (embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let checkbox = store
        .get_node("checkbox")
        .await?
        .expect("core checkbox schema is seeded");
    assert_eq!(checkbox.node_type, "schema");
    assert_eq!(checkbox.properties["isCore"], true);
    let created = nodespace_core::schema::handle_create_schema(
        &node_service,
        json!({ "name": "Venue", "fields": [{ "name": "capacity", "type": "number" }] }),
    )
    .await?;
    let venue_schema_id = created["schemaId"].as_str().expect("schema id").to_string();
    let note = create_root_node(&node_service, "text", "Hall Nine booking for the offsite").await?;

    let mut untyped = empty_search_input("*", None);
    untyped.limit = Some(1000);
    let output = search_ops::search_semantic(&node_service, &embedding_service, untyped).await?;
    let ids: Vec<&str> = output.matched_nodes.iter().map(|n| n.id.as_str()).collect();
    assert!(
        ids.contains(&note.id.as_str()),
        "the user's note is in the default scope"
    );
    assert!(
        ids.contains(&venue_schema_id.as_str()),
        "a user-defined schema stays in the default scope, got {ids:?}"
    );
    let core_schemas: Vec<&str> = output
        .matched_nodes
        .iter()
        .filter(|n| n.node_type == "schema" && n.properties["isCore"] == true)
        .map(|n| n.id.as_str())
        .collect();
    assert!(
        core_schemas.is_empty(),
        "a search that names no type must return no built-in schema, got {core_schemas:?}"
    );

    let mut typed = empty_search_input("*", Some(vec!["schema".to_string()]));
    typed.limit = Some(1000);
    let output = search_ops::search_semantic(&node_service, &embedding_service, typed).await?;
    let ids: Vec<&str> = output.matched_nodes.iter().map(|n| n.id.as_str()).collect();
    assert!(
        ids.contains(&checkbox.id.as_str()) && ids.contains(&venue_schema_id.as_str()),
        "naming `schema` returns built-in and user-defined schemas, got {ids:?}"
    );
    assert!(
        output.matched_nodes.iter().all(|n| n.node_type == "schema"),
        "naming `schema` returns only schemas"
    );

    Ok(())
}

/// A small limit still reaches past the built-in schemas. The default scope
/// drops them after the fetch, so they would otherwise fill a small window and
/// leave nothing: the local agent's search asks for 5. The fetch takes as many
/// extra rows as there are built-in schemas.
///
/// Through the enumerate path, where a fresh database's built-in schemas are
/// its first rows. A small-limit search must return the same first results as
/// one large enough to see every row.
#[tokio::test]
async fn test_search_semantic_small_limit_reaches_past_the_built_in_schemas() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);
    create_root_node(&node_service, "text", "Hall Nine booking for the offsite").await?;

    let limit = 2;
    // The case this test exists for: the window a limit-2 search fetches
    // without the extra rows (3 × limit) holds only built-in schemas. If seeding
    // stops putting them first, this fails rather than the test passing with
    // nothing to prove.
    let front = node_service
        .query_nodes(nodespace_core::models::NodeFilter::new().with_limit(limit * 3))
        .await?;
    assert!(
        front.len() == limit * 3
            && front
                .iter()
                .all(|n| n.node_type == "schema" && n.properties["isCore"] == true),
        "precondition: the first {} rows are built-in schemas, got {:?}",
        limit * 3,
        front.iter().map(|n| &n.id).collect::<Vec<_>>()
    );

    let ids = |output: &search_ops::SearchSemanticOutput| -> Vec<String> {
        output.matched_nodes.iter().map(|n| n.id.clone()).collect()
    };
    let mut everything = empty_search_input("*", None);
    everything.limit = Some(1000);
    let everything =
        search_ops::search_semantic(&node_service, &embedding_service, everything).await?;
    let mut small = empty_search_input("*", None);
    small.limit = Some(limit);
    let small = search_ops::search_semantic(&node_service, &embedding_service, small).await?;

    let expected: Vec<String> = ids(&everything).into_iter().take(limit).collect();
    assert_eq!(expected.len(), limit, "the database holds enough results");
    assert_eq!(
        ids(&small),
        expected,
        "a limit-{limit} search that names no type must return the first results, not stop at rows the scope drops (built-in schemas or system types)"
    );

    Ok(())
}

// A full integration test of `skip_scope_filter`'s effect on a real,
// non-enumerate semantic query would require driving `search_semantic`'s
// embedding path to a genuine similarity match — which requires generating
// a real *query* embedding via `EmbeddingService::embed_query`, and
// that call unconditionally errors ("Embedding service not ready") unless a
// real model has been `.initialize()`d (see `embedding.rs`'s
// `generate_embedding_internal`; there is no zero-vector stub for queries,
// unlike some other code paths). No model is loaded in this fast test
// suite, so that path cannot be driven end-to-end here. The regression this
// finding was about — `skip_scope_filter` firing for non-enumerate queries
// — is instead pinned directly and exhaustively at the unit level by
// `search_ops::tests::test_should_skip_scope_filter_only_for_enumerate_with_explicit_node_types_and_default_scope`,
// which asserts the predicate's value for all 4 boolean combinations.

// ============================================================================
// search_ops::search_semantic — include_title_matches (merged keyword+semantic)
// ============================================================================
//
// Embeddings only cover the embeddable types (ADR-029), so a `task` has no
// vector and is unreachable by meaning-based search at any threshold. The
// desktop search box sets `include_title_matches` so the keyword half of the
// merged search finds it by title/content; these tests pin that behavior and
// the guarantee that the flag stays off for the agent/CLI retrieval paths.

fn title_search_input(query: &str, scope: Option<&str>) -> search_ops::SearchSemanticInput {
    search_ops::SearchSemanticInput {
        query: query.to_string(),
        threshold: None,
        limit: None,
        collection_id: None,
        collection: None,
        exclude_collections: None,
        include_markdown: Some(0),
        include_archived: None,
        scope: scope.map(|s| s.to_string()),
        node_types: None,
        property_filters: None,
        include_edges: None,
        graph_boost: None,
        include_title_matches: Some(true),
    }
}

/// The issue's headline scenario: a task whose content is exactly the query.
/// Scoped to `everything` the way the desktop search box scopes it, because
/// the default `knowledge` scope excludes `task` by design.
#[tokio::test]
async fn test_search_semantic_finds_non_embeddable_task_by_title() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let task = create_root_node(&node_service, "task", "Draft Q3 architecture review").await?;

    let input = title_search_input("Draft Q3 architecture review", Some("everything"));
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;

    assert!(
        output.matched_nodes.iter().any(|n| n.id == task.id),
        "expected the task to be found by title; got {:?}",
        output
            .matched_nodes
            .iter()
            .map(|n| (&n.id, &n.content))
            .collect::<Vec<_>>()
    );
    Ok(())
}

/// With no usable embedding index, the keyword half still answers the query
/// instead of the whole search failing — the flag turns an unavailable
/// embedding service into a degraded search rather than an error. Without the
/// flag there is no second half to fall back on, so the same call errors.
///
/// This test env has no loaded model, which is exactly that condition.
#[tokio::test]
async fn test_title_matches_degrade_instead_of_failing_without_embeddings() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let task = create_root_node(&node_service, "task", "Draft Q3 architecture review").await?;

    // Flag off: the unusable embedding service is fatal.
    let mut without = title_search_input("Draft Q3 architecture review", Some("everything"));
    without.include_title_matches = None;
    assert!(
        search_ops::search_semantic(&node_service, &embedding_service, without)
            .await
            .is_err(),
        "meaning-based search alone has nothing to fall back on"
    );

    // Flag on: the keyword half still returns the task.
    let with = title_search_input("Draft Q3 architecture review", Some("everything"));
    let output = search_ops::search_semantic(&node_service, &embedding_service, with).await?;
    assert!(
        output.matched_nodes.iter().any(|n| n.id == task.id),
        "keyword matching must survive an unavailable embedding service"
    );
    Ok(())
}

/// An archived node stays out of the keyword half too. The whole point of
/// routing the GUI through this op is that its ADR-029 lifecycle/scope
/// filtering applies to every result, not just the semantic ones.
#[tokio::test]
async fn test_title_matches_still_respect_archived_filtering() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let task = create_root_node(&node_service, "task", "Draft Q3 architecture review").await?;
    node_service
        .update_node(
            &task.id,
            task.version,
            nodespace_core::models::NodeUpdate::new().with_lifecycle_status("archived".to_string()),
        )
        .await?;

    let input = title_search_input("Draft Q3 architecture review", Some("everything"));
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;

    assert!(
        !output.matched_nodes.iter().any(|n| n.id == task.id),
        "an archived node must not surface through the keyword half either"
    );
    Ok(())
}

/// The default `knowledge` scope admits a `task` — it is found by its title —
/// but not system content such as `agent-guidance`. The scope guard applies to
/// both halves of the merge.
#[tokio::test]
async fn test_title_matches_respect_default_knowledge_scope() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let task = create_root_node(&node_service, "task", "Draft Q3 architecture review").await?;
    let guidance = create_root_node(
        &node_service,
        "agent-guidance",
        "Draft Q3 architecture review",
    )
    .await?;

    let input = title_search_input("Draft Q3 architecture review", None);
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;

    assert!(
        output.matched_nodes.iter().any(|n| n.id == task.id),
        "the default knowledge scope admits a task"
    );
    assert!(
        !output.matched_nodes.iter().any(|n| n.id == guidance.id),
        "the default knowledge scope excludes agent-guidance, for keyword hits as well"
    );
    Ok(())
}

/// A `%` typed into the search box must not match every row. Before
/// `build_scalar_conditions` escaped LIKE metacharacters, it did: each row
/// reached the scoring pass matching neither title nor content, took the
/// stem-fallback floor, and so ranked above every genuine semantic hit.
#[tokio::test]
async fn test_wildcard_query_does_not_return_arbitrary_high_ranked_rows() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    create_root_node(&node_service, "task", "Draft Q3 architecture review").await?;
    create_root_node(&node_service, "task", "Renew the TLS certificate").await?;
    create_root_node(&node_service, "text", "Notes from the planning session").await?;

    let input = title_search_input("%", Some("everything"));
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;

    assert!(
        output.matched_nodes.is_empty(),
        "a bare wildcard matched {} node(s) it cannot justify: {:?}",
        output.matched_nodes.len(),
        output
            .matched_nodes
            .iter()
            .map(|n| &n.content)
            .collect::<Vec<_>>()
    );
    Ok(())
}

/// Escaping must not cost a literal match: a query containing `_` still
/// resolves rows that genuinely contain that text.
#[tokio::test]
async fn test_wildcard_escaping_keeps_literally_matching_rows() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let task = create_root_node(&node_service, "task", "Rename user_id across the schema").await?;
    create_root_node(&node_service, "task", "Unrelated errand").await?;

    let input = title_search_input("user_id", Some("everything"));
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;

    assert!(
        output.matched_nodes.iter().any(|n| n.id == task.id),
        "an underscore is an ordinary character in a search term and must still match literally"
    );
    Ok(())
}

/// An enumerate confined to a collection lists the collection's members,
/// however many other nodes the database holds. The members are fetched by
/// id: picked out of a capped slice of the whole table, a member created
/// after enough other nodes was never in the slice, and the listing was empty.
#[tokio::test]
async fn test_search_semantic_enumerate_lists_a_collections_members() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let collection = create_root_node(&node_service, "collection", "Research").await?;
    let member = create_root_node(&node_service, "text", "A member").await?;
    let other_member = create_root_node(&node_service, "task", "A member task").await?;
    for id in [&member.id, &other_member.id] {
        node_service
            .create_relationship(id, "member_of", &collection.id, json!({}))
            .await?;
    }
    // Created after the members, so the newest-first pages a listing reads
    // hold none of them.
    for i in 0..200 {
        create_root_node(&node_service, "text", &format!("Noise {i}")).await?;
    }

    let mut input = empty_search_input("", None);
    input.collection_id = Some(collection.id.clone());
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;
    let mut listed: Vec<&str> = output
        .nodes
        .iter()
        .filter_map(|n| n["id"].as_str())
        .collect();
    listed.sort_unstable();
    let mut members = vec![member.id.as_str(), other_member.id.as_str()];
    members.sort_unstable();
    assert_eq!(listed, members);

    // A type narrows the same listing.
    let mut input = empty_search_input("", Some(vec!["task".to_string()]));
    input.collection_id = Some(collection.id.clone());
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;
    assert_eq!(output.count, 1);
    assert_eq!(output.nodes[0]["id"], other_member.id);
    Ok(())
}

/// A type-only listing of `text` is the user's text. The paragraphs of a
/// skill are `text` nodes too, but they are the skill's body: they are left
/// out, and never take the places of the user's own nodes.
#[tokio::test]
async fn test_search_semantic_enumerate_leaves_out_a_system_roots_fragments() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let document = create_root_node(&node_service, "text", "My document").await?;
    let paragraph = create_child_node(&node_service, &document.id, "text", "My paragraph").await?;
    let skill = Node::new(
        "skill".to_string(),
        "A skill".to_string(),
        json!({ "use_for": "What the skill is for" }),
    );
    node_service.create_node(skill.clone()).await?;
    // All newer than the user's nodes, and many times the limit of 2.
    for i in 0..70 {
        create_child_node(&node_service, &skill.id, "text", &format!("Step {i}")).await?;
    }

    let mut input = empty_search_input("", Some(vec!["text".to_string()]));
    input.limit = Some(2);
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;

    let mut listed: Vec<&str> = output
        .nodes
        .iter()
        .filter_map(|n| n["id"].as_str())
        .collect();
    listed.sort_unstable();
    let mut own = vec![document.id.as_str(), paragraph.id.as_str()];
    own.sort_unstable();
    assert_eq!(listed, own);
    Ok(())
}

/// A listing that names no type is the user's nodes, however many system
/// roots are newer. The scope's type check is part of the statement, so the
/// skills never take the page's places: counted toward it and dropped
/// afterwards, they left the listing empty.
#[tokio::test]
async fn test_search_semantic_enumerate_lists_user_nodes_behind_newer_system_roots() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let document = create_root_node(&node_service, "text", "My document").await?;
    let task = create_root_node(&node_service, "task", "My task").await?;
    // All newer than the user's nodes, and several times what the listing
    // reads for a limit of 2.
    for i in 0..150 {
        let skill = Node::new(
            "skill".to_string(),
            format!("Skill {i}"),
            json!({ "use_for": "What the skill is for" }),
        );
        node_service.create_node(skill).await?;
    }

    let mut input = empty_search_input("", None);
    input.limit = Some(2);
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;

    let listed: Vec<&str> = output
        .nodes
        .iter()
        .filter_map(|n| n["id"].as_str())
        .collect();
    assert_eq!(listed, vec![task.id.as_str(), document.id.as_str()]);
    Ok(())
}

/// A type-only listing of `text` reaches the user's text behind any number
/// of a system root's fragments. More than 1,000 of them are newer here: the
/// listing used to stop scanning at 1,000 rows and return nothing.
#[tokio::test]
async fn test_search_semantic_enumerate_lists_user_text_behind_a_thousand_fragments() -> Result<()>
{
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let document = create_root_node(&node_service, "text", "My document").await?;
    let skill = Node::new(
        "skill".to_string(),
        "A skill".to_string(),
        json!({ "use_for": "What the skill is for" }),
    );
    node_service.create_node(skill.clone()).await?;
    let fragments = (0..1100)
        .map(|i| {
            (
                Node::new("text".to_string(), String::new(), json!({})).id,
                "text".to_string(),
                format!("Step {i}"),
                Some(skill.id.clone()),
                f64::from(i),
                json!({}),
            )
        })
        .collect();
    node_service.bulk_create_hierarchy(fragments).await?;

    let mut input = empty_search_input("", Some(vec!["text".to_string()]));
    input.limit = Some(5);
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;

    let listed: Vec<&str> = output
        .nodes
        .iter()
        .filter_map(|n| n["id"].as_str())
        .collect();
    assert_eq!(listed, vec![document.id.as_str()]);
    Ok(())
}

/// A fragment is judged by its root, at any depth: a paragraph nested under
/// a skill's heading is the skill's, and one nested under the user's own
/// heading is the user's. A system-type node is only a root when it has no
/// parent, so a skill filed inside a user's document hides nothing.
#[tokio::test]
async fn test_search_semantic_enumerate_judges_a_fragment_by_its_root() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let skill = Node::new(
        "skill".to_string(),
        "A skill".to_string(),
        json!({ "use_for": "What the skill is for" }),
    );
    node_service.create_node(skill.clone()).await?;
    let skill_heading = create_child_node(&node_service, &skill.id, "header", "# Steps").await?;
    create_child_node(&node_service, &skill_heading.id, "text", "A nested step").await?;

    let document = create_root_node(&node_service, "text", "My document").await?;
    let heading = create_child_node(&node_service, &document.id, "header", "# Notes").await?;
    let nested = create_child_node(&node_service, &heading.id, "text", "My nested note").await?;
    let filed = Node::new(
        "skill".to_string(),
        "A filed skill".to_string(),
        json!({ "use_for": "A skill kept inside a document" }),
    );
    node_service.create_node(filed.clone()).await?;
    node_service
        .move_node_unchecked(
            &filed.id,
            Some(&document.id),
            nodespace_core::services::InsertPosition::Beginning,
        )
        .await?;
    let under_filed = create_child_node(&node_service, &filed.id, "text", "Under it").await?;

    let output = search_ops::search_semantic(
        &node_service,
        &embedding_service,
        empty_search_input("", Some(vec!["text".to_string(), "header".to_string()])),
    )
    .await?;

    let mut listed: Vec<&str> = output
        .nodes
        .iter()
        .filter_map(|n| n["id"].as_str())
        .collect();
    listed.sort_unstable();
    let mut own = vec![
        document.id.as_str(),
        heading.id.as_str(),
        nested.id.as_str(),
        under_filed.id.as_str(),
    ];
    own.sort_unstable();
    assert_eq!(listed, own);
    Ok(())
}

/// A listing that names no type returns what the `Knowledge` scope does: a
/// user-defined type and its schema, and no built-in schema.
#[tokio::test]
async fn test_search_semantic_enumerate_untyped_lists_user_types_and_no_core_schema() -> Result<()>
{
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let created = nodespace_core::schema::handle_create_schema(
        &node_service,
        json!({ "name": "Company", "fields": [{ "name": "industry", "type": "text" }] }),
    )
    .await?;
    let schema_id = created["schemaId"].as_str().expect("schema id").to_string();
    let company = create_root_node(&node_service, &schema_id, "Northwind Trading").await?;
    // A type with no schema is in no scope; it is listed when it is named.
    let unregistered = create_root_node(&node_service, "unregistered", "No schema").await?;

    let mut input = empty_search_input("", None);
    input.limit = Some(1000);
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;

    let listed: Vec<&str> = output
        .nodes
        .iter()
        .filter_map(|n| n["id"].as_str())
        .collect();
    assert!(listed.contains(&company.id.as_str()), "{listed:?}");
    assert!(listed.contains(&schema_id.as_str()), "{listed:?}");
    assert!(!listed.contains(&unregistered.id.as_str()), "{listed:?}");
    assert!(
        output
            .matched_nodes
            .iter()
            .all(|n| n.properties.get("isCore") != Some(&json!(true))),
        "a built-in schema is outside the scope"
    );
    Ok(())
}

/// An excluded collection's members never take the page's places: the
/// listing reads on past them.
#[tokio::test]
async fn test_search_semantic_enumerate_reads_past_an_excluded_collections_members() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let kept = create_root_node(&node_service, "text", "Kept").await?;
    let collection = create_root_node(&node_service, "collection", "Archive").await?;
    for i in 0..60 {
        let member = create_root_node(&node_service, "text", &format!("Filed {i}")).await?;
        node_service
            .create_relationship(&member.id, "member_of", &collection.id, json!({}))
            .await?;
    }

    let mut input = empty_search_input("", Some(vec!["text".to_string()]));
    input.limit = Some(2);
    input.exclude_collections = Some(vec!["Archive".to_string()]);
    let output = search_ops::search_semantic(&node_service, &embedding_service, input).await?;

    let listed: Vec<&str> = output
        .nodes
        .iter()
        .filter_map(|n| n["id"].as_str())
        .collect();
    assert_eq!(listed, vec![kept.id.as_str()]);
    Ok(())
}

/// Naming a type asks for it: a type outside the `Knowledge` scope is listed
/// when it is named, wherever it sits. Only a knowledge type is judged by its
/// root.
#[tokio::test]
async fn test_search_semantic_enumerate_lists_a_named_system_type_under_its_root() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let skill = Node::new(
        "skill".to_string(),
        "A skill".to_string(),
        json!({ "use_for": "What the skill is for" }),
    );
    node_service.create_node(skill.clone()).await?;
    let quote = create_child_node(&node_service, &skill.id, "quote-block", "> A caution").await?;

    let output = search_ops::search_semantic(
        &node_service,
        &embedding_service,
        empty_search_input("", Some(vec!["quote-block".to_string()])),
    )
    .await?;

    let listed: Vec<&str> = output
        .nodes
        .iter()
        .filter_map(|n| n["id"].as_str())
        .collect();
    assert!(listed.contains(&quote.id.as_str()), "{listed:?}");
    Ok(())
}

/// A listing is newest first.
#[tokio::test]
async fn test_search_semantic_enumerate_lists_the_newest_first() -> Result<()> {
    let (embedding_service, node_service, _store, _temp_dir) = create_unified_test_env().await?;
    let node_service = Arc::new(node_service);
    let embedding_service = Arc::new(embedding_service);

    let older = create_root_node(&node_service, "invoice", "Older").await?;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let newer = create_root_node(&node_service, "invoice", "Newer").await?;

    let output = search_ops::search_semantic(
        &node_service,
        &embedding_service,
        empty_search_input("*", Some(vec!["invoice".to_string()])),
    )
    .await?;

    let listed: Vec<&str> = output
        .nodes
        .iter()
        .filter_map(|n| n["id"].as_str())
        .collect();
    assert_eq!(listed, vec![newer.id.as_str(), older.id.as_str()]);
    Ok(())
}

// =========================================================================
// Startup sweep: queue roots that were never embedded
// =========================================================================

/// Roots of embeddable types with no embedding and no stale marker are
/// queued once; nothing else is, and a second run queues nothing again.
#[tokio::test]
async fn test_queue_unembedded_roots_queues_each_once() -> Result<()> {
    let (embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let mut expected = Vec::new();
    for node_type in ["decision", "spec"] {
        expected.push(
            create_root_node(&node_service, node_type, "Storage choice")
                .await?
                .id,
        );
    }

    // Not queued: a child of an embeddable root, a non-embeddable root, and a
    // root that is already queued.
    let child = create_child_node(&node_service, &expected[0], "text", "Rationale").await?;
    let task = create_root_node(&node_service, "task", "Do something").await?;
    let already = create_root_node(&node_service, "text", "Already queued").await?;

    // The decision and spec are in the database with no embedding row,
    // whatever created them.
    for id in &expected {
        store.delete_embeddings(id).await?;
    }
    store.delete_embeddings(&child.id).await?;
    store.delete_embeddings(&task.id).await?;
    store.delete_embeddings(&already.id).await?;
    embedding_service.queue_for_embedding(&already.id).await?;
    let marker_before = store.get_embeddings(&already.id).await?;
    assert_eq!(marker_before.len(), 1);

    let queued = embedding_service.queue_unembedded_roots().await?;
    assert_eq!(queued, 2, "exactly the two unembedded roots are queued");

    let stale = store.get_stale_embedding_root_ids(None, 0, 3).await?;
    for id in expected.iter().chain([&already.id]) {
        assert!(stale.contains(id), "{id} should be queued");
    }
    assert!(!store.has_embeddings(&child.id).await?);
    assert!(!store.has_embeddings(&task.id).await?);

    // A second start finds every root already accounted for.
    let again = embedding_service.queue_unembedded_roots().await?;
    assert_eq!(again, 0, "roots already queued are not queued again");
    let marker_after = store.get_embeddings(&already.id).await?;
    assert_eq!(marker_after[0].id, marker_before[0].id);
    Ok(())
}

/// A root that is already embedded is left alone.
#[tokio::test]
async fn test_queue_unembedded_roots_skips_embedded_roots() -> Result<()> {
    use nodespace_core::models::NewEmbedding;

    let (embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;
    let root = create_root_node(&node_service, "decision", "Embedded already").await?;
    store.delete_embeddings(&root.id).await?;
    store
        .upsert_embeddings(
            &root.id,
            vec![NewEmbedding::chunk(
                &root.id,
                vec![0.1; 768],
                nodespace_core::models::ChunkInfo {
                    chunk_index: 0,
                    chunk_start: 0,
                    chunk_end: 10,
                    total_chunks: 1,
                },
                "hash",
                3,
            )],
            chrono::Utc::now(),
        )
        .await?;

    assert_eq!(embedding_service.queue_unembedded_roots().await?, 0);
    let stale = store.get_stale_embedding_root_ids(None, 0, 3).await?;
    assert!(!stale.contains(&root.id));
    Ok(())
}

/// The sweep reads in pages: every root past the first page boundary is
/// queued, once.
#[tokio::test]
async fn test_queue_unembedded_roots_crosses_page_boundaries() -> Result<()> {
    let (embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;

    let mut ids = Vec::new();
    for i in 0..5 {
        ids.push(
            create_root_node(&node_service, "decision", &format!("Choice {i}"))
                .await?
                .id,
        );
    }
    for id in &ids {
        store.delete_embeddings(id).await?;
    }

    let queued = embedding_service.queue_unembedded_roots_paged(2).await?;
    assert_eq!(queued, 5, "roots on every page are queued");
    let stale = store.get_stale_embedding_root_ids(None, 0, 3).await?;
    for id in &ids {
        assert!(stale.contains(id), "{id} should be queued");
    }
    assert_eq!(embedding_service.queue_unembedded_roots_paged(2).await?, 0);
    Ok(())
}

/// An archived root has no place in the vector index and is not queued.
#[tokio::test]
async fn test_queue_unembedded_roots_skips_archived_roots() -> Result<()> {
    use nodespace_core::models::NodeUpdate;

    let (embedding_service, node_service, store, _temp_dir) = create_unified_test_env().await?;
    let root = create_root_node(&node_service, "decision", "Archived choice").await?;
    node_service
        .update_node(
            &root.id,
            root.version,
            NodeUpdate::new().with_lifecycle_status("archived".to_string()),
        )
        .await?;
    store.delete_embeddings(&root.id).await?;

    assert_eq!(embedding_service.queue_unembedded_roots().await?, 0);
    assert!(!store.has_embeddings(&root.id).await?);
    Ok(())
}
