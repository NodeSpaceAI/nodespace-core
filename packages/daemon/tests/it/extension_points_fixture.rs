//! The daemon's extension points (ADR-082 §5), used the way a build composing
//! the daemon uses them: through `build_shared_services` and the public API
//! alone.
//!
//! This file tests the daemon half of the extension points (ADR-082 §9).
//!
//! Every test that calls `build_shared_services` first points the daemon's
//! home at a temporary directory and its embedding model at a file that does
//! not exist, so no test here reads the user's state or loads a model.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use nodespace_core::behaviors::{BehaviorRegistrationError, CollectionNodeBehavior, NodeBehavior};
use nodespace_core::extensions::{DataExtensionsError, EdgeFieldDeclaration};
use nodespace_core::models::schema::{EdgeField, EnumValue, SchemaFieldType};
use nodespace_core::{
    Node, NodeService, NodeUpdate, SqliteStore, ValidationError as NodeValidationError,
};
use nodespace_daemon::{
    build_shared_services, DaemonExtensions, DaemonExtensionsError, DatabaseManager,
    DatabaseRequiresExtensions, SharedServices,
};
use serde_json::json;
use tempfile::TempDir;

/// The extension id the fixture declares.
const FIXTURE_ID: &str = "fixture";

/// The fixture's subtype of `collection`.
const FIXTURE_TYPE: &str = "fixture-collection";

/// The behaviour of `fixture-collection extends collection`: a `max_members`
/// in its bucket must be at least 1.
struct FixtureCollectionBehavior;

impl NodeBehavior for FixtureCollectionBehavior {
    fn type_name(&self) -> &'static str {
        FIXTURE_TYPE
    }

    fn validate(&self, node: &Node) -> Result<(), NodeValidationError> {
        let max_members = node
            .properties
            .get(FIXTURE_TYPE)
            .and_then(|bucket| bucket.get("max_members"))
            .and_then(serde_json::Value::as_f64);
        match max_members {
            Some(n) if n < 1.0 => Err(NodeValidationError::InvalidProperties(
                "max_members must be at least 1".to_string(),
            )),
            _ => Ok(()),
        }
    }

    fn supports_markdown(&self) -> bool {
        false
    }
}

/// Held by every [`IsolatedDaemonHome`], so tests that share a process (a
/// plain `cargo test`) take turns with the environment instead of one test
/// restoring it while another still resolves the model path from it.
static ENVIRONMENT: Mutex<()> = Mutex::new(());

/// Points `NODESPACE_HOME` at a temporary directory and
/// `NODESPACED_MODEL_PATH` at a file that does not exist, and restores both
/// when dropped, a panic included. The environment is process-global: nextest
/// runs each test in its own process, and [`ENVIRONMENT`] serializes tests
/// that share one.
struct IsolatedDaemonHome {
    home: TempDir,
    saved: Vec<(&'static str, Option<OsString>)>,
    _environment: MutexGuard<'static, ()>,
}

impl IsolatedDaemonHome {
    fn new() -> Self {
        // A test that panicked while holding the lock restored the
        // environment as it unwound, so its poison carries no meaning here.
        let environment = ENVIRONMENT.lock().unwrap_or_else(PoisonError::into_inner);
        let home = TempDir::new().unwrap();
        let saved = ["NODESPACE_HOME", "NODESPACED_MODEL_PATH"]
            .map(|var| (var, std::env::var_os(var)))
            .into();
        std::env::set_var("NODESPACE_HOME", home.path());
        std::env::set_var(
            "NODESPACED_MODEL_PATH",
            home.path().join("no-model-here.gguf"),
        );
        Self {
            home,
            saved,
            _environment: environment,
        }
    }

