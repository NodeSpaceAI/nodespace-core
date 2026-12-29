//! Integration Tests for QueryService
//!
//! These tests validate query execution against a real SQLite database,
//! testing SQL generation and result retrieval for all filter types.
//! All queries use the unified node table with JSON properties.

#[cfg(test)]
mod tests {
    use crate::db::SqliteStore;
    use crate::models::Node;
    use crate::services::node_service::{CreateNodeParams, NodeService};
    use crate::services::query_service::{
        BoundSql, EnumRank, FilterOperator, FilterType, QueryDefinition, QueryFilter, QueryService,
        RelationshipPath, RelativeDate, ResolvedPath, SortConfig, SortDirection,
    };
    use nodespace_test_builders::TaskProps;
    use nodespace_types::{HopDirection, ResolvedHop};
    use serde_json::json;
    use std::sync::Arc;
    use tempfile::TempDir;

    /// A one-hop walk: the path as written, and what it resolves to. The
    /// built-in names resolve without a schema (`child_of` is `has_child`
    /// walked from its target end); a declared name is given its stored type
    /// and direction by the test.
    fn walk(
        name: &str,
        relationship_type: &str,
        direction: HopDirection,
        far_type: Option<&str>,
    ) -> (Option<RelationshipPath>, Option<ResolvedPath>) {
        (
            Some(RelationshipPath::from_names([name])),
            Some(ResolvedPath {
                hops: vec![ResolvedHop {
                    name: name.to_string(),
                    relationship_type: relationship_type.to_string(),
                    direction,
                    source_type: None,
                    far_type: far_type.map(str::to_string),
                    declared_many: false,
                    untyped: false,
                    open_ended: false,
                }],
            }),
        )
    }

    /// "Reaches this node through `child_of`": the node's children.
    fn child_of() -> (Option<RelationshipPath>, Option<ResolvedPath>) {
        walk("child_of", "has_child", HopDirection::Inbound, None)
    }

    /// "Reaches this node through `has_child`": the node's parent.
    fn has_child() -> (Option<RelationshipPath>, Option<ResolvedPath>) {
        walk("has_child", "has_child", HopDirection::Outbound, None)
    }

    /// Helper to create test services with SQLite database
    async fn create_test_services() -> (Arc<QueryService>, Arc<NodeService>, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        let mut store = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let node_service = Arc::new(NodeService::new(&mut store).await.unwrap());
        let query_service = Arc::new(QueryService::new(store.clone()));

        (query_service, node_service, temp_dir)
    }