    fn path(&self) -> &Path {
        self.home.path()
    }
}

impl Drop for IsolatedDaemonHome {
    fn drop(&mut self) {
        for (var, value) in self.saved.drain(..) {
            match value {
                Some(value) => std::env::set_var(var, value),
                None => std::env::remove_var(var),
            }
        }
    }
}

/// The daemon's shared services, built as a composing build builds them.
/// The context carries the extensions every database is built from.
async fn shared_services(extensions: DaemonExtensions) -> SharedServices {
    extensions
        .check()
        .expect("the fixture's extensions are valid");
    let declared = extensions.supported_extensions().to_vec();
    let (shared, model_task) = build_shared_services(extensions)
        .await
        .expect("the daemon starts");
    assert!(
        model_task.is_none() && !shared.context.has_model,
        "no model is loaded"
    );
    assert_eq!(shared.context.extensions.supported_extensions(), declared);
    shared
}

/// A closed database at `dir/name/name.sqlite` whose settings node requires
/// `ids`, marked through the core library the way an extension marks one.
async fn database_requiring(dir: &Path, name: &str, ids: &[&str]) -> PathBuf {
    let db_dir = dir.join(name);
    std::fs::create_dir_all(&db_dir).unwrap();
    let path = db_dir.join(format!("{name}.sqlite"));
    {
        let mut store = Arc::new(SqliteStore::new(path.clone()).await.unwrap());
        let node_service = NodeService::new(&mut store).await.unwrap();
        let settings = node_service
            .get_node("database-settings-singleton")
            .await
            .unwrap()
            .unwrap();
        node_service
            .update_node(
                &settings.id,
                settings.version,
                NodeUpdate::new()
                    .with_properties(serde_json::json!({ "required_extensions": ids })),
            )
            .await
            .unwrap();
    }
    assert!(
        !PathBuf::from(format!("{}-wal", path.display())).exists(),
        "the fixture closed cleanly"
    );
    path
}

/// The unsupported ids a database open was refused for, or `None` when it
/// opened.
async fn refused_for(manager: &DatabaseManager, path: PathBuf) -> Option<Vec<String>> {
    let id = manager.register(path).await.unwrap().id;
    match manager.get_or_open(&id).await {
        Ok(_) => None,
        Err(err) => Some(
            DatabaseRequiresExtensions::find_in(&err)
                .unwrap_or_else(|| panic!("a required-extensions refusal, got {err:#}"))
                .unsupported
                .clone(),
        ),
    }
}

/// A database marked with an id the build declares opens; one that also
/// lists an id the build does not declare is refused for that id alone.
#[tokio::test]
async fn a_database_requiring_a_supported_extension_opens() {
    let home = IsolatedDaemonHome::new();
    let shared = shared_services(DaemonExtensions::none().supported_extension(FIXTURE_ID)).await;
    let marked = database_requiring(home.path(), "marked", &[FIXTURE_ID]).await;
    let mixed = database_requiring(home.path(), "mixed", &[FIXTURE_ID, "other"]).await;
    let manager = DatabaseManager::load(home.path().join("databases.toml"), shared.context)
        .await
        .unwrap();

    assert_eq!(refused_for(&manager, marked).await, None);
    assert_eq!(
        refused_for(&manager, mixed).await,
        Some(vec!["other".to_string()])
    );
}

/// Core's own daemon supports no extension: the same database is refused.
#[tokio::test]
async fn core_refuses_a_database_requiring_any_extension() {
    let home = IsolatedDaemonHome::new();
    let shared = shared_services(DaemonExtensions::none()).await;
    let marked = database_requiring(home.path(), "marked", &[FIXTURE_ID]).await;
    let manager = DatabaseManager::load(home.path().join("databases.toml"), shared.context)
        .await
        .unwrap();

    assert_eq!(
        refused_for(&manager, marked).await,
        Some(vec![FIXTURE_ID.to_string()])
    );
}

/// A malformed extension id stops the daemon before it builds anything, with
/// the error `check` reports for it.
#[tokio::test]
async fn an_invalid_extension_id_stops_startup() {
    let _home = IsolatedDaemonHome::new();
    let extensions = DaemonExtensions::none().supported_extension("Fixture");
    let expected = DaemonExtensionsError::InvalidExtensionId("Fixture".to_string());
    assert_eq!(extensions.check(), Err(expected.clone()));

    let err = build_shared_services(extensions)
        .await
        .err()
        .expect("startup is refused");

    assert_eq!(err.downcast_ref::<DaemonExtensionsError>(), Some(&expected));
}

/// A behaviour handed to `build_shared_services` is registered in every
/// database the daemon opens: each one's writes are validated by it.
#[tokio::test]
async fn a_subtype_behaviour_is_enforced_in_every_database() {
    let home = IsolatedDaemonHome::new();
    let extensions = DaemonExtensions::none().behavior(Arc::new(FixtureCollectionBehavior));
    assert_eq!(extensions.data().check(), Ok(()));
    assert!(extensions
        .data()
        .behavior_registry()
        .unwrap()
        .get(FIXTURE_TYPE)
        .is_some());
    let shared = shared_services(extensions).await;
    let manager = DatabaseManager::load(home.path().join("databases.toml"), shared.context)
        .await
        .unwrap();

    for name in ["first", "second"] {
        let path = database_requiring(home.path(), name, &[]).await;
        let id = manager.register(path).await.unwrap().id;
        let database = manager.get_or_open(&id).await.unwrap();
        let node_service = database.node_service_grpc.node_service();
        nodespace_core::schema::handle_create_schema(
            &node_service,
            json!({
                "name": FIXTURE_TYPE,
                "extends": "collection",
                "fields": [
                    { "name": "max_members", "type": "number", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .unwrap();

        let refused = node_service
            .create_node(Node::new(
                FIXTURE_TYPE.to_string(),
                "Team".to_string(),
                json!({ "max_members": 0 }),
            ))
            .await;
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.to_string().contains("max_members must be at least 1")),
            "{name}: {refused:?}"
        );
        node_service
            .create_node(Node::new(
                FIXTURE_TYPE.to_string(),
                "Team".to_string(),
                json!({ "max_members": 2 }),
            ))
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    }
}

/// A behaviour for a type core defines stops the daemon at startup: another
/// build may add types, never replace core's rules.
#[tokio::test]
async fn a_behaviour_for_a_core_type_stops_startup() {
    let _home = IsolatedDaemonHome::new();
    let err =
        build_shared_services(DaemonExtensions::none().behavior(Arc::new(CollectionNodeBehavior)))
            .await
            .err()
            .expect("startup is refused");

    assert_eq!(
        err.downcast_ref::<DaemonExtensionsError>(),
        Some(&DaemonExtensionsError::Data(DataExtensionsError::Behavior(
            BehaviorRegistrationError::CoreType("collection".to_string())
        )))
    );
}

/// The fixture's `permission` on `member_of`, in its bucket of the edge:
/// `admin`, `modify` or `read_only`.
fn permission_on(relationship: &str) -> EdgeFieldDeclaration {
    EdgeFieldDeclaration::new(
        relationship,
        FIXTURE_ID,
        vec![EdgeField {
            name: "permission".to_string(),
            field_type: SchemaFieldType::Enum,
            core_values: Some(
                ["admin", "modify", "read_only"]
                    .map(|v| EnumValue::new(v, v))
                    .to_vec(),
            ),
            indexed: None,
            required: Some(true),
            default: None,
            target_type: None,
            description: None,
        }],
    )
}

/// Edge fields handed to `build_shared_services` are validated in every
/// database the daemon opens, and stored in the extension's bucket.
#[tokio::test]
async fn an_edge_field_is_validated_in_every_database() {
    let home = IsolatedDaemonHome::new();
    let shared =
        shared_services(DaemonExtensions::none().edge_fields(permission_on("member_of"))).await;
    let manager = DatabaseManager::load(home.path().join("databases.toml"), shared.context)
        .await
        .unwrap();

    for name in ["first", "second"] {
        let path = database_requiring(home.path(), name, &[]).await;
        let id = manager.register(path).await.unwrap().id;
        let database = manager.get_or_open(&id).await.unwrap();
        let node_service = database.node_service_grpc.node_service();
        let collection = node_service
            .create_node(Node::new(
                "collection".to_string(),
                "Team".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let member = node_service
            .create_node(Node::new(
                "text".to_string(),
                "Notes".to_string(),
                json!({}),
            ))
            .await
            .unwrap();

        let refused = node_service
            .create_relationship(
                &member,
                "member_of",
                &collection,
                json!({ "fixture": { "permission": "owner" } }),
            )
            .await;
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.to_string().contains("one of: admin, modify, read_only")),
            "{name}: {:?}",
            refused.map(|_| ())
        );

        node_service
            .create_relationship(
                &member,
                "member_of",
                &collection,
                json!({ "fixture": { "permission": "modify" } }),
            )
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let stored = node_service
            .store()
            .get_relationship_record(&member, &collection, "member_of")
            .await
            .unwrap()
            .expect("the edge is stored");
        assert_eq!(
            stored.properties["fixture"],
            json!({ "permission": "modify" }),
            "{name}"
        );
    }
}

/// Fields on a relationship another build may not add to stop the daemon at
/// startup: a `has_child` edge is recreated when its node moves, so the
/// bucket would not survive.
#[tokio::test]
async fn an_edge_field_declaration_on_has_child_stops_startup() {
    let _home = IsolatedDaemonHome::new();
    let err =
        build_shared_services(DaemonExtensions::none().edge_fields(permission_on("has_child")))
            .await
            .err()
            .expect("startup is refused");

    assert!(
        matches!(
            err.downcast_ref::<DaemonExtensionsError>(),
            Some(DaemonExtensionsError::Data(DataExtensionsError::EdgeFields {
                relationship,
                extension_id,
                ..
            })) if relationship == "has_child" && extension_id == FIXTURE_ID
        ),
        "{err:#}"
    );
}

/// The client id the fixture reserves for its own writers.
const FIXTURE_WRITER: &str = "fixture-writer";

/// A `CreateNode` request presenting `client_id` as its `x-ns-client-id`.
fn create_as(client_id: &str) -> tonic::Request<nodespace_daemon::nodespace::CreateNodeRequest> {
    let mut request = tonic::Request::new(nodespace_daemon::nodespace::CreateNodeRequest {
        node_type: "text".into(),
        content: format!("written as {client_id}"),
        properties: "{}".into(),
        ..Default::default()
    });
    request
        .metadata_mut()
        .insert("x-ns-client-id", client_id.parse().unwrap());
    request
}

/// A client id the build reserves is refused, with `PERMISSION_DENIED`, on
/// the node API of every database the daemon opens; any other id is served.
/// The build's own writer still writes under it in process.
#[tokio::test]
async fn a_reserved_client_id_is_refused_in_every_database() {
    use nodespace_daemon::nodespace::node_service_server::NodeService as _;

    let home = IsolatedDaemonHome::new();
    let shared = shared_services(DaemonExtensions::none().reserved_client_id(FIXTURE_WRITER)).await;
    assert_eq!(
        shared.context.extensions.reserved_client_ids(),
        [FIXTURE_WRITER]
    );
    let manager = DatabaseManager::load(home.path().join("databases.toml"), shared.context)
        .await
        .unwrap();

    for name in ["first", "second"] {
        let path = database_requiring(home.path(), name, &[]).await;
        let id = manager.register(path).await.unwrap().id;
        let database = manager.get_or_open(&id).await.unwrap();
        let grpc = &database.node_service_grpc;

        let refused = grpc
            .create_node(create_as(FIXTURE_WRITER))
            .await
            .unwrap_err();
        assert_eq!(
            refused.code(),
            tonic::Code::PermissionDenied,
            "{name}: {refused:?}"
        );
        grpc.create_node(create_as("window"))
            .await
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));

        grpc.node_service()
            .with_client(FIXTURE_WRITER)
            .create_node(Node::new(
                "text".to_string(),
                "in process".to_string(),
                json!({}),
            ))
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    }
}

/// The hosting binary's version reaches `GetDaemonVersion` from every
/// database's service set.
#[tokio::test]
async fn the_binary_version_is_reported_by_every_database() {
    use nodespace_daemon::nodespace::node_service_server::NodeService as _;

    let home = IsolatedDaemonHome::new();
    let shared = shared_services(DaemonExtensions::none().binary_version("host-1.2.3")).await;
    let manager = DatabaseManager::load(home.path().join("databases.toml"), shared.context)
        .await
        .unwrap();
    let path = database_requiring(home.path(), "first", &[]).await;
    let id = manager.register(path).await.unwrap().id;
    let database = manager.get_or_open(&id).await.unwrap();
    let version = database
        .node_service_grpc
        .get_daemon_version(tonic::Request::new(
            nodespace_daemon::nodespace::GetDaemonVersionRequest {},
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(version.binary_version, "host-1.2.3");
}

/// Core's own daemon reserves no client id: the same request is served.
#[tokio::test]
async fn core_reserves_no_client_id() {
    use nodespace_daemon::nodespace::node_service_server::NodeService as _;

    let home = IsolatedDaemonHome::new();
    let shared = shared_services(DaemonExtensions::none()).await;
    assert!(shared.context.extensions.reserved_client_ids().is_empty());
    let manager = DatabaseManager::load(home.path().join("databases.toml"), shared.context)
        .await
        .unwrap();
    let path = database_requiring(home.path(), "core", &[]).await;
    let id = manager.register(path).await.unwrap().id;
    let database = manager.get_or_open(&id).await.unwrap();

    database
        .node_service_grpc
        .create_node(create_as(FIXTURE_WRITER))
        .await
        .unwrap();
}

/// A reserved client id no request could present stops the daemon at
/// startup, with the error `check` reports for it.
#[tokio::test]
async fn an_invalid_reserved_client_id_stops_startup() {
    let _home = IsolatedDaemonHome::new();
    let extensions = DaemonExtensions::none().reserved_client_id(" padded ");
    let expected = DaemonExtensionsError::InvalidReservedClientId(" padded ".to_string());
    assert_eq!(extensions.check(), Err(expected.clone()));

    let err = build_shared_services(extensions)
        .await
        .err()
        .expect("startup is refused");

    assert_eq!(err.downcast_ref::<DaemonExtensionsError>(), Some(&expected));
}

/// A request's client id never switches playbook triggers off: a reactive
/// play fires for a node created over the node API whatever id the request
/// presents, as it does for one with none. The id core once reserved for
/// this is included, built from fragments so the value is not spelled out.
#[tokio::test]
async fn a_client_id_never_skips_playbook_triggers() {
    use nodespace_daemon::nodespace::node_service_server::NodeService as _;

    let home = IsolatedDaemonHome::new();
    let shared = shared_services(DaemonExtensions::none()).await;
    let manager = DatabaseManager::load(home.path().join("databases.toml"), shared.context)
        .await
        .unwrap();
    let path = database_requiring(home.path(), "plays", &[]).await;
    let id = manager.register(path).await.unwrap().id;
    let database = manager.get_or_open(&id).await.unwrap();
    let node_service = database.node_service_grpc.node_service();
    nodespace_core::schema::handle_create_schema(
        &node_service,
        json!({
            "name": "fixture-task",
            "fields": [{ "name": "status", "type": "text", "protection": "user", "indexed": false }]
        }),
    )
    .await
    .unwrap();
    node_service
        .create_node(Node::new(
            "play".to_string(),
            "close open fixture tasks".to_string(),
            json!({ "rules": [{
                "name": "close-open",
                "description": "Closes an open task",
                "trigger": { "type": "graph_event", "on": "node_created", "select": { "target_type": "fixture-task" } },
                "conditions": [{ "expr": "node.status == 'open'", "description": "The task is open" }],
                "actions": [{
                    "description": "Close it",
                    "action_type": "update_node",
                    "params": { "node_id": "{trigger.node.id}", "properties": { "status": "done" } }
                }]
            }] }),
        ))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let former_reserved = ["sync", "service"].join("-");
    for client_id in [
        None,
        Some("window"),
        Some("apply"),
        Some(former_reserved.as_str()),
    ] {
        let mut request = tonic::Request::new(nodespace_daemon::nodespace::CreateNodeRequest {
            node_type: "fixture-task".into(),
            content: format!("created as {client_id:?}"),
            properties: r#"{"status":"open"}"#.into(),
            ..Default::default()
        });
        if let Some(client_id) = client_id {
            request
                .metadata_mut()
                .insert("x-ns-client-id", client_id.parse().unwrap());
        }
        let created = database
            .node_service_grpc
            .create_node(request)
            .await
            .unwrap_or_else(|e| panic!("{client_id:?}: {e:?}"))
            .into_inner()
            .node_id;

        let mut closed = false;
        for _ in 0..200 {
            let node = node_service.get_node(&created).await.unwrap().unwrap();
            if node.properties["fixture-task"]["status"] == json!("done") {
                closed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            closed,
            "{client_id:?}: the play fired on the request's write"
        );
    }
}

// ---------------------------------------------------------------------------
// The author of a write (`WriteAuthor`): `created_by` and `modified_by`.
// ---------------------------------------------------------------------------

/// The stand-in build's author: whoever the test has signed in, or nobody.
/// It answers from memory, as the hook must.
#[derive(Default)]
struct SignedIn(Mutex<Option<String>>);

impl SignedIn {
    fn sign_in(&self, person: &str) {
        *self.0.lock().unwrap() = Some(person.to_string());
    }
}

impl nodespace_core::extensions::WriteAuthor for SignedIn {
    fn author(&self, _database: &Path) -> Option<String> {
        self.0.lock().unwrap().clone()
    }
}

/// One database opened by a daemon built with `extensions`.
async fn author_database(
    home: &IsolatedDaemonHome,
    extensions: DaemonExtensions,
) -> Arc<nodespace_daemon::DatabaseServices> {
    let shared = shared_services(extensions).await;
    let manager = DatabaseManager::load(home.path().join("databases.toml"), shared.context)
        .await
        .unwrap();
    let path = database_requiring(home.path(), "authored", &[]).await;
    let id = manager.register(path).await.unwrap().id;
    manager.get_or_open(&id).await.unwrap()
}

/// Creates a node through the node API, returning it as the response gives it.
async fn create_over_grpc(
    database: &nodespace_daemon::DatabaseServices,
    node_type: &str,
    content: &str,
) -> nodespace_daemon::nodespace::NodeData {
    use nodespace_daemon::nodespace::node_service_server::NodeService as _;
    database
        .node_service_grpc
        .create_node(tonic::Request::new(
            nodespace_daemon::nodespace::CreateNodeRequest {
                node_type: node_type.into(),
                content: content.into(),
                properties: "{}".into(),
                ..Default::default()
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .node_data
        .unwrap()
}

/// Creates a person named `first_name` through the node API.
async fn person_over_grpc(
    database: &nodespace_daemon::DatabaseServices,
    first_name: &str,
) -> nodespace_daemon::nodespace::NodeData {
    use nodespace_daemon::nodespace::node_service_server::NodeService as _;
    database
        .node_service_grpc
        .create_node(tonic::Request::new(
            nodespace_daemon::nodespace::CreateNodeRequest {
                node_type: "person".into(),
                properties: json!({ "first_name": first_name }).to_string(),
                ..Default::default()
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .node_data
        .unwrap()
}

/// Changes a node's content through the node API.
async fn edit_over_grpc(
    database: &nodespace_daemon::DatabaseServices,
    node_id: &str,
    content: &str,
) -> nodespace_daemon::nodespace::NodeData {
    use nodespace_daemon::nodespace::node_service_server::NodeService as _;
    database
        .node_service_grpc
        .update_node(tonic::Request::new(
            nodespace_daemon::nodespace::UpdateNodeRequest {
                node_id: node_id.into(),
                content: Some(content.into()),
                ..Default::default()
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .node_data
        .unwrap()
}

/// The ids of the nodes `node_id` reaches by `relationship`, read through the
/// node API.
async fn related_over_grpc(
    database: &nodespace_daemon::DatabaseServices,
    node_id: &str,
    relationship: &str,
) -> Vec<String> {
    use nodespace_daemon::nodespace::node_service_server::NodeService as _;
    let response = database
        .node_service_grpc
        .get_related_nodes(tonic::Request::new(
            nodespace_daemon::nodespace::GetRelatedNodesRequest {
                node_id: node_id.into(),
                relationship_name: relationship.into(),
                direction: "out".into(),
            },
        ))
        .await
        .unwrap()
        .into_inner();
    let nodes: Vec<serde_json::Value> = serde_json::from_str(&response.related_nodes_json).unwrap();
    nodes
        .iter()
        .map(|node| node["id"].as_str().unwrap().to_string())
        .collect()
}

/// The stored id of the edge `node_id --relationship--> person`, which a
/// rewrite of the link would change.
async fn author_edge_id(
    database: &nodespace_daemon::DatabaseServices,
    node_id: &str,
    relationship: &str,
    person: &str,
) -> Option<String> {
    database
        .node_service_grpc
        .node_service()
        .store()
        .get_relationship_id(node_id, person, relationship)
        .await
        .unwrap()
}

/// Where the build supplies an author, a node of any type is linked to that
/// person by `created_by` and `modified_by` as it is created, and the links
/// change neither its version nor its modified time.
#[tokio::test]
async fn a_new_node_of_any_type_is_linked_to_its_author() {
    let home = IsolatedDaemonHome::new();
    let signed_in = Arc::new(SignedIn::default());
    let database = author_database(
        &home,
        DaemonExtensions::none().write_author(signed_in.clone()),
    )
    .await;
    let ada = person_over_grpc(&database, "Ada").await;
    signed_in.sign_in(&ada.id);

    for node_type in ["text", "task", "collection"] {
        let content = format!("made by Ada as a {node_type}");
        let node = create_over_grpc(&database, node_type, &content).await;
        assert_eq!(
            related_over_grpc(&database, &node.id, "created_by").await,
            std::slice::from_ref(&ada.id),
            "{node_type}"
        );
        assert_eq!(
            related_over_grpc(&database, &node.id, "modified_by").await,
            std::slice::from_ref(&ada.id),
            "{node_type}"
        );
        let stored = database
            .node_service_grpc
            .node_service()
            .get_node(&node.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.version, 1,
            "{node_type}: the links bumped no version"
        );
        assert_eq!(
            stored.modified_at, stored.created_at,
            "{node_type}: the links changed no modified time"
        );
    }
}

/// An edit by someone else moves `modified_by` to them and leaves
/// `created_by`; an edit by the person who last modified the node changes
/// neither link.
#[tokio::test]
async fn an_edit_moves_modified_by_to_its_author_and_keeps_created_by() {
    let home = IsolatedDaemonHome::new();
    let signed_in = Arc::new(SignedIn::default());
    let database = author_database(
        &home,
        DaemonExtensions::none().write_author(signed_in.clone()),
    )
    .await;
    let ada = person_over_grpc(&database, "Ada").await;
    let grace = person_over_grpc(&database, "Grace").await;
    signed_in.sign_in(&ada.id);
    let note = create_over_grpc(&database, "text", "first").await;
    let created_by = author_edge_id(&database, &note.id, "created_by", &ada.id).await;
    assert!(created_by.is_some());

    signed_in.sign_in(&grace.id);
    let edited = edit_over_grpc(&database, &note.id, "second").await;
    assert_eq!(edited.version, 2, "one bump, for the edit alone");
    assert_eq!(
        related_over_grpc(&database, &note.id, "created_by").await,
        std::slice::from_ref(&ada.id)
    );
    assert_eq!(
        related_over_grpc(&database, &note.id, "modified_by").await,
        std::slice::from_ref(&grace.id)
    );
    assert_eq!(
        author_edge_id(&database, &note.id, "created_by", &ada.id).await,
        created_by,
        "created_by is set once"
    );

    let modified_by = author_edge_id(&database, &note.id, "modified_by", &grace.id).await;
    assert!(modified_by.is_some());
    edit_over_grpc(&database, &note.id, "third").await;
    assert_eq!(
        author_edge_id(&database, &note.id, "modified_by", &grace.id).await,
        modified_by,
        "an edit by the last modifier rewrites no link"
    );
    assert_eq!(
        author_edge_id(&database, &note.id, "created_by", &ada.id).await,
        created_by
    );
}

/// Core on its own supplies no author, and so records none: neither a daemon
/// with no hook nor a hook that answers nobody links anything.
#[tokio::test]
async fn with_no_author_no_link_is_recorded() {
    for extensions in [
        DaemonExtensions::none(),
        DaemonExtensions::none().write_author(Arc::new(SignedIn::default())),
    ] {
        let home = IsolatedDaemonHome::new();
        let database = author_database(&home, extensions).await;
        person_over_grpc(&database, "Ada").await;
        let note = create_over_grpc(&database, "text", "first").await;
        edit_over_grpc(&database, &note.id, "second").await;
        for relationship in ["created_by", "modified_by"] {
            assert!(
                related_over_grpc(&database, &note.id, relationship)
                    .await
                    .is_empty(),
                "{relationship}"
            );
        }
    }
}

/// No caller adds, changes or removes an author link, by either spelling:
/// each relationship write that names one is refused as an invalid argument
/// and leaves the links as they were.
#[tokio::test]
async fn author_links_cannot_be_written_by_hand() {
    use nodespace_daemon::nodespace::node_service_server::NodeService as _;

    let home = IsolatedDaemonHome::new();
    let signed_in = Arc::new(SignedIn::default());
    let database = author_database(
        &home,
        DaemonExtensions::none().write_author(signed_in.clone()),
    )
    .await;
    let ada = person_over_grpc(&database, "Ada").await;
    let grace = person_over_grpc(&database, "Grace").await;
    signed_in.sign_in(&ada.id);
    let note = create_over_grpc(&database, "text", "first").await;
    let grpc = &database.node_service_grpc;

    for (source, name, target) in [
        (&note.id, "created_by", &grace.id),
        (&note.id, "modified_by", &grace.id),
        (&grace.id, "created", &note.id),
    ] {
        let refused = grpc
            .create_relationship(tonic::Request::new(
                nodespace_daemon::nodespace::CreateRelationshipRequest {
                    source_id: source.clone(),
                    relationship_name: name.into(),
                    target_id: target.clone(),
                    edge_data_json: None,
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(
            refused.code(),
            tonic::Code::InvalidArgument,
            "{name}: {refused:?}"
        );
        assert!(
            refused.message().contains("author link"),
            "{name}: {refused:?}"
        );
    }
    for name in ["created_by", "modified_by"] {
        let refused = grpc
            .delete_relationship(tonic::Request::new(
                nodespace_daemon::nodespace::DeleteRelationshipRequest {
                    source_id: note.id.clone(),
                    relationship_name: name.into(),
                    target_id: ada.id.clone(),
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(
            refused.code(),
            tonic::Code::InvalidArgument,
            "{name}: {refused:?}"
        );
        let refused = grpc
            .update_relationship_properties(tonic::Request::new(
                nodespace_daemon::nodespace::UpdateRelationshipPropertiesRequest {
                    source_id: note.id.clone(),
                    relationship_name: name.into(),
                    target_id: ada.id.clone(),
                    properties_json: "{}".into(),
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(
            refused.code(),
            tonic::Code::InvalidArgument,
            "{name}: {refused:?}"
        );
    }

    assert_eq!(
        related_over_grpc(&database, &note.id, "created_by").await,
        std::slice::from_ref(&ada.id)
    );
    assert_eq!(
        related_over_grpc(&database, &note.id, "modified_by").await,
        std::slice::from_ref(&ada.id)
    );
}

/// Recording an author emits no event, so there is nothing for a Play to
/// react to: the write's own node event is all that is published.
#[tokio::test]
async fn recording_an_author_emits_no_relationship_event() {
    use nodespace_core::DomainEvent;

    let home = IsolatedDaemonHome::new();
    let signed_in = Arc::new(SignedIn::default());
    let database = author_database(
        &home,
        DaemonExtensions::none().write_author(signed_in.clone()),
    )
    .await;
    let ada = person_over_grpc(&database, "Ada").await;
    let grace = person_over_grpc(&database, "Grace").await;
    signed_in.sign_in(&ada.id);
    let mut events = database
        .node_service_grpc
        .node_service()
        .subscribe_to_events();

    let note = create_over_grpc(&database, "text", "first").await;
    signed_in.sign_in(&grace.id);
    edit_over_grpc(&database, &note.id, "second").await;
    assert_eq!(
        related_over_grpc(&database, &note.id, "modified_by").await,
        std::slice::from_ref(&grace.id),
        "the links were recorded"
    );

    let mut seen = 0;
    while let Ok(envelope) = events.try_recv() {
        seen += 1;
        assert!(
            matches!(
                envelope.event,
                DomainEvent::NodeCreated { .. } | DomainEvent::NodeUpdated { .. }
            ),
            "{envelope:?}"
        );
    }
    assert!(seen > 0, "the writes' own events were published");
}

/// A change applied from another device is written with
/// `WriteContext::skip_author_links`: the node keeps the authors it had, and
/// the receiving user is recorded as neither creator nor modifier.
#[tokio::test]
async fn a_change_applied_from_another_device_records_no_author() {
    let home = IsolatedDaemonHome::new();
    let signed_in = Arc::new(SignedIn::default());
    let database = author_database(
        &home,
        DaemonExtensions::none().write_author(signed_in.clone()),
    )
    .await;
    let ada = person_over_grpc(&database, "Ada").await;
    let grace = person_over_grpc(&database, "Grace").await;
    signed_in.sign_in(&ada.id);
    let note = create_over_grpc(&database, "text", "by Ada").await;

    signed_in.sign_in(&grace.id);
    let apply = database
        .node_service_grpc
        .node_service()
        .with_client("apply")
        .with_write_context(nodespace_core::WriteContext {
            skip_playbook_triggers: true,
            skip_invariant_rules: true,
            skip_author_links: true,
            skip_date_stamps: true,
            keep_given_times: false,
        });
    let arrived = apply
        .create_node(Node::new(
            "text".to_string(),
            "from another device".to_string(),
            json!({}),
        ))
        .await
        .unwrap();
    let current = apply.get_node(&note.id).await.unwrap().unwrap();
    apply
        .update_node(
            &note.id,
            current.version,
            NodeUpdate {
                content: Some("edited on another device".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    for relationship in ["created_by", "modified_by"] {
        assert!(
            related_over_grpc(&database, &arrived, relationship)
                .await
                .is_empty(),
            "{relationship}"
        );
        assert_eq!(
            related_over_grpc(&database, &note.id, relationship).await,
            std::slice::from_ref(&ada.id),
            "{relationship}"
        );
    }
}

/// An update made outside a transaction, as a schema change or a Play's
/// unchecked action makes one, moves `modified_by` in that update's own
/// write and leaves `created_by`.
#[tokio::test]
async fn an_unchecked_update_moves_modified_by_with_it() {
    let home = IsolatedDaemonHome::new();
    let signed_in = Arc::new(SignedIn::default());
    let database = author_database(
        &home,
        DaemonExtensions::none().write_author(signed_in.clone()),
    )
    .await;
    let ada = person_over_grpc(&database, "Ada").await;
    let grace = person_over_grpc(&database, "Grace").await;
    signed_in.sign_in(&ada.id);
    let note = create_over_grpc(&database, "text", "by Ada").await;

    signed_in.sign_in(&grace.id);
    database
        .node_service_grpc
        .node_service()
        .update_node_unchecked(
            &note.id,
            NodeUpdate {
                content: Some("changed by Grace".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(
        related_over_grpc(&database, &note.id, "created_by").await,
        std::slice::from_ref(&ada.id)
    );
    assert_eq!(
        related_over_grpc(&database, &note.id, "modified_by").await,
        std::slice::from_ref(&grace.id)
    );
}

/// An author id that names no person node records nothing: a create gets no
/// links, and an edit leaves the last modifier recorded.
#[tokio::test]
async fn an_author_that_is_not_a_person_records_nothing() {
    let home = IsolatedDaemonHome::new();
    let signed_in = Arc::new(SignedIn::default());
    let database = author_database(
        &home,
        DaemonExtensions::none().write_author(signed_in.clone()),
    )
    .await;
    let ada = person_over_grpc(&database, "Ada").await;
    let not_a_person = create_over_grpc(&database, "text", "a note, not a person").await;

    for author in [not_a_person.id.as_str(), "no-such-node"] {
        signed_in.sign_in(author);
        let note = create_over_grpc(&database, "text", "by nobody known").await;
        for relationship in ["created_by", "modified_by"] {
            assert!(
                related_over_grpc(&database, &note.id, relationship)
                    .await
                    .is_empty(),
                "{author}: {relationship}"
            );
        }
    }

    signed_in.sign_in(&ada.id);
    let note = create_over_grpc(&database, "text", "by Ada").await;
    for author in [not_a_person.id.as_str(), "no-such-node"] {
        signed_in.sign_in(author);
        edit_over_grpc(&database, &note.id, &format!("edited as {author}")).await;
        assert_eq!(
            related_over_grpc(&database, &note.id, "modified_by").await,
            std::slice::from_ref(&ada.id),
            "{author}: the last modifier stays"
        );
    }
}

/// Every node one transaction creates gets exactly one `created_by` and one
/// `modified_by`.
#[tokio::test]
async fn a_bulk_create_links_each_node_once() {
    let home = IsolatedDaemonHome::new();
    let signed_in = Arc::new(SignedIn::default());
    let database = author_database(
        &home,
        DaemonExtensions::none().write_author(signed_in.clone()),
    )
    .await;
    let ada = person_over_grpc(&database, "Ada").await;
    signed_in.sign_in(&ada.id);

    let ids = database
        .node_service_grpc
        .node_service()
        .bulk_create(
            (0..3)
                .map(|n| Node::new("text".to_string(), format!("note {n}"), json!({})))
                .collect(),
        )
        .await
        .unwrap();

    assert_eq!(ids.len(), 3);
    for id in &ids {
        for relationship in ["created_by", "modified_by"] {
            assert_eq!(
                related_over_grpc(&database, id, relationship).await,
                std::slice::from_ref(&ada.id),
                "{id}: {relationship}"
            );
        }
    }
}

/// The store refuses an author link written past the node service, by
/// either spelling.
#[tokio::test]
async fn the_store_refuses_an_author_link_written_directly() {
    let home = IsolatedDaemonHome::new();
    let database = author_database(&home, DaemonExtensions::none()).await;
    let ada = person_over_grpc(&database, "Ada").await;
    let note = create_over_grpc(&database, "text", "a note").await;
    let service = database.node_service_grpc.node_service();
    let store = service.store();

    for name in ["created_by", "modified_by", "created", "modified"] {
        let refused = store
            .create_generic_relationship(&note.id, &ada.id, name, None, &json!({}))
            .await;
        let error = refused.expect_err(name);
        assert!(
            error
                .downcast_ref::<nodespace_core::db::AuthorLinkRefused>()
                .is_some(),
            "{name} failed for another reason: {error:#}"
        );
    }
    for relationship in ["created_by", "modified_by"] {
        assert!(related_over_grpc(&database, &note.id, relationship)
            .await
            .is_empty());
    }
}

// ---------------------------------------------------------------------------
// Filling blank authors before a database is first synced.
// ---------------------------------------------------------------------------

/// A node's version and modified time, which a fill must not change.
async fn version_and_modified(
    database: &nodespace_daemon::DatabaseServices,
    node_id: &str,
) -> (i64, chrono::DateTime<chrono::Utc>) {
    let node = database
        .node_service_grpc
        .node_service()
        .get_node(node_id)
        .await
        .unwrap()
        .unwrap();
    (node.version, node.modified_at)
}

/// The fill links each blank author to the given person, `created_by` and
/// `modified_by` each on its own, and keeps every author already recorded.
/// No node's version or modified time changes, and no event is published,
/// so there is nothing for a Play to react to.
#[tokio::test]
async fn the_fill_links_each_blank_author_to_the_person() {
    let home = IsolatedDaemonHome::new();
    let signed_in = Arc::new(SignedIn::default());
    let database = author_database(
        &home,
        DaemonExtensions::none().write_author(signed_in.clone()),
    )
    .await;
    let owner = person_over_grpc(&database, "Owner").await;
    let ada = person_over_grpc(&database, "Ada").await;

    // Written while the database recorded no authorship.
    let blank = create_over_grpc(&database, "text", "written locally").await;
    let blank_task = create_over_grpc(&database, "task", "a local task").await;
    let edited_later = create_over_grpc(&database, "text", "edited later").await;
    // Written with an author.
    signed_in.sign_in(&ada.id);
    let authored = create_over_grpc(&database, "text", "written by Ada").await;
    edit_over_grpc(&database, &edited_later.id, "edited by Ada").await;
    let kept_creator = author_edge_id(&database, &authored.id, "created_by", &ada.id).await;
    let kept_modifier = author_edge_id(&database, &edited_later.id, "modified_by", &ada.id).await;
    assert!(kept_creator.is_some() && kept_modifier.is_some());

    let ids = [
        &owner.id,
        &ada.id,
        &blank.id,
        &blank_task.id,
        &edited_later.id,
        &authored.id,
    ];
    let mut before = Vec::new();
    for id in ids {
        before.push(version_and_modified(&database, id).await);
    }
    let service = database.node_service_grpc.node_service();
    let mut events = service.subscribe_to_events();

    let filled = service.fill_blank_authors(&owner.id).await.unwrap();

    for id in [&owner.id, &ada.id, &blank.id, &blank_task.id] {
        for relationship in ["created_by", "modified_by"] {
            assert_eq!(
                related_over_grpc(&database, id, relationship).await,
                std::slice::from_ref(&owner.id),
                "{id}: {relationship}"
            );
        }
    }
    // Filled separately: this node's creator was blank, its modifier was not.
    assert_eq!(
        related_over_grpc(&database, &edited_later.id, "created_by").await,
        std::slice::from_ref(&owner.id)
    );
    assert_eq!(
        related_over_grpc(&database, &edited_later.id, "modified_by").await,
        std::slice::from_ref(&ada.id)
    );
    assert_eq!(
        author_edge_id(&database, &edited_later.id, "modified_by", &ada.id).await,
        kept_modifier,
        "an existing modifier is kept"
    );
    for relationship in ["created_by", "modified_by"] {
        assert_eq!(
            related_over_grpc(&database, &authored.id, relationship).await,
            std::slice::from_ref(&ada.id),
            "{relationship}: an existing author is kept"
        );
    }
    assert_eq!(
        author_edge_id(&database, &authored.id, "created_by", &ada.id).await,
        kept_creator
    );
    // One more creator than modifier filled: `edited_later`.
    assert_eq!(filled.created_by, filled.modified_by + 1, "{filled:?}");

    for (id, before) in ids.into_iter().zip(before) {
        assert_eq!(
            version_and_modified(&database, id).await,
            before,
            "{id}: the fill changed no version or modified time"
        );
    }
    assert!(
        events.try_recv().is_err(),
        "the fill published an event a Play could react to"
    );
}

/// The built-in items core seeds stay blank: a shipped play and saved query,
/// a seeded tree with its body, a core schema, the database settings
/// singleton and the local person. A node a user puts under their own note
/// is filled like any other.
#[tokio::test]
async fn the_fill_leaves_built_in_items_blank() {
    use nodespace_core::markdown::{prepare_nodes_from_template, NodeTemplate, SeedTier};
    use nodespace_core::services::{CreateNodeParams, InsertPositionOwned};

    let home = IsolatedDaemonHome::new();
    let database = author_database(&home, DaemonExtensions::none()).await;
    let service = database.node_service_grpc.node_service();
    let owner = person_over_grpc(&database, "Owner").await;

    let template = NodeTemplate {
        id: "4f8e2b17-6c3d-4a95-b0e1-7d2c9f5a3b68".to_string(),
        title: "Seeded guidance".to_string(),
        root_node_type: "agent-guidance".to_string(),
        root_properties: json!({}),
        child_node_type: Some("text".to_string()),
        tier: SeedTier::System,
        markdown_content: "A seeded body.".to_string(),
    };
    service
        .seed_nodes_from_templates(vec![prepare_nodes_from_template(&template).unwrap()])
        .await
        .unwrap();
    let seeded_body: Vec<String> = service
        .get_children(&template.id)
        .await
        .unwrap()
        .into_iter()
        .map(|child| child.id)
        .collect();
    assert!(!seeded_body.is_empty());
    let play = service
        .query_nodes_by_type("play", true)
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("a shipped play")
        .id;
    let local_person = service.get_local_person().await.unwrap().unwrap().id;
    assert_ne!(local_person, owner.id);
    let core_schemas: Vec<String> = service
        .query_nodes_by_type("schema", true)
        .await
        .unwrap()
        .into_iter()
        .filter(|schema| schema.properties["isCore"] == json!(true))
        .map(|schema| schema.id)
        .collect();
    assert!(core_schemas.iter().any(|id| id == "text"));

    let note = create_over_grpc(&database, "text", "a user's note").await;
    let child = service
        .create_node_with_parent(CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: "under the note".to_string(),
            parent_id: Some(note.id.clone()),
            position: InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        })
        .await
        .unwrap();

    service.fill_blank_authors(&owner.id).await.unwrap();

    let built_in = [
        play,
        nodespace_core::services::query_service::core_queries::CORE_QUERY_IDS[0].to_string(),
        template.id.clone(),
        "database-settings-singleton".to_string(),
        local_person,
    ]
    .into_iter()
    .chain(seeded_body)
    .chain(core_schemas);
    for id in built_in {
        for relationship in ["created_by", "modified_by"] {
            assert!(
                related_over_grpc(&database, &id, relationship)
                    .await
                    .is_empty(),
                "{id}: {relationship}"
            );
        }
    }
    for id in [&note.id, &child] {
        assert_eq!(
            related_over_grpc(&database, id, "created_by").await,
            std::slice::from_ref(&owner.id),
            "{id}"
        );
    }
}

/// Everything a database holds when it opens is built in: filling a fresh
/// database links nothing but the person who was then added. A seed that
/// carries none of the markers the fill leaves out fails here.
#[tokio::test]
async fn the_fill_of_a_fresh_database_links_only_what_the_user_wrote() {
    let home = IsolatedDaemonHome::new();
    let database = author_database(&home, DaemonExtensions::none()).await;
    let owner = person_over_grpc(&database, "Owner").await;

    let filled = database
        .node_service_grpc
        .node_service()
        .fill_blank_authors(&owner.id)
        .await
        .unwrap();

    assert_eq!(
        filled,
        nodespace_core::db::FilledAuthors {
            created_by: 1,
            modified_by: 1
        }
    );
    assert_eq!(
        related_over_grpc(&database, &owner.id, "created_by").await,
        std::slice::from_ref(&owner.id)
    );
}

/// Run again, the fill finds nothing blank: it writes no link and rewrites
/// none it wrote before.
#[tokio::test]
async fn running_the_fill_again_changes_nothing() {
    let home = IsolatedDaemonHome::new();
    let database = author_database(&home, DaemonExtensions::none()).await;
    let service = database.node_service_grpc.node_service();
    let owner = person_over_grpc(&database, "Owner").await;
    let note = create_over_grpc(&database, "text", "written locally").await;

    let first = service.fill_blank_authors(&owner.id).await.unwrap();
    assert!(first.created_by > 0 && first.modified_by > 0, "{first:?}");
    let created_by = author_edge_id(&database, &note.id, "created_by", &owner.id).await;
    let modified_by = author_edge_id(&database, &note.id, "modified_by", &owner.id).await;
    assert!(created_by.is_some() && modified_by.is_some());

    let again = service.fill_blank_authors(&owner.id).await.unwrap();
    assert_eq!(again, nodespace_core::db::FilledAuthors::default());
    assert_eq!(
        author_edge_id(&database, &note.id, "created_by", &owner.id).await,
        created_by
    );
    assert_eq!(
        author_edge_id(&database, &note.id, "modified_by", &owner.id).await,
        modified_by
    );
}

/// The fill takes a person: any other id is refused and nothing is linked.
#[tokio::test]
async fn the_fill_refuses_an_id_that_is_not_a_person() {
    let home = IsolatedDaemonHome::new();
    let database = author_database(&home, DaemonExtensions::none()).await;
    let service = database.node_service_grpc.node_service();
    let note = create_over_grpc(&database, "text", "written locally").await;

    for id in [note.id.as_str(), "no-such-node"] {
        let refused = service.fill_blank_authors(id).await.unwrap_err();
        assert!(
            matches!(
                refused,
                nodespace_core::services::NodeServiceError::InvalidUpdate(_)
            ),
            "{id}: {refused:?}"
        );
    }
    for relationship in ["created_by", "modified_by"] {
        assert!(related_over_grpc(&database, &note.id, relationship)
            .await
            .is_empty());
    }
}

/// The stand-in build's current person: whoever the test has signed in, or
/// nobody. It answers from memory, as the hook must.
#[derive(Default)]
struct CurrentlySignedIn(Mutex<Option<String>>);

impl CurrentlySignedIn {
    fn sign_in(&self, person: &str) {
        *self.0.lock().unwrap() = Some(person.to_string());
    }
}

impl nodespace_core::extensions::CurrentPerson for CurrentlySignedIn {
    fn current_person(&self, _database: &Path) -> Option<String> {
        self.0.lock().unwrap().clone()
    }
}

/// The id of the current person, read through the node API.
async fn current_person_over_grpc(database: &nodespace_daemon::DatabaseServices) -> String {
    use nodespace_daemon::nodespace::node_service_server::NodeService as _;
    database
        .node_service_grpc
        .get_current_person(tonic::Request::new(nodespace_daemon::nodespace::Empty {}))
        .await
        .unwrap()
        .into_inner()
        .node
        .expect("a database with a person has a current person")
        .node_id
}

/// The id of the local person, read through the node API.
async fn local_person_over_grpc(database: &nodespace_daemon::DatabaseServices) -> String {
    use nodespace_daemon::nodespace::node_service_server::NodeService as _;
    database
        .node_service_grpc
        .get_local_person(tonic::Request::new(nodespace_daemon::nodespace::Empty {}))
        .await
        .unwrap()
        .into_inner()
        .node
        .expect("the seeded local person")
        .node_id
}

/// A task assigned to `person`, created through the node API.
async fn task_assigned_to(
    database: &nodespace_daemon::DatabaseServices,
    content: &str,
    person: &str,
) -> String {
    use nodespace_daemon::nodespace::node_service_server::NodeService as _;
    let task = create_over_grpc(database, "task", content).await;
    database
        .node_service_grpc
        .create_relationship(tonic::Request::new(
            nodespace_daemon::nodespace::CreateRelationshipRequest {
                source_id: person.into(),
                relationship_name: "tasks".into(),
                target_id: task.id.clone(),
                edge_data_json: None,
            },
        ))
        .await
        .unwrap();
    task.id
}

/// The tasks assigned to the current person, by the `current_person` anchor,
/// read through the node API.
async fn my_tasks_over_grpc(database: &nodespace_daemon::DatabaseServices) -> Vec<String> {
    tasks_over_grpc(
        database,
        json!([{
            "type": "relationship", "operator": "equals",
            "path": ["assignee"], "anchor": "current_person"
        }]),
    )
    .await
}

/// The ids of the tasks `filters` keep, sorted, read through the node API.
async fn tasks_over_grpc(
    database: &nodespace_daemon::DatabaseServices,
    filters: serde_json::Value,
) -> Vec<String> {
    use nodespace_daemon::nodespace::node_service_server::NodeService as _;
    let mut ids: Vec<String> = database
        .node_service_grpc
        .execute_query(tonic::Request::new(
            nodespace_daemon::nodespace::ExecuteQueryRequest {
                target_type: "task".into(),
                filters_json: Some(filters.to_string()),
                ..Default::default()
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .nodes
        .into_iter()
        .map(|node| node.id)
        .collect();
    ids.sort();
    ids
}

/// Where the build supplies the current person, reading the current person
/// and the `current_person` query anchor both resolve to that person, and the
/// local person is still the owner.
#[tokio::test]
async fn a_supplied_current_person_is_who_the_user_is() {
    let home = IsolatedDaemonHome::new();
    let signed_in = Arc::new(CurrentlySignedIn::default());
    let database = author_database(
        &home,
        DaemonExtensions::none().current_person(signed_in.clone()),
    )
    .await;
    let owner = local_person_over_grpc(&database).await;
    let ada = person_over_grpc(&database, "Ada").await;
    let owners_task = task_assigned_to(&database, "the owner's", &owner).await;
    let adas_task = task_assigned_to(&database, "Ada's", &ada.id).await;

    assert_eq!(current_person_over_grpc(&database).await, owner);
    assert_eq!(
        my_tasks_over_grpc(&database).await,
        vec![owners_task.clone()]
    );

    signed_in.sign_in(&ada.id);
    assert_eq!(current_person_over_grpc(&database).await, ada.id);
    assert_eq!(my_tasks_over_grpc(&database).await, vec![adas_task.clone()]);
    assert_eq!(
        local_person_over_grpc(&database).await,
        owner,
        "the local person is still the owner"
    );

    // Negated, the anchor keeps every task not assigned to the supplied person.
    assert_eq!(
        tasks_over_grpc(
            &database,
            json!([{
                "type": "relationship", "operator": "equals",
                "path": ["assignee"], "anchor": "current_person", "negate": true
            }]),
        )
        .await,
        vec![owners_task]
    );

    // Inside a related filter's nested filter: the tasks blocked by a task
    // assigned to the supplied person.
    let blocked = create_over_grpc(&database, "task", "waits on Ada").await.id;
    {
        use nodespace_daemon::nodespace::node_service_server::NodeService as _;
        database
            .node_service_grpc
            .create_relationship(tonic::Request::new(
                nodespace_daemon::nodespace::CreateRelationshipRequest {
                    source_id: adas_task.clone(),
                    relationship_name: "blocks".into(),
                    target_id: blocked.clone(),
                    edge_data_json: None,
                },
            ))
            .await
            .unwrap();
    }
    assert_eq!(
        tasks_over_grpc(
            &database,
            json!([{
                "type": "related", "operator": "exists", "path": ["blocked_by"],
                "filter": {
                    "type": "relationship", "operator": "equals",
                    "path": ["assignee"], "anchor": "current_person"
                }
            }]),
        )
        .await,
        vec![blocked]
    );
}

/// With no current person supplied, the current person is the local person,
/// for reading it and for the query anchor alike.
#[tokio::test]
async fn with_no_current_person_supplied_it_is_the_local_person() {
    let home = IsolatedDaemonHome::new();
    let database = author_database(&home, DaemonExtensions::none()).await;
    let owner = local_person_over_grpc(&database).await;
    let ada = person_over_grpc(&database, "Ada").await;
    let owners_task = task_assigned_to(&database, "the owner's", &owner).await;
    task_assigned_to(&database, "Ada's", &ada.id).await;

    assert_eq!(current_person_over_grpc(&database).await, owner);
    assert_eq!(my_tasks_over_grpc(&database).await, vec![owners_task]);
}

/// A current person that names no person node in the database, a node of
/// another type or an id that does not exist, resolves to the local person,
/// for reading it and for the query anchor alike.
#[tokio::test]
async fn a_current_person_that_is_not_a_person_is_the_local_person() {
    let home = IsolatedDaemonHome::new();
    let signed_in = Arc::new(CurrentlySignedIn::default());
    let database = author_database(
        &home,
        DaemonExtensions::none().current_person(signed_in.clone()),
    )
    .await;
    let owner = local_person_over_grpc(&database).await;
    let owners_task = task_assigned_to(&database, "the owner's", &owner).await;
    let text = create_over_grpc(&database, "text", "not a person").await;

    for supplied in [text.id.as_str(), "no-such-node"] {
        signed_in.sign_in(supplied);
        assert_eq!(
            current_person_over_grpc(&database).await,
            owner,
            "{supplied}"
        );
        assert_eq!(
            my_tasks_over_grpc(&database).await,
            std::slice::from_ref(&owners_task),
            "{supplied}"
        );
    }
}