    #[tokio::test]
    async fn test_simple_type_filter() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create test nodes with different types
        let task1 = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "Task 1".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "open"}}),
            lifecycle_status: None,
        };
        let task2 = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "Task 2".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "done"}}),
            lifecycle_status: None,
        };
        let text1 = CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: "Text node".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };

        node_service.create_node_with_parent(task1).await.unwrap();
        node_service.create_node_with_parent(task2).await.unwrap();
        node_service.create_node_with_parent(text1).await.unwrap();

        // Query for task nodes only
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();

        assert_eq!(results.len(), 2, "Should return only task nodes");
        assert!(
            results.iter().all(|n| n.node_type == "task"),
            "All results should be task type"
        );
    }

    #[tokio::test]
    async fn test_property_filter_equals() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create task nodes with different statuses (namespaced properties)
        let task1 = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "Task 1".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "open"}}),
            lifecycle_status: None,
        };
        let task2 = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "Task 2".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "done"}}),
            lifecycle_status: None,
        };
        let task3 = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "Task 3".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "open"}}),
            lifecycle_status: None,
        };

        node_service.create_node_with_parent(task1).await.unwrap();
        node_service.create_node_with_parent(task2).await.unwrap();
        node_service.create_node_with_parent(task3).await.unwrap();

        // Query for open tasks only
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Property,
                operator: FilterOperator::Equals,
                property: Some("status".to_string()),
                value: Some(json!("open")),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();

        assert_eq!(results.len(), 2, "Should return only open tasks");
        assert!(
            results
                .iter()
                .all(|n| TaskProps::of(n).status() == Some("open")),
            "All results should have open status"
        );
    }

    /// A scalar `in` value fails loudly rather than matching nothing.
    ///
    /// It was once reported as a silent zero-result — the failure mode that is
    /// indistinguishable from a genuinely empty search and therefore invisible
    /// to the user. It is not: `build_filter_condition` rejects a non-array `in`
    /// value outright, so the tool call errors and the model has to recover.
    /// Pinned as a test because the distinction decides how much machinery a
    /// malformed `in` filter justifies, and reading it back off the code is
    /// exactly the step that got skipped when the issue was written.
    ///
    /// The agent-side repair (`repair_scalar_in_operator_values`) exists so this
    /// error is not reached in the first place; this asserts what it is
    /// protecting against, from the other side of the boundary.
    #[tokio::test]
    async fn test_property_filter_in_rejects_a_scalar_value() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Property,
                operator: FilterOperator::In,
                property: Some("status".to_string()),
                // What the model emits today: the members comma-joined into one
                // string instead of an array.
                value: Some(json!("open,in_progress")),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let err = query_service
            .execute(&query)
            .await
            .expect_err("a scalar `in` value must error, not quietly match nothing");
        assert!(
            err.to_string().contains("In requires array value"),
            "the error must name the actual defect; got: {err}"
        );
    }

    #[tokio::test]
    async fn test_property_filter_in() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create task nodes with different statuses
        for (i, status) in ["open", "in_progress", "done", "cancelled"]
            .iter()
            .enumerate()
        {
            let task = CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: format!("Task {}", i + 1),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"task": {"status": status}}),
                lifecycle_status: None,
            };
            node_service.create_node_with_parent(task).await.unwrap();
        }

        // Query for open or in_progress tasks
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Property,
                operator: FilterOperator::In,
                property: Some("status".to_string()),
                value: Some(json!(["open", "in_progress"])),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();

        assert_eq!(results.len(), 2, "Should return open and in_progress tasks");
        assert!(
            results.iter().all(|n| {
                let status = TaskProps::of(n).status().unwrap();
                status == "open" || status == "in_progress"
            }),
            "All results should be open or in_progress"
        );
    }

    #[tokio::test]
    async fn test_content_filter_contains_case_sensitive() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create nodes with different content
        let nodes = vec![
            ("Task with Important keyword", true),
            ("Task with important keyword", false),
            ("Task without the keyword", false),
            ("Task with IMPORTANT in caps", false),
        ];

        for (content, _) in &nodes {
            let task = CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: content.to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"task": {"status": "open"}}),
                lifecycle_status: None,
            };
            node_service.create_node_with_parent(task).await.unwrap();
        }

        // Query for "Important" (case-sensitive)
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Content,
                operator: FilterOperator::Contains,
                property: None,
                value: Some(json!("Important")),
                case_sensitive: Some(true),
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();

        assert_eq!(
            results.len(),
            1,
            "Should return only nodes with exact case match"
        );
        assert!(
            results[0].content.contains("Important"),
            "Result should contain 'Important' with capital I"
        );
    }

    #[tokio::test]
    async fn test_content_filter_contains_case_insensitive() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create nodes with different content
        let nodes = vec![
            "Task with Important keyword",
            "Task with important keyword",
            "Task without the keyword",
            "Task with IMPORTANT in caps",
        ];

        for content in &nodes {
            let task = CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: content.to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"task": {"status": "open"}}),
                lifecycle_status: None,
            };
            node_service.create_node_with_parent(task).await.unwrap();
        }

        // Query for "important" (case-insensitive)
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Content,
                operator: FilterOperator::Contains,
                property: None,
                value: Some(json!("important")),
                case_sensitive: Some(false),
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();

        assert_eq!(
            results.len(),
            3,
            "Should return all nodes with case-insensitive match"
        );
    }

    #[tokio::test]
    async fn test_relationship_filter_children() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create parent node
        let parent = CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: "Parent".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };
        let parent_id = node_service.create_node_with_parent(parent).await.unwrap();

        // Create child nodes
        let child1 = CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: "Child 1".to_string(),
            parent_id: Some(parent_id.clone()),
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };
        let child2 = CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: "Child 2".to_string(),
            parent_id: Some(parent_id.clone()),
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };

        node_service.create_node_with_parent(child1).await.unwrap();
        node_service.create_node_with_parent(child2).await.unwrap();

        // Query for children of parent
        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Relationship,
                operator: FilterOperator::Equals,
                property: None,
                value: None,
                case_sensitive: None,
                path: child_of().0,
                resolved_path: child_of().1,
                node_id: Some(parent_id.clone()),
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();

        assert_eq!(results.len(), 2, "Should return both children");
        assert!(
            results.iter().all(|n| n.content.starts_with("Child")),
            "All results should be child nodes"
        );
    }

    #[tokio::test]
    async fn test_sorting() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create tasks and sort by content (alphabetically)
        // This avoids timing issues and uses a field that's always present
        let tasks = vec!["Apple", "Banana", "Cherry"];
        for content in tasks {
            let task = CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: content.to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"task": {"status": "open"}}),
                lifecycle_status: None,
            };
            node_service.create_node_with_parent(task).await.unwrap();
        }

        // Query with descending sort by content
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![],
            sorting: Some(vec![SortConfig {
                field: "content".to_string(),
                direction: SortDirection::Descending,
                ..Default::default()
            }]),
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();

        assert_eq!(results.len(), 3, "Should return all tasks");
        // Verify descending alphabetical order
        assert!(results[0].content == "Cherry", "First should be 'Cherry'");
        assert!(results[1].content == "Banana", "Second should be 'Banana'");
        assert!(results[2].content == "Apple", "Last should be 'Apple'");
    }

    #[tokio::test]
    async fn test_limit() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create 10 task nodes
        for i in 1..=10 {
            let task = CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: format!("Task {}", i),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"task": {"status": "open"}}),
                lifecycle_status: None,
            };
            node_service.create_node_with_parent(task).await.unwrap();
        }

        // Query with limit of 5
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![],
            sorting: None,
            limit: Some(5),
        };

        let results = query_service.execute(&query).await.unwrap();

        assert_eq!(results.len(), 5, "Should return only 5 tasks");
    }

    #[tokio::test]
    async fn test_combined_filters() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create various task nodes (namespaced properties)
        let tasks = vec![
            ("High priority open task", "open", "high"),
            ("Low priority open task", "open", "low"),
            ("High priority done task", "done", "high"),
            ("Medium priority open task", "open", "medium"),
        ];

        for (content, status, priority) in &tasks {
            let task = CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: content.to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({
                    "task": {
                        "status": status,
                        "priority": priority
                    }
                }),
                lifecycle_status: None,
            };
            node_service.create_node_with_parent(task).await.unwrap();
        }

        // Query for open tasks with high priority
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![
                QueryFilter {
                    filter_type: FilterType::Property,
                    operator: FilterOperator::Equals,
                    property: Some("status".to_string()),
                    value: Some(json!("open")),
                    case_sensitive: None,
                    node_id: None,
                    ..Default::default()
                },
                QueryFilter {
                    filter_type: FilterType::Property,
                    operator: FilterOperator::Equals,
                    property: Some("priority".to_string()),
                    value: Some(json!("high")),
                    case_sensitive: None,
                    node_id: None,
                    ..Default::default()
                },
            ],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();

        assert_eq!(results.len(), 1, "Should return only one matching task");
        assert_eq!(
            results[0].content, "High priority open task",
            "Should be the high priority open task"
        );
        assert_eq!(TaskProps::of(&results[0]).status(), Some("open"));
        assert_eq!(TaskProps::of(&results[0]).priority(), Some("high"));
    }

    #[tokio::test]
    async fn test_metadata_filter() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create nodes with different types
        let task = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "Task node".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "open"}}),
            lifecycle_status: None,
        };
        let text = CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: "Text node".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };

        node_service.create_node_with_parent(task).await.unwrap();
        node_service.create_node_with_parent(text).await.unwrap();

        // Query using metadata filter for node_type
        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Metadata,
                operator: FilterOperator::Equals,
                property: Some("node_type".to_string()),
                value: Some(json!("task")),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();

        assert_eq!(results.len(), 1, "Should return only task node");
        assert_eq!(results[0].node_type, "task");
    }

    #[tokio::test]
    async fn test_empty_results() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        // Query for type with no matching records (task table exists but is empty initially)
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Property,
                operator: FilterOperator::Equals,
                property: Some("status".to_string()),
                value: Some(json!("nonexistent_status")),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();

        assert_eq!(results.len(), 0, "Should return empty results");
    }

    #[tokio::test]
    async fn test_content_filter_equals() {
        let (query_service, node_service, _temp) = create_test_services().await;

        let task1 = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "Exact Match".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "open"}}),
            lifecycle_status: None,
        };
        let task2 = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "Different".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "open"}}),
            lifecycle_status: None,
        };

        node_service.create_node_with_parent(task1).await.unwrap();
        node_service.create_node_with_parent(task2).await.unwrap();

        // Query for exact content match
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Content,
                operator: FilterOperator::Equals,
                property: None,
                value: Some(json!("Exact Match")),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(results.len(), 1, "Should return only exact match");
        assert_eq!(results[0].content, "Exact Match");
    }

    #[tokio::test]
    async fn test_sorting_ascending() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create tasks with different content
        for content in &["Zebra", "Apple", "Mango"] {
            let task = CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: content.to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"task": {"status": "open"}}),
                lifecycle_status: None,
            };
            node_service.create_node_with_parent(task).await.unwrap();
        }

        // Sort ascending by content
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![],
            sorting: Some(vec![SortConfig {
                field: "content".to_string(),
                direction: SortDirection::Ascending,
                ..Default::default()
            }]),
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].content, "Apple");
        assert_eq!(results[1].content, "Mango");
        assert_eq!(results[2].content, "Zebra");
    }

    #[tokio::test]
    async fn test_query_any_node_type() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // create_node_with_parent now rejects a node_type with no registered
        // behavior and no schema node, so a custom type needs a schema seeded
        // first — same as an agent calling create_schema before create_node.
        let schema = crate::models::Node::new_with_id(
            "custom_type".to_string(),
            "schema".to_string(),
            "Custom Type".to_string(),
            json!({ "fields": [{ "name": "custom_field", "type": "text" }] }),
        );
        node_service
            .store()
            .create_node(schema, None, None)
            .await
            .unwrap();

        // Create a node with custom type
        let custom_node = CreateNodeParams {
            id: None,
            node_type: "custom_type".to_string(),
            content: "Custom node".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"custom_field": "value"}),
            lifecycle_status: None,
        };
        node_service
            .create_node_with_parent(custom_node)
            .await
            .unwrap();

        // Query for the custom type - should work with unified node table
        let query = QueryDefinition {
            target_type: "custom_type".to_string(),
            filters: vec![],
            sorting: None,
            limit: None,
        };

        let result = query_service.execute(&query).await;
        assert!(result.is_ok(), "Should succeed for any node type");
        let nodes = result.unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].node_type, "custom_type");
    }

    #[tokio::test]
    async fn test_relationship_filter_parent() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create a child with a known parent
        let parent = CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: "Parent".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };
        let parent_id = node_service.create_node_with_parent(parent).await.unwrap();

        let child = CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: "Child".to_string(),
            parent_id: Some(parent_id.clone()),
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };
        let child_id = node_service.create_node_with_parent(child).await.unwrap();

        // Query for the parent of the child node
        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Relationship,
                operator: FilterOperator::Equals,
                property: None,
                value: None,
                case_sensitive: None,
                path: has_child().0,
                resolved_path: has_child().1,
                node_id: Some(child_id.clone()),
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(results.len(), 1, "Should find the parent");
        assert_eq!(results[0].content, "Parent");
    }

    // =========================================================================
    // Wildcard Query Tests (target_type = "*")
    // =========================================================================

    #[tokio::test]
    async fn test_wildcard_query_with_metadata_filter() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create nodes with different types
        let task = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "Task content".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "open"}}),
            lifecycle_status: None,
        };
        let text = CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: "Text content".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };

        node_service.create_node_with_parent(task).await.unwrap();
        node_service.create_node_with_parent(text).await.unwrap();

        // Wildcard query with metadata filter for node_type
        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Metadata,
                operator: FilterOperator::Equals,
                property: Some("node_type".to_string()),
                value: Some(json!("task")),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].node_type, "task");
    }

    #[tokio::test]
    async fn test_wildcard_query_content_filter() {
        let (query_service, node_service, _temp) = create_test_services().await;

        let task = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "Important meeting".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "open"}}),
            lifecycle_status: None,
        };
        let text = CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: "Random text".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };

        node_service.create_node_with_parent(task).await.unwrap();
        node_service.create_node_with_parent(text).await.unwrap();

        // Wildcard query with content filter (case-sensitive)
        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Content,
                operator: FilterOperator::Contains,
                property: None,
                value: Some(json!("Important")),
                case_sensitive: Some(true),
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].content.contains("Important"));
    }

    #[tokio::test]
    async fn test_wildcard_query_with_sorting_and_limit() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create multiple tasks
        for content in &["Zebra", "Alpha", "Beta"] {
            let task = CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: content.to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"task": {"status": "open"}}),
                lifecycle_status: None,
            };
            node_service.create_node_with_parent(task).await.unwrap();
        }

        // Wildcard query with sorting (ascending) and limit
        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Metadata,
                operator: FilterOperator::Equals,
                property: Some("node_type".to_string()),
                value: Some(json!("task")),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: Some(vec![SortConfig {
                field: "content".to_string(),
                direction: SortDirection::Ascending,
                ..Default::default()
            }]),
            limit: Some(2),
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].content, "Alpha");
        assert_eq!(results[1].content, "Beta");
    }

    // =========================================================================
    // Error Condition Tests
    // =========================================================================

    #[tokio::test]
    async fn test_metadata_filter_invalid_field() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        // Try to use invalid metadata field
        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Metadata,
                operator: FilterOperator::Equals,
                property: Some("invalid_field".to_string()),
                value: Some(json!("value")),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let result = query_service.execute(&query).await;
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("Invalid metadata field"));
    }

    #[tokio::test]
    async fn test_relationship_filter_missing_node_id() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        // Missing node_id in relationship filter
        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Relationship,
                operator: FilterOperator::Equals,
                property: None,
                value: None,
                case_sensitive: None,
                path: child_of().0,
                resolved_path: child_of().1,
                node_id: None, // Missing!
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let result = query_service.execute(&query).await;
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("missing 'node_id'"), "{err_msg}");
    }

    #[tokio::test]
    async fn test_relationship_filter_missing_path() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        // No path: nothing says which relationship to follow.
        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Relationship,
                operator: FilterOperator::Equals,
                node_id: Some("test-id".to_string()),
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let result = query_service.execute(&query).await;
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("missing 'path'"), "{err_msg}");
    }

    /// A path that was never resolved against the schemas cannot be compiled:
    /// the names alone do not say which stored edges they mean.
    #[tokio::test]
    async fn test_relationship_filter_unresolved_path_is_refused() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Relationship,
                operator: FilterOperator::Equals,
                node_id: Some("test-id".to_string()),
                path: child_of().0,
                resolved_path: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let err_msg = query_service.execute(&query).await.unwrap_err().to_string();
        assert!(err_msg.contains("was not resolved"), "{err_msg}");
    }

    #[tokio::test]
    async fn test_property_filter_missing_property() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        // Missing property field in property filter
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Property,
                operator: FilterOperator::Equals,
                property: None, // Missing!
                value: Some(json!("value")),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let result = query_service.execute(&query).await;
        assert!(result.is_err());
    }

    // =========================================================================
    // Sorting on Different Fields
    // =========================================================================

    #[tokio::test]
    async fn test_sort_by_created_at() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create tasks with a small delay to have different timestamps
        for content in &["First", "Second", "Third"] {
            let task = CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: content.to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"task": {"status": "open"}}),
                lifecycle_status: None,
            };
            node_service.create_node_with_parent(task).await.unwrap();
        }

        // Sort by created_at descending (most recent first)
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![],
            sorting: Some(vec![SortConfig {
                field: "created_at".to_string(),
                direction: SortDirection::Descending,
                ..Default::default()
            }]),
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(results.len(), 3);
        // Most recent should be first (Third was created last)
        assert_eq!(results[0].content, "Third");
    }

    #[tokio::test]
    async fn test_sort_by_node_type() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create nodes with different types
        let task = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "Task".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "open"}}),
            lifecycle_status: None,
        };
        let text = CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: "Text".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };

        node_service.create_node_with_parent(task).await.unwrap();
        node_service.create_node_with_parent(text).await.unwrap();

        // Wildcard query sorted by node_type ascending
        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![],
            sorting: Some(vec![SortConfig {
                field: "node_type".to_string(),
                direction: SortDirection::Ascending,
                ..Default::default()
            }]),
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        // Should be sorted: task comes before text alphabetically
        assert!(results.len() >= 2);
    }

    // =========================================================================
    // Operator Tests (Exists)
    // =========================================================================

    #[tokio::test]
    async fn test_property_filter_exists_status() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create tasks - status is a schema-defined field
        let task = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "With status".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "open"}}),
            lifecycle_status: None,
        };

        node_service.create_node_with_parent(task).await.unwrap();

        // Query for tasks where status exists (should always be true for tasks)
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Property,
                operator: FilterOperator::Exists,
                property: Some("status".to_string()),
                value: None,
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].content, "With status");
    }

    // =========================================================================
    // Content Filter Edge Cases
    // =========================================================================

    #[tokio::test]
    async fn test_content_filter_equals_case_insensitive() {
        let (query_service, node_service, _temp) = create_test_services().await;

        let task = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "EXACT Match".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "open"}}),
            lifecycle_status: None,
        };
        node_service.create_node_with_parent(task).await.unwrap();

        // Exact equals matches case-sensitive by default
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Content,
                operator: FilterOperator::Equals,
                property: None,
                value: Some(json!("EXACT Match")),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(results.len(), 1);
    }

    // =========================================================================
    // Multiple Filter Combination Tests
    // =========================================================================

    #[tokio::test]
    async fn test_multiple_metadata_and_property_filters() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create tasks with different types and statuses
        let task1 = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "Open task".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "open"}}),
            lifecycle_status: None,
        };
        let task2 = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "Done task".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {"status": "done"}}),
            lifecycle_status: None,
        };

        node_service.create_node_with_parent(task1).await.unwrap();
        node_service.create_node_with_parent(task2).await.unwrap();

        // Wildcard query with metadata (node_type) and content filters
        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![
                QueryFilter {
                    filter_type: FilterType::Metadata,
                    operator: FilterOperator::Equals,
                    property: Some("node_type".to_string()),
                    value: Some(json!("task")),
                    case_sensitive: None,
                    node_id: None,
                    ..Default::default()
                },
                QueryFilter {
                    filter_type: FilterType::Content,
                    operator: FilterOperator::Contains,
                    property: None,
                    value: Some(json!("Open")),
                    case_sensitive: Some(true),
                    node_id: None,
                    ..Default::default()
                },
            ],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].content, "Open task");
    }

    // =========================================================================
    // Sort with Empty Results
    // =========================================================================

    #[tokio::test]
    async fn test_sort_with_no_results() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        // Query with no matching results and sorting configured
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Property,
                operator: FilterOperator::Equals,
                property: Some("status".to_string()),
                value: Some(json!("nonexistent")),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: Some(vec![SortConfig {
                field: "content".to_string(),
                direction: SortDirection::Ascending,
                ..Default::default()
            }]),
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(results.len(), 0);
    }

    // =========================================================================
    // Sort by Schema Property Tests
    // =========================================================================

    #[tokio::test]
    async fn test_sort_by_status_property() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create tasks with different statuses (status is a schema field)
        let tasks = vec![
            ("Z Task", "open"),
            ("A Task", "done"),
            ("M Task", "in_progress"),
        ];
        for (content, status) in tasks {
            let task = CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: content.to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"task": {"status": status}}),
                lifecycle_status: None,
            };
            node_service.create_node_with_parent(task).await.unwrap();
        }

        // Sort by status property ascending
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![],
            sorting: Some(vec![SortConfig {
                field: "status".to_string(),
                direction: SortDirection::Ascending,
                ..Default::default()
            }]),
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(results.len(), 3);
        // Sorted by status alphabetically: done, in_progress, open (namespaced properties)
        assert_eq!(TaskProps::of(&results[0]).status(), Some("done"));
        assert_eq!(TaskProps::of(&results[1]).status(), Some("in_progress"));
        assert_eq!(TaskProps::of(&results[2]).status(), Some("open"));
    }

    #[tokio::test]
    async fn test_sort_by_modified_at() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create tasks with sequential creation
        for content in &["First", "Second", "Third"] {
            let task = CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: content.to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"task": {"status": "open"}}),
                lifecycle_status: None,
            };
            node_service.create_node_with_parent(task).await.unwrap();
        }

        // Sort by modified_at descending (should be same as created_at for new nodes)
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![],
            sorting: Some(vec![SortConfig {
                field: "modified_at".to_string(),
                direction: SortDirection::Descending,
                ..Default::default()
            }]),
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(results.len(), 3);
        // Most recently created/modified should be first
        assert_eq!(results[0].content, "Third");
    }

    #[tokio::test]
    async fn test_multiple_sort_fields() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Create tasks with same status but different content
        let tasks = vec![
            ("Beta Task", "open"),
            ("Alpha Task", "open"),
            ("Gamma Task", "done"),
        ];
        for (content, status) in tasks {
            let task = CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: content.to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"task": {"status": status}}),
                lifecycle_status: None,
            };
            node_service.create_node_with_parent(task).await.unwrap();
        }

        // Sort by status ascending, then content ascending
        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![],
            sorting: Some(vec![
                SortConfig {
                    field: "status".to_string(),
                    direction: SortDirection::Ascending,
                    ..Default::default()
                },
                SortConfig {
                    field: "content".to_string(),
                    direction: SortDirection::Ascending,
                    ..Default::default()
                },
            ]),
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(results.len(), 3);
        // done < open alphabetically, then within same status sort by content
        assert_eq!(results[0].content, "Gamma Task"); // done
        assert_eq!(results[1].content, "Alpha Task"); // open, comes before Beta
        assert_eq!(results[2].content, "Beta Task"); // open
    }

    #[tokio::test]
    async fn test_content_filter_contains_wildcards_treated_as_literals() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Node whose content contains SQL LIKE wildcards and a backslash
        let node = CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: "50% off sale".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };
        node_service.create_node_with_parent(node).await.unwrap();

        let unrelated = CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: "full price item".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };
        node_service
            .create_node_with_parent(unrelated)
            .await
            .unwrap();

        // Case-insensitive contains with '%' — must be treated as a literal, not a wildcard
        let query = QueryDefinition {
            target_type: "text".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Content,
                operator: FilterOperator::Contains,
                property: None,
                value: Some(serde_json::Value::String("50%".to_string())),
                case_sensitive: Some(false),
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(
            results.len(),
            1,
            "'%' in search value must match literally, not as a LIKE wildcard"
        );
        assert_eq!(results[0].content, "50% off sale");
    }

    // =========================================================================
    // Priority rank ordering
    //
    // priority (on task and project, which share one scale) is a string enum
    // whose alphabetical order is meaningless
    // (`high, highest, low, lowest, medium`), so sorting ranks it instead.
    // The SQL CASE in resolve_order_field implements that rank and is the
    // only ordering. Both a full-result test and a LIMIT test below cover it.
    // =========================================================================

    /// Create one task per priority value, in an order chosen so that neither
    /// insertion order nor alphabetical order matches the expected result.
    async fn create_tasks_with_priorities(node_service: &NodeService, priorities: &[&str]) {
        create_nodes_with_priorities(node_service, "task", priorities).await;
    }

    async fn create_nodes_with_priorities(
        node_service: &NodeService,
        node_type: &str,
        priorities: &[&str],
    ) {
        for priority in priorities {
            let node = CreateNodeParams {
                id: None,
                node_type: node_type.to_string(),
                content: format!("{node_type} {priority}"),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({node_type: {"priority": priority}}),
                lifecycle_status: None,
            };
            node_service.create_node_with_parent(node).await.unwrap();
        }
    }

    fn priorities_of(results: &[Node]) -> Vec<String> {
        results
            .iter()
            .map(|n| {
                n.properties[&n.node_type]["priority"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    async fn priority_query(
        node_service: &NodeService,
        direction: SortDirection,
        limit: Option<usize>,
    ) -> QueryDefinition {
        priority_query_for(node_service, "task", direction, limit).await
    }

    /// A query for `target_type` sorted by `priority`, its sort resolved
    /// against the schemas as `query_ops` resolves every sort it runs: the
    /// order an enum sorts in is read from its schema.
    async fn priority_query_for(
        node_service: &NodeService,
        target_type: &str,
        direction: SortDirection,
        limit: Option<usize>,
    ) -> QueryDefinition {
        let sorting = crate::ops::query_ops::resolve_sorting(
            node_service,
            target_type,
            vec![SortConfig {
                field: "priority".to_string(),
                direction,
                ..Default::default()
            }],
        )
        .await
        .unwrap();
        QueryDefinition {
            target_type: target_type.to_string(),
            filters: vec![],
            sorting: Some(sorting),
            limit,
        }
    }

    #[tokio::test]
    async fn test_sort_by_priority_ascending_uses_rank_not_alphabetical() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Deliberately inserted out of order; alphabetical would give
        // high, highest, low, lowest, medium — the bug this guards against.
        create_tasks_with_priorities(
            &node_service,
            &["low", "highest", "medium", "lowest", "high"],
        )
        .await;

        let results = query_service
            .execute(&priority_query(&node_service, SortDirection::Ascending, None).await)
            .await
            .unwrap();

        assert_eq!(
            priorities_of(&results),
            ["highest", "high", "medium", "low", "lowest"],
            "ascending priority must follow urgency rank, not string order"
        );
    }

    #[tokio::test]
    async fn test_sort_by_priority_descending_reverses_rank() {
        let (query_service, node_service, _temp) = create_test_services().await;

        create_tasks_with_priorities(
            &node_service,
            &["medium", "lowest", "highest", "high", "low"],
        )
        .await;

        let results = query_service
            .execute(&priority_query(&node_service, SortDirection::Descending, None).await)
            .await
            .unwrap();

        assert_eq!(
            priorities_of(&results),
            ["lowest", "low", "medium", "high", "highest"]
        );
    }

    #[tokio::test]
    async fn test_sort_by_priority_places_user_defined_values_last() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // A user-defined priority must be added to the schema's user_values
        // before any node may carry it — enum validation rejects it otherwise.
        crate::schema::handle_update_schema(
            &node_service,
            json!({
                "schema_id": "task",
                "add_field_values": [{
                    "field": "priority",
                    "values": [
                        {"value": "critical", "label": "Critical"},
                        {"value": "blocker", "label": "Blocker"}
                    ]
                }]
            }),
        )
        .await
        .expect("priority is an extensible enum field");

        // Both sort after every core value despite "blocker"/"critical"
        // preceding "low"/"medium" alphabetically, and in the order they
        // were added to the schema, which is not their alphabetical order.
        create_tasks_with_priorities(
            &node_service,
            &["critical", "low", "highest", "blocker", "medium"],
        )
        .await;

        let results = query_service
            .execute(&priority_query(&node_service, SortDirection::Ascending, None).await)
            .await
            .unwrap();

        assert_eq!(
            priorities_of(&results),
            ["highest", "medium", "low", "critical", "blocker"],
            "user-defined priorities sort after all core values, in declared order"
        );
    }

    #[tokio::test]
    async fn test_sort_by_priority_with_limit_ranks_in_sql() {
        let (query_service, node_service, _temp) = create_test_services().await;

        create_tasks_with_priorities(
            &node_service,
            &["low", "highest", "medium", "lowest", "high"],
        )
        .await;

        // LIMIT applies in SQL, so the database alone decides which rows
        // survive. This fails if the CASE in resolve_order_field regresses.
        // The limit is 3, not 2: the first
        // two rows alphabetically (`high, highest`) are the same two the rank
        // keeps, so a limit of 2 passes against a text sort as well.
        let results = query_service
            .execute(&priority_query(&node_service, SortDirection::Ascending, Some(3)).await)
            .await
            .unwrap();

        assert_eq!(
            priorities_of(&results),
            ["highest", "high", "medium"],
            "LIMIT must cut by rank in SQL, not alphabetically"
        );
    }

    /// A field that holds values of more than one JSON type is ordered by the
    /// statement alone: no value first, then numbers with a boolean read as 0
    /// or 1, then text. Rows come back in that order, and a limit keeps the
    /// first rows of the unlimited order. A text field takes any JSON value,
    /// so such rows exist.
    #[tokio::test]
    async fn test_a_mixed_type_sort_with_a_limit_keeps_the_first_rows_of_the_full_order() {
        let (query_service, node_service, _temp) = create_test_services().await;
        let schema = crate::models::Node::new_with_id(
            "invoice".to_string(),
            "schema".to_string(),
            "Invoice".to_string(),
            json!({ "fields": [{ "name": "reference", "field_type": "text" }] }),
        );
        node_service
            .store()
            .create_node(schema, None, None)
            .await
            .unwrap();
        let references = [
            ("text INV-1", Some(json!("INV-1"))),
            ("number 42", Some(json!(42))),
            ("text 10", Some(json!("10"))),
            ("text draft", Some(json!("draft"))),
            ("number 9", Some(json!(9))),
            ("true", Some(json!(true))),
            ("number -3", Some(json!(-3))),
            ("number 0.5", Some(json!(0.5))),
            ("false", Some(json!(false))),
            ("array", Some(json!(["a"]))),
            ("none", None),
        ];
        for (content, reference) in &references {
            let properties = match reference {
                Some(reference) => json!({ "invoice": { "reference": reference } }),
                None => json!({}),
            };
            // The values are of mixed JSON types on purpose, which the declared
            // text field would refuse, so they are written past validation.
            let id = node_service
                .create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "invoice".to_string(),
                    content: content.to_string(),
                    parent_id: None,
                    position: crate::services::InsertPositionOwned::End,
                    properties: json!({}),
                    lifecycle_status: None,
                })
                .await
                .unwrap();
            if !properties.as_object().is_some_and(|p| p.is_empty()) {
                node_service
                    .store()
                    .update_node(
                        &id,
                        crate::models::NodeUpdate {
                            properties: Some(properties),
                            ..Default::default()
                        },
                        None,
                        Default::default(),
                    )
                    .await
                    .unwrap();
            }
        }
        let sorted = |direction: SortDirection, limit: Option<usize>| QueryDefinition {
            target_type: "invoice".to_string(),
            filters: vec![],
            sorting: Some(vec![SortConfig {
                field: "reference".to_string(),
                direction,
                ..Default::default()
            }]),
            limit,
        };
        let contents = |nodes: Vec<Node>| -> Vec<String> {
            nodes.into_iter().map(|node| node.content).collect()
        };

        let ascending = contents(
            query_service
                .execute(&sorted(SortDirection::Ascending, None))
                .await
                .unwrap(),
        );
        assert_eq!(
            ascending,
            [
                "none",
                "number -3",
                "false",
                "number 0.5",
                "true",
                "number 9",
                "number 42",
                "text 10",
                "text INV-1",
                "array",
                "text draft",
            ]
        );
        for direction in [SortDirection::Ascending, SortDirection::Descending] {
            let full = contents(
                query_service
                    .execute(&sorted(direction.clone(), None))
                    .await
                    .unwrap(),
            );
            for limit in 1..references.len() {
                let page = contents(
                    query_service
                        .execute(&sorted(direction.clone(), Some(limit)))
                        .await
                        .unwrap(),
                );
                assert_eq!(
                    page,
                    full[..limit],
                    "{direction:?} limit {limit}: the page is not the start of the full order"
                );
            }
        }
    }

    /// `project.priority` shares the task scale, so it ranks the same way —
    /// before sharing it, a project sort came back `high, low, medium`.
    #[tokio::test]
    async fn test_project_sort_by_priority_uses_rank_not_alphabetical() {
        let (query_service, node_service, _temp) = create_test_services().await;

        create_nodes_with_priorities(
            &node_service,
            "project",
            &["low", "highest", "medium", "lowest", "high"],
        )
        .await;

        let results = query_service
            .execute(
                &priority_query_for(&node_service, "project", SortDirection::Ascending, None).await,
            )
            .await
            .unwrap();

        assert_eq!(
            priorities_of(&results),
            ["highest", "high", "medium", "low", "lowest"],
            "ascending project priority must follow urgency rank, not string order"
        );
    }

    /// Projects share the scale: this fails if resolve_order_field's scope
    /// drops `project`.
    #[tokio::test]
    async fn test_project_sort_by_priority_with_limit_ranks_in_sql() {
        let (query_service, node_service, _temp) = create_test_services().await;

        create_nodes_with_priorities(
            &node_service,
            "project",
            &["low", "highest", "medium", "lowest", "high"],
        )
        .await;

        let results = query_service
            .execute(
                &priority_query_for(&node_service, "project", SortDirection::Ascending, Some(3))
                    .await,
            )
            .await
            .unwrap();

        assert_eq!(
            priorities_of(&results),
            ["highest", "high", "medium"],
            "LIMIT must cut project priority by rank in SQL, not alphabetically"
        );
    }

    #[tokio::test]
    async fn test_sort_by_priority_sorts_absent_before_present() {
        let (query_service, node_service, _temp) = create_test_services().await;

        create_tasks_with_priorities(&node_service, &["low", "highest"]).await;
        let task = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "No priority".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {}}),
            lifecycle_status: None,
        };
        node_service.create_node_with_parent(task).await.unwrap();

        let results = query_service
            .execute(&priority_query(&node_service, SortDirection::Ascending, None).await)
            .await
            .unwrap();

        assert_eq!(results.len(), 3);
        assert!(
            !TaskProps::of(&results[0]).has_field("priority"),
            "an absent priority sorts first ascending, matching SQL NULL ordering"
        );
        assert_eq!(priorities_of(&results[1..]), ["highest", "low"]);
    }

    #[tokio::test]
    async fn test_sort_by_priority_with_limit_keeps_absent_priority_first() {
        let (query_service, node_service, _temp) = create_test_services().await;

        create_tasks_with_priorities(&node_service, &["low", "highest"]).await;
        let task = CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "No priority".to_string(),
            parent_id: None,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({"task": {}}),
            lifecycle_status: None,
        };
        node_service.create_node_with_parent(task).await.unwrap();

        // The combination the preceding tests miss: the other LIMIT test uses
        // only core values, so no user-defined value is ranked. A simple
        // `CASE <expr> WHEN ...` ranks NULL via ELSE (it compares with `=`, and
        // `NULL = 'highest'` is NULL, not true), which would drop this task off
        // the end of an ascending query that should return it first.
        let results = query_service
            .execute(&priority_query(&node_service, SortDirection::Ascending, Some(2)).await)
            .await
            .unwrap();

        assert_eq!(results.len(), 2);
        assert!(
            !TaskProps::of(&results[0]).has_field("priority"),
            "SQL must rank an absent priority before the scale, not via ELSE: \
             got {:?}",
            priorities_of(&results)
        );
        assert_eq!(priorities_of(&results[1..]), ["highest"]);
    }

    /// The SQL CASE gives each declared value its position in the list, which
    /// is what `EnumRank::of` gives it. This checks the SQL rank matches
    /// `EnumRank::of`.
    #[tokio::test]
    async fn test_sql_enum_rank_matches_declared_order() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        let rank = EnumRank {
            values: vec!["open".into(), "in_progress".into(), "done".into()],
            scope: None,
        };
        let sort = SortConfig {
            field: "status".to_string(),
            rank: Some(rank.clone()),
            ..Default::default()
        };
        let mut built = BoundSql::default();
        let sql = query_service.resolve_order_field(&sort, "task", "ASC", &mut built);
        let field = TaskProps::json_extract("status");

        for (position, value) in rank.values.iter().enumerate() {
            let placeholder = format!("?{}", position + 1);
            assert!(
                sql.contains(&format!("WHEN {field} = {placeholder} THEN {position} ")),
                "ORDER BY expression must rank {value} as {position}: {sql}"
            );
            assert!(
                matches!(&built.params[position], libsql::Value::Text(bound) if bound == value),
                "{value} must be bound at {placeholder}"
            );
            assert_eq!(rank.of(Some(&json!(value))), position as i64);
        }

        assert!(
            sql.contains("ELSE 3 END"),
            "a value the schema does not list ranks after the declared ones: {sql}"
        );
        assert_eq!(rank.of(Some(&json!("unlisted"))), 3);
        // A searched CASE with an explicit IS NULL arm, not a simple CASE: the
        // latter compares with `=`, so NULL matches nothing and an absent
        // value would be ranked with the unlisted ones instead of first.
        assert!(
            sql.contains(&format!("WHEN {field} IS NULL THEN {} ", EnumRank::ABSENT)),
            "an absent value must rank first via an explicit IS NULL arm: {sql}"
        );
        assert_eq!(rank.of(None), EnumRank::ABSENT);
        assert_eq!(rank.of(Some(&json!(null))), EnumRank::ABSENT);
        assert!(
            sql.ends_with(&format!("END ASC, {field} ASC")),
            "the raw value must remain as a tiebreaker for unlisted values: {sql}"
        );
    }

    #[tokio::test]
    async fn test_resolve_order_field_leaves_a_sort_with_no_rank_alone() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        // No rank was resolved for these sorts, so each orders the stored
        // value: the query service ranks nothing on a field's name.
        assert_eq!(
            order_field(&query_service, "status", "task", "ASC"),
            format!("{} ASC", TaskProps::json_extract("status"))
        );
        assert_eq!(
            order_field(&query_service, "created_at", "task", "DESC"),
            "created_at DESC"
        );
        assert_eq!(
            order_field(&query_service, "priority", "venue", "ASC"),
            "json_extract(properties, '$.venue.priority') ASC"
        );
    }

    #[tokio::test]
    async fn test_wildcard_sort_does_not_apply_an_enum_rank() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        // A wildcard query resolves the namespace from each row's own
        // node_type, so a single CASE would rank every type's field of that
        // name by one type's order, a user-defined type's own vocabulary
        // included.
        let sort = SortConfig {
            field: "priority".to_string(),
            rank: Some(EnumRank {
                values: vec!["highest".into(), "high".into()],
                scope: None,
            }),
            ..Default::default()
        };
        let sql = query_service.resolve_order_field(&sort, "*", "ASC", &mut BoundSql::default());

        assert!(
            !sql.contains("CASE"),
            "a wildcard sort must not assume one type's order: {sql}"
        );
        assert_eq!(
            sql,
            format!("{} ASC", QueryService::own_or_inherited_field("priority")),
            "each row is read at its own type, then its ancestors'"
        );
    }

    /// Any enum sorts by its declared order, not only `priority`: a task's
    /// `status` comes back in the order its schema declares the values,
    /// where a text sort gives `cancelled, done, in_progress, in_review,
    /// needs_input, open`. A limit cuts by that order, in SQL.
    #[tokio::test]
    async fn test_sort_by_status_follows_the_declared_order() {
        let (query_service, node_service, _temp) = create_test_services().await;

        for status in [
            "done",
            "open",
            "needs_input",
            "cancelled",
            "in_review",
            "in_progress",
        ] {
            let node = CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: format!("task {status}"),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"task": {"status": status}}),
                lifecycle_status: None,
            };
            node_service.create_node_with_parent(node).await.unwrap();
        }
        let statuses = |direction: SortDirection, limit: Option<usize>| {
            let (query_service, node_service) = (&query_service, &node_service);
            async move {
                let sorting = crate::ops::query_ops::resolve_sorting(
                    node_service,
                    "task",
                    vec![SortConfig {
                        field: "status".to_string(),
                        direction,
                        ..Default::default()
                    }],
                )
                .await
                .unwrap();
                let query = QueryDefinition {
                    target_type: "task".to_string(),
                    filters: vec![],
                    sorting: Some(sorting),
                    limit,
                };
                query_service
                    .execute(&query)
                    .await
                    .unwrap()
                    .iter()
                    .map(|n| TaskProps::of(n).status().unwrap().to_string())
                    .collect::<Vec<_>>()
            }
        };

        let declared = [
            "open",
            "in_progress",
            "needs_input",
            "in_review",
            "done",
            "cancelled",
        ];
        assert_eq!(statuses(SortDirection::Ascending, None).await, declared);
        assert_eq!(
            statuses(SortDirection::Ascending, Some(3)).await,
            declared[..3]
        );
        let mut reversed = declared;
        reversed.reverse();
        assert_eq!(statuses(SortDirection::Descending, None).await, reversed);
        assert_eq!(
            statuses(SortDirection::Descending, Some(2)).await,
            reversed[..2]
        );
    }

    /// One ORDER BY term for a sort nothing resolved a scope for.
    fn order_field(query_service: &QueryService, field: &str, target: &str, dir: &str) -> String {
        let sort = SortConfig {
            field: field.to_string(),
            ..Default::default()
        };
        query_service.resolve_order_field(&sort, target, dir, &mut BoundSql::default())
    }

    // =========================================================================
    // Index-string coupling
    //
    // `db/schema.rs` hardcodes partial expression indexes
    // whose expressions must byte-for-byte match what resolve_field/
    // build_property_filter generate, or SQLite won't recognize the index as
    // covering the query and will silently fall back to a full scan. These
    // tests fail loudly if either side drifts.
    // =========================================================================

    #[tokio::test]
    async fn test_resolve_field_matches_indexed_expression() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        for (field, expected) in [
            ("status", TaskProps::json_extract("status")),
            ("due_date", TaskProps::json_extract("due_date")),
            ("priority", TaskProps::json_extract("priority")),
        ] {
            assert_eq!(query_service.resolve_field(field, "task"), expected);
        }

        assert_eq!(
            query_service.resolve_field("status", "project"),
            "json_extract(properties, '$.project.status')"
        );
    }

    #[tokio::test]
    async fn a_kebab_case_type_id_is_quoted_in_every_json_path_that_names_its_bucket() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        assert_eq!(
            query_service.resolve_field("tier", "customer-profile"),
            "json_extract(properties, '$.\"customer-profile\".tier')"
        );
        // A query over every type names the bucket from the row's own type.
        let wildcard = QueryService::own_or_inherited_field("tier");
        assert!(
            wildcard.contains("'$.\"' || node.node_type || '\".tier'"),
            "{wildcard}"
        );
        assert!(
            wildcard.contains("'$.\"' || a.ancestor || '\".tier'"),
            "{wildcard}"
        );
        assert!(!wildcard.contains("'$.' ||"), "{wildcard}");
    }

    #[tokio::test]
    async fn test_build_property_filter_matches_indexed_expression() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        let filter = QueryFilter {
            filter_type: FilterType::Property,
            operator: FilterOperator::Equals,
            property: Some("status".to_string()),
            value: Some(json!("open")),
            case_sensitive: None,
            node_id: None,
            ..Default::default()
        };

        let mut built = BoundSql::default();
        let sql = query_service
            .build_property_filter(&filter, "task", &mut built)
            .unwrap();
        assert!(
            sql.starts_with(&TaskProps::json_extract("status")),
            "build_property_filter output must start with the exact expression \
             idx_task_status is built on, or the index won't cover this filter: {sql}"
        );
    }

    /// A related-node filter that is not the query's first filter binds its
    /// values after the ones already bound, each at its own placeholder. The
    /// failure this guards is silent: a misdirected bound value, not a SQL
    /// syntax error. So it checks where the VALUES land, with enough prior
    /// parameters that the placeholders are two digits (`?1` is a prefix of
    /// `?10`, which is where a text-level renumbering goes wrong).
    #[tokio::test]
    async fn test_related_filter_binds_its_values_after_a_double_digit_offset() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        let nested_in_filter = QueryFilter {
            filter_type: FilterType::Property,
            operator: FilterOperator::In,
            property: Some("status".to_string()),
            value: Some(json!(["active", "planning"])),
            ..Default::default()
        };
        let (path, resolved_path) =
            walk("project", "tasks", HopDirection::Inbound, Some("project"));
        let related_filter = QueryFilter {
            filter_type: FilterType::Related,
            operator: FilterOperator::Equals,
            path,
            resolved_path,
            filter: Some(Box::new(nested_in_filter)),
            ..Default::default()
        };

        // Nine placeholders already bound ahead of the Related filter, so
        // its own values land from ?10 on.
        let mut built = BoundSql::default();
        for i in 0..9 {
            built.bind(libsql::Value::Text(format!("prior-{i}")));
        }

        let condition = query_service
            .build_related_filter("id", &related_filter, &mut built)
            .unwrap();

        assert!(
            condition.contains("IN (?10, ?11)"),
            "expected the IN list's two values at ?10 and ?11, got: {condition}"
        );
        assert!(
            condition.contains("relationship_type = ?12"),
            "expected the relationship type at ?12, got: {condition}"
        );
        assert_eq!(
            built.params[9..],
            [
                libsql::Value::Text("active".to_string()),
                libsql::Value::Text("planning".to_string()),
                libsql::Value::Text("tasks".to_string()),
            ]
        );
    }

    // ========== relative dates ==========

    /// A property filter comparing against a date `offset_days` from today.
    fn relative(property: &str, operator: FilterOperator, offset_days: i32) -> QueryFilter {
        QueryFilter {
            filter_type: FilterType::Property,
            operator,
            property: Some(property.to_string()),
            relative_date: Some(RelativeDate {
                offset_days: (offset_days != 0).then_some(offset_days),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn tasks_where(filters: Vec<QueryFilter>) -> QueryDefinition {
        QueryDefinition {
            target_type: "task".to_string(),
            filters,
            sorting: None,
            limit: None,
        }
    }

    /// A relative date binds the date it names on the day the query runs,
    /// offset included, across a month boundary; a nested filter's resolves
    /// the same way.
    #[tokio::test]
    async fn test_relative_date_binds_the_date_it_names_on_the_day_the_query_runs() {
        let (query_service, _node_service, _temp) = create_test_services().await;
        let today = chrono::NaiveDate::from_ymd_opt(2026, 3, 30).unwrap();

        let (path, resolved_path) =
            walk("project", "tasks", HopDirection::Inbound, Some("project"));
        let query = tasks_where(vec![
            relative("due_date", FilterOperator::GreaterThanOrEqual, 0),
            relative("due_date", FilterOperator::LessThan, 7),
            QueryFilter {
                filter_type: FilterType::Related,
                operator: FilterOperator::Exists,
                path,
                resolved_path,
                filter: Some(Box::new(relative(
                    "due_date",
                    FilterOperator::LessThanOrEqual,
                    -30,
                ))),
                ..Default::default()
            },
        ]);

        let built = query_service
            .build_where_clause_on(&query, today, &[])
            .unwrap();
        let dates: Vec<&str> = built
            .params
            .iter()
            .filter_map(|p| match p {
                libsql::Value::Text(text) if text.starts_with("2026-") => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(dates, ["2026-03-30", "2026-04-06", "2026-02-28"]);
        assert!(
            built
                .sql
                .contains(&format!("{} >= ?", TaskProps::json_extract("due_date"))),
            "{}",
            built.sql
        );
    }

    /// End to end against the clock: "due today or later" selects by the
    /// local date when the query runs.
    #[tokio::test]
    async fn test_relative_date_filter_selects_against_todays_local_date() {
        let (query_service, node_service, _temp) = create_test_services().await;
        let today = chrono::Local::now().date_naive();
        // Two days either side, so the result holds across midnight.
        for (content, offset) in [("Overdue", -2), ("Upcoming", 2)] {
            let due = (today + chrono::Duration::days(offset))
                .format("%Y-%m-%d")
                .to_string();
            node_service
                .create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "task".to_string(),
                    content: content.to_string(),
                    parent_id: None,
                    position: crate::services::InsertPositionOwned::End,
                    properties: json!({"task": {"status": "open", "due_date": due}}),
                    lifecycle_status: None,
                })
                .await
                .unwrap();
        }

        let upcoming = tasks_where(vec![relative(
            "due_date",
            FilterOperator::GreaterThanOrEqual,
            0,
        )]);
        let results = query_service.execute(&upcoming).await.unwrap();
        let names: Vec<&str> = results.iter().map(|n| n.content.as_str()).collect();
        assert_eq!(names, ["Upcoming"]);
        assert_eq!(query_service.count(&upcoming).await.unwrap(), 1);
    }

    /// A negated ordering keeps a node with no value for the field: "not due
    /// by today" lists the upcoming task and the task with no due date, which
    /// is why the description reads it as "is not on or before today" and
    /// never as "is after today".
    #[tokio::test]
    async fn test_a_negated_ordering_keeps_a_node_with_no_value() {
        let (query_service, node_service, _temp) = create_test_services().await;
        let today = chrono::Local::now().date_naive();
        for (content, offset) in [
            ("Overdue", Some(-2)),
            ("Upcoming", Some(2)),
            ("Undated", None),
        ] {
            let mut task = json!({"status": "open"});
            if let Some(offset) = offset {
                task["due_date"] = json!((today + chrono::Duration::days(offset))
                    .format("%Y-%m-%d")
                    .to_string());
            }
            node_service
                .create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "task".to_string(),
                    content: content.to_string(),
                    parent_id: None,
                    position: crate::services::InsertPositionOwned::End,
                    properties: json!({ "task": task }),
                    lifecycle_status: None,
                })
                .await
                .unwrap();
        }

        let mut due_by_today = relative("due_date", FilterOperator::LessThanOrEqual, 0);
        due_by_today.negate = Some(true);
        let not_due_by_today = tasks_where(vec![due_by_today]);
        let results = query_service.execute(&not_due_by_today).await.unwrap();
        let mut names: Vec<&str> = results.iter().map(|n| n.content.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["Undated", "Upcoming"]);
    }

    /// A relative date stands in for a fixed value on a property comparison,
    /// and nowhere else.
    #[test]
    fn test_relative_date_is_rejected_where_it_cannot_apply() {
        let mut with_value = relative("due_date", FilterOperator::Equals, 0);
        with_value.value = Some(json!("2026-01-01"));
        let mut on_metadata = relative("created_at", FilterOperator::GreaterThan, 0);
        on_metadata.filter_type = FilterType::Metadata;

        for (filter, expected) in [
            (with_value, "not both"),
            (on_metadata, "property filter"),
            (
                relative("due_date", FilterOperator::Contains, 0),
                "operators",
            ),
            (relative("due_date", FilterOperator::In, 0), "operators"),
        ] {
            let err = tasks_where(vec![filter])
                .validate_identifiers()
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected), "{err}");
        }
    }

    // ========== count ==========

    /// Create `n` tasks with the given status, for the count tests.
    async fn seed_tasks(node_service: &Arc<NodeService>, n: usize, status: &str) {
        for i in 0..n {
            node_service
                .create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "task".to_string(),
                    content: format!("Task {i}"),
                    parent_id: None,
                    position: crate::services::InsertPositionOwned::End,
                    properties: json!({ "task": { "status": status } }),
                    lifecycle_status: None,
                })
                .await
                .unwrap();
        }
    }

    /// The count must be of the same rows `execute` returns — same type filter,
    /// same property filter, same total.
    #[tokio::test]
    async fn test_count_matches_executed_rows() {
        let (query_service, node_service, _temp) = create_test_services().await;

        seed_tasks(&node_service, 3, "open").await;
        seed_tasks(&node_service, 2, "done").await;
        node_service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "Not a task".to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Property,
                operator: FilterOperator::Equals,
                property: Some("status".to_string()),
                value: Some(json!("open")),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let rows = query_service.execute(&query).await.unwrap();
        let count = query_service.count(&query).await.unwrap();

        assert_eq!(count, 3, "Should count only the open tasks");
        assert_eq!(
            count,
            rows.len() as i64,
            "count must agree with execute on the same definition"
        );
    }

    /// The reason this exists: a count must see past the limit that caps a
    /// result set. Counting `execute`'s rows would report the limit itself.
    #[tokio::test]
    async fn test_count_ignores_limit() {
        let (query_service, node_service, _temp) = create_test_services().await;

        seed_tasks(&node_service, 7, "open").await;

        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![],
            sorting: None,
            limit: Some(2),
        };

        assert_eq!(
            query_service.execute(&query).await.unwrap().len(),
            2,
            "execute is capped by the limit"
        );
        assert_eq!(
            query_service.count(&query).await.unwrap(),
            7,
            "count must report the true total, not saturate at the limit"
        );
    }

    /// Ordering cannot change how many rows match, and the count SQL must not
    /// emit an ORDER BY at all — including for `task.priority`, whose ordering
    /// builds a CASE expression that has no business in a COUNT(*).
    #[tokio::test]
    async fn test_count_ignores_sorting() {
        let (query_service, node_service, _temp) = create_test_services().await;

        seed_tasks(&node_service, 4, "open").await;

        let sorted = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![],
            sorting: Some(vec![SortConfig {
                field: "priority".to_string(),
                direction: SortDirection::Descending,
                ..Default::default()
            }]),
            limit: None,
        };
        let unsorted = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![],
            sorting: None,
            limit: None,
        };

        assert_eq!(
            query_service.count(&sorted).await.unwrap(),
            query_service.count(&unsorted).await.unwrap(),
            "sorting must not change a count"
        );

        let built = query_service.build_count_query(&sorted).unwrap();
        assert!(
            !built.sql.contains("ORDER BY") && !built.sql.contains("LIMIT"),
            "count SQL must carry neither ORDER BY nor LIMIT: {}",
            built.sql
        );
    }

    /// The count and the select must be built from one WHERE clause, so a
    /// filter can never select one set of rows and count another.
    #[tokio::test]
    async fn test_count_query_shares_where_clause_with_select() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Property,
                operator: FilterOperator::Equals,
                property: Some("status".to_string()),
                value: Some(json!("open")),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let where_clause = query_service.build_where_clause(&query, &[]).unwrap();
        // The conditions name their columns but carry placeholders, not values:
        // both operands are bound (see the parameter-binding tests below).
        assert!(
            where_clause.sql.contains("node_type = ?")
                && where_clause
                    .sql
                    .contains(&format!("{} = ?", TaskProps::json_extract("status"))),
            "WHERE clause should carry both the type and property conditions: {}",
            where_clause.sql
        );
        assert_eq!(
            query_service.build_count_query(&query).unwrap().sql,
            format!("SELECT COUNT(*) FROM node{};", where_clause.sql),
            "count SQL must be COUNT(*) over exactly the shared WHERE clause"
        );
        assert!(
            query_service
                .build_query(&query, &[])
                .unwrap()
                .sql
                .contains(&where_clause.sql),
            "the select must be built from that same WHERE clause"
        );
        // Sharing the clause must mean sharing its bindings too — a count that
        // reused the text but rebuilt the params could still count other rows.
        assert_eq!(
            query_service.build_count_query(&query).unwrap().params,
            where_clause.params,
            "count must bind exactly the values the shared WHERE clause bound"
        );
    }

    /// An exclusion is one more condition of the statement, resolved through
    /// the ancestry table, ahead of ORDER BY and LIMIT. It binds nothing.
    #[tokio::test]
    async fn an_excluded_type_is_a_condition_of_the_select() {
        use crate::models::CoreNodeType;
        let (query_service, _node_service, _temp) = create_test_services().await;

        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![],
            sorting: None,
            limit: Some(2),
        };

        let plain = query_service.build_query(&query, &[]).unwrap();
        let excluding = query_service
            .build_query(&query, &[CoreNodeType::AiChat])
            .unwrap();
        let condition =
            crate::governance::excluded_types_sql("node_type", &[CoreNodeType::AiChat]).unwrap();

        assert!(!plain.sql.contains(&condition), "{}", plain.sql);
        assert!(
            excluding.sql.contains(&format!(" AND {condition} LIMIT 2")),
            "the exclusion must sit in the WHERE clause, before the limit: {}",
            excluding.sql
        );
        assert_eq!(excluding.params, plain.params);
    }

    /// With more excluded rows than `limit` ahead of it in the sort order,
    /// the one row that is not excluded still comes back, and a subtype of an
    /// excluded type is excluded with it.
    #[tokio::test]
    async fn excluded_rows_do_not_count_against_the_limit() {
        use crate::models::CoreNodeType;
        let (query_service, node_service, _temp) = create_test_services().await;

        let note = node_service
            .create_node(Node::new(
                "text".to_string(),
                "the note".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        for i in 0..5 {
            node_service
                .create_node(Node::new(
                    "ai-chat-native".to_string(),
                    format!("chat {i}"),
                    json!({ "agent": "nodespace" }),
                ))
                .await
                .unwrap();
        }

        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![],
            sorting: Some(vec![SortConfig {
                field: "created_at".to_string(),
                direction: SortDirection::Descending,
                ..Default::default()
            }]),
            limit: Some(1),
        };

        let found = query_service
            .execute_excluding(&query, &[CoreNodeType::AiChat])
            .await
            .unwrap();
        let ids: Vec<&str> = found.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, vec![note.as_str()]);
    }

    /// A query matching nothing counts zero rather than erroring on the empty
    /// result — `count_from_sql` requires a row back, and COUNT(*) always
    /// returns one.
    #[tokio::test]
    async fn test_count_empty_result_is_zero() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![],
            sorting: None,
            limit: None,
        };

        assert_eq!(query_service.count(&query).await.unwrap(), 0);
    }

    // =========================================================================
    // Parameter binding
    //
    // Filter values are bound, never formatted into the SQL text. These tests
    // pin that at the boundary: the generated SQL must carry placeholders and
    // the values must arrive in `params`, in the same order.
    // =========================================================================

    /// The property-filter path emits a placeholder and binds the operand.
    #[tokio::test]
    async fn test_property_filter_binds_its_value() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        let query = QueryDefinition {
            target_type: "task".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Property,
                operator: FilterOperator::Equals,
                property: Some("status".to_string()),
                value: Some(json!("open")),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let built = query_service.build_query(&query, &[]).unwrap();

        assert!(
            !built.sql.contains("'open'"),
            "the filter value must not appear in the SQL text: {}",
            built.sql
        );
        assert!(
            built
                .sql
                .contains(&format!("{} = ?2", TaskProps::json_extract("status"))),
            "the filter must compare against a placeholder: {}",
            built.sql
        );
        // ?1 is the target type, ?2 the filter operand — the order they were bound.
        assert_eq!(
            built.params,
            vec![
                libsql::Value::Text("task".to_string()),
                libsql::Value::Text("open".to_string()),
            ]
        );
    }

    /// `IN` generates one placeholder per member, numbered consecutively.
    #[tokio::test]
    async fn test_in_operator_binds_each_member() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Property,
                operator: FilterOperator::In,
                property: Some("status".to_string()),
                value: Some(json!(["open", "in_progress", "done"])),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let built = query_service.build_query(&query, &[]).unwrap();

        assert!(
            built.sql.contains("IN (?1, ?2, ?3)"),
            "a three-member IN must generate three placeholders: {}",
            built.sql
        );
        assert_eq!(
            built.params,
            vec![
                libsql::Value::Text("open".to_string()),
                libsql::Value::Text("in_progress".to_string()),
                libsql::Value::Text("done".to_string()),
            ]
        );
    }

    /// A value containing a quote is matched literally rather than terminating
    /// a string literal — the boundary the old quote-doubling defended by hand.
    ///
    /// The assertion is behavioral on purpose: the node whose status contains a
    /// quote comes back, and the one with a plain status does not. If the value
    /// were interpolated and the escaping dropped, the statement would not parse
    /// at all; if it were interpolated and escaped, this would still pass — so
    /// the SQL-text assertion above it is what pins the binding specifically.
    #[tokio::test]
    async fn test_quote_in_value_is_matched_literally() {
        let (query_service, node_service, _temp) = create_test_services().await;

        // Free text rather than a property: `task.status` is a validated enum
        // and would reject the value before it ever reached SQL.
        let quoted = "it's a note";
        for content in [quoted, "a plain note"] {
            node_service
                .create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "text".to_string(),
                    content: content.to_string(),
                    parent_id: None,
                    position: crate::services::InsertPositionOwned::End,
                    properties: json!({}),
                    lifecycle_status: None,
                })
                .await
                .unwrap();
        }

        let query = QueryDefinition {
            target_type: "text".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Content,
                operator: FilterOperator::Equals,
                property: None,
                value: Some(json!(quoted)),
                case_sensitive: None,
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let built = query_service.build_query(&query, &[]).unwrap();
        assert!(
            !built.sql.contains(quoted),
            "the value must not appear in the SQL text: {}",
            built.sql
        );
        // Deliberately not pinning the placeholder's number: this test is about
        // the value being bound rather than interpolated, and which position it
        // lands in is `test_property_filter_binds_its_value`'s business. The
        // bound value is asserted instead, so the check still fails if the
        // operand is wrong rather than merely absent from the text.
        assert!(
            built.sql.contains("content = ?"),
            "content must be compared against a placeholder: {}",
            built.sql
        );
        assert!(
            built
                .params
                .contains(&libsql::Value::Text(quoted.to_string())),
            "the quoted value must be bound verbatim, with no escaping applied: {:?}",
            built.params
        );

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(
            results.len(),
            1,
            "exactly the node whose content contains a quote should match"
        );
        assert_eq!(results[0].content, quoted);
    }

    /// A quote inside a `contains` value survives LIKE escaping intact.
    ///
    /// `escape_string_for_like` no longer doubles quotes — binding handles that
    /// — so a doubled quote here would be matched literally and find nothing.
    #[tokio::test]
    async fn test_quote_in_contains_value_is_matched_literally() {
        let (query_service, node_service, _temp) = create_test_services().await;

        node_service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "it's a note".to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        // Case-insensitive so the LIKE branch (the one that escapes) is taken.
        let query = QueryDefinition {
            target_type: "text".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Content,
                operator: FilterOperator::Contains,
                property: None,
                value: Some(json!("IT'S A")),
                case_sensitive: Some(false),
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(
            results.len(),
            1,
            "the apostrophe must be matched as one literal character"
        );
    }

    /// LIKE wildcards inside a `contains` value stay literal after the move to
    /// binding — the job `escape_string_for_like` still has.
    #[tokio::test]
    async fn test_contains_wildcards_remain_literal() {
        let (query_service, node_service, _temp) = create_test_services().await;

        for content in ["100% done", "100 percent done"] {
            node_service
                .create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "text".to_string(),
                    content: content.to_string(),
                    parent_id: None,
                    position: crate::services::InsertPositionOwned::End,
                    properties: json!({}),
                    lifecycle_status: None,
                })
                .await
                .unwrap();
        }

        let query = QueryDefinition {
            target_type: "text".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Content,
                operator: FilterOperator::Contains,
                property: None,
                // A bare `%` would match both rows if it reached LIKE unescaped.
                value: Some(json!("100% ")),
                case_sensitive: Some(false),
                node_id: None,
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let results = query_service.execute(&query).await.unwrap();
        assert_eq!(
            results.len(),
            1,
            "the % must be a literal character, not a wildcard"
        );
        assert_eq!(results[0].content, "100% done");
    }

    /// The relationship subquery binds the node id it filters on.
    #[tokio::test]
    async fn test_relationship_filter_binds_node_id() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![QueryFilter {
                filter_type: FilterType::Relationship,
                operator: FilterOperator::Equals,
                property: None,
                value: None,
                case_sensitive: None,
                path: child_of().0,
                resolved_path: child_of().1,
                node_id: Some("parent-1".to_string()),
                ..Default::default()
            }],
            sorting: None,
            limit: None,
        };

        let built = query_service.build_query(&query, &[]).unwrap();

        assert!(
            !built.sql.contains("parent-1"),
            "the node id must not appear in the SQL text: {}",
            built.sql
        );
        assert!(
            built.sql.contains("SELECT ?1"),
            "the walk must start from a placeholder: {}",
            built.sql
        );
        assert_eq!(
            built.params,
            vec![
                libsql::Value::Text("parent-1".to_string()),
                libsql::Value::Text("has_child".to_string()),
            ]
        );
    }

    /// Non-string operands bind as their SQLite counterparts.
    #[tokio::test]
    async fn test_non_string_values_bind_by_type() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        let query = QueryDefinition {
            target_type: "*".to_string(),
            filters: vec![
                QueryFilter {
                    filter_type: FilterType::Property,
                    operator: FilterOperator::GreaterThan,
                    property: Some("count".to_string()),
                    value: Some(json!(3)),
                    case_sensitive: None,
                    node_id: None,
                    ..Default::default()
                },
                QueryFilter {
                    filter_type: FilterType::Property,
                    operator: FilterOperator::Equals,
                    property: Some("ratio".to_string()),
                    value: Some(json!(1.5)),
                    case_sensitive: None,
                    node_id: None,
                    ..Default::default()
                },
                QueryFilter {
                    filter_type: FilterType::Property,
                    operator: FilterOperator::Equals,
                    property: Some("done".to_string()),
                    value: Some(json!(true)),
                    case_sensitive: None,
                    node_id: None,
                    ..Default::default()
                },
            ],
            sorting: None,
            limit: None,
        };

        let built = query_service.build_query(&query, &[]).unwrap();

        assert_eq!(
            built.params,
            vec![
                libsql::Value::Integer(3),
                libsql::Value::Real(1.5),
                // SQLite has no boolean type; true is the integer 1.
                libsql::Value::Integer(1),
            ]
        );
    }

    /// A filter with no value is rejected, and the error says why rather than
    /// surfacing as an opaque internal failure.
    ///
    /// This is the shape a model produces when it confuses filtering with
    /// projection: asked "when did we sign Northwind?" it emitted
    /// `{"operator": "equals", "property": "signed_date", "value": null}` to
    /// mean "return that field". The turn failed with
    /// `Internal error: execute_query failed: Missing value`, which told the
    /// model nothing it could act on, so it apologised instead of retrying.
    ///
    /// Note a JSON `null` and an absent key are indistinguishable here:
    /// `QueryFilter::value` is an `Option`, so serde folds both to `None`.
    #[test]
    fn a_filter_without_a_value_is_rejected_with_an_actionable_message() {
        let mut built = BoundSql {
            sql: String::new(),
            params: Vec::new(),
        };
        let err = QueryService::bind_json_value(None, &mut built)
            .expect_err("a valueless filter must not bind");
        let msg = err.to_string();

        assert!(
            msg.contains("exists"),
            "the error must name the operator that does work, got: {msg}"
        );
        assert!(
            msg.contains("all of its properties"),
            "the error must say a filter does not select fields, got: {msg}"
        );
    }

    // The `exists` alternative that error points at is already covered by
    // `test_property_filter_exists_status` above — it is the operator that
    // needs no value, and it compiles to IS NOT NULL.

    // ========== Identifier validation ==========

    fn definition(
        target_type: &str,
        property: Option<&str>,
        sort: Option<&str>,
    ) -> QueryDefinition {
        QueryDefinition {
            target_type: target_type.to_string(),
            filters: property
                .map(|p| QueryFilter {
                    filter_type: FilterType::Property,
                    operator: FilterOperator::Exists,
                    property: Some(p.to_string()),
                    value: None,
                    case_sensitive: None,
                    node_id: None,
                    ..Default::default()
                })
                .into_iter()
                .collect(),
            sorting: sort.map(|f| {
                vec![SortConfig {
                    field: f.to_string(),
                    direction: SortDirection::Ascending,
                    ..Default::default()
                }]
            }),
            limit: None,
        }
    }

    #[test]
    fn validate_identifiers_accepts_real_identifiers() {
        for id in ["task", "due_date", "field", "my-type"] {
            assert!(
                definition(id, Some(id), Some(id))
                    .validate_identifiers()
                    .is_ok(),
                "{id}"
            );
        }
        assert!(definition("*", Some("status"), Some("created_at"))
            .validate_identifiers()
            .is_ok());
    }

    #[test]
    fn validate_identifiers_rejects_unsafe_identifiers_in_every_position() {
        // A dot separates the segments of a path into an object value, in a
        // property and a sort field only; a type has no path.
        assert!(definition("a.b", None, None)
            .validate_identifiers()
            .is_err());
        assert!(definition("task", Some("a.b"), Some("a.b_c.x:d"))
            .validate_identifiers()
            .is_ok());
        for bad in [
            "'; DROP TABLE node; --",
            "a b",
            "",
            "a..b",
            ".a",
            "a.",
            ".",
            "a.b c",
            "a.'b",
            "a.b')",
            "a.\"b\"",
            "a.b[0]",
        ] {
            assert!(
                definition(bad, None, None).validate_identifiers().is_err(),
                "target {bad:?}"
            );
            assert!(
                definition("task", Some(bad), None)
                    .validate_identifiers()
                    .is_err(),
                "property {bad:?}"
            );
            assert!(
                definition("task", None, Some(bad))
                    .validate_identifiers()
                    .is_err(),
                "sort {bad:?}"
            );
        }
        // `*` means "all types" only as the target; as a path segment it is
        // just an invalid identifier.
        assert!(definition("task", Some("*"), None)
            .validate_identifiers()
            .is_err());
        assert!(definition("task", None, Some("*"))
            .validate_identifiers()
            .is_err());
    }

    /// A negated filter wraps its condition in `IS NOT TRUE`, so a row whose
    /// comparison is NULL is kept, and a path's segments become the segments
    /// of the JSON path in the filter and the ordering alike.
    #[tokio::test]
    async fn a_negated_filter_and_a_path_compile_to_the_sql_they_describe() {
        let (query_service, _node_service, _temp) = create_test_services().await;
        let mut query = definition("task", Some("repository.url"), Some("repository.url"));
        query.filters[0].negate = Some(true);

        let built = query_service.build_query(&query, &[]).unwrap();
        assert!(
            built.sql.contains(&format!(
                "({} IS NOT NULL) IS NOT TRUE",
                TaskProps::json_extract("repository.url")
            )),
            "{}",
            built.sql
        );
        assert!(
            built.sql.contains(&format!(
                "ORDER BY {} ASC",
                TaskProps::json_extract("repository.url")
            )),
            "{}",
            built.sql
        );

        query.filters[0].negate = Some(false);
        let built = query_service.build_query(&query, &[]).unwrap();
        assert!(!built.sql.contains("IS NOT TRUE"), "{}", built.sql);
    }

    /// A definition built directly — bypassing the ops layer — must still be
    /// refused before any SQL is built, by both verbs, and leave the store intact.
    #[tokio::test]
    async fn a_directly_constructed_definition_cannot_inject_through_an_identifier() {
        let (query_service, node_service, _temp) = create_test_services().await;
        node_service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: "Survivor".to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"task": {"status": "open"}}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        let injection = "status')) IS NULL OR 1=1; DROP TABLE node; --";
        for query in [
            definition(injection, None, None),
            definition("task", Some(injection), None),
            definition("task", None, Some(injection)),
        ] {
            let err = query_service.execute(&query).await.unwrap_err();
            assert!(err.to_string().contains("invalid characters"), "got: {err}");
            let err = query_service.count(&query).await.unwrap_err();
            assert!(err.to_string().contains("invalid characters"), "got: {err}");
        }

        let intact = query_service
            .execute(&definition("task", None, None))
            .await
            .unwrap();
        assert_eq!(intact.len(), 1);
    }

    /// A derived attribute's SQL form computes what its Rust function does,
    /// for every content: a filter and a condition can never disagree about
    /// one node.
    #[tokio::test]
    async fn derived_attribute_sql_agrees_with_the_rust_function() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        let contents = [
            "- [x] done",
            "- [X] done",
            "- [x] ",
            "- [ ] open",
            "- [ ] ",
            "- [x]",
            "- [x",
            " - [x] indented",
            "-[x] no space",
            "- [x]\tdone",
            "- [y] other mark",
            "* [x] other bullet",
            "- [x] ünïcödé",
            "é- [x] ",
            "plain",
            "",
        ];
        for attribute in crate::models::DerivedAttribute::ALL {
            let sql = format!("SELECT {}", attribute.sql("?1"));
            for content in contents {
                let from_sql = query_service
                    .store
                    .count_nodes_raw(&sql, vec![libsql::Value::Text(content.to_string())])
                    .await
                    .unwrap();
                let from_rust = match attribute.derive(content) {
                    serde_json::Value::Bool(b) => i64::from(b),
                    other => panic!("{attribute:?} derives {other}, which SQL cannot be held to"),
                };
                assert_eq!(from_sql, from_rust, "{attribute:?} on {content:?}");
            }
        }
    }

    /// Only a name the registry declares changes a property filter's
    /// expression: every other filter keeps the one its index is built on.
    #[test]
    fn only_a_derived_attribute_name_changes_the_filter_expression() {
        let stored = TaskProps::json_extract("status");
        assert_eq!(
            QueryService::derived_or_stored("status", stored.clone()),
            stored
        );

        let derived = QueryService::derived_or_stored("checked", stored.clone());
        assert!(
            derived.starts_with("CASE WHEN node_type IN (")
                && derived.contains("'checkbox'")
                && derived.ends_with(&format!("ELSE {stored} END")),
            "{derived}"
        );
    }

    // =========================================================================
    // The current-person anchor (ADR-099 §4)
    // =========================================================================

    /// "Assigned to the current person": a relationship filter whose anchor
    /// is the local person in place of a node id.
    fn assigned_to_me() -> QueryFilter {
        let (path, resolved_path) =
            walk("assignee", "tasks", HopDirection::Inbound, Some("person"));
        QueryFilter {
            filter_type: FilterType::Relationship,
            operator: FilterOperator::Equals,
            path,
            resolved_path,
            anchor: Some(nodespace_types::FilterAnchor::CurrentPerson),
            ..Default::default()
        }
    }

    async fn task_named(node_service: &NodeService, content: &str) -> String {
        node_service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: content.to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"task": {"status": "open"}}),
                lifecycle_status: None,
            })
            .await
            .unwrap()
    }

    /// Two people and four tasks: `mine` and `theirs` are assigned to the
    /// local person and to another, `unassigned` to nobody, and `blocked` is
    /// blocked by `mine` and by `theirs`.
    struct Queue {
        mine: String,
        theirs: String,
        unassigned: String,
        blocked: String,
        other_person: String,
    }

    async fn queue(node_service: &NodeService) -> Queue {
        let me = node_service.get_local_person().await.unwrap().unwrap().id;
        let other_person = node_service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "person".to_string(),
                content: String::new(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({"person": {"first_name": "Someone", "last_name": "Else"}}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let mine = task_named(node_service, "Question for me").await;
        let theirs = task_named(node_service, "Question for them").await;
        let unassigned = task_named(node_service, "Nobody's question").await;
        let blocked = task_named(node_service, "Stopped work").await;
        for (person, task) in [(&me, &mine), (&other_person, &theirs)] {
            node_service
                .create_relationship(person, "tasks", task, json!({}))
                .await
                .unwrap();
        }
        for blocker in [&mine, &theirs] {
            node_service
                .create_relationship(blocker, "blocks", &blocked, json!({}))
                .await
                .unwrap();
        }
        Queue {
            mine,
            theirs,
            unassigned,
            blocked,
            other_person,
        }
    }

    fn ids(nodes: &[Node]) -> Vec<&str> {
        let mut ids: Vec<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
        ids.sort_unstable();
        ids
    }

    /// The anchor resolves to the local person each time the query runs, on
    /// `assignee`.
    #[tokio::test]
    async fn test_current_person_anchor_selects_what_the_local_person_is_assigned() {
        let (query_service, node_service, _temp) = create_test_services().await;
        let q = queue(&node_service).await;

        let results = query_service
            .execute(&tasks_where(vec![assigned_to_me()]))
            .await
            .unwrap();
        assert_eq!(ids(&results), [q.mine.as_str()]);

        // Negated, it keeps what is not the local person's.
        let mut not_mine = assigned_to_me();
        not_mine.negate = Some(true);
        let results = query_service
            .execute(&tasks_where(vec![not_mine]))
            .await
            .unwrap();
        let mut expected = vec![q.theirs.as_str(), q.unassigned.as_str(), q.blocked.as_str()];
        expected.sort_unstable();
        assert_eq!(ids(&results), expected);
    }

    /// The anchor is not a stored id: when the owner changes, the same query
    /// selects for the new owner.
    #[tokio::test]
    async fn test_current_person_anchor_follows_the_owner() {
        let (query_service, node_service, _temp) = create_test_services().await;
        let q = queue(&node_service).await;
        let me = node_service.get_local_person().await.unwrap().unwrap().id;

        node_service
            .store()
            .delete_generic_relationship(
                &me,
                nodespace_types::DATABASE_SETTINGS_NODE_ID,
                "has_role",
            )
            .await
            .unwrap();
        node_service
            .create_relationship(
                &q.other_person,
                "has_role",
                nodespace_types::DATABASE_SETTINGS_NODE_ID,
                json!({}),
            )
            .await
            .unwrap();

        let results = query_service
            .execute(&tasks_where(vec![assigned_to_me()]))
            .await
            .unwrap();
        assert_eq!(ids(&results), [q.theirs.as_str()]);
    }

    /// "Open tasks assigned to the reader that block another task": the
    /// anchor beside a related filter, and inside a related filter's nested
    /// filter.
    #[tokio::test]
    async fn test_current_person_anchor_works_beside_and_inside_a_related_filter() {
        let (query_service, node_service, _temp) = create_test_services().await;
        let q = queue(&node_service).await;
        let me = node_service.get_local_person().await.unwrap().unwrap().id;
        // A task of mine that blocks nothing.
        let idle = task_named(&node_service, "Mine, blocks nothing").await;
        node_service
            .create_relationship(&me, "tasks", &idle, json!({}))
            .await
            .unwrap();

        let (blocks_path, blocks_resolved) =
            walk("blocks", "blocks", HopDirection::Outbound, Some("task"));
        let blocks_a_task = QueryFilter {
            filter_type: FilterType::Related,
            operator: FilterOperator::Exists,
            path: blocks_path,
            resolved_path: blocks_resolved,
            filter: Some(Box::new(QueryFilter {
                filter_type: FilterType::Property,
                operator: FilterOperator::Exists,
                property: Some("status".to_string()),
                ..Default::default()
            })),
            ..Default::default()
        };
        let results = query_service
            .execute(&tasks_where(vec![assigned_to_me(), blocks_a_task]))
            .await
            .unwrap();
        assert_eq!(ids(&results), [q.mine.as_str()]);

        // The anchor in the nested filter: tasks blocked by a task of mine.
        let (blocked_by_path, blocked_by_resolved) =
            walk("blocked_by", "blocks", HopDirection::Inbound, Some("task"));
        let blocked_by_mine = QueryFilter {
            filter_type: FilterType::Related,
            operator: FilterOperator::Exists,
            path: blocked_by_path,
            resolved_path: blocked_by_resolved,
            filter: Some(Box::new(assigned_to_me())),
            ..Default::default()
        };
        let results = query_service
            .execute(&tasks_where(vec![blocked_by_mine]))
            .await
            .unwrap();
        assert_eq!(ids(&results), [q.blocked.as_str()]);
    }

    /// A filter takes a node id or an anchor, and an anchor belongs to a
    /// relationship filter.
    #[tokio::test]
    async fn test_current_person_anchor_is_refused_beside_a_node_id_or_off_a_relationship() {
        let (query_service, _node_service, _temp) = create_test_services().await;

        let mut both = assigned_to_me();
        both.node_id = Some("some-person".to_string());
        let err = query_service
            .execute(&tasks_where(vec![both]))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("'node_id' or 'anchor', not both"), "{err}");

        let misplaced = QueryFilter {
            filter_type: FilterType::Property,
            operator: FilterOperator::Equals,
            property: Some("status".to_string()),
            value: Some(json!("open")),
            anchor: Some(nodespace_types::FilterAnchor::CurrentPerson),
            ..Default::default()
        };
        let err = query_service
            .execute(&tasks_where(vec![misplaced]))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("only to a relationship filter"), "{err}");
    }

    /// With no `has_role` edge the anchor falls back to the first person
    /// node, which is what `get_local_person` falls back to: the two must
    /// name the same person, whichever is asked.
    #[tokio::test]
    async fn test_current_person_anchor_agrees_with_get_local_person_without_an_owner_edge() {
        let (query_service, node_service, _temp) = create_test_services().await;
        let q = queue(&node_service).await;
        let me = node_service.get_local_person().await.unwrap().unwrap().id;
        node_service
            .store()
            .delete_generic_relationship(
                &me,
                nodespace_types::DATABASE_SETTINGS_NODE_ID,
                "has_role",
            )
            .await
            .unwrap();

        let local = node_service.get_local_person().await.unwrap().unwrap().id;
        let assigned_to_local = if local == me {
            q.mine.clone()
        } else {
            assert_eq!(local, q.other_person);
            q.theirs.clone()
        };
        let results = query_service
            .execute(&tasks_where(vec![assigned_to_me()]))
            .await
            .unwrap();
        assert_eq!(ids(&results), [assigned_to_local.as_str()]);
    }

    async fn archive_person(node_service: &NodeService, id: &str) {
        let person = node_service.get_node(id).await.unwrap().unwrap();
        node_service
            .update_node(
                id,
                person.version,
                crate::models::NodeUpdate::new()
                    .with_lifecycle_status(crate::governance::ARCHIVED.to_string()),
            )
            .await
            .unwrap();
    }

    async fn drop_owner_edge(node_service: &NodeService, owner: &str) {
        node_service
            .store()
            .delete_generic_relationship(
                owner,
                nodespace_types::DATABASE_SETTINGS_NODE_ID,
                "has_role",
            )
            .await
            .unwrap();
    }

    /// With no owner edge, an archived first person is passed over by the
    /// anchor exactly as `get_local_person` passes it over.
    #[tokio::test]
    async fn test_current_person_anchor_skips_an_archived_first_person_without_an_owner_edge() {
        let (query_service, node_service, _temp) = create_test_services().await;
        let q = queue(&node_service).await;
        let me = node_service.get_local_person().await.unwrap().unwrap().id;
        drop_owner_edge(&node_service, &me).await;
        archive_person(&node_service, &me).await;

        let local = node_service.get_local_person().await.unwrap().unwrap().id;
        assert_eq!(local, q.other_person, "the live person is the local one");
        let results = query_service
            .execute(&tasks_where(vec![assigned_to_me()]))
            .await
            .unwrap();
        assert_eq!(ids(&results), [q.theirs.as_str()]);
    }

    /// When every person is archived the anchor still names the earliest one,
    /// as `get_local_person` does.
    #[tokio::test]
    async fn test_current_person_anchor_falls_back_to_an_archived_person_when_none_is_live() {
        let (query_service, node_service, _temp) = create_test_services().await;
        let q = queue(&node_service).await;
        let me = node_service.get_local_person().await.unwrap().unwrap().id;
        drop_owner_edge(&node_service, &me).await;
        archive_person(&node_service, &me).await;
        archive_person(&node_service, &q.other_person).await;

        let local = node_service.get_local_person().await.unwrap().unwrap().id;
        assert_eq!(local, me, "the earliest person, archived");
        let results = query_service
            .execute(&tasks_where(vec![assigned_to_me()]))
            .await
            .unwrap();
        assert_eq!(ids(&results), [q.mine.as_str()]);
    }
}
