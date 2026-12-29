//! NodeService — public facade and shared infrastructure.
//!
//! This file owns:
//! - The `NodeService` struct definition and `Clone` impl
//! - Construction (`new`, `seed_*`) and accessors (`store`, `behaviors`, `with_client`,
//!   `subscribe_to_events`)
//! - Hierarchy methods (Phase 4 — kept here for now; will move to `hierarchy.rs`)
//! - `NodeAccessor` trait impl
//! - Module declarations for the focused sub-modules:
//!   `crud`, `relationship`, `schema`, `bulk`, `query`, `embedding`
//! - Shared helper functions (`compute_property_changes`, `extract_mentions`, etc.)
//! - All integration tests
//!
//! # Root Node Detection
//!
//! Nodes carry no root field. A node is a root when it has no incoming `has_child`
//! edge (no parent); see `NodeService::is_root_node`. Never use `node_type == "topic"`.
//!
//! Examples:
//! - Root node: no parent edge (e.g., @mention pages, date nodes)
//! - Child node: has a parent edge (e.g., notes within a topic)

use crate::behaviors::NodeBehaviorRegistry;
use crate::db::events::DomainEvent;
use crate::db::{SqliteStore, StoreChange, StoreOperation, TreeInvariantViolation, Tx};
use crate::models::{FilterOperator, Node, NodeFilter, NodeUpdate, PropertyFilter, SeedAspect};
use crate::playbook::types::namespaced_property_key;
use crate::services::error::NodeServiceError;
use crate::services::NodeAccessor;
use async_trait::async_trait;
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use tokio::sync::broadcast;

// Sub-module declarations
pub mod access_gate;
pub(crate) mod bulk;
pub(crate) mod comments;
pub mod conflicts;
pub(crate) mod crud;
pub(crate) mod embedding;
pub(crate) mod hierarchy;
pub(crate) mod invariants;
pub(crate) mod query;
pub(crate) mod relationship;
pub(crate) mod schema;
pub mod seed_updates;
mod system_fields;

#[cfg(test)]
mod dry_run_tests;
#[cfg(all(test, feature = "nlp"))]
mod embedded_property_update_tests;
#[cfg(test)]
mod hierarchy_event_tests;
#[cfg(test)]
mod inherited_behavior_rule_tests;
#[cfg(test)]
mod merge_event_tests;

pub use bulk::TrustedImportFollowUp;
pub use comments::{CommentCount, CommentHighlight, NodeHighlights, ReplicatedAuthors};
pub use conflicts::deterministic_conflict_id;
pub use hierarchy::render_subtree_markdown;
pub use invariants::DryRunVerdict;
pub use relationship::{CreatedRelationship, NewNodeLink, NewRelationship, StoredEdge};
pub use seed_updates::{
    context_paths_version, links_version, shipped_core_schema, shipped_seed_aspect_text,
    SeedUpdateComparison, ShippedLinks,
};

/// Reserved ID for the DatabaseSettingsNode singleton instance.
///
/// The `database-settings` schema node stores its own id as the slug
/// `"database-settings"`, so the instance must use a distinct reserved id to
/// avoid colliding with it. Seeding and the singleton idempotency guard both
/// key off this constant so the node is deterministic and created at most once.
pub(crate) const DATABASE_SETTINGS_NODE_ID: &str = nodespace_types::DATABASE_SETTINGS_NODE_ID;

/// Compute property changes between pre-mutation and post-mutation node properties
///
/// Diffs the top-level keys within each namespace. For namespaced properties
/// (e.g., `{"task": {"status": "done"}}`), diffs within each namespace object,
/// producing keys like `"task.status"`. Only handles single-level nesting
/// (namespace → property), matching NodeSpace's storage format where properties
/// are stored as `{ "node_type": { "prop": value } }`.
///
/// Returns a `Vec<PropertyChange>` describing what changed.
fn compute_property_changes(old: &Value, new: &Value) -> Vec<crate::db::events::PropertyChange> {
    use crate::db::events::PropertyChange;

    let mut changes = Vec::new();

    let old_obj = match old.as_object() {
        Some(o) => o,
        None => return changes,
    };
    let new_obj = match new.as_object() {
        Some(o) => o,
        None => return changes,
    };

    // Collect all keys from both old and new
    let mut all_keys: HashSet<&String> = old_obj.keys().collect();
    all_keys.extend(new_obj.keys());

    for key in all_keys {
        let old_val = old_obj.get(key);
        let new_val = new_obj.get(key);

        match (old_val, new_val) {
            (Some(ov), Some(nv)) => {
                // Both exist — check if the value changed
                if ov != nv {
                    // If both are objects (namespace), diff their contents
                    if let (Some(old_ns), Some(new_ns)) = (ov.as_object(), nv.as_object()) {
                        let mut ns_keys: HashSet<&String> = old_ns.keys().collect();
                        ns_keys.extend(new_ns.keys());
                        for ns_key in ns_keys {
                            let old_ns_val = old_ns.get(ns_key);
                            let new_ns_val = new_ns.get(ns_key);
                            if old_ns_val != new_ns_val {
                                changes.push(PropertyChange {
                                    key: namespaced_property_key(key, ns_key),
                                    old_value: old_ns_val.cloned(),
                                    new_value: new_ns_val.cloned(),
                                });
                            }
                        }
                    } else {
                        // Scalar change at top level
                        changes.push(PropertyChange {
                            key: key.clone(),
                            old_value: Some(ov.clone()),
                            new_value: Some(nv.clone()),
                        });
                    }
                }
            }
            (Some(ov), None) => {
                // Property removed
                changes.push(PropertyChange {
                    key: key.clone(),
                    old_value: Some(ov.clone()),
                    new_value: None,
                });
            }
            (None, Some(nv)) => {
                // Property added
                changes.push(PropertyChange {
                    key: key.clone(),
                    old_value: None,
                    new_value: Some(nv.clone()),
                });
            }
            (None, None) => unreachable!(),
        }
    }

    changes
}

#[cfg(test)]
mod property_change_tests {
    use super::*;
    use serde_json::json;

    /// Helper: find a PropertyChange by key in the result vec.
    fn find_change<'a>(
        changes: &'a [crate::db::events::PropertyChange],
        key: &str,
    ) -> Option<&'a crate::db::events::PropertyChange> {
        changes.iter().find(|c| c.key == key)
    }

    #[test]
    fn test_no_changes() {
        let old = json!({"title": "hello", "task": {"status": "todo"}});
        let new = json!({"title": "hello", "task": {"status": "todo"}});
        let changes = compute_property_changes(&old, &new);
        assert!(
            changes.is_empty(),
            "identical objects should produce no changes"
        );
    }

    #[test]
    fn test_scalar_property_changed() {
        let old = json!({"title": "old title", "color": "red"});
        let new = json!({"title": "new title", "color": "red"});
        let changes = compute_property_changes(&old, &new);

        assert_eq!(changes.len(), 1);
        let c = &changes[0];
        assert_eq!(c.key, "title");
        assert_eq!(c.old_value, Some(json!("old title")));
        assert_eq!(c.new_value, Some(json!("new title")));
    }

    #[test]
    fn test_scalar_property_changed_number() {
        let old = json!({"count": 1});
        let new = json!({"count": 42});
        let changes = compute_property_changes(&old, &new);

        assert_eq!(changes.len(), 1);
        let c = &changes[0];
        assert_eq!(c.key, "count");
        assert_eq!(c.old_value, Some(json!(1)));
        assert_eq!(c.new_value, Some(json!(42)));
    }

    #[test]
    fn test_namespace_inner_property_changed() {
        let old = json!({"task": {"status": "todo", "priority": "low"}});
        let new = json!({"task": {"status": "done", "priority": "low"}});
        let changes = compute_property_changes(&old, &new);

        assert_eq!(changes.len(), 1);
        let c = &changes[0];
        assert_eq!(c.key, "task.status");
        assert_eq!(c.old_value, Some(json!("todo")));
        assert_eq!(c.new_value, Some(json!("done")));
    }

    #[test]
    fn test_namespace_multiple_inner_changes() {
        let old = json!({"task": {"status": "todo", "priority": "low"}});
        let new = json!({"task": {"status": "done", "priority": "high"}});
        let changes = compute_property_changes(&old, &new);

        assert_eq!(changes.len(), 2);
        let status = find_change(&changes, "task.status").expect("should have task.status change");
        assert_eq!(status.old_value, Some(json!("todo")));
        assert_eq!(status.new_value, Some(json!("done")));

        let priority =
            find_change(&changes, "task.priority").expect("should have task.priority change");
        assert_eq!(priority.old_value, Some(json!("low")));
        assert_eq!(priority.new_value, Some(json!("high")));
    }

    #[test]
    fn test_namespace_inner_property_added() {
        let old = json!({"task": {"status": "todo"}});
        let new = json!({"task": {"status": "todo", "due": "2026-04-01"}});
        let changes = compute_property_changes(&old, &new);

        assert_eq!(changes.len(), 1);
        let c = &changes[0];
        assert_eq!(c.key, "task.due");
        assert_eq!(c.old_value, None);
        assert_eq!(c.new_value, Some(json!("2026-04-01")));
    }

    #[test]
    fn test_namespace_inner_property_removed() {
        let old = json!({"task": {"status": "todo", "due": "2026-04-01"}});
        let new = json!({"task": {"status": "todo"}});
        let changes = compute_property_changes(&old, &new);

        assert_eq!(changes.len(), 1);
        let c = &changes[0];
        assert_eq!(c.key, "task.due");
        assert_eq!(c.old_value, Some(json!("2026-04-01")));
        assert_eq!(c.new_value, None);
    }

    #[test]
    fn test_property_added() {
        let old = json!({"title": "hello"});
        let new = json!({"title": "hello", "color": "blue"});
        let changes = compute_property_changes(&old, &new);

        assert_eq!(changes.len(), 1);
        let c = &changes[0];
        assert_eq!(c.key, "color");
        assert_eq!(c.old_value, None);
        assert_eq!(c.new_value, Some(json!("blue")));
    }

    #[test]
    fn test_property_removed() {
        let old = json!({"title": "hello", "color": "blue"});
        let new = json!({"title": "hello"});
        let changes = compute_property_changes(&old, &new);

        assert_eq!(changes.len(), 1);
        let c = &changes[0];
        assert_eq!(c.key, "color");
        assert_eq!(c.old_value, Some(json!("blue")));
        assert_eq!(c.new_value, None);
    }

    #[test]
    fn test_non_object_inputs_return_empty() {
        // old is not an object
        let changes = compute_property_changes(&json!("string"), &json!({"a": 1}));
        assert!(changes.is_empty(), "non-object old should return empty");

        // new is not an object
        let changes = compute_property_changes(&json!({"a": 1}), &json!(42));
        assert!(changes.is_empty(), "non-object new should return empty");

        // both non-objects
        let changes = compute_property_changes(&json!(null), &json!(true));
        assert!(changes.is_empty(), "both non-object should return empty");

        // null values
        let changes = compute_property_changes(&json!(null), &json!(null));
        assert!(changes.is_empty(), "null inputs should return empty");
    }

    #[test]
    fn test_both_empty_objects() {
        let changes = compute_property_changes(&json!({}), &json!({}));
        assert!(
            changes.is_empty(),
            "two empty objects should produce no changes"
        );
    }

    #[test]
    fn test_mixed_scalar_and_namespace_changes() {
        let old = json!({
            "title": "old",
            "task": {"status": "todo"}
        });
        let new = json!({
            "title": "new",
            "task": {"status": "done"}
        });
        let changes = compute_property_changes(&old, &new);

        assert_eq!(changes.len(), 2);
        let title = find_change(&changes, "title").expect("should have title change");
        assert_eq!(title.old_value, Some(json!("old")));
        assert_eq!(title.new_value, Some(json!("new")));

        let status = find_change(&changes, "task.status").expect("should have task.status change");
        assert_eq!(status.old_value, Some(json!("todo")));
        assert_eq!(status.new_value, Some(json!("done")));
    }

    #[test]
    fn test_type_change_scalar_to_object() {
        // old has a scalar, new has an object for the same key — treated as scalar change
        // because old value is not an object for that key
        let old = json!({"task": "simple string"});
        let new = json!({"task": {"status": "todo"}});
        let changes = compute_property_changes(&old, &new);

        assert_eq!(changes.len(), 1);
        let c = &changes[0];
        assert_eq!(c.key, "task");
        assert_eq!(c.old_value, Some(json!("simple string")));
        assert_eq!(c.new_value, Some(json!({"status": "todo"})));
    }

    #[test]
    fn test_type_change_object_to_scalar() {
        let old = json!({"task": {"status": "todo"}});
        let new = json!({"task": "collapsed"});
        let changes = compute_property_changes(&old, &new);

        assert_eq!(changes.len(), 1);
        let c = &changes[0];
        assert_eq!(c.key, "task");
        assert_eq!(c.old_value, Some(json!({"status": "todo"})));
        assert_eq!(c.new_value, Some(json!("collapsed")));
    }
}

/// Default limit for query_nodes_simple when no limit is specified.
/// Prevents accidental full table scans and improves performance.
pub const DEFAULT_QUERY_LIMIT: usize = 100;

/// Type alias for subtree data returned by `get_subtree_data`
///
/// Contains (root_node, node_map, adjacency_list) where:
/// - root_node: Option<Node> - the root node if it exists
/// - node_map: HashMap<String, Node> - all nodes indexed by ID
/// - adjacency_list: HashMap<String, Vec<String>> - children IDs indexed by parent ID (sorted by order)
pub type SubtreeData = (
    Option<Node>,
    HashMap<String, Node>,
    HashMap<String, Vec<String>>,
);

/// Parameters for creating a node
///
/// This struct is used by `NodeService::create_node_with_parent()` to encapsulate
/// all parameters needed for node creation.
///
/// # ID Generation Strategy
///
/// The `id` field supports three distinct scenarios:
///
/// 1. **Frontend-provided UUID** (Tauri commands): The frontend pre-generates UUIDs for
///    optimistic UI updates and local state tracking (`persistedNodeIds`). This ensures
///    ID consistency between client and server, preventing sync issues.
///
/// 2. **Auto-generated UUID** (MCP handlers): Server-side generation for external clients
///    like AI assistants. This prevents ID conflicts and maintains security boundaries.
///
/// 3. **Date-based ID** (special case): Date nodes use their content (YYYY-MM-DD format)
///    as the ID, enabling predictable lookups and ensuring uniqueness by date.
///
/// # Security Considerations
///
/// When accepting frontend-provided IDs:
///
/// - **UUID validation**: Non-date nodes must provide valid UUID format. Invalid UUIDs
///   are rejected with `InvalidOperation` error.
/// - **Database constraints**: The database enforces UNIQUE constraint on `nodes.id`,
///   preventing collisions at the storage layer.
/// - **Trust boundary**: Only Tauri commands (trusted in-process frontend) can provide
///   custom IDs. MCP handlers (external AI clients) always use server-side generation.
///
/// # Examples
///
/// ```no_run
/// # use nodespace_core::services::{CreateNodeParams, InsertPositionOwned};
/// # use serde_json::json;
/// // Auto-generated ID (MCP path)
/// let params = CreateNodeParams {
///     id: None,
///     node_type: "text".to_string(),
///     content: "Hello World".to_string(),
///     parent_id: Some("parent-123".to_string()),
///     position: InsertPositionOwned::Beginning,
///     properties: json!({}),
///     lifecycle_status: None,
/// };
///
/// // Frontend-provided UUID (Tauri path)
/// let frontend_id = uuid::Uuid::new_v4().to_string();
/// let params_with_id = CreateNodeParams {
///     id: Some(frontend_id),
///     node_type: "text".to_string(),
///     content: "Tracked by frontend".to_string(),
///     parent_id: None,
///     position: InsertPositionOwned::Beginning,
///     properties: json!({}),
///     lifecycle_status: None,
/// };
/// ```
#[derive(Debug, Clone)]
pub struct CreateNodeParams {
    /// Optional ID for the node. If None, will be auto-generated (UUID for most types, content for date nodes)
    pub id: Option<String>,
    /// Type of the node (text, task, date, etc.)
    pub node_type: String,
    /// Content of the node
    pub content: String,
    /// Optional parent node ID (container/root will be auto-derived from parent chain)
    pub parent_id: Option<String>,
    /// Where to insert the new node among the parent's children.
    /// Callers that want append-at-end should use `InsertPositionOwned::End`.
    pub position: crate::services::InsertPositionOwned,
    /// Additional node properties as JSON
    pub properties: Value,
    /// Lifecycle status to create the node with. `None` defaults to
    /// `"active"`. Set this instead of creating the node and then calling a
    /// separate update — the latter (ADR-069 §5/F6) can fail after the
    /// create has already committed, leaving a node the caller wanted
    /// archived/draft live and visible as active. Setting it here makes the
    /// status part of the single create write, so there is no window where
    /// the wrong status is observable.
    pub lifecycle_status: Option<String>,
}

/// Broadcast channel capacity for domain events — the LIVE channel `emit_event`
/// publishes on and every consumer (`subscribe_to_events`) reads.
///
/// It must comfortably buffer a bulk import's burst: relationship events are not
/// node-keyed, so they broadcast immediately (they bypass the batch guard), and a
/// subscriber doing slow per-event work (for example, forwarding each
/// `member_of` edge over the network) drains slower than a batch import emits. A
/// broadcast receiver only misses events if it falls MORE than this many behind,
/// so a burst larger than the buffer makes such a subscriber lag and DROP edges.
/// 128 overflowed on a ~320-edge collection import; 4096 covers a realistic
/// multi-collection import while staying tiny in memory (each envelope is a few
/// small ids).
pub const DOMAIN_EVENT_CHANNEL_CAPACITY: usize = 4096;

/// The `_seed` key on a seeded root holding the fingerprint of the body
/// seeding last wrote beneath it. Reconciliation replaces a body only while
/// what is stored still matches it; see `NodeService::guidance_is_as_seeded`.
const GUIDANCE_SEEDED_FINGERPRINT_KEY: &str = "guidance_seeded_fingerprint";

tokio::task_local! {
    /// Set while a [`NodeService::with_transaction`] closure runs, so
    /// [`NodeService::emit_event`] can refuse, in debug builds, to broadcast
    /// from inside a transaction — such code must use `emit_event_in_tx`.
    static IN_TRANSACTION: ();
}

/// The task — or, outside any tokio task, the thread — that emits an event
/// or opens a batch. A batch belongs to the emitter that opened it, so each
/// emitter's events join its own batch (see [`BatchState::offer`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Emitter {
    Task(tokio::task::Id),
    Thread(std::thread::ThreadId),
}

impl Emitter {
    fn current() -> Self {
        match tokio::task::try_id() {
            Some(id) => Emitter::Task(id),
            None => Emitter::Thread(std::thread::current().id()),
        }
    }
}

/// An event on its way out, with the write context of the write that
/// emitted it. Subscribers of [`NodeService::subscribe_to_events`] get the
/// envelope alone; the playbook engine gets both, through
/// [`NodeService::subscribe_to_emitted_events`], to tell how the write is
/// treated (ADR-073, ADR-060 §7). Every buffer an event waits in (a
/// transaction's, a batch's) holds it in this form, so no path can drop the
/// write context.
#[derive(Debug, Clone)]
pub(crate) struct EmittedEvent {
    pub(crate) envelope: crate::db::events::EventEnvelope,
    pub(crate) write_context: crate::db::events::WriteContext,
}

/// One open `begin_batch_emit` batch: the guard's `token`, the emitter that
/// opened it, and its events keyed by node id and origin (see
/// [`BatchState::offer`]).
struct OpenBatch {
    token: u64,
    owner: Emitter,
    events: HashMap<BatchKey, HeldEvent>,
}

/// What a batch holds events under: the node, the client the write came
/// from, its write context, and the play that made it, if any. Writes that
/// differ in any of these never merge, so one writer's changes are never
/// relabelled with another's metadata — a write that skips playbook
/// triggers must not reach the playbook engine (ADR-073) as one that does,
/// nor the reverse, and a user's edit must not carry a play's chain depth,
/// nor a play's write lose it.
#[derive(PartialEq, Eq, Hash)]
struct BatchKey {
    node_id: String,
    source_client_id: Option<String>,
    write_context: crate::db::events::WriteContext,
    source_playbook_id: Option<String>,
}

impl BatchKey {
    fn new(node_id: String, event: &EmittedEvent) -> Self {
        let metadata = &event.envelope.metadata;
        BatchKey {
            node_id,
            source_client_id: metadata.source_client_id.clone(),
            write_context: event.write_context,
            source_playbook_id: metadata
                .playbook_context
                .as_ref()
                .map(|context| context.source_playbook_id.clone()),
        }
    }
}

/// Where an event falls in publication order: the sequence number of its
/// write (a transaction's events share one), then its place among the
/// events that write produced. A transaction's events keep the order it
/// produced them in, so a cascade delete announced parent first stays
/// parent first in a batch.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct EventOrder {
    seq: u64,
    index: usize,
}

/// A batch's merged event for one [`BatchKey`], with the [`EventOrder`] of
/// the latest write merged into it, which orders both merges and the flush
/// (see [`BatchState::offer`]).
struct HeldEvent {
    order: EventOrder,
    event: EmittedEvent,
}

/// The open `begin_batch_emit` batches, shared by every clone of a
/// `NodeService` and by its store notifier. With none open, every event
/// broadcasts as it arrives.
///
/// Transactions do not live here: a transaction's events are buffered on its
/// own [`NodeServiceTx`] and only reach this state once committed, so an
/// event from code outside a transaction can never be buffered into — or
/// discarded with — someone else's transaction (ADR-069 §2).
#[derive(Default)]
pub(crate) struct BatchState {
    batches: Vec<OpenBatch>,
    next_token: u64,
    next_seq: u64,
}

impl BatchState {
    /// The next publication sequence number. A transaction reserves its
    /// number while it still holds the store's write guard, so between
    /// transactions numbers follow commit order even when two committed
    /// transactions publish in the opposite order. A non-transactional
    /// write takes its number only when its event is routed, after it has
    /// released the write guard, so a transaction committing in that window
    /// can be numbered ahead of it.
    fn next_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    fn open(&mut self, owner: Emitter) -> u64 {
        self.next_token += 1;
        let token = self.next_token;
        self.batches.push(OpenBatch {
            token,
            owner,
            events: HashMap::new(),
        });
        token
    }

    /// Remove and return the batch `token` names, if it is still open.
    fn close(&mut self, token: u64) -> Option<OpenBatch> {
        let index = self.batches.iter().position(|b| b.token == token)?;
        Some(self.batches.remove(index))
    }

    /// Offer a node-keyed `envelope` published at `order` by `emitter` to an
    /// open batch: the most recent batch `emitter` opened itself, else the
    /// most recently opened batch of all. The batch holds one envelope per
    /// [`BatchKey`], merging each new one with the held one in `order`
    /// (see [`coalesce_envelopes`]). A write published late whose `order` falls
    /// between two already merged is treated as the earlier of the pair, so
    /// a key it shares takes its `old_value` rather than the first write's.
    /// Returns the envelope when no batch is open, for the caller to
    /// broadcast.
    fn offer(
        &mut self,
        emitter: Emitter,
        node_id: String,
        order: EventOrder,
        event: EmittedEvent,
    ) -> Option<EmittedEvent> {
        let index = self
            .batches
            .iter()
            .rposition(|b| b.owner == emitter)
            .or_else(|| self.batches.len().checked_sub(1));
        let Some(index) = index else {
            return Some(event);
        };
        let key = BatchKey::new(node_id, &event);
        let events = &mut self.batches[index].events;
        // One key, one write context: a merge keeps it.
        let merged = match events.remove(&key) {
            Some(held) if held.order > order => HeldEvent {
                order: held.order,
                event: EmittedEvent {
                    envelope: coalesce_envelopes(event.envelope, held.event.envelope),
                    write_context: held.event.write_context,
                },
            },
            Some(held) => HeldEvent {
                order,
                event: EmittedEvent {
                    envelope: coalesce_envelopes(held.event.envelope, event.envelope),
                    write_context: event.write_context,
                },
            },
            None => HeldEvent { order, event },
        };
        events.insert(key, merged);
        None
    }

    /// Route one event emitted now, outside any transaction: into an open
    /// batch when it is node-keyed and one is open, otherwise returned for
    /// the caller to broadcast. Relationship events are not node-keyed and
    /// always broadcast.
    fn route(&mut self, event: EmittedEvent) -> Option<EmittedEvent> {
        match envelope_node_id(&event.envelope) {
            Some(id) if !self.batches.is_empty() => {
                let order = EventOrder {
                    seq: self.next_seq(),
                    index: 0,
                };
                self.offer(Emitter::current(), id, order, event)
            }
            _ => Some(event),
        }
    }
}

/// Whether an event envelope passes the origin filter, and so is forwarded to
/// the origin-filtered event channel.
///
/// Every envelope passes except those whose source client matches the
/// configured excluded origin (when one is set). The excluded origin is set
/// through `NodeService::set_excluded_event_origin`; core assumes no particular
/// id, so until one is set the origin-filtered channel mirrors the main channel.
///
/// Correctness depends on the excluded writer propagating its client id onto the
/// event's `source_client_id`, which per-node and bulk `NodeService` writes do.
fn passes_origin_filter(
    excluded: &RwLock<Option<String>>,
    envelope: &crate::db::events::EventEnvelope,
) -> bool {
    let guard = excluded.read().unwrap_or_else(|e| e.into_inner());
    match guard.as_deref() {
        Some(ex) => envelope.metadata.source_client_id.as_deref() != Some(ex),
        None => true,
    }
}

/// RAII guard returned by `NodeService::begin_batch_emit`.
///
/// While this guard is live, domain events emitted by the store notifier are
/// coalesced per node (see [`coalesce_envelopes`]) instead of broadcast
/// individually.
/// On `Drop` the accumulated events are flushed to the broadcast channel —
/// at most one event per node. A guard flushes only its own batch, whatever
/// other guards are open or drop around it.
pub struct BatchEmitGuard {
    state: Arc<Mutex<BatchState>>,
    token: u64,
    tx: broadcast::Sender<crate::db::events::EventEnvelope>,
    /// Origin-filtered mirror of `tx`; see `NodeService::origin_filtered_event_tx`.
    filtered_tx: broadcast::Sender<crate::db::events::EventEnvelope>,
    /// Origin withheld from `filtered_tx`; see `NodeService::excluded_event_origin`.
    excluded_event_origin: Arc<RwLock<Option<String>>>,
    /// The events with their write contexts; see `NodeService::emitted_event_tx`.
    emitted_tx: broadcast::Sender<EmittedEvent>,
}

impl Drop for BatchEmitGuard {
    fn drop(&mut self) {
        let batch = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .close(self.token);
        if let Some(batch) = batch {
            let mut held: Vec<HeldEvent> = batch.events.into_values().collect();
            // Latest write last, so a subscriber that applies each event's
            // node snapshot in turn ends on the newest one, and one
            // transaction's events in the order it produced them.
            held.sort_by_key(|held| held.order);
            flush_events(
                held.into_iter().map(|held| held.event),
                &self.tx,
                &self.filtered_tx,
                &self.excluded_event_origin,
                &self.emitted_tx,
            );
        }
    }
}

/// The node a batch keys `envelope` under, or `None` for a relationship
/// event, which a batch never holds (see [`BatchState::route`]).
fn envelope_node_id(envelope: &crate::db::events::EventEnvelope) -> Option<String> {
    match &envelope.event {
        DomainEvent::NodeCreated { node_id, .. } => Some(node_id.clone()),
        DomainEvent::NodeUpdated { node_id, .. } => Some(node_id.clone()),
        DomainEvent::NodeDeleted { id, .. } => Some(id.clone()),
        _ => None,
    }
}

/// Merge two events for one node, `earlier` then `later`, into the single
/// event a batch flushes for it, without dropping what a subscriber keys on:
///
/// - A create followed by updates stays a `NodeCreated`, so a subscriber
///   still sees the node as new (ADR-060 §7 re-checks `node_created`
///   invariants on it). It takes the later event's type, and subscribers
///   read the node's current state by fetching it, as for any create.
/// - Two updates become one carrying the later committed node and every key
///   either changed: each key's first `old_value` and last `new_value`, with
///   a key whose value ended where it started left out. The play write id is
///   the exception: the merged update changed it only if the later one did,
///   since `chain_depth_of_write` reads it as "the write that produced this
///   node was a play write", and a user edit after a play write was not.
/// - Anything else — a delete, or a create after a delete — is the later
///   event alone, since it states what the node now is.
///
/// Both events come from one writer (see [`BatchKey`]); the metadata is the
/// later event's.
fn coalesce_envelopes(
    earlier: crate::db::events::EventEnvelope,
    later: crate::db::events::EventEnvelope,
) -> crate::db::events::EventEnvelope {
    let event = match (earlier.event, later.event) {
        (DomainEvent::NodeCreated { node_id, .. }, DomainEvent::NodeUpdated { node_type, .. }) => {
            DomainEvent::NodeCreated { node_id, node_type }
        }
        (
            DomainEvent::NodeUpdated {
                changed_properties: earlier_changes,
                ..
            },
            DomainEvent::NodeUpdated {
                node_id,
                node_type,
                node,
                changed_properties: later_changes,
            },
        ) => DomainEvent::NodeUpdated {
            node_id,
            node_type,
            node,
            changed_properties: merge_property_changes(earlier_changes, later_changes),
        },
        (_, later_event) => later_event,
    };
    crate::db::events::EventEnvelope {
        event,
        metadata: later.metadata,
    }
}

/// The net change of two consecutive diffs, in first-changed order: each
/// key's first `old_value` and last `new_value`, dropping a key whose value
/// ended where it started. The play write id counts only if `later`
/// changed it (see [`coalesce_envelopes`]).
fn merge_property_changes(
    earlier: Vec<crate::db::events::PropertyChange>,
    later: Vec<crate::db::events::PropertyChange>,
) -> Vec<crate::db::events::PropertyChange> {
    use crate::db::events::PLAYBOOK_WRITE_ID_PROPERTY;
    let later_is_play_write = later
        .iter()
        .any(|change| change.key == PLAYBOOK_WRITE_ID_PROPERTY);
    let mut merged = earlier;
    if !later_is_play_write {
        merged.retain(|change| change.key != PLAYBOOK_WRITE_ID_PROPERTY);
    }
    for change in later {
        match merged.iter_mut().find(|held| held.key == change.key) {
            Some(held) => held.new_value = change.new_value,
            None => merged.push(change),
        }
    }
    merged.retain(|change| change.old_value != change.new_value);
    merged
}

/// Send every buffered event, in order: its envelope to the main channel
/// and, past the origin filter, to the origin-filtered one; the event with
/// its write context to the channel the playbook engine reads. Shared by
/// immediate emission, transaction commits and `BatchEmitGuard::drop`, so
/// the mirror/send logic exists in exactly one place.
fn flush_events(
    events: impl IntoIterator<Item = EmittedEvent>,
    tx: &broadcast::Sender<crate::db::events::EventEnvelope>,
    filtered_tx: &broadcast::Sender<crate::db::events::EventEnvelope>,
    excluded_origin: &RwLock<Option<String>>,
    emitted_tx: &broadcast::Sender<EmittedEvent>,
) {
    for event in events {
        if passes_origin_filter(excluded_origin, &event.envelope) {
            let _ = filtered_tx.send(event.envelope.clone());
        }
        // Copy the envelope for the engine's channel only while something
        // reads it: a service without a running engine pays nothing extra.
        if emitted_tx.receiver_count() > 0 {
            let _ = tx.send(event.envelope.clone());
            let _ = emitted_tx.send(event);
        } else {
            let _ = tx.send(event.envelope);
        }
    }
}

/// A `NodeService`-level unit of work in progress (ADR-069 §1b). Wraps the
/// store's own [`Tx`] plus this transaction's event buffer, and is the only
/// way an `_in_tx` `NodeService` method may reach either. It exposes
/// `store_tx()` for calling store `_in_tx` methods and `buffer_event` (via
/// [`NodeService::emit_event_in_tx`]) for this transaction's domain events
/// — it does not expose `self.store` or anything that could open a second
/// transaction, the same "unrepresentable by construction" discipline `Tx`
/// itself applies one layer down.
///
/// The event buffer is a `Vec`, not a coalescing map: in-transaction order
/// is semantically required (e.g. `move_node` must flush its
/// new-parent-edge event before its old-parent-removal event), and
/// relationship events buffer here too. It is published in order on commit
/// and discarded on rollback (ADR-069 §2).
pub(crate) struct NodeServiceTx<'t> {
    store_tx: &'t Tx<'t>,
    events: Mutex<Vec<EmittedEvent>>,
    deferred_embedding_refreshes: Mutex<Vec<DeferredEmbeddingRefresh>>,
    deferred_embedding_queue: Mutex<Vec<String>>,
    deferred_mention_links: Mutex<Vec<DeferredMentionLinks>>,
}

/// A node created inside a transaction whose content mentions other nodes:
/// its `mentions` edges are written by [`NodeService::with_transaction`] after
/// commit, as a node created through `create_node` is linked. See
/// [`NodeServiceTx::defer_mention_links`].
struct DeferredMentionLinks {
    node_id: String,
    content: String,
}

/// What a committed transaction left to do after commit.
struct DeferredWork {
    embedding_refreshes: Vec<DeferredEmbeddingRefresh>,
    embedding_queue: Vec<String>,
    mention_links: Vec<DeferredMentionLinks>,
}

/// A committed transaction's events, not yet published: in emission order,
/// with the sequence number reserved at commit (see [`BatchState::next_seq`]).
struct CommittedEvents {
    events: Vec<EmittedEvent>,
    seq: u64,
}

/// The embedding half of a rootness refresh made inside a transaction, run by
/// [`NodeService::with_transaction`] after commit. See
/// [`NodeService::refresh_for_rootness_in_tx`].
struct DeferredEmbeddingRefresh {
    node_id: String,
    is_root: bool,
    former_parent: Option<String>,
}

impl<'t> NodeServiceTx<'t> {
    /// Record a node created in this transaction whose content mentions other
    /// nodes: its `mentions` edges are linked after commit.
    pub(crate) fn defer_mention_links(&self, node_id: &str, content: &str) {
        if extract_mentions(content).is_empty() {
            return;
        }
        self.deferred_mention_links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(DeferredMentionLinks {
                node_id: node_id.to_string(),
                content: content.to_string(),
            });
    }

    /// The store-level transaction handle, for calling store `_in_tx`
    /// methods. Not exposed as `self.store.write()` or any store method that
    /// opens its own transaction — see the type's own doc comment.
    pub(crate) fn store_tx(&self) -> &Tx<'t> {
        self.store_tx
    }

    /// Buffer an event for publication if, and only if, this transaction
    /// commits.
    pub(crate) fn buffer_event(&self, event: EmittedEvent) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event);
    }

    /// Record a rootness change whose embedding refresh must wait for commit.
    pub(crate) fn defer_embedding_refresh(
        &self,
        node_id: &str,
        is_root: bool,
        former_parent: Option<&str>,
    ) {
        self.deferred_embedding_refreshes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(DeferredEmbeddingRefresh {
                node_id: node_id.to_string(),
                is_root,
                former_parent: former_parent.map(str::to_string),
            });
    }

    /// Record a node updated in this transaction whose embedded text changed:
    /// its embedding root is queued after commit, as a committed update's is.
    #[cfg(feature = "nlp")]
    pub(crate) fn defer_embedding_queue(&self, node_id: &str) {
        self.deferred_embedding_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(node_id.to_string());
    }
}

impl NodeService {
    /// Run `f` inside one `NodeService`-level transaction (ADR-069 §1b):
    /// opens one store-level transaction via `self.store.with_transaction`,
    /// hands `f` a [`NodeServiceTx`] that buffers the transaction's events,
    /// and on success publishes the buffered events in order — on failure
    /// discards them, since an event is a statement about committed state
    /// (ADR-069 §2) and nothing in the buffer committed.
    ///
    /// Methods composed inside `f` must be their `_in_tx` variants, taking
    /// `&NodeServiceTx`, and must emit through [`Self::emit_event_in_tx`].
    /// Calling a non-`_in_tx` method (which opens its own `with_transaction`)
    /// from inside `f` deadlocks, for the same reason calling a non-`_in_tx`
    /// store method from inside a store transaction does: the write guard is
    /// already held.
    ///
    /// The buffer belongs to this call's `NodeServiceTx`, so nothing emitted
    /// outside `f` — a concurrent non-transactional write notifying after it
    /// released the write guard, say — can land in it. On commit the events
    /// are published as [`Self::emit_event`] would publish them, except that
    /// a node-keyed event joining an open batch carries the sequence number
    /// reserved while the write guard was still held, so a batch keeps the
    /// later commit's event for a node even when two transactions publish
    /// in the opposite order to their commits.
    pub(crate) async fn with_transaction<T, F>(&self, f: F) -> Result<T, NodeServiceError>
    where
        F: for<'t> FnOnce(
                &'t NodeServiceTx<'t>,
            )
                -> Pin<Box<dyn Future<Output = Result<T, NodeServiceError>> + Send + 't>>
            + Send
            + 'static,
        T: Send,
    {
        let (value, committed, deferred) = self.run_transaction(f).await?;
        self.publish_committed(committed);
        for links in deferred.mention_links {
            self.sync_created_mentions(&links.node_id, &links.content)
                .await;
        }
        for refresh in deferred.embedding_refreshes {
            self.refresh_embedding_for_rootness(
                &refresh.node_id,
                refresh.is_root,
                refresh.former_parent.as_deref(),
            )
            .await;
        }
        #[cfg(feature = "nlp")]
        for node_id in deferred.embedding_queue {
            self.queue_root_for_embedding(&node_id).await;
        }
        #[cfg(not(feature = "nlp"))]
        drop(deferred.embedding_queue);
        Ok(value)
    }

    /// The transaction half of [`Self::with_transaction`]: runs and commits
    /// `f`, returning its value, its events (unpublished) and its deferred
    /// embedding refreshes (not yet run).
    async fn run_transaction<T, F>(
        &self,
        f: F,
    ) -> Result<(T, CommittedEvents, DeferredWork), NodeServiceError>
    where
        F: for<'t> FnOnce(
                &'t NodeServiceTx<'t>,
            )
                -> Pin<Box<dyn Future<Output = Result<T, NodeServiceError>> + Send + 't>>
            + Send
            + 'static,
        T: Send,
    {
        let batch_state = Arc::clone(&self.batch_state);
        let write_author = self.write_author.clone();
        let database = self.store.path().to_path_buf();
        self.store
            .with_transaction(move |store_tx| {
                Box::pin(async move {
                    let ns_tx = NodeServiceTx {
                        store_tx,
                        events: Mutex::new(Vec::new()),
                        deferred_embedding_refreshes: Mutex::new(Vec::new()),
                        deferred_embedding_queue: Mutex::new(Vec::new()),
                        deferred_mention_links: Mutex::new(Vec::new()),
                    };
                    let value = IN_TRANSACTION
                        .scope((), f(&ns_tx))
                        .await
                        .map_err(|e| anyhow::anyhow!(NodeServiceTxError(e)))?;
                    let events = ns_tx.events.into_inner().unwrap_or_else(|e| e.into_inner());
                    // In the transaction that made the writes, so a node is
                    // never committed without the author its write had.
                    if let Some(hook) = &write_author {
                        let (created, modified) = authored_writes(&events);
                        if !created.is_empty() || !modified.is_empty() {
                            if let Some(author) = hook.author(&database) {
                                crate::db::SqliteStore::record_authors_in_tx(
                                    store_tx, &author, &created, &modified,
                                )
                                .await?;
                            }
                        }
                    }
                    // Reserved here, while the write guard that serializes
                    // commits is held, so sequence order is commit order.
                    let seq = batch_state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .next_seq();
                    let committed = CommittedEvents { events, seq };
                    let deferred = DeferredWork {
                        embedding_refreshes: ns_tx
                            .deferred_embedding_refreshes
                            .into_inner()
                            .unwrap_or_else(|e| e.into_inner()),
                        embedding_queue: ns_tx
                            .deferred_embedding_queue
                            .into_inner()
                            .unwrap_or_else(|e| e.into_inner()),
                        mention_links: ns_tx
                            .deferred_mention_links
                            .into_inner()
                            .unwrap_or_else(|e| e.into_inner()),
                    };
                    Ok((value, committed, deferred))
                })
            })
            .await
            .map_err(|e| match e.downcast::<NodeServiceTxError>() {
                Ok(NodeServiceTxError(service_err)) => service_err,
                // Not a re-wrapped closure error — the transaction machinery
                // itself failed (begin/commit/rollback). This is exactly
                // `TransactionFailed`'s reserved scope (ADR-069 §2a): the
                // failure originates from the seam, not from business logic.
                Err(e) => NodeServiceError::transaction_failed(e.to_string()),
            })
    }

    /// Publish a committed transaction's events: node-keyed ones into an
    /// open batch at the transaction's sequence number and their place in
    /// the transaction (see [`BatchState::offer`]), everything else
    /// broadcast now, in order.
    fn publish_committed(&self, committed: CommittedEvents) {
        let emitter = Emitter::current();
        let mut state = self.batch_state.lock().unwrap_or_else(|e| e.into_inner());
        let broadcast: Vec<_> = committed
            .events
            .into_iter()
            .enumerate()
            .filter_map(|(index, event)| match envelope_node_id(&event.envelope) {
                Some(id) => {
                    let order = EventOrder {
                        seq: committed.seq,
                        index,
                    };
                    state.offer(emitter, id, order, event)
                }
                None => Some(event),
            })
            .collect();
        drop(state);
        flush_events(
            broadcast,
            &self.event_tx,
            &self.origin_filtered_event_tx,
            &self.excluded_event_origin,
            &self.emitted_event_tx,
        );
    }
}

/// The nodes a transaction's events say it created and updated, each once and
/// in the order first written, leaving out the writes made with
/// `WriteContext::skip_author_links`. A node created and then updated in the
/// one transaction is only in the first list.
fn authored_writes(events: &[EmittedEvent]) -> (Vec<String>, Vec<String>) {
    let mut created: Vec<String> = Vec::new();
    let mut modified: Vec<String> = Vec::new();
    let mut created_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut modified_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for event in events.iter().filter(|e| !e.write_context.skip_author_links) {
        match &event.envelope.event {
            DomainEvent::NodeCreated { node_id, .. } if created_ids.insert(node_id) => {
                created.push(node_id.clone());
            }
            DomainEvent::NodeUpdated { node_id, .. } if modified_ids.insert(node_id) => {
                modified.push(node_id.clone());
            }
            _ => {}
        }
    }
    // A node created in the transaction counts only as created, whichever
    // side of the create its updates fall.
    modified.retain(|id| !created_ids.contains(id.as_str()));
    (created, modified)
}

#[cfg(test)]
mod authored_writes_tests {
    use super::{authored_writes, DomainEvent, EmittedEvent};
    use crate::db::events::{EventEnvelope, EventMetadata, WriteContext};
    use crate::models::Node;

    fn event(event: DomainEvent, skip_author_links: bool) -> EmittedEvent {
        EmittedEvent {
            envelope: EventEnvelope {
                event,
                metadata: EventMetadata {
                    source_client_id: None,
                    playbook_context: None,
                },
            },
            write_context: WriteContext {
                skip_author_links,
                ..Default::default()
            },
        }
    }

    fn created(id: &str) -> EmittedEvent {
        event(
            DomainEvent::NodeCreated {
                node_id: id.into(),
                node_type: "text".into(),
            },
            false,
        )
    }

    fn updated(id: &str) -> EmittedEvent {
        event(
            DomainEvent::NodeUpdated {
                node_id: id.into(),
                node_type: "text".into(),
                node: Node::new("text".into(), String::new(), serde_json::json!({})),
                changed_properties: Vec::new(),
            },
            false,
        )
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    /// A node created in the transaction is only created, whichever side of
    /// the create its updates fall.
    #[test]
    fn a_node_created_in_the_transaction_is_only_created() {
        assert_eq!(
            authored_writes(&[created("a"), updated("a")]),
            (ids(&["a"]), ids(&[]))
        );
        assert_eq!(
            authored_writes(&[updated("a"), created("a")]),
            (ids(&["a"]), ids(&[]))
        );
    }

    /// An updated node is listed once, in the order first updated.
    #[test]
    fn an_updated_node_is_listed_once() {
        assert_eq!(
            authored_writes(&[updated("a"), updated("b"), updated("a")]),
            (ids(&[]), ids(&["a", "b"]))
        );
    }

    /// A write made with `skip_author_links` is not counted, so an update
    /// after a skipped create is an ordinary update.
    #[test]
    fn a_skipped_write_is_not_counted() {
        let mut skipped_create = created("a");
        skipped_create.write_context.skip_author_links = true;
        assert_eq!(
            authored_writes(&[skipped_create, updated("a")]),
            (ids(&[]), ids(&["a"]))
        );
    }
}

/// Wraps a `NodeServiceError` so it can round-trip through
/// `SqliteStore::with_transaction`'s `anyhow::Result`, then be told apart
/// from a genuine transaction-machinery failure on the way back out. See
/// `NodeService::with_transaction`.
#[derive(Debug)]
struct NodeServiceTxError(NodeServiceError);

impl std::fmt::Display for NodeServiceTxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for NodeServiceTxError {}

/// Whether a property key is bookkeeping: a `_`-prefixed key is written by
/// NodeSpace's own code and is accepted in any bucket without a declaration.
pub(crate) fn is_bookkeeping_key(key: &str) -> bool {
    key.starts_with('_')
}

/// Check if a string matches date node format: YYYY-MM-DD
///
/// Valid examples: "2025-10-13", "2024-01-01"
/// Invalid examples: "abcd-ef-gh", "2025-10-1", "25-10-13", "2025-13-45" (invalid date)
///
/// This function validates both format AND semantic validity:
/// - Format: YYYY-MM-DD pattern (10 chars, correct positions for digits/dashes)
/// - Semantics: Must be a valid calendar date (no month 13, no day 45, etc.)
pub(crate) fn is_date_node_id(id: &str) -> bool {
    // Must be exactly 10 characters: YYYY-MM-DD
    if id.len() != 10 {
        return false;
    }

    // Check format: 4 digits, dash, 2 digits, dash, 2 digits
    let bytes = id.as_bytes();
    let format_valid = bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
        && bytes[3].is_ascii_digit()
        && bytes[4] == b'-'
        && bytes[5].is_ascii_digit()
        && bytes[6].is_ascii_digit()
        && bytes[7] == b'-'
        && bytes[8].is_ascii_digit()
        && bytes[9].is_ascii_digit();

    if !format_valid {
        return false;
    }

    // Semantic validation: Verify it's a valid calendar date
    // This prevents accepting strings like "2025-13-45" (invalid month/day)
    chrono::NaiveDate::parse_from_str(id, "%Y-%m-%d").is_ok()
}

// Regex pattern for UUID validation (lowercase hex with standard UUID format)
const UUID_PATTERN: &str = r"^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$";

// Regex pattern for date validation (YYYY-MM-DD format)
const DATE_PATTERN: &str = r"^\d{4}-\d{2}-\d{2}$";

// Regex pattern for markdown-style nodespace links
// Matches: [@text](nodespace://uuid) or [text](nodespace://node/uuid?params)
// Capture group 1: the node ID (without "node/" prefix or query params)
const MARKDOWN_MENTION_PATTERN: &str =
    r"\[[^\]]+\]\(nodespace://(?:node/)?([^\s)?]+)(?:\?[^)]*)?\)";

// Regex pattern for plain nodespace URIs
// Matches: nodespace://uuid or nodespace://node/uuid
// Capture group 1: the node ID (without "node/" prefix)
const PLAIN_MENTION_PATTERN: &str = r"nodespace://(?:node/)?([^\s)?]+)";

// Regex pattern for `[[node-id]]` wikilink references — an ergonomic shorthand for
// referencing a node by its id (as opposed to the full `[text](nodespace://id)`
// markdown form). Matches: [[uuid]] or [[node/uuid]]. Capture group 1: the node ID
// (without the "node/" prefix). The id class excludes `]` and whitespace, so a
// bracketed phrase like `[[some title]]` never matches; the captured token is then
// validated by `is_valid_node_id`, so only real UUID/date ids become mentions.
const WIKILINK_MENTION_PATTERN: &str = r"\[\[(?:node/)?([^\]\s]+)\]\]";

/// Validate if a node ID is valid (UUID or date format)
///
/// Valid formats:
/// - UUID: 36-character hex string with dashes (e.g., "abc123-...")
/// - Date: YYYY-MM-DD format (e.g., "2025-10-24")
///
/// # Examples
///
/// ```
/// # use nodespace_core::services::node_service::is_valid_node_id;
/// assert!(is_valid_node_id("550e8400-e29b-41d4-a716-446655440000")); // UUID
/// assert!(is_valid_node_id("2025-10-24")); // Date
/// assert!(!is_valid_node_id("invalid")); // Invalid
/// ```
pub fn is_valid_node_id(node_id: &str) -> bool {
    // Check if it's a UUID (36 characters, hex with dashes)
    static UUID_REGEX: OnceLock<Regex> = OnceLock::new();
    let uuid_regex = UUID_REGEX.get_or_init(|| Regex::new(UUID_PATTERN).unwrap());

    if uuid_regex.is_match(node_id) {
        return true;
    }

    // Check if it's a valid date format (YYYY-MM-DD)
    static DATE_REGEX: OnceLock<Regex> = OnceLock::new();
    let date_regex = DATE_REGEX.get_or_init(|| Regex::new(DATE_PATTERN).unwrap());

    if date_regex.is_match(node_id) {
        // Validate it's an actual valid date using chrono
        if let Ok(date) = chrono::NaiveDate::parse_from_str(node_id, "%Y-%m-%d") {
            // Verify roundtrip: parsing and formatting back should give same string
            return date.format("%Y-%m-%d").to_string() == node_id;
        }
    }

    false
}

/// Derive a stable schema node ID from the schema's display name.
///
/// Schema nodes use their normalized name as ID (e.g. "Invoice" → "invoice",
/// "Customer Profile" → "customer-profile") so they can be referenced
/// predictably by type name rather than an opaque UUID. A type id is
/// kebab-case: lowercase words joined by `-`.
pub fn normalize_schema_id(name: &str) -> String {
    name.to_lowercase()
        .replace([' ', '_'], "-")
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-')
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

#[cfg(test)]
mod normalize_schema_id_tests {
    use super::*;

    #[test]
    fn test_normalize_schema_id_basic() {
        assert_eq!(normalize_schema_id("Invoice"), "invoice");
        assert_eq!(normalize_schema_id("Customer Profile"), "customer-profile");
        assert_eq!(normalize_schema_id("code_block"), "code-block");
        assert_eq!(normalize_schema_id("My Widget"), "my-widget");
    }

    #[test]
    fn test_normalize_schema_id_edge_cases() {
        assert_eq!(normalize_schema_id("  spaces  "), "spaces");
        assert_eq!(normalize_schema_id("already-kebab"), "already-kebab");
        assert_eq!(normalize_schema_id("already_kebab"), "already-kebab");
        assert_eq!(normalize_schema_id("UPPER CASE"), "upper-case");
        assert_eq!(normalize_schema_id("--a__b  c--"), "a-b-c");
        assert_eq!(normalize_schema_id("!!!"), "");
        assert_eq!(normalize_schema_id(""), "");
    }
}

/// Extract nodespace:// mentions from content
///
/// Supports markdown links, plain URIs, and `[[node-id]]` wikilinks:
/// - Markdown: [@text](nodespace://node-id) or [text](nodespace://node-id)
/// - Plain: nodespace://node-id
/// - Wikilink: [[node-id]] (shorthand reference by id)
///
/// Accepts both UUID and date format node IDs:
/// - UUID: abc123-def456-... (36 chars)
/// - Date: 2025-10-24 (YYYY-MM-DD format)
///
/// Returns array of unique mentioned node IDs (duplicates removed).
///
/// # Performance
///
/// - **Time Complexity:** O(n × m) where n = content length, m = number of markdown links
/// - **Space Complexity:** O(k) where k = unique mentions found
/// - **Typical Performance:** ~1-5µs for content <1000 chars with <10 mentions
///
/// # Examples
///
/// ```
/// # use nodespace_core::services::node_service::extract_mentions;
/// let content = "See [@Node](nodespace://550e8400-e29b-41d4-a716-446655440000) and nodespace://2025-10-24";
/// let mentions = extract_mentions(content);
/// assert_eq!(mentions.len(), 2);
/// ```
pub fn extract_mentions(content: &str) -> Vec<String> {
    let mut mentions = HashSet::new();

    // Match markdown format using the defined pattern
    static MARKDOWN_REGEX: OnceLock<Regex> = OnceLock::new();
    let markdown_regex =
        MARKDOWN_REGEX.get_or_init(|| Regex::new(MARKDOWN_MENTION_PATTERN).unwrap());

    for cap in markdown_regex.captures_iter(content) {
        if let Some(node_id) = cap.get(1) {
            let node_id_str = node_id.as_str();
            if is_valid_node_id(node_id_str) {
                mentions.insert(node_id_str.to_string());
            }
        }
    }

    // Match plain format using the defined pattern
    // We need to avoid matching nodespace:// URIs that are already inside markdown links
    static PLAIN_REGEX: OnceLock<Regex> = OnceLock::new();
    let plain_regex = PLAIN_REGEX.get_or_init(|| Regex::new(PLAIN_MENTION_PATTERN).unwrap());

    // Collect all positions where markdown links occur to exclude them
    let mut markdown_ranges = Vec::new();
    for mat in markdown_regex.find_iter(content) {
        markdown_ranges.push((mat.start(), mat.end()));
    }

    // Find plain format matches that don't overlap with markdown matches
    for cap in plain_regex.captures_iter(content) {
        if let Some(node_id) = cap.get(1) {
            let node_id_str = node_id.as_str();

            // Check if this match is inside a markdown link
            let match_pos = cap.get(0).unwrap().start();
            let is_in_markdown = markdown_ranges
                .iter()
                .any(|(start, end)| match_pos >= *start && match_pos < *end);

            if !is_in_markdown && is_valid_node_id(node_id_str) {
                mentions.insert(node_id_str.to_string());
            }
        }
    }

    // Match `[[node-id]]` wikilink references. These never overlap the markdown or
    // plain forms (neither contains `[[`), so no range-exclusion is needed — the
    // captured id is validated the same way, so only real ids become mentions.
    static WIKILINK_REGEX: OnceLock<Regex> = OnceLock::new();
    let wikilink_regex =
        WIKILINK_REGEX.get_or_init(|| Regex::new(WIKILINK_MENTION_PATTERN).unwrap());

    for cap in wikilink_regex.captures_iter(content) {
        if let Some(node_id) = cap.get(1) {
            let node_id_str = node_id.as_str();
            if is_valid_node_id(node_id_str) {
                mentions.insert(node_id_str.to_string());
            }
        }
    }

    mentions.into_iter().collect()
}

/// Core service for node CRUD and hierarchy operations
///
/// # Examples
///
/// ```no_run
/// use nodespace_core::services::NodeService;
/// use nodespace_core::db::SqliteStore;
/// use nodespace_core::models::Node;
/// use std::path::PathBuf;
/// use std::sync::Arc;
/// use serde_json::json;
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     let mut db = Arc::new(SqliteStore::new(PathBuf::from("./data/test.db")).await?);
///     let service = NodeService::new(&mut db).await?;
///
///     let node = Node::new(
///         "text".to_string(),
///         "Hello World".to_string(),
///         json!({}),
///     );
///
///     let id = service.create_node(node).await?;
///     println!("Created node: {}", id);
///     Ok(())
/// }
/// ```
pub struct NodeService {
    /// SQLite store for all persistence operations
    pub(crate) store: Arc<SqliteStore>,

    /// Behavior registry for validation
    pub(crate) behaviors: Arc<NodeBehaviorRegistry>,

    /// The fields other builds added to core relationships, validated on
    /// every edge write (ADR-082 §2.2). Empty unless one registered some.
    pub(crate) edge_fields: Arc<crate::extensions::EdgeFieldRegistry>,

    /// Who this database's writes are by (see
    /// [`crate::extensions::WriteAuthor`]). `None` unless another build set
    /// one; with `None`, no write records an author.
    pub(crate) write_author: Option<Arc<dyn crate::extensions::WriteAuthor>>,

    /// Who the person using this database is (see
    /// [`crate::extensions::CurrentPerson`]). `None` unless another build set
    /// one; with `None`, the current person is the local person.
    current_person: Option<Arc<dyn crate::extensions::CurrentPerson>>,

    /// Which comments the person using this database may change (see
    /// [`crate::extensions::CommentEditors`]). `None` unless another build
    /// set one; with `None`, every comment may be changed.
    pub(crate) comment_editors: Option<Arc<dyn crate::extensions::CommentEditors>>,

    /// Broadcast channel for domain events (buffers
    /// `DOMAIN_EVENT_CHANNEL_CAPACITY` events)
    /// Changed from DomainEvent to EventEnvelope
    pub(crate) event_tx: broadcast::Sender<crate::db::events::EventEnvelope>,

    /// Origin-filtered mirror of `event_tx`.
    ///
    /// Carries the same domain events as `event_tx` except those whose
    /// `source_client_id` matches `excluded_event_origin`. A consumer whose
    /// buffer one origin's bulk writes must not flood (e.g. a bulk re-apply
    /// that tags every event with a single client id) subscribes here via
    /// `subscribe_to_events_excluding_origin()`, so that origin's burst never
    /// occupies its buffer. All other subscribers keep using `event_tx` and see
    /// every event.
    pub(crate) origin_filtered_event_tx: broadcast::Sender<crate::db::events::EventEnvelope>,

    /// Every event of `event_tx`, with the write context of the write that
    /// emitted it ([`EmittedEvent`]), for the playbook engine
    /// (`subscribe_to_emitted_events`). Crate-private: the write context is
    /// how core treats a write, not something a subscriber acts on.
    pub(crate) emitted_event_tx: broadcast::Sender<EmittedEvent>,

    /// Source client id withheld from `origin_filtered_event_tx`.
    ///
    /// Set through `set_excluded_event_origin`; core assumes no particular
    /// value. While `None`, `origin_filtered_event_tx` mirrors `event_tx`
    /// exactly. Held behind `RwLock` so the id can be set after the store
    /// notifier closure (which reads it on every event) has been constructed.
    pub(crate) excluded_event_origin: Arc<RwLock<Option<String>>>,

    /// Shared batch state for coalescing events during bulk operations.
    ///
    /// While a `BatchEmitGuard` is open, the store notifier and `emit_event`
    /// accumulate node events in its batch instead of broadcasting immediately.
    /// `begin_batch_emit()` opens a batch and returns the guard that flushes it
    /// on drop.
    pub(crate) batch_state: Arc<Mutex<BatchState>>,

    /// Optional client identifier for event source tracking
    ///
    /// When set, all emitted events will include this client_id as source_client_id
    /// in the EventEnvelope metadata.
    ///
    /// Use `with_client()` to create a new NodeService instance with client_id set.
    pub(crate) client_id: Option<String>,

    /// How the rules that run on every write treat this instance's writes;
    /// carried onto every event they emit. The default for an ordinary
    /// write. Set only in-process, through `with_write_context()`.
    pub(crate) write_context: crate::db::events::WriteContext,

    /// Optional playbook execution context for cycle detection
    ///
    /// When set, emitted events carry this context in EventEnvelope metadata.
    /// Use `scoped_for_playbook()` to create a scoped instance.
    pub(crate) execution_context: Option<crate::db::events::PlaybookExecutionContext>,

    /// Optional waker to trigger embedding processor
    ///
    /// When set, `queue_root_for_embedding()` will wake the processor after
    /// creating stale markers. This enables event-driven embedding processing
    /// without polling.
    ///
    /// Shared via `Arc` so it can be populated after `NodeService` is wrapped
    /// in `Arc` (e.g. when the embedding model loads in the background).
    #[cfg(feature = "nlp")]
    pub(crate) embedding_waker:
        std::sync::Arc<std::sync::OnceLock<crate::services::EmbeddingWaker>>,

    /// Pre-delete subtree access gate (ADR-041). Defaults to [`access_gate::AlwaysAllowGate`],
    /// which keeps the unconditional cascade. A host injects its own gate via
    /// `set_subtree_access_gate` after construction (ADR-082). It is held behind a `OnceLock`
    /// so the gate can be set once it is ready.
    pub(crate) subtree_access_gate:
        Arc<std::sync::OnceLock<Arc<dyn access_gate::SubtreeAccessGate>>>,

    /// Read-only handle onto the play engine's live trigger index (ADR-060
    /// §1), for looking up `RuleClass::Invariant` rules synchronously and
    /// lock-free (no `.await` held across the read lock) from inside the
    /// node-creation write path. `None` until the host wires it via
    /// `set_playbook_lifecycle` — the play engine is constructed from an
    /// already-built `NodeService` (see `PlaybookEngine::new`), so this
    /// cannot be supplied at `NodeService::new` time; it is injected once,
    /// immediately after, the same way `subtree_access_gate` is. While
    /// unset, `create_node`/`create_node_in_tx` runs no invariant dispatch —
    /// exactly today's behavior — so a host that never wires this (tests,
    /// tools that construct a bare `NodeService`) is unaffected.
    pub(crate) playbook_lifecycle:
        Arc<std::sync::OnceLock<Arc<RwLock<crate::playbook::lifecycle::PlaybookLifecycleManager>>>>,

    /// Read-only handle onto the play engine's `ancestry_dirty` flag
    /// (ADR-078) — set when a refresh of `playbook_lifecycle`'s
    /// `ancestor_cache` failed and the cache is therefore of unknown
    /// staleness. Injected once, the same way and at the same time as
    /// `playbook_lifecycle` (see that field's doc comment for why this can't
    /// be supplied at `NodeService::new` time) via
    /// `set_playbook_ancestry_dirty`.
    ///
    /// Exists so an out-of-band consumer that only ever receives a
    /// `&Arc<NodeService>` — `get_workflow_state`'s graph-event candidate
    /// path in particular, which reads `ancestor_cache` via
    /// `PlaybookLifecycleManager::lookup_rules` rather than resolving `extends`
    /// live — can report that staleness instead of silently reading a
    /// possibly-stale cache with no signal either way. `None` while unset
    /// (a bare `NodeService` built in a unit test, or before assembly wires
    /// it) means no signal is available, not that the cache is known fresh.
    pub(crate) playbook_ancestry_dirty:
        Arc<std::sync::OnceLock<Arc<std::sync::atomic::AtomicBool>>>,

    /// Test-only fault injector for post-commit write verification.
    ///
    /// A write path that confirms its own result by reading the committed row
    /// back (see `handle_create_schema`) is, by construction, indistinguishable
    /// from one that echoes its request — *as long as the write keeps
    /// succeeding*. The whole point of the read-back is the case where it does
    /// not, and that case cannot be reached through the public API: the store
    /// is sealed, so there is no way to make a committed row vanish. Without a
    /// seam, the verification is untestable and silently rots.
    ///
    /// While unset — always, outside tests — every verification read behaves
    /// normally, so this is inert in production. A test sets it via
    /// [`Self::set_write_verification_fault`] to make the next verification
    /// read report the row as absent, which is exactly the observable shape of
    /// "the write reported success but nothing landed".
    pub(crate) write_verification_fault: Arc<RwLock<Option<WriteVerificationFault>>>,
}

/// How a test makes a post-commit verification read fail. See
/// [`NodeService::set_write_verification_fault`].
///
/// `non_exhaustive` so adding a second fault shape later is not a breaking
/// change to this crate's public surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriteVerificationFault {
    /// The verification read reports the row as absent, as though the write
    /// had silently not landed — and so does every other read, so a caller
    /// that double-checks the raw row agrees it is gone. This is the reported
    /// bug's shape: success claimed for a schema that is not there.
    ReportMissing,
    /// The schema read reports the row as absent while the raw row is still
    /// there — the shape of a stored node that cannot be read as a schema,
    /// which the store reports as `Ok(None)`. Distinct from
    /// [`Self::ReportMissing`] because the honest diagnosis differs: the write
    /// did land, so telling the caller it did not would send it into a retry
    /// that collides with the existing row.
    ReportUnparseable,
}

impl Clone for NodeService {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            behaviors: self.behaviors.clone(),
            edge_fields: self.edge_fields.clone(),
            write_author: self.write_author.clone(),
            current_person: self.current_person.clone(),
            comment_editors: self.comment_editors.clone(),
            event_tx: self.event_tx.clone(),
            origin_filtered_event_tx: self.origin_filtered_event_tx.clone(),
            emitted_event_tx: self.emitted_event_tx.clone(),
            excluded_event_origin: self.excluded_event_origin.clone(),
            batch_state: self.batch_state.clone(),
            client_id: self.client_id.clone(),
            write_context: self.write_context,
            execution_context: self.execution_context.clone(),
            // Share the same OnceLock so any clone can observe the waker once set.
            #[cfg(feature = "nlp")]
            embedding_waker: self.embedding_waker.clone(),
            subtree_access_gate: self.subtree_access_gate.clone(),
            playbook_lifecycle: self.playbook_lifecycle.clone(),
            playbook_ancestry_dirty: self.playbook_ancestry_dirty.clone(),
            // Shared, so a fault armed on one handle is observed by the clone
            // the write path actually runs against.
            write_verification_fault: self.write_verification_fault.clone(),
        }
    }
}

impl NodeService {
    /// Create a new NodeService
    ///
    /// Initializes the service with SqliteStore and the behaviour registry of
    /// core's types. [`Self::new_with_extensions`] adds another build's.
    ///
    /// # Arguments
    ///
    /// * `store` - Mutable reference to Arc<SqliteStore> (allows installing the store notifier)
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use nodespace_core::services::NodeService;
    /// # use nodespace_core::db::SqliteStore;
    /// # use std::sync::Arc;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut store = Arc::new(SqliteStore::new("./data/nodespace.db".into()).await?);
    /// let service = NodeService::new(&mut store).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Takes `&mut Arc<SqliteStore>` so it can install the store notifier via
    /// `Arc::get_mut()`, which requires being the store's only owner.
    pub async fn new(store: &mut Arc<SqliteStore>) -> Result<Self, NodeServiceError> {
        Self::new_with_extensions(store, &crate::extensions::DataExtensions::none()).await
    }

    /// [`Self::new`] for a database another build adds to (ADR-082 §2): the
    /// node service validates with core's behaviours and the behaviours
    /// `extensions` adds for its subtypes of core types, and validates the
    /// fields it adds to core relationships on every edge write.
    ///
    /// # Errors
    ///
    /// An initialization error when `extensions` is refused (see
    /// [`crate::extensions::DataExtensions::check`]), before anything is
    /// written, and every error [`Self::new`] returns.
    pub async fn new_with_extensions(
        store: &mut Arc<SqliteStore>,
        extensions: &crate::extensions::DataExtensions,
    ) -> Result<Self, NodeServiceError> {
        let behaviors = extensions
            .behavior_registry()
            .map_err(|e| NodeServiceError::initialization_error(e.to_string()))?;
        let edge_fields = extensions
            .edge_field_registry()
            .map_err(|e| NodeServiceError::initialization_error(e.to_string()))?;

        // Initialize broadcast channel for domain events (EventEnvelope)
        let (event_tx, _) = broadcast::channel(DOMAIN_EVENT_CHANNEL_CAPACITY);

        // Origin-filtered mirror of event_tx (same capacity). Mirrors every event
        // except those tagged with excluded_event_origin (unset until configured
        // via `set_excluded_event_origin`, so it mirrors event_tx exactly by
        // default).
        let (origin_filtered_event_tx, _) = broadcast::channel(DOMAIN_EVENT_CHANNEL_CAPACITY);
        let excluded_event_origin: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));
        // The same events with their write contexts, for the playbook engine.
        let (emitted_event_tx, _) = broadcast::channel(DOMAIN_EVENT_CHANNEL_CAPACITY);

        // Shared batch state — no batch open by default; see `begin_batch_emit`.
        let batch_state: Arc<Mutex<BatchState>> = Arc::default();

        // The database's name in the remote-tool approval records: a write
        // the store reports ends the approval of the node (see
        // `crate::tool_approvals`), on the write path, not through the bus.
        let approval_scope = store.approval_scope();

        // Register store-level notifier for automatic domain event emission
        // This callback converts StoreChange notifications to EventEnvelopes.
        // Set here, while this is the store's only owner (`Arc::get_mut`
        // below). Core schema seeding writes in one transaction and emits no
        // events; nothing can subscribe before this returns anyway.
        //
        // Events now send only node_id (not full payload) for efficiency.
        // Events wrapped in EventEnvelope with metadata.
        // Batch mode coalesces events per node during bulk operations.
        {
            let tx = event_tx.clone();
            let filtered_tx = origin_filtered_event_tx.clone();
            let emitted_tx = emitted_event_tx.clone();
            let excluded_origin_ref = Arc::clone(&excluded_event_origin);
            let batch_state_ref = Arc::clone(&batch_state);
            let notifier = Arc::new(move |change: StoreChange| {
                use crate::db::events::{EventEnvelope, EventMetadata};

                // A write reported here is never an approval's own (that one
                // goes through the node service's transaction and its emitted
                // event), and what this reads back after the write may not be
                // what it wrote: it ends a recorded approval, whatever it is.
                // A schema's write can reach any tool: it ends them all. (The
                // store's updates end it already as they write, before the
                // read-back this reports.)
                crate::tool_approvals::written(
                    &approval_scope,
                    &change.node.id,
                    &change.node.node_type,
                );

                // Compute changed properties for updates
                let changed_properties = if change.operation == StoreOperation::Updated {
                    if let Some(ref prev) = change.previous_node {
                        compute_property_changes(&prev.properties, &change.node.properties)
                    } else {
                        vec![]
                    }
                } else {
                    vec![]
                };

                // Map store operation to domain event (ID-only, no payload conversion)
                let event = match change.operation {
                    StoreOperation::Created => DomainEvent::NodeCreated {
                        node_id: change.node.id.clone(),
                        node_type: change.node.node_type.clone(),
                    },
                    StoreOperation::Updated => DomainEvent::NodeUpdated {
                        node_id: change.node.id.clone(),
                        node_type: change.node.node_type.clone(),
                        node: change.node.clone(),
                        changed_properties,
                    },
                    StoreOperation::Deleted => DomainEvent::NodeDeleted {
                        id: change.node.id.clone(),
                        node_type: change.node.node_type.clone(),
                    },
                };

                // Wrap in EventEnvelope with metadata, beside the writer's
                // write context
                let event = EmittedEvent {
                    envelope: EventEnvelope {
                        event,
                        metadata: EventMetadata {
                            source_client_id: change.source,
                            playbook_context: change.playbook_context,
                        },
                    },
                    write_context: change.write_context,
                };

                // Only non-transactional store writes notify — every `_in_tx`
                // store method deliberately skips `notify` (see e.g.
                // `create_node_in_tx`'s doc comment) — so this routes exactly
                // as `emit_event` does: into an open batch, else broadcast.
                let unbatched = batch_state_ref
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .route(event);
                if let Some(event) = unbatched {
                    flush_events(
                        [event],
                        &tx,
                        &filtered_tx,
                        &excluded_origin_ref,
                        &emitted_tx,
                    );
                }
            });

            // Get mutable reference to store to set notifier
            let store_mut = Arc::get_mut(store).ok_or_else(|| {
                NodeServiceError::InitializationError(
                    "Cannot set notifier: SqliteStore Arc has multiple references".to_string(),
                )
            })?;
            store_mut.set_notifier(notifier);
        }

        Self::seed_core_schemas_if_needed(store).await?;
        // The shape hash covers the tables and the core schemas, which seeding
        // has just brought up to this build.
        store
            .refresh_stored_shape_hash()
            .await
            .map_err(|e| NodeServiceError::initialization_error(format!("{e:#}")))?;

        let service = Self {
            store: Arc::clone(store),
            behaviors: Arc::new(behaviors),
            edge_fields: Arc::new(edge_fields),
            write_author: extensions.write_author_hook(),
            current_person: extensions.current_person_hook(),
            comment_editors: extensions.comment_editors_hook(),
            event_tx,
            origin_filtered_event_tx,
            emitted_event_tx,
            excluded_event_origin,
            batch_state,
            client_id: None,
            write_context: crate::db::events::WriteContext::default(),
            execution_context: None,
            #[cfg(feature = "nlp")]
            embedding_waker: std::sync::Arc::new(std::sync::OnceLock::new()),
            subtree_access_gate: Arc::new(std::sync::OnceLock::new()),
            playbook_lifecycle: Arc::new(std::sync::OnceLock::new()),
            playbook_ancestry_dirty: Arc::new(std::sync::OnceLock::new()),
            write_verification_fault: Arc::new(RwLock::new(None)),
        };

        // What NodeSpace seeds into a database is built in and has no author,
        // whoever's database it is.
        let seeding = service.with_write_context(crate::db::events::WriteContext {
            skip_author_links: true,
            ..crate::db::events::WriteContext::default()
        });

        // A core schema's context paths follow the shipped ones unless the
        // user changed them (ADR-072, ADR-094 §8). Before anything reads a
        // context path.
        // A failure leaves the paths as they were, which is recoverable, so
        // it does not stop the database opening, as for plays and queries.
        if let Err(e) = seeding
            .reconcile_core_context_paths(&crate::models::core_schemas::get_core_schemas())
            .await
        {
            tracing::warn!(error = %e, "Failed to reconcile core context paths");
        }

        // ADR-037: every install has exactly one local PersonNode (the user).
        seeding.seed_local_person_if_needed().await?;

        // ADR-037: seed the DatabaseSettingsNode singleton and its owner has_role
        // edge. Must run AFTER the local person seed — the owner edge attaches to it.
        seeding.seed_database_settings_if_needed().await?;

        // ADR-079: Plays that ship with the product. After the core schemas,
        // which a play node's own type and its rules' `task` trigger depend on.
        // Non-fatal, like the daemon's own seed tables: reconciling a play
        // must never be what keeps a database from opening.
        if let Err(e) = crate::playbook::core_plays::seed_core_plays(&seeding).await {
            tracing::warn!(error = %e, "Failed to reconcile core plays (non-fatal)");
        }

        // ADR-092 §8: the saved queries that ship with the product, queues
        // included. Non-fatal for the same reason.
        if let Err(e) =
            crate::services::query_service::core_queries::seed_core_queries(&seeding).await
        {
            tracing::warn!(error = %e, "Failed to reconcile core saved queries (non-fatal)");
        }

        Ok(service)
    }

    /// ADR-037: seed exactly one local PersonNode — the local user.
    /// Idempotent: skips when a person already exists. Name/email stay absent
    /// until the user fills them in (PersonNodeBehavior allows it).
    async fn seed_local_person_if_needed(&self) -> Result<(), NodeServiceError> {
        if !self.query_nodes_by_type("person", true).await?.is_empty() {
            return Ok(());
        }
        let person = Node::new("person".to_string(), String::new(), serde_json::json!({}));
        let id = self.create_node(person).await?;
        tracing::info!(node_id = %id, "🌱 Seeded local PersonNode (ADR-037)");
        Ok(())
    }

    /// ADR-037: seed the DatabaseSettingsNode singleton — the anchor for
    /// database-level configuration — and one `has_role` edge from the local
    /// PersonNode to it. The edge records whose database this is and carries no
    /// properties (ADR-083 §2). Idempotent: skips when the settings node and
    /// its owner edge already exist. Must run after the local person seed so
    /// the owner edge always has a person to attach to.
    async fn seed_database_settings_if_needed(&self) -> Result<(), NodeServiceError> {
        // ADR-069 §1a/S5, closing F13: the idempotency guard checks the
        // owner EDGE, not merely the settings node's existence. The node and
        // its owner edge are two separate writes below; if the edge write
        // ever failed after the node had already been created, checking
        // node-existence alone would treat the singleton as "already seeded"
        // on every subsequent open and the edge would never be retried,
        // leaving the database permanently ownerless. Checking the edge
        // means a partial prior failure is detected and the create_node
        // call below is then a no-op via `create_node`'s own singleton
        // short-circuit (`node.node_type == "database-settings"`), so only
        // the missing edge gets (re)created.
        let existing_settings = self
            .query_nodes_by_type("database-settings", true)
            .await?
            .into_iter()
            .next();

        if let Some(ref settings) = existing_settings {
            // Owned once ANY person holds the edge: which one is the local
            // user is `get_local_person`'s question, and a merge moves the
            // edge onto the survivor. Asking about one particular person
            // would add a second owner whenever another person holds it.
            let has_owner_edge = !self
                .get_related_nodes(&settings.id, "has_role", "in")
                .await?
                .is_empty();
            if has_owner_edge {
                return Ok(());
            }
            if self.first_person().await?.is_none() {
                // No local person yet to own the edge; nothing to repair
                // until seeding order creates one. Existing behavior: do
                // not error, just skip until a later open can retry.
                return Ok(());
            }
            // Node exists, edge does not — fall through and repair it.
        }

        let settings_id = match existing_settings {
            Some(settings) => settings.id,
            None => {
                let settings = Node::new_with_id(
                    DATABASE_SETTINGS_NODE_ID.to_string(),
                    "database-settings".to_string(),
                    String::new(),
                    serde_json::json!({}),
                );
                self.create_node(settings).await?
            }
        };

        // Attach the owner edge from the local PersonNode: the first person,
        // the one `get_local_person` falls back to without an edge.
        let local_person_id = self
            .first_person()
            .await?
            .ok_or_else(|| {
                NodeServiceError::InitializationError(
                    "cannot seed DatabaseSettingsNode owner edge: no local PersonNode".to_string(),
                )
            })?
            .id;
        self.create_relationship(
            &local_person_id,
            "has_role",
            &settings_id,
            serde_json::json!({}),
        )
        .await?;

        tracing::info!(
            node_id = %settings_id,
            owner = %local_person_id,
            "🌱 Seeded DatabaseSettingsNode singleton with owner has_role edge (ADR-037)"
        );
        Ok(())
    }

    /// ADR-037: resolve the seeded local-user PersonNode — the person whose
    /// `has_role` edge points at the DatabaseSettingsNode singleton (the owner
    /// edge `seed_database_settings_if_needed` seeds). The edge's existence is
    /// the whole fact: it carries no properties (ADR-083 §2), and a database
    /// has exactly one.
    /// Seeding creates the edge and repairs it on every open, so any other
    /// count is an anomaly, and both sides of it emit a `tracing::warn!`:
    /// - More than one edge: the earliest-created node holding one is used,
    ///   so the answer does not depend on the order SQL returns them in.
    /// - No edge: falls back to the first `person` node — the one the next
    ///   open re-attaches the edge to — rather than surfacing "no identity"
    ///   on an otherwise healthy install.
    ///
    /// Returns `None` only when there is no person node at all.
    pub async fn get_local_person(&self) -> Result<Option<Node>, NodeServiceError> {
        let owners = self
            .get_related_nodes(DATABASE_SETTINGS_NODE_ID, "has_role", "in")
            .await?;
        if owners.len() > 1 {
            tracing::warn!(
                settings_node_id = DATABASE_SETTINGS_NODE_ID,
                "multiple has_role edges found on DatabaseSettingsNode; \
                 resolving to the earliest-created node holding one"
            );
        }
        let owner = owners.into_iter().min_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        if let Some(owner) = owner {
            return Ok(Some(owner));
        }
        tracing::warn!(
            settings_node_id = DATABASE_SETTINGS_NODE_ID,
            "no has_role edge found on DatabaseSettingsNode; \
             falling back to the first person node"
        );
        self.first_person().await
    }

    /// Links every node with a blank author to `person_id`, for `created_by`
    /// and `modified_by` each on its own, and returns how many links each got.
    ///
    /// A local database records no authorship, so the work written before a
    /// database is first synced has no author. Another build calls this once,
    /// at the user's request, to attribute that work to the person upgrading
    /// ([A node records who created and modified it as built-in
    /// relationships](nodespace://9e2dfe91-993d-4dee-8aa7-b6fa96cbc01a)).
    /// Core never calls it. A node that already has an author keeps it, and
    /// the built-in items core seeds stay blank: a seeded tree, a core
    /// schema, the database settings singleton and the local person. The fill
    /// changes no node's version or modified time and emits no event, so no
    /// Play reacts; run again, it finds nothing blank and writes nothing.
    ///
    /// Refused as an invalid update, writing nothing, when `person_id` is not
    /// a person node.
    pub async fn fill_blank_authors(
        &self,
        person_id: &str,
    ) -> Result<crate::db::FilledAuthors, NodeServiceError> {
        self.store
            .fill_blank_authors(person_id)
            .await
            .map_err(NodeServiceError::from_store)
    }

    /// The person using this database: the person node another build names
    /// as current (see [`crate::extensions::CurrentPerson`]), or the local
    /// person ([`Self::get_local_person`]) when none is named or the id named
    /// is not a person node here. Every place that asks who the user is asks
    /// this.
    ///
    /// Returns `None` only when there is no person node at all.
    pub async fn current_person(&self) -> Result<Option<Node>, NodeServiceError> {
        if let Some(id) = self.supplied_current_person() {
            let node = self.get_node(&id).await?;
            match node {
                Some(node)
                    if self
                        .type_is_a(&node.node_type, crate::models::CoreNodeType::Person)
                        .await? =>
                {
                    return Ok(Some(node));
                }
                _ => tracing::warn!(
                    person_id = %id,
                    "the current person supplied names no person node in this \
                     database; using the local person"
                ),
            }
        }
        self.get_local_person().await
    }

    /// The id another build names as the current person of this database, if
    /// any, unchecked: [`Self::current_person`] checks it names a person, and
    /// a query's `current_person` anchor checks it in SQL.
    pub(crate) fn supplied_current_person(&self) -> Option<String> {
        self.current_person
            .as_ref()
            .and_then(|hook| hook.current_person(self.store.path()))
    }

    /// The first person node: the earliest created, then the lowest id, a
    /// person subtype's included. An archived person participates in nothing
    /// (ADR-087 §2), so it is chosen only when no non-archived person exists.
    /// The local user when no `has_role` edge says otherwise, and the one
    /// seeding attaches a missing owner edge to.
    /// A query by type returns rows in no particular order, so taking its
    /// first row would pick whichever person the index reached first.
    async fn first_person(&self) -> Result<Option<Node>, NodeServiceError> {
        fn earliest(people: Vec<Node>) -> Option<Node> {
            people.into_iter().min_by(|a, b| {
                a.created_at
                    .cmp(&b.created_at)
                    .then_with(|| a.id.cmp(&b.id))
            })
        }
        if let Some(person) = earliest(self.query_nodes_by_type("person", false).await?) {
            return Ok(Some(person));
        }
        Ok(earliest(self.query_nodes_by_type("person", true).await?))
    }

    /// ADR-037: write the local user's first/last name and email
    /// into the SEEDED PersonNode resolved by [`Self::get_local_person`] —
    /// never a newly created one. Display identity is composed by the
    /// person schema's `title_template`, so `content` is left untouched here
    /// (unlike the single-`name` version this replaced, which synced it). Trims
    /// whitespace; an empty value clears the corresponding field rather than
    /// erroring, so any subset of fields may be filled and the rest left
    /// blank — this mirrors the wizard's skippable, non-blocking design (a
    /// user may fill in just one field and move on).
    pub async fn set_local_person_identity(
        &self,
        first_name: &str,
        last_name: &str,
        email: &str,
    ) -> Result<Node, NodeServiceError> {
        let person = self.get_local_person().await?.ok_or_else(|| {
            NodeServiceError::InitializationError(
                "cannot set local identity: no local PersonNode exists".to_string(),
            )
        })?;

        let first_name = first_name.trim();
        let last_name = last_name.trim();
        let email = email.trim();

        let mut person_props = person
            .properties
            .get("person")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        person_props.insert(
            "first_name".to_string(),
            serde_json::Value::String(first_name.to_string()),
        );
        person_props.insert(
            "last_name".to_string(),
            serde_json::Value::String(last_name.to_string()),
        );
        person_props.insert(
            "email".to_string(),
            serde_json::Value::String(email.to_string()),
        );

        let mut properties = person.properties.clone();
        match properties.as_object_mut() {
            Some(obj) => {
                obj.insert(
                    "person".to_string(),
                    serde_json::Value::Object(person_props),
                );
            }
            None => {
                properties = serde_json::json!({ "person": person_props });
            }
        }

        let update = NodeUpdate::new().with_properties(properties);

        self.update_node(&person.id, person.version, update).await
    }

    /// Seed core schema definitions, per-schema, on every start.
    ///
    /// Schema node IDs are the schema's own `id` (e.g. `"task"`,
    /// `"agent-guidance"`) per [`crate::models::SchemaNode::into_node`], so
    /// existence is checked per schema rather than gating the whole batch on
    /// one representative type. This mirrors the per-node reconciliation
    /// `seed_nodes_from_templates` uses for seeded content — a type-level
    /// skip (checking only whether `task` exists) means a schema added after
    /// a database's first run would never reach that database, exactly the
    /// gap fixed there for content nodes. Existing core schemas are left
    /// untouched; only schemas from [`crate::models::core_schemas::get_core_schemas`]
    /// missing from the database are created. The one part of an existing
    /// core schema that follows what ships is its context paths
    /// ([`Self::reconcile_core_context_paths`]).
    ///
    /// This is idempotent - safe to call multiple times.
    async fn seed_core_schemas_if_needed(store: &SqliteStore) -> Result<(), NodeServiceError> {
        use crate::models::core_schemas::get_core_schemas;

        let core_schemas = get_core_schemas();

        let mut missing_schemas = Vec::new();
        for schema in &core_schemas {
            let exists = store
                .get_node(&schema.envelope.id)
                .await
                .map_err(|e| {
                    NodeServiceError::QueryFailed(format!(
                        "Failed to check for schema '{}': {}",
                        schema.envelope.id, e
                    ))
                })?
                .is_some();
            if !exists {
                missing_schemas.push(schema.clone());
            }
        }

        if missing_schemas.is_empty() {
            tracing::info!("✅ Core schemas already seeded");
            return Ok(());
        }

        tracing::info!(
            "🌱 Seeding {} missing core schema(s)...",
            missing_schemas.len()
        );

        // Universal Graph Architecture: Properties stored in node.properties.
        // Relationship declarations are relationship-table rows, written after
        // the nodes so both FK endpoints (declaring + target schema) exist —
        // core schemas are seeded as a batch, so a declaration may target a
        // schema created later in the same batch.
        //
        // The nodes and their declarations are written in one transaction.
        // A schema counts as seeded once its node exists, so a run stopped
        // between the two (a kill, a full disk, a failed later create) would
        // otherwise leave nodes with no declarations or `extends` edges, and
        // no later open would write them.
        let to_seed = missing_schemas.clone();
        store
            .with_transaction(move |tx| {
                Box::pin(async move {
                    for schema in &to_seed {
                        // Created with the shipped context paths, and stamped
                        // as current with them (`reconcile_core_context_paths`).
                        let mut node = crate::models::schema_node::to_node(schema);
                        node.properties["_seed"] = serde_json::json!({
                            SeedAspect::ContextPaths.version_key():
                                seed_updates::context_paths_version(&schema.context_paths),
                        });
                        SqliteStore::create_node_in_tx(tx, &node, crate::db::CreateTimes::Now)
                            .await
                            .map_err(|e| {
                                e.context(format!(
                                    "Failed to create schema node '{}'",
                                    schema.envelope.id
                                ))
                            })?;
                    }
                    for schema in &to_seed {
                        let declarations = crate::models::schema_node::to_declarations(schema);
                        if declarations.is_empty() {
                            continue;
                        }
                        SqliteStore::set_schema_declarations_in_tx(
                            tx,
                            &schema.envelope.id,
                            &declarations,
                        )
                        .await
                        .map_err(|e| {
                            e.context(format!(
                                "Failed to seed relationship declarations for schema '{}'",
                                schema.envelope.id
                            ))
                        })?;
                    }
                    Ok(())
                })
            })
            .await
            .map_err(|e| NodeServiceError::SerializationError(format!("{e:#}")))?;

        // A schema is found by meaning, a core one included, so it is queued
        // for embedding like any other created root. Derived state: a failure
        // to queue does not fail the seed.
        let seeded_ids: Vec<String> = missing_schemas
            .iter()
            .map(|schema| schema.envelope.id.clone())
            .collect();
        if let Err(e) = store.create_stale_embedding_markers_bulk(&seeded_ids).await {
            tracing::warn!("Failed to queue core schemas for embedding: {}", e);
        }

        tracing::info!("✅ Core schemas seeded successfully");

        Ok(())
    }

    /// Seed node hierarchies from pre-expanded template node lists.
    ///
    /// Each element of `template_groups` is a flat `Vec<PreparedNode>` produced
    /// by [`crate::markdown::prepare_nodes_from_template`], which gives the
    /// root the template's fixed id and stamps its properties with a `_seed`
    /// object containing `key` (the template's title, the handle a reset
    /// names), `config_version` (a hash of the root alone),
    /// `guidance_version` (a hash of the children alone), and `tier`
    /// (`"system"` or `"starter"`, labeling only — see [`crate::markdown::SeedTier`]).
    /// Its `_` prefix is what keeps it at the top level:
    /// [`Self::normalize_flat_properties_to_namespace`] leaves `_`-prefixed
    /// keys where they are instead of hoisting them into
    /// `properties[node_type]` on write, so `_seed` sits at a fixed,
    /// type-independent path.
    ///
    /// Reconciliation is per node, matched by the root's id (ADR-086 §10):
    /// the node with a template's id is that seed, whatever its title or
    /// `_seed.key` now says, and a seed whose node was deleted is created
    /// again under the same id. It runs **per aspect** — config (the root's
    /// own properties) and guidance (its markdown children) are reconciled
    /// independently, since a user editing one does not touch the other:
    ///
    /// | state                                                        | action                    |
    /// |---------------------------------------------------------------|---------------------------|
    /// | node absent                                                    | create (root + children) |
    /// | config hash matches                                            | skip                     |
    /// | config hash differs, `config_modified` not set                 | replace root properties  |
    /// | config hash differs, `config_modified` set                     | keep, record as pending  |
    /// | guidance hash matches                                          | skip                     |
    /// | guidance hash differs, body as seeding wrote it                | replace children         |
    /// | guidance hash differs, body changed or `guidance_modified` set | keep, record as pending  |
    ///
    /// A config "replace" updates the existing root's `properties` in place —
    /// the root's id and content are untouched. A guidance "replace" deletes
    /// the existing children and recreates them from the template — the same
    /// insert path used for a first-time create — rather than diffing
    /// individual children, since which children exist can change between
    /// template versions. The two replaces are independent: a config-only
    /// template change never touches children, and vice versa.
    ///
    /// This never discards content a user has touched. The config aspect is
    /// the user's once `_seed.config_modified` is set, stamped by
    /// [`Self::update_node`]. The guidance aspect is the user's once
    /// `_seed.guidance_modified` is set, and also whenever what is stored
    /// beneath the root is not provably the body seeding last wrote there
    /// (`guidance_is_as_seeded`): a replace deletes the root's whole
    /// subtree, and most calls that add, move, delete or change a node
    /// beneath a seed stamp no flag. A kept
    /// aspect whose shipped version differs is recorded as pending, with that
    /// version's fingerprint, so the choice can be put to the user (ADR-094
    /// §8, [`Self::list_pending_seed_updates`]); the record is cleared once
    /// the aspect is current again. The only paths that discard a
    /// user-modified aspect are the ones a user asks for: taking a pending
    /// update, and an explicit reset (see `reset_seed_node`).
    ///
    /// A built-in item has no author: seeding writes with
    /// `WriteContext::skip_author_links`, so it records no `created_by` or
    /// `modified_by` link whoever's database it seeds.
    pub async fn seed_nodes_from_templates(
        &self,
        template_groups: Vec<Vec<crate::markdown::PreparedNode>>,
    ) -> Result<(), NodeServiceError> {
        self.with_write_context(crate::db::events::WriteContext {
            skip_author_links: true,
            ..self.write_context
        })
        .seed_templates(template_groups)
        .await
    }

    /// [`Self::seed_nodes_from_templates`], with the write context it sets.
    async fn seed_templates(
        &self,
        template_groups: Vec<Vec<crate::markdown::PreparedNode>>,
    ) -> Result<(), NodeServiceError> {
        if template_groups.is_empty() {
            return Ok(());
        }

        // One read covers every seed that already exists. A read by id sees
        // an archived node too: archiving is how a user turns a seeded node
        // off (ADR-087 §6), and it must not be seeded again.
        let root_ids: Vec<String> = template_groups
            .iter()
            .filter_map(|g| g.first())
            .map(|n| n.id.clone())
            .collect();
        let existing_by_id = self
            .store
            .get_nodes_by_ids(&root_ids)
            .await
            .map_err(NodeServiceError::from_store)?;

        // What is already pending, so a seed with nothing pending costs no
        // write to settle.
        let pending: HashSet<(String, SeedAspect)> = self
            .store
            .list_pending_seed_updates()
            .await
            .map_err(NodeServiceError::from_store)?
            .into_iter()
            .map(|row| (row.node_id, row.aspect))
            .collect();

        let mut created_roots = 0u32;
        let mut created_children = 0u32;
        let mut replaced_config = 0u32;
        let mut replaced_guidance = 0u32;
        let mut skipped_config_current = 0u32;
        let mut skipped_guidance_current = 0u32;
        let mut skipped_config_modified = 0u32;
        let mut skipped_guidance_modified = 0u32;

        for group in template_groups {
            let root = match group.first() {
                Some(r) => r,
                None => continue,
            };
            let children = &group[1..];
            let seed_meta = root.properties.get("_seed");
            let seed_key = seed_meta
                .and_then(|s| s.get("key"))
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let config_version = seed_meta
                .and_then(|s| s.get("config_version"))
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let guidance_version = seed_meta
                .and_then(|s| s.get("guidance_version"))
                .and_then(|v| v.as_str())
                .unwrap_or_default();

            let Some(existing_node) = existing_by_id.get(&root.id) else {
                // Absent: create root + children in one transaction, so an
                // interruption never leaves a root that carries the template's
                // `guidance_version` with none of its children (reconciliation
                // would then take the body for current and never create it).
                let root_params = CreateNodeParams {
                    id: Some(root.id.clone()),
                    node_type: root.node_type.clone(),
                    content: root.content.clone(),
                    properties: root.properties.clone(),
                    parent_id: None,
                    position: crate::services::InsertPositionOwned::End,
                    lifecycle_status: None,
                };
                let child_rows = Self::seed_children_rows(children);
                let service = self.clone();
                self.with_transaction(move |tx| {
                    Box::pin(async move {
                        service
                            .create_node_with_parent_in_tx(tx, root_params)
                            .await?;
                        service.bulk_create_hierarchy_in_tx(tx, child_rows).await?;
                        Ok(())
                    })
                })
                .await?;
                created_roots += 1;
                created_children += children.len() as u32;
                self.queue_created_root_for_embedding(&root.id, &root.node_type, false)
                    .await;
                #[cfg(feature = "nlp")]
                if !children.is_empty() {
                    self.queue_root_for_embedding(&root.id).await;
                }
                self.record_seeded_guidance(&root.id).await?;
                continue;
            };

            let existing_seed = existing_node.properties.get("_seed");
            let existing_config_version = existing_seed
                .and_then(|s| s.get("config_version"))
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let existing_guidance_version = existing_seed
                .and_then(|s| s.get("guidance_version"))
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let config_modified = existing_seed
                .and_then(|s| s.get("config_modified"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let guidance_modified = existing_seed
                .and_then(|s| s.get("guidance_modified"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            // Config aspect: the root's own content/properties.
            let config_pending = pending.contains(&(root.id.clone(), SeedAspect::Config));
            if existing_config_version == config_version {
                skipped_config_current += 1;
                self.settle_pending_seed_update(&root.id, SeedAspect::Config, config_pending)
                    .await?;
            } else if config_modified {
                tracing::info!(
                    seed_key,
                    node_type = %root.node_type,
                    "Seed config changed but node was user-modified; kept, recorded as pending"
                );
                self.store
                    .record_pending_seed_update(&root.id, SeedAspect::Config, config_version)
                    .await
                    .map_err(NodeServiceError::from_store)?;
                skipped_config_modified += 1;
            } else {
                self.replace_seed_config(existing_node, root).await?;
                self.settle_pending_seed_update(&root.id, SeedAspect::Config, config_pending)
                    .await?;
                replaced_config += 1;
            }

            // Guidance aspect: the markdown children. A replace deletes
            // everything beneath the root, so it runs only on a body that is
            // provably the one seeding wrote; see `guidance_is_as_seeded`.
            let guidance_pending = pending.contains(&(root.id.clone(), SeedAspect::Guidance));
            if existing_guidance_version == guidance_version {
                skipped_guidance_current += 1;
                self.settle_pending_seed_update(&root.id, SeedAspect::Guidance, guidance_pending)
                    .await?;
            } else if guidance_modified || !self.guidance_is_as_seeded(existing_node).await? {
                tracing::info!(
                    seed_key,
                    node_type = %root.node_type,
                    "Seed guidance changed but node was user-modified; kept, recorded as pending"
                );
                self.store
                    .record_pending_seed_update(&root.id, SeedAspect::Guidance, guidance_version)
                    .await
                    .map_err(NodeServiceError::from_store)?;
                skipped_guidance_modified += 1;
            } else {
                created_children += self
                    .replace_seed_guidance(&existing_node.id, children, guidance_version)
                    .await?;
                self.settle_pending_seed_update(&root.id, SeedAspect::Guidance, guidance_pending)
                    .await?;
                replaced_guidance += 1;
            }
        }

        if created_roots > 0 || replaced_config > 0 || replaced_guidance > 0 {
            tracing::info!(
                created_roots,
                created_children,
                replaced_config,
                replaced_guidance,
                skipped_config_current,
                skipped_guidance_current,
                skipped_config_modified,
                skipped_guidance_modified,
                "Agent nodes reconciled from templates"
            );
        }

        Ok(())
    }

    /// Insert a template's children under an already-existing root via
    /// [`Self::bulk_create_hierarchy`]. Shared by the create path and the
    /// guidance-replace path in [`Self::seed_nodes_from_templates`].
    ///
    /// The children already point at the root: `prepare_nodes_from_template`
    /// gives every direct child the template's id as its `parent_id`, and
    /// that id is the seeded root's own (it is how the root was matched).
    async fn bulk_create_seed_children(
        &self,
        children: &[crate::markdown::PreparedNode],
    ) -> Result<u32, NodeServiceError> {
        if children.is_empty() {
            return Ok(0);
        }
        self.bulk_create_hierarchy(Self::seed_children_rows(children))
            .await?;
        Ok(children.len() as u32)
    }

    /// A template's children as the rows `bulk_create_hierarchy` takes.
    fn seed_children_rows(
        children: &[crate::markdown::PreparedNode],
    ) -> Vec<(
        String,
        String,
        String,
        Option<String>,
        f64,
        serde_json::Value,
    )> {
        children
            .iter()
            .map(|n| {
                (
                    n.id.clone(),
                    n.node_type.clone(),
                    n.content.clone(),
                    n.parent_id.clone(),
                    n.order,
                    n.properties.clone(),
                )
            })
            .collect()
    }

    /// Config-only replace: merge the template's `root_properties` (including
    /// the freshly-stamped `_seed` block) into the existing root's properties
    /// in place, and restore the root's name. The root's id is untouched —
    /// this is deliberately not a delete/recreate, so it cannot disturb the
    /// root's children or anything referencing the root by id.
    ///
    /// The name is part of the config aspect: `config_version` hashes it, and
    /// a user renaming the root is a config edit (see [`Self::update_node`]).
    /// So a seed retitled in its table renames its node here, rather than
    /// leaving the old name under a hash that claims the node is current.
    ///
    /// The template's `_seed` block carries a `guidance_version` computed
    /// from *its own* children — meaningless here, since this call never
    /// touches children. Applied verbatim, it would silently overwrite the
    /// existing node's real `guidance_version` with the current template's,
    /// desyncing the stored hash from the children's actual content whenever
    /// guidance wasn't replaced in the same reconciliation pass (e.g.
    /// guidance is user-modified and guarded while config replaces
    /// normally) — corrupting the current/modified bookkeeping on every
    /// subsequent pass even though no content is lost. So `_seed` is
    /// rebuilt here from the template's config-relevant fields plus the
    /// existing node's own guidance fields, rather than taking the
    /// template's `_seed` as-is.
    ///
    /// Uses `update_node_unchecked`, not `update_node`: the latter is the
    /// interactive-edit path that stamps `_seed.config_modified` on any
    /// property write, which would make this reconciliation-driven replace
    /// indistinguishable from a user edit on the very next pass. Also skips
    /// `update_node`'s OCC version check — reconciliation runs at startup
    /// before any user session is attached, so there is no concurrent editor
    /// to race against here.
    ///
    /// A deep-merge (not a full replace) of properties: a template that
    /// removes a `root_properties` key rather than changing its value would
    /// leave the old key behind. No seeded template does this today; if one
    /// ever does, this would need to diff and explicitly unset removed keys.
    async fn replace_seed_config(
        &self,
        existing_node: &Node,
        template_root: &crate::markdown::PreparedNode,
    ) -> Result<(), NodeServiceError> {
        let mut properties = template_root.properties.clone();
        if let Some(seed) = properties.get_mut("_seed") {
            let existing_seed = existing_node.properties.get("_seed");
            if let Some(guidance_version) = existing_seed.and_then(|s| s.get("guidance_version")) {
                seed["guidance_version"] = guidance_version.clone();
            }
            if let Some(guidance_modified) = existing_seed.and_then(|s| s.get("guidance_modified"))
            {
                seed["guidance_modified"] = guidance_modified.clone();
            }
        }
        // Write only the fields that differ. A field the node already holds
        // at the shipped value is left out of the patch, so naming it in a
        // template carries no side effect of its own: a play's `enabled:
        // true` clears a suspension when it turns a play back on, never
        // merely because the play's description changed.
        let stored = existing_node
            .properties
            .get(existing_node.node_type.as_str());
        if let (Some(patch), Some(stored)) = (properties.as_object_mut(), stored) {
            patch.retain(|key, value| key.starts_with('_') || stored.get(key) != Some(value));
        }
        let update = crate::models::NodeUpdate {
            content: (existing_node.content != template_root.content)
                .then(|| template_root.content.clone()),
            properties: Some(properties),
            ..Default::default()
        };
        self.update_node_unchecked(&existing_node.id, update).await
    }

    /// Guidance-only replace: delete the existing children and recreate them
    /// from the template, leaving the root untouched, then stamp the root's
    /// `_seed.guidance_version` to `new_guidance_version` so this replace
    /// isn't redone on the next reconciliation pass, and record the new body
    /// as seeding's ([`Self::record_seeded_guidance`]). Returns the number of
    /// children created.
    ///
    /// Deletes everything beneath the root unconditionally: reconciliation
    /// calls it only for a body [`Self::guidance_is_as_seeded`], and a reset
    /// or a taken update calls it because the user asked to discard theirs.
    async fn replace_seed_guidance(
        &self,
        existing_root_id: &str,
        template_children: &[crate::markdown::PreparedNode],
        new_guidance_version: &str,
    ) -> Result<u32, NodeServiceError> {
        for child in self.get_children(existing_root_id).await? {
            self.delete_node(&child.id, child.version).await?;
        }
        let created = self.bulk_create_seed_children(template_children).await?;

        // Best-effort, OCC-bypassing write, same posture as
        // `update_node`'s `_seed` flag stamp (see its doc comment): a
        // concurrent editor of this root's config landing here would have
        // its own version bump masked, but `_seed.guidance_version` is
        // idempotent to overwrite, so no content or edit is lost.
        self.store
            .set_property_string(
                existing_root_id,
                "$._seed.guidance_version",
                new_guidance_version,
            )
            .await
            .map_err(NodeServiceError::from_store)?;
        self.record_seeded_guidance(existing_root_id).await?;

        Ok(created)
    }

    /// Record on a seeded root the fingerprint of the body seeding has just
    /// written beneath it ([`Self::guidance_fingerprint`]), as
    /// `_seed.guidance_seeded_fingerprint`. Called after every write of a
    /// seed's body: its creation, a replace, and a reset or a taken update.
    async fn record_seeded_guidance(&self, root_id: &str) -> Result<(), NodeServiceError> {
        let fingerprint = self.guidance_fingerprint(root_id).await?;
        // The same OCC-bypassing stamp as the rest of `_seed`'s bookkeeping:
        // it carries no content.
        self.store
            .set_property_string(
                root_id,
                &format!("$._seed.{GUIDANCE_SEEDED_FINGERPRINT_KEY}"),
                &fingerprint,
            )
            .await
            .map_err(NodeServiceError::from_store)
    }

    /// Whether everything beneath the seeded `root` is still exactly the
    /// body seeding last wrote there: the fingerprint recorded then
    /// ([`Self::record_seeded_guidance`]) matches the one read now.
    ///
    /// This, not a flag, is what lets reconciliation replace a body without
    /// asking. A replace deletes the root's whole subtree, and the calls that
    /// add, move, delete, reorder or change a node beneath a seed are many
    /// (a create under it, a move into or out of it, a bulk import, an
    /// archive, an edit to a seed filed under another node) and stamp no
    /// `_seed` flag. A fingerprint of the stored subtree covers all of them,
    /// and any added later.
    ///
    /// False for a root with no recorded fingerprint: nothing then proves
    /// the body is seeding's, so it is kept.
    async fn guidance_is_as_seeded(&self, root: &Node) -> Result<bool, NodeServiceError> {
        let Some(recorded) = root
            .properties
            .get("_seed")
            .and_then(|seed| seed.get(GUIDANCE_SEEDED_FINGERPRINT_KEY))
            .and_then(|value| value.as_str())
        else {
            return Ok(false);
        };
        Ok(self.guidance_fingerprint(&root.id).await? == recorded)
    }

    /// A fingerprint of everything stored beneath `root_id`, the root itself
    /// left out: each descendant's id, its parent, type, content, fields and
    /// whether it participates, depth first with siblings in their order. Two
    /// reads differ whenever a node beneath the root was added, removed,
    /// moved or reordered between them, given other content or fields, or
    /// archived or unarchived.
    ///
    /// Versions, timestamps and the order values themselves are left out, as
    /// is a node's title, which is derived: they record that a write
    /// happened, not what it left, and a body whose every node holds what
    /// seeding wrote, in the order seeding wrote it, holds nothing of the
    /// user's.
    async fn guidance_fingerprint(&self, root_id: &str) -> Result<String, NodeServiceError> {
        use sha2::{Digest, Sha256};

        let (nodes, edges) = self
            .store
            .get_subtree_with_relationships(root_id)
            .await
            .map_err(NodeServiceError::from_store)?;
        let nodes: HashMap<&str, &Node> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let mut children: HashMap<&str, Vec<(f64, &str)>> = HashMap::new();
        for edge in &edges {
            children
                .entry(edge.in_node.as_str())
                .or_default()
                .push((edge.order(), edge.out_node.as_str()));
        }
        // Ties in order are broken by id, so two reads walk the same way.
        for siblings in children.values_mut() {
            siblings.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        }

        let mut hasher = Sha256::new();
        let mut visited: HashSet<&str> = HashSet::new();
        let mut stack: Vec<(&str, &str)> = children
            .get(root_id)
            .into_iter()
            .flatten()
            .rev()
            .map(|(_, child)| (root_id, *child))
            .collect();
        while let Some((parent, id)) = stack.pop() {
            // Visited once, so a cycle in damaged data cannot loop.
            if !visited.insert(id) {
                continue;
            }
            hasher.update(parent.as_bytes());
            hasher.update(b"\0");
            hasher.update(id.as_bytes());
            hasher.update(b"\0");
            if let Some(node) = nodes.get(id) {
                hasher.update(node.node_type.as_bytes());
                hasher.update(b"\0");
                hasher.update(node.content.as_bytes());
                hasher.update(b"\0");
                // The same stored fields serialize the same way on every
                // read.
                hasher.update(node.properties.to_string().as_bytes());
                hasher.update(b"\0");
                // Asked through the one participation check (ADR-087): an
                // archived line is a change to the body like any other.
                hasher.update([u8::from(crate::governance::participates(node))]);
                hasher.update(b"\0");
            }
            if let Some(siblings) = children.get(id) {
                stack.extend(siblings.iter().rev().map(|(_, child)| (id, *child)));
            }
        }
        Ok(format!("{:x}", hasher.finalize()))
    }

    /// Explicitly discard a seeded node's user-modified aspect(s), restoring
    /// them to the given template — the path that overrides
    /// `_seed.config_modified` / `_seed.guidance_modified` (ADR-072).
    /// Reconciliation (`seed_nodes_from_templates`) treats those flags as a
    /// hard stop; this ignores them on purpose, since discarding a user edit
    /// here is exactly what the caller asked for, by invoking reset or by
    /// taking a pending update ([`Self::take_seed_update`]).
    ///
    /// `template_group` is the seed's current compiled template, already
    /// expanded by [`crate::markdown::prepare_nodes_from_template`]; its
    /// root's id names the node to reset. This method takes prepared data
    /// rather than resolving a key itself so `nodespace-core` does not need
    /// a dependency on `nodespace-agent`, where the seed tables live. The
    /// daemon layer resolves "key -> current template" and calls this.
    ///
    /// A reset aspect is current with what ships, so any pending update
    /// recorded for it is cleared.
    ///
    /// Returns `(config_reset, guidance_reset)`: whether each requested
    /// aspect was actually present and reset (`false` if the node itself, or
    /// that specific aspect, did not exist — e.g. a config-only reset on a
    /// node that has no children yet).
    pub async fn reset_seed_node(
        &self,
        template_group: &[crate::markdown::PreparedNode],
        reset_config: bool,
        reset_guidance: bool,
    ) -> Result<(bool, bool), NodeServiceError> {
        let template_root = match template_group.first() {
            Some(r) => r,
            None => return Ok((false, false)),
        };
        let children = &template_group[1..];

        // An archived seed can be reset like any other; it stays archived.
        let existing = self
            .store
            .get_node(&template_root.id)
            .await
            .map_err(NodeServiceError::from_store)?;
        let Some(existing_node) = existing else {
            return Ok((false, false));
        };

        let mut config_reset = false;
        let mut guidance_reset = false;

        if reset_config {
            self.replace_seed_config(&existing_node, template_root)
                .await?;
            self.store
                .set_property_bool(
                    &existing_node.id,
                    &format!("$._seed.{}", SeedAspect::Config.modified_key()),
                    false,
                )
                .await
                .map_err(NodeServiceError::from_store)?;
            self.settle_pending_seed_update(&existing_node.id, SeedAspect::Config, true)
                .await?;
            config_reset = true;
        }

        if reset_guidance {
            let new_guidance_version = template_root
                .properties
                .get("_seed")
                .and_then(|s| s.get("guidance_version"))
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            self.replace_seed_guidance(&existing_node.id, children, new_guidance_version)
                .await?;
            self.store
                .set_property_bool(
                    &existing_node.id,
                    &format!("$._seed.{}", SeedAspect::Guidance.modified_key()),
                    false,
                )
                .await
                .map_err(NodeServiceError::from_store)?;
            self.settle_pending_seed_update(&existing_node.id, SeedAspect::Guidance, true)
                .await?;
            guidance_reset = true;
        }

        Ok((config_reset, guidance_reset))
    }

    /// Get access to the underlying SqliteStore
    ///
    /// Useful for advanced operations that need direct database access
    pub fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }

    /// Get a reference to the behavior registry
    pub fn behaviors(&self) -> &Arc<NodeBehaviorRegistry> {
        &self.behaviors
    }

    /// `node_type`'s `extends` chain, nearest scope first, read from the
    /// type-ancestry table. A core type's chain needs no read.
    pub(crate) async fn type_chain(
        &self,
        node_type: &str,
    ) -> Result<Vec<String>, NodeServiceError> {
        self.store
            .type_chain(node_type)
            .await
            .map_err(NodeServiceError::from_store)
    }

    /// The nearest core type `node_type` is or extends. Every rule a core
    /// type has is applied through this, so it reaches the type's subtypes
    /// (ADR-086 §5).
    pub async fn core_type_of(
        &self,
        node_type: &str,
    ) -> Result<Option<crate::models::CoreNodeType>, NodeServiceError> {
        self.store
            .core_type_of(node_type)
            .await
            .map_err(NodeServiceError::from_store)
    }

    /// Whether another node may reference a node of `node_type`. See
    /// [`crate::models::CoreNodeType::accepts_inbound_references`].
    pub async fn accepts_inbound_references(
        &self,
        node_type: &str,
    ) -> Result<bool, NodeServiceError> {
        self.store
            .accepts_inbound_references(node_type)
            .await
            .map_err(NodeServiceError::from_store)
    }

    /// Whether `node_type` is `base` or extends it.
    pub async fn type_is_a(
        &self,
        node_type: &str,
        base: crate::models::CoreNodeType,
    ) -> Result<bool, NodeServiceError> {
        self.store
            .type_is_a(node_type, base)
            .await
            .map_err(NodeServiceError::from_store)
    }

    /// Check if a node type is embeddable according to its behavior
    ///
    /// Uses `NodeBehavior::get_embeddable_content()` on a probe node to determine
    /// if this node type can ever produce embeddable content. Types that unconditionally
    /// return `None` (task, date, collection, etc.) are not embeddable.
    ///
    /// For types that are conditionally embeddable (based on content), this creates
    /// a probe node with non-empty content. If the behavior still returns `None`,
    /// the type is never embeddable.
    async fn is_embeddable_type(&self, node_type: &str) -> bool {
        // An unreadable chain falls back to the type alone rather than
        // failing the write this check rides on: the embedding queue is
        // derived state.
        let chain = self
            .type_chain(node_type)
            .await
            .unwrap_or_else(|_| vec![node_type.to_string()]);
        behavior_is_embeddable(&self.behaviors, &chain)
    }

    /// Create a new NodeService with a client identifier
    ///
    /// Returns a clone of this service with the client_id set. All operations
    /// performed through the returned service will emit events with this client_id
    /// as the source_client_id.
    ///
    /// # Arguments
    ///
    /// * `client_id` - Unique identifier for the client (e.g., "tauri-window-1", "mcp-client-123")
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use nodespace_core::services::NodeService;
    /// # use nodespace_core::db::SqliteStore;
    /// # use std::sync::Arc;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut store = Arc::new(SqliteStore::new("./data/nodespace.db".into()).await?);
    /// let service = NodeService::new(&mut store).await?;
    ///
    /// // Create a scoped service for a specific client
    /// let tauri_service = service.with_client("tauri-window-1");
    ///
    /// // All operations through tauri_service will include "tauri-window-1" in events
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_client(&self, client_id: impl Into<String>) -> Self {
        let mut cloned = self.clone();
        cloned.client_id = Some(client_id.into());
        cloned
    }

    /// Returns a clone of this service whose writes are treated as
    /// `write_context` says (see [`WriteContext`](crate::db::events::WriteContext)),
    /// keeping its client id. Every event those writes emit reaches the
    /// playbook engine with it.
    ///
    /// This is the only way to set a write context: it is an in-process
    /// capability of the code that holds the `NodeService`, and nothing a
    /// client of the daemon sends reaches it.
    ///
    /// ```no_run
    /// # use nodespace_core::services::NodeService;
    /// # use nodespace_core::db::{SqliteStore, WriteContext};
    /// # use std::sync::Arc;
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut store = Arc::new(SqliteStore::new("./data/nodespace.db".into()).await?);
    /// let service = NodeService::new(&mut store).await?;
    ///
    /// // Applies data whose rules already ran where it was written.
    /// let apply = service.with_client("apply").with_write_context(WriteContext {
    ///     skip_playbook_triggers: true,
    ///     skip_invariant_rules: true,
    ///     skip_author_links: true,
    ///     skip_date_stamps: true,
    ///     keep_given_times: true,
    /// });
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_write_context(&self, write_context: crate::db::events::WriteContext) -> Self {
        let mut cloned = self.clone();
        cloned.write_context = write_context;
        cloned
    }

    /// The write context this instance's writes are made with.
    pub fn write_context(&self) -> crate::db::events::WriteContext {
        self.write_context
    }

    /// The times a node this instance creates is stored with: its own under
    /// `WriteContext::keep_given_times`, the current time otherwise.
    pub(crate) fn create_times(&self) -> crate::db::CreateTimes {
        if self.write_context.keep_given_times {
            crate::db::CreateTimes::AsGiven
        } else {
            crate::db::CreateTimes::Now
        }
    }

    /// The author of this instance's writes, for an update made outside
    /// [`Self::with_transaction`] (which records the authors of the writes
    /// made inside it): `None` when the database has no author or the write
    /// context records none.
    pub(crate) fn write_author_for_update(&self) -> Option<String> {
        if self.write_context.skip_author_links {
            return None;
        }
        self.write_author
            .as_ref()
            .and_then(|hook| hook.author(self.store.path()))
    }

    /// Whether this instance's writes run no invariant rule inside their
    /// transaction (`WriteContext::skip_invariant_rules`). The client id
    /// plays no part.
    pub(crate) fn skips_invariant_rules(&self) -> bool {
        self.write_context.skip_invariant_rules
    }

    /// Return a scoped `NodeService` that tags all emitted events with the given
    /// playbook execution context.
    ///
    /// Events emitted through the returned instance carry `playbook_context` in
    /// `EventEnvelope.metadata` for cycle detection in the playbook engine.
    ///
    /// **Restricted to `crate::playbook`.** Call sites outside the playbook
    /// module are a misuse — use `with_client` for general event-source tagging.
    pub(crate) fn scoped_for_playbook(
        &self,
        ctx: crate::db::events::PlaybookExecutionContext,
    ) -> Self {
        let mut cloned = self.clone();
        cloned.execution_context = Some(ctx);
        cloned
    }

    /// Subscribe to domain events (returns EventEnvelope)
    ///
    /// Returns a broadcast receiver that receives all domain events wrapped
    /// in `EventEnvelope` with metadata (source_client_id, playbook_context).
    pub fn subscribe_to_events(&self) -> broadcast::Receiver<crate::db::events::EventEnvelope> {
        self.event_tx.subscribe()
    }

    /// Subscribe to the same events as [`Self::subscribe_to_events`], each
    /// with the write context of the write that emitted it. The playbook
    /// engine's channel (ADR-073, ADR-060 §7).
    pub(crate) fn subscribe_to_emitted_events(&self) -> broadcast::Receiver<EmittedEvent> {
        self.emitted_event_tx.subscribe()
    }

    /// Subscribe to domain events, minus those from one excluded origin.
    ///
    /// Returns a receiver that observes every domain event except those whose
    /// `source_client_id` equals the origin set by `set_excluded_event_origin`.
    /// With no origin set it behaves like `subscribe_to_events`.
    ///
    /// Intended for a consumer whose buffer one origin's bulk writes must not
    /// flood.
    pub fn subscribe_to_events_excluding_origin(
        &self,
    ) -> broadcast::Receiver<crate::db::events::EventEnvelope> {
        self.origin_filtered_event_tx.subscribe()
    }

    /// Set the source client id that `subscribe_to_events_excluding_origin`
    /// withholds.
    ///
    /// Events tagged with this `source_client_id` are still delivered to
    /// `subscribe_to_events` subscribers. The setting is shared by every clone
    /// of this service, and core assumes no particular id.
    pub fn set_excluded_event_origin(&mut self, origin: impl Into<String>) {
        let mut guard = self
            .excluded_event_origin
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(origin.into());
    }

    /// Inject the play engine's live trigger index (ADR-060 §1) so
    /// `create_node`/`create_node_in_tx` can look up and dispatch
    /// `RuleClass::Invariant` rules synchronously, pre-commit. Set once, like
    /// `set_subtree_access_gate` — a second call is a silent no-op, since the
    /// play engine is constructed from an already-built `NodeService` and can
    /// only hand back its lifecycle handle afterward (see the field's own doc
    /// comment for why this can't be supplied at construction time).
    pub fn set_playbook_lifecycle(
        &self,
        lifecycle: Arc<RwLock<crate::playbook::lifecycle::PlaybookLifecycleManager>>,
    ) {
        let _ = self.playbook_lifecycle.set(lifecycle);
    }

    /// The injected play engine lifecycle handle, if one has been set.
    /// `None` means no invariant-rule dispatch runs on this write path —
    /// today's behavior, e.g. for a bare `NodeService` built in a unit test.
    pub(crate) fn playbook_lifecycle(
        &self,
    ) -> Option<&Arc<RwLock<crate::playbook::lifecycle::PlaybookLifecycleManager>>> {
        self.playbook_lifecycle.get()
    }

    /// Inject the play engine's `ancestry_dirty` flag (ADR-078), the same way
    /// and at the same time as `set_playbook_lifecycle` — see that method's
    /// doc comment for why this can't be supplied at construction time and
    /// why a second call is a silent no-op.
    pub fn set_playbook_ancestry_dirty(&self, dirty: Arc<std::sync::atomic::AtomicBool>) {
        let _ = self.playbook_ancestry_dirty.set(dirty);
    }

    /// The injected play engine `ancestry_dirty` flag, if one has been set.
    /// `None` means no staleness signal is available for this `NodeService`
    /// — e.g. a bare `NodeService` built in a unit test — not that the cache
    /// is known fresh.
    pub(crate) fn playbook_ancestry_dirty(&self) -> Option<&Arc<std::sync::atomic::AtomicBool>> {
        self.playbook_ancestry_dirty.get()
    }

    /// Arm (or, with `None`, disarm) the post-commit write-verification fault.
    ///
    /// **Test-only.** Nothing in the shipping daemon calls this, and while
    /// unarmed — the default, and the only state production ever sees — every
    /// verification read behaves exactly as it would without this seam.
    ///
    /// It exists because the behavior it fakes cannot otherwise be produced:
    /// a write path that verifies itself by reading the committed row back is
    /// observationally identical to one that echoes its request, right up
    /// until a write silently fails to land — and the store is sealed by
    /// design, so no test can make a committed row disappear. Arming this is
    /// the only way to reach the branch the verification exists for, and
    /// therefore the only way a regression test can fail when someone removes
    /// it. See [`WriteVerificationFault`].
    ///
    /// `pub` is forced rather than chosen: the only caller is an integration
    /// test under `tests/`, which compiles as its own crate, so neither
    /// `#[cfg(test)]` nor `pub(crate)` is visible to it. The reader half stays
    /// `pub(crate)` because it has no such constraint. If a second seam ever
    /// wants this treatment, move both behind a `test-support` Cargo feature
    /// and let the compiler enforce what this doc comment currently asserts —
    /// not worth the feature plumbing for one.
    pub fn set_write_verification_fault(&self, fault: Option<WriteVerificationFault>) {
        let mut guard = self
            .write_verification_fault
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = fault;
    }

    /// The armed fault, if any.
    fn write_verification_fault(&self) -> Option<WriteVerificationFault> {
        *self
            .write_verification_fault
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Read a schema node back for post-commit verification, honoring an armed
    /// [`WriteVerificationFault`].
    ///
    /// Identical to [`Self::get_schema_node`] in production, where no fault is
    /// ever armed. Both fault variants report the schema as absent here — they
    /// differ only in what [`Self::get_node_verifying`] then says about the raw
    /// row, which is precisely the distinction the caller has to draw.
    pub(crate) async fn get_schema_node_verifying(
        &self,
        id: &str,
    ) -> Result<Option<crate::models::SchemaNode>, NodeServiceError> {
        match self.write_verification_fault() {
            Some(_) => Ok(None),
            None => self.get_schema_node(id).await,
        }
    }

    /// Read a raw node back for post-commit verification, honoring an armed
    /// [`WriteVerificationFault`].
    ///
    /// Identical to [`Self::get_node`] in production. Under
    /// [`WriteVerificationFault::ReportMissing`] the row reads as gone, so a
    /// caller distinguishing "absent" from "present but unparseable" concludes
    /// the former; under [`WriteVerificationFault::ReportUnparseable`] the real
    /// row is returned, so it concludes the latter.
    pub(crate) async fn get_node_verifying(
        &self,
        id: &str,
    ) -> Result<Option<crate::models::Node>, NodeServiceError> {
        match self.write_verification_fault() {
            Some(WriteVerificationFault::ReportMissing) => Ok(None),
            _ => self.get_node(id).await,
        }
    }

    /// Begin batched event emission for bulk operations.
    ///
    /// While the returned `BatchEmitGuard` is live, domain events from the store
    /// notifier are coalesced per node (see [`coalesce_envelopes`]) instead of being broadcast
    /// individually. When the guard drops, one event per modified node is flushed to
    /// the broadcast channel.
    ///
    /// Use this around any bulk operation that touches many nodes in a short window
    /// (e.g. embedding updates, batch imports, collection rebuilds). Single writes
    /// and ai-chat turn completions should NOT use this — they rely on immediate
    /// emission.
    ///
    /// Any number of guards may be open at once, in one task or several.
    /// Each has its own batch: an event joins the most recent batch opened
    /// by the task that emits it, or — from a task with none — the most
    /// recently opened batch of all, and each guard flushes only its own.
    pub fn begin_batch_emit(&self) -> BatchEmitGuard {
        let token = self
            .batch_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .open(Emitter::current());
        BatchEmitGuard {
            state: Arc::clone(&self.batch_state),
            token,
            tx: self.event_tx.clone(),
            filtered_tx: self.origin_filtered_event_tx.clone(),
            excluded_event_origin: Arc::clone(&self.excluded_event_origin),
            emitted_tx: self.emitted_event_tx.clone(),
        }
    }

    /// Emit a domain event to all subscribers (wraps in EventEnvelope)
    ///
    /// Internal helper for emitting events after successful operations.
    /// Wraps the event in an EventEnvelope with this instance's client_id
    /// and execution_context as metadata.
    ///
    /// For a write made OUTSIDE any transaction: when a `BatchEmitGuard` is
    /// open, a node-keyed event is buffered (coalesced per node_id; see
    /// [`BatchState::route`]) instead of broadcast immediately. Code inside
    /// [`Self::with_transaction`] must use [`Self::emit_event_in_tx`]
    /// instead, so the event waits for the commit.
    pub(crate) fn emit_event(&self, event: DomainEvent) {
        debug_assert!(
            IN_TRANSACTION.try_with(|_| ()).is_err(),
            "emit_event called inside a transaction; use emit_event_in_tx"
        );
        let event = self.emitted(event);
        let unbatched = self
            .batch_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .route(event);
        if let Some(event) = unbatched {
            flush_events(
                [event],
                &self.event_tx,
                &self.origin_filtered_event_tx,
                &self.excluded_event_origin,
                &self.emitted_event_tx,
            );
        }
    }

    /// Emit a domain event for a write made inside `tx`: buffered on `tx`
    /// and published only if it commits (ADR-069 §2).
    pub(crate) fn emit_event_in_tx(&self, tx: &NodeServiceTx<'_>, event: DomainEvent) {
        tx.buffer_event(self.emitted(event));
    }

    /// Wrap `event` with this instance's client id and execution context,
    /// beside its write context. A write that is not an approval's own ends
    /// the remote-tool approval of the node here, as the write is reported,
    /// not when a subscriber gets to it (see `crate::tool_approvals`).
    fn emitted(&self, event: DomainEvent) -> EmittedEvent {
        let scope = self.approval_scope();
        let is_schema = |node_type: &str| crate::models::CoreNodeType::Schema.is_exactly(node_type);
        match &event {
            // A schema's fields or what it extends can reach any tool.
            DomainEvent::NodeUpdated {
                node_id: id,
                node_type,
                ..
            }
            | DomainEvent::NodeDeleted { id, node_type }
            | DomainEvent::NodeCreated {
                node_id: id,
                node_type,
            } if is_schema(node_type) => {
                crate::tool_approvals::forget_scope(&scope, id);
            }
            DomainEvent::NodeDeleted { id, .. } => crate::tool_approvals::forget(&scope, id),
            DomainEvent::NodeCreated { node_id, .. } => {
                crate::tool_approvals::forget(&scope, node_id)
            }
            // The approval's own write consumes its pending record; any other
            // update ends the record.
            DomainEvent::NodeUpdated { node, .. } => {
                crate::tool_approvals::reported_update(&scope, node)
            }
            _ => {}
        }
        EmittedEvent {
            envelope: crate::db::events::EventEnvelope {
                event,
                metadata: crate::db::events::EventMetadata {
                    source_client_id: self.client_id.clone(),
                    playbook_context: self.execution_context.clone(),
                },
            },
            write_context: self.write_context,
        }
    }
}

/// The remote-tool approvals of this database (see `crate::tool_approvals`).
impl NodeService {
    /// This database's name in the approval records: its file's path.
    pub fn approval_scope(&self) -> String {
        self.store.approval_scope()
    }

    /// Writes `update` to `node_id` with `expected_version` as the approval
    /// `tag` of it: opens a pending record, makes the write as the approval's
    /// own (so its reported update, and only that, makes the record live), and
    /// takes the record back if the write fails or this is dropped before it
    /// lands. `program_sha256` is the program file's content the approval pins.
    /// Nothing else opens a record: an approval written any other way is not
    /// in effect.
    pub async fn write_tool_approval(
        &self,
        node_id: &str,
        expected_version: i64,
        update: NodeUpdate,
        tag: &str,
        program_sha256: Option<String>,
    ) -> Result<Node, NodeServiceError> {
        let scope = self.approval_scope();
        let pending = crate::tool_approvals::begin(&scope, node_id, tag, program_sha256);
        let written = crate::tool_approvals::as_own_write(
            &scope,
            node_id,
            self.update_node(node_id, expected_version, update),
        )
        .await;
        if written.is_ok() {
            pending.landed();
        }
        written
    }

    /// The approval `tag` of `node`, as stored now, if it is still in effect.
    pub fn live_tool_approval(
        &self,
        node: &Node,
        tag: &str,
    ) -> Option<crate::tool_approvals::Issued> {
        crate::tool_approvals::live(&self.approval_scope(), node, tag)
    }

    /// Whether `node_id` has an approval record in this database.
    pub fn tool_approval_recorded(&self, node_id: &str) -> bool {
        crate::tool_approvals::recorded(&self.approval_scope(), node_id)
    }
}

/// Whether `node_type`'s behavior can ever produce embeddable content (probed
/// with non-empty content). Shared by [`NodeService::is_embeddable_type`] and the
/// static spawned-task embedding path so both agree which types are embeddable
/// vs. non-embeddable containers (e.g. `date` pages).
pub(crate) fn behavior_is_embeddable(
    behaviors: &crate::behaviors::NodeBehaviorRegistry,
    chain: &[String],
) -> bool {
    // Resolved through the type's chain: a subtype is embedded exactly when
    // the type it extends is.
    let behavior = behaviors.resolve(chain);
    let node_type = chain.first().map(String::as_str).unwrap_or_default();
    // Probe with non-empty content to see if the behavior can ever return Some.
    let probe = Node {
        id: "probe".to_string(),
        node_type: node_type.to_string(),
        content: "probe content".to_string(),
        version: 1,
        properties: serde_json::json!({}),
        mentions: vec![],
        mentioned_in: vec![],
        created_at: chrono::Utc::now(),
        modified_at: chrono::Utc::now(),
        title: None,
        lifecycle_status: "active".to_string(),
    };
    behavior.get_embeddable_content(&probe).is_some()
}

/// Result of checking node completeness against its schema's required relationships
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletenessResult {
    /// The node ID that was checked
    pub node_id: String,
    /// Whether all required relationships are satisfied
    pub is_complete: bool,
    /// Names of required relationships that are missing
    pub missing_relationships: Vec<String>,
}

/// Depth ceiling for the in-memory tree rebuild, measured in edges below the
/// root — the root itself sits at depth 0.
///
/// Aligned with the `WITH RECURSIVE` walk in `get_subtree_with_relationships`,
/// which seeds direct children at `depth = 1` and expands while
/// `s.depth < 100`, so the deepest row it emits is 100 edges below the root.
/// Rejecting at `depth > MAX_TREE_DEPTH` — not `>=` — is what keeps the two in
/// step: every subtree the SQL collector returns is one this builder accepts,
/// and only data beyond its reach (which therefore came from a cycle or a
/// corrupt relationship set) is refused.
const MAX_TREE_DEPTH: usize = 100;

/// Node-count ceiling for a single `GetChildrenTree` response.
///
/// `MAX_TREE_DEPTH` bounds recursion but not breadth: a subtree with tens of
/// thousands of siblings under one parent is still within depth 1 while its
/// serialized JSON can exceed the gRPC message-size limit
/// (`nodespace_proto::MAX_MESSAGE_SIZE_BYTES`, currently 64 MiB). At an
/// average of a few hundred bytes to a few KB per node once content and
/// properties are included, 20,000 nodes stays comfortably under that
/// ceiling for realistic documents while covering every legitimate one seen
/// in practice — the largest real subtrees are in the low thousands of
/// nodes. Checked before the tree is built so an oversized subtree fails
/// fast with an actionable error instead of a transport-level decode
/// failure.
///
/// This is a heuristic node-count cap, not a guaranteed byte ceiling: a
/// per-node `content`/`properties` size is not itself bounded, so a
/// pathological document with 20,000 unusually large nodes could in
/// principle still exceed the message-size limit even under this cap. That
/// residual case is accepted deliberately — typical nodes are short
/// text/task fragments — rather than adding an unbounded byte-accumulation
/// pass over every node just to guard against it.
const MAX_TREE_NODES: usize = 20_000;

/// Recursively build a tree structure from flat node data
///
/// Converts flat node map and adjacency list into nested JSON tree. Every
/// child carries its stored sibling order key as `siblingOrder`, the key the
/// hierarchy events and placement replies name, so a client that loads a tree
/// can place a later change among the children it loaded.
///
/// The adjacency list is built from relationship rows fetched separately from
/// the depth-bounded SQL ID walk, so a `has_child` back-edge in that set is not
/// filtered upstream. Since a Rust stack overflow aborts the process rather
/// than unwinding, an unguarded walk of cyclic data would kill the daemon with
/// no error to surface. The depth ceiling and path-visited set below make a
/// malformed hierarchy a handled [`NodeServiceError::CorruptHierarchy`] instead
/// — an internal error, since the caller's request was valid and only a repair
/// of the stored graph can resolve it.
fn build_node_tree_recursive(
    node: &Node,
    node_map: &HashMap<String, Node>,
    adjacency_list: &HashMap<String, Vec<String>>,
    sibling_orders: &HashMap<String, f64>,
) -> Result<serde_json::Value, NodeServiceError> {
    build_node_tree_guarded(
        node,
        node_map,
        adjacency_list,
        sibling_orders,
        0,
        &mut HashSet::new(),
    )
}

/// Depth- and cycle-guarded body of [`build_node_tree_recursive`].
///
/// `visited` tracks the current root-to-node path — inserted on the way down,
/// removed on the way back up — so it rejects a genuine cycle without rejecting
/// a node legitimately reachable through two sibling branches.
fn build_node_tree_guarded(
    node: &Node,
    node_map: &HashMap<String, Node>,
    adjacency_list: &HashMap<String, Vec<String>>,
    sibling_orders: &HashMap<String, f64>,
    depth: usize,
    visited: &mut HashSet<String>,
) -> Result<serde_json::Value, NodeServiceError> {
    // Both guards log before returning: the error reaches the user as a failed
    // page open, which says nothing about *where* the bad edge is. These lines
    // are the only server-side record that the stored graph is corrupt.
    if depth > MAX_TREE_DEPTH {
        tracing::warn!(
            node_id = %node.id,
            depth,
            max_depth = MAX_TREE_DEPTH,
            "Hierarchy exceeds the maximum tree depth; refusing to build the subtree"
        );
        return Err(NodeServiceError::corrupt_hierarchy(format!(
            "maximum tree depth ({}) exceeded at node '{}'",
            MAX_TREE_DEPTH, node.id
        )));
    }
    if !visited.insert(node.id.clone()) {
        tracing::warn!(
            node_id = %node.id,
            depth,
            "Cyclic has_child edge in stored hierarchy; refusing to build the subtree"
        );
        return Err(NodeServiceError::corrupt_hierarchy(format!(
            "node '{}' appears more than once on the same branch",
            node.id
        )));
    }

    // The same typed, flattened shape (plus nodespace:// URI) every other
    // wire read returns, so a node reaches the frontend in one shape whether
    // it arrived by a single fetch or inside a tree.
    let mut json = crate::models::node_to_typed_value(node.clone())
        .map_err(NodeServiceError::serialization_error)?;

    // Build children array (always present, even if empty for consistency)
    let mut children: Vec<serde_json::Value> = Vec::new();
    if let Some(children_ids) = adjacency_list.get(&node.id) {
        for child_id in children_ids {
            if let Some(child_node) = node_map.get(child_id) {
                let mut child = build_node_tree_guarded(
                    child_node,
                    node_map,
                    adjacency_list,
                    sibling_orders,
                    depth + 1,
                    visited,
                )?;
                if let (Some(order), Some(obj)) =
                    (sibling_orders.get(child_id), child.as_object_mut())
                {
                    obj.insert("siblingOrder".to_string(), serde_json::json!(order));
                }
                children.push(child);
            }
        }
    }

    visited.remove(&node.id);

    if let Some(obj) = json.as_object_mut() {
        obj.insert("children".to_string(), serde_json::Value::Array(children));
    }

    Ok(json)
}

/// NodeAccessor implementation for NodeService
///
/// Delegates to existing NodeService methods, ensuring all business rules
/// (mentions, etc.) apply when behaviors fetch related nodes.
#[async_trait]
impl NodeAccessor for NodeService {
    async fn get_node(&self, id: &str) -> Result<Option<Node>, NodeServiceError> {
        // Delegate to NodeService's existing get_node (includes mentions, etc.)
        NodeService::get_node(self, id).await
    }

    async fn get_children(&self, parent_id: &str) -> Result<Vec<Node>, NodeServiceError> {
        // Delegate to NodeService's existing get_children (edge-based, sorted by fractional order)
        NodeService::get_children(self, parent_id).await
    }

    async fn get_nodes(&self, ids: &[&str]) -> Result<Vec<Node>, NodeServiceError> {
        // Delegate to store's batch fetch, converting &str -> String for the store API
        let id_strings: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
        let node_map = self
            .store
            .get_nodes_by_ids(&id_strings)
            .await
            .map_err(NodeServiceError::from_store)?;
        Ok(node_map.into_values().collect())
    }

    async fn access_boundaries_under(
        &self,
        root_id: &str,
    ) -> Result<std::collections::HashSet<String>, NodeServiceError> {
        self.store
            .access_boundaries_under(root_id)
            .await
            .map_err(NodeServiceError::from_store)
    }

    async fn type_chain(&self, node_type: &str) -> Result<Vec<String>, NodeServiceError> {
        self.store
            .type_chain(node_type)
            .await
            .map_err(NodeServiceError::from_store)
    }

    fn behavior_registry(&self) -> &NodeBehaviorRegistry {
        &self.behaviors
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::SqliteStore;
    use crate::models::SkillFields;
    use nodespace_test_builders::TaskProps;

    /// A UUID derived from a readable name, for a test that creates many
    /// nodes and needs to name them again.
    fn test_id(name: &str) -> String {
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes()).to_string()
    }
    use crate::InsertPosition;
    use serde_json::json;
    use tempfile::TempDir;

    async fn create_test_service() -> (NodeService, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        let mut store = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let service = NodeService::new(&mut store).await.unwrap();
        (service, temp_dir)
    }

    /// A retype inside a transaction is checked against what that transaction
    /// has written. A type that needs a parent has no database rule behind
    /// it, so a check that read committed state would pass a node the
    /// transaction had just moved to the root, and refuse one it had just
    /// placed under a qualifying parent.
    #[tokio::test]
    async fn a_retype_in_a_transaction_sees_the_transactions_own_moves() {
        let (service, _temp) = create_test_service().await;
        let shared = Arc::new(service.clone());
        for schema in [
            json!({ "name": "Thread", "fields": [] }),
            json!({
                "name": "Reply",
                "fields": [],
                "parent": { "rule": "must_have_parent_of", "types": ["thread"] }
            }),
        ] {
            crate::schema::handle_create_schema(&shared, schema)
                .await
                .unwrap();
        }
        let text = |content: &str| Node::new("text".to_string(), content.to_string(), json!({}));
        let thread = service
            .create_node(Node::new(
                "thread".to_string(),
                "General".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let under_thread = service.create_node(text("under the thread")).await.unwrap();
        service
            .move_node_unchecked(
                &under_thread,
                Some(&thread),
                crate::services::InsertPosition::End,
            )
            .await
            .unwrap();
        let at_root = service.create_node(text("at the root")).await.unwrap();

        let retype_after_move = |node_id: String, new_parent: Option<String>| {
            let service = service.clone();
            async move {
                let in_tx = service.clone();
                service
                    .with_transaction(move |tx| {
                        Box::pin(async move {
                            SqliteStore::move_node_in_tx(
                                tx.store_tx(),
                                &node_id,
                                new_parent.as_deref(),
                                None,
                            )
                            .await
                            .map_err(NodeServiceError::from_store)?;
                            in_tx
                                .update_node_in_tx(
                                    tx,
                                    &node_id,
                                    NodeUpdate::new().with_node_type("reply".to_string()),
                                )
                                .await
                                .map(|_| ())
                        })
                    })
                    .await
            }
        };

        // Moved to the root, then retyped: committed state still shows the
        // thread above it.
        let refused = retype_after_move(under_thread.clone(), None).await;
        assert!(
            matches!(&refused, Err(NodeServiceError::TreeInvariantViolation(v))
                if v.rule == crate::db::TreeInvariantRule::ParentRequired),
            "{refused:?}"
        );
        assert_eq!(
            service
                .get_parent(&under_thread)
                .await
                .unwrap()
                .map(|p| p.id),
            Some(thread.clone()),
            "the refused transaction rolled its move back"
        );

        // Moved under a thread, then retyped: committed state shows a root.
        retype_after_move(at_root.clone(), Some(thread.clone()))
            .await
            .expect("a reply under a thread is allowed");
        assert_eq!(
            service.get_node(&at_root).await.unwrap().unwrap().node_type,
            "reply"
        );
    }

    /// @mention autocomplete offers date pages (a date link is a real mention)
    /// but not schemas (a type is not something to mention), though both are
    /// titled.
    #[tokio::test]
    async fn mention_autocomplete_offers_dates_but_not_schemas() {
        let (service, _t) = create_test_service().await;
        service.ensure_date_exists("2026-09-23").await.unwrap();

        let dates = service.mention_autocomplete("2026-09", None).await.unwrap();
        assert!(dates.iter().any(|n| n.id == "2026-09-23"), "{dates:?}");

        let types = service.mention_autocomplete("task", None).await.unwrap();
        assert!(
            types.iter().all(|n| n.node_type != "schema"),
            "a schema must not be offered as a mention: {types:?}"
        );
    }

    /// Single-node creation and bulk hierarchy insert title a node identically,
    /// for every core type as a root and as a child — both go through
    /// `derive_title`, and this pins that no path grows a rule of its own.
    /// Also pins the decided values: templated types interpolate, `task`, its
    /// subtype `issue` and `collection` are titled at any depth, every other type (`date`,
    /// `schema` and `checkbox` included) is titled by its content as a root
    /// and untitled as a child.
    #[tokio::test]
    async fn title_rule_agrees_across_write_paths_for_every_core_type() {
        let (service, _t) = create_test_service().await;

        let mut types: std::collections::BTreeSet<String> =
            service.behaviors.get_all_types().into_iter().collect();
        types.extend(
            crate::models::core_schemas::get_core_schemas()
                .into_iter()
                .map(|s| s.envelope.id),
        );

        for node_type in &types {
            let properties = json!({ "person": { "first_name": "Ada", "last_name": "Lovelace" } });
            // A templated type rejects content — its name is its template fields.
            let templated = service
                .title_schema(node_type)
                .await
                .is_some_and(|s| s.title_template.is_some());
            let content = if templated { "" } else { "**Some** name" };
            let node = Node::new(node_type.clone(), content.to_string(), properties);
            for is_root in [true, false] {
                let single = service.compute_title(&node, Some(is_root)).await.unwrap();
                let parent = (!is_root).then(|| "parent".to_string());
                let bulk = service
                    .with_titles(vec![(
                        node.id.clone(),
                        node.node_type.clone(),
                        node.content.clone(),
                        parent,
                        0.0,
                        node.properties.clone(),
                    )])
                    .await
                    .unwrap()
                    .remove(0)
                    .6;
                assert_eq!(
                    single, bulk,
                    "{node_type} (root: {is_root}): single-node and bulk titles disagree"
                );

                let expected = match node_type.as_str() {
                    "person" => Some("Ada Lovelace".to_string()),
                    "task" | "issue" | "collection" => Some("Some name".to_string()),
                    _ if is_root => Some("Some name".to_string()),
                    _ => None,
                };
                assert_eq!(single, expected, "{node_type} (root: {is_root})");
            }
        }
    }

    // ========================================================================
    // Protection-level guard on the two schema-field mutation primitives.
    //
    // `handle_update_schema` (packages/core/src/schema/mod.rs) is the only
    // production caller of either method below, and it rejects a protected
    // field before reaching them — but the guard belongs here too, at the
    // primitive itself, so a future second caller can't reintroduce the
    // bypass by skipping that upstream check.
    // ========================================================================

    #[tokio::test]
    async fn rename_schema_field_rejects_core_protected_field() {
        let (svc, _tmp) = create_test_service().await;

        let result = svc.rename_schema_field("task", "status", "state").await;

        let err = result
            .expect_err("renaming a Core-protected field must be rejected")
            .to_string();
        assert!(
            err.contains("status") && err.contains("core"),
            "error should name the field and its protection level: {err}"
        );

        let schema = svc
            .get_schema_node("task")
            .await
            .unwrap()
            .expect("core task schema should exist");
        assert!(
            schema.fields.iter().any(|f| f.name == "status"),
            "status must survive a rejected rename"
        );
    }

    #[tokio::test]
    async fn rename_schema_field_allows_user_protected_field_on_core_schema() {
        let (svc, _tmp) = create_test_service().await;

        // "priority" is User-protected on the core "task" schema — the guard
        // is field-level, not schema-level, so this must still succeed.
        let result = svc.rename_schema_field("task", "priority", "urgency").await;
        assert!(
            result.is_ok(),
            "renaming a User-protected field must still succeed: {result:?}"
        );

        let schema = svc.get_schema_node("task").await.unwrap().unwrap();
        assert!(schema.fields.iter().any(|f| f.name == "urgency"));
        assert!(!schema.fields.iter().any(|f| f.name == "priority"));
    }

    // ========================================================================
    // ADR-078 extends-chain awareness on `NodeService::rename_schema_field`
    // itself — the data migration must reach descendant instances (they
    // store the renamed field under the SAME ancestor-owned bucket key), and
    // the destination-collision check must consult the chain-merged
    // effective field set, not just this schema's own `fields`.
    // ========================================================================

    #[tokio::test]
    async fn rename_schema_field_migrates_descendant_instances_via_extends_chain() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (svc, _tmp) = create_test_service().await;
        let svc = Arc::new(svc);

        crate::schema::handle_create_schema(
            &svc,
            json!({
                "name": "Ticket",
                "fields": [
                    { "name": "priority", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("ticket schema creation failed");

        crate::schema::handle_create_schema(
            &svc,
            json!({
                "name": "Bug",
                "extends": "ticket",
                "fields": [
                    { "name": "severity", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("bug schema creation failed");

        // Flat input properties — `bucket_properties_by_owner` sorts
        // `priority` into the inherited `ticket` bucket and `severity` into
        // `bug`'s own, resolving the full extends chain (not just `bug`'s
        // own schema) exactly as a real create does.
        let bug_id = svc
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "bug".to_string(),
                content: "A bug".to_string(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: json!({ "priority": "high", "severity": "critical" }),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        // The rename targets the ANCESTOR schema ("ticket"), not "bug" —
        // before this fix, the migration only touched rows with
        // `node_type = 'ticket'` literally, leaving every `bug` instance's
        // `ticket` bucket carrying the orphaned old key.
        let affected = svc
            .rename_schema_field("ticket", "priority", "urgency")
            .await
            .expect("rename should succeed");
        assert_eq!(
            affected, 1,
            "the bug instance inheriting `ticket.priority` must be migrated too"
        );

        let bug_node = svc.get_node(&bug_id).await.unwrap().unwrap();
        let ticket_bucket = bug_node
            .properties
            .get("ticket")
            .expect("ticket bucket should still exist on the bug instance");
        assert_eq!(
            ticket_bucket.get("urgency").and_then(|v| v.as_str()),
            Some("high"),
            "value should have moved to the new key under the inherited bucket: {ticket_bucket:?}"
        );
        assert!(
            ticket_bucket.get("priority").is_none(),
            "old key must not be left orphaned in the inherited bucket: {ticket_bucket:?}"
        );

        let bug_schema = svc.get_schema_node("bug").await.unwrap().unwrap();
        assert!(
            bug_schema.fields.iter().any(|f| f.name == "severity"),
            "bug's own field must be untouched by an ancestor's rename"
        );

        // The ancestor's own schema definition must be rewritten too — the
        // presence of a live descendant must not short-circuit Step 2 of
        // `rename_schema_field` any more than it short-circuits Step 1's
        // data migration.
        let ticket_schema = svc.get_schema_node("ticket").await.unwrap().unwrap();
        assert!(
            ticket_schema.fields.iter().any(|f| f.name == "urgency"),
            "ticket's own schema definition must be renamed too: {:?}",
            ticket_schema.fields
        );
        assert!(
            !ticket_schema.fields.iter().any(|f| f.name == "priority"),
            "old field name must not survive in ticket's own schema definition: {:?}",
            ticket_schema.fields
        );
    }

    /// A migrated instance's `version` is bumped, so a client holding a
    /// pre-rename copy fails its optimistic-concurrency check instead of
    /// passing it and writing the old field key back over the migration.
    #[tokio::test]
    async fn rename_schema_field_bumps_version_so_stale_writes_conflict() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (svc, _tmp) = create_test_service().await;
        let svc = Arc::new(svc);

        crate::schema::handle_create_schema(
            &svc,
            json!({
                "name": "Ticket",
                "fields": [
                    { "name": "priority", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("ticket schema creation failed");

        let ticket_id = svc
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "ticket".to_string(),
                content: "A ticket".to_string(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: json!({ "priority": "high" }),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let stale = svc.get_node(&ticket_id).await.unwrap().unwrap();

        svc.rename_schema_field("ticket", "priority", "urgency")
            .await
            .expect("rename should succeed");

        let migrated = svc.get_node(&ticket_id).await.unwrap().unwrap();
        assert_eq!(
            migrated.version,
            stale.version + 1,
            "the data migration must bump the migrated row's version"
        );

        let result = svc
            .update_node(
                &ticket_id,
                stale.version,
                // A write that overwrites the migrated field from the read
                // taken before the rename: it must conflict, not land.
                crate::models::NodeUpdate {
                    properties: Some(json!({ "ticket": { "urgency": "low" } })),
                    ..Default::default()
                },
            )
            .await;
        assert!(
            matches!(result, Err(NodeServiceError::VersionConflict { .. })),
            "a write against the pre-rename version must conflict: {result:?}"
        );

        let after = svc.get_node(&ticket_id).await.unwrap().unwrap();
        assert!(
            after.properties["ticket"].get("priority").is_none(),
            "the stale payload must not have revived the old key: {:?}",
            after.properties
        );
        assert_eq!(
            after.properties["ticket"]["urgency"], "high",
            "the stale write must not have replaced the migrated value: {:?}",
            after.properties
        );
    }

    #[tokio::test]
    async fn rename_schema_field_rejects_destination_colliding_with_inherited_field() {
        let (svc, _tmp) = create_test_service().await;
        let svc = Arc::new(svc);

        crate::schema::handle_create_schema(
            &svc,
            json!({
                "name": "Ticket",
                "fields": [
                    { "name": "state", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("ticket schema creation failed");

        crate::schema::handle_create_schema(
            &svc,
            json!({
                "name": "Bug",
                "extends": "ticket",
                "fields": [
                    { "name": "notes", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("bug schema creation failed");

        // Called directly on the primitive (not through `handle_update_schema`,
        // which has its own earlier ancestor-chain check) — the guard belongs
        // at `rename_schema_field` itself too, same rationale as the
        // protection-level tests above.
        let result = svc.rename_schema_field("bug", "notes", "state").await;
        let err = result.expect_err(
            "renaming to a name an ancestor already declares must be rejected, not silently \
             shadow the inherited field",
        );
        let msg = err.to_string();
        assert!(
            msg.contains("state") && msg.contains("ticket"),
            "error should name the colliding destination and its declaring schema: {msg}"
        );

        // No partial write: the field must still exist under its original name.
        let bug_schema = svc.get_schema_node("bug").await.unwrap().unwrap();
        assert!(
            bug_schema.fields.iter().any(|f| f.name == "notes"),
            "field should still be named 'notes' after the rejected rename: {:?}",
            bug_schema.fields
        );
    }

    #[tokio::test]
    async fn rename_schema_field_rejects_destination_colliding_with_a_descendants_own_field() {
        let (svc, _tmp) = create_test_service().await;
        let svc = Arc::new(svc);

        crate::schema::handle_create_schema(
            &svc,
            json!({
                "name": "Ticket",
                "fields": [
                    { "name": "priority", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("ticket schema creation failed");

        crate::schema::handle_create_schema(
            &svc,
            json!({
                "name": "Bug",
                "extends": "ticket",
                "fields": [
                    { "name": "severity", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("bug schema creation failed");

        // The rename targets the ANCESTOR ("ticket"), and the colliding name
        // ("severity") is a DESCENDANT's ("bug") own field — the opposite
        // direction from `..._colliding_with_inherited_field` above. Without
        // this check, the data migration (which does walk the descendant
        // closure) would rekey every bug instance's inherited `ticket`
        // bucket to `severity`, permanently shadowed by that same instance's
        // own `bug.severity` in every effective-field view.
        let result = svc
            .rename_schema_field("ticket", "priority", "severity")
            .await;
        let err = result.expect_err(
            "renaming an ancestor field to a name a descendant already declares as its own must \
             be rejected, not silently shadow the freshly-renamed ancestor field",
        );
        let msg = err.to_string();
        assert!(
            msg.contains("severity") && msg.contains("bug"),
            "error should name the colliding destination and the descendant that declares it: {msg}"
        );

        // No partial write: the field must still exist under its original name.
        let ticket_schema = svc.get_schema_node("ticket").await.unwrap().unwrap();
        assert!(
            ticket_schema.fields.iter().any(|f| f.name == "priority"),
            "field should still be named 'priority' after the rejected rename: {:?}",
            ticket_schema.fields
        );
    }

    #[tokio::test]
    async fn update_schema_field_friendly_name_rejects_core_protected_field() {
        let (svc, _tmp) = create_test_service().await;

        let result = svc
            .update_schema_field_friendly_name("task", "status", "State")
            .await;

        let err = result
            .expect_err("relabeling a Core-protected field must be rejected")
            .to_string();
        assert!(
            err.contains("status") && err.contains("core"),
            "error should name the field and its protection level: {err}"
        );

        let schema = svc.get_schema_node("task").await.unwrap().unwrap();
        let status_field = schema.fields.iter().find(|f| f.name == "status").unwrap();
        assert_eq!(
            status_field.friendly_name, "Status",
            "friendly_name must be unchanged by a rejected relabel"
        );
    }

    /// ADR-059 §6/§7: embedding aggregation never spans an access boundary — the
    /// boundary is made UNREACHABLE BY CONSTRUCTION (the root-only `member_of`
    /// constraint of §2 + the embeddable-type list), NOT filtered at aggregation
    /// time. This pins both load-bearing invariants so a regression (or the
    /// rejected "filter at runtime" alternative) can't silently reopen the leak:
    ///   1. `get_aggregated_content` walks `has_child` only, so content filed into a
    ///      collection via `member_of` never enters an unrelated root's vector.
    ///   2. §2 forbids an embeddable `has_child` descendant from holding a
    ///      `member_of` edge, so a boundary cannot appear inside an embeddable
    ///      root's aggregate.
    #[tokio::test]
    async fn embedding_aggregation_never_spans_an_access_boundary_adr059() {
        use crate::behaviors::{NodeBehavior, TextNodeBehavior};
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (svc, _tmp) = create_test_service().await;

        // A collection with a member ROOT holding its own content (filed via
        // member_of — the only legal way, per §2).
        svc.create_node_with_parent(CreateNodeParams {
            id: Some("11111111-1111-1111-1111-1111111111c1".into()),
            node_type: "collection".into(),
            content: "Filed Collection".into(),
            parent_id: None,
            position: InsertPositionOwned::End,
            properties: serde_json::json!({}),
            lifecycle_status: None,
        })
        .await
        .unwrap();
        svc.create_node_with_parent(CreateNodeParams {
            id: Some("11111111-1111-1111-1111-1111111111c2".into()),
            node_type: "text".into(),
            content: "FILED_ROOT_TEXT".into(),
            parent_id: None,
            position: InsertPositionOwned::End,
            properties: serde_json::json!({}),
            lifecycle_status: None,
        })
        .await
        .unwrap();
        svc.store()
            .add_to_collection(
                "11111111-1111-1111-1111-1111111111c2",
                "11111111-1111-1111-1111-1111111111c1",
                &serde_json::json!({}),
            )
            .await
            .expect("a ROOT node may be filed into a collection");

        // A separate, unfiled embeddable root with a has_child child.
        svc.create_node_with_parent(CreateNodeParams {
            id: Some("11111111-1111-1111-1111-1111111111c3".into()),
            node_type: "text".into(),
            content: "OPEN_ROOT_TEXT".into(),
            parent_id: None,
            position: InsertPositionOwned::End,
            properties: serde_json::json!({}),
            lifecycle_status: None,
        })
        .await
        .unwrap();
        svc.create_node_with_parent(CreateNodeParams {
            id: Some("11111111-1111-1111-1111-1111111111c4".into()),
            node_type: "text".into(),
            content: "OPEN_CHILD_TEXT".into(),
            parent_id: Some("11111111-1111-1111-1111-1111111111c3".into()),
            position: InsertPositionOwned::End,
            properties: serde_json::json!({}),
            lifecycle_status: None,
        })
        .await
        .unwrap();

        // (1) The unfiled root's aggregate includes its own has_child subtree,
        // and NEVER the collection's member_of content.
        let root = svc
            .get_node("11111111-1111-1111-1111-1111111111c3")
            .await
            .unwrap()
            .unwrap();
        let aggregated = TextNodeBehavior
            .get_aggregated_content(&root, &svc)
            .await
            .unwrap_or_default();
        assert!(
            aggregated.contains("OPEN_CHILD_TEXT"),
            "aggregate must include the root's own has_child subtree"
        );
        assert!(
            !aggregated.contains("FILED_ROOT_TEXT"),
            "aggregate must NOT include another root's content reached through member_of (ADR-059 §7)"
        );

        // (2) §2: an embeddable has_child descendant cannot be filed into a
        // collection of its own, so a boundary can never form inside an aggregate.
        svc.create_node_with_parent(CreateNodeParams {
            id: Some("11111111-1111-1111-1111-1111111111c5".into()),
            node_type: "text".into(),
            content: "child2".into(),
            parent_id: Some("11111111-1111-1111-1111-1111111111c3".into()),
            position: InsertPositionOwned::End,
            properties: serde_json::json!({}),
            lifecycle_status: None,
        })
        .await
        .unwrap();
        let err = svc
            .store()
            .add_to_collection(
                "11111111-1111-1111-1111-1111111111c5",
                "11111111-1111-1111-1111-1111111111c1",
                &serde_json::json!({}),
            )
            .await;
        assert!(
            err.is_err(),
            "ADR-059 §2: a has_child descendant must be rejected from direct collection membership (member_of is root-only)"
        );
    }

    /// ADR-059 §7's defect path (ADR-083 §5): when root-only membership is
    /// bypassed, a non-person descendant holding a `member_of` edge is left out
    /// of its root's aggregate with its subtree, the violation is logged, and
    /// the descendant becomes its own embedding root, keeping its embedding.
    /// Nothing about the collection decides this. A person's `member_of` edge
    /// makes it a member, not filed content, so a person descendant and its
    /// notes stay in the root's aggregate.
    #[tokio::test]
    async fn access_boundary_descendant_is_excluded_and_rerooted_adr059() {
        use crate::behaviors::{NodeBehavior, TextNodeBehavior};
        use crate::services::{CreateNodeParams, InsertPositionOwned};
        use std::io::Write;
        use std::sync::Mutex;

        #[derive(Clone, Default)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        const COLL_A: &str = "22222222-2222-2222-2222-2222222222c1";
        const COLL_B: &str = "22222222-2222-2222-2222-2222222222c2";
        const ROOT: &str = "22222222-2222-2222-2222-2222222222a1";
        const DESC: &str = "22222222-2222-2222-2222-2222222222a2";
        const GRANDCHILD: &str = "22222222-2222-2222-2222-2222222222a3";
        const SIBLING: &str = "22222222-2222-2222-2222-2222222222a4";
        const FILED: &str = "22222222-2222-2222-2222-2222222222a5";
        const PERSON: &str = "22222222-2222-2222-2222-2222222222a6";
        const PERSON_NOTE: &str = "22222222-2222-2222-2222-2222222222a7";

        let (svc, _tmp) = create_test_service().await;
        let create = |id: &str, node_type: &str, content: &str, parent: Option<&str>| {
            svc.create_node_with_parent(CreateNodeParams {
                id: Some(id.into()),
                node_type: node_type.into(),
                content: content.into(),
                parent_id: parent.map(Into::into),
                position: InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
        };
        create(COLL_A, "collection", "A", None).await.unwrap();
        create(COLL_B, "collection", "B", None).await.unwrap();
        create(ROOT, "text", "ROOT_TEXT", None).await.unwrap();
        create(DESC, "text", "FILED_DESC_TEXT", Some(ROOT))
            .await
            .unwrap();
        create(GRANDCHILD, "text", "FILED_GRANDCHILD_TEXT", Some(DESC))
            .await
            .unwrap();
        create(SIBLING, "text", "SIBLING_TEXT", Some(ROOT))
            .await
            .unwrap();
        create(FILED, "text", "FILED_SECOND_TEXT", Some(ROOT))
            .await
            .unwrap();
        // A templated type (`person`) is named by its fields, not content.
        create(PERSON, "person", "", Some(ROOT)).await.unwrap();
        create(PERSON_NOTE, "text", "PERSON_NOTE_TEXT", Some(PERSON))
            .await
            .unwrap();

        // The violating shape: `member_of` edges on has_child descendants,
        // written directly so `assert_may_gain_parent` never sees them. Two
        // different collections, neither with any properties; and a person
        // member, which is not a violation.
        for (member, collection) in [(DESC, COLL_A), (FILED, COLL_B), (PERSON, COLL_A)] {
            svc.store()
                .write()
                .await
                .execute(
                    "INSERT INTO relationship (id, in_node, out_node, relationship_type, properties, version, created_at, modified_at) \
                     VALUES (?1, ?2, ?3, 'member_of', '{}', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    libsql::params![uuid::Uuid::new_v4().to_string(), member, collection],
                )
                .await
                .unwrap();
        }

        let root = svc.get_node(ROOT).await.unwrap().unwrap();
        let logs = Capture::default();
        let aggregated = {
            let sink = logs.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || sink.clone())
                .with_ansi(false)
                .finish();
            let _guard = tracing::subscriber::set_default(subscriber);
            TextNodeBehavior
                .get_aggregated_content(&root, &svc)
                .await
                .unwrap_or_default()
        };

        // Each filed descendant and its subtree stay out of the root's vector;
        // unfiled content, and a person member's notes, stay in.
        assert!(aggregated.contains("SIBLING_TEXT"), "{aggregated}");
        assert!(aggregated.contains("PERSON_NOTE_TEXT"), "{aggregated}");
        assert!(!aggregated.contains("FILED_DESC_TEXT"), "{aggregated}");
        assert!(
            !aggregated.contains("FILED_GRANDCHILD_TEXT"),
            "{aggregated}"
        );
        assert!(!aggregated.contains("FILED_SECOND_TEXT"), "{aggregated}");

        // The defect is surfaced at error level, naming both nodes.
        let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        let defect = logs
            .lines()
            .find(|l| l.contains("ADR-059 §7 defect"))
            .unwrap_or_else(|| panic!("no defect logged:\n{logs}"));
        assert!(defect.contains("ERROR"), "{defect}");
        assert!(defect.contains(ROOT) && defect.contains(DESC), "{defect}");
        assert!(
            !logs.contains(&format!("descendant_id={PERSON}")),
            "a person member is not a defect:\n{logs}"
        );

        // Each filed descendant is its own embedding root, for itself and its
        // subtree; the person member and its notes keep the tree root.
        assert_eq!(svc.get_embedding_root_id(DESC).await.unwrap(), DESC);
        assert_eq!(svc.get_embedding_root_id(GRANDCHILD).await.unwrap(), DESC);
        assert_eq!(svc.get_embedding_root_id(FILED).await.unwrap(), FILED);
        assert_eq!(svc.get_embedding_root_id(SIBLING).await.unwrap(), ROOT);
        assert_eq!(svc.get_embedding_root_id(PERSON).await.unwrap(), ROOT);
        assert_eq!(svc.get_embedding_root_id(PERSON_NOTE).await.unwrap(), ROOT);

        // The rootness refresh keeps the re-rooted descendant's embedding and
        // still drops an ordinary child's. Checked by content hash: the
        // refresh re-queues the embedding root, and a fresh stale marker would
        // otherwise hide a deleted embedding.
        for id in [DESC, SIBLING] {
            svc.store()
                .upsert_embeddings(
                    id,
                    vec![crate::models::NewEmbedding::single_chunk(
                        id,
                        vec![0.5; 768],
                        "kept-hash",
                        1,
                        1,
                    )],
                    chrono::Utc::now(),
                )
                .await
                .unwrap();
            svc.refresh_for_rootness(id, false, None).await;
        }
        let kept = |id: &'static str| {
            let svc = &svc;
            async move {
                svc.store()
                    .get_embeddings(id)
                    .await
                    .unwrap()
                    .iter()
                    .any(|e| e.content_hash.as_deref() == Some("kept-hash"))
            }
        };
        assert!(kept(DESC).await, "re-rooted descendant keeps its embedding");
        assert!(
            !kept(SIBLING).await,
            "an ordinary child's embedding is dropped"
        );
    }

    /// ADR-059 §2: a collection is always a root. It nests through
    /// `member_of`, and it may have `has_child` children, but no write path
    /// can give it a parent: create, move, relationship create, a raw edge
    /// insert, or switching a child's type to `collection`.
    #[tokio::test]
    async fn collection_is_always_a_root_adr059() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (svc, _tmp) = create_test_service().await;
        let params = |id: &str, node_type: &str, parent: Option<&str>| CreateNodeParams {
            id: Some(id.into()),
            node_type: node_type.into(),
            content: format!("{node_type} {id}"),
            parent_id: parent.map(Into::into),
            position: InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };
        const TEXT_ROOT: &str = "44444444-4444-4444-4444-4444444444a1";
        const COLL: &str = "44444444-4444-4444-4444-4444444444c1";
        const COLL_CHILD: &str = "44444444-4444-4444-4444-4444444444a2";
        const NESTED: &str = "44444444-4444-4444-4444-4444444444c2";
        const TEXT_CHILD: &str = "44444444-4444-4444-4444-4444444444a3";

        svc.create_node_with_parent(params(TEXT_ROOT, "text", None))
            .await
            .unwrap();
        svc.create_node_with_parent(params(COLL, "collection", None))
            .await
            .unwrap();
        // A collection may have has_child children.
        svc.create_node_with_parent(params(COLL_CHILD, "text", Some(COLL)))
            .await
            .expect("a collection may have a text child");

        let is_refusal = |e: &NodeServiceError| {
            matches!(
                e,
                NodeServiceError::TreeInvariantViolation(v)
                    if v.rule == crate::db::TreeInvariantRule::MustBeRoot
            )
        };

        // Created under a parent.
        let err = svc
            .create_node_with_parent(params(NESTED, "collection", Some(TEXT_ROOT)))
            .await
            .expect_err("a collection cannot be created under a parent");
        assert!(is_refusal(&err), "{err:#}");

        // Moved under a parent.
        let err = svc
            .move_node_unchecked(COLL, Some(TEXT_ROOT), crate::services::InsertPosition::End)
            .await
            .expect_err("a collection cannot be moved under a parent");
        assert!(is_refusal(&err), "{err:#}");

        // Given a parent through the relationship API.
        let err = svc
            .create_relationship(TEXT_ROOT, "has_child", COLL, json!({}))
            .await
            .expect_err("a collection cannot gain a has_child parent");
        assert!(is_refusal(&err), "{err:#}");

        // Given a parent by a raw edge insert, bypassing every Rust check.
        let err = svc
            .store()
            .write()
            .await
            .execute(
                "INSERT INTO relationship (in_node, out_node, relationship_type, properties, version, created_at, modified_at) \
                 VALUES (?1, ?2, 'has_child', '{}', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                libsql::params![TEXT_ROOT, COLL],
            )
            .await
            .expect_err("the schema refuses a collection child edge");
        assert!(err.to_string().contains("must_be_root"), "{err}");

        // A child cannot become a collection.
        svc.create_node_with_parent(params(TEXT_CHILD, "text", Some(TEXT_ROOT)))
            .await
            .unwrap();
        let err = svc
            .store()
            .switch_node_type_atomic(TEXT_CHILD, "collection", json!({}), None)
            .await
            .expect_err("a child cannot become a collection");
        assert!(format!("{err:#}").contains("must_be_root"), "{err:#}");

        // Nothing above left a parent on a collection.
        assert!(svc.store().get_parent_id(COLL).await.unwrap().is_none());
        assert!(svc.store().get_node(NESTED).await.unwrap().is_none());
    }

    /// A retype ends the node's approval before the write that causes it: a
    /// retype the schema refuses (a child cannot become a collection) has
    /// already ended it, which a record ended only after a successful write
    /// would not have.
    #[tokio::test]
    async fn a_retype_ends_the_nodes_approval_before_its_write() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};
        use crate::tool_approvals as ta;

        let (svc, _tmp) = create_test_service().await;
        const ROOT: &str = "66666666-6666-6666-6666-6666666666a1";
        const CHILD: &str = "66666666-6666-6666-6666-6666666666a2";
        for (id, parent) in [(ROOT, None), (CHILD, Some(ROOT))] {
            svc.create_node_with_parent(CreateNodeParams {
                id: Some(id.into()),
                node_type: "text".into(),
                content: id.into(),
                parent_id: parent.map(Into::into),
                position: InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        }
        let scope = svc.approval_scope();
        let node = svc.store().get_node(CHILD).await.unwrap().unwrap();
        let pending = ta::begin(&scope, CHILD, "tag", None);
        ta::as_own_write(&scope, CHILD, async { ta::reported_update(&scope, &node) }).await;
        pending.landed();
        assert!(svc.tool_approval_recorded(CHILD));

        svc.store()
            .switch_node_type_atomic(CHILD, "collection", json!({}), None)
            .await
            .expect_err("a child cannot become a collection");

        assert!(
            !svc.tool_approval_recorded(CHILD),
            "the approval ended before the refused write"
        );
    }

    /// A schema node is always a root. It may have `has_child` children (its
    /// description), but no write path can give it a parent: create, move,
    /// relationship create, a raw edge insert, or switching a child's type to
    /// `schema`. Otherwise a subtree delete — e.g. `update_schema` replacing
    /// another schema's description — would cascade it away unguarded.
    #[tokio::test]
    async fn schema_is_always_a_root() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (svc, _tmp) = create_test_service().await;
        const TEXT_ROOT: &str = "55555555-5555-5555-5555-5555555555a1";
        const TEXT_CHILD: &str = "55555555-5555-5555-5555-5555555555a2";
        // Core schemas are seeded by `NodeService::new`.
        const CORE_SCHEMA: &str = "task";

        svc.create_node_with_parent(CreateNodeParams {
            id: Some(TEXT_ROOT.into()),
            node_type: "text".into(),
            content: "root".into(),
            parent_id: None,
            position: InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        })
        .await
        .unwrap();

        let is_refusal = |e: &NodeServiceError| {
            matches!(
                e,
                NodeServiceError::TreeInvariantViolation(v)
                    if v.rule == crate::db::TreeInvariantRule::MustBeRoot
            )
        };

        // Created under a parent.
        let err = svc
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "schema".into(),
                content: "Widget".into(),
                parent_id: Some(TEXT_ROOT.into()),
                position: InsertPositionOwned::End,
                properties: json!({"isCore": false, "schemaVersion": 1, "fields": []}),
                lifecycle_status: None,
            })
            .await
            .expect_err("a schema cannot be created under a parent");
        assert!(is_refusal(&err), "{err:#}");
        assert!(svc.get_node("widget").await.unwrap().is_none());

        // Created under a date: refused before the date container is
        // auto-created, so nothing is left behind.
        const DATE: &str = "2031-02-03";
        let err = svc
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "schema".into(),
                content: "Widget".into(),
                parent_id: Some(DATE.into()),
                position: InsertPositionOwned::End,
                properties: json!({"isCore": false, "schemaVersion": 1, "fields": []}),
                lifecycle_status: None,
            })
            .await
            .expect_err("a schema cannot be created under a date");
        assert!(is_refusal(&err), "{err:#}");
        // The store, not `get_node`, which synthesizes a virtual date node.
        assert!(svc.store().get_node(DATE).await.unwrap().is_none());

        // Created through the store's atomic child create.
        let err = svc
            .store()
            .create_child_node_atomic(TEXT_ROOT, "schema", "My Widget", json!({}), None)
            .await
            .expect_err("the store refuses a schema child");
        let violation = err
            .downcast_ref::<crate::db::TreeInvariantViolation>()
            .unwrap_or_else(|| panic!("expected a typed refusal, got {err:#}"));
        assert_eq!(violation.rule, crate::db::TreeInvariantRule::MustBeRoot);
        // Refused before the node was given an id.
        assert!(violation.node_id.is_none());

        // Moved under a parent.
        let err = svc
            .move_node_unchecked(
                CORE_SCHEMA,
                Some(TEXT_ROOT),
                crate::services::InsertPosition::End,
            )
            .await
            .expect_err("a schema cannot be moved under a parent");
        assert!(is_refusal(&err), "{err:#}");

        // Given a parent through the relationship API.
        let err = svc
            .create_relationship(TEXT_ROOT, "has_child", CORE_SCHEMA, json!({}))
            .await
            .expect_err("a schema cannot gain a has_child parent");
        assert!(is_refusal(&err), "{err:#}");

        // Given a parent by a raw edge insert, bypassing every Rust check.
        let err = svc
            .store()
            .write()
            .await
            .execute(
                "INSERT INTO relationship (in_node, out_node, relationship_type, properties, version, created_at, modified_at) \
                 VALUES (?1, ?2, 'has_child', '{}', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                libsql::params![TEXT_ROOT, CORE_SCHEMA],
            )
            .await
            .expect_err("the DB schema refuses a schema child edge");
        assert!(err.to_string().contains("must_be_root"), "{err}");

        // A child cannot become a schema.
        svc.create_node_with_parent(CreateNodeParams {
            id: Some(TEXT_CHILD.into()),
            node_type: "text".into(),
            content: "child".into(),
            parent_id: Some(TEXT_ROOT.into()),
            position: InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        })
        .await
        .unwrap();
        let err = svc
            .store()
            .write()
            .await
            .execute(
                "UPDATE node SET node_type = 'schema' WHERE id = ?1",
                libsql::params![TEXT_CHILD],
            )
            .await
            .expect_err("a child cannot become a schema");
        assert!(err.to_string().contains("must_be_root"), "{err}");

        // Merged with a child: the root schema survivor would take the
        // loser's parent.
        svc.create_node_with_parent(CreateNodeParams {
            id: None,
            node_type: "schema".into(),
            content: "Gadget".into(),
            parent_id: None,
            position: InsertPositionOwned::End,
            properties: json!({"isCore": false, "schemaVersion": 1, "fields": []}),
            lifecycle_status: None,
        })
        .await
        .unwrap();
        let err = svc
            .merge_nodes("gadget", TEXT_CHILD, None)
            .await
            .expect_err("a merge cannot give a schema a parent");
        assert!(is_refusal(&err), "{err:#}");
        assert!(svc.store().get_parent_id("gadget").await.unwrap().is_none());

        // Nothing above left a parent on a schema.
        assert!(svc
            .store()
            .get_parent_id(CORE_SCHEMA)
            .await
            .unwrap()
            .is_none());
    }

    /// Whether a schema is core is fixed at creation. The core-schema delete
    /// refusal reads `isCore` from the row, so a generic update that cleared
    /// it (or retyped the row away from `schema`) would make a core type
    /// deletable, and one that set it would make a user type undeletable.
    #[tokio::test]
    async fn schema_core_status_cannot_change_through_generic_updates() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (svc, _tmp) = create_test_service().await;
        let is_refusal = |e: &NodeServiceError| matches!(e, NodeServiceError::InvalidUpdate(msg) if msg.starts_with("schema_is_core:"));

        // Clearing isCore on a core schema.
        let task = svc.get_node("task").await.unwrap().unwrap();
        let err = svc
            .update_node(
                "task",
                task.version,
                NodeUpdate::new().with_properties(json!({"isCore": false})),
            )
            .await
            .expect_err("isCore cannot be cleared on a core schema");
        assert!(is_refusal(&err), "{err:#}");

        // Same through bulk update.
        let err = svc
            .bulk_update(vec![(
                "task".to_string(),
                NodeUpdate::new().with_properties(json!({"isCore": false})),
            )])
            .await
            .expect_err("isCore cannot be cleared through bulk update");
        assert!(format!("{err:#}").contains("schema_is_core"), "{err:#}");

        // Creating a user schema as core.
        let err = svc
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "schema".into(),
                content: "Fake Core".into(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: json!({"isCore": true, "schemaVersion": 1, "fields": []}),
                lifecycle_status: None,
            })
            .await
            .expect_err("a schema cannot be created as core");
        assert!(is_refusal(&err), "{err:#}");
        assert!(svc.get_node("fake-core").await.unwrap().is_none());

        // Setting isCore on a user schema.
        svc.create_node_with_parent(CreateNodeParams {
            id: None,
            node_type: "schema".into(),
            content: "Widget".into(),
            parent_id: None,
            position: InsertPositionOwned::End,
            properties: json!({"isCore": false, "schemaVersion": 1, "fields": []}),
            lifecycle_status: None,
        })
        .await
        .unwrap();
        let widget = svc.get_node("widget").await.unwrap().unwrap();
        let err = svc
            .update_node(
                "widget",
                widget.version,
                NodeUpdate::new().with_properties(json!({"isCore": true})),
            )
            .await
            .expect_err("isCore cannot be set on a user schema");
        assert!(is_refusal(&err), "{err:#}");

        // Raw writes, bypassing every Rust check: clearing isCore, and
        // retyping a core schema away from `schema`.
        for sql in [
            "UPDATE node SET properties = json_set(properties, '$.isCore', json('false')) WHERE id = 'task'",
            "UPDATE node SET node_type = 'text' WHERE id = 'task'",
        ] {
            let err = svc
                .store()
                .write()
                .await
                .execute(sql, ())
                .await
                .expect_err("the DB schema refuses a core-status change");
            assert!(err.to_string().contains("schema_is_core"), "{sql}: {err}");
        }

        let task = svc.get_node("task").await.unwrap().unwrap();
        assert_eq!(task.node_type, "schema");
        assert_eq!(task.properties.get("isCore"), Some(&json!(true)));
    }

    /// Which descendants count as ADR-059 §7 boundaries, shape by shape: every
    /// non-person descendant holding a `member_of` edge, whatever collection it
    /// is filed into. Every shape asserts both `access_boundaries_under` (what
    /// aggregation excludes) and `embedding_root_id` (where a node's embedding
    /// lives), so the two cannot drift apart.
    #[tokio::test]
    async fn access_boundary_shapes_agree_across_exclusion_and_rerooting_adr059() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};
        use std::collections::HashSet;

        let (svc, _tmp) = create_test_service().await;
        let mut seq = 0u32;
        let mut next_id = || {
            seq += 1;
            format!("33333333-3333-3333-3333-{:012}", seq)
        };
        let svc = &svc;
        let create = |id: String, node_type: &'static str, parent: Option<String>, props| async move {
            svc.create_node_with_parent(CreateNodeParams {
                id: Some(id.clone()),
                node_type: node_type.into(),
                // A templated type (`person`) is named by its fields, not content.
                content: if node_type == "person" {
                    String::new()
                } else {
                    format!("{node_type} {id}")
                },
                parent_id: parent,
                position: InsertPositionOwned::End,
                properties: props,
                lifecycle_status: None,
            })
            .await
            .unwrap();
            id
        };
        // Written directly: most of these edges are ones `assert_may_gain_parent` refuses.
        let file = |member: String, collection: String| async move {
            svc.store()
                .write()
                .await
                .execute(
                    "INSERT INTO relationship (id, in_node, out_node, relationship_type, properties, version, created_at, modified_at) \
                     VALUES (?1, ?2, ?3, 'member_of', '{}', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    libsql::params![uuid::Uuid::new_v4().to_string(), member, collection],
                )
                .await
                .unwrap();
        };

        let c1 = create(next_id(), "collection", None, json!({})).await;
        let c2 = create(next_id(), "collection", None, json!({})).await;

        let boundaries =
            |root: String| async move { svc.store().access_boundaries_under(&root).await.unwrap() };
        let root_of = |id: String| async move { svc.get_embedding_root_id(&id).await.unwrap() };
        let set = |ids: &[&String]| ids.iter().map(|s| (*s).clone()).collect::<HashSet<_>>();

        // (a) A boundary nested inside a boundary: each is its own root, and
        // each is excluded only from the root directly above it.
        let r = create(next_id(), "text", None, json!({})).await;
        let b1 = create(next_id(), "text", Some(r.clone()), json!({})).await;
        let b2 = create(next_id(), "text", Some(b1.clone()), json!({})).await;
        let leaf = create(next_id(), "text", Some(b2.clone()), json!({})).await;
        file(b1.clone(), c1.clone()).await;
        file(b2.clone(), c2.clone()).await;
        assert_eq!(boundaries(r.clone()).await, set(&[&b1]), "(a) root");
        assert_eq!(
            boundaries(b1.clone()).await,
            set(&[&b2]),
            "(a) outer boundary"
        );
        assert_eq!(root_of(b1.clone()).await, b1, "(a)");
        assert_eq!(root_of(b2.clone()).await, b2, "(a)");
        assert_eq!(root_of(leaf).await, b2, "(a)");

        // (b) A filed root: a descendant filed into the root's own collection is
        // a boundary as much as one filed elsewhere, since §2 forbids both.
        let r = create(next_id(), "text", None, json!({})).await;
        svc.store()
            .add_to_collection(&r, &c1, &json!({}))
            .await
            .expect("a root may be filed");
        let same = create(next_id(), "text", Some(r.clone()), json!({})).await;
        let other = create(next_id(), "text", Some(r.clone()), json!({})).await;
        let unfiled = create(next_id(), "text", Some(r.clone()), json!({})).await;
        file(same.clone(), c1.clone()).await;
        file(other.clone(), c2.clone()).await;
        assert_eq!(boundaries(r.clone()).await, set(&[&same, &other]), "(b)");
        assert_eq!(root_of(same.clone()).await, same, "(b) same collection");
        assert_eq!(root_of(other.clone()).await, other, "(b) other collection");
        assert_eq!(root_of(unfiled).await, r, "(b) unfiled");

        // (c) A collection inside an outline cannot be built at all; see
        // `collection_is_always_a_root_adr059`.

        // (d) A person's `member_of` edge makes it a member, not filed content.
        let r = create(next_id(), "text", None, json!({})).await;
        let person = create(next_id(), "person", Some(r.clone()), json!({})).await;
        file(person.clone(), c1.clone()).await;
        assert!(boundaries(r.clone()).await.is_empty(), "(d)");
        assert_eq!(root_of(person.clone()).await, r, "(d)");

        // (d') The walk continues through a filed person: a filed node below it
        // is still a boundary of the root above, and its own root.
        let note = create(next_id(), "text", Some(person.clone()), json!({})).await;
        file(note.clone(), c2.clone()).await;
        assert_eq!(boundaries(r.clone()).await, set(&[&note]), "(d')");
        assert_eq!(root_of(note.clone()).await, note, "(d')");
        assert_eq!(root_of(person).await, r, "(d')");
    }

    /// The startup sweep finds the same embedding roots `embedding_root_id`
    /// resolves to: tree roots, filed descendants and children of a chat, but
    /// not a filed person, an ordinary child, or an archived node.
    #[tokio::test]
    async fn unembedded_root_sweep_covers_every_kind_of_embedding_root() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (svc, _tmp) = create_test_service().await;
        let svc = &svc;
        let mut seq = 0u32;
        let mut next_id = || {
            seq += 1;
            format!("44444444-4444-4444-4444-{:012}", seq)
        };
        let create = |id: String, node_type: &'static str, parent: Option<String>| async move {
            svc.create_node_with_parent(CreateNodeParams {
                id: Some(id.clone()),
                node_type: node_type.into(),
                content: if node_type == "person" {
                    String::new()
                } else {
                    format!("{node_type} {id}")
                },
                parent_id: parent,
                position: InsertPositionOwned::End,
                properties: if node_type == "ai-chat-native" {
                    json!({ "agent": "nodespace" })
                } else {
                    json!({})
                },
                lifecycle_status: None,
            })
            .await
            .unwrap();
            id
        };
        let file = |member: String, collection: String| async move {
            svc.store()
                .write()
                .await
                .execute(
                    "INSERT INTO relationship (id, in_node, out_node, relationship_type, properties, version, created_at, modified_at) \
                     VALUES (?1, ?2, ?3, 'member_of', '{}', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    libsql::params![uuid::Uuid::new_v4().to_string(), member, collection],
                )
                .await
                .unwrap();
        };

        let shelf = create(next_id(), "collection", None).await;
        let tree_root = create(next_id(), "text", None).await;
        let plain_child = create(next_id(), "text", Some(tree_root.clone())).await;
        let filed = create(next_id(), "text", Some(tree_root.clone())).await;
        file(filed.clone(), shelf.clone()).await;
        let person = create(next_id(), "person", Some(tree_root.clone())).await;
        file(person.clone(), shelf.clone()).await;
        let chat = create(next_id(), "ai-chat-native", None).await;
        let chat_child = create(next_id(), "text", Some(chat.clone())).await;
        let archived = create(next_id(), "text", None).await;
        svc.store()
            .write()
            .await
            .execute(
                "UPDATE node SET lifecycle_status = 'archived' WHERE id = ?1",
                libsql::params![archived.clone()],
            )
            .await
            .unwrap();

        // Nothing created here has an embedding row, whatever seeded the rest.
        svc.store()
            .write()
            .await
            .execute(
                "DELETE FROM embedding WHERE node_id IN (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                libsql::params![
                    shelf.clone(),
                    tree_root.clone(),
                    plain_child.clone(),
                    filed.clone(),
                    person.clone(),
                    chat.clone(),
                    chat_child.clone(),
                    archived.clone()
                ],
            )
            .await
            .unwrap();

        let mut swept = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page = svc
                .store()
                .get_unembedded_root_ids(after.as_deref(), 7)
                .await
                .unwrap();
            let Some(last) = page.last() else { break };
            after = Some(last.clone());
            swept.extend(page);
        }

        for (id, what) in [
            (&tree_root, "tree root"),
            (&filed, "filed descendant"),
            (&chat_child, "child of a chat"),
        ] {
            assert!(swept.contains(id), "{what} is swept");
            assert_eq!(&svc.get_embedding_root_id(id).await.unwrap(), id, "{what}");
        }
        for (id, what) in [
            (&plain_child, "ordinary child"),
            (&person, "filed person"),
            (&archived, "archived root"),
        ] {
            assert!(!swept.contains(id), "{what} is not swept");
        }
        let mut sorted = swept.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), swept.len(), "no root appears on two pages");
    }

    /// A schema added to `get_core_schemas()` after a database's first run
    /// must still reach that database on the next start — the same
    /// per-node-not-per-type reconciliation guarantee `06a94eee` established
    /// for seeded content. Simulates "pre-existing DB predates this schema" by
    /// deleting one schema node post-seed, then constructing a fresh
    /// `NodeService` against the same DB file exactly as the daemon does on
    /// every restart, and confirming only the missing schema is recreated —
    /// an unrelated, already-present schema is left untouched.
    #[tokio::test]
    async fn seed_core_schemas_reconciles_missing_schema_on_next_service_new() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        let task_before = {
            let mut store = Arc::new(SqliteStore::new(db_path.clone()).await.unwrap());
            let service = NodeService::new(&mut store).await.unwrap();

            // Sanity: agent-guidance is present after the normal initial seed.
            assert!(
                service.get_node("agent-guidance").await.unwrap().is_some(),
                "agent-guidance schema must exist after initial seed"
            );
            let task_before = service
                .get_node("task")
                .await
                .unwrap()
                .expect("task schema must exist after initial seed");

            // Simulate a pre-existing database that predates the agent-guidance
            // schema: remove it with the unchecked store delete (core schemas
            // are refused by every guarded delete path). Test-only — production
            // must never pass a schema id to the unchecked delete.
            service
                .store
                .delete_nodes_by_ids_unchecked(&["agent-guidance".to_string()])
                .await
                .expect("store-level delete succeeds");
            assert!(
                service.get_node("agent-guidance").await.unwrap().is_none(),
                "agent-guidance must be gone after the simulated pre-existing-DB delete"
            );

            task_before
            // service's Arc<SqliteStore> is dropped here, leaving no other
            // owner — required by seed_core_schemas_if_needed's Arc::get_mut.
        };

        // Reopen against the same DB file, exactly as the daemon does on restart.
        let mut store = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let service = NodeService::new(&mut store)
            .await
            .expect("reconciliation on restart succeeds");

        assert!(
            service.get_node("agent-guidance").await.unwrap().is_some(),
            "agent-guidance must be recreated by reconciliation, not left orphaned"
        );
        let task_after = service.get_node("task").await.unwrap().unwrap();
        assert_eq!(
            task_after.version, task_before.version,
            "an unrelated, already-present schema (task) must not be touched by reconciliation"
        );
    }

    /// Opens a fresh database with `fault` (a `CREATE TRIGGER` that raises)
    /// installed, so the first open stops part-way through seeding the core
    /// schemas; then drops it and opens again. A schema counts as seeded once
    /// its node exists, so that second open must find every core schema with
    /// exactly its shipped declarations, `extends` edges included: nodes
    /// committed without their declarations would never get them.
    async fn assert_interrupted_core_schema_seed_recovers(fault: &str, drop_fault: &str) {
        use crate::models::core_schemas::get_core_schemas;

        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        {
            let mut store = Arc::new(SqliteStore::new(db_path.clone()).await.unwrap());
            store.write().await.execute(fault, ()).await.unwrap();
            assert!(
                NodeService::new(&mut store).await.is_err(),
                "the injected failure stops the first open"
            );
            store.write().await.execute(drop_fault, ()).await.unwrap();
        }

        let mut store = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let service = NodeService::new(&mut store)
            .await
            .expect("the next open seeds");

        let by_name = |mut declarations: Vec<crate::models::schema::SchemaRelationship>| {
            declarations.sort_by(|a, b| a.name.cmp(&b.name));
            declarations
        };
        for schema in &get_core_schemas() {
            let stored = service
                .store
                .get_schema_declarations(&schema.envelope.id)
                .await
                .unwrap();
            assert_eq!(
                by_name(stored),
                by_name(crate::models::schema_node::to_declarations(schema)),
                "core schema '{}' must carry its shipped declarations",
                schema.envelope.id
            );
        }
    }

    /// The last schema node's create fails, whichever schema that is: every
    /// other node has been created by then.
    #[tokio::test]
    async fn core_schema_seed_interrupted_at_a_node_create_recovers() {
        let schema_count = crate::models::core_schemas::get_core_schemas().len();
        assert_interrupted_core_schema_seed_recovers(
            &format!(
                "CREATE TRIGGER fail_seed BEFORE INSERT ON node \
                 WHEN NEW.node_type = 'schema' \
                 AND (SELECT COUNT(*) FROM node WHERE node_type = 'schema') = {} \
                 BEGIN SELECT RAISE(ABORT, 'injected seed failure'); END",
                schema_count - 1
            ),
            "DROP TRIGGER fail_seed",
        )
        .await;
    }

    /// A declaration write fails after every schema node exists: the case
    /// where the nodes alone would make the next open skip the seed.
    #[tokio::test]
    async fn core_schema_seed_interrupted_at_a_declaration_write_recovers() {
        let declaring = crate::models::core_schemas::get_core_schemas()
            .into_iter()
            .find(|schema| !crate::models::schema_node::to_declarations(schema).is_empty())
            .expect("a core schema declares relationships")
            .envelope
            .id;
        assert_interrupted_core_schema_seed_recovers(
            &format!(
                "CREATE TRIGGER fail_seed BEFORE INSERT ON relationship \
                 WHEN NEW.in_node = '{declaring}' \
                 BEGIN SELECT RAISE(ABORT, 'injected seed failure'); END"
            ),
            "DROP TRIGGER fail_seed",
        )
        .await;
    }

    /// Adding existing nodes as children one at a time appends each after the
    /// current last sibling, producing strictly increasing order keys — the
    /// simple single-threaded case for the add-existing-child path.
    #[tokio::test]
    async fn add_existing_child_appends_in_order() {
        let (service, _temp) = create_test_service().await;
        for id in [
            "0abc7c38-32f8-5fd4-b30e-3e1080535d94",
            "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90",
            "c9668a68-ab56-5b6a-b13d-1bef2f88c379",
            "bff0a8d2-4776-5ce4-9176-c4dd4cfc8f19",
        ] {
            service
                .create_node(Node::new_with_id(
                    id.to_string(),
                    "text".to_string(),
                    id.to_string(),
                    json!({}),
                ))
                .await
                .unwrap();
        }

        for child in [
            "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90",
            "c9668a68-ab56-5b6a-b13d-1bef2f88c379",
            "bff0a8d2-4776-5ce4-9176-c4dd4cfc8f19",
        ] {
            service
                .create_relationship(
                    "0abc7c38-32f8-5fd4-b30e-3e1080535d94",
                    "has_child",
                    child,
                    json!({}),
                )
                .await
                .unwrap();
        }

        // get_children sorts by the has_child edge order ASC, so insertion order
        // is preserved: each append landed after the previous max.
        let kids: Vec<String> = service
            .get_children("0abc7c38-32f8-5fd4-b30e-3e1080535d94")
            .await
            .unwrap()
            .into_iter()
            .map(|k| k.id)
            .collect();
        assert_eq!(
            kids,
            vec![
                "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90",
                "c9668a68-ab56-5b6a-b13d-1bef2f88c379",
                "bff0a8d2-4776-5ce4-9176-c4dd4cfc8f19"
            ],
            "appends preserve sibling order"
        );

        let mut orders: Vec<f64> = service
            .store()
            .get_relationship_orders(
                "0abc7c38-32f8-5fd4-b30e-3e1080535d94",
                "has_child",
                "in_node",
            )
            .await
            .unwrap()
            .into_iter()
            .map(|o| o.unwrap_or(0.0))
            .collect();
        orders.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(orders, vec![1.0, 2.0, 3.0], "strictly appended order keys");
    }

    /// Regression for the ops-layer add-existing-child order race: many
    /// `create_relationship("has_child")` appends onto the SAME parent running
    /// at once — alongside a concurrent reorder of an existing child — must leave
    /// every sibling with a DISTINCT fractional-order key. The pre-fix code read
    /// the next child order and wrote the edge as two separate un-serialized
    /// steps, so concurrent appends computed the same key against a stale max and
    /// collided. `append_child_edge` does the read → compute → write atomically
    /// under the store's write guard, matching `move_node`'s discipline.
    ///
    /// Requires a multi-thread runtime so the appends' read/compute/write can
    /// actually interleave (mirrors the store-level reorder-race test).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_add_existing_child_keeps_distinct_order() {
        let (service, _temp) = create_test_service().await;
        let service = Arc::new(service);

        // Parent seeded with two children: a non-trivial starting max order and a
        // reorder target for the concurrent move.
        service
            .create_node(Node::new_with_id(
                "0abc7c38-32f8-5fd4-b30e-3e1080535d94".to_string(),
                "text".to_string(),
                "0abc7c38-32f8-5fd4-b30e-3e1080535d94".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        for seed in [
            "d4554b62-13f2-5686-95ab-a4de7749398f",
            "b8b6063a-76be-5567-bc03-a4d83038236e",
        ] {
            service
                .create_node(Node::new_with_id(
                    seed.to_string(),
                    "text".to_string(),
                    seed.to_string(),
                    json!({}),
                ))
                .await
                .unwrap();
            service
                .create_relationship(
                    "0abc7c38-32f8-5fd4-b30e-3e1080535d94",
                    "has_child",
                    seed,
                    json!({}),
                )
                .await
                .unwrap();
        }

        // Orphan nodes to attach concurrently.
        const N: usize = 16;
        for i in 0..N {
            service
                .create_node(Node::new_with_id(
                    test_id(&format!("n{i}")),
                    "text".to_string(),
                    format!("n{i}"),
                    json!({}),
                ))
                .await
                .unwrap();
        }

        let mut handles = Vec::new();
        // N concurrent add-existing-child appends onto the same parent.
        for i in 0..N {
            let service = service.clone();
            handles.push(tokio::spawn(async move {
                service
                    .create_relationship(
                        "0abc7c38-32f8-5fd4-b30e-3e1080535d94",
                        "has_child",
                        &test_id(&format!("n{i}")),
                        json!({}),
                    )
                    .await
                    .map(|_| ())
            }));
        }
        // A concurrent reorder contending on the same parent's sibling order.
        {
            let version = service
                .get_node("b8b6063a-76be-5567-bc03-a4d83038236e")
                .await
                .unwrap()
                .unwrap()
                .version;
            let service = service.clone();
            handles.push(tokio::spawn(async move {
                service
                    .reorder_node(
                        "b8b6063a-76be-5567-bc03-a4d83038236e",
                        version,
                        crate::services::InsertPosition::Beginning,
                    )
                    .await
            }));
        }
        for h in handles {
            h.await
                .expect("task panicked")
                .expect("add-existing-child / reorder returned an error");
        }

        // All 2 seed + N appended children are present (none lost/duplicated).
        let children = service
            .get_children("0abc7c38-32f8-5fd4-b30e-3e1080535d94")
            .await
            .unwrap();
        assert_eq!(children.len(), N + 2, "lost or duplicated a child");

        // Every has_child edge under the parent carries a DISTINCT order key.
        let mut orders: Vec<f64> = service
            .store()
            .get_relationship_orders(
                "0abc7c38-32f8-5fd4-b30e-3e1080535d94",
                "has_child",
                "in_node",
            )
            .await
            .unwrap()
            .into_iter()
            .map(|o| o.unwrap_or(0.0))
            .collect();
        assert_eq!(orders.len(), N + 2, "expected one edge per child");
        orders.sort_by(|a, b| a.partial_cmp(b).unwrap());
        for pair in orders.windows(2) {
            assert!(
                (pair[1] - pair[0]).abs() > f64::EPSILON,
                "colliding sibling order keys after concurrent add-existing-child: {orders:?}"
            );
        }
    }

    /// The batched edge-sweep primitive reproduces the sender's sibling order
    /// and is idempotent — it never re-parents a child that already has a parent.
    #[tokio::test]
    async fn bulk_create_has_child_edges_reproduces_order_and_is_idempotent() {
        let (service, _temp) = create_test_service().await;
        for id in [
            "0abc7c38-32f8-5fd4-b30e-3e1080535d94",
            "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90",
            "c9668a68-ab56-5b6a-b13d-1bef2f88c379",
            "bff0a8d2-4776-5ce4-9176-c4dd4cfc8f19",
        ] {
            service
                .create_node(Node::new_with_id(
                    id.to_string(),
                    "text".to_string(),
                    id.to_string(),
                    json!({}),
                ))
                .await
                .unwrap();
        }
        // Attach out of insertion order, with sibling orders b=1, a=2, c=3.
        let n = service
            .bulk_create_has_child_edges(&[
                (
                    "0abc7c38-32f8-5fd4-b30e-3e1080535d94".to_string(),
                    "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90".to_string(),
                    2.0,
                ),
                (
                    "0abc7c38-32f8-5fd4-b30e-3e1080535d94".to_string(),
                    "c9668a68-ab56-5b6a-b13d-1bef2f88c379".to_string(),
                    1.0,
                ),
                (
                    "0abc7c38-32f8-5fd4-b30e-3e1080535d94".to_string(),
                    "bff0a8d2-4776-5ce4-9176-c4dd4cfc8f19".to_string(),
                    3.0,
                ),
            ])
            .await
            .unwrap();
        assert_eq!(n, 3);
        let kids: Vec<String> = service
            .get_children("0abc7c38-32f8-5fd4-b30e-3e1080535d94")
            .await
            .unwrap()
            .into_iter()
            .map(|k| k.id)
            .collect();
        assert_eq!(
            kids,
            vec![
                "c9668a68-ab56-5b6a-b13d-1bef2f88c379",
                "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90",
                "bff0a8d2-4776-5ce4-9176-c4dd4cfc8f19"
            ],
            "children sorted by the given sibling order"
        );

        // Idempotent: a re-run skips already-parented children (no dup, no re-parent).
        let n2 = service
            .bulk_create_has_child_edges(&[
                (
                    "0abc7c38-32f8-5fd4-b30e-3e1080535d94".to_string(),
                    "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90".to_string(),
                    9.0,
                ),
                (
                    "0abc7c38-32f8-5fd4-b30e-3e1080535d94".to_string(),
                    "c9668a68-ab56-5b6a-b13d-1bef2f88c379".to_string(),
                    9.0,
                ),
            ])
            .await
            .unwrap();
        assert_eq!(n2, 0, "already-parented children are skipped");
        let kids2: Vec<String> = service
            .get_children("0abc7c38-32f8-5fd4-b30e-3e1080535d94")
            .await
            .unwrap()
            .into_iter()
            .map(|k| k.id)
            .collect();
        assert_eq!(
            kids2,
            vec![
                "c9668a68-ab56-5b6a-b13d-1bef2f88c379",
                "7b9a12ed-d3ba-5b46-a6f6-7a952d22bd90",
                "bff0a8d2-4776-5ce4-9176-c4dd4cfc8f19"
            ],
            "order unchanged on idempotent re-run"
        );
    }

    /// Within a SINGLE batch, a child listed under two parents attaches to the FIRST
    /// only — the store's read-your-writes skip-check prevents a second parent edge
    /// (a node has at most one parent).
    #[tokio::test]
    async fn bulk_create_has_child_edges_no_second_parent_within_one_batch() {
        let (service, _temp) = create_test_service().await;
        for id in [
            "0abc7c38-32f8-5fd4-b30e-3e1080535d94",
            "198187fd-070f-5ccf-9410-f77afb61a628",
            "6c453fe8-3e1e-5b84-9c1b-ba03442649a2",
        ] {
            service
                .create_node(Node::new_with_id(
                    id.to_string(),
                    "text".to_string(),
                    id.to_string(),
                    json!({}),
                ))
                .await
                .unwrap();
        }
        // Same child x under p then q in one batch.
        let n = service
            .bulk_create_has_child_edges(&[
                (
                    "0abc7c38-32f8-5fd4-b30e-3e1080535d94".to_string(),
                    "6c453fe8-3e1e-5b84-9c1b-ba03442649a2".to_string(),
                    1.0,
                ),
                (
                    "198187fd-070f-5ccf-9410-f77afb61a628".to_string(),
                    "6c453fe8-3e1e-5b84-9c1b-ba03442649a2".to_string(),
                    2.0,
                ),
            ])
            .await
            .unwrap();
        assert_eq!(n, 1, "only the first parent edge is created");
        let p_kids: Vec<String> = service
            .get_children("0abc7c38-32f8-5fd4-b30e-3e1080535d94")
            .await
            .unwrap()
            .into_iter()
            .map(|k| k.id)
            .collect();
        assert_eq!(
            p_kids,
            vec!["6c453fe8-3e1e-5b84-9c1b-ba03442649a2"],
            "x attaches to the first parent p"
        );
        assert!(
            service
                .get_children("198187fd-070f-5ccf-9410-f77afb61a628")
                .await
                .unwrap()
                .is_empty(),
            "x is NOT also a child of q"
        );
    }

    #[tokio::test]
    async fn test_create_text_node() {
        let (service, _temp) = create_test_service().await;

        let node = Node::new("text".to_string(), "Hello World".to_string(), json!({}));

        let id = service.create_node(node.clone()).await.unwrap();
        assert_eq!(id, node.id);

        let retrieved = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(retrieved.content, "Hello World");
        assert_eq!(retrieved.node_type, "text");
    }

    #[tokio::test]
    async fn test_create_task_node() {
        let (service, _temp) = create_test_service().await;

        // Client sends flat properties, backend normalizes to namespaced storage
        let node = Node::new(
            "task".to_string(),
            "Implement NodeService".to_string(),
            json!({"status": "in_progress", "priority": "high"}),
        );

        let id = service.create_node(node).await.unwrap();
        let retrieved = service.get_node(&id).await.unwrap().unwrap();

        assert_eq!(retrieved.node_type, "task");
        // Internal API returns namespaced properties (client-facing API flattens)
        assert_eq!(TaskProps::of(&retrieved).status(), Some("in_progress"));
        assert_eq!(TaskProps::of(&retrieved).priority(), Some("high"));
    }

    #[tokio::test]
    async fn test_create_date_node() {
        let (service, _temp) = create_test_service().await;

        let node = Node::new_with_id(
            "2025-01-03".to_string(),
            "text".to_string(),
            "2025-01-03".to_string(),
            json!({}),
        );

        let id = service.create_node(node).await.unwrap();
        assert_eq!(id, "2025-01-03");

        let retrieved = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(retrieved.node_type, "date");
        assert_eq!(retrieved.id, "2025-01-03");
    }

    #[tokio::test]
    async fn test_get_virtual_date_node_as_parent() {
        let (service, _temp) = create_test_service().await;

        // Verify the date node is returned as virtual (not persisted yet)
        let date_before = service.get_node("2025-10-13").await.unwrap().unwrap();
        assert_eq!(date_before.node_type, "date");
        assert_eq!(date_before.content, "2025-10-13"); // Virtual dates have correct content

        // Verify it's NOT persisted in database yet
        let filter = NodeFilter::new()
            .with_node_type("date".to_string())
            .with_ids(vec!["2025-10-13".to_string()]);
        let results = service.query_nodes(filter).await.unwrap();
        assert_eq!(results.len(), 0); // Not persisted yet - virtual only

        // For actual persistence when children are added, use NodeOperations
        // (NodeService is low-level, NodeOperations handles business logic like auto-creating dates)
    }

    #[tokio::test]
    async fn test_get_virtual_date_node() {
        let (service, _temp) = create_test_service().await;

        // Get a date node that doesn't exist in database
        // Should return virtual date node with correct properties
        let node = service.get_node("2025-10-13").await.unwrap();
        assert!(node.is_some());

        let date_node = node.unwrap();
        assert_eq!(date_node.id, "2025-10-13");
        assert_eq!(date_node.node_type, "date");
        assert_eq!(date_node.content, "2025-10-13"); // Virtual date nodes default content to the date ID
                                                     // Note: Sibling ordering is now on has_child relationship order field, not node.before_sibling_id
    }

    #[tokio::test]
    async fn test_get_virtual_date_node_not_persisted() {
        let (service, _temp) = create_test_service().await;

        // Get virtual date node
        let _virtual_node = service.get_node("2025-10-13").await.unwrap().unwrap();

        // Verify it's NOT in the database (virtual only)
        // Try to query it by filtering for date nodes specifically
        let filter = NodeFilter::new()
            .with_node_type("date".to_string())
            .with_ids(vec!["2025-10-13".to_string()]);
        let results = service.query_nodes(filter).await.unwrap();
        assert_eq!(results.len(), 0); // Not persisted yet - virtual only
    }

    #[tokio::test]
    async fn test_virtual_date_persists_when_child_created() {
        let (service, _temp) = create_test_service().await;

        // This test demonstrates that NodeOperations (not NodeService directly)
        // handles auto-persistence of date nodes when children are created.
        // NodeService is low-level storage, NodeOperations has business logic.

        // Verify virtual date exists
        let virtual_date = service.get_node("2025-10-13").await.unwrap().unwrap();
        assert_eq!(virtual_date.content, "2025-10-13");

        // Auto-persistence happens in NodeOperations.create_node, not NodeService
        // (see operations module tests for that behavior)
    }

    #[tokio::test]
    async fn test_get_node_returns_none_for_invalid_date() {
        let (service, _temp) = create_test_service().await;

        // Invalid date formats should return None
        let invalid1 = service.get_node("not-a-date").await.unwrap();
        assert!(invalid1.is_none());

        // Invalid dates (wrong format) should return None
        let invalid2 = service.get_node("25-10-13").await.unwrap(); // Wrong format
        assert!(invalid2.is_none());

        // Semantically invalid dates should return None
        let invalid3 = service.get_node("2025-13-45").await.unwrap(); // Invalid month/day
        assert!(invalid3.is_none());
    }

    #[tokio::test]
    async fn test_persisted_date_takes_precedence_over_virtual() {
        let (service, _temp) = create_test_service().await;

        // Create and persist a date node with custom content
        let date_node = Node::new_with_id(
            "2025-10-13".to_string(),
            "date".to_string(),
            "Custom Date Content".to_string(),
            json!({}), // No properties - date nodes use content only
        );

        service.create_node(date_node).await.unwrap();

        // Get the node - should return persisted version with custom content
        let retrieved = service.get_node("2025-10-13").await.unwrap().unwrap();
        assert_eq!(retrieved.content, "Custom Date Content");
        assert_eq!(retrieved.node_type, "date");
    }

    #[tokio::test]
    async fn test_update_node() {
        let (service, _temp) = create_test_service().await;

        let node = Node::new("text".to_string(), "Original".to_string(), json!({}));

        let id = service.create_node(node).await.unwrap();

        let update = NodeUpdate::new().with_content("Updated".to_string());
        service.update_node_unchecked(&id, update).await.unwrap();

        let retrieved = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(retrieved.content, "Updated");
    }

    #[tokio::test]
    async fn test_delete_node() {
        let (service, _temp) = create_test_service().await;

        let node = Node::new("text".to_string(), "To be deleted".to_string(), json!({}));

        let id = service.create_node(node).await.unwrap();
        service.delete_node_unchecked(&id).await.unwrap();

        let retrieved = service.get_node(&id).await.unwrap();
        assert!(retrieved.is_none());
    }

    #[tokio::test]
    async fn test_query_nodes_by_type() {
        let (service, _temp) = create_test_service().await;

        service
            .create_node(Node::new(
                "text".to_string(),
                "Text 1".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        service
            .create_node(Node::new(
                "task".to_string(),
                "Task 1".to_string(),
                json!({"status": "open"}),
            ))
            .await
            .unwrap();
        service
            .create_node(Node::new(
                "text".to_string(),
                "Text 2".to_string(),
                json!({}),
            ))
            .await
            .unwrap();

        let filter = NodeFilter::new().with_node_type("text".to_string());
        let results = service.query_nodes(filter).await.unwrap();

        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|n| n.node_type == "text"));
    }

    #[tokio::test]
    async fn test_bulk_create() {
        let (service, _temp) = create_test_service().await;

        let nodes = vec![
            Node::new("text".to_string(), "Bulk 1".to_string(), json!({})),
            Node::new("text".to_string(), "Bulk 2".to_string(), json!({})),
            Node::new(
                "task".to_string(),
                "Bulk Task".to_string(),
                json!({"status": "open"}),
            ),
        ];

        let ids = service.bulk_create(nodes.clone()).await.unwrap();
        assert_eq!(ids.len(), 3);

        for (i, id) in ids.iter().enumerate() {
            let node = service.get_node(id).await.unwrap().unwrap();
            assert_eq!(node.content, nodes[i].content);
        }
    }

    #[tokio::test]
    async fn test_bulk_update() {
        let (service, _temp) = create_test_service().await;

        let node1 = Node::new("text".to_string(), "Original 1".to_string(), json!({}));
        let node2 = Node::new("text".to_string(), "Original 2".to_string(), json!({}));

        let id1 = service.create_node(node1).await.unwrap();
        let id2 = service.create_node(node2).await.unwrap();

        let updates = vec![
            (
                id1.clone(),
                NodeUpdate::new().with_content("Updated 1".to_string()),
            ),
            (
                id2.clone(),
                NodeUpdate::new().with_content("Updated 2".to_string()),
            ),
        ];

        service.bulk_update(updates).await.unwrap();

        let retrieved1 = service.get_node(&id1).await.unwrap().unwrap();
        let retrieved2 = service.get_node(&id2).await.unwrap().unwrap();

        assert_eq!(retrieved1.content, "Updated 1");
        assert_eq!(retrieved2.content, "Updated 2");
    }

    #[tokio::test]
    async fn test_bulk_update_partial_fields_preserves_unspecified() {
        let (service, _temp) = create_test_service().await;

        let node = Node::new(
            "text".to_string(),
            "Original content".to_string(),
            json!({}),
        );
        let id = service.create_node(node).await.unwrap();

        // Update only content — node_type must be preserved
        service
            .bulk_update(vec![(
                id.clone(),
                NodeUpdate::new().with_content("New content".to_string()),
            )])
            .await
            .unwrap();
        let after_content_update = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(after_content_update.content, "New content");
        assert_eq!(after_content_update.node_type, "text");

        // Update only node_type — content must be preserved
        service
            .bulk_update(vec![(
                id.clone(),
                NodeUpdate::new().with_node_type("text".to_string()),
            )])
            .await
            .unwrap();
        let after_type_update = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(after_type_update.content, "New content");
        assert_eq!(after_type_update.node_type, "text");

        // Update only properties — content and node_type must be preserved.
        // bulk_update now NORMALIZES + deep-MERGES properties exactly like the
        // single-node update_node path (it previously wholesale-replaced with the raw
        // client value, diverging from single-update and skipping normalization).
        service
            .bulk_update(vec![(
                id.clone(),
                NodeUpdate::new().with_properties(json!({"_key": "value"})),
            )])
            .await
            .unwrap();
        let after_props_update = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(after_props_update.content, "New content");
        assert_eq!(after_props_update.node_type, "text");
        let props = after_props_update.properties.to_string();
        assert!(
            props.contains("_key") && props.contains("value"),
            "property must be merged + normalized into the node: {props}"
        );
    }

    #[tokio::test]
    async fn test_bulk_update_bad_id_rolls_back() {
        let (service, _temp) = create_test_service().await;

        let node = Node::new("text".to_string(), "Will not change".to_string(), json!({}));
        let good_id = service.create_node(node).await.unwrap();

        let result = service
            .bulk_update(vec![
                (
                    good_id.clone(),
                    NodeUpdate::new().with_content("Changed".to_string()),
                ),
                (
                    "nonexistent-id".to_string(),
                    NodeUpdate::new().with_content("Also changed".to_string()),
                ),
            ])
            .await;

        assert!(result.is_err(), "bulk_update with bad id must fail");
        // The good node must be unchanged — transaction rolled back
        let node = service.get_node(&good_id).await.unwrap().unwrap();
        assert_eq!(node.content, "Will not change");
    }

    /// A batched caller applying writes made elsewhere routes creates through
    /// `bulk_create`, and — because it doesn't know how to render a schema
    /// `title_template` itself — supplies a generic, content-derived
    /// placeholder title for every row, which is blank for a templated type
    /// (its `content` must be empty).
    /// `bulk_create` used to persist that placeholder verbatim; it must
    /// instead derive the real title the same way `create_node` does,
    /// overwriting whatever was supplied. An untemplated type's
    /// caller-supplied title, by contrast, is legitimate and must be kept —
    /// exactly `insert_node_in_tx_no_invariant_dispatch`'s
    /// `if node.title.is_none()` rule — and an untemplated type with no
    /// supplied title still gets one derived from content, as a root
    /// (`bulk_create` writes no `has_child` edge itself, so every row is a
    /// root at write time, same as `create_node`'s own `is_root: true`).
    #[tokio::test]
    async fn bulk_create_computes_title_for_a_templated_type_and_preserves_a_supplied_one_otherwise(
    ) {
        let (service, _temp) = create_test_service().await;

        let mut templated = Node::new(
            "person".to_string(),
            String::new(),
            json!({ "person": { "first_name": "Ada", "last_name": "Lovelace" } }),
        );
        templated.title = Some(String::new());
        let templated_id = templated.id.clone();

        let mut with_caller_title = Node::new("text".to_string(), "ignored".to_string(), json!({}));
        with_caller_title.title = Some("Caller-supplied title".to_string());
        let with_caller_title_id = with_caller_title.id.clone();

        let mut untitled = Node::new("text".to_string(), "**Some** name".to_string(), json!({}));
        untitled.title = None;
        let untitled_id = untitled.id.clone();

        service
            .bulk_create(vec![templated, with_caller_title, untitled])
            .await
            .unwrap();

        assert_eq!(
            service
                .get_node(&templated_id)
                .await
                .unwrap()
                .unwrap()
                .title,
            Some("Ada Lovelace".to_string()),
            "a templated type's title must be rendered from the template, not the supplied \
             placeholder"
        );
        assert_eq!(
            service
                .get_node(&with_caller_title_id)
                .await
                .unwrap()
                .unwrap()
                .title,
            Some("Caller-supplied title".to_string()),
            "an untemplated type's caller-supplied title must be preserved verbatim"
        );
        assert_eq!(
            service.get_node(&untitled_id).await.unwrap().unwrap().title,
            Some("Some name".to_string()),
            "an untemplated type with no supplied title still derives one from content, as a root"
        );
    }

    /// `bulk_update` must re-render a `title_template` when a field the
    /// template reads changes — the same trigger
    /// `update_with_version_check_returning_node_in_tx` uses
    /// (content/node_type/properties changed) — so a batched update stays
    /// title-searchable exactly like a live per-row edit.
    #[tokio::test]
    async fn bulk_update_recomputes_a_templated_title_when_a_template_field_changes() {
        let (service, _temp) = create_test_service().await;

        let node = Node::new(
            "person".to_string(),
            String::new(),
            json!({ "person": { "first_name": "Ada", "last_name": "Lovelace" } }),
        );
        let id = service.create_node(node).await.unwrap();
        assert_eq!(
            service.get_node(&id).await.unwrap().unwrap().title,
            Some("Ada Lovelace".to_string())
        );

        service
            .bulk_update(vec![(
                id.clone(),
                NodeUpdate::new().with_properties(json!({ "last_name": "King" })),
            )])
            .await
            .unwrap();

        let updated = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(
            updated.title,
            Some("Ada King".to_string()),
            "a bulk_update touching a templated field must re-render the title, matching \
             update_node"
        );
    }

    /// An untemplated type's `bulk_update` title behavior is unchanged: the
    /// title re-derives from content on a content change (matching
    /// `update_node`), and — the other half of "don't recompute blindly" —
    /// is left untouched by a change the template/content rule can't see
    /// (a lifecycle-only update).
    #[tokio::test]
    async fn bulk_update_leaves_an_untemplated_types_title_behavior_unchanged() {
        let (service, _temp) = create_test_service().await;

        let node = Node::new("text".to_string(), "Original".to_string(), json!({}));
        let id = service.create_node(node).await.unwrap();
        assert_eq!(
            service.get_node(&id).await.unwrap().unwrap().title,
            Some("Original".to_string())
        );

        service
            .bulk_update(vec![(
                id.clone(),
                NodeUpdate::new().with_content("Renamed".to_string()),
            )])
            .await
            .unwrap();
        let after_content = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(after_content.title, Some("Renamed".to_string()));

        service
            .bulk_update(vec![(
                id.clone(),
                NodeUpdate::new().with_lifecycle_status("archived".to_string()),
            )])
            .await
            .unwrap();
        let after_lifecycle = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(
            after_lifecycle.title, after_content.title,
            "a lifecycle-only bulk_update must not touch the title"
        );
    }

    /// The load-bearing behavior change of this fix: `bulk_update` must
    /// never take `title` from the caller, even when one IS supplied — not
    /// just when it's absent. No `NodeService`-level update path has ever
    /// honored a caller-supplied title (only the lower-level
    /// `SqliteStore::update_node` does, for its own direct callers), so an
    /// explicit `update.title` alongside an update that touches none of
    /// content/node_type/properties must be silently ignored, exactly as
    /// `update_node` would ignore it. Without this pinned, a regression that
    /// reintroduced "fall back to the caller's title when nothing else
    /// changed" would pass every other test in this file undetected.
    #[tokio::test]
    async fn bulk_update_ignores_a_caller_supplied_title_when_nothing_relevant_changed() {
        let (service, _temp) = create_test_service().await;

        let node = Node::new("text".to_string(), "Original".to_string(), json!({}));
        let id = service.create_node(node).await.unwrap();
        let before = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(before.title, Some("Original".to_string()));

        service
            .bulk_update(vec![(
                id.clone(),
                NodeUpdate::new()
                    .with_lifecycle_status("archived".to_string())
                    .with_title(Some("caller-supplied title must be ignored".to_string())),
            )])
            .await
            .unwrap();

        let after = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(
            after.title, before.title,
            "an explicit update.title must be ignored when content/node_type/properties don't \
             trigger a recompute — bulk_update must never take title from the caller"
        );
    }

    #[tokio::test]
    async fn test_bulk_delete() {
        let (service, _temp) = create_test_service().await;

        let node1 = Node::new("text".to_string(), "Delete 1".to_string(), json!({}));
        let node2 = Node::new("text".to_string(), "Delete 2".to_string(), json!({}));

        let id1 = service.create_node(node1).await.unwrap();
        let id2 = service.create_node(node2).await.unwrap();

        service
            .bulk_delete(vec![id1.clone(), id2.clone()])
            .await
            .unwrap();

        assert!(service.get_node(&id1).await.unwrap().is_none());
        assert!(service.get_node(&id2).await.unwrap().is_none());
    }

    // NOTE: The remaining tests from the original node_service.rs are included below.
    // They are preserved verbatim from lines 7083 onwards of the original file.

    #[tokio::test]
    async fn test_schema_validation() {
        let (service, _temp) = create_test_service().await;

        // Valid task with all required properties
        let task = Node::new(
            "task".to_string(),
            "Valid Task".to_string(),
            json!({"status": "open", "priority": "medium"}),
        );
        service.create_node(task).await.unwrap();
    }

    #[tokio::test]
    async fn test_hierarchy_operations() {
        let (service, _temp) = create_test_service().await;

        // Create parent
        let parent = Node::new("text".to_string(), "Parent".to_string(), json!({}));
        let parent_id = service.create_node(parent).await.unwrap();

        // Create child using create_node_with_parent
        let child_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "Child".to_string(),
                parent_id: Some(parent_id.clone()),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        // Verify hierarchy
        let children = service.get_children(&parent_id).await.unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].id, child_id);

        let parent_node = service.get_parent(&child_id).await.unwrap();
        assert!(parent_node.is_some());
        assert_eq!(parent_node.unwrap().id, parent_id);
    }

    #[tokio::test]
    async fn test_get_parent_edge_modified_at() {
        let (service, _temp) = create_test_service().await;

        // Root node: no parent edge at all.
        let root = Node::new("text".to_string(), "Root".to_string(), json!({}));
        let root_id = service.create_node(root).await.unwrap();
        assert!(service
            .get_parent_edge_modified_at(&root_id)
            .await
            .unwrap()
            .is_none());

        // Create parent + child: the edge's modified_at should be populated
        // and distinct from "no edge".
        let parent = Node::new("text".to_string(), "Parent".to_string(), json!({}));
        let parent_id = service.create_node(parent).await.unwrap();
        let child_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "Child".to_string(),
                parent_id: Some(parent_id.clone()),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        let first_edge_ts = service
            .get_parent_edge_modified_at(&child_id)
            .await
            .unwrap()
            .expect("child has a parent edge");

        // Moving the child to a new parent re-creates the has_child edge, so
        // the edge's modified_at must advance. Uses the real OCC-checked
        // `move_node` — the path the daemon's gRPC move RPC actually calls
        // (`move_node_unchecked` has no production caller; it exists for
        // tests/benches that don't need OCC) — so this exercises the same
        // move the accessor's real callers will observe.
        let other_parent = Node::new("text".to_string(), "Other parent".to_string(), json!({}));
        let other_parent_id = service.create_node(other_parent).await.unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let pre_move_version = service.get_node(&child_id).await.unwrap().unwrap().version;
        service
            .move_node(
                &child_id,
                pre_move_version,
                Some(&other_parent_id),
                crate::services::InsertPosition::End,
            )
            .await
            .unwrap();

        let moved_edge_ts = service
            .get_parent_edge_modified_at(&child_id)
            .await
            .unwrap()
            .expect("child still has a parent edge after the move");
        assert!(
            moved_edge_ts > first_edge_ts,
            "parent edge modified_at should advance after a move: {} vs {}",
            moved_edge_ts,
            first_edge_ts
        );

        let moved_parent = service.get_parent(&child_id).await.unwrap().unwrap();
        assert_eq!(moved_parent.id, other_parent_id);
    }

    #[tokio::test]
    async fn test_date_auto_creation() {
        let (service, _temp) = create_test_service().await;

        // Create a node with date as parent - date should auto-create
        let child_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "Note under date".to_string(),
                parent_id: Some("2025-06-15".to_string()),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        // Date node should now exist
        let date_node = service.get_node("2025-06-15").await.unwrap();
        assert!(date_node.is_some());
        assert_eq!(date_node.unwrap().node_type, "date");

        // Child should be under date node
        let children = service.get_children("2025-06-15").await.unwrap();
        assert!(children.iter().any(|c| c.id == child_id));
    }

    /// The first create under a virtual date page creates the page. A writer
    /// holds the write guard with that page already inserted, uncommitted,
    /// so a create under the same date reads the page as absent and queues
    /// on the guard. Once the writer commits, the create must find the page
    /// there rather than insert it a second time and fail on its id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_create_under_a_date_page_another_writer_is_creating_succeeds() {
        let (service, _temp) = create_test_service().await;
        let date = "2025-06-16";

        let (held_tx, held_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let writer_service = service.clone();
        let writer = tokio::spawn(async move {
            let service_for_tx = writer_service.clone();
            writer_service
                .with_transaction(move |tx| {
                    Box::pin(async move {
                        let page = Node::new_with_id(
                            date.to_string(),
                            "date".to_string(),
                            date.to_string(),
                            json!({}),
                        );
                        service_for_tx.create_node_in_tx(tx, page, true).await?;
                        held_tx.send(()).unwrap();
                        let _ = release_rx.await;
                        Ok(())
                    })
                })
                .await
        });
        held_rx.await.unwrap();

        let creator = service.clone();
        let create_task = tokio::spawn(async move {
            creator
                .create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "text".to_string(),
                    content: "Note under date".to_string(),
                    parent_id: Some(date.to_string()),
                    position: crate::services::InsertPositionOwned::End,
                    properties: json!({}),
                    lifecycle_status: None,
                })
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !create_task.is_finished(),
            "the create must read the date page as absent and wait on the writer's guard"
        );
        release_tx.send(()).unwrap();
        writer.await.unwrap().unwrap();
        let child_id = create_task
            .await
            .unwrap()
            .expect("a date page another writer created must not fail the create");

        let children = service.get_children(date).await.unwrap();
        assert_eq!(
            children.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec![child_id.as_str()]
        );
    }

    #[tokio::test]
    async fn test_mention_operations() {
        let (service, _temp) = create_test_service().await;

        let node1 = Node::new("text".to_string(), "Node 1".to_string(), json!({}));
        let node2 = Node::new("text".to_string(), "Node 2".to_string(), json!({}));

        let id1 = service.create_node(node1).await.unwrap();
        let id2 = service.create_node(node2).await.unwrap();

        // Create mention
        service.create_mention(&id1, &id2).await.unwrap();

        // Get mentions
        let mentions = service.get_mentions(&id1).await.unwrap();
        assert!(mentions.contains(&id2));

        // Get backlinks
        let backlinks = service.get_mentioned_by(&id2).await.unwrap();
        assert!(backlinks.contains(&id1));

        // Delete mention
        service.delete_mention(&id1, &id2).await.unwrap();

        let mentions_after = service.get_mentions(&id1).await.unwrap();
        assert!(!mentions_after.contains(&id2));
    }

    #[tokio::test]
    async fn test_version_conflict_detection() {
        let (service, _temp) = create_test_service().await;

        let node = Node::new("text".to_string(), "Original".to_string(), json!({}));
        let id = service.create_node(node).await.unwrap();

        // First update succeeds
        let update1 = NodeUpdate::new().with_content("First update".to_string());
        let updated = service.update_node(&id, 1, update1).await.unwrap();
        assert_eq!(updated.version, 2);

        // Second update with old version fails
        let update2 = NodeUpdate::new().with_content("Stale update".to_string());
        let result = service.update_node(&id, 1, update2).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_update_rejects_unsupported_lifecycle_status() {
        let (service, _temp) = create_test_service().await;

        let node = Node::new("text".to_string(), "Original".to_string(), json!({}));
        let id = service.create_node(node).await.unwrap();

        // Writing an unsupported lifecycle_status ("deleted") must be rejected —
        // there is no soft-delete state, only "active"/"archived".
        let bad = NodeUpdate::new().with_lifecycle_status("deleted".to_string());
        let err = service
            .update_node(&id, 1, bad)
            .await
            .expect_err("update with lifecycle_status 'deleted' must be rejected");
        assert!(
            err.to_string().contains("lifecycle_status"),
            "error should name the offending field, got: {err}"
        );

        // The rejected write must leave the persisted row untouched (still active, v1).
        let unchanged = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(unchanged.lifecycle_status, "active");
        assert_eq!(unchanged.version, 1);
    }

    #[tokio::test]
    async fn test_active_archived_lifecycle_transitions_succeed() {
        let (service, _temp) = create_test_service().await;

        let node = Node::new("text".to_string(), "Original".to_string(), json!({}));
        let id = service.create_node(node).await.unwrap();

        // active -> archived
        let archived = service
            .update_node(
                &id,
                1,
                NodeUpdate::new().with_lifecycle_status("archived".to_string()),
            )
            .await
            .unwrap();
        assert_eq!(archived.lifecycle_status, "archived");
        assert_eq!(archived.version, 2);

        // archived -> active
        let reactivated = service
            .update_node(
                &id,
                2,
                NodeUpdate::new().with_lifecycle_status("active".to_string()),
            )
            .await
            .unwrap();
        assert_eq!(reactivated.lifecycle_status, "active");
        assert_eq!(reactivated.version, 3);
    }

    #[tokio::test]
    async fn test_all_store_write_paths_reject_unsupported_lifecycle_status() {
        let (service, _temp) = create_test_service().await;
        let node = Node::new("text".to_string(), "Original".to_string(), json!({}));
        let id = service.create_node(node).await.unwrap();
        let store = service.store();

        // Batch write path.
        assert!(
            store
                .bulk_update(vec![(
                    id.clone(),
                    NodeUpdate::new().with_lifecycle_status("deleted".to_string()),
                )])
                .await
                .is_err(),
            "bulk_update must reject 'deleted'"
        );

        // Insert write path.
        let mut bad_new = Node::new("text".to_string(), "Bad".to_string(), json!({}));
        bad_new.lifecycle_status = "deleted".to_string();
        assert!(
            store.create_node(bad_new, None, None).await.is_err(),
            "create_node must reject 'deleted'"
        );
    }

    #[tokio::test]
    async fn test_delete_with_cascade() {
        let (service, _temp) = create_test_service().await;

        // Create parent and children
        let parent = Node::new("text".to_string(), "Parent".to_string(), json!({}));
        let parent_id = service.create_node(parent).await.unwrap();

        let child_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "Child".to_string(),
                parent_id: Some(parent_id.clone()),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        // Delete parent - should cascade to child
        let parent_version = service.get_node(&parent_id).await.unwrap().unwrap().version;
        service
            .delete_node(&parent_id, parent_version)
            .await
            .unwrap();

        // Both should be gone
        assert!(service.get_node(&parent_id).await.unwrap().is_none());
        assert!(service.get_node(&child_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_query_with_property_filters() {
        let (service, _temp) = create_test_service().await;

        // Create tasks with different statuses
        service
            .create_node(Node::new(
                "task".to_string(),
                "Open task".to_string(),
                json!({"status": "open"}),
            ))
            .await
            .unwrap();
        service
            .create_node(Node::new(
                "task".to_string(),
                "Done task".to_string(),
                json!({"status": "done"}),
            ))
            .await
            .unwrap();

        // Filter by status
        let filter = NodeFilter::new()
            .with_node_type("task".to_string())
            .with_property_filter(
                crate::models::PropertyFilter::new(
                    "$.status".to_string(),
                    FilterOperator::Equals,
                    json!("open"),
                )
                .unwrap(),
            );

        let results = service.query_nodes(filter).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].content, "Open task");
    }

    /// A property-filtered query must see every row of the type, not a capped
    /// prefix: filtering happens in memory, so a fetch cap silently dropped any
    /// match stored past it. The lone match here is inserted after 10,000
    /// non-matching rows — beyond the old cap.
    #[tokio::test]
    async fn test_query_with_property_filters_sees_rows_past_ten_thousand() {
        let (service, _temp) = create_test_service().await;

        let mut rows: Vec<_> = (0..10_000)
            .map(|i| {
                (
                    test_id(&format!("done-{i}")),
                    "task".to_string(),
                    format!("Done task {i}"),
                    None,
                    i as f64,
                    json!({"status": "done"}),
                )
            })
            .collect();
        rows.push((
            test_id("open-last"),
            "task".to_string(),
            "Open task".to_string(),
            None,
            10_000.0,
            json!({"status": "open"}),
        ));
        service.bulk_create_hierarchy(rows).await.unwrap();

        let filter = NodeFilter::new()
            .with_node_type("task".to_string())
            .with_property_filter(
                crate::models::PropertyFilter::new(
                    "$.status".to_string(),
                    FilterOperator::Equals,
                    json!("open"),
                )
                .unwrap(),
            );

        let results = service.query_nodes(filter).await.unwrap();
        assert_eq!(
            results.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            vec![test_id("open-last")],
            "the match past the first 10,000 rows must not be dropped"
        );
    }

    #[tokio::test]
    async fn test_schema_node_operations() {
        let (service, _temp) = create_test_service().await;

        // Get the task schema (seeded at startup)
        let schema = service.get_schema_node("task").await.unwrap();
        assert!(schema.is_some());
        let schema = schema.unwrap();
        assert!(!schema.fields.is_empty());
    }

    #[tokio::test]
    async fn test_get_all_schemas() {
        let (service, _temp) = create_test_service().await;

        let schemas = service.get_all_schemas().await.unwrap();
        assert!(!schemas.is_empty());

        // Should include core schemas
        let task_schema = schemas.iter().find(|s| s.envelope.id == "task");
        assert!(task_schema.is_some());
    }

    #[tokio::test]
    async fn test_extract_mentions_simple() {
        let content = "See [@Node](nodespace://550e8400-e29b-41d4-a716-446655440000) for details";
        let mentions = extract_mentions(content);
        assert_eq!(mentions.len(), 1);
        assert!(mentions.contains(&"550e8400-e29b-41d4-a716-446655440000".to_string()));
    }

    #[tokio::test]
    async fn test_extract_mentions_date() {
        let content = "Today is nodespace://2025-10-24";
        let mentions = extract_mentions(content);
        assert_eq!(mentions.len(), 1);
        assert!(mentions.contains(&"2025-10-24".to_string()));
    }

    #[test]
    fn test_extract_mentions_wikilink_uuid_and_date() {
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        let content = format!("See [[{uuid}]] and the log for [[2025-10-24]].");
        let mentions = extract_mentions(&content);
        assert_eq!(mentions.len(), 2);
        assert!(mentions.contains(&uuid.to_string()));
        assert!(mentions.contains(&"2025-10-24".to_string()));
    }

    #[test]
    fn test_extract_mentions_wikilink_strips_node_prefix() {
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        let content = format!("Ref [[node/{uuid}]]");
        let mentions = extract_mentions(&content);
        assert_eq!(mentions, vec![uuid.to_string()]);
    }

    #[test]
    fn test_extract_mentions_wikilink_ignores_non_ids() {
        // A bracketed phrase (has whitespace / isn't a valid id) is not a mention;
        // a token that isn't a UUID or date is filtered by is_valid_node_id.
        let content = "[[some page title]] and [[not-a-real-id]] and [[]]";
        let mentions = extract_mentions(content);
        assert!(mentions.is_empty());
    }

    #[test]
    fn test_extract_mentions_wikilink_nested_brackets_not_a_mention() {
        // Malformed nesting corrupts the captured token with a stray bracket, which
        // is_valid_node_id rejects — a triple-bracketed id is not a mention.
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        let content = format!("[[[{uuid}]]]");
        assert!(extract_mentions(&content).is_empty());
    }

    #[test]
    fn test_extract_mentions_wikilink_dedups_with_markdown_form() {
        // The same id referenced once as a wikilink and once as a markdown link is a
        // single mention; a second distinct id adds one more.
        let a = "550e8400-e29b-41d4-a716-446655440000";
        let b = "6ba7b810-9dad-11d1-80b4-00c04fd430c8";
        let content = format!("[[{a}]] then [@X](nodespace://{a}) and [[{b}]]");
        let mut mentions = extract_mentions(&content);
        mentions.sort();
        assert_eq!(mentions, vec![a.to_string(), b.to_string()]);
    }

    #[tokio::test]
    async fn test_is_valid_node_id_uuid() {
        assert!(is_valid_node_id("550e8400-e29b-41d4-a716-446655440000"));
        assert!(!is_valid_node_id("invalid-id"));
        assert!(!is_valid_node_id(""));
    }

    #[tokio::test]
    async fn test_is_valid_node_id_date() {
        assert!(is_valid_node_id("2025-10-24"));
        assert!(!is_valid_node_id("2025-13-24")); // Invalid month
        assert!(!is_valid_node_id("25-10-24")); // Wrong year format
    }

    // C3b: container rule enforcement tests
    #[tokio::test]
    async fn test_move_node_rejects_non_container_parent() {
        let (service, _temp) = create_test_service().await;

        // query nodes cannot have children
        let leaf = Node::new("query".to_string(), "my query".to_string(), json!({}));
        let leaf_id = service.create_node(leaf).await.unwrap();

        let child = Node::new("text".to_string(), "child".to_string(), json!({}));
        let child_id = service.create_node(child).await.unwrap();
        let child_node = service.get_node(&child_id).await.unwrap().unwrap();

        let result = service
            .move_node(
                &child_id,
                child_node.version,
                Some(&leaf_id),
                crate::services::InsertPosition::End,
            )
            .await;

        assert!(
            matches!(&result, Err(NodeServiceError::TreeInvariantViolation(v)) if v.rule == crate::db::TreeInvariantRule::ChildrenNone),
            "move_node should reject a parent that takes no children; got: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_move_node_accepts_container_parent() {
        let (service, _temp) = create_test_service().await;

        let container = Node::new("text".to_string(), "container".to_string(), json!({}));
        let container_id = service.create_node(container).await.unwrap();

        let child = Node::new("text".to_string(), "child".to_string(), json!({}));
        let child_id = service.create_node(child).await.unwrap();
        let child_node = service.get_node(&child_id).await.unwrap().unwrap();

        let result = service
            .move_node(
                &child_id,
                child_node.version,
                Some(&container_id),
                crate::services::InsertPosition::End,
            )
            .await;

        assert!(result.is_ok(), "move_node should accept a container parent");
    }

    /// ADR-069 §2/S4 regression test: `move_node` must bump the node's
    /// version BEFORE emitting any relationship event, not after. Before
    /// this fix, the move's relationship events were emitted
    /// first and the version bump — the write that makes the move
    /// OCC-safe — ran last, so a consumer could observe "the node moved"
    /// before that was durably true. Asserts the events arrive on the
    /// broadcast channel in the corrected order: `NodeUpdated` (the bump,
    /// emitted by the store notifier) before `RelationshipCreated`.
    #[tokio::test]
    async fn test_move_node_bumps_version_before_emitting_relationship_event() {
        let (service, _temp) = create_test_service().await;

        let container = Node::new("text".to_string(), "container".to_string(), json!({}));
        let container_id = service.create_node(container).await.unwrap();

        let child = Node::new("text".to_string(), "child".to_string(), json!({}));
        let child_id = service.create_node(child).await.unwrap();
        let child_node = service.get_node(&child_id).await.unwrap().unwrap();

        let mut rx = service.subscribe_to_events();

        service
            .move_node(
                &child_id,
                child_node.version,
                Some(&container_id),
                crate::services::InsertPosition::End,
            )
            .await
            .unwrap();

        // Drain events in arrival order and record their kinds up to the
        // new edge's event.
        let mut saw_node_updated_first = false;
        let mut saw_new_edge = false;
        while let Ok(envelope) = rx.try_recv() {
            match envelope.event {
                DomainEvent::NodeUpdated { node_id, .. }
                    if node_id == child_id && !saw_new_edge =>
                {
                    saw_node_updated_first = true;
                }
                DomainEvent::RelationshipCreated { .. } => {
                    saw_new_edge = true;
                    assert!(
                        saw_node_updated_first,
                        "RelationshipCreated must not arrive before the version-bump \
                         NodeUpdated event — the move must be OCC-safe before it is announced"
                    );
                }
                _ => {}
            }
        }
        assert!(
            saw_new_edge,
            "expected a RelationshipCreated event for the move"
        );
    }

    /// Every `has_child` edge as `(parent, child, order)`, sorted, for
    /// asserting that a failed operation left the tree exactly as it was.
    async fn has_child_edges(service: &NodeService) -> Vec<(String, String, f64)> {
        service
            .store()
            .with_transaction(|tx| {
                Box::pin(async move {
                    let mut rows = tx
                        .conn()
                        .query(
                            "SELECT in_node, out_node, json_extract(properties, '$.order') \
                             FROM relationship WHERE relationship_type = 'has_child' \
                             ORDER BY in_node, out_node",
                            (),
                        )
                        .await?;
                    let mut edges = Vec::new();
                    while let Some(row) = rows.next().await? {
                        edges.push((row.get(0)?, row.get(1)?, row.get(2)?));
                    }
                    Ok(edges)
                })
            })
            .await
            .unwrap()
    }

    /// The steps `move_node` composes — the store move with its sibling
    /// re-spread, then the version-checked bump — are one unit of work.
    /// This runs them in one `with_transaction`, forces the bump to conflict,
    /// and asserts the edge write and the re-spread rolled back with it and
    /// no event escaped. Unlike the concurrent test below, it does not
    /// depend on scheduling.
    #[tokio::test]
    async fn test_move_node_bump_conflict_rolls_back_edge_and_respread() {
        let (service, _temp) = create_test_service().await;

        let old_parent = Node::new("text".to_string(), "old parent".to_string(), json!({}));
        let old_parent_id = service.create_node(old_parent).await.unwrap();
        let new_parent = Node::new("text".to_string(), "new parent".to_string(), json!({}));
        let new_parent_id = service.create_node(new_parent).await.unwrap();
        let create_child = |parent_id: &str, content: &str| {
            service.create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: content.to_string(),
                parent_id: Some(parent_id.to_string()),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
        };
        let first_id = create_child(&new_parent_id, "first").await.unwrap();
        let second_id = create_child(&new_parent_id, "second").await.unwrap();
        let moving_id = create_child(&old_parent_id, "moving").await.unwrap();
        collapse_sibling_gap(&service, &first_id, &second_id).await;

        let edges_before = has_child_edges(&service).await;
        let version = service.get_node(&moving_id).await.unwrap().unwrap().version;
        let mut rx = service.subscribe_to_events();

        let service_for_tx = service.clone();
        let (move_id, move_target, after_id) =
            (moving_id.clone(), new_parent_id.clone(), first_id.clone());
        let result: Result<(), NodeServiceError> = service
            .with_transaction(move |tx| {
                Box::pin(async move {
                    let moved = SqliteStore::move_node_in_tx(
                        tx.store_tx(),
                        &move_id,
                        Some(&move_target),
                        Some(&after_id),
                    )
                    .await
                    .map_err(NodeServiceError::from_store)?;
                    assert!(
                        !moved.placement.respread.is_empty(),
                        "inserting into the collapsed gap must re-spread a sibling"
                    );

                    // A concurrent writer bumped the node after the move.
                    service_for_tx
                        .update_node_with_version_bump_in_tx(tx, &move_id, version - 1)
                        .await?;
                    Ok(())
                })
            })
            .await;

        assert!(
            matches!(result, Err(NodeServiceError::VersionConflict { .. })),
            "the forced bump conflict must propagate, got {result:?}"
        );
        assert_eq!(
            has_child_edges(&service).await,
            edges_before,
            "the edge write and the sibling re-spread must roll back with the failed bump"
        );
        assert!(
            rx.try_recv().is_err(),
            "no event may escape a rolled-back transaction"
        );
    }

    /// Set two siblings' order keys closer than `MIN_GAP`, so inserting
    /// between them forces a re-spread of their keys.
    async fn collapse_sibling_gap(service: &NodeService, first_id: &str, second_id: &str) {
        let (first, second) = (first_id.to_string(), second_id.to_string());
        service
            .store()
            .with_transaction(move |tx| {
                Box::pin(async move {
                    for (id, order) in [(first, 1.0), (second, 1.00001)] {
                        tx.conn()
                            .execute(
                                "UPDATE relationship SET properties = json_set(properties, '$.order', ?1) \
                                 WHERE out_node = ?2 AND relationship_type = 'has_child'",
                                libsql::params![order, id],
                            )
                            .await?;
                    }
                    Ok(())
                })
            })
            .await
            .unwrap();
    }

    /// `move_node` checks the version through a pooled reader before it
    /// writes. A concurrent writer that bumps the node after that check must
    /// fail the move at its in-transaction bump, and the edge write and the
    /// sibling re-spread it triggered must roll back with it: nothing moves
    /// and nothing is announced. The writer holds the write guard with its
    /// bump uncommitted, so the move's pre-check reads the old version and
    /// passes, then queues on the guard behind the writer.
    ///
    /// The 200ms wait before releasing the writer is best-effort: the write
    /// guard exposes no waiter count, so on a badly stalled machine the move
    /// could reach its pre-check only after the writer commits, fail there,
    /// and pass this test without reaching the transaction. The rollback
    /// itself is covered deterministically by
    /// `test_move_node_bump_conflict_rolls_back_edge_and_respread`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_move_node_version_conflict_after_check_rolls_back_move_and_respread() {
        let (service, _temp) = create_test_service().await;

        let old_parent = Node::new("text".to_string(), "old parent".to_string(), json!({}));
        let old_parent_id = service.create_node(old_parent).await.unwrap();
        let new_parent = Node::new("text".to_string(), "new parent".to_string(), json!({}));
        let new_parent_id = service.create_node(new_parent).await.unwrap();
        let create_child = |parent_id: &str, content: &str| {
            service.create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: content.to_string(),
                parent_id: Some(parent_id.to_string()),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
        };
        let first_id = create_child(&new_parent_id, "first").await.unwrap();
        let second_id = create_child(&new_parent_id, "second").await.unwrap();
        let moving_id = create_child(&old_parent_id, "moving").await.unwrap();
        collapse_sibling_gap(&service, &first_id, &second_id).await;

        let edges_before = has_child_edges(&service).await;
        let version = service.get_node(&moving_id).await.unwrap().unwrap().version;
        let mut rx = service.subscribe_to_events();

        let (held_tx, held_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let store = Arc::clone(service.store());
        let write_id = moving_id.clone();
        let writer = tokio::spawn(async move {
            store
                .with_transaction(move |tx| {
                    Box::pin(async move {
                        SqliteStore::update_node_with_version_check_in_tx(
                            tx,
                            &write_id,
                            version,
                            NodeUpdate {
                                content: Some("edited".to_string()),
                                ..Default::default()
                            },
                        )
                        .await?
                        .expect("the writer bumps the version the move expects");
                        held_tx.send(()).unwrap();
                        let _ = release_rx.await;
                        Ok(())
                    })
                })
                .await
        });
        held_rx.await.unwrap();

        let mover = service.clone();
        let (move_id, move_target, after_id) =
            (moving_id.clone(), new_parent_id.clone(), first_id.clone());
        let move_task = tokio::spawn(async move {
            mover
                .move_node(
                    &move_id,
                    version,
                    Some(&move_target),
                    crate::services::InsertPosition::After(&after_id),
                )
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !move_task.is_finished(),
            "the move must pass its version check and wait on the writer's guard"
        );
        release_tx.send(()).unwrap();
        writer.await.unwrap().unwrap();

        match move_task.await.unwrap() {
            Err(NodeServiceError::VersionConflict {
                node_id,
                expected_version,
                actual_version,
            }) => {
                assert_eq!(node_id, moving_id);
                assert_eq!(expected_version, version);
                assert_eq!(actual_version, version + 1);
            }
            other => panic!("expected VersionConflict, got {other:?}"),
        }
        assert_eq!(
            has_child_edges(&service).await,
            edges_before,
            "the edge write and the sibling re-spread must roll back with the failed bump"
        );
        while let Ok(envelope) = rx.try_recv() {
            assert!(
                !matches!(
                    envelope.event,
                    DomainEvent::RelationshipCreated { .. }
                        | DomainEvent::RelationshipUpdated { .. }
                        | DomainEvent::RelationshipDeleted { .. }
                ),
                "no relationship event may escape a rolled-back move, got {:?}",
                envelope.event
            );
        }
    }

    /// A parent with children `first`, `second`, `moving` (in that order),
    /// the gap between `first` and `second` collapsed so reordering `moving`
    /// between them forces a re-spread. Returns `(first, moving)`.
    async fn reorder_fixture(service: &NodeService) -> (String, String) {
        let parent = Node::new("text".to_string(), "parent".to_string(), json!({}));
        let parent_id = service.create_node(parent).await.unwrap();
        let mut ids = Vec::new();
        for content in ["first", "second", "moving"] {
            ids.push(
                service
                    .create_node_with_parent(CreateNodeParams {
                        id: None,
                        node_type: "text".to_string(),
                        content: content.to_string(),
                        parent_id: Some(parent_id.clone()),
                        position: crate::services::InsertPositionOwned::End,
                        properties: json!({}),
                        lifecycle_status: None,
                    })
                    .await
                    .unwrap(),
            );
        }
        collapse_sibling_gap(service, &ids[0], &ids[1]).await;
        (ids[0].clone(), ids[2].clone())
    }

    /// `reorder_node` bumps the version first inside its transaction, then
    /// reorders. When the reorder cannot proceed after a successful bump —
    /// here the node is a root by the time it reads its parent — the bump
    /// must roll back with it: same version, no `NodeUpdated`. Composes the
    /// two in-transaction steps in production order, so it does not depend
    /// on scheduling.
    #[tokio::test]
    async fn test_reorder_node_failed_reorder_rolls_back_bump() {
        let (service, _temp) = create_test_service().await;
        let root = Node::new("text".to_string(), "a root".to_string(), json!({}));
        let root_id = service.create_node(root).await.unwrap();
        let version = service.get_node(&root_id).await.unwrap().unwrap().version;
        let mut rx = service.subscribe_to_events();

        let service_for_tx = service.clone();
        let node_id = root_id.clone();
        let result: Result<(), NodeServiceError> = service
            .with_transaction(move |tx| {
                Box::pin(async move {
                    service_for_tx
                        .update_node_with_version_bump_in_tx(tx, &node_id, version)
                        .await?;
                    NodeService::reorder_child_in_tx(
                        tx,
                        &node_id,
                        crate::services::InsertPosition::Beginning,
                    )
                    .await?
                    .map(|_| ())
                    .ok_or_else(|| NodeServiceError::hierarchy_violation("the node is a root"))
                })
            })
            .await;

        assert!(
            matches!(result, Err(NodeServiceError::HierarchyViolation { .. })),
            "the reorder must fail on a root, got {result:?}"
        );
        assert_eq!(
            service.get_node(&root_id).await.unwrap().unwrap().version,
            version,
            "the bump must roll back with the failed reorder"
        );
        assert!(
            rx.try_recv().is_err(),
            "no event may escape a rolled-back transaction"
        );
    }

    /// Race `reorder_node` against a concurrent versioned writer that holds
    /// the write guard with its change uncommitted, so the reorder's pooled
    /// version check reads the old version and passes, then queues on the
    /// guard. The writer either edits the node's content or, with
    /// `make_root`, moves it to root. Either way the reorder's
    /// in-transaction bump must report `VersionConflict` before the reorder
    /// writes: no sibling order key changes and no relationship event is
    /// sent. The 200ms wait before releasing the writer is best-effort, as in
    /// `test_move_node_version_conflict_after_check_rolls_back_move_and_respread`.
    async fn race_reorder_against_versioned_writer(make_root: bool) {
        let (service, _temp) = create_test_service().await;
        let (first_id, moving_id) = reorder_fixture(&service).await;

        let edges_before = has_child_edges(&service).await;
        let version = service.get_node(&moving_id).await.unwrap().unwrap().version;
        let mut rx = service.subscribe_to_events();

        let (held_tx, held_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let store = Arc::clone(service.store());
        let write_id = moving_id.clone();
        let writer = tokio::spawn(async move {
            store
                .with_transaction(move |tx| {
                    Box::pin(async move {
                        if make_root {
                            SqliteStore::move_node_in_tx(tx, &write_id, None, None).await?;
                        }
                        SqliteStore::update_node_with_version_check_in_tx(
                            tx,
                            &write_id,
                            version,
                            NodeUpdate {
                                content: Some("edited".to_string()),
                                ..Default::default()
                            },
                        )
                        .await?
                        .expect("the writer bumps the version the reorder expects");
                        held_tx.send(()).unwrap();
                        let _ = release_rx.await;
                        Ok(())
                    })
                })
                .await
        });
        held_rx.await.unwrap();

        let reorderer = service.clone();
        let (node_id, after_id) = (moving_id.clone(), first_id.clone());
        let reorder_task = tokio::spawn(async move {
            reorderer
                .reorder_node(
                    &node_id,
                    version,
                    crate::services::InsertPosition::After(&after_id),
                )
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !reorder_task.is_finished(),
            "the reorder must pass its version check and wait on the writer's guard"
        );
        release_tx.send(()).unwrap();
        writer.await.unwrap().unwrap();

        match reorder_task.await.unwrap() {
            Err(NodeServiceError::VersionConflict {
                node_id,
                expected_version,
                actual_version,
            }) => {
                assert_eq!(node_id, moving_id);
                assert_eq!(expected_version, version);
                assert_eq!(actual_version, version + 1);
            }
            other => panic!("expected VersionConflict, got {other:?}"),
        }
        // Only the writer's own change may show: with `make_root`, the moved
        // node's edge is gone; every other order key is untouched.
        let expected_edges: Vec<_> = edges_before
            .into_iter()
            .filter(|(_, child, _)| !make_root || *child != moving_id)
            .collect();
        assert_eq!(
            has_child_edges(&service).await,
            expected_edges,
            "the lost reorder must not write any order key"
        );
        while let Ok(envelope) = rx.try_recv() {
            assert!(
                !matches!(envelope.event, DomainEvent::RelationshipUpdated { .. }),
                "no relationship event may escape a lost reorder, got {:?}",
                envelope.event
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_reorder_node_loses_to_concurrent_edit_with_version_conflict() {
        race_reorder_against_versioned_writer(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_reorder_node_loses_to_concurrent_move_to_root_with_version_conflict() {
        race_reorder_against_versioned_writer(true).await;
    }

    /// `End` is resolved inside the reorder's transaction. A writer holds the
    /// write guard with the last sibling already moved to the front; the
    /// reorder of the first sibling to `End` passes its pooled checks, queues
    /// on the guard, and must then land after the sibling that is last NOW
    /// (the middle one), not after the one that was last when it was called.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_reorder_node_end_resolves_against_order_committed_ahead_of_it() {
        let (service, _temp) = create_test_service().await;
        let (first_id, last_id) = reorder_fixture(&service).await;
        let version = service.get_node(&first_id).await.unwrap().unwrap().version;

        let (held_tx, held_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let store = Arc::clone(service.store());
        let front_id = last_id.clone();
        let writer = tokio::spawn(async move {
            store
                .with_transaction(move |tx| {
                    Box::pin(async move {
                        let parent = SqliteStore::get_parent_id_in_tx(tx, &front_id)
                            .await?
                            .expect("the fixture node has a parent");
                        SqliteStore::move_node_in_tx(tx, &front_id, Some(&parent), None).await?;
                        held_tx.send(()).unwrap();
                        let _ = release_rx.await;
                        Ok(())
                    })
                })
                .await
        });
        held_rx.await.unwrap();

        let reorderer = service.clone();
        let node_id = first_id.clone();
        let reorder_task = tokio::spawn(async move {
            reorderer
                .reorder_node(&node_id, version, crate::services::InsertPosition::End)
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !reorder_task.is_finished(),
            "the reorder must pass its pooled checks and wait on the writer's guard"
        );
        release_tx.send(()).unwrap();
        writer.await.unwrap().unwrap();
        reorder_task.await.unwrap().unwrap();

        let parent_id = service.get_parent(&first_id).await.unwrap().unwrap().id;
        let order: Vec<String> = service
            .get_children(&parent_id)
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(order.first(), Some(&last_id), "the front move must survive");
        assert_eq!(
            order.last(),
            Some(&first_id),
            "End must land after the sibling that is last at write time"
        );
        assert_eq!(order.len(), 3);
    }

    /// Place a root node at `End` under a parent while a writer holds the
    /// write guard with another node already attached last under that
    /// parent, uncommitted. The placement passes its pooled checks, queues on
    /// the guard, and must then land after the sibling that is last at write
    /// time, not after the one that was last (or before the first child, for
    /// a parent that was empty) when it was called. `via_create_parent_edge`
    /// places through `create_parent_edge` instead of `move_node`.
    async fn race_end_placement_against_sibling_writer(
        via_create_parent_edge: bool,
        parent_starts_empty: bool,
    ) {
        let (service, _temp) = create_test_service().await;
        let text = |content: &str| Node::new("text".to_string(), content.to_string(), json!({}));
        let parent_id = service.create_node(text("parent")).await.unwrap();
        let mut expected = Vec::new();
        if !parent_starts_empty {
            let existing = service
                .create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "text".to_string(),
                    content: "existing".to_string(),
                    parent_id: Some(parent_id.clone()),
                    position: crate::services::InsertPositionOwned::End,
                    properties: json!({}),
                    lifecycle_status: None,
                })
                .await
                .unwrap();
            expected.push(existing);
        }
        // The writer attaches its node after the existing child, if any.
        let writer_after = expected.first().cloned();
        let concurrent_id = service.create_node(text("concurrent")).await.unwrap();
        let placed_id = service.create_node(text("placed")).await.unwrap();
        expected.push(concurrent_id.clone());
        expected.push(placed_id.clone());
        let version = service.get_node(&placed_id).await.unwrap().unwrap().version;

        let (held_tx, held_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let store = Arc::clone(service.store());
        let (writer_child, writer_parent) = (concurrent_id.clone(), parent_id.clone());
        let writer = tokio::spawn(async move {
            store
                .with_transaction(move |tx| {
                    Box::pin(async move {
                        SqliteStore::move_node_in_tx(
                            tx,
                            &writer_child,
                            Some(&writer_parent),
                            writer_after.as_deref(),
                        )
                        .await?;
                        held_tx.send(()).unwrap();
                        let _ = release_rx.await;
                        Ok(())
                    })
                })
                .await
        });
        held_rx.await.unwrap();

        let placer = service.clone();
        let (node_id, target) = (placed_id.clone(), parent_id.clone());
        let place_task = tokio::spawn(async move {
            if via_create_parent_edge {
                placer
                    .create_parent_edge(&node_id, &target, crate::services::InsertPosition::End)
                    .await
            } else {
                placer
                    .move_node(
                        &node_id,
                        version,
                        Some(&target),
                        crate::services::InsertPosition::End,
                    )
                    .await
                    .map(|_| ())
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !place_task.is_finished(),
            "the placement must pass its pooled checks and wait on the writer's guard"
        );
        release_tx.send(()).unwrap();
        writer.await.unwrap().unwrap();
        place_task.await.unwrap().unwrap();

        let order: Vec<String> = service
            .get_children(&parent_id)
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(
            order, expected,
            "End must land after the sibling that is last at write time"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_move_node_end_lands_after_a_sibling_committed_ahead_of_it() {
        race_end_placement_against_sibling_writer(false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_move_node_end_into_empty_parent_lands_after_a_child_committed_ahead_of_it() {
        race_end_placement_against_sibling_writer(false, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_create_parent_edge_end_lands_after_a_sibling_committed_ahead_of_it() {
        race_end_placement_against_sibling_writer(true, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_create_parent_edge_end_into_empty_parent_lands_after_a_child_committed_ahead_of_it(
    ) {
        race_end_placement_against_sibling_writer(true, true).await;
    }

    /// Two children created at `End` under one parent in a single
    /// transaction keep their creation order: the second resolves `End`
    /// against the first, which only that transaction can see yet.
    #[tokio::test]
    async fn test_end_creates_in_one_transaction_keep_their_order() {
        let (service, _temp) = create_test_service().await;
        let parent = Node::new("text".to_string(), "parent".to_string(), json!({}));
        let parent_id = service.create_node(parent).await.unwrap();

        let creator = service.clone();
        let tx_parent = parent_id.clone();
        let created: Vec<String> = service
            .with_transaction(move |tx| {
                Box::pin(async move {
                    let mut ids = Vec::new();
                    for content in ["first", "second"] {
                        ids.push(
                            creator
                                .create_node_with_parent_in_tx(
                                    tx,
                                    CreateNodeParams {
                                        id: None,
                                        node_type: "text".to_string(),
                                        content: content.to_string(),
                                        parent_id: Some(tx_parent.clone()),
                                        position: crate::services::InsertPositionOwned::End,
                                        properties: json!({}),
                                        lifecycle_status: None,
                                    },
                                )
                                .await?,
                        );
                    }
                    Ok(ids)
                })
            })
            .await
            .unwrap();

        let order: Vec<String> = service
            .get_children(&parent_id)
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(order, created, "End creates must keep their order");
    }

    /// The children of `parent_id` as the store orders them: by order key,
    /// then by edge id, as `respread_children` does.
    async fn children_in_store_order(service: &NodeService, parent_id: &str) -> Vec<String> {
        let parent_id = parent_id.to_string();
        service
            .store()
            .with_transaction(move |tx| {
                Box::pin(async move {
                    let mut rows = tx
                        .conn()
                        .query(
                            "SELECT out_node FROM relationship \
                             WHERE in_node = ?1 AND relationship_type = 'has_child' \
                             ORDER BY json_extract(properties, '$.order') ASC, id ASC",
                            libsql::params![parent_id],
                        )
                        .await?;
                    let mut children = Vec::new();
                    while let Some(row) = rows.next().await? {
                        children.push(row.get(0)?);
                    }
                    Ok(children)
                })
            })
            .await
            .unwrap()
    }

    /// `End` under a parent whose last two children share an order key lands
    /// after the one the store orders last, the tie broken by edge id as
    /// `respread_children` breaks it. Both id assignments are tried, so the
    /// test does not depend on which of two tied rows SQLite returns first.
    #[tokio::test]
    async fn test_end_placement_after_tied_last_siblings_lands_last() {
        for via_create_parent_edge in [false, true] {
            for (second_edge, third_edge) in [("aa-edge", "zz-edge"), ("zz-edge", "aa-edge")] {
                let (service, _temp) = create_test_service().await;
                let text =
                    |content: &str| Node::new("text".to_string(), content.to_string(), json!({}));
                let parent_id = service.create_node(text("parent")).await.unwrap();
                let mut children = Vec::new();
                for content in ["first", "second", "third"] {
                    children.push(
                        service
                            .create_node_with_parent(CreateNodeParams {
                                id: None,
                                node_type: "text".to_string(),
                                content: content.to_string(),
                                parent_id: Some(parent_id.clone()),
                                position: crate::services::InsertPositionOwned::End,
                                properties: json!({}),
                                lifecycle_status: None,
                            })
                            .await
                            .unwrap(),
                    );
                }
                // Tie the last two children at one key and fix their edge ids.
                let (tie_parent, tie_children) = (parent_id.clone(), children.clone());
                service
                    .store()
                    .with_transaction(move |tx| {
                        Box::pin(async move {
                            for (child, order, edge_id) in [
                                (&tie_children[0], 1.0, "mm-edge"),
                                (&tie_children[1], 2.0, second_edge),
                                (&tie_children[2], 2.0, third_edge),
                            ] {
                                tx.conn()
                                    .execute(
                                        "UPDATE relationship SET id = ?1, \
                                         properties = json_set(properties, '$.order', ?2) \
                                         WHERE in_node = ?3 AND out_node = ?4 \
                                         AND relationship_type = 'has_child'",
                                        libsql::params![
                                            edge_id,
                                            order,
                                            tie_parent.clone(),
                                            child.clone()
                                        ],
                                    )
                                    .await?;
                            }
                            Ok(())
                        })
                    })
                    .await
                    .unwrap();

                let placed_id = service.create_node(text("placed")).await.unwrap();
                if via_create_parent_edge {
                    service
                        .create_parent_edge(&placed_id, &parent_id, InsertPosition::End)
                        .await
                        .unwrap();
                } else {
                    let version = service.get_node(&placed_id).await.unwrap().unwrap().version;
                    service
                        .move_node(&placed_id, version, Some(&parent_id), InsertPosition::End)
                        .await
                        .unwrap();
                }

                let order = children_in_store_order(&service, &parent_id).await;
                assert_eq!(
                    order.last(),
                    Some(&placed_id),
                    "End must land after both tied children \
                     (create_parent_edge: {via_create_parent_edge}, edges: {second_edge}, \
                     {third_edge}), got {order:?}"
                );
                assert_eq!(order.len(), 4);
            }
        }
    }

    /// `create_parent_edge` at `End` for a child already under that parent is
    /// a no-op, decided under the write guard. A writer holds the guard with
    /// the child already moved to the front of the parent, uncommitted, so
    /// the call reads the child as elsewhere and queues on the guard. Once
    /// the move commits, the call must leave the child first and announce no
    /// edge.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_create_parent_edge_end_is_a_no_op_for_a_child_moved_under_the_parent_ahead_of_it()
    {
        let (service, _temp) = create_test_service().await;
        let text = |content: &str| Node::new("text".to_string(), content.to_string(), json!({}));
        let parent_id = service.create_node(text("parent")).await.unwrap();
        let elsewhere_id = service.create_node(text("elsewhere")).await.unwrap();
        let sibling_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "sibling".to_string(),
                parent_id: Some(parent_id.clone()),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let child_id = service.create_node(text("child")).await.unwrap();
        service
            .create_parent_edge(&child_id, &elsewhere_id, InsertPosition::End)
            .await
            .unwrap();
        let mut rx = service.subscribe_to_events();

        let (held_tx, held_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let store = Arc::clone(service.store());
        let (moving, target) = (child_id.clone(), parent_id.clone());
        let writer = tokio::spawn(async move {
            store
                .with_transaction(move |tx| {
                    Box::pin(async move {
                        SqliteStore::move_node_in_tx(tx, &moving, Some(&target), None).await?;
                        held_tx.send(()).unwrap();
                        let _ = release_rx.await;
                        Ok(())
                    })
                })
                .await
        });
        held_rx.await.unwrap();

        let placer = service.clone();
        let (edge_child, edge_parent) = (child_id.clone(), parent_id.clone());
        let place_task = tokio::spawn(async move {
            placer
                .create_parent_edge(&edge_child, &edge_parent, InsertPosition::End)
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !place_task.is_finished(),
            "the call must read the child as elsewhere and wait on the writer's guard"
        );
        release_tx.send(()).unwrap();
        writer.await.unwrap().unwrap();
        place_task.await.unwrap().unwrap();

        let order: Vec<String> = service
            .get_children(&parent_id)
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(
            order,
            vec![child_id.clone(), sibling_id],
            "the existing edge must be left where the committed move put it"
        );
        while let Ok(envelope) = rx.try_recv() {
            assert!(
                !matches!(
                    &envelope.event,
                    DomainEvent::RelationshipCreated { .. }
                        | DomainEvent::RelationshipUpdated { .. }
                        | DomainEvent::RelationshipDeleted { .. }
                ),
                "a no-op must announce no edge, got {:?}",
                envelope.event
            );
        }
    }

    #[tokio::test]
    async fn test_reparenting_a_collection_member_is_rejected() {
        // ADR-059 §2 (reparent side): a content node that holds a `member_of` edge
        // is a root member; moving it under a parent would make it a forbidden
        // interior member. The store-level guard rejects it and must NOT silently
        // drop the membership.
        // A move to root stays allowed.
        let (service, _temp) = create_test_service().await;

        let coll = Node::new("collection".to_string(), "Coll".to_string(), json!({}));
        let coll_id = service.create_node(coll).await.unwrap();

        let root = Node::new("text".to_string(), "root doc".to_string(), json!({}));
        let root_id = service.create_node(root).await.unwrap();
        service
            .create_relationship(&root_id, "member_of", &coll_id, json!({}))
            .await
            .unwrap();

        let parent = Node::new("text".to_string(), "a parent".to_string(), json!({}));
        let parent_id = service.create_node(parent).await.unwrap();

        // A move_node reparent is rejected, naming the collection.
        let root_node = service.get_node(&root_id).await.unwrap().unwrap();
        let err = service
            .move_node(
                &root_id,
                root_node.version,
                Some(&parent_id),
                crate::services::InsertPosition::End,
            )
            .await
            .expect_err("reparenting a collection member via move_node must be rejected");
        match &err {
            NodeServiceError::TreeInvariantViolation(v) => {
                assert_eq!(v.rule, crate::db::TreeInvariantRule::MemberOfNotRoot);
                assert_eq!(v.node_id.as_deref(), Some(root_id.as_str()));
                assert_eq!(v.related_ids, vec![coll_id.clone()]);
            }
            other => panic!("expected a MemberOfNotRoot refusal, got {other:?}"),
        }

        // The rejected move did not drop the membership: a second attempt rejects.
        let root_node = service.get_node(&root_id).await.unwrap().unwrap();
        let again = service
            .move_node(
                &root_id,
                root_node.version,
                Some(&parent_id),
                crate::services::InsertPosition::End,
            )
            .await;
        assert!(
            again.is_err(),
            "membership must be intact after a rejected move; got: {:?}",
            again
        );

        // Moving a member to root (new_parent = None) is still allowed.
        let root_node = service.get_node(&root_id).await.unwrap().unwrap();
        let to_root = service
            .move_node(
                &root_id,
                root_node.version,
                None,
                crate::services::InsertPosition::End,
            )
            .await;
        assert!(
            to_root.is_ok(),
            "moving a collection member to root must remain allowed; got: {:?}",
            to_root
        );
    }

    /// How a `has_child` edge is written through the relationship API: each
    /// reaches a different store insert site.
    #[derive(Debug, Clone, Copy)]
    enum HasChildPath {
        /// No `order` — `append_child_edge`.
        AutoOrder,
        /// Explicit `order` — `create_generic_relationship`.
        ExplicitOrder,
        /// `create_relationship_in_tx` — `create_generic_relationship_in_tx`.
        InTx,
    }

    const HAS_CHILD_PATHS: [HasChildPath; 3] = [
        HasChildPath::AutoOrder,
        HasChildPath::ExplicitOrder,
        HasChildPath::InTx,
    ];

    async fn create_has_child_via(
        service: &NodeService,
        path: HasChildPath,
        parent_id: &str,
        child_id: &str,
    ) -> Result<(), NodeServiceError> {
        match path {
            HasChildPath::AutoOrder => service
                .create_relationship(parent_id, "has_child", child_id, json!({}))
                .await
                .map(|_| ()),
            HasChildPath::ExplicitOrder => service
                .create_relationship(parent_id, "has_child", child_id, json!({ "order": 1.0 }))
                .await
                .map(|_| ()),
            HasChildPath::InTx => {
                let service_for_tx = service.clone();
                let (parent, child) = (parent_id.to_string(), child_id.to_string());
                service
                    .with_transaction(move |tx| {
                        let service = service_for_tx.clone();
                        let (parent, child) = (parent.clone(), child.clone());
                        Box::pin(async move {
                            service
                                .create_relationship_in_tx(
                                    tx,
                                    &parent,
                                    "has_child",
                                    &child,
                                    json!({ "order": 1.0 }),
                                )
                                .await
                                .map(|_| ())
                        })
                    })
                    .await
            }
        }
    }

    async fn create_text(service: &NodeService, content: &str) -> String {
        service
            .create_node(Node::new(
                "text".to_string(),
                content.to_string(),
                json!({}),
            ))
            .await
            .unwrap()
    }

    /// The stored `order` of the `in_node -[rel_type]-> out_node` edge, as
    /// SQLite sees it: its type and its value. `None` when there is no edge.
    async fn stored_edge_order(
        service: &NodeService,
        in_node: &str,
        out_node: &str,
        rel_type: &str,
    ) -> Option<(String, f64)> {
        let mut rows = service
            .store()
            .read()
            .await
            .unwrap()
            .query(
                "SELECT typeof(json_extract(properties, '$.order')), \
                        CAST(json_extract(properties, '$.order') AS REAL) \
                 FROM relationship \
                 WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = ?3",
                libsql::params![
                    in_node.to_string(),
                    out_node.to_string(),
                    rel_type.to_string()
                ],
            )
            .await
            .unwrap();
        let row = rows.next().await.unwrap()?;
        Some((row.get(0).unwrap(), row.get(1).unwrap()))
    }

    /// `parent -has_child-> child` with `edge_data`, through
    /// `create_relationship_in_tx`, the path an invariant play's
    /// `add_relationship` action takes.
    async fn create_has_child_in_tx(
        service: &NodeService,
        parent_id: &str,
        child_id: &str,
        edge_data: serde_json::Value,
    ) -> Result<(), NodeServiceError> {
        let service_for_tx = service.clone();
        let (parent, child) = (parent_id.to_string(), child_id.to_string());
        service
            .with_transaction(move |tx| {
                Box::pin(async move {
                    service_for_tx
                        .create_relationship_in_tx(tx, &parent, "has_child", &child, edge_data)
                        .await
                        .map(|_| ())
                })
            })
            .await
    }

    /// A whole-number `order` a caller gives a `member_of` or `has_child`
    /// edge (`{"order": 5}`, as JSON from the CLI or the frontend carries a
    /// whole number) is stored and announced as a float, on every path that
    /// takes a caller's order.
    #[tokio::test]
    async fn a_whole_number_edge_order_is_stored_as_a_float() {
        let (service, _temp) = create_test_service().await;
        let collection = service
            .create_node(Node::new(
                "collection".to_string(),
                "orders".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let member = create_text(&service, "member").await;
        let parent = create_text(&service, "parent").await;
        let child = create_text(&service, "child").await;
        let tx_child = create_text(&service, "tx child").await;
        let mut rx = service.subscribe_to_events();

        service
            .create_relationship(&member, "member_of", &collection, json!({ "order": 5 }))
            .await
            .unwrap();
        service
            .create_relationship(&parent, "has_child", &child, json!({ "order": 5 }))
            .await
            .unwrap();
        create_has_child_in_tx(&service, &parent, &tx_child, json!({ "order": 7 }))
            .await
            .unwrap();
        service
            .update_relationship_properties(
                &member,
                "member_of",
                &collection,
                json!({ "order": 9 }),
            )
            .await
            .unwrap();

        let real = |order: f64| Some(("real".to_string(), order));
        assert_eq!(
            stored_edge_order(&service, &member, &collection, "member_of").await,
            real(9.0)
        );
        assert_eq!(
            stored_edge_order(&service, &parent, &child, "has_child").await,
            real(5.0)
        );
        assert_eq!(
            stored_edge_order(&service, &parent, &tx_child, "has_child").await,
            real(7.0)
        );

        // The events carry the order as stored, not as the caller wrote it.
        let mut announced = Vec::new();
        while let Ok(envelope) = rx.try_recv() {
            match envelope.event {
                DomainEvent::RelationshipCreated { relationship }
                | DomainEvent::RelationshipUpdated { relationship } => {
                    announced.push(relationship.properties["order"].clone());
                }
                _ => {}
            }
        }
        assert_eq!(
            announced,
            vec![json!(5.0), json!(5.0), json!(7.0), json!(9.0)]
        );
    }

    /// An `order` that is not a number on a `member_of` or `has_child` edge
    /// is refused, and nothing is written.
    #[tokio::test]
    async fn a_non_numeric_edge_order_is_refused() {
        let (service, _temp) = create_test_service().await;
        let collection = service
            .create_node(Node::new(
                "collection".to_string(),
                "orders".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let member = create_text(&service, "member").await;
        let parent = create_text(&service, "parent").await;
        let child = create_text(&service, "child").await;

        for bad in [json!("5"), json!(true), json!([1])] {
            let edge_data = json!({ "order": bad });
            let refused = [
                service
                    .create_relationship(&member, "member_of", &collection, edge_data.clone())
                    .await
                    .map(|_| ()),
                service
                    .create_relationship(&parent, "has_child", &child, edge_data.clone())
                    .await
                    .map(|_| ()),
                create_has_child_in_tx(&service, &parent, &child, edge_data.clone()).await,
            ];
            for result in refused {
                assert!(
                    matches!(result, Err(NodeServiceError::InvalidUpdate(_))),
                    "order {bad} must be refused, got {result:?}"
                );
            }
            assert_eq!(
                stored_edge_order(&service, &member, &collection, "member_of").await,
                None
            );
            assert_eq!(
                stored_edge_order(&service, &parent, &child, "has_child").await,
                None
            );
        }

        service
            .create_relationship(&member, "member_of", &collection, json!({ "order": 1.0 }))
            .await
            .unwrap();
        let err = service
            .update_relationship_properties(
                &member,
                "member_of",
                &collection,
                json!({ "order": "first" }),
            )
            .await
            .expect_err("a non-numeric order must be refused on edit");
        assert!(
            matches!(err, NodeServiceError::InvalidUpdate(_)),
            "got {err:?}"
        );
        assert_eq!(
            stored_edge_order(&service, &member, &collection, "member_of").await,
            Some(("real".to_string(), 1.0)),
            "the refused edit must leave the stored order alone"
        );
    }

    /// An auto-ordered append to a collection or a parent that already holds
    /// an edge created with a whole-number `order` places after it.
    #[tokio::test]
    async fn an_auto_ordered_append_follows_a_whole_number_order() {
        let (service, _temp) = create_test_service().await;
        let collection = service
            .create_node(Node::new(
                "collection".to_string(),
                "orders".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let first_member = create_text(&service, "first member").await;
        let next_member = create_text(&service, "next member").await;
        let parent = create_text(&service, "parent").await;
        let first_child = create_text(&service, "first child").await;
        let next_child = create_text(&service, "next child").await;

        service
            .create_relationship(
                &first_member,
                "member_of",
                &collection,
                json!({ "order": 5 }),
            )
            .await
            .unwrap();
        service
            .create_relationship(&next_member, "member_of", &collection, json!({}))
            .await
            .unwrap();
        service
            .create_relationship(&parent, "has_child", &first_child, json!({ "order": 5 }))
            .await
            .unwrap();
        service
            .create_relationship(&parent, "has_child", &next_child, json!({}))
            .await
            .unwrap();

        assert_eq!(
            stored_edge_order(&service, &next_member, &collection, "member_of").await,
            Some(("real".to_string(), 6.0))
        );
        assert_eq!(
            stored_edge_order(&service, &parent, &next_child, "has_child").await,
            Some(("real".to_string(), 6.0))
        );
    }

    #[tokio::test]
    async fn test_has_child_relationship_refuses_a_cycle() {
        // `root → mid → leaf`; `leaf has_child root` would make `root` its own
        // ancestor. Every relationship-API path must refuse it, typed, and
        // write nothing.
        for path in HAS_CHILD_PATHS {
            let (service, _temp) = create_test_service().await;
            let root = create_text(&service, "root").await;
            let mid = create_text(&service, "mid").await;
            let leaf = create_text(&service, "leaf").await;
            create_has_child_via(&service, path, &root, &mid)
                .await
                .unwrap();
            create_has_child_via(&service, path, &mid, &leaf)
                .await
                .unwrap();

            let err = create_has_child_via(&service, path, &leaf, &root)
                .await
                .expect_err("closing a has_child cycle must be refused");
            match &err {
                NodeServiceError::TreeInvariantViolation(v) => {
                    assert_eq!(v.rule, crate::db::TreeInvariantRule::Cycle, "{path:?}");
                    assert_eq!(v.node_id.as_deref(), Some(root.as_str()), "{path:?}");
                    assert_eq!(v.related_ids, vec![leaf.clone()], "{path:?}");
                }
                other => panic!("{path:?}: expected a Cycle refusal, got {other:?}"),
            }
            assert_eq!(
                service.store.get_parent_id(&root).await.unwrap(),
                None,
                "{path:?}: the refused edge must not be written"
            );
        }
    }

    #[tokio::test]
    async fn test_move_node_under_itself_is_refused() {
        let (service, _temp) = create_test_service().await;
        let node = create_text(&service, "alone").await;
        let version = service.get_node(&node).await.unwrap().unwrap().version;

        let err = service
            .move_node(
                &node,
                version,
                Some(&node),
                crate::services::InsertPosition::End,
            )
            .await
            .expect_err("a node cannot be moved under itself");
        match &err {
            NodeServiceError::TreeInvariantViolation(v) => {
                assert_eq!(v.rule, crate::db::TreeInvariantRule::Cycle);
            }
            other => panic!("expected a Cycle refusal, got {other:?}"),
        }
        assert_eq!(service.store.get_parent_id(&node).await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_has_child_relationship_refuses_a_self_edge() {
        for path in HAS_CHILD_PATHS {
            let (service, _temp) = create_test_service().await;
            let node = create_text(&service, "alone").await;

            let err = create_has_child_via(&service, path, &node, &node)
                .await
                .expect_err("a node cannot be its own child");
            match &err {
                NodeServiceError::TreeInvariantViolation(v) => {
                    assert_eq!(v.rule, crate::db::TreeInvariantRule::Cycle, "{path:?}");
                }
                other => panic!("{path:?}: expected a Cycle refusal, got {other:?}"),
            }
            assert_eq!(service.store.get_parent_id(&node).await.unwrap(), None);
        }
    }

    #[tokio::test]
    async fn test_has_child_relationship_refuses_parenting_a_collection_member() {
        // ADR-059 §2: a root member of a collection must stay a root. The
        // refusal names the collection and leaves the membership in place.
        for path in HAS_CHILD_PATHS {
            let (service, _temp) = create_test_service().await;
            let coll = service
                .create_node(Node::new(
                    "collection".to_string(),
                    "Coll".to_string(),
                    json!({}),
                ))
                .await
                .unwrap();
            let member = create_text(&service, "member").await;
            service
                .create_relationship(&member, "member_of", &coll, json!({}))
                .await
                .unwrap();
            let parent = create_text(&service, "parent").await;

            let err = create_has_child_via(&service, path, &parent, &member)
                .await
                .expect_err("giving a collection member a parent must be refused");
            match &err {
                NodeServiceError::TreeInvariantViolation(v) => {
                    assert_eq!(
                        v.rule,
                        crate::db::TreeInvariantRule::MemberOfNotRoot,
                        "{path:?}"
                    );
                    assert_eq!(v.node_id.as_deref(), Some(member.as_str()), "{path:?}");
                    assert_eq!(v.related_ids, vec![coll.clone()], "{path:?}");
                }
                other => panic!("{path:?}: expected a MemberOfNotRoot refusal, got {other:?}"),
            }
            assert_eq!(service.store.get_parent_id(&member).await.unwrap(), None);
            assert_eq!(
                service.store.get_node_memberships(&member).await.unwrap(),
                vec![coll.clone()],
                "{path:?}: the refusal must not drop the membership"
            );
        }
    }

    #[tokio::test]
    async fn test_has_child_relationship_allows_a_person_member() {
        // A `person`'s membership says who belongs to a collection, not where
        // content is filed, so it is exempt from the root-only rule.
        for path in HAS_CHILD_PATHS {
            let (service, _temp) = create_test_service().await;
            let coll = service
                .create_node(Node::new(
                    "collection".to_string(),
                    "Coll".to_string(),
                    json!({}),
                ))
                .await
                .unwrap();
            let person = service
                .create_node(Node::new("person".to_string(), String::new(), json!({})))
                .await
                .unwrap();
            service
                .create_relationship(&person, "member_of", &coll, json!({}))
                .await
                .unwrap();
            let parent = create_text(&service, "parent").await;

            create_has_child_via(&service, path, &parent, &person)
                .await
                .unwrap_or_else(|e| panic!("{path:?}: a person member may gain a parent: {e:?}"));
            assert_eq!(
                service.store.get_parent_id(&person).await.unwrap(),
                Some(parent.clone())
            );
        }
    }

    /// `create_node_with_parent` must reject an unknown node type before it
    /// auto-creates a missing date parent.
    #[tokio::test]
    async fn test_create_node_with_parent_unknown_type_leaves_no_date_parent() {
        let (service, _temp) = create_test_service().await;

        let result = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "not-a-real-type".to_string(),
                content: "content".to_string(),
                parent_id: Some("2026-09-25".to_string()),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await;

        assert!(
            matches!(result, Err(NodeServiceError::UnknownNodeType { .. })),
            "expected UnknownNodeType; got: {:?}",
            result
        );
        assert!(
            service
                .store
                .get_node("2026-09-25")
                .await
                .unwrap()
                .is_none(),
            "a rejected create must not leave an auto-created date parent behind"
        );
    }

    /// A create under a missing date page that fails a later check (lifecycle
    /// status, property validation) leaves no date page behind, and a
    /// successful one still creates it.
    #[tokio::test]
    async fn test_create_node_with_parent_later_rejection_leaves_no_date_parent() {
        let (service, _temp) = create_test_service().await;
        let params = |date: &str, lifecycle_status: Option<&str>, properties| CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: "content".to_string(),
            parent_id: Some(date.to_string()),
            position: crate::services::InsertPositionOwned::End,
            properties,
            lifecycle_status: lifecycle_status.map(str::to_string),
        };

        let bad_status = service
            .create_node_with_parent(params("2027-01-01", Some("bogus"), json!({})))
            .await;
        assert!(
            bad_status.is_err(),
            "an invalid lifecycle_status is refused"
        );
        let bad_property = service
            .create_node_with_parent(params("2027-01-02", None, json!({ "status": "bogus" })))
            .await;
        assert!(
            bad_property.is_err(),
            "an invalid property value is refused"
        );
        for date in ["2027-01-01", "2027-01-02"] {
            assert!(
                service.store.get_node(date).await.unwrap().is_none(),
                "a rejected create must not leave the date page {date} behind"
            );
        }

        let created = service
            .create_node_with_parent(params("2027-01-03", None, json!({})))
            .await
            .unwrap();
        assert!(service
            .store
            .get_node("2027-01-03")
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            service.get_parent(&created).await.unwrap().unwrap().id,
            "2027-01-03"
        );
    }

    /// A caller-supplied id for a non-date/non-schema node must be a UUID —
    /// there is no `test-` prefix exemption in the shipped validation path.
    #[tokio::test]
    async fn test_create_node_with_parent_rejects_test_prefixed_id() {
        let (service, _temp) = create_test_service().await;

        let result = service
            .create_node_with_parent(CreateNodeParams {
                id: Some("test-not-a-uuid".to_string()),
                node_type: "text".to_string(),
                content: "hello".to_string(),
                parent_id: None,
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await;

        assert!(
            matches!(result, Err(NodeServiceError::InvalidUpdate(_))),
            "a non-UUID id must be rejected regardless of prefix; got: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_create_node_with_parent_rejects_non_container() {
        let (service, _temp) = create_test_service().await;

        let leaf = Node::new("query".to_string(), "leaf query".to_string(), json!({}));
        let leaf_id = service.create_node(leaf).await.unwrap();

        let result = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "child".to_string(),
                parent_id: Some(leaf_id.clone()),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await;

        assert!(
            matches!(&result, Err(NodeServiceError::TreeInvariantViolation(v)) if v.rule == crate::db::TreeInvariantRule::ChildrenNone),
            "create_node_with_parent should reject a parent that takes no children; got: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_create_node_with_parent_accepts_container() {
        let (service, _temp) = create_test_service().await;

        let container = Node::new("text".to_string(), "container".to_string(), json!({}));
        let container_id = service.create_node(container).await.unwrap();

        let result = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "child".to_string(),
                parent_id: Some(container_id),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await;

        assert!(
            result.is_ok(),
            "create_node_with_parent should accept a container parent"
        );
    }

    /// A node created with a parent commits with a NULL title, and one created
    /// without a parent is titled from its content — through both the
    /// standalone and the `_in_tx` entry points. The node row is inserted
    /// before its parent edge in the same transaction, so the create path must
    /// be told rootness rather than look it up.
    #[tokio::test]
    async fn test_create_node_with_parent_titles_only_roots() {
        let (service, _temp) = create_test_service().await;

        let params = |content: &str, parent_id: Option<String>| CreateNodeParams {
            id: None,
            node_type: "text".to_string(),
            content: content.to_string(),
            parent_id,
            position: crate::services::InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };

        let root_id = service
            .create_node_with_parent(params("a root", None))
            .await
            .unwrap();
        let child_id = service
            .create_node_with_parent(params("a child", Some(root_id.clone())))
            .await
            .unwrap();

        let service_for_tx = service.clone();
        let child_params = params("a child in tx", Some(root_id.clone()));
        let root_params = params("a root in tx", None);
        let (tx_child_id, tx_root_id) = service
            .with_transaction(move |tx| {
                Box::pin(async move {
                    let child = service_for_tx
                        .create_node_with_parent_in_tx(tx, child_params)
                        .await?;
                    let root = service_for_tx
                        .create_node_with_parent_in_tx(tx, root_params)
                        .await?;
                    Ok((child, root))
                })
            })
            .await
            .unwrap();

        let title = |id: String| {
            let service = service.clone();
            async move { service.get_node(&id).await.unwrap().unwrap().title }
        };
        assert_eq!(title(root_id).await.as_deref(), Some("a root"));
        assert_eq!(title(tx_root_id).await.as_deref(), Some("a root in tx"));
        assert_eq!(title(child_id).await, None);
        assert_eq!(title(tx_child_id).await, None);
    }

    /// ADR-069 S2 regression test: an induced failure between the node
    /// insert and the parent-edge insert must leave NO node row and add NO
    /// `get_roots()` entry — the orphaned-root hazard `create_node_with_parent`
    /// used to have when the two writes were separate transactions. Exercises
    /// the real `NodeService::with_transaction` seam and the same
    /// `create_node_in_tx` primitive `create_node_with_parent` composes,
    /// returning an error after the node insert instead of calling
    /// `create_parent_edge_in_tx` — this is exactly the failure-after-
    /// validation case a doomed second write represents.
    #[tokio::test]
    async fn test_create_node_with_parent_rolls_back_node_on_edge_failure() {
        let (service, _temp) = create_test_service().await;

        let container = Node::new("text".to_string(), "container".to_string(), json!({}));
        let container_id = service.create_node(container).await.unwrap();

        let node_id = uuid::Uuid::new_v4().to_string();
        let node = Node::new(
            "text".to_string(),
            "orphan-candidate".to_string(),
            json!({}),
        );
        let node = Node {
            id: node_id.clone(),
            ..node
        };

        let service_for_tx = service.clone();
        let result: Result<String, NodeServiceError> = service
            .with_transaction(move |tx| {
                let service = service_for_tx.clone();
                let node = node.clone();
                Box::pin(async move {
                    let created_id = service.create_node_in_tx(tx, node, false).await?;
                    // Simulate the edge write failing (constraint violation,
                    // I/O error, crash) — same failure class as F5 in the
                    // write-atomicity survey. Must roll back the insert above.
                    Err(NodeServiceError::query_failed(
                        "simulated parent-edge write failure",
                    ))?;
                    Ok::<String, NodeServiceError>(created_id)
                })
            })
            .await;

        assert!(result.is_err(), "the induced failure must propagate");

        assert!(
            service.get_node(&node_id).await.unwrap().is_none(),
            "node row must not exist after the transaction rolled back"
        );

        let roots = service.get_roots(None, None, false).await.unwrap();
        assert!(
            !roots.iter().any(|n| n.id == node_id),
            "a rolled-back create must never appear as a spurious root"
        );
        // The unrelated, already-committed container must be unaffected.
        assert!(service.get_node(&container_id).await.unwrap().is_some());
    }

    // C3c: atomic child-transfer tests
    #[tokio::test]
    async fn test_move_children_to_parent_success() {
        let (service, _temp) = create_test_service().await;

        let parent = Node::new("text".to_string(), "Original Parent".to_string(), json!({}));
        let parent_id = service.create_node(parent).await.unwrap();

        let new_parent = Node::new("text".to_string(), "New Parent".to_string(), json!({}));
        let new_parent_id = service.create_node(new_parent).await.unwrap();

        // Create two children under the original parent
        let child1_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "Child 1".to_string(),
                parent_id: Some(parent_id.clone()),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        let child2_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "Child 2".to_string(),
                parent_id: Some(parent_id.clone()),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        let child1 = service.get_node(&child1_id).await.unwrap().unwrap();
        let child2 = service.get_node(&child2_id).await.unwrap().unwrap();

        let children = vec![
            (child1_id.clone(), child1.version),
            (child2_id.clone(), child2.version),
        ];

        let updated = service
            .move_children_to_parent(&new_parent_id, &children)
            .await
            .unwrap();

        assert_eq!(updated.len(), 2);

        // Children now live under new_parent — version was bumped
        let updated1 = service.get_node(&child1_id).await.unwrap().unwrap();
        let updated2 = service.get_node(&child2_id).await.unwrap().unwrap();
        assert!(updated1.version > child1.version);
        assert!(updated2.version > child2.version);

        // Verify actual parent relationships via get_children
        let new_parent_children = service.get_children(&new_parent_id).await.unwrap();
        let new_child_ids: Vec<&str> = new_parent_children.iter().map(|n| n.id.as_str()).collect();
        assert!(new_child_ids.contains(&child1_id.as_str()));
        assert!(new_child_ids.contains(&child2_id.as_str()));

        // Original parent now has no children
        let original_children = service.get_children(&parent_id).await.unwrap();
        assert!(original_children.is_empty());
    }

    #[tokio::test]
    async fn test_move_children_to_parent_all_or_nothing_on_stale_version() {
        let (service, _temp) = create_test_service().await;

        let new_parent = Node::new("text".to_string(), "New Parent".to_string(), json!({}));
        let new_parent_id = service.create_node(new_parent).await.unwrap();

        let old_parent = Node::new("text".to_string(), "Old Parent".to_string(), json!({}));
        let old_parent_id = service.create_node(old_parent).await.unwrap();

        let child1_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "Child 1".to_string(),
                parent_id: Some(old_parent_id.clone()),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        let child2_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "Child 2".to_string(),
                parent_id: Some(old_parent_id.clone()),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        let child1 = service.get_node(&child1_id).await.unwrap().unwrap();
        // child2 uses stale version 0 — should trigger OCC failure
        let stale_version = 0;

        let children = vec![
            (child1_id.clone(), child1.version),
            (child2_id.clone(), stale_version),
        ];

        let result = service
            .move_children_to_parent(&new_parent_id, &children)
            .await;

        let child2_version = service.get_node(&child2_id).await.unwrap().unwrap().version;
        match result {
            Err(NodeServiceError::VersionConflict {
                node_id,
                expected_version,
                actual_version,
            }) => {
                assert_eq!(node_id, child2_id);
                assert_eq!(expected_version, stale_version);
                assert_eq!(actual_version, child2_version);
            }
            other => panic!("expected VersionConflict, got {other:?}"),
        }

        // ALL-OR-NOTHING: child1 must still be under old_parent, not new_parent
        let old_children = service.get_children(&old_parent_id).await.unwrap();
        let old_ids: Vec<&str> = old_children.iter().map(|n| n.id.as_str()).collect();
        assert!(
            old_ids.contains(&child1_id.as_str()),
            "child1 should still be under old_parent after rollback"
        );
        assert!(
            old_ids.contains(&child2_id.as_str()),
            "child2 should still be under old_parent after rollback"
        );

        let new_children = service.get_children(&new_parent_id).await.unwrap();
        assert!(
            new_children.is_empty(),
            "new_parent should have no children after rollback"
        );
    }

    /// The edge swap and the version bumps of `move_children_to_parent` are
    /// one unit of work. They used to commit in two transactions, so a
    /// version conflict at the bump — a concurrent write landing between the
    /// two commits — failed the call after the edges had already moved. This
    /// composes the same two store/service steps the production method runs
    /// inside one `with_transaction`, forces the bump to conflict, and asserts
    /// the edge swap rolled back with it and no event escaped.
    #[tokio::test]
    async fn test_move_children_to_parent_bump_conflict_rolls_back_edge_swap() {
        let (service, _temp) = create_test_service().await;

        let old_parent = Node::new("text".to_string(), "Old Parent".to_string(), json!({}));
        let old_parent_id = service.create_node(old_parent).await.unwrap();
        let new_parent = Node::new("text".to_string(), "New Parent".to_string(), json!({}));
        let new_parent_id = service.create_node(new_parent).await.unwrap();
        let child_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "text".to_string(),
                content: "Child".to_string(),
                parent_id: Some(old_parent_id.clone()),
                position: crate::services::InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let version_before = service.get_node(&child_id).await.unwrap().unwrap().version;

        let mut rx = service.subscribe_to_events();

        let service_for_tx = service.clone();
        let child_id_for_tx = child_id.clone();
        let new_parent_id_for_tx = new_parent_id.clone();
        let result: Result<(), NodeServiceError> = service
            .with_transaction(move |tx| {
                let service = service_for_tx.clone();
                let child_id = child_id_for_tx.clone();
                let new_parent_id = new_parent_id_for_tx.clone();
                Box::pin(async move {
                    crate::db::SqliteStore::move_children_to_parent_in_tx(
                        tx.store_tx(),
                        &new_parent_id,
                        &[(child_id.as_str(), version_before)],
                    )
                    .await
                    .map_err(NodeServiceError::from_store)?
                    .expect("the edge swap runs at the child's current version");

                    // A concurrent writer bumped the child after the edge swap.
                    service
                        .update_node_with_version_bump_in_tx(tx, &child_id, version_before - 1)
                        .await?;
                    Ok(())
                })
            })
            .await;

        assert!(
            matches!(result, Err(NodeServiceError::VersionConflict { .. })),
            "the forced bump conflict must propagate, got {:?}",
            result
        );
        assert_eq!(
            service.get_parent(&child_id).await.unwrap().map(|p| p.id),
            Some(old_parent_id),
            "the edge swap must roll back with the failed bump"
        );
        assert_eq!(
            service.get_node(&child_id).await.unwrap().unwrap().version,
            version_before
        );
        assert!(
            rx.try_recv().is_err(),
            "no event may escape a rolled-back transaction"
        );
    }

    /// Race a real concurrent write against `move_children_to_parent` on the
    /// same child and version: exactly one wins, and the backend must always
    /// agree with what the call reported. A failed move leaves the child
    /// under its old parent with no `RelationshipCreated`; a successful one
    /// leaves it under the new parent with one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_move_children_to_parent_result_matches_backend_under_concurrent_write() {
        let (service, _temp) = create_test_service().await;

        let old_parent = Node::new("text".to_string(), "Old Parent".to_string(), json!({}));
        let old_parent_id = service.create_node(old_parent).await.unwrap();

        for i in 0..50 {
            let new_parent = Node::new("text".to_string(), format!("New Parent {i}"), json!({}));
            let new_parent_id = service.create_node(new_parent).await.unwrap();
            let child_id = service
                .create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "text".to_string(),
                    content: format!("Child {i}"),
                    parent_id: Some(old_parent_id.clone()),
                    position: crate::services::InsertPositionOwned::End,
                    properties: json!({}),
                    lifecycle_status: None,
                })
                .await
                .unwrap();
            let version = service.get_node(&child_id).await.unwrap().unwrap().version;

            let mut rx = service.subscribe_to_events();
            let children = vec![(child_id.clone(), version)];
            let mover = service.clone();
            let move_target = new_parent_id.clone();
            let move_task = tokio::spawn(async move {
                mover.move_children_to_parent(&move_target, &children).await
            });
            let writer = service.clone();
            let write_id = child_id.clone();
            let write_task = tokio::spawn(async move {
                writer
                    .update_node(
                        &write_id,
                        version,
                        NodeUpdate {
                            content: Some(format!("edited {i}")),
                            ..Default::default()
                        },
                    )
                    .await
            });
            let moved = move_task.await.unwrap();
            let written = write_task.await.unwrap();
            assert!(
                moved.is_ok() != written.is_ok(),
                "exactly one writer holding version {version} may win (iteration {i})"
            );

            let parent = service.get_parent(&child_id).await.unwrap().map(|p| p.id);
            let mut relationship_events = 0;
            while let Ok(envelope) = rx.try_recv() {
                if let DomainEvent::RelationshipCreated { relationship } = envelope.event {
                    if relationship.id == format!("relationship:{new_parent_id}:{child_id}") {
                        relationship_events += 1;
                    }
                }
            }
            if let Err(err) = &moved {
                match err {
                    NodeServiceError::VersionConflict {
                        node_id,
                        expected_version,
                        actual_version,
                    } => {
                        assert_eq!(node_id, &child_id);
                        assert_eq!(*expected_version, version);
                        assert_eq!(
                            *actual_version,
                            version + 1,
                            "the conflict must carry the concurrent writer's version (iteration {i})"
                        );
                    }
                    other => panic!("expected VersionConflict (iteration {i}), got {other:?}"),
                }
            }
            if moved.is_ok() {
                assert_eq!(parent.as_deref(), Some(new_parent_id.as_str()));
                assert_eq!(relationship_events, 1);
            } else {
                assert_eq!(
                    parent.as_deref(),
                    Some(old_parent_id.as_str()),
                    "a failed move must leave the child where it was (iteration {i})"
                );
                assert_eq!(relationship_events, 0);
            }
        }
    }

    #[tokio::test]
    async fn test_move_children_to_parent_rejects_non_container_parent() {
        let (service, _temp) = create_test_service().await;

        // query nodes cannot have children
        let leaf = Node::new("query".to_string(), "my query".to_string(), json!({}));
        let leaf_id = service.create_node(leaf).await.unwrap();

        let child = Node::new("text".to_string(), "child".to_string(), json!({}));
        let child_id = service.create_node(child).await.unwrap();
        let child_node = service.get_node(&child_id).await.unwrap().unwrap();

        let result = service
            .move_children_to_parent(&leaf_id, &[(child_id.clone(), child_node.version)])
            .await;

        assert!(result.is_err());
        assert!(
            matches!(result.unwrap_err(), NodeServiceError::TreeInvariantViolation(v) if v.rule == crate::db::TreeInvariantRule::ChildrenNone),
            "expected a children_none refusal"
        );
    }

    /// A crossing move must not let `move_children_to_parent` close a cycle.
    /// Root R has children C and N. A writer holds the write guard with N
    /// already moved under C, uncommitted, so the batch move of C under N
    /// passes its pooled cycle check and queues on the guard. Once the writer
    /// commits, N is C's descendant: the batch move must be refused as a
    /// cycle and move nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_move_children_to_parent_refuses_a_cycle_a_crossing_move_closes() {
        let (service, _temp) = create_test_service().await;
        let root_id = service
            .create_node(Node::new("text".to_string(), "R".to_string(), json!({})))
            .await
            .unwrap();
        let mut children = Vec::new();
        for content in ["C", "N"] {
            children.push(
                service
                    .create_node_with_parent(CreateNodeParams {
                        id: None,
                        node_type: "text".to_string(),
                        content: content.to_string(),
                        parent_id: Some(root_id.clone()),
                        position: crate::services::InsertPositionOwned::End,
                        properties: json!({}),
                        lifecycle_status: None,
                    })
                    .await
                    .unwrap(),
            );
        }
        let (c_id, n_id) = (children[0].clone(), children[1].clone());
        let c_version = service.get_node(&c_id).await.unwrap().unwrap().version;

        let (held_tx, held_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let store = Arc::clone(service.store());
        let (moving, under) = (n_id.clone(), c_id.clone());
        let writer = tokio::spawn(async move {
            store
                .with_transaction(move |tx| {
                    Box::pin(async move {
                        SqliteStore::move_node_in_tx(tx, &moving, Some(&under), None).await?;
                        held_tx.send(()).unwrap();
                        let _ = release_rx.await;
                        Ok(())
                    })
                })
                .await
        });
        held_rx.await.unwrap();

        let mover = service.clone();
        let (target, batch) = (n_id.clone(), vec![(c_id.clone(), c_version)]);
        let move_task =
            tokio::spawn(async move { mover.move_children_to_parent(&target, &batch).await });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !move_task.is_finished(),
            "the batch move must pass its pooled checks and wait on the writer's guard"
        );
        release_tx.send(()).unwrap();
        writer.await.unwrap().unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), move_task)
            .await
            .expect("the batch move must finish")
            .unwrap();

        assert!(
            matches!(
                &result,
                Err(NodeServiceError::TreeInvariantViolation(v))
                    if v.rule == crate::db::TreeInvariantRule::Cycle
            ),
            "expected a cycle refusal, got {result:?}"
        );
        assert_eq!(
            service.get_parent(&c_id).await.unwrap().map(|p| p.id),
            Some(root_id),
            "the refused batch move must leave C under R"
        );
        assert_eq!(
            service.get_parent(&n_id).await.unwrap().map(|p| p.id),
            Some(c_id),
            "the crossing move stands"
        );
    }

    #[tokio::test]
    async fn test_move_node_unchecked_rejects_non_container_parent() {
        let (service, _temp) = create_test_service().await;

        // query nodes cannot have children
        let leaf = Node::new("query".to_string(), "my query".to_string(), json!({}));
        let leaf_id = service.create_node(leaf).await.unwrap();

        let child = Node::new("text".to_string(), "child".to_string(), json!({}));
        let child_id = service.create_node(child).await.unwrap();

        let result = service
            .move_node_unchecked(
                &child_id,
                Some(&leaf_id),
                crate::services::InsertPosition::End,
            )
            .await;

        assert!(
            matches!(&result, Err(NodeServiceError::TreeInvariantViolation(v)) if v.rule == crate::db::TreeInvariantRule::ChildrenNone),
            "expected a children_none refusal, got {result:?}"
        );
        assert!(
            service.get_parent(&child_id).await.unwrap().is_none(),
            "a rejected move must leave the child where it was"
        );
    }

    #[tokio::test]
    async fn test_move_children_to_parent_preserves_sibling_order() {
        let (service, _temp) = create_test_service().await;

        let new_parent = Node::new("text".to_string(), "New Parent".to_string(), json!({}));
        let new_parent_id = service.create_node(new_parent).await.unwrap();

        let old_parent = Node::new("text".to_string(), "Old Parent".to_string(), json!({}));
        let old_parent_id = service.create_node(old_parent).await.unwrap();

        let mut child_ids = Vec::new();
        for i in 0..3 {
            let id = service
                .create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "text".to_string(),
                    content: format!("Child {}", i),
                    parent_id: Some(old_parent_id.clone()),
                    position: crate::services::InsertPositionOwned::End,
                    properties: json!({}),
                    lifecycle_status: None,
                })
                .await
                .unwrap();
            child_ids.push(id);
        }

        let children: Vec<(String, i64)> = {
            let mut v = Vec::new();
            for id in &child_ids {
                let n = service.get_node(id).await.unwrap().unwrap();
                v.push((id.clone(), n.version));
            }
            v
        };

        service
            .move_children_to_parent(&new_parent_id, &children)
            .await
            .unwrap();

        // get_children returns in order — confirm the sequence is preserved
        let new_children = service.get_children(&new_parent_id).await.unwrap();
        assert_eq!(new_children.len(), 3);
        let returned_ids: Vec<&str> = new_children.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(
            returned_ids,
            child_ids.iter().map(|s| s.as_str()).collect::<Vec<_>>()
        );
    }

    mod node_accessor_tests {
        use super::*;

        #[tokio::test]
        async fn test_node_accessor_get_node() {
            let (service, _temp) = create_test_service().await;

            let node = Node::new("text".to_string(), "Accessor Test".to_string(), json!({}));
            let node_id = node.id.clone();
            service.create_node(node).await.unwrap();

            let accessor: &dyn NodeAccessor = &service;
            let result = accessor.get_node(&node_id).await.unwrap();
            assert!(result.is_some());
            assert_eq!(result.unwrap().content, "Accessor Test");
        }

        #[tokio::test]
        async fn test_node_accessor_get_children() {
            let (service, _temp) = create_test_service().await;

            let parent = Node::new("text".to_string(), "Parent".to_string(), json!({}));
            let parent_id = parent.id.clone();
            service.create_node(parent).await.unwrap();

            let child1_id = service
                .create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "text".to_string(),
                    content: "Child 1".to_string(),
                    parent_id: Some(parent_id.clone()),
                    position: crate::services::InsertPositionOwned::End,
                    properties: json!({}),
                    lifecycle_status: None,
                })
                .await
                .unwrap();

            let _child2_id = service
                .create_node_with_parent(CreateNodeParams {
                    id: None,
                    node_type: "text".to_string(),
                    content: "Child 2".to_string(),
                    parent_id: Some(parent_id.clone()),
                    position: crate::services::InsertPositionOwned::End,
                    properties: json!({}),
                    lifecycle_status: None,
                })
                .await
                .unwrap();

            let accessor: &dyn NodeAccessor = &service;
            let children = accessor.get_children(&parent_id).await.unwrap();
            assert_eq!(
                children.len(),
                2,
                "NodeAccessor::get_children should return 2 children"
            );

            // Node with no children returns empty vec
            let empty = accessor.get_children(&child1_id).await.unwrap();
            assert!(
                empty.is_empty(),
                "NodeAccessor::get_children for leaf node should be empty"
            );
        }

        #[tokio::test]
        async fn test_node_accessor_get_nodes_batch() {
            let (service, _temp) = create_test_service().await;

            let n1 = Node::new("text".to_string(), "Batch 1".to_string(), json!({}));
            let n2 = Node::new("text".to_string(), "Batch 2".to_string(), json!({}));
            let n3 = Node::new("text".to_string(), "Batch 3".to_string(), json!({}));
            let id1 = n1.id.clone();
            let id2 = n2.id.clone();
            let id3 = n3.id.clone();
            service.create_node(n1).await.unwrap();
            service.create_node(n2).await.unwrap();
            service.create_node(n3).await.unwrap();

            let accessor: &dyn NodeAccessor = &service;
            let batch = accessor
                .get_nodes(&[&id1, &id2, &id3, "nonexistent"])
                .await
                .unwrap();
            assert_eq!(
                batch.len(),
                3,
                "NodeAccessor::get_nodes should return only existing nodes"
            );

            let contents: HashSet<String> = batch.into_iter().map(|n| n.content).collect();
            assert!(contents.contains("Batch 1"));
            assert!(contents.contains("Batch 2"));
            assert!(contents.contains("Batch 3"));
        }
    }

    // ---------------------------------------------------------------------------
    // Atomic subtree cascade delete tests
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn test_delete_node_cascades_subtree_atomically() {
        let (service, _temp) = create_test_service().await;

        // Build: root → child1 → grandchild
        let root_id = service
            .create_node(Node::new("text".to_string(), "root".to_string(), json!({})))
            .await
            .unwrap();
        let child_id = service
            .create_node(Node::new(
                "text".to_string(),
                "child".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let grandchild_id = service
            .create_node(Node::new(
                "text".to_string(),
                "grandchild".to_string(),
                json!({}),
            ))
            .await
            .unwrap();

        service
            .create_parent_edge(&child_id, &root_id, InsertPosition::End)
            .await
            .unwrap();
        service
            .create_parent_edge(&grandchild_id, &child_id, InsertPosition::End)
            .await
            .unwrap();

        // Delete root → all three nodes must disappear
        let root = service.get_node(&root_id).await.unwrap().unwrap();
        let result = service.delete_node(&root_id, root.version).await.unwrap();

        assert!(result.existed);
        assert_eq!(result.deleted_count, 3, "root + child + grandchild = 3");

        assert!(service.get_node(&root_id).await.unwrap().is_none());
        assert!(service.get_node(&child_id).await.unwrap().is_none());
        assert!(service.get_node(&grandchild_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_delete_node_version_conflict_leaves_subtree_intact() {
        let (service, _temp) = create_test_service().await;

        let root_id = service
            .create_node(Node::new("text".to_string(), "root".to_string(), json!({})))
            .await
            .unwrap();
        let child_id = service
            .create_node(Node::new(
                "text".to_string(),
                "child".to_string(),
                json!({}),
            ))
            .await
            .unwrap();

        service
            .create_parent_edge(&child_id, &root_id, InsertPosition::End)
            .await
            .unwrap();

        // Delete with stale version → VersionConflict, nothing deleted
        let root_version = service.get_node(&root_id).await.unwrap().unwrap().version;
        let result = service.delete_node(&root_id, 999).await;
        match result {
            Err(NodeServiceError::VersionConflict {
                node_id,
                expected_version,
                actual_version,
            }) => {
                assert_eq!(node_id, root_id);
                assert_eq!(expected_version, 999);
                assert_eq!(actual_version, root_version);
            }
            other => panic!("expected VersionConflict, got {other:?}"),
        }

        // Subtree intact
        assert!(service.get_node(&root_id).await.unwrap().is_some());
        assert!(service.get_node(&child_id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_delete_node_occ_guards_only_target_not_descendants() {
        let (service, _temp) = create_test_service().await;

        let root_id = service
            .create_node(Node::new("text".to_string(), "root".to_string(), json!({})))
            .await
            .unwrap();
        let child_id = service
            .create_node(Node::new(
                "text".to_string(),
                "child".to_string(),
                json!({}),
            ))
            .await
            .unwrap();

        service
            .create_parent_edge(&child_id, &root_id, InsertPosition::End)
            .await
            .unwrap();

        // Update the child (bumping its version) — should NOT cause the cascade to fail
        let child_update = NodeUpdate::new().with_content("updated child".to_string());
        service
            .update_node_unchecked(&child_id, child_update)
            .await
            .unwrap();

        // Delete root with its correct version — cascade should succeed despite child version change
        let root = service.get_node(&root_id).await.unwrap().unwrap();
        let result = service.delete_node(&root_id, root.version).await.unwrap();

        assert!(result.existed);
        assert_eq!(result.deleted_count, 2);

        assert!(service.get_node(&root_id).await.unwrap().is_none());
        assert!(service.get_node(&child_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_delete_node_idempotent_for_missing_node() {
        let (service, _temp) = create_test_service().await;

        let result = service.delete_node("nonexistent-id", 1).await.unwrap();
        assert!(!result.existed);
        assert_eq!(result.deleted_count, 0);
    }

    /// `delete_with_version_check` deletes only at the expected version and
    /// announces only what it deleted: a stale version and a missing node
    /// are 0 rows and no event; the expected version is 1 row and one
    /// `NodeDeleted`.
    #[tokio::test]
    async fn test_delete_with_version_check_deletes_only_at_the_expected_version() {
        let (service, _temp) = create_test_service().await;
        let node_id = service
            .create_node(Node::new("text".to_string(), "note".to_string(), json!({})))
            .await
            .unwrap();
        let version = service.get_node(&node_id).await.unwrap().unwrap().version;
        let mut rx = service.subscribe_to_events();

        assert_eq!(
            service
                .delete_with_version_check(&node_id, version + 1)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            service
                .delete_with_version_check("no-such-node", version)
                .await
                .unwrap(),
            0
        );
        assert!(
            rx.try_recv().is_err(),
            "nothing was deleted, so nothing may be announced"
        );
        assert!(service.get_node(&node_id).await.unwrap().is_some());

        assert_eq!(
            service
                .delete_with_version_check(&node_id, version)
                .await
                .unwrap(),
            1
        );
        assert!(service.get_node(&node_id).await.unwrap().is_none());
        let mut deleted = Vec::new();
        while let Ok(envelope) = rx.try_recv() {
            if let DomainEvent::NodeDeleted { id, .. } = envelope.event {
                deleted.push(id);
            }
        }
        assert_eq!(deleted, vec![node_id]);
    }

    /// `delete_with_version_check` decides on the version under the write
    /// guard it deletes under. A writer holds the guard with the node already
    /// edited to the next version, uncommitted, so the delete's pooled read
    /// still sees the expected version and the delete queues on the guard.
    /// Once the edit commits, the delete must report 0 rows, leave the edited
    /// node in place and announce no deletion.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_delete_with_version_check_spares_an_edit_committed_ahead_of_it() {
        let (service, _temp) = create_test_service().await;
        let node_id = service
            .create_node(Node::new(
                "text".to_string(),
                "original".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let version = service.get_node(&node_id).await.unwrap().unwrap().version;
        let mut rx = service.subscribe_to_events();

        let (held_tx, held_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let store = Arc::clone(service.store());
        let edit_id = node_id.clone();
        let writer = tokio::spawn(async move {
            store
                .with_transaction(move |tx| {
                    Box::pin(async move {
                        SqliteStore::update_node_with_version_check_in_tx(
                            tx,
                            &edit_id,
                            version,
                            NodeUpdate {
                                content: Some("edited".to_string()),
                                ..Default::default()
                            },
                        )
                        .await?
                        .expect("the writer edits the version the delete expects");
                        held_tx.send(()).unwrap();
                        let _ = release_rx.await;
                        Ok(())
                    })
                })
                .await
        });
        held_rx.await.unwrap();

        let deleter = service.clone();
        let delete_id = node_id.clone();
        let delete_task =
            tokio::spawn(
                async move { deleter.delete_with_version_check(&delete_id, version).await },
            );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !delete_task.is_finished(),
            "the delete must pass its pooled check and wait on the writer's guard"
        );
        release_tx.send(()).unwrap();
        writer.await.unwrap().unwrap();

        assert_eq!(
            delete_task.await.unwrap().unwrap(),
            0,
            "the edit moved the node past the expected version"
        );
        let node = service
            .get_node(&node_id)
            .await
            .unwrap()
            .expect("the edited node must survive the stale delete");
        assert_eq!(node.content, "edited");
        assert_eq!(node.version, version + 1);
        while let Ok(envelope) = rx.try_recv() {
            assert!(
                !matches!(envelope.event, DomainEvent::NodeDeleted { .. }),
                "a delete that deleted nothing must not announce one"
            );
        }
    }

    // ---------------------------------------------------------------------------
    // Non-cascading single-node delete (`delete_leaf_node`) and `is_persisted`
    // ---------------------------------------------------------------------------

    async fn make_text(service: &NodeService, content: &str) -> String {
        service
            .create_node(Node::new(
                "text".to_string(),
                content.to_string(),
                json!({}),
            ))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn delete_leaf_node_deletes_only_the_leaf_and_emits_one_event() {
        use crate::db::LeafDeleteOutcome;
        let (service, _temp) = create_test_service().await;
        let parent = make_text(&service, "parent").await;
        let leaf = make_text(&service, "leaf").await;
        let sibling = make_text(&service, "sibling").await;
        for c in [&leaf, &sibling] {
            service
                .create_parent_edge(c, &parent, InsertPosition::End)
                .await
                .unwrap();
        }
        let mut rx = service.subscribe_to_events();
        let v = service.get_node(&leaf).await.unwrap().unwrap().version;

        let out = service.delete_leaf_node(&leaf, v).await.unwrap();
        assert_eq!(out, LeafDeleteOutcome::Deleted);
        assert!(service.get_node(&leaf).await.unwrap().is_none());
        assert!(service.get_node(&parent).await.unwrap().is_some());
        assert!(service.get_node(&sibling).await.unwrap().is_some());
        let kids = service.get_children(&parent).await.unwrap();
        assert_eq!(kids.len(), 1, "the leaf's own edge went with it");

        let mut deleted = Vec::new();
        while let Ok(Ok(env)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await
        {
            if let DomainEvent::NodeDeleted { id, .. } = env.event {
                deleted.push(id);
            }
        }
        assert_eq!(deleted, vec![leaf]);
    }

    #[tokio::test]
    async fn delete_leaf_node_refuses_a_node_with_children_and_deletes_nothing() {
        use crate::db::LeafDeleteOutcome;
        let (service, _temp) = create_test_service().await;
        let parent = make_text(&service, "parent").await;
        let child = make_text(&service, "child").await;
        let grandchild = make_text(&service, "grandchild").await;
        service
            .create_parent_edge(&child, &parent, InsertPosition::End)
            .await
            .unwrap();
        service
            .create_parent_edge(&grandchild, &child, InsertPosition::End)
            .await
            .unwrap();
        let v = service.get_node(&parent).await.unwrap().unwrap().version;

        let out = service.delete_leaf_node(&parent, v).await.unwrap();
        assert_eq!(out, LeafDeleteOutcome::HasChildren { child_count: 1 });
        for id in [&parent, &child, &grandchild] {
            assert!(service.get_node(id).await.unwrap().is_some(), "{id} kept");
        }
        assert_eq!(service.get_children(&parent).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn delete_leaf_node_sees_a_child_attached_after_the_version_was_read() {
        use crate::db::LeafDeleteOutcome;
        let (service, _temp) = create_test_service().await;
        let parent = make_text(&service, "parent").await;
        let leaf = make_text(&service, "leaf").await;
        service
            .create_parent_edge(&leaf, &parent, InsertPosition::End)
            .await
            .unwrap();
        let v = service.get_node(&leaf).await.unwrap().unwrap().version;
        // A child appears under the leaf; attaching it does not bump the leaf's version.
        let late = make_text(&service, "late").await;
        service
            .create_parent_edge(&late, &leaf, InsertPosition::End)
            .await
            .unwrap();
        assert_eq!(service.get_node(&leaf).await.unwrap().unwrap().version, v);

        let out = service.delete_leaf_node(&leaf, v).await.unwrap();
        assert_eq!(out, LeafDeleteOutcome::HasChildren { child_count: 1 });
        assert!(service.get_node(&late).await.unwrap().is_some());
        assert_eq!(
            service.get_children(&leaf).await.unwrap().len(),
            1,
            "the late child is still attached, not orphaned"
        );
    }

    #[tokio::test]
    async fn delete_leaf_node_version_conflict_and_missing_node() {
        use crate::db::LeafDeleteOutcome;
        let (service, _temp) = create_test_service().await;
        let leaf = make_text(&service, "leaf").await;
        let v = service.get_node(&leaf).await.unwrap().unwrap().version;

        let err = service.delete_leaf_node(&leaf, v + 7).await.unwrap_err();
        assert!(
            matches!(err, NodeServiceError::VersionConflict { .. }),
            "{err:?}"
        );
        assert!(service.get_node(&leaf).await.unwrap().is_some());

        let out = service.delete_leaf_node("no-such-node", 1).await.unwrap();
        assert_eq!(out, LeafDeleteOutcome::NotFound);
    }

    #[tokio::test]
    async fn delete_leaf_node_is_refused_by_the_access_gate() {
        let (service, _temp) = create_test_service().await;
        let leaf = make_text(&service, "restricted").await;
        service.set_subtree_access_gate(std::sync::Arc::new(DenyIfPresentGate {
            restricted_id: leaf.clone(),
        }));
        let v = service.get_node(&leaf).await.unwrap().unwrap().version;

        let err = service.delete_leaf_node(&leaf, v).await.unwrap_err();
        assert!(
            matches!(
                err,
                NodeServiceError::SubtreeAccessDenied {
                    inaccessible_count: 1
                }
            ),
            "{err:?}"
        );
        assert!(service.get_node(&leaf).await.unwrap().is_some());
    }

    struct DenyAllGate;

    #[async_trait::async_trait]
    impl crate::services::node_service::access_gate::SubtreeAccessGate for DenyAllGate {
        async fn check_subtree_access(
            &self,
            node_ids: &[String],
        ) -> crate::services::node_service::access_gate::SubtreeAccessDecision {
            crate::services::node_service::access_gate::SubtreeAccessDecision::Denied {
                inaccessible_count: node_ids.len().max(1) as u64,
            }
        }
    }

    #[tokio::test]
    async fn delete_leaf_node_of_an_absent_node_is_not_found_even_under_a_denying_gate() {
        use crate::db::LeafDeleteOutcome;
        let (service, _temp) = create_test_service().await;
        service.set_subtree_access_gate(std::sync::Arc::new(DenyAllGate));

        let out = service.delete_leaf_node("no-such-node", 1).await.unwrap();
        assert_eq!(out, LeafDeleteOutcome::NotFound);
        // A virtual date has no row either.
        let out = service.delete_leaf_node("2025-10-13", 1).await.unwrap();
        assert_eq!(out, LeafDeleteOutcome::NotFound);
        // delete_node agrees.
        let r = service.delete_node("no-such-node", 1).await.unwrap();
        assert!(!r.existed);
    }

    tokio::task_local! {
        static LEAF_TEST_BYPASS: bool;
    }

    /// Denies unless the calling task is inside `LEAF_TEST_BYPASS.scope(true, ..)`, like the
    /// daemon's task-scoped reconcile-wipe bypass.
    struct BypassableGate;

    #[async_trait::async_trait]
    impl crate::services::node_service::access_gate::SubtreeAccessGate for BypassableGate {
        async fn check_subtree_access(
            &self,
            node_ids: &[String],
        ) -> crate::services::node_service::access_gate::SubtreeAccessDecision {
            if LEAF_TEST_BYPASS.try_with(|b| *b).unwrap_or(false) {
                crate::services::node_service::access_gate::SubtreeAccessDecision::Allowed
            } else {
                crate::services::node_service::access_gate::SubtreeAccessDecision::Denied {
                    inaccessible_count: node_ids.len() as u64,
                }
            }
        }
    }

    #[tokio::test]
    async fn delete_leaf_node_honours_a_task_scoped_gate_bypass() {
        use crate::db::LeafDeleteOutcome;
        let (service, _temp) = create_test_service().await;
        let leaf = make_text(&service, "leaf").await;
        service.set_subtree_access_gate(std::sync::Arc::new(BypassableGate));
        let v = service.get_node(&leaf).await.unwrap().unwrap().version;

        let err = service.delete_leaf_node(&leaf, v).await.unwrap_err();
        assert!(
            matches!(err, NodeServiceError::SubtreeAccessDenied { .. }),
            "{err:?}"
        );
        assert!(service.get_node(&leaf).await.unwrap().is_some());

        let out = LEAF_TEST_BYPASS
            .scope(true, service.delete_leaf_node(&leaf, v))
            .await
            .unwrap();
        assert_eq!(out, LeafDeleteOutcome::Deleted);
        assert!(service.get_node(&leaf).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn delete_leaf_node_removes_all_of_its_own_edges_and_nothing_else() {
        use crate::db::LeafDeleteOutcome;
        let (service, _temp) = create_test_service().await;
        let leaf = make_text(&service, "leaf").await;
        let other = make_text(&service, "other").await;
        let mentioned = make_text(&service, "mentioned").await;
        let coll = service
            .create_node(Node::new(
                "collection".to_string(),
                "coll".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        service.create_mention(&other, &leaf).await.unwrap(); // incoming
        service.create_mention(&leaf, &mentioned).await.unwrap(); // outgoing
        service
            .create_relationship(&leaf, "member_of", &coll, json!({}))
            .await
            .unwrap();

        async fn edges_touching(service: &NodeService, id: &str) -> i64 {
            let mut rows = service
                .store()
                .read()
                .await
                .unwrap()
                .query(
                    "SELECT COUNT(*) FROM relationship WHERE in_node = ?1 OR out_node = ?1",
                    libsql::params![id.to_string()],
                )
                .await
                .unwrap();
            rows.next().await.unwrap().unwrap().get(0).unwrap()
        }
        assert!(edges_touching(&service, &leaf).await >= 3);

        let v = service.get_node(&leaf).await.unwrap().unwrap().version;
        let out = service.delete_leaf_node(&leaf, v).await.unwrap();
        assert_eq!(out, LeafDeleteOutcome::Deleted);

        assert_eq!(edges_touching(&service, &leaf).await, 0, "nothing dangling");
        assert!(service
            .get_mentioned_by(&mentioned)
            .await
            .unwrap()
            .is_empty());
        assert!(service.get_mentions(&other).await.unwrap().is_empty());
        for id in [&other, &mentioned, &coll] {
            assert!(service.get_node(id).await.unwrap().is_some(), "{id} kept");
        }
    }

    #[tokio::test]
    async fn delete_leaf_node_refuses_a_core_schema_like_delete_node() {
        let (service, _temp) = create_test_service().await;
        let schema = service.get_node("task").await.unwrap().unwrap();

        let leaf_err = service
            .delete_leaf_node("task", schema.version)
            .await
            .unwrap_err();
        let node_err = service
            .delete_node("task", schema.version)
            .await
            .unwrap_err();
        assert!(
            format!("{leaf_err:#}").contains("schema_is_core"),
            "{leaf_err:#}"
        );
        assert!(
            format!("{node_err:#}").contains("schema_is_core"),
            "{node_err:#}"
        );
        assert!(service.get_node("task").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn is_persisted_tells_a_stored_date_node_from_a_virtual_one() {
        let (service, _temp) = create_test_service().await;
        let date = "2025-10-13";

        // Virtual: get_node answers, but no row exists.
        let virt = service.get_node(date).await.unwrap().unwrap();
        assert_eq!(virt.version, 1);
        assert!(!service.is_persisted(date).await.unwrap());
        assert!(!service.is_persisted("2025-10-14").await.unwrap());
        assert!(!service.is_persisted("no-such-node").await.unwrap());

        // Persisting the date makes it a stored row.
        service.ensure_date_exists(date).await.unwrap();
        assert!(service.is_persisted(date).await.unwrap());
        assert!(!service.is_persisted("2025-10-14").await.unwrap());
        let child = make_text(&service, "entry").await;
        assert!(service.is_persisted(&child).await.unwrap());
    }

    // ---------------------------------------------------------------------------
    // Access-gated cascade delete (ADR-041 "CASCADE requires read access across
    // the whole subtree"). Core's default is AlwaysAllowGate; these tests inject
    // a stub gate that denies part of a subtree, since core has no access model
    // of its own to exercise.
    // ---------------------------------------------------------------------------

    /// Denies whenever the checked set contains a designated "restricted" node id —
    /// stands in for an injected gate reporting a descendant the actor may not read.
    struct DenyIfPresentGate {
        restricted_id: String,
    }

    #[async_trait::async_trait]
    impl crate::services::node_service::access_gate::SubtreeAccessGate for DenyIfPresentGate {
        async fn check_subtree_access(
            &self,
            node_ids: &[String],
        ) -> crate::services::node_service::access_gate::SubtreeAccessDecision {
            let inaccessible_count = node_ids
                .iter()
                .filter(|id| **id == self.restricted_id)
                .count() as u64;
            if inaccessible_count > 0 {
                crate::services::node_service::access_gate::SubtreeAccessDecision::Denied {
                    inaccessible_count,
                }
            } else {
                crate::services::node_service::access_gate::SubtreeAccessDecision::Allowed
            }
        }
    }

    #[tokio::test]
    async fn test_delete_node_refused_when_subtree_has_restricted_descendant() {
        let (service, _temp) = create_test_service().await;

        // Project (open) -> Task (restricted, actor is not a member)
        let project_id = service
            .create_node(Node::new(
                "text".to_string(),
                "Platform Migration".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let task_id = service
            .create_node(Node::new(
                "text".to_string(),
                "Contractor rate renegotiation".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        service
            .create_parent_edge(&task_id, &project_id, InsertPosition::End)
            .await
            .unwrap();

        service.set_subtree_access_gate(std::sync::Arc::new(DenyIfPresentGate {
            restricted_id: task_id.clone(),
        }));

        let project = service.get_node(&project_id).await.unwrap().unwrap();
        let result = service.delete_node(&project_id, project.version).await;

        assert!(
            matches!(
                result,
                Err(NodeServiceError::SubtreeAccessDenied {
                    inaccessible_count: 1
                })
            ),
            "expected SubtreeAccessDenied {{ inaccessible_count: 1 }}, got {:?}",
            result
        );

        // Neither the open parent nor the restricted descendant was deleted — the
        // whole delete aborted, no partial removal.
        assert!(
            service.get_node(&project_id).await.unwrap().is_some(),
            "open parent must survive a refused delete"
        );
        assert!(
            service.get_node(&task_id).await.unwrap().is_some(),
            "restricted descendant must survive a refused delete"
        );
    }

    #[tokio::test]
    async fn test_delete_node_succeeds_when_subtree_fully_readable() {
        let (service, _temp) = create_test_service().await;

        let root_id = service
            .create_node(Node::new("text".to_string(), "root".to_string(), json!({})))
            .await
            .unwrap();
        let child_id = service
            .create_node(Node::new(
                "text".to_string(),
                "child".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        service
            .create_parent_edge(&child_id, &root_id, InsertPosition::End)
            .await
            .unwrap();

        // Gate is configured to deny a node NOT in this subtree — every node here
        // is readable, so the delete must succeed unchanged.
        service.set_subtree_access_gate(std::sync::Arc::new(DenyIfPresentGate {
            restricted_id: "some-other-restricted-node".to_string(),
        }));

        let root = service.get_node(&root_id).await.unwrap().unwrap();
        let result = service.delete_node(&root_id, root.version).await.unwrap();

        assert!(result.existed);
        assert_eq!(result.deleted_count, 2);
        assert!(service.get_node(&root_id).await.unwrap().is_none());
        assert!(service.get_node(&child_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_delete_node_version_conflict_reported_when_gate_allows() {
        let (service, _temp) = create_test_service().await;

        let root_id = service
            .create_node(Node::new("text".to_string(), "root".to_string(), json!({})))
            .await
            .unwrap();

        // A gate that allows this subtree — proves the version conflict is reached
        // and reported on its own terms when access is not the issue.
        service.set_subtree_access_gate(std::sync::Arc::new(DenyIfPresentGate {
            restricted_id: "unrelated".to_string(),
        }));

        let result = service.delete_node(&root_id, 999).await;
        assert!(
            matches!(result, Err(NodeServiceError::VersionConflict { .. })),
            "expected VersionConflict, got {:?}",
            result
        );
        assert!(service.get_node(&root_id).await.unwrap().is_some());
    }

    /// When a delete is BOTH access-denied and version-stale, the access refusal
    /// wins: the gate runs before the OCC check (crud.rs `delete_node`), so we
    /// never reveal version state to a caller who cannot access the subtree.
    #[tokio::test]
    async fn test_delete_node_access_gate_precedes_version_conflict() {
        let (service, _temp) = create_test_service().await;

        let root_id = service
            .create_node(Node::new("text".to_string(), "root".to_string(), json!({})))
            .await
            .unwrap();

        // Gate denies (the subtree contains the restricted root itself) AND the
        // version is wrong. The access refusal must take precedence.
        service.set_subtree_access_gate(std::sync::Arc::new(DenyIfPresentGate {
            restricted_id: root_id.clone(),
        }));

        let result = service.delete_node(&root_id, 999).await;
        assert!(
            matches!(
                result,
                Err(NodeServiceError::SubtreeAccessDenied {
                    inaccessible_count: 1
                })
            ),
            "expected SubtreeAccessDenied (gate precedes OCC), got {:?}",
            result
        );
        assert!(service.get_node(&root_id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_delete_node_occ_on_readable_descendant_unaffected_by_gate() {
        let (service, _temp) = create_test_service().await;

        let root_id = service
            .create_node(Node::new("text".to_string(), "root".to_string(), json!({})))
            .await
            .unwrap();
        let child_id = service
            .create_node(Node::new(
                "text".to_string(),
                "child".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        service
            .create_parent_edge(&child_id, &root_id, InsertPosition::End)
            .await
            .unwrap();

        // Gate allows everything (readable subtree) — pins that a concurrent edit to
        // a readable descendant still doesn't abort the cascade with the gate active,
        // matching test_delete_node_occ_guards_only_target_not_descendants.
        service.set_subtree_access_gate(std::sync::Arc::new(DenyIfPresentGate {
            restricted_id: "unrelated".to_string(),
        }));

        let child_update = NodeUpdate::new().with_content("updated child".to_string());
        service
            .update_node_unchecked(&child_id, child_update)
            .await
            .unwrap();

        let root = service.get_node(&root_id).await.unwrap().unwrap();
        let result = service.delete_node(&root_id, root.version).await.unwrap();

        assert!(result.existed);
        assert_eq!(result.deleted_count, 2);
    }

    /// Delete `target` with its subtree while a writer holds the write guard
    /// with `moving` already moved under `new_parent` (a root when `None`),
    /// uncommitted. The delete collects the subtree and runs the access gate
    /// before the guard, so it sees the tree from before the move, then
    /// queues on the guard. Returns the delete's result once the move has
    /// committed.
    async fn race_subtree_delete_against_move(
        service: &NodeService,
        target: &str,
        moving: &str,
        new_parent: Option<&str>,
    ) -> Result<crate::models::DeleteResult, NodeServiceError> {
        let version = service.get_node(target).await.unwrap().unwrap().version;
        let (held_tx, held_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let store = Arc::clone(service.store());
        let (moving, new_parent) = (moving.to_string(), new_parent.map(str::to_string));
        let writer = tokio::spawn(async move {
            store
                .with_transaction(move |tx| {
                    Box::pin(async move {
                        SqliteStore::move_node_in_tx(tx, &moving, new_parent.as_deref(), None)
                            .await?;
                        held_tx.send(()).unwrap();
                        let _ = release_rx.await;
                        Ok(())
                    })
                })
                .await
        });
        held_rx.await.unwrap();

        let deleter = service.clone();
        let target = target.to_string();
        let delete_task = tokio::spawn(async move { deleter.delete_node(&target, version).await });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !delete_task.is_finished(),
            "the delete must collect its subtree and wait on the writer's guard"
        );
        release_tx.send(()).unwrap();
        writer.await.unwrap().unwrap();
        delete_task.await.unwrap()
    }

    /// A child moved out of the subtree before the delete takes the write
    /// guard leaves with its own subtree: only the target is deleted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_delete_node_spares_a_child_moved_out_ahead_of_it() {
        let (service, _temp) = create_test_service().await;
        let text = |content: &str| Node::new("text".to_string(), content.to_string(), json!({}));
        let target = service.create_node(text("target")).await.unwrap();
        let child = service.create_node(text("child")).await.unwrap();
        let grandchild = service.create_node(text("grandchild")).await.unwrap();
        let elsewhere = service.create_node(text("elsewhere")).await.unwrap();
        service
            .create_parent_edge(&child, &target, InsertPosition::End)
            .await
            .unwrap();
        service
            .create_parent_edge(&grandchild, &child, InsertPosition::End)
            .await
            .unwrap();
        let mut rx = service.subscribe_to_events();

        let result = race_subtree_delete_against_move(&service, &target, &child, Some(&elsewhere))
            .await
            .unwrap();

        assert!(result.existed);
        assert_eq!(result.deleted_count, 1, "only the target is left to delete");
        assert!(service.get_node(&target).await.unwrap().is_none());
        assert_eq!(
            service.get_parent(&child).await.unwrap().map(|p| p.id),
            Some(elsewhere),
            "the moved child must survive under its new parent"
        );
        assert_eq!(
            service.get_parent(&grandchild).await.unwrap().map(|p| p.id),
            Some(child),
            "the moved child's own subtree must survive with it"
        );
        let mut deleted = Vec::new();
        while let Ok(envelope) = rx.try_recv() {
            if let DomainEvent::NodeDeleted { id, .. } = envelope.event {
                deleted.push(id);
            }
        }
        assert_eq!(deleted, vec![target]);
    }

    /// A node moved into the subtree before the delete takes the write guard
    /// is part of what the delete removes, so it goes with the subtree rather
    /// than being left behind as a root.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_delete_node_takes_a_node_moved_in_ahead_of_it() {
        let (service, _temp) = create_test_service().await;
        let text = |content: &str| Node::new("text".to_string(), content.to_string(), json!({}));
        let target = service.create_node(text("target")).await.unwrap();
        let arriving = service.create_node(text("arriving")).await.unwrap();

        let result = race_subtree_delete_against_move(&service, &target, &arriving, Some(&target))
            .await
            .unwrap();

        assert!(result.existed);
        assert_eq!(result.deleted_count, 2);
        assert!(service.get_node(&target).await.unwrap().is_none());
        assert!(
            service.get_node(&arriving).await.unwrap().is_none(),
            "a node in the subtree at delete time must not survive as a root"
        );
    }

    /// The access gate is asked about the subtree the delete actually
    /// removes: a node the gate refuses, moved into the subtree after the
    /// first check, refuses the whole delete.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_delete_node_gates_a_node_moved_in_ahead_of_it() {
        let (service, _temp) = create_test_service().await;
        let text = |content: &str| Node::new("text".to_string(), content.to_string(), json!({}));
        let target = service.create_node(text("target")).await.unwrap();
        let restricted = service.create_node(text("restricted")).await.unwrap();
        service.set_subtree_access_gate(std::sync::Arc::new(DenyIfPresentGate {
            restricted_id: restricted.clone(),
        }));

        let result =
            race_subtree_delete_against_move(&service, &target, &restricted, Some(&target)).await;

        assert!(
            matches!(
                result,
                Err(NodeServiceError::SubtreeAccessDenied {
                    inaccessible_count: 1
                })
            ),
            "expected SubtreeAccessDenied {{ inaccessible_count: 1 }}, got {result:?}"
        );
        assert!(service.get_node(&target).await.unwrap().is_some());
        assert_eq!(
            service.get_parent(&restricted).await.unwrap().map(|p| p.id),
            Some(target),
            "a refused delete must leave the subtree as it is"
        );
    }

    /// Allows every delete, but first commits a new child under `parent`, so
    /// the subtree it was asked about is stale by the time the delete runs.
    struct GrowingSubtreeGate {
        store: Arc<SqliteStore>,
        parent: String,
        calls: std::sync::atomic::AtomicU32,
    }

    #[async_trait::async_trait]
    impl crate::services::node_service::access_gate::SubtreeAccessGate for GrowingSubtreeGate {
        async fn check_subtree_access(
            &self,
            _node_ids: &[String],
        ) -> crate::services::node_service::access_gate::SubtreeAccessDecision {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let child = self
                .store
                .create_node(
                    Node::new("text".to_string(), "late child".to_string(), json!({})),
                    None,
                    None,
                )
                .await
                .unwrap();
            self.store
                .move_node(&child.id, Some(&self.parent), None)
                .await
                .unwrap();
            crate::services::node_service::access_gate::SubtreeAccessDecision::Allowed
        }
    }

    /// A subtree that changes before every attempt fails the delete after a
    /// bounded number of attempts, with nothing deleted.
    #[tokio::test]
    async fn test_delete_node_gives_up_on_a_subtree_that_keeps_changing() {
        let (service, _temp) = create_test_service().await;
        let target = service
            .create_node(Node::new(
                "text".to_string(),
                "target".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let gate = Arc::new(GrowingSubtreeGate {
            store: Arc::clone(service.store()),
            parent: target.clone(),
            calls: std::sync::atomic::AtomicU32::new(0),
        });
        service.set_subtree_access_gate(gate.clone());

        let version = service.get_node(&target).await.unwrap().unwrap().version;
        let result = service.delete_node(&target, version).await;

        assert!(
            matches!(result, Err(NodeServiceError::TransactionFailed { .. })),
            "expected TransactionFailed, got {result:?}"
        );
        let attempts = gate.calls.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(attempts, super::crud::SUBTREE_DELETE_ATTEMPTS);
        assert!(service.get_node(&target).await.unwrap().is_some());
        assert_eq!(
            service.get_children(&target).await.unwrap().len(),
            attempts as usize,
            "every child added during the attempts must survive"
        );
    }

    // =========================================================================
    // BatchEmitGuard — batched event emission tests
    // =========================================================================

    /// Single `update_node` (non-bulk) must still emit immediately — no guard involved.
    #[tokio::test]
    async fn batch_emit_single_update_is_immediate() {
        let (service, _temp) = create_test_service().await;
        let mut rx = service.subscribe_to_events();

        let id = service
            .create_node(Node::new(
                "text".to_string(),
                "hello".to_string(),
                json!({}),
            ))
            .await
            .unwrap();

        // Drain create event
        let _ = rx.try_recv();

        let update = crate::models::NodeUpdate::new().with_content("updated".to_string());
        service.update_node_unchecked(&id, update).await.unwrap();

        // Event must arrive immediately (no guard active)
        assert!(
            rx.try_recv().is_ok(),
            "single update_node must emit an event immediately"
        );
    }

    /// `bulk_update` via `BatchEmitGuard` must deliver exactly one event per node,
    /// not one per write.
    #[tokio::test]
    async fn batch_emit_bulk_update_coalesces_per_node() {
        let (service, _temp) = create_test_service().await;

        // Create two nodes
        let id1 = service
            .create_node(Node::new(
                "text".to_string(),
                "node 1".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let id2 = service
            .create_node(Node::new(
                "text".to_string(),
                "node 2".to_string(),
                json!({}),
            ))
            .await
            .unwrap();

        // Subscribe after creates so we only see update events
        let mut rx = service.subscribe_to_events();

        let updates = vec![
            (
                id1.clone(),
                crate::models::NodeUpdate::new().with_content("updated 1".to_string()),
            ),
            (
                id2.clone(),
                crate::models::NodeUpdate::new().with_content("updated 2".to_string()),
            ),
        ];

        service.bulk_update(updates).await.unwrap();

        // Collect all events that arrived
        let mut events = Vec::new();
        while let Ok(env) = rx.try_recv() {
            events.push(env);
        }

        // Exactly two events — one per node, not one per write
        assert_eq!(
            events.len(),
            2,
            "bulk_update must emit exactly one event per updated node, got {}",
            events.len()
        );

        let node_ids: Vec<_> = events
            .iter()
            .map(|e| match &e.event {
                DomainEvent::NodeUpdated { node_id, .. } => node_id.clone(),
                other => panic!("unexpected event: {:?}", other),
            })
            .collect();

        assert!(node_ids.contains(&id1));
        assert!(node_ids.contains(&id2));
    }

    /// Guard drops → batch mode resets to Immediate; subsequent single writes broadcast
    /// without buffering.
    #[tokio::test]
    async fn batch_emit_guard_drop_restores_immediate_mode() {
        let (service, _temp) = create_test_service().await;

        let id = service
            .create_node(Node::new("text".to_string(), "node".to_string(), json!({})))
            .await
            .unwrap();

        // Activate and immediately drop the guard
        {
            let _guard = service.begin_batch_emit();
        }

        // Subscribe after guard is dropped
        let mut rx = service.subscribe_to_events();

        let update = crate::models::NodeUpdate::new().with_content("after guard".to_string());
        service.update_node_unchecked(&id, update).await.unwrap();

        assert!(
            rx.try_recv().is_ok(),
            "after guard drop, updates must emit immediately again"
        );
    }

    /// Events buffered while the guard is live must NOT be visible to subscribers
    /// until the guard drops.
    #[tokio::test]
    async fn batch_emit_events_not_visible_until_flush() {
        let (service, _temp) = create_test_service().await;

        let id = service
            .create_node(Node::new("text".to_string(), "node".to_string(), json!({})))
            .await
            .unwrap();

        let mut rx = service.subscribe_to_events();

        let guard = service.begin_batch_emit();

        let update = crate::models::NodeUpdate::new().with_content("buffered".to_string());
        service.update_node_unchecked(&id, update).await.unwrap();

        // No event visible yet
        assert!(
            rx.try_recv().is_err(),
            "event must not be visible before guard drops"
        );

        // Drop guard → flush
        drop(guard);

        assert!(
            rx.try_recv().is_ok(),
            "event must be visible after guard drops"
        );
    }

    // =========================================================================
    // Origin-filtered event channel (subscribe_to_events_excluding_origin / set_excluded_event_origin)
    // =========================================================================

    /// Client id the tests below configure as the excluded origin.
    const EXCLUDED_ORIGIN: &str = "bulk-apply";

    /// Drain a receiver and return the ids of every node-keyed event seen.
    fn drain_node_ids(
        rx: &mut broadcast::Receiver<crate::db::events::EventEnvelope>,
    ) -> Vec<String> {
        let mut ids = Vec::new();
        while let Ok(env) = rx.try_recv() {
            match &env.event {
                DomainEvent::NodeCreated { node_id, .. } => ids.push(node_id.clone()),
                DomainEvent::NodeUpdated { node_id, .. } => ids.push(node_id.clone()),
                DomainEvent::NodeDeleted { id, .. } => ids.push(id.clone()),
                _ => {}
            }
        }
        ids
    }

    /// With no excluded origin configured, the origin-filtered channel mirrors
    /// the main channel exactly — every event reaches both, regardless of
    /// origin tag.
    #[tokio::test]
    async fn origin_filtered_channel_mirrors_main_when_no_origin_excluded() {
        let (service, _temp) = create_test_service().await;
        let mut main_rx = service.subscribe_to_events();
        let mut filtered_rx = service.subscribe_to_events_excluding_origin();

        let tagged = service.with_client(EXCLUDED_ORIGIN);
        let excluded_id = tagged
            .create_node(Node::new(
                "text".to_string(),
                "from excluded origin".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let local_id = service
            .create_node(Node::new(
                "text".to_string(),
                "local".to_string(),
                json!({}),
            ))
            .await
            .unwrap();

        let main_ids = drain_node_ids(&mut main_rx);
        let filtered_ids = drain_node_ids(&mut filtered_rx);

        assert!(main_ids.contains(&excluded_id) && main_ids.contains(&local_id));
        assert!(
            filtered_ids.contains(&excluded_id) && filtered_ids.contains(&local_id),
            "with no excluded origin, the origin-filtered channel must see every event"
        );
    }

    /// Node events: once an origin is excluded, its writes reach the main
    /// channel but not the origin-filtered channel, while normal writes reach
    /// both.
    #[tokio::test]
    async fn origin_filtered_channel_excludes_configured_origin_for_node_events() {
        let (mut service, _temp) = create_test_service().await;
        service.set_excluded_event_origin(EXCLUDED_ORIGIN);

        let mut main_rx = service.subscribe_to_events();
        let mut filtered_rx = service.subscribe_to_events_excluding_origin();

        let excluded_id = service
            .with_client(EXCLUDED_ORIGIN)
            .create_node(Node::new(
                "text".to_string(),
                "from excluded origin".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let local_id = service
            .create_node(Node::new(
                "text".to_string(),
                "local".to_string(),
                json!({}),
            ))
            .await
            .unwrap();

        let main_ids = drain_node_ids(&mut main_rx);
        let filtered_ids = drain_node_ids(&mut filtered_rx);

        assert!(
            main_ids.contains(&excluded_id) && main_ids.contains(&local_id),
            "main channel must observe both the excluded-origin and the normal write"
        );
        assert!(
            filtered_ids.contains(&local_id),
            "origin-filtered channel must observe the normal write"
        );
        assert!(
            !filtered_ids.contains(&excluded_id),
            "origin-filtered channel must NOT observe the excluded-origin write"
        );
    }

    /// Relationship events tagged with the excluded origin are likewise
    /// withheld from the origin-filtered channel but still delivered to the main
    /// channel.
    #[tokio::test]
    async fn origin_filtered_channel_excludes_configured_origin_for_relationship_events() {
        let (mut service, _temp) = create_test_service().await;
        service.set_excluded_event_origin(EXCLUDED_ORIGIN);

        let bulk = service.with_client(EXCLUDED_ORIGIN);
        let root_id = bulk
            .create_node(Node::new("text".to_string(), "root".to_string(), json!({})))
            .await
            .unwrap();
        let child_id = bulk
            .create_node(Node::new(
                "text".to_string(),
                "child".to_string(),
                json!({}),
            ))
            .await
            .unwrap();

        // Subscribe after node creation so only the relationship event is captured.
        let mut main_rx = service.subscribe_to_events();
        let mut filtered_rx = service.subscribe_to_events_excluding_origin();

        // create_parent_edge emits a RelationshipCreated tagged with the
        // excluded origin.
        bulk.create_parent_edge(&child_id, &root_id, InsertPosition::End)
            .await
            .unwrap();

        let count_rel = |rx: &mut broadcast::Receiver<crate::db::events::EventEnvelope>| {
            let mut n = 0;
            while let Ok(env) = rx.try_recv() {
                if matches!(env.event, DomainEvent::RelationshipCreated { .. }) {
                    n += 1;
                }
            }
            n
        };

        assert!(
            count_rel(&mut main_rx) >= 1,
            "main channel must observe the excluded-origin relationship event"
        );
        assert_eq!(
            count_rel(&mut filtered_rx),
            0,
            "origin-filtered channel must NOT observe the excluded-origin relationship event"
        );
    }

    /// A `create_parent_edge` that reparents announces the replaced edge the
    /// way `move_node` does: `RelationshipCreated` for the new parent, then
    /// `RelationshipDeleted` for the former one. A first-time attach and a
    /// same-parent reorder replace no edge and emit no delete (the reorder
    /// announces an update of the edge it keeps), and an
    /// excluded-origin delete stays off the origin-filtered channel.
    #[tokio::test]
    async fn create_parent_edge_reparent_emits_former_parent_delete() {
        let (mut service, _temp) = create_test_service().await;
        service.set_excluded_event_origin(EXCLUDED_ORIGIN);

        let bulk = service.with_client(EXCLUDED_ORIGIN);
        let mut ids = Vec::new();
        for content in ["parent a", "parent b", "child", "sibling"] {
            ids.push(
                bulk.create_node(Node::new(
                    "text".to_string(),
                    content.to_string(),
                    json!({}),
                ))
                .await
                .unwrap(),
            );
        }
        let [parent_a, parent_b, child, sibling] = ids.try_into().unwrap();

        let mut main_rx = service.subscribe_to_events();
        let mut filtered_rx = service.subscribe_to_events_excluding_origin();

        // Only the has_child edge events for `child`, in emission order.
        let child_thing = crate::db::events::node_thing(&child);
        let child_edge_events = |rx: &mut broadcast::Receiver<crate::db::events::EventEnvelope>| {
            let mut seen = Vec::new();
            while let Ok(env) = rx.try_recv() {
                match env.event {
                    DomainEvent::RelationshipCreated { relationship }
                        if relationship.to_id == child_thing =>
                    {
                        seen.push(format!("created:{}", relationship.from_id));
                    }
                    DomainEvent::RelationshipUpdated { relationship }
                        if relationship.to_id == child_thing =>
                    {
                        seen.push(format!("updated:{}", relationship.from_id));
                    }
                    DomainEvent::RelationshipDeleted { from_id, to_id, .. }
                        if to_id == child_thing =>
                    {
                        seen.push(format!("deleted:{}", from_id));
                    }
                    _ => {}
                }
            }
            seen
        };

        // First-time attach, then a same-parent reorder: no delete.
        bulk.create_parent_edge(&sibling, &parent_a, InsertPosition::End)
            .await
            .unwrap();
        bulk.create_parent_edge(&child, &parent_a, InsertPosition::End)
            .await
            .unwrap();
        bulk.create_parent_edge(&child, &parent_a, InsertPosition::Beginning)
            .await
            .unwrap();
        let attach = child_edge_events(&mut main_rx);
        assert_eq!(
            attach,
            vec![
                format!("created:{}", crate::db::events::node_thing(&parent_a)),
                format!("updated:{}", crate::db::events::node_thing(&parent_a)),
            ],
            "a first-time attach is created, a same-parent reorder an update, neither a delete"
        );

        // Reparent: created for the new parent, then deleted for the old one.
        bulk.create_parent_edge(&child, &parent_b, InsertPosition::End)
            .await
            .unwrap();
        let reparent = child_edge_events(&mut main_rx);
        assert_eq!(reparent.len(), 2, "got {reparent:?}");
        assert!(
            reparent[0] == format!("created:{}", crate::db::events::node_thing(&parent_b)),
            "new-parent edge must come first, got {reparent:?}"
        );
        assert!(
            reparent[1] == format!("deleted:{}", crate::db::events::node_thing(&parent_a)),
            "former-parent edge delete must follow, got {reparent:?}"
        );

        assert!(
            child_edge_events(&mut filtered_rx).is_empty(),
            "excluded-origin edge events, the delete included, must not reach the origin-filtered channel"
        );
    }

    /// Batched flush (BatchEmitGuard::drop) honours the origin filter: an
    /// excluded-origin bulk flush reaches the main channel but not the
    /// origin-filtered channel.
    #[tokio::test]
    async fn origin_filtered_channel_excludes_configured_origin_for_batched_flush() {
        let (mut service, _temp) = create_test_service().await;
        service.set_excluded_event_origin(EXCLUDED_ORIGIN);

        let bulk = service.with_client(EXCLUDED_ORIGIN);
        let id = bulk
            .create_node(Node::new("text".to_string(), "node".to_string(), json!({})))
            .await
            .unwrap();

        let mut main_rx = service.subscribe_to_events();
        let mut filtered_rx = service.subscribe_to_events_excluding_origin();

        {
            let _guard = bulk.begin_batch_emit();
            let update = crate::models::NodeUpdate::new().with_content("batched".to_string());
            bulk.update_node_unchecked(&id, update).await.unwrap();
            // Nothing flushes until the guard drops here.
        }

        let main_ids = drain_node_ids(&mut main_rx);
        let filtered_ids = drain_node_ids(&mut filtered_rx);

        assert!(
            main_ids.contains(&id),
            "main channel must observe the batched excluded-origin flush"
        );
        assert!(
            !filtered_ids.contains(&id),
            "origin-filtered channel must NOT observe the batched excluded-origin flush"
        );
    }

    /// `bulk_create_hierarchy_trusted` must emit exactly one Created event per inserted
    /// node with no duplicates, delivered in a single post-commit flush of its
    /// transaction's event buffer rather than one-at-a-time.
    #[tokio::test]
    async fn bulk_create_hierarchy_trusted_coalesces_events_per_root() {
        let (service, _temp) = create_test_service().await;

        // Subscribe before the import so we capture all Created events.
        let mut rx = service.subscribe_to_events();

        // Build a two-level hierarchy: one root + two children.
        let root_id = uuid::Uuid::new_v4().to_string();
        let child1_id = uuid::Uuid::new_v4().to_string();
        let child2_id = uuid::Uuid::new_v4().to_string();

        let nodes = vec![
            (
                root_id.clone(),
                "text".to_string(),
                "root node".to_string(),
                None,
                1.0,
                serde_json::json!({}),
            ),
            (
                child1_id.clone(),
                "text".to_string(),
                "child one".to_string(),
                Some(root_id.clone()),
                1.0,
                serde_json::json!({}),
            ),
            (
                child2_id.clone(),
                "text".to_string(),
                "child two".to_string(),
                Some(root_id.clone()),
                2.0,
                serde_json::json!({}),
            ),
        ];

        service.bulk_create_hierarchy_trusted(nodes).await.unwrap();

        // Drain all events that arrived after the call.
        let mut events = Vec::new();
        while let Ok(env) = rx.try_recv() {
            events.push(env);
        }

        // One event per node, no duplicates — all arrive in a single flush.
        assert_eq!(
            events.len(),
            3,
            "expected exactly one Created event per inserted node, got {}",
            events.len()
        );

        let node_ids: Vec<_> = events
            .iter()
            .map(|e| match &e.event {
                DomainEvent::NodeCreated { node_id, .. } => node_id.clone(),
                other => panic!("unexpected event type: {:?}", other),
            })
            .collect();

        assert!(node_ids.contains(&root_id), "root event missing");
        assert!(node_ids.contains(&child1_id), "child1 event missing");
        assert!(node_ids.contains(&child2_id), "child2 event missing");
    }

    fn text_row(
        id: &str,
        content: &str,
        parent: Option<&str>,
        order: f64,
    ) -> (
        String,
        String,
        String,
        Option<String>,
        f64,
        serde_json::Value,
    ) {
        (
            id.to_string(),
            "text".to_string(),
            content.to_string(),
            parent.map(str::to_string),
            order,
            serde_json::json!({}),
        )
    }

    /// A follow-up write that fails rolls back the whole import: the old
    /// subtree is intact, the new rows are absent and no event is published.
    #[tokio::test]
    async fn trusted_import_follow_up_failure_rolls_back_the_insert_and_prune() {
        let (service, _temp) = create_test_service().await;
        let root = uuid::Uuid::new_v4().to_string();
        let old_child = uuid::Uuid::new_v4().to_string();
        let new_child = uuid::Uuid::new_v4().to_string();
        service
            .bulk_create_hierarchy_trusted(vec![
                text_row(&root, "root", None, 1.0),
                text_row(&old_child, "old", Some(&root), 1.0),
            ])
            .await
            .unwrap();
        let mut rx = service.subscribe_to_events();

        let follow_up = TrustedImportFollowUp {
            archive_ids: vec![],
            refresh_root: Some((
                "no-such-root".to_string(),
                NodeUpdate::new().with_content("renamed".to_string()),
            )),
            prune_ids: vec![old_child.clone()],
        };
        let result = service
            .bulk_create_hierarchy_trusted_with(
                vec![text_row(&new_child, "new", Some(&root), 2.0)],
                follow_up,
            )
            .await;
        assert!(result.is_err(), "the failed refresh fails the import");

        assert!(service.get_node(&old_child).await.unwrap().is_some());
        assert!(service.get_node(&new_child).await.unwrap().is_none());
        assert_eq!(
            service.get_node(&root).await.unwrap().unwrap().content,
            "root"
        );
        assert!(
            rx.try_recv().is_err(),
            "a rolled-back import publishes nothing"
        );
    }

    /// A new archived root is archived before the transaction commits, so a
    /// subscriber never finds it active.
    #[tokio::test]
    async fn trusted_import_archives_a_new_root_before_it_is_observable() {
        let (service, _temp) = create_test_service().await;
        let mut rx = service.subscribe_to_events();
        let root = uuid::Uuid::new_v4().to_string();
        let child = uuid::Uuid::new_v4().to_string();

        service
            .bulk_create_hierarchy_trusted_with(
                vec![
                    text_row(&root, "root", None, 1.0),
                    text_row(&child, "child", Some(&root), 1.0),
                ],
                TrustedImportFollowUp {
                    archive_ids: vec![root.clone()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let mut seen_created = false;
        while let Ok(envelope) = rx.try_recv() {
            if let DomainEvent::NodeCreated { node_id, .. } = envelope.event {
                seen_created = true;
                let stored = service.get_node(&node_id).await.unwrap().unwrap();
                if node_id == root {
                    assert!(!crate::governance::participates(&stored));
                }
            }
        }
        assert!(seen_created);
        let stored = service.get_node(&root).await.unwrap().unwrap();
        assert!(!crate::governance::participates(&stored));
    }

    /// A refresh and prune ride the insert's transaction: the root takes its
    /// new content and mentions, the old children go (with their events), and
    /// ids that no longer exist are ignored.
    #[tokio::test]
    async fn trusted_import_follow_up_refreshes_the_root_and_prunes_the_old_subtree() {
        let (service, _temp) = create_test_service().await;
        let root = uuid::Uuid::new_v4().to_string();
        let old_child = uuid::Uuid::new_v4().to_string();
        let new_child = uuid::Uuid::new_v4().to_string();
        let target = uuid::Uuid::new_v4().to_string();
        service
            .bulk_create_hierarchy_trusted(vec![
                text_row(&root, "root", None, 1.0),
                text_row(&old_child, "old", Some(&root), 1.0),
                text_row(&target, "target", None, 1.0),
            ])
            .await
            .unwrap();
        let mut rx = service.subscribe_to_events();

        let mention = format!("see [@target](nodespace://{target})");
        service
            .bulk_create_hierarchy_trusted_with(
                vec![text_row(&new_child, "new", Some(&root), 2.0)],
                TrustedImportFollowUp {
                    archive_ids: vec![],
                    refresh_root: Some((
                        root.clone(),
                        NodeUpdate::new().with_content(mention.clone()),
                    )),
                    prune_ids: vec![old_child.clone(), "gone".to_string()],
                },
            )
            .await
            .unwrap();

        assert!(service.get_node(&old_child).await.unwrap().is_none());
        let children = service.get_children(&root).await.unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].id, new_child);
        let refreshed = service.get_node(&root).await.unwrap().unwrap();
        assert_eq!(refreshed.content, mention);
        assert_eq!(refreshed.mentions, vec![target.clone()]);
        let mut deleted = Vec::new();
        while let Ok(envelope) = rx.try_recv() {
            if let DomainEvent::NodeDeleted { id, .. } = envelope.event {
                deleted.push(id);
            }
        }
        assert_eq!(deleted, vec![old_child]);
    }

    /// `delete_nodes_in_tx` removes the rows that exist, reports only those,
    /// and handles more ids than one statement carries.
    #[tokio::test]
    async fn delete_nodes_in_tx_skips_missing_ids_and_chunks_large_sets() {
        let (service, _temp) = create_test_service().await;
        let root = uuid::Uuid::new_v4().to_string();
        let mut rows = vec![text_row(&root, "root", None, 1.0)];
        let mut ids: Vec<String> = Vec::new();
        for i in 0..1000 {
            let id = uuid::Uuid::new_v4().to_string();
            rows.push(text_row(&id, "c", Some(&root), i as f64 + 1.0));
            ids.push(id);
        }
        service.bulk_create_hierarchy_trusted(rows).await.unwrap();
        let mut request = ids.clone();
        request.push("missing-a".to_string());
        request.push("missing-b".to_string());

        let deleted = service
            .store()
            .with_transaction(move |tx| {
                Box::pin(async move { SqliteStore::delete_nodes_in_tx(tx, &request).await })
            })
            .await
            .unwrap();

        assert_eq!(deleted.len(), 1000);
        assert!(deleted
            .iter()
            .all(|(id, ty)| ids.contains(id) && ty == "text"));
        assert!(service.get_children(&root).await.unwrap().is_empty());
        assert!(service.get_node(&root).await.unwrap().is_some());
    }

    /// Start a transaction on another task that signals `started` once it
    /// holds the write guard, waits for `proceed`, then emits one event for
    /// `node_id` and commits — or, when `commit` is false, rolls back.
    fn spawn_paused_transaction(
        service: &NodeService,
        node_id: &'static str,
        commit: bool,
    ) -> (
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
        tokio::task::JoinHandle<Result<(), NodeServiceError>>,
    ) {
        let started = Arc::new(tokio::sync::Notify::new());
        let proceed = Arc::new(tokio::sync::Notify::new());
        let (started_in, proceed_in) = (Arc::clone(&started), Arc::clone(&proceed));
        let svc = service.clone();
        let task = tokio::spawn(async move {
            let svc_in = svc.clone();
            svc.with_transaction(move |tx| {
                Box::pin(async move {
                    started_in.notify_one();
                    proceed_in.notified().await;
                    svc_in.emit_event_in_tx(
                        tx,
                        DomainEvent::NodeCreated {
                            node_id: node_id.to_string(),
                            node_type: "text".to_string(),
                        },
                    );
                    if commit {
                        Ok(())
                    } else {
                        Err(NodeServiceError::invalid_update("roll back"))
                    }
                })
            })
            .await
        });
        (started, proceed, task)
    }

    fn received_node_ids(
        rx: &mut broadcast::Receiver<crate::db::events::EventEnvelope>,
    ) -> Vec<String> {
        let mut ids = Vec::new();
        while let Ok(envelope) = rx.try_recv() {
            if let DomainEvent::NodeCreated { node_id, .. } = envelope.event {
                ids.push(node_id);
            }
        }
        ids
    }

    fn emit_created(service: &NodeService, node_id: &str) {
        service.emit_event(DomainEvent::NodeCreated {
            node_id: node_id.to_string(),
            node_type: "text".to_string(),
        });
    }

    fn no_batch_open(service: &NodeService) -> bool {
        service.batch_state.lock().unwrap().batches.is_empty()
    }

    /// A batch guard dropped while another task's transaction runs flushes
    /// its batch then, and nothing is left open afterwards to swallow later
    /// events.
    #[tokio::test]
    async fn batch_guard_dropped_during_a_transaction_leaves_the_slot_immediate() {
        let (service, _temp) = create_test_service().await;
        let mut rx = service.subscribe_to_events();

        let guard = service.begin_batch_emit();
        emit_created(&service, "batched");
        let (started, proceed, task) = spawn_paused_transaction(&service, "in-tx", true);
        started.notified().await;

        drop(guard);
        assert_eq!(received_node_ids(&mut rx), vec!["batched".to_string()]);

        proceed.notify_one();
        task.await.unwrap().unwrap();
        assert_eq!(received_node_ids(&mut rx), vec!["in-tx".to_string()]);
        assert!(no_batch_open(&service));

        emit_created(&service, "after");
        assert_eq!(
            received_node_ids(&mut rx),
            vec!["after".to_string()],
            "a later event must broadcast immediately"
        );
    }

    /// A batch opened while another task's transaction runs receives that
    /// transaction's committed events, and delivers everything on drop.
    #[tokio::test]
    async fn batch_opened_during_a_transaction_receives_its_committed_events() {
        let (service, _temp) = create_test_service().await;
        let mut rx = service.subscribe_to_events();

        let (started, proceed, task) = spawn_paused_transaction(&service, "in-tx", true);
        started.notified().await;
        let guard = service.begin_batch_emit();

        proceed.notify_one();
        task.await.unwrap().unwrap();
        assert!(
            received_node_ids(&mut rx).is_empty(),
            "the transaction's events wait for the batch it found open"
        );

        emit_created(&service, "batched");
        drop(guard);

        let mut ids = received_node_ids(&mut rx);
        ids.sort();
        assert_eq!(ids, vec!["batched".to_string(), "in-tx".to_string()]);
        assert!(no_batch_open(&service));
    }

    /// An event from a write made outside any transaction is never buffered
    /// into another task's transaction, so that transaction rolling back
    /// cannot discard it. `notified-late` stands in for the window a
    /// non-`_in_tx` write notifies in (after releasing the write guard,
    /// while another task's transaction holds it); the `create_node` queued
    /// behind the transaction checks the real write path end to end.
    #[tokio::test]
    async fn a_rolled_back_transaction_never_takes_another_writers_event() {
        let (service, _temp) = create_test_service().await;
        let mut rx = service.subscribe_to_events();

        let (started, proceed, task) = spawn_paused_transaction(&service, "in-tx", false);
        started.notified().await;

        emit_created(&service, "notified-late");
        let node = Node::new("text".to_string(), "plain".to_string(), json!({}));
        let plain_id = node.id.clone();
        let writer = service.clone();
        let plain = tokio::spawn(async move { writer.create_node(node).await });

        proceed.notify_one();
        assert!(task.await.unwrap().is_err(), "the transaction rolls back");
        plain.await.unwrap().unwrap();

        assert_eq!(
            received_node_ids(&mut rx),
            vec!["notified-late".to_string(), plain_id],
            "both committed writes are announced, the rolled-back one is not"
        );
    }

    /// Broadcasting from inside a transaction would announce uncommitted
    /// state, so debug builds refuse it outright.
    #[cfg(debug_assertions)]
    #[tokio::test]
    #[should_panic(expected = "use emit_event_in_tx")]
    async fn emit_event_inside_a_transaction_is_refused() {
        let (service, _temp) = create_test_service().await;
        let svc = service.clone();
        let _ = service
            .with_transaction(move |_tx| {
                Box::pin(async move {
                    emit_created(&svc, "too-early");
                    Ok(())
                })
            })
            .await;
    }

    /// Two batch guards open at once — on different tasks, or nested on one
    /// — each deliver exactly the events of the task that opened them, in
    /// either drop order.
    #[tokio::test]
    async fn concurrent_batch_guards_each_deliver_only_their_own_events() {
        for drop_mine_first in [true, false] {
            let (service, _temp) = create_test_service().await;
            let mut rx = service.subscribe_to_events();

            let mine = service.begin_batch_emit();
            emit_created(&service, "mine-1");
            let svc = service.clone();
            let theirs = tokio::spawn(async move {
                let guard = svc.begin_batch_emit();
                emit_created(&svc, "theirs");
                guard
            })
            .await
            .unwrap();
            emit_created(&service, "mine-2");

            let nested = service.begin_batch_emit();
            emit_created(&service, "nested");
            drop(nested);
            assert_eq!(received_node_ids(&mut rx), vec!["nested".to_string()]);

            let mut delivered = Vec::new();
            if drop_mine_first {
                drop(mine);
                delivered.push(received_node_ids(&mut rx));
                drop(theirs);
                delivered.push(received_node_ids(&mut rx));
            } else {
                drop(theirs);
                delivered.push(received_node_ids(&mut rx));
                drop(mine);
                delivered.push(received_node_ids(&mut rx));
            }
            for ids in &mut delivered {
                ids.sort();
            }
            let mine_ids = vec!["mine-1".to_string(), "mine-2".to_string()];
            let theirs_ids = vec!["theirs".to_string()];
            let expected = if drop_mine_first {
                vec![mine_ids, theirs_ids]
            } else {
                vec![theirs_ids, mine_ids]
            };
            assert_eq!(delivered, expected, "drop_mine_first = {drop_mine_first}");
            assert!(no_batch_open(&service));
        }
    }

    /// Two transactions on different tasks commit inside one open batch and
    /// then publish in the opposite order to their commits: the batch still
    /// holds the later commit's event for the node both touched.
    #[tokio::test]
    async fn batch_keeps_the_later_commit_when_commits_publish_out_of_order() {
        let (service, _temp) = create_test_service().await;
        let mut rx = service.subscribe_to_events();
        let guard = service.begin_batch_emit();

        let commit = |node_type: &'static str| {
            let svc = service.clone();
            tokio::spawn(async move {
                let svc_in = svc.clone();
                svc.run_transaction(move |tx| {
                    Box::pin(async move {
                        svc_in.emit_event_in_tx(
                            tx,
                            DomainEvent::NodeCreated {
                                node_id: "shared".to_string(),
                                node_type: node_type.to_string(),
                            },
                        );
                        Ok(())
                    })
                })
                .await
                .map(|((), committed, _)| committed)
            })
        };
        let earlier = commit("earlier").await.unwrap().unwrap();
        let later = commit("later").await.unwrap().unwrap();
        service.publish_committed(later);
        service.publish_committed(earlier);
        drop(guard);

        let mut node_types = Vec::new();
        while let Ok(envelope) = rx.try_recv() {
            if let DomainEvent::NodeCreated { node_type, .. } = envelope.event {
                node_types.push(node_type);
            }
        }
        assert_eq!(node_types, vec!["later".to_string()]);
    }

    /// The ids of the deleted nodes the receiver holds, in delivery order.
    fn received_deleted_ids(
        rx: &mut broadcast::Receiver<crate::db::events::EventEnvelope>,
    ) -> Vec<String> {
        let mut ids = Vec::new();
        while let Ok(envelope) = rx.try_recv() {
            if let DomainEvent::NodeDeleted { id, .. } = envelope.event {
                ids.push(id);
            }
        }
        ids
    }

    /// Open a batch on another task and hold it there until the returned
    /// guard is dropped, as Sync holds one through a pull.
    async fn batch_open_on_another_task(service: &NodeService) -> BatchEmitGuard {
        let svc = service.clone();
        tokio::spawn(async move { svc.begin_batch_emit() })
            .await
            .unwrap()
    }

    /// Commit one transaction that announces `ids` deleted, in that order.
    async fn delete_in_one_transaction(service: &NodeService, ids: &[String]) {
        let svc = service.clone();
        let ids = ids.to_vec();
        service
            .with_transaction(move |tx| {
                Box::pin(async move {
                    for id in ids {
                        svc.emit_event_in_tx(
                            tx,
                            DomainEvent::NodeDeleted {
                                id,
                                node_type: "text".to_string(),
                            },
                        );
                    }
                    Ok(())
                })
            })
            .await
            .unwrap();
    }

    /// One transaction's events reach subscribers in the order it produced
    /// them, with no batch open and with another task's batch open. The ids
    /// run against their sort order, and there are enough of them that an
    /// order taken from the batch's map would show.
    #[tokio::test]
    async fn one_transactions_events_keep_their_order_with_or_without_a_batch_open() {
        let (service, _temp) = create_test_service().await;
        let mut rx = service.subscribe_to_events();
        let ids: Vec<String> = (0..16u8)
            .rev()
            .map(|n| format!("{n:02x}000000-0000-4000-8000-000000000000"))
            .collect();

        delete_in_one_transaction(&service, &ids).await;
        assert_eq!(received_deleted_ids(&mut rx), ids, "with no batch open");

        let theirs = batch_open_on_another_task(&service).await;
        delete_in_one_transaction(&service, &ids).await;
        assert!(
            received_deleted_ids(&mut rx).is_empty(),
            "the batch holds the events until it closes"
        );
        drop(theirs);
        assert_eq!(
            received_deleted_ids(&mut rx),
            ids,
            "with another task's batch open"
        );
        assert!(no_batch_open(&service));
    }

    /// Two transactions committed while a batch is open, and published in
    /// the opposite order to their commits, reach subscribers in commit
    /// order, each in the order it produced its events.
    #[tokio::test]
    async fn transactions_in_a_batch_keep_commit_order() {
        let (service, _temp) = create_test_service().await;
        let mut rx = service.subscribe_to_events();
        let theirs = batch_open_on_another_task(&service).await;

        let commit = |ids: Vec<String>| {
            let svc = service.clone();
            tokio::spawn(async move {
                let svc_in = svc.clone();
                svc.run_transaction(move |tx| {
                    Box::pin(async move {
                        for id in ids {
                            svc_in.emit_event_in_tx(
                                tx,
                                DomainEvent::NodeDeleted {
                                    id,
                                    node_type: "text".to_string(),
                                },
                            );
                        }
                        Ok(())
                    })
                })
                .await
                .map(|((), committed, _)| committed)
            })
        };
        let ids = |prefix: &str| -> Vec<String> {
            (0..8u8)
                .rev()
                .map(|n| format!("{prefix}{n}-0000-4000-8000-000000000000"))
                .collect()
        };
        let (first_ids, second_ids) = (ids("ffffff0"), ids("0000000"));
        let first = commit(first_ids.clone()).await.unwrap().unwrap();
        let second = commit(second_ids.clone()).await.unwrap().unwrap();
        service.publish_committed(second);
        service.publish_committed(first);
        drop(theirs);

        assert_eq!(
            received_deleted_ids(&mut rx),
            [first_ids, second_ids].concat()
        );
    }

    /// A cascade delete made in one transaction while another task has a
    /// batch open reaches subscribers in the order the delete announced its
    /// nodes, the order it returns them in, as the bulk importer's prune
    /// announces them.
    #[tokio::test]
    async fn a_cascade_delete_in_a_batch_keeps_its_announced_order() {
        let (service, _temp) = create_test_service().await;
        let id = |n: u8| format!("{n:02x}000000-0000-4000-8000-000000000000");
        // A root `ff…` with four children, each with two children, every id
        // sorting before the node it hangs off.
        let mut rows = vec![text_row(&id(0xff), "root", None, 1.0)];
        for c in 0..4u8 {
            let child = id(0xf0 - c * 0x10);
            rows.push(text_row(
                &child,
                "child",
                Some(&id(0xff)),
                f64::from(c) + 1.0,
            ));
            for g in 0..2u8 {
                let grandchild = id(c * 2 + g);
                rows.push(text_row(
                    &grandchild,
                    "grandchild",
                    Some(&child),
                    f64::from(g) + 1.0,
                ));
            }
        }
        let request: Vec<String> = rows.iter().map(|row| row.0.clone()).collect();
        service.bulk_create_hierarchy_trusted(rows).await.unwrap();

        let mut rx = service.subscribe_to_events();
        let theirs = batch_open_on_another_task(&service).await;
        let svc = service.clone();
        let announced = service
            .with_transaction(move |tx| {
                Box::pin(async move {
                    let deleted =
                        crate::db::SqliteStore::delete_nodes_in_tx(tx.store_tx(), &request)
                            .await
                            .map_err(NodeServiceError::from_store)?;
                    let mut announced = Vec::new();
                    for (id, node_type) in deleted {
                        announced.push(id.clone());
                        svc.emit_event_in_tx(tx, DomainEvent::NodeDeleted { id, node_type });
                    }
                    Ok(announced)
                })
            })
            .await
            .unwrap();
        drop(theirs);

        assert_eq!(announced.len(), 13);
        assert_eq!(received_deleted_ids(&mut rx), announced);
    }

    /// Drain every node-keyed event the receiver holds.
    fn drain_node_events(
        rx: &mut broadcast::Receiver<crate::db::events::EventEnvelope>,
    ) -> Vec<DomainEvent> {
        let mut events = Vec::new();
        while let Ok(envelope) = rx.try_recv() {
            if envelope_node_id(&envelope).is_some() {
                events.push(envelope.event);
            }
        }
        events
    }

    fn change(
        key: &str,
        old: Option<Value>,
        new: Option<Value>,
    ) -> crate::db::events::PropertyChange {
        crate::db::events::PropertyChange {
            key: key.to_string(),
            old_value: old,
            new_value: new,
        }
    }

    fn updated(node: &Node, changes: Vec<crate::db::events::PropertyChange>) -> DomainEvent {
        DomainEvent::NodeUpdated {
            node_id: node.id.clone(),
            node_type: node.node_type.clone(),
            node: node.clone(),
            changed_properties: changes,
        }
    }

    /// A node created and then updated inside one batch reaches subscribers
    /// as its `NodeCreated`, so create-keyed subscribers (ADR-060 §7's
    /// `node_created` invariant repair) still see it as new.
    #[tokio::test]
    async fn batch_keeps_a_create_followed_by_updates_as_node_created() {
        let (service, _temp) = create_test_service().await;
        let mut rx = service.subscribe_to_events();

        let guard = service.begin_batch_emit();
        let id = service
            .create_node(Node::new("text".to_string(), "new".to_string(), json!({})))
            .await
            .unwrap();
        let update = crate::models::NodeUpdate::new().with_content("edited".to_string());
        service.update_node_unchecked(&id, update).await.unwrap();
        drop(guard);

        let events = drain_node_events(&mut rx);
        assert_eq!(events.len(), 1, "one event per node, got {events:?}");
        match &events[0] {
            DomainEvent::NodeCreated { node_id, node_type } => {
                assert_eq!(node_id, &id);
                assert_eq!(node_type, "text");
            }
            other => panic!("expected NodeCreated, got {other:?}"),
        }
    }

    /// Two updates to one node inside a batch flush as one `NodeUpdated`
    /// carrying the later node and the net change of every key either
    /// touched; a key that ended where it started is left out.
    #[tokio::test]
    async fn batch_merges_changed_properties_across_updates() {
        let (service, _temp) = create_test_service().await;
        let mut rx = service.subscribe_to_events();
        let first = Node::new("task".to_string(), "v1".to_string(), json!({}));
        let mut second = first.clone();
        second.content = "v2".to_string();

        let guard = service.begin_batch_emit();
        service.emit_event(updated(
            &first,
            vec![
                change("task.status", Some(json!("open")), Some(json!("done"))),
                change("task.priority", Some(json!(1)), Some(json!(2))),
            ],
        ));
        service.emit_event(updated(
            &second,
            vec![
                change("task.priority", Some(json!(2)), Some(json!(1))),
                change("task.due", None, Some(json!("2026-10-01"))),
                change("task.status", Some(json!("done")), Some(json!("closed"))),
            ],
        ));
        drop(guard);

        let events = drain_node_events(&mut rx);
        assert_eq!(events.len(), 1, "one event per node, got {events:?}");
        match &events[0] {
            DomainEvent::NodeUpdated {
                node,
                changed_properties,
                ..
            } => {
                assert_eq!(node.content, "v2", "the later committed node");
                assert_eq!(
                    changed_properties,
                    &vec![
                        change("task.status", Some(json!("open")), Some(json!("closed"))),
                        change("task.due", None, Some(json!("2026-10-01"))),
                    ]
                );
            }
            other => panic!("expected NodeUpdated, got {other:?}"),
        }
    }

    /// Net property changes of two consecutive diffs, including the cases a
    /// round trip cancels and the play write id's later-write-only rule.
    #[test]
    fn merge_property_changes_nets_each_key() {
        use crate::db::events::PLAYBOOK_WRITE_ID_PROPERTY as WRITE_ID;
        let v = || Some(json!("v"));
        let w = || Some(json!("w"));
        let cases: Vec<(&str, Vec<_>, Vec<_>, Vec<_>)> = vec![
            (
                "remove then re-add",
                vec![change("k", v(), None)],
                vec![change("k", None, v())],
                vec![],
            ),
            (
                "add then remove",
                vec![change("k", None, v())],
                vec![change("k", v(), None)],
                vec![],
            ),
            (
                "chained",
                vec![change("k", v(), w())],
                vec![change("k", w(), None)],
                vec![change("k", v(), None)],
            ),
            (
                "user edit after play write",
                vec![change(WRITE_ID, v(), w()), change("k", None, v())],
                vec![change("j", None, v())],
                vec![change("k", None, v()), change("j", None, v())],
            ),
            (
                "play write after user edit",
                vec![change("k", None, v())],
                vec![change(WRITE_ID, v(), w())],
                vec![change("k", None, v()), change(WRITE_ID, v(), w())],
            ),
            (
                "two play writes",
                vec![change(WRITE_ID, None, v())],
                vec![change(WRITE_ID, v(), w())],
                vec![change(WRITE_ID, None, w())],
            ),
        ];
        for (name, earlier, later, expected) in cases {
            assert_eq!(merge_property_changes(earlier, later), expected, "{name}");
        }
    }

    /// Writes to one node from different origins never merge: a sync-applied
    /// create followed by a local update flushes as the sync create and the
    /// local update, each under its own origin, in commit order.
    #[tokio::test]
    async fn batch_keeps_writes_from_different_origins_apart() {
        let (service, _temp) = create_test_service().await;
        let sync = service.with_client("apply");
        let mut rx = service.subscribe_to_events();
        let node = Node::new("text".to_string(), "synced".to_string(), json!({}));

        let guard = service.begin_batch_emit();
        sync.emit_event(DomainEvent::NodeCreated {
            node_id: node.id.clone(),
            node_type: "text".to_string(),
        });
        service.emit_event(updated(
            &node,
            vec![change("text.k", None, Some(json!("local")))],
        ));
        drop(guard);

        let mut flushed = Vec::new();
        while let Ok(envelope) = rx.try_recv() {
            flushed.push(envelope);
        }
        assert_eq!(flushed.len(), 2, "one event per origin, got {flushed:?}");
        assert!(matches!(flushed[0].event, DomainEvent::NodeCreated { .. }));
        assert_eq!(
            flushed[0].metadata.source_client_id.as_deref(),
            Some("apply")
        );
        assert!(matches!(flushed[1].event, DomainEvent::NodeUpdated { .. }));
        assert_ne!(
            flushed[1].metadata.source_client_id.as_deref(),
            Some("apply")
        );
    }

    /// Interleaved writes from two origins flush with the one holding the
    /// newest write last, so a subscriber applying each event's node
    /// snapshot ends on the newest state.
    #[tokio::test]
    async fn batch_flushes_the_newest_write_last_across_origins() {
        let (service, _temp) = create_test_service().await;
        let sync = service.with_client("apply");
        let mut rx = service.subscribe_to_events();
        let v1 = Node::new("text".to_string(), "v1".to_string(), json!({}));
        let mut v2 = v1.clone();
        v2.content = "v2".to_string();
        let mut v3 = v1.clone();
        v3.content = "v3".to_string();

        let guard = service.begin_batch_emit();
        service.emit_event(updated(&v1, vec![]));
        sync.emit_event(updated(&v2, vec![]));
        service.emit_event(updated(&v3, vec![]));
        drop(guard);

        let contents: Vec<_> = drain_node_events(&mut rx)
            .into_iter()
            .map(|event| match event {
                DomainEvent::NodeUpdated { node, .. } => node.content,
                other => panic!("expected NodeUpdated, got {other:?}"),
            })
            .collect();
        assert_eq!(contents, vec!["v2".to_string(), "v3".to_string()]);
    }

    // =========================================================================
    // Write context (`WriteContext`, `with_write_context`)
    // =========================================================================

    /// The write context these tests write with: both flags set, as a writer
    /// applying data whose rules already ran elsewhere sets it.
    const SKIP_RULES: crate::db::events::WriteContext = crate::db::events::WriteContext {
        skip_playbook_triggers: true,
        skip_invariant_rules: true,
        skip_author_links: false,
        skip_date_stamps: false,
        keep_given_times: false,
    };

    /// `with_write_context` and `with_client` each set one thing and keep the
    /// other, in either order, and leave the service they derive from alone.
    /// A plain service and one derived with `with_client` alone write with
    /// the default context.
    #[tokio::test]
    async fn write_context_and_client_id_are_set_independently() {
        let (service, _temp) = create_test_service().await;
        let default = crate::db::events::WriteContext::default();
        assert_eq!(service.write_context(), default);
        assert_eq!(service.with_client("apply").write_context(), default);

        let client_first = service.with_client("apply").with_write_context(SKIP_RULES);
        let context_first = service.with_write_context(SKIP_RULES).with_client("apply");
        for derived in [&client_first, &context_first] {
            assert_eq!(derived.write_context(), SKIP_RULES);
            assert_eq!(derived.client_id.as_deref(), Some("apply"));
            assert!(derived.skips_invariant_rules());
        }
        assert_eq!(service.write_context(), default);
        assert_eq!(service.client_id, None);
        assert!(!service.skips_invariant_rules());
        assert!(!service.with_client("apply").skips_invariant_rules());
    }

    /// A node created with `WriteContext::keep_given_times`, as a writer
    /// applying a change from another device creates it, keeps the
    /// `created_at` and `modified_at` it carries, through the single create
    /// and the batch create alike. The same node created by an ordinary write
    /// is stamped with the current time, and a later update of a kept node is
    /// stamped as any update is.
    #[tokio::test]
    async fn a_create_that_keeps_given_times_stores_the_nodes_own_times() {
        let (service, _temp) = create_test_service().await;
        let applying = service.with_write_context(crate::db::events::WriteContext {
            keep_given_times: true,
            ..SKIP_RULES
        });
        let created_at: chrono::DateTime<chrono::Utc> =
            "2026-03-01T09:15:30.123456Z".parse().unwrap();
        let modified_at: chrono::DateTime<chrono::Utc> =
            "2026-03-02T10:00:00.654321Z".parse().unwrap();
        let written_elsewhere = |content: &str| {
            let mut node = Node::new("text".to_string(), content.to_string(), json!({}));
            node.created_at = created_at;
            node.modified_at = modified_at;
            node
        };

        let single = applying
            .create_node(written_elsewhere("single"))
            .await
            .unwrap();
        let batch = applying
            .bulk_create(vec![
                written_elsewhere("batch a"),
                written_elsewhere("batch b"),
            ])
            .await
            .unwrap();
        for id in std::iter::once(&single).chain(&batch) {
            let stored = service.get_node(id).await.unwrap().unwrap();
            assert_eq!(
                (stored.created_at, stored.modified_at),
                (created_at, modified_at),
                "{id}"
            );
        }

        let before = chrono::Utc::now();
        let local = service
            .create_node(written_elsewhere("local"))
            .await
            .unwrap();
        let local_batch = service
            .bulk_create(vec![written_elsewhere("local batch")])
            .await
            .unwrap();
        for id in std::iter::once(&local).chain(&local_batch) {
            let stored = service.get_node(id).await.unwrap().unwrap();
            assert!(stored.created_at >= before, "{id}: {stored:?}");
            assert!(stored.modified_at >= before, "{id}: {stored:?}");
        }

        let version = service.get_node(&single).await.unwrap().unwrap().version;
        let updated = applying
            .update_node(
                &single,
                version,
                crate::models::NodeUpdate::new().with_content("edited".to_string()),
            )
            .await
            .unwrap();
        assert_eq!(updated.created_at, created_at);
        assert!(updated.modified_at >= before, "{updated:?}");
    }

    /// Every event a write emits carries the write context of the service
    /// that made it, on every write path: in-transaction creates and
    /// updates, bulk creates, relationship writes, and the store's own
    /// notifications (unchecked and version-bump updates, every delete path,
    /// bulk delete). Wherever an event carries the writer's client id, it
    /// carries its write context too, and an ordinary write's events carry
    /// the default. Subscribers of `subscribe_to_events` get the same
    /// envelopes, in the same order.
    #[tokio::test]
    async fn every_event_of_a_write_carries_the_writers_write_context() {
        let (service, _temp) = create_test_service().await;
        let writer = service.with_client("apply").with_write_context(SKIP_RULES);
        let mut rx = service.subscribe_to_emitted_events();
        let mut public_rx = service.subscribe_to_events();
        let text = |content: &str| Node::new("text".to_string(), content.to_string(), json!({}));

        let parent = writer.create_node(text("parent")).await.unwrap();
        let child = writer.create_node(text("child")).await.unwrap();
        writer
            .create_parent_edge(&child, &parent, InsertPosition::End)
            .await
            .unwrap();
        let bulk = writer
            .bulk_create(vec![text("bulk a"), text("bulk b")])
            .await
            .unwrap();
        let version = writer.get_node(&child).await.unwrap().unwrap().version;
        let updated = writer
            .update_node(
                &child,
                version,
                crate::models::NodeUpdate::new().with_content("updated".to_string()),
            )
            .await
            .unwrap();
        writer
            .update_node_unchecked(
                &child,
                crate::models::NodeUpdate::new().with_content("unchecked".to_string()),
            )
            .await
            .unwrap();
        let version = writer.get_node(&child).await.unwrap().unwrap().version;
        assert!(version > updated.version);
        writer.bulk_delete(bulk).await.unwrap();
        let version = writer.get_node(&parent).await.unwrap().unwrap().version;
        writer.delete_node(&parent, version).await.unwrap();
        let unchecked = writer.create_node(text("unchecked delete")).await.unwrap();
        writer.delete_node_unchecked(&unchecked).await.unwrap();
        let checked = writer.create_node(text("checked delete")).await.unwrap();
        let version = writer.get_node(&checked).await.unwrap().unwrap().version;
        writer
            .delete_with_version_check(&checked, version)
            .await
            .unwrap();
        let local = service.create_node(text("local")).await.unwrap();

        let mut seen = std::collections::HashSet::new();
        let mut local_events = 0;
        let mut envelopes = Vec::new();
        while let Ok(emitted) = rx.try_recv() {
            let envelope = &emitted.envelope;
            if envelope.metadata.source_client_id.as_deref() == Some("apply") {
                assert_eq!(emitted.write_context, SKIP_RULES, "{emitted:?}");
                seen.insert(match &envelope.event {
                    DomainEvent::NodeCreated { .. } => "created",
                    DomainEvent::NodeUpdated { .. } => "updated",
                    DomainEvent::NodeDeleted { .. } => "deleted",
                    DomainEvent::RelationshipCreated { .. } => "relationship created",
                    _ => "other",
                });
            } else {
                assert_eq!(
                    emitted.write_context,
                    crate::db::events::WriteContext::default(),
                    "{emitted:?}"
                );
                if matches!(&envelope.event, DomainEvent::NodeCreated { node_id, .. } if *node_id == local)
                {
                    local_events += 1;
                }
            }
            envelopes.push(emitted.envelope);
        }
        assert_eq!(local_events, 1, "the ordinary write's create was seen");
        let mut public = Vec::new();
        while let Ok(envelope) = public_rx.try_recv() {
            public.push(envelope);
        }
        assert_eq!(public, envelopes);
        for kind in ["created", "updated", "deleted", "relationship created"] {
            assert!(seen.contains(kind), "the writer's {kind} events were seen");
        }
    }

    /// Two writes to one node by the same client never merge in a batch when
    /// their write contexts differ: a write that skips playbook triggers must
    /// not reach the engine relabelled as one that does, nor the reverse.
    #[tokio::test]
    async fn batch_keeps_writes_with_different_write_contexts_apart() {
        let (service, _temp) = create_test_service().await;
        let plain = service.with_client("apply");
        let skipping = plain.with_write_context(SKIP_RULES);
        let mut rx = service.subscribe_to_emitted_events();
        let node = Node::new("text".to_string(), "applied".to_string(), json!({}));

        let guard = service.begin_batch_emit();
        skipping.emit_event(DomainEvent::NodeCreated {
            node_id: node.id.clone(),
            node_type: "text".to_string(),
        });
        plain.emit_event(updated(
            &node,
            vec![change("text.k", None, Some(json!("local")))],
        ));
        drop(guard);

        let mut flushed = Vec::new();
        while let Ok(emitted) = rx.try_recv() {
            flushed.push(emitted);
        }
        assert_eq!(
            flushed.len(),
            2,
            "one event per write context, got {flushed:?}"
        );
        assert!(matches!(
            flushed[0].envelope.event,
            DomainEvent::NodeCreated { .. }
        ));
        assert_eq!(flushed[0].write_context, SKIP_RULES);
        assert!(matches!(
            flushed[1].envelope.event,
            DomainEvent::NodeUpdated { .. }
        ));
        assert_eq!(
            flushed[1].write_context,
            crate::db::events::WriteContext::default()
        );
    }

    /// Writes to one node from one writer merge in a batch as before, and the
    /// merged event keeps the writer's write context.
    #[tokio::test]
    async fn a_batch_merge_keeps_the_write_context() {
        let (service, _temp) = create_test_service().await;
        let skipping = service.with_client("apply").with_write_context(SKIP_RULES);
        let mut rx = service.subscribe_to_emitted_events();
        let node = Node::new("text".to_string(), "applied".to_string(), json!({}));

        let guard = service.begin_batch_emit();
        skipping.emit_event(DomainEvent::NodeCreated {
            node_id: node.id.clone(),
            node_type: "text".to_string(),
        });
        skipping.emit_event(updated(
            &node,
            vec![change("text.k", None, Some(json!("applied")))],
        ));
        drop(guard);

        let emitted = rx.try_recv().expect("the merged event");
        assert!(matches!(
            emitted.envelope.event,
            DomainEvent::NodeCreated { .. }
        ));
        assert_eq!(emitted.write_context, SKIP_RULES);
        assert!(rx.try_recv().is_err(), "the two writes merged into one");
    }

    /// Echo suppression is unchanged by a write context: the origin-filtered
    /// channel withholds a writer's events by its client id alone, whatever
    /// context it writes with, and a write context without the excluded
    /// client id is not withheld.
    #[tokio::test]
    async fn origin_filter_excludes_by_client_id_whatever_the_write_context() {
        let (mut service, _temp) = create_test_service().await;
        service.set_excluded_event_origin(EXCLUDED_ORIGIN);
        let mut main_rx = service.subscribe_to_events();
        let mut filtered_rx = service.subscribe_to_events_excluding_origin();
        let text = |content: &str| Node::new("text".to_string(), content.to_string(), json!({}));

        let excluded_skipping = service
            .with_client(EXCLUDED_ORIGIN)
            .with_write_context(SKIP_RULES)
            .create_node(text("excluded, skipping rules"))
            .await
            .unwrap();
        let excluded_plain = service
            .with_client(EXCLUDED_ORIGIN)
            .create_node(text("excluded, plain"))
            .await
            .unwrap();
        let other_skipping = service
            .with_client("other")
            .with_write_context(SKIP_RULES)
            .create_node(text("other client, skipping rules"))
            .await
            .unwrap();

        let main_ids = drain_node_ids(&mut main_rx);
        let filtered_ids = drain_node_ids(&mut filtered_rx);
        for id in [&excluded_skipping, &excluded_plain, &other_skipping] {
            assert!(main_ids.contains(id), "the main channel sees every write");
        }
        assert!(!filtered_ids.contains(&excluded_skipping));
        assert!(!filtered_ids.contains(&excluded_plain));
        assert!(
            filtered_ids.contains(&other_skipping),
            "a write context alone never withholds an event"
        );
    }

    /// A play's write and a user's edit to one node never merge, even from
    /// one client: each keeps its own playbook context.
    #[tokio::test]
    async fn batch_keeps_play_writes_apart_from_other_writes() {
        let (service, _temp) = create_test_service().await;
        let play = service.scoped_for_playbook(crate::db::events::PlaybookExecutionContext {
            originating_event_id: "origin".to_string(),
            depth: 3,
            source_playbook_id: "play-1".to_string(),
        });
        let mut rx = service.subscribe_to_events();
        let node = Node::new("text".to_string(), "n".to_string(), json!({}));

        let guard = service.begin_batch_emit();
        play.emit_event(updated(&node, vec![change("text.a", None, Some(json!(1)))]));
        service.emit_event(updated(&node, vec![change("text.b", None, Some(json!(2)))]));
        drop(guard);

        let mut flushed = Vec::new();
        while let Ok(envelope) = rx.try_recv() {
            flushed.push(envelope);
        }
        assert_eq!(flushed.len(), 2, "one event per writer, got {flushed:?}");
        assert_eq!(
            flushed[0]
                .metadata
                .playbook_context
                .as_ref()
                .map(|context| context.depth),
            Some(3)
        );
        assert!(flushed[1].metadata.playbook_context.is_none());
    }

    /// A delete ends the node, so a batch that created or updated it and
    /// then deleted it flushes the `NodeDeleted` alone.
    #[tokio::test]
    async fn batch_flushes_a_delete_after_other_events_as_the_delete() {
        let (service, _temp) = create_test_service().await;
        let mut rx = service.subscribe_to_events();
        let node = Node::new("text".to_string(), "gone".to_string(), json!({}));

        let guard = service.begin_batch_emit();
        service.emit_event(DomainEvent::NodeCreated {
            node_id: node.id.clone(),
            node_type: "text".to_string(),
        });
        service.emit_event(updated(&node, vec![]));
        service.emit_event(DomainEvent::NodeDeleted {
            id: node.id.clone(),
            node_type: "text".to_string(),
        });
        drop(guard);

        let events = drain_node_events(&mut rx);
        assert!(
            matches!(events.as_slice(), [DomainEvent::NodeDeleted { id, .. }] if id == &node.id),
            "expected the delete alone, got {events:?}"
        );
    }

    /// Two updates whose transactions publish in the opposite order to their
    /// commits still merge in commit order: the earlier commit's `old_value`
    /// and the later commit's `new_value`.
    #[tokio::test]
    async fn batch_merges_out_of_order_publications_in_commit_order() {
        let (service, _temp) = create_test_service().await;
        let mut rx = service.subscribe_to_events();
        let node = Node::new("task".to_string(), "t".to_string(), json!({}));
        let guard = service.begin_batch_emit();

        let commit = |event: DomainEvent| {
            let svc = service.clone();
            tokio::spawn(async move {
                let svc_in = svc.clone();
                svc.run_transaction(move |tx| {
                    Box::pin(async move {
                        svc_in.emit_event_in_tx(tx, event);
                        Ok(())
                    })
                })
                .await
                .map(|((), committed, _)| committed)
            })
        };
        let earlier = commit(updated(
            &node,
            vec![change(
                "task.status",
                Some(json!("open")),
                Some(json!("done")),
            )],
        ))
        .await
        .unwrap()
        .unwrap();
        let later = commit(updated(
            &node,
            vec![change(
                "task.status",
                Some(json!("done")),
                Some(json!("closed")),
            )],
        ))
        .await
        .unwrap()
        .unwrap();
        service.publish_committed(later);
        service.publish_committed(earlier);
        drop(guard);

        let events = drain_node_events(&mut rx);
        match events.as_slice() {
            [DomainEvent::NodeUpdated {
                changed_properties, ..
            }] => assert_eq!(
                changed_properties,
                &vec![change(
                    "task.status",
                    Some(json!("open")),
                    Some(json!("closed"))
                )]
            ),
            other => panic!("expected one NodeUpdated, got {other:?}"),
        }
    }

    /// The batch importer assigns collection membership via
    /// `bulk_add_to_collections_notify`, and each newly created `member_of` edge
    /// MUST emit a RelationshipCreated event so every event subscriber sees the
    /// new membership. The raw store insert emits nothing, so without this no
    /// subscriber would learn of the imported edges.
    #[tokio::test]
    async fn bulk_add_to_collections_notify_emits_relationship_events() {
        let (service, _temp) = create_test_service().await;

        // A stand-in collection plus two content nodes. The store bulk-insert does
        // not type-check the target, so plain nodes suffice to exercise emission.
        let coll = service
            .create_node(Node::new(
                "text".to_string(),
                "Docs collection".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let a = service
            .create_node(Node::new("text".to_string(), "A".to_string(), json!({})))
            .await
            .unwrap();
        let b = service
            .create_node(Node::new("text".to_string(), "B".to_string(), json!({})))
            .await
            .unwrap();

        // Subscribe after node creation so only the membership events are captured.
        let mut rx = service.subscribe_to_events();

        let created = service
            .bulk_add_to_collections_notify(&[(a.clone(), coll.clone()), (b.clone(), coll.clone())])
            .await
            .unwrap();
        assert_eq!(created, 2, "two new memberships created");

        let mut member_of_events = 0;
        while let Ok(env) = rx.try_recv() {
            if let DomainEvent::RelationshipCreated { relationship } = &env.event {
                if relationship.relationship_type == "member_of" {
                    member_of_events += 1;
                }
            }
        }
        assert_eq!(
            member_of_events, 2,
            "each new member_of edge must emit a RelationshipCreated event",
        );

        // Idempotent re-assert: an already-present edge creates nothing and, so,
        // emits nothing (no spurious re-emit).
        let mut rx2 = service.subscribe_to_events();
        let again = service
            .bulk_add_to_collections_notify(&[(a.clone(), coll.clone())])
            .await
            .unwrap();
        assert_eq!(again, 0, "existing membership is not recreated");
        assert!(
            rx2.try_recv().is_err(),
            "no event fires for an already-present edge",
        );
    }

    /// A bulk import's membership burst must not overflow the domain-event
    /// broadcast and drop edges for a lagging subscriber. Emit a burst LARGER
    /// than the old 128 capacity and assert a subscriber receives every event
    /// (no `Lagged`). This guards the channel capacity: at 128 this burst
    /// would drop events; at 4096 it does not.
    #[tokio::test]
    async fn bulk_membership_burst_does_not_overflow_the_event_channel() {
        use tokio::sync::broadcast::error::TryRecvError;
        let (service, _temp) = create_test_service().await;

        // One collection plus a burst of content nodes, all created BEFORE the
        // subscription so only the membership events land in the receiver's buffer.
        let coll = service
            .create_node(Node::new("text".to_string(), "coll".to_string(), json!({})))
            .await
            .unwrap();
        const BURST: usize = 300; // > 128 (old cap), < 4096 (new cap)
        let mut memberships = Vec::with_capacity(BURST);
        for i in 0..BURST {
            let id = service
                .create_node(Node::new("text".to_string(), format!("n{i}"), json!({})))
                .await
                .unwrap();
            memberships.push((id, coll.clone()));
        }

        // Subscribe AFTER node creation → the receiver's buffer starts empty and
        // only accumulates the membership burst.
        let mut rx = service.subscribe_to_events();
        let created = service
            .bulk_add_to_collections_notify(&memberships)
            .await
            .unwrap();
        assert_eq!(created, BURST, "all memberships created");

        let mut member_of_events = 0usize;
        loop {
            match rx.try_recv() {
                Ok(env) => {
                    if let DomainEvent::RelationshipCreated { relationship } = &env.event {
                        if relationship.relationship_type == "member_of" {
                            member_of_events += 1;
                        }
                    }
                }
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
                Err(TryRecvError::Lagged(n)) => {
                    panic!("event channel lagged by {n} — capacity too small for the burst")
                }
            }
        }
        assert_eq!(
            member_of_events, BURST,
            "every membership event was buffered — none dropped by a too-small channel",
        );
    }

    /// Single-node creation via `create_node` must still emit immediately (not
    /// accidentally held back by a batch guard from a prior bulk import).
    #[tokio::test]
    async fn single_create_after_trusted_import_emits_immediately() {
        let (service, _temp) = create_test_service().await;

        // Run a bulk import first.
        let root_id = uuid::Uuid::new_v4().to_string();
        service
            .bulk_create_hierarchy_trusted(vec![(
                root_id.clone(),
                "text".to_string(),
                "imported".to_string(),
                None,
                1.0,
                serde_json::json!({}),
            )])
            .await
            .unwrap();

        // Subscribe after the import; batch guard should be dropped by now.
        let mut rx = service.subscribe_to_events();

        // A fresh single create must emit without batching.
        service
            .create_node(Node::new(
                "text".to_string(),
                "standalone".to_string(),
                serde_json::json!({}),
            ))
            .await
            .unwrap();

        assert!(
            rx.try_recv().is_ok(),
            "single create after bulk import must emit immediately"
        );
    }

    // --- DatabaseSettingsNode seeding tests (ADR-037) ---

    #[tokio::test]
    async fn test_seed_database_settings_singleton_with_owner_edge() {
        let (service, _temp) = create_test_service().await;

        // Exactly one database-settings node, with the reserved id.
        let settings = service
            .query_nodes_by_type("database-settings", true)
            .await
            .unwrap();
        assert_eq!(
            settings.len(),
            1,
            "a fresh install must seed exactly one DatabaseSettingsNode"
        );
        let node = &settings[0];
        assert_eq!(node.id, DATABASE_SETTINGS_NODE_ID);
        // Stored under its ADR-078 bucket, where seeding writes only the
        // schema defaults: a database requires no extension (ADR-083 §2),
        // captures nothing, serves no external tools and has no providers
        // (ADR-095).
        assert_eq!(
            node.properties,
            serde_json::json!({ "database-settings": {
                "required_extensions": [],
                "capture_enabled": false,
                "providers": [],
            } }),
            "seeding writes only the schema defaults onto the singleton"
        );

        // Exactly one local person, and exactly one has_role owner edge to the singleton.
        let people = service.query_nodes_by_type("person", true).await.unwrap();
        assert_eq!(people.len(), 1);
        let person_id = people[0].id.clone();

        let targets = service
            .get_related_nodes(&person_id, "has_role", "out")
            .await
            .unwrap();
        assert_eq!(targets.len(), 1, "exactly one has_role edge must be seeded");
        assert_eq!(targets[0].id, DATABASE_SETTINGS_NODE_ID);

        let edge = service
            .store()
            .get_relationship_record(&person_id, DATABASE_SETTINGS_NODE_ID, "has_role")
            .await
            .unwrap()
            .expect("owner has_role edge exists");
        assert_eq!(
            edge.properties,
            serde_json::json!({}),
            "the owner edge records whose database this is and carries no properties"
        );

        // The owner edge is how the local user is found.
        let local = service
            .get_local_person()
            .await
            .unwrap()
            .expect("the seeded owner resolves");
        assert_eq!(local.id, person_id);
    }

    /// ADR-069 §1a/S5 regression test for F13: the seeding guard must check
    /// the owner EDGE's existence, not merely the settings node's. Before
    /// this fix, once the singleton node existed, the guard short-circuited
    /// unconditionally and a missing owner edge (e.g. from a prior failed
    /// seed) was never retried — the database was permanently ownerless.
    /// Simulates that prior partial failure by deleting the edge the normal
    /// seeding path already created, then re-running the seeding step
    /// directly (as a fresh app open would) and asserting the edge is
    /// repaired rather than silently skipped.
    #[tokio::test]
    async fn test_seed_database_settings_repairs_missing_owner_edge() {
        let (service, _temp) = create_test_service().await;

        let people = service.query_nodes_by_type("person", true).await.unwrap();
        let person_id = people[0].id.clone();

        // Simulate the F13 partial-failure state: settings node exists, but
        // its owner edge does not (as if the edge write had failed on a
        // prior seed attempt).
        service
            .store()
            .delete_generic_relationship(&person_id, DATABASE_SETTINGS_NODE_ID, "has_role")
            .await
            .unwrap();
        assert!(
            service
                .store()
                .get_relationship_record(&person_id, DATABASE_SETTINGS_NODE_ID, "has_role")
                .await
                .unwrap()
                .is_none(),
            "precondition: owner edge must be gone before the repair runs"
        );

        // Re-run the seeding step directly, as a fresh app open would.
        service.seed_database_settings_if_needed().await.unwrap();

        let repaired_edge = service
            .store()
            .get_relationship_record(&person_id, DATABASE_SETTINGS_NODE_ID, "has_role")
            .await
            .unwrap();
        assert!(
            repaired_edge.is_some(),
            "the missing owner edge must be repaired, not silently left missing \
             just because the settings node already existed"
        );

        // Still exactly one settings node — the repair must not have
        // duplicated it via a second create.
        let settings = service
            .query_nodes_by_type("database-settings", true)
            .await
            .unwrap();
        assert_eq!(settings.len(), 1);
    }

    /// The `has_role` edges into the settings singleton, by holder.
    async fn owner_edge_holders(service: &NodeService) -> Vec<String> {
        let mut holders: Vec<String> = service
            .get_related_nodes(DATABASE_SETTINGS_NODE_ID, "has_role", "in")
            .await
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        holders.sort();
        holders
    }

    /// A node whose type extends `collection` gets the same member_of cycle
    /// guard as a plain collection when it is filed through the store directly.
    #[tokio::test]
    async fn test_store_add_to_collection_guards_cycle_for_collection_subtype() {
        let (service, _temp) = create_test_service().await;
        crate::schema::handle_create_schema(
            &Arc::new(service.clone()),
            json!({ "name": "Shelf", "extends": "collection", "fields": [] }),
        )
        .await
        .unwrap();
        let shelf = service
            .create_node(Node::new(
                "shelf".to_string(),
                "Shelf".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let outer = service
            .create_node(Node::new(
                "collection".to_string(),
                "Outer".to_string(),
                json!({}),
            ))
            .await
            .unwrap();

        service
            .store()
            .add_to_collection(&shelf, &outer, &json!({}))
            .await
            .unwrap();
        let err = service
            .store()
            .add_to_collection(&outer, &shelf, &json!({}))
            .await
            .expect_err("a member_of loop through a collection subtype must be refused");
        assert!(err.to_string().contains("collection_cycle"), "got: {err}");

        let err = service
            .store()
            .add_to_collection(&shelf, &shelf, &json!({}))
            .await
            .expect_err("a collection subtype cannot be filed into itself");
        assert!(err.to_string().contains("collection_cycle"), "got: {err}");
    }

    /// A user type extending `person` whose id sorts before it, and one
    /// instance of it created after the seeded local person.
    async fn person_subtype_instance(service: &NodeService) -> String {
        crate::schema::handle_create_schema(
            &Arc::new(service.clone()),
            json!({ "name": "Customer", "extends": "person", "fields": [] }),
        )
        .await
        .unwrap();
        service
            .create_node(Node::new("customer".to_string(), String::new(), json!({})))
            .await
            .unwrap()
    }

    /// A query by type returns a subtype's rows before `person`'s when its id
    /// sorts first. The guard asks whether anyone holds the owner edge, not
    /// whether that first row does, so a reopen adds no second owner.
    #[tokio::test]
    async fn test_seed_database_settings_adds_no_owner_for_a_person_subtype_instance() {
        let (service, _temp) = create_test_service().await;
        let seeded_id = service.get_local_person().await.unwrap().unwrap().id;
        person_subtype_instance(&service).await;

        service.seed_database_settings_if_needed().await.unwrap();

        assert_eq!(owner_edge_holders(&service).await, [seeded_id]);
    }

    /// A merge moves the owner edge from the merged-away seed onto the
    /// survivor; the next open keeps it there and adds none to the archived
    /// seed, so the local user stays the survivor.
    #[tokio::test]
    async fn test_seed_database_settings_keeps_the_owner_a_merge_moved() {
        let (service, _temp) = create_test_service().await;
        let seeded_id = service.get_local_person().await.unwrap().unwrap().id;
        let survivor_id = service
            .create_node(Node::new("person".to_string(), String::new(), json!({})))
            .await
            .unwrap();
        service
            .merge_nodes(&survivor_id, &seeded_id, None)
            .await
            .unwrap();
        assert_eq!(
            owner_edge_holders(&service).await,
            std::slice::from_ref(&survivor_id)
        );

        service.seed_database_settings_if_needed().await.unwrap();

        assert_eq!(
            owner_edge_holders(&service).await,
            std::slice::from_ref(&survivor_id)
        );
        assert_eq!(
            service.get_local_person().await.unwrap().unwrap().id,
            survivor_id
        );
    }

    /// With no owner edge, the local user is the first person by creation,
    /// whatever order a query by type returns rows in, and seeding repairs
    /// the edge onto that same person.
    #[tokio::test]
    async fn test_missing_owner_edge_resolves_and_repairs_to_the_first_created_person() {
        let (service, _temp) = create_test_service().await;
        let seeded_id = service.get_local_person().await.unwrap().unwrap().id;
        person_subtype_instance(&service).await;
        service
            .delete_relationship(&seeded_id, "has_role", DATABASE_SETTINGS_NODE_ID)
            .await
            .unwrap();
        assert!(owner_edge_holders(&service).await.is_empty());

        assert_eq!(
            service.get_local_person().await.unwrap().unwrap().id,
            seeded_id
        );
        service.seed_database_settings_if_needed().await.unwrap();
        assert_eq!(owner_edge_holders(&service).await, [seeded_id]);
    }

    // --- AI chats are plain nodes (ADR-083 §7) ---

    /// Wire a playbook lifecycle into `service` and activate every Play the
    /// database seeded, as the running app does. Invariant rules dispatch
    /// inline in `create_node`, but only once a lifecycle holds them; without
    /// this a test would pass whatever the seeded Plays do.
    async fn activate_seeded_plays(service: &NodeService) {
        let engine = crate::playbook::PlaybookEngine::new(Arc::new(service.clone()));
        service.set_playbook_lifecycle(engine.lifecycle().clone());
        let plays = service.query_nodes_by_type("play", true).await.unwrap();
        assert!(!plays.is_empty(), "core Plays are seeded on open");
        let lifecycle = engine.lifecycle();
        let mut lm = lifecycle.write().unwrap();
        for play in &plays {
            lm.activate_play(play)
                .expect("a seeded Play must parse and activate");
        }
    }

    /// With every seeded Play active, a new chat joins no collection and can
    /// be placed under a page like any other node.
    #[tokio::test]
    async fn test_a_new_ai_chat_has_no_member_of_edge_and_moves_under_a_page() {
        let (service, _temp) = create_test_service().await;
        activate_seeded_plays(&service).await;

        let chat_id = service
            .create_node(Node::new(
                "ai-chat-native".to_string(),
                "Untitled".to_string(),
                serde_json::json!({ "agent": "nodespace" }),
            ))
            .await
            .unwrap();
        let page_id = service
            .create_node(Node::new(
                "text".to_string(),
                "A page".to_string(),
                serde_json::json!({}),
            ))
            .await
            .unwrap();

        let memberships = service
            .get_related_nodes(&chat_id, "member_of", "out")
            .await
            .unwrap();
        assert!(
            memberships.is_empty(),
            "a new ai-chat must not be filed in any collection: {memberships:?}"
        );

        let chat = service.get_node(&chat_id).await.unwrap().unwrap();
        service
            .move_node(
                &chat_id,
                chat.version,
                Some(&page_id),
                crate::services::InsertPosition::End,
            )
            .await
            .expect("an ai-chat can be moved under a page");
        let parent = service.get_parent(&chat_id).await.unwrap();
        assert_eq!(parent.map(|p| p.id), Some(page_id));
    }

    // --- get_local_person / set_local_person_identity (ADR-037) ---

    #[tokio::test]
    async fn test_get_local_person_resolves_the_seeded_owner() {
        let (service, _temp) = create_test_service().await;

        let people = service.query_nodes_by_type("person", true).await.unwrap();
        assert_eq!(people.len(), 1);
        let originally_seeded_id = people[0].id.clone();

        // Move the owner has_role edge onto a SECOND, later-created person.
        // `query_nodes_by_type` happens to return the originally-seeded person
        // first (creation order), so a naive "first person" implementation
        // would pass a test that only ever has one person, or adds a second
        // one that is never actually wired as the owner — it would return the
        // right answer for the wrong reason. Rewiring which person actually
        // holds the has_role edge forces resolution to depend on the edge:
        // only a real edge-based lookup returns the new owner here.
        let new_owner_id = service
            .create_node(Node::new(
                "person".to_string(),
                String::new(),
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        service
            .delete_relationship(&originally_seeded_id, "has_role", DATABASE_SETTINGS_NODE_ID)
            .await
            .unwrap();
        service
            .create_relationship(
                &new_owner_id,
                "has_role",
                DATABASE_SETTINGS_NODE_ID,
                serde_json::json!({}),
            )
            .await
            .unwrap();

        let local = service
            .get_local_person()
            .await
            .unwrap()
            .expect("a local person must resolve when an owner edge exists");
        assert_eq!(
            local.id, new_owner_id,
            "must resolve whoever currently holds the has_role edge, \
             not just the first person node"
        );
    }

    #[tokio::test]
    async fn test_get_local_person_falls_back_to_first_person_when_owner_edge_missing() {
        let (service, _temp) = create_test_service().await;

        let people = service.query_nodes_by_type("person", true).await.unwrap();
        let seeded_id = people[0].id.clone();

        // Simulate a database whose owner edge was dropped: remove the
        // has_role edge entirely.
        service
            .delete_relationship(&seeded_id, "has_role", DATABASE_SETTINGS_NODE_ID)
            .await
            .unwrap();
        let via_edge = service
            .get_related_nodes(DATABASE_SETTINGS_NODE_ID, "has_role", "in")
            .await
            .unwrap();
        assert!(via_edge.is_empty(), "edge must actually be gone");

        // The fallback still resolves to the (only) person node.
        let local = service
            .get_local_person()
            .await
            .unwrap()
            .expect("fallback must still resolve a local person");
        assert_eq!(local.id, seeded_id);
    }

    #[tokio::test]
    async fn test_owner_edge_repair_skips_an_archived_first_person() {
        let (service, _temp) = create_test_service().await;

        let seeded = service.query_nodes_by_type("person", true).await.unwrap();
        let seeded = &seeded[0];
        let later_id = service
            .create_node(Node::new(
                "person".to_string(),
                String::new(),
                serde_json::json!({}),
            ))
            .await
            .unwrap();

        // The earliest person is archived and the owner edge is gone.
        service
            .update_node(
                &seeded.id,
                seeded.version,
                NodeUpdate::new().with_lifecycle_status(crate::governance::ARCHIVED.to_string()),
            )
            .await
            .unwrap();
        service
            .delete_relationship(&seeded.id, "has_role", DATABASE_SETTINGS_NODE_ID)
            .await
            .unwrap();

        service.seed_database_settings_if_needed().await.unwrap();

        let owners = service
            .get_related_nodes(DATABASE_SETTINGS_NODE_ID, "has_role", "in")
            .await
            .unwrap();
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].id, later_id, "ownership goes to a live person");
    }

    // Minimal tracing subscriber that records whether a `WARN`-level event
    // fired during a closure, without needing a dedicated test-capture crate.
    struct WarnFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl tracing::subscriber::Subscriber for WarnFlag {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() == tracing::Level::WARN
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::WARN {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    async fn warn_fired_during<F, Fut, T>(f: F) -> (T, bool)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let subscriber = WarnFlag(fired.clone());
        // `with_default` only covers the *synchronous* extent of the closure
        // passed to it — an `.await`ed future keeps running after that
        // closure returns, on whatever context polls it next, so the guard
        // must stay entered across the whole await rather than just the
        // call that constructs the future.
        let dispatch = tracing::Dispatch::new(subscriber);
        let _guard = tracing::dispatcher::set_default(&dispatch);
        let result = f().await;
        drop(_guard);
        (result, fired.load(std::sync::atomic::Ordering::SeqCst))
    }

    #[tokio::test]
    async fn test_get_local_person_warns_when_more_than_one_has_role_edge_exists() {
        let (service, _temp) = create_test_service().await;

        let people = service.query_nodes_by_type("person", true).await.unwrap();
        let seeded_id = people[0].id.clone();

        // A second has_role edge onto the singleton, from another person. A
        // database has one owner, so this is the anomaly the warning surfaces.
        let other_id = service
            .create_node(Node::new(
                "person".to_string(),
                String::new(),
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        service
            .create_relationship(
                &other_id,
                "has_role",
                DATABASE_SETTINGS_NODE_ID,
                serde_json::json!({}),
            )
            .await
            .unwrap();

        let (local, warned) = warn_fired_during(|| service.get_local_person()).await;
        let local = local.unwrap().expect("a local person must still resolve");
        assert_eq!(
            local.id, seeded_id,
            "must resolve the earliest-created person holding a has_role edge"
        );
        assert!(
            warned,
            "must warn when more than one has_role edge points at the singleton"
        );
    }

    #[tokio::test]
    async fn test_get_local_person_does_not_warn_for_the_seeded_owner_edge() {
        let (service, _temp) = create_test_service().await;

        let people = service.query_nodes_by_type("person", true).await.unwrap();
        let seeded_id = people[0].id.clone();

        let (local, warned) = warn_fired_during(|| service.get_local_person()).await;
        let local = local.unwrap().expect("the seeded owner resolves");
        assert_eq!(local.id, seeded_id);
        assert!(
            !warned,
            "a property-less owner edge is the expected shape and must not warn"
        );
    }

    #[tokio::test]
    async fn test_get_local_person_warns_when_no_has_role_edge_exists() {
        let (service, _temp) = create_test_service().await;

        let people = service.query_nodes_by_type("person", true).await.unwrap();
        let seeded_id = people[0].id.clone();

        // No has_role edge at all: seeding guarantees one, so its absence is
        // an anomaly the fallback must surface.
        service
            .delete_relationship(&seeded_id, "has_role", DATABASE_SETTINGS_NODE_ID)
            .await
            .unwrap();

        let (local, warned) = warn_fired_during(|| service.get_local_person()).await;
        let local = local
            .unwrap()
            .expect("fallback must still resolve a local person");
        assert_eq!(local.id, seeded_id);
        assert!(
            warned,
            "must warn when the fallback runs because no has_role edge exists"
        );
    }

    #[tokio::test]
    async fn test_get_local_person_returns_none_with_no_person_node_at_all() {
        let (service, _temp) = create_test_service().await;

        let people = service.query_nodes_by_type("person", true).await.unwrap();
        let seeded = people[0].clone();
        service
            .delete_node(&seeded.id, seeded.version)
            .await
            .unwrap();

        let local = service.get_local_person().await.unwrap();
        assert!(
            local.is_none(),
            "no person node exists anywhere, so there is nothing to resolve"
        );
    }

    #[tokio::test]
    async fn test_set_local_person_identity_writes_to_the_seeded_node_not_a_new_one() {
        let (service, _temp) = create_test_service().await;

        let people = service.query_nodes_by_type("person", true).await.unwrap();
        let seeded_id = people[0].id.clone();

        let updated = service
            .set_local_person_identity("Alice", "Example", "alice@example.com")
            .await
            .unwrap();

        assert_eq!(
            updated.id, seeded_id,
            "the write must land on the seeded node, never create a new person"
        );
        assert_eq!(updated.properties["person"]["first_name"], "Alice");
        assert_eq!(updated.properties["person"]["last_name"], "Example");
        assert_eq!(updated.properties["person"]["email"], "alice@example.com");

        // Still exactly one person — no duplicate was created.
        let people_after = service.query_nodes_by_type("person", true).await.unwrap();
        assert_eq!(people_after.len(), 1);
    }

    #[tokio::test]
    async fn test_set_local_person_identity_trims_whitespace_and_clears_on_empty() {
        let (service, _temp) = create_test_service().await;

        let first = service
            .set_local_person_identity("  Bob  ", "  Example  ", "  bob@example.com  ")
            .await
            .unwrap();
        assert_eq!(
            first.properties["person"]["first_name"], "Bob",
            "leading/trailing whitespace on first_name must be trimmed"
        );
        assert_eq!(first.properties["person"]["last_name"], "Example");
        assert_eq!(
            first.properties["person"]["email"], "bob@example.com",
            "leading/trailing whitespace on email must be trimmed"
        );

        // A second save with an empty email clears it rather than leaving
        // the previous value in place — this is a full-value write, not a
        // sparse patch, matching the "email-only clears name" symmetric case
        // the wizard's skippable design relies on.
        let updated = service
            .set_local_person_identity("Bob", "Example", "")
            .await
            .unwrap();

        assert_eq!(updated.properties["person"]["first_name"], "Bob");
        assert_eq!(updated.properties["person"]["last_name"], "Example");
        assert_eq!(updated.properties["person"]["email"], "");
    }

    /// Relationship viewer aggregation: an outbound relationship
    /// (with edge_fields + edge properties) and its inbound reverse must both
    /// surface, carrying the edge data, from opposite ends of the SAME edge.
    #[tokio::test]
    async fn test_get_node_relationships_outbound_inbound_with_edges() {
        let (service, _temp) = create_test_service().await;
        let service = std::sync::Arc::new(service);
        let store = service.store();

        // Target schema (no relationships).
        store
            .create_node(
                Node::new_with_id(
                    "widget".to_string(),
                    "schema".to_string(),
                    "Widget".to_string(),
                    serde_json::json!({ "fields": [], "relationships": [] }),
                ),
                None,
                None,
            )
            .await
            .unwrap();

        // Source schema: gadget --assigned_to--> widget, with a `role` edge field.
        store
            .create_node(
                Node::new_with_id(
                    "gadget".to_string(),
                    "schema".to_string(),
                    "Gadget".to_string(),
                    serde_json::json!({ "fields": [] }),
                ),
                None,
                None,
            )
            .await
            .unwrap();
        let declarations: Vec<crate::models::schema::SchemaRelationship> =
            serde_json::from_value(serde_json::json!([{
                "name": "assigned_to",
                "targetType": "widget",
                "direction": "out",
                "cardinality": "many",
                "reverseName": "gadgets",
                "reverseCardinality": "many",
                "edgeFields": [{ "name": "role", "type": "text" }]
            }]))
            .unwrap();
        service
            .set_schema_relationships("gadget", &declarations)
            .await
            .unwrap();

        // Instances + a single edge carrying `role`.
        store
            .create_node(
                Node::new_with_id(
                    "c842fee0-798a-56ce-a2a1-9d9b4d226b8c".to_string(),
                    "gadget".to_string(),
                    "Gadget One".to_string(),
                    serde_json::json!({}),
                ),
                None,
                None,
            )
            .await
            .unwrap();
        store
            .create_node(
                Node::new_with_id(
                    "5c115e74-4f2a-5af0-9741-d3d785a753b8".to_string(),
                    "widget".to_string(),
                    "Widget One".to_string(),
                    serde_json::json!({}),
                ),
                None,
                None,
            )
            .await
            .unwrap();
        store
            .create_generic_relationship(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                "assigned_to",
                None,
                &serde_json::json!({"role":"lead"}),
            )
            .await
            .unwrap();

        // Outbound (from the source): assigned_to → widget, edge role=lead.
        let out = crate::ops::rel_ops::get_node_relationships(
            &service,
            "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
        )
        .await
        .unwrap();
        let group = out
            .groups
            .iter()
            .find(|g| g.relationship_name == "assigned_to" && g.direction == "out")
            .expect("outbound assigned_to group present");
        assert_eq!(group.target_type.as_deref(), Some("widget"));
        assert_eq!(group.count, 1);
        assert_eq!(group.related[0].id, "5c115e74-4f2a-5af0-9741-d3d785a753b8");
        assert_eq!(group.related[0].edge_properties["role"], "lead");
        assert!(group.edge_fields.is_some(), "edge_fields carried through");

        // Inbound (from the target): the SAME edge, labeled by reverse_name.
        let inb = crate::ops::rel_ops::get_node_relationships(
            &service,
            "5c115e74-4f2a-5af0-9741-d3d785a753b8",
        )
        .await
        .unwrap();
        let group = inb
            .groups
            .iter()
            .find(|g| g.relationship_name == "assigned_to" && g.direction == "in")
            .expect("inbound assigned_to group present");
        assert_eq!(group.reverse_name, "gadgets");
        assert_eq!(group.source_type, "gadget");
        assert_eq!(group.target_type.as_deref(), Some("gadget"));
        assert_eq!(group.count, 1);
        assert_eq!(group.related[0].id, "c842fee0-798a-56ce-a2a1-9d9b4d226b8c");
        assert_eq!(group.related[0].edge_properties["role"], "lead");

        // Built-in structural relationships are excluded from both views.
        assert!(
            out.groups
                .iter()
                .all(|g| g.relationship_name != "has_child" && g.relationship_name != "mentions"),
            "built-in relationships must not appear"
        );
    }

    #[tokio::test]
    async fn test_get_node_relationships_emits_empty_declared_groups() {
        // A declared relationship must surface even with zero edges — on BOTH
        // sides — so the viewer can add the first edge and the visibility gate
        // can tell "declared but unlinked" from "no relationship at all".
        // Regression for the inbound branch, which previously skipped empties
        // while the outbound branch emitted them.
        let (service, _temp) = create_test_service().await;
        let service = std::sync::Arc::new(service);
        let store = service.store();

        store
            .create_node(
                Node::new_with_id(
                    "widget".to_string(),
                    "schema".to_string(),
                    "Widget".to_string(),
                    serde_json::json!({ "fields": [], "relationships": [] }),
                ),
                None,
                None,
            )
            .await
            .unwrap();
        store
            .create_node(
                Node::new_with_id(
                    "gadget".to_string(),
                    "schema".to_string(),
                    "Gadget".to_string(),
                    serde_json::json!({ "fields": [] }),
                ),
                None,
                None,
            )
            .await
            .unwrap();
        let declarations: Vec<crate::models::schema::SchemaRelationship> =
            serde_json::from_value(serde_json::json!([{
                "name": "assigned_to",
                "targetType": "widget",
                "direction": "out",
                "cardinality": "many",
                "reverseName": "gadgets",
                "reverseCardinality": "many"
            }]))
            .unwrap();
        service
            .set_schema_relationships("gadget", &declarations)
            .await
            .unwrap();

        // Instances with NO edge between them.
        for (id, ty) in [
            ("c842fee0-798a-56ce-a2a1-9d9b4d226b8c", "gadget"),
            ("5c115e74-4f2a-5af0-9741-d3d785a753b8", "widget"),
        ] {
            store
                .create_node(
                    Node::new_with_id(
                        id.to_string(),
                        ty.to_string(),
                        id.to_string(),
                        serde_json::json!({}),
                    ),
                    None,
                    None,
                )
                .await
                .unwrap();
        }

        // Outbound side (already worked): empty group present.
        let out = crate::ops::rel_ops::get_node_relationships(
            &service,
            "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
        )
        .await
        .unwrap();
        let og = out
            .groups
            .iter()
            .find(|g| g.relationship_name == "assigned_to" && g.direction == "out")
            .expect("empty outbound declared group present");
        assert_eq!(og.count, 0);
        assert!(og.related.is_empty());

        // Inbound side (the fix): the empty group is now emitted too, so a type
        // reached only via a derived inbound relationship still surfaces it.
        let inb = crate::ops::rel_ops::get_node_relationships(
            &service,
            "5c115e74-4f2a-5af0-9741-d3d785a753b8",
        )
        .await
        .unwrap();
        let ig = inb
            .groups
            .iter()
            .find(|g| g.relationship_name == "assigned_to" && g.direction == "in")
            .expect("empty inbound declared group present");
        assert_eq!(ig.count, 0);
        assert!(ig.related.is_empty());
        assert_eq!(ig.source_type, "gadget");
    }

    #[tokio::test]
    async fn test_get_node_relationships_inbound_multiple_sources_not_duplicated() {
        // Regression: the inbound query keys only on relationship_type,
        // so two schemas declaring the SAME relationship name targeting the same
        // type must land in SEPARATE groups, each restricted to its own source
        // type — never doubled or cross-attributed.
        let (service, _temp) = create_test_service().await;
        let service = std::sync::Arc::new(service);
        let store = service.store();

        store
            .create_node(
                Node::new_with_id(
                    "widget".to_string(),
                    "schema".to_string(),
                    "Widget".to_string(),
                    serde_json::json!({ "fields": [], "relationships": [] }),
                ),
                None,
                None,
            )
            .await
            .unwrap();

        // Two source schemas, both declaring assigned_to -> widget.
        for (id, name, reverse) in [
            ("gadget", "Gadget", "gadgets"),
            ("sprocket", "Sprocket", "sprockets"),
        ] {
            store
                .create_node(
                    Node::new_with_id(
                        id.to_string(),
                        "schema".to_string(),
                        name.to_string(),
                        serde_json::json!({ "fields": [] }),
                    ),
                    None,
                    None,
                )
                .await
                .unwrap();
            let declarations: Vec<crate::models::schema::SchemaRelationship> =
                serde_json::from_value(serde_json::json!([{
                    "name": "assigned_to",
                    "targetType": "widget",
                    "direction": "out",
                    "cardinality": "many",
                    "reverseName": reverse,
                    "reverseCardinality": "many"
                }]))
                .unwrap();
            service
                .set_schema_relationships(id, &declarations)
                .await
                .unwrap();
        }

        for (id, ty) in [
            ("c842fee0-798a-56ce-a2a1-9d9b4d226b8c", "gadget"),
            ("s1", "sprocket"),
            ("5c115e74-4f2a-5af0-9741-d3d785a753b8", "widget"),
        ] {
            store
                .create_node(
                    Node::new_with_id(
                        id.to_string(),
                        ty.to_string(),
                        id.to_uppercase(),
                        serde_json::json!({}),
                    ),
                    None,
                    None,
                )
                .await
                .unwrap();
        }
        store
            .create_generic_relationship(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                "assigned_to",
                None,
                &serde_json::json!({}),
            )
            .await
            .unwrap();
        store
            .create_generic_relationship(
                "s1",
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                "assigned_to",
                None,
                &serde_json::json!({}),
            )
            .await
            .unwrap();

        let inb = crate::ops::rel_ops::get_node_relationships(
            &service,
            "5c115e74-4f2a-5af0-9741-d3d785a753b8",
        )
        .await
        .unwrap();
        // Any-target relationships core declares are listed on every node too;
        // this is about the two declarers of `assigned_to`.
        let inbound: Vec<_> = inb
            .groups
            .iter()
            .filter(|g| g.direction == "in" && g.relationship_name == "assigned_to")
            .collect();

        assert_eq!(
            inbound.len(),
            2,
            "one inbound group per declaring source type"
        );
        let gadget = inbound
            .iter()
            .find(|g| g.source_type == "gadget")
            .expect("gadget inbound group");
        assert_eq!(gadget.count, 1);
        assert_eq!(gadget.related[0].id, "c842fee0-798a-56ce-a2a1-9d9b4d226b8c");
        let sprocket = inbound
            .iter()
            .find(|g| g.source_type == "sprocket")
            .expect("sprocket inbound group");
        assert_eq!(sprocket.count, 1);
        assert_eq!(sprocket.related[0].id, "s1");
    }

    /// A chat's `pins` targets any node, so it is declared toward every type.
    /// Its reverse is listed on a node a chat pins, with that chat, and is
    /// not an empty group on every other node.
    #[tokio::test]
    async fn test_pinned_in_is_listed_only_on_a_node_a_chat_pins() {
        let (service, _temp) = create_test_service().await;
        let service = std::sync::Arc::new(service);
        let chat_id = service
            .create_node(Node::new(
                "ai-chat-native".to_string(),
                "Edit a play".to_string(),
                json!({ "agent": "nodespace" }),
            ))
            .await
            .unwrap();
        let pinned_id = service
            .create_node(Node::new(
                "text".to_string(),
                "Pinned".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let other_id = service
            .create_node(Node::new(
                "text".to_string(),
                "Not pinned".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        service
            .create_relationship(&chat_id, crate::models::AI_CHAT_PINS, &pinned_id, json!({}))
            .await
            .unwrap();

        let pinned_in = |groups: Vec<crate::ops::rel_ops::RelationshipGroup>| {
            groups
                .into_iter()
                .filter(|g| g.direction == "in" && g.source_type == "ai-chat-native")
                .collect::<Vec<_>>()
        };
        let on_pinned = pinned_in(
            crate::ops::rel_ops::get_node_relationships(&service, &pinned_id)
                .await
                .unwrap()
                .groups,
        );
        assert_eq!(on_pinned.len(), 1);
        assert_eq!(on_pinned[0].count, 1);
        assert_eq!(on_pinned[0].related[0].id, chat_id);

        let on_other = pinned_in(
            crate::ops::rel_ops::get_node_relationships(&service, &other_id)
                .await
                .unwrap()
                .groups,
        );
        assert!(on_other.is_empty());
    }

    /// The rule above is the chat's, not every any-target relationship's: a
    /// user schema's untyped relationship is still listed on a node with no
    /// edge yet, so the first one can be added from that side.
    #[tokio::test]
    async fn test_a_user_schemas_untyped_relationship_is_listed_when_empty() {
        let (service, _temp) = create_test_service().await;
        let service = std::sync::Arc::new(service);
        service
            .store()
            .create_node(
                Node::new_with_id(
                    "gadget".to_string(),
                    "schema".to_string(),
                    "Gadget".to_string(),
                    json!({ "fields": [] }),
                ),
                None,
                None,
            )
            .await
            .unwrap();
        let declarations: Vec<crate::models::schema::SchemaRelationship> =
            serde_json::from_value(json!([{
                "name": "about",
                "direction": "out",
                "cardinality": "many",
                "reverseName": "gadgets_about",
                "reverseCardinality": "many"
            }]))
            .unwrap();
        service
            .set_schema_relationships("gadget", &declarations)
            .await
            .unwrap();
        let note_id = service
            .create_node(Node::new(
                "text".to_string(),
                "A note".to_string(),
                json!({}),
            ))
            .await
            .unwrap();

        let groups = crate::ops::rel_ops::get_node_relationships(&service, &note_id)
            .await
            .unwrap()
            .groups;
        let about: Vec<_> = groups
            .iter()
            .filter(|g| g.direction == "in" && g.source_type == "gadget")
            .collect();
        assert_eq!(about.len(), 1);
        assert_eq!(about[0].count, 0);
    }

    #[tokio::test]
    async fn test_create_second_database_settings_is_noop() {
        let (service, _temp) = create_test_service().await;

        let before = service
            .query_nodes_by_type("database-settings", true)
            .await
            .unwrap()[0]
            .properties
            .clone();

        // A second database-settings create is idempotent: returns the existing
        // singleton id and does not create a duplicate.
        let duplicate = Node::new(
            "database-settings".to_string(),
            String::new(),
            json!({"_marker": true}),
        );
        let returned_id = service.create_node(duplicate).await.unwrap();
        assert_eq!(returned_id, DATABASE_SETTINGS_NODE_ID);

        let settings = service
            .query_nodes_by_type("database-settings", true)
            .await
            .unwrap();
        assert_eq!(
            settings.len(),
            1,
            "second database-settings create must be a no-op"
        );
        // The original singleton is untouched: the duplicate's properties are dropped.
        assert_eq!(settings[0].properties, before);
    }

    #[tokio::test]
    async fn test_reopening_database_does_not_reseed_database_settings() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        // First open seeds the singleton + owner edge.
        {
            let mut store = Arc::new(SqliteStore::new(db_path.clone()).await.unwrap());
            let service = NodeService::new(&mut store).await.unwrap();
            assert_eq!(
                service
                    .query_nodes_by_type("database-settings", true)
                    .await
                    .unwrap()
                    .len(),
                1
            );
        }

        // Re-opening the same database must be idempotent — still exactly one.
        let mut store = Arc::new(SqliteStore::new(db_path).await.unwrap());
        let service = NodeService::new(&mut store).await.unwrap();
        assert_eq!(
            service
                .query_nodes_by_type("database-settings", true)
                .await
                .unwrap()
                .len(),
            1,
            "re-opening an existing database must not seed a second DatabaseSettingsNode"
        );

        let people = service.query_nodes_by_type("person", true).await.unwrap();
        let edges = service
            .get_related_nodes(&people[0].id, "has_role", "out")
            .await
            .unwrap();
        assert_eq!(
            edges.len(),
            1,
            "owner edge must not be duplicated on reopen"
        );
    }

    /// The fixed ids of the seeds these tests reconcile.
    const TEST_SEED_ID: &str = "6d0f3a51-9b27-4c84-a1e6-2f5b8c7d9e10";
    const OTHER_TEST_SEED_ID: &str = "6d0f3a51-9b27-4c84-a1e6-2f5b8c7d9e11";

    fn seed_template(
        title: &str,
        markdown: &str,
        tier: crate::markdown::SeedTier,
    ) -> crate::markdown::NodeTemplate {
        crate::markdown::NodeTemplate {
            id: TEST_SEED_ID.to_string(),
            title: title.to_string(),
            root_node_type: "agent-guidance".to_string(),
            root_properties: json!({}),
            child_node_type: Some("text".to_string()),
            tier,
            markdown_content: markdown.to_string(),
        }
    }

    #[tokio::test]
    async fn reseed_replaces_system_tier_node_on_content_change() {
        use crate::markdown::{prepare_nodes_from_template, SeedTier};

        let (service, _temp) = create_test_service().await;

        let v1 = seed_template("Core Identity", "You are v1.", SeedTier::System);
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&v1).unwrap()])
            .await
            .unwrap();

        let nodes = service
            .query_nodes_by_type("agent-guidance", true)
            .await
            .unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].content, "Core Identity");

        // Re-seed with changed content under the same id.
        let v2 = seed_template("Core Identity", "You are v2, rewritten.", SeedTier::System);
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&v2).unwrap()])
            .await
            .unwrap();

        let nodes = service
            .query_nodes_by_type("agent-guidance", true)
            .await
            .unwrap();
        assert_eq!(
            nodes.len(),
            1,
            "replace must not leave the stale node behind"
        );
        assert_eq!(nodes[0].id, TEST_SEED_ID, "the seed keeps its fixed id");
        let children = service.get_children(&nodes[0].id).await.unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].content, "You are v2, rewritten.");
    }

    /// The root and its children of a seed that is not yet in the database
    /// commit together: a children insert that fails leaves no root behind,
    /// so the next open seeds it whole instead of finding a childless root
    /// that already carries the template's guidance version.
    #[tokio::test]
    async fn seeding_an_absent_template_leaves_no_root_when_its_children_fail() {
        use crate::markdown::{prepare_nodes_from_template, SeedTier};

        let (service, _temp) = create_test_service().await;
        let template = seed_template("Core Identity", "You are v1.", SeedTier::System);
        let mut group = prepare_nodes_from_template(&template).unwrap();
        group[1].node_type = "not-a-real-type".to_string();

        let result = service.seed_nodes_from_templates(vec![group]).await;

        assert!(
            result.is_err(),
            "a child that cannot be created fails the seed"
        );
        assert!(
            service.get_node(TEST_SEED_ID).await.unwrap().is_none(),
            "the root must roll back with its children"
        );

        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&template).unwrap()])
            .await
            .unwrap();
        assert_eq!(service.get_children(TEST_SEED_ID).await.unwrap().len(), 1);
    }

    /// Seeding an unchanged template over a database that already holds it
    /// writes nothing: no second root, and the same child nodes as before.
    #[tokio::test]
    async fn reseeding_an_unchanged_template_creates_no_nodes() {
        use crate::markdown::{prepare_nodes_from_template, SeedTier};

        let (service, _temp) = create_test_service().await;
        let template = seed_template("Core Identity", "You are v1.", SeedTier::System);
        let seed = || async {
            service
                .seed_nodes_from_templates(vec![prepare_nodes_from_template(&template).unwrap()])
                .await
                .unwrap();
        };

        seed().await;
        let child_ids =
            |children: Vec<Node>| children.into_iter().map(|c| c.id).collect::<Vec<_>>();
        let before = child_ids(service.get_children(TEST_SEED_ID).await.unwrap());

        seed().await;

        assert_eq!(
            service
                .query_nodes_by_type("agent-guidance", true)
                .await
                .unwrap()
                .len(),
            1,
            "an unchanged template must not create a second root"
        );
        assert_eq!(
            child_ids(service.get_children(TEST_SEED_ID).await.unwrap()),
            before,
            "an unchanged body must keep its child nodes"
        );
    }

    /// Identity is the id, not the title: a template retitled between two
    /// releases reconciles onto the node it seeded before, and one whose title
    /// matches an existing seed but whose id differs is a different node.
    #[tokio::test]
    async fn reseed_matches_a_seed_by_id_not_by_title() {
        use crate::markdown::{prepare_nodes_from_template, NodeTemplate, SeedTier};

        let (service, _temp) = create_test_service().await;
        let seed = |template: &NodeTemplate| {
            let group = prepare_nodes_from_template(template).unwrap();
            async {
                service
                    .seed_nodes_from_templates(vec![group])
                    .await
                    .unwrap()
            }
        };

        seed(&seed_template(
            "Core Identity",
            "You are v1.",
            SeedTier::System,
        ))
        .await;

        // The same title under another id is another seed.
        let other = NodeTemplate {
            id: OTHER_TEST_SEED_ID.to_string(),
            ..seed_template("Core Identity", "A different seed.", SeedTier::System)
        };
        seed(&other).await;
        assert_eq!(
            service
                .query_nodes_by_type("agent-guidance", true)
                .await
                .unwrap()
                .len(),
            2,
            "a seed with its own id is its own node, whatever its title"
        );
        let first = service.get_children(TEST_SEED_ID).await.unwrap();
        assert_eq!(
            first[0].content, "You are v1.",
            "the first seed is untouched"
        );

        // The same id under a changed body replaces that node's body in place.
        seed(&seed_template(
            "Core Identity",
            "You are v2.",
            SeedTier::System,
        ))
        .await;
        let first = service.get_children(TEST_SEED_ID).await.unwrap();
        assert_eq!(first[0].content, "You are v2.");
        let second = service.get_children(OTHER_TEST_SEED_ID).await.unwrap();
        assert_eq!(second[0].content, "A different seed.");
    }

    /// The root's name belongs to the config aspect, so a seed retitled in its
    /// table renames its node in place: same id, same body, and `_seed.key`
    /// follows as the new reset handle. A name the user changed is theirs.
    #[tokio::test]
    async fn reseed_renames_a_retitled_seed_in_place_unless_the_user_renamed_it() {
        use crate::markdown::{prepare_nodes_from_template, SeedTier};

        let (service, _temp) = create_test_service().await;
        let seed = |title: &'static str| {
            let template = seed_template(title, "You are v1.", SeedTier::System);
            let group = prepare_nodes_from_template(&template).unwrap();
            async {
                service
                    .seed_nodes_from_templates(vec![group])
                    .await
                    .unwrap()
            }
        };

        seed("Core Identity").await;
        let body_before = service.get_children(TEST_SEED_ID).await.unwrap()[0]
            .id
            .clone();

        seed("Agent Identity").await;
        let renamed = service.get_node(TEST_SEED_ID).await.unwrap().unwrap();
        assert_eq!(renamed.content, "Agent Identity");
        assert_eq!(renamed.properties["_seed"]["key"], "Agent Identity");
        assert_eq!(
            service.get_children(TEST_SEED_ID).await.unwrap()[0].id,
            body_before,
            "a retitle is a config change and must not touch the body"
        );
        assert_eq!(
            service
                .query_nodes_by_type("agent-guidance", true)
                .await
                .unwrap()
                .len(),
            1
        );

        // The user renames it: the name is now theirs, and a later retitle
        // in the table leaves it alone.
        service
            .update_node(
                TEST_SEED_ID,
                renamed.version,
                NodeUpdate::new().with_content("My Identity".to_string()),
            )
            .await
            .unwrap();
        seed("Assistant Identity").await;
        let kept = service.get_node(TEST_SEED_ID).await.unwrap().unwrap();
        assert_eq!(kept.content, "My Identity");
    }

    /// A deleted seed is absent, so the next seeding pass creates it again
    /// under the same id (ADR-072's "absent → create" row).
    #[tokio::test]
    async fn reseed_recreates_a_deleted_seed_under_its_id() {
        use crate::markdown::{prepare_nodes_from_template, SeedTier};

        let (service, _temp) = create_test_service().await;
        let template = seed_template("Core Identity", "You are v1.", SeedTier::System);
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&template).unwrap()])
            .await
            .unwrap();

        let seeded = service.get_node(TEST_SEED_ID).await.unwrap().unwrap();
        service
            .delete_node(TEST_SEED_ID, seeded.version)
            .await
            .unwrap();
        assert!(service.get_node(TEST_SEED_ID).await.unwrap().is_none());

        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&template).unwrap()])
            .await
            .unwrap();

        let recreated = service
            .get_node(TEST_SEED_ID)
            .await
            .unwrap()
            .expect("a deleted seed is recreated under its fixed id");
        assert!(crate::governance::participates(&recreated));
        let children = service.get_children(TEST_SEED_ID).await.unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].content, "You are v1.");
    }

    /// Archiving is how a user turns a seeded node off (ADR-087 §6). The
    /// next seeding pass finds the archived seed, leaves it archived, and
    /// creates no second one: neither when the shipped template is unchanged
    /// nor when it has new content to reconcile.
    #[tokio::test]
    async fn reseed_leaves_an_archived_seed_archived() {
        use crate::markdown::{prepare_nodes_from_template, SeedTier};

        let (service, _temp) = create_test_service().await;

        let v1 = seed_template("Core Identity", "You are v1.", SeedTier::System);
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&v1).unwrap()])
            .await
            .unwrap();
        let seeded = service
            .query_nodes_by_type("agent-guidance", false)
            .await
            .unwrap();
        assert_eq!(seeded.len(), 1);
        service
            .update_node(
                &seeded[0].id,
                seeded[0].version,
                NodeUpdate::new().with_lifecycle_status(crate::governance::ARCHIVED.to_string()),
            )
            .await
            .unwrap();

        let v2 = seed_template("Core Identity", "You are v2, rewritten.", SeedTier::System);
        for template in [&v1, &v2] {
            service
                .seed_nodes_from_templates(vec![prepare_nodes_from_template(template).unwrap()])
                .await
                .expect("seeding over an archived seed succeeds");

            assert!(
                service
                    .query_nodes_by_type("agent-guidance", false)
                    .await
                    .unwrap()
                    .is_empty(),
                "the archived seed stays off"
            );
            let all = service
                .query_nodes_by_type("agent-guidance", true)
                .await
                .unwrap();
            assert_eq!(all.len(), 1, "no second seed is created");
            assert!(!crate::governance::participates(&all[0]));
        }
    }

    /// Regression: a guidance replace must stamp `_seed.guidance_version` to
    /// the new value, or reconciliation replays the same replace forever —
    /// every subsequent pass sees a stale stored hash, concludes guidance is
    /// still out of date, and re-deletes/recreates children it just created.
    #[tokio::test]
    async fn reseed_does_not_replay_a_guidance_replace_on_the_next_pass() {
        use crate::markdown::{prepare_nodes_from_template, SeedTier};

        let (service, _temp) = create_test_service().await;

        let v1 = seed_template("Core Identity", "You are v1.", SeedTier::System);
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&v1).unwrap()])
            .await
            .unwrap();

        let v2 = seed_template("Core Identity", "You are v2, rewritten.", SeedTier::System);
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&v2).unwrap()])
            .await
            .unwrap();

        let nodes_after_replace = service
            .query_nodes_by_type("agent-guidance", true)
            .await
            .unwrap();
        let children_after_replace = service
            .get_children(&nodes_after_replace[0].id)
            .await
            .unwrap();
        let child_id_after_replace = children_after_replace[0].id.clone();

        // Re-seed a THIRD time with the exact same (v2) template. If
        // `guidance_version` wasn't stamped after the replace, this pass
        // would see a hash mismatch again and delete+recreate the child that
        // was just created — a new id, even though content is unchanged.
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&v2).unwrap()])
            .await
            .unwrap();

        let nodes_after_noop = service
            .query_nodes_by_type("agent-guidance", true)
            .await
            .unwrap();
        assert_eq!(nodes_after_noop.len(), 1);
        let children_after_noop = service.get_children(&nodes_after_noop[0].id).await.unwrap();
        assert_eq!(
            children_after_noop[0].id, child_id_after_replace,
            "an already-current guidance replace must not be redone on the next pass \
             (guidance_version must have been stamped after the replace)"
        );
    }

    /// Regression: a config-only replace must not disturb `_seed.guidance_version`
    /// or `_seed.guidance_modified` for an aspect it never touched — doing so
    /// would desync the stored guidance hash from the children's actual
    /// content, corrupting the current/modified bookkeeping on every
    /// subsequent pass even though no content is lost.
    #[tokio::test]
    async fn reseed_config_replace_does_not_disturb_guidance_bookkeeping() {
        use crate::markdown::{prepare_nodes_from_template, NodeTemplate, SeedTier};

        let (service, _temp) = create_test_service().await;

        let skill_tmpl = |description: &str, guidance: &str| NodeTemplate {
            id: TEST_SEED_ID.to_string(),
            title: "Research & Search".to_string(),
            root_node_type: "skill".to_string(),
            root_properties: json!({
                "use_for": description,
                "tool_whitelist": ["search_semantic"],
            }),
            child_node_type: Some("text".to_string()),
            tier: SeedTier::System,
            markdown_content: guidance.to_string(),
        };

        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&skill_tmpl(
                "Search v1",
                "Guidance v1.",
            ))
            .unwrap()])
            .await
            .unwrap();

        let nodes = service.query_nodes_by_type("skill", true).await.unwrap();
        let root = &nodes[0];
        let children = service.get_children(&root.id).await.unwrap();

        // User edits only guidance -- guards it against future replace.
        service
            .update_node(
                &children[0].id,
                children[0].version,
                NodeUpdate::new().with_content("User's own guidance.".to_string()),
            )
            .await
            .unwrap();
        let guidance_version_after_edit = service
            .get_node(&root.id)
            .await
            .unwrap()
            .unwrap()
            .properties["_seed"]["guidance_version"]
            .as_str()
            .unwrap()
            .to_string();

        // Re-seed with BOTH config and guidance changed. Config replaces
        // (unmodified); guidance is guarded (modified) and must be skipped.
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&skill_tmpl(
                "Search v2",
                "Guidance v2.",
            ))
            .unwrap()])
            .await
            .unwrap();

        let root_after = service.get_node(&root.id).await.unwrap().unwrap();
        assert_eq!(
            SkillFields::from_node(&root_after).unwrap().use_for,
            "Search v2",
            "sanity: config must have actually replaced"
        );
        assert_eq!(
            root_after.properties["_seed"]["guidance_version"]
                .as_str()
                .unwrap(),
            guidance_version_after_edit,
            "a config-only replace must not advance guidance_version for guidance \
             that was guarded, not actually replaced"
        );
        assert_eq!(
            root_after.properties["_seed"]["guidance_modified"], true,
            "a config-only replace must not clear guidance_modified"
        );
    }

    #[tokio::test]
    async fn reseed_updates_unmodified_starter_tier_node() {
        use crate::markdown::{prepare_nodes_from_template, SeedTier};

        let (service, _temp) = create_test_service().await;

        let v1 = seed_template("Welcome Note", "Starter v1.", SeedTier::Starter);
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&v1).unwrap()])
            .await
            .unwrap();

        let v2 = seed_template("Welcome Note", "Starter v2.", SeedTier::Starter);
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&v2).unwrap()])
            .await
            .unwrap();

        let nodes = service
            .query_nodes_by_type("agent-guidance", true)
            .await
            .unwrap();
        assert_eq!(nodes.len(), 1);
        let children = service.get_children(&nodes[0].id).await.unwrap();
        assert_eq!(
            children[0].content, "Starter v2.",
            "unedited starter-tier node must be updated on reseed"
        );
    }

    #[tokio::test]
    async fn reseed_skips_user_modified_starter_tier_node() {
        use crate::markdown::{prepare_nodes_from_template, SeedTier};

        let (service, _temp) = create_test_service().await;

        let v1 = seed_template("Welcome Note", "Starter v1.", SeedTier::Starter);
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&v1).unwrap()])
            .await
            .unwrap();

        let nodes = service
            .query_nodes_by_type("agent-guidance", true)
            .await
            .unwrap();
        let root = &nodes[0];

        // Simulate the user editing the seeded node through the normal update path.
        service
            .update_node(
                &root.id,
                root.version,
                NodeUpdate::new().with_content("User's own title".to_string()),
            )
            .await
            .unwrap();

        // Re-seed with changed content under the same seed_key.
        let v2 = seed_template("Welcome Note", "Starter v2.", SeedTier::Starter);
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&v2).unwrap()])
            .await
            .unwrap();

        let nodes = service
            .query_nodes_by_type("agent-guidance", true)
            .await
            .unwrap();
        assert_eq!(
            nodes.len(),
            1,
            "user-modified starter node must survive reseed, not be duplicated"
        );
        assert_eq!(
            nodes[0].content, "User's own title",
            "user-modified starter node must not be overwritten by reseed"
        );
    }

    #[tokio::test]
    async fn reseed_is_noop_when_hash_unchanged() {
        use crate::markdown::{prepare_nodes_from_template, SeedTier};

        let (service, _temp) = create_test_service().await;

        let tmpl = seed_template("Core Identity", "Stable content.", SeedTier::System);
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&tmpl).unwrap()])
            .await
            .unwrap();

        let nodes = service
            .query_nodes_by_type("agent-guidance", true)
            .await
            .unwrap();
        let version_before = nodes[0].version;

        // Re-seed with the exact same template (same content hash) — must be a no-op,
        // not a delete+recreate, so the node's identity/version is untouched.
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&tmpl).unwrap()])
            .await
            .unwrap();

        let nodes = service
            .query_nodes_by_type("agent-guidance", true)
            .await
            .unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(
            nodes[0].version, version_before,
            "unchanged seed content must not touch the existing node"
        );
    }

    /// `prompt` (the type every other reseed test uses) is a core schema with
    /// zero fields, so its properties never round-trip through
    /// `normalize_flat_properties_to_namespace`'s flat-property-hoisting branch
    /// with anything worth namespacing. `skill` has real required fields
    /// (`use_for`, `tool_whitelist`) and hits that hoisting path on every
    /// create. This proves `_seed` still survives — landing at
    /// `properties._seed`, not buried under `properties.skill._seed` — for a
    /// type that actually exercises the mechanism the whole fix depends on.
    #[tokio::test]
    async fn reseed_replaces_skill_tier_node_with_real_schema_fields() {
        use crate::markdown::{prepare_nodes_from_template, NodeTemplate, SeedTier};

        let (service, _temp) = create_test_service().await;

        let skill_tmpl = |description: &str| NodeTemplate {
            id: TEST_SEED_ID.to_string(),
            title: "Research & Search".to_string(),
            root_node_type: "skill".to_string(),
            root_properties: json!({
                "use_for": description,
                "tool_whitelist": ["search_semantic"],
            }),
            child_node_type: Some("text".to_string()),
            tier: SeedTier::System,
            markdown_content: "Guidance v1.".to_string(),
        };

        service
            .seed_nodes_from_templates(vec![
                prepare_nodes_from_template(&skill_tmpl("Search v1")).unwrap()
            ])
            .await
            .unwrap();

        let nodes = service.query_nodes_by_type("skill", true).await.unwrap();
        assert_eq!(nodes.len(), 1);
        // Real schema fields land namespaced under properties.skill.* — confirms
        // this node actually went through the hoisting path this test targets.
        assert_eq!(
            nodes[0].properties["skill"]["use_for"], "Search v1",
            "schema field must be namespaced under properties.skill"
        );
        // _seed must NOT be nested under properties.skill — it must survive at
        // the top level, or the by-key lookup on reseed would never find it.
        assert!(
            nodes[0].properties.get("_seed").is_some(),
            "_seed must land at the top level even when the node_type has real schema fields"
        );

        // Re-seed with changed description under the same seed_key — must replace,
        // not duplicate, exactly like the empty-schema `agent-guidance` case.
        service
            .seed_nodes_from_templates(vec![
                prepare_nodes_from_template(&skill_tmpl("Search v2")).unwrap()
            ])
            .await
            .unwrap();

        let nodes = service.query_nodes_by_type("skill", true).await.unwrap();
        assert_eq!(
            nodes.len(),
            1,
            "replace must not leave the stale skill node behind"
        );
        assert_eq!(
            SkillFields::from_node(&nodes[0]).unwrap().use_for,
            "Search v2"
        );
    }

    /// A user editing only a seeded skill's guidance children must not block
    /// an unrelated config-only template change from applying, and vice
    /// versa — config and guidance are independent aspects (ADR-072), not one
    /// coupled `user_modified` flag.
    #[tokio::test]
    async fn reseed_skips_modified_guidance_but_replaces_unmodified_config() {
        use crate::markdown::{prepare_nodes_from_template, NodeTemplate, SeedTier};

        let (service, _temp) = create_test_service().await;

        let skill_tmpl = |description: &str, guidance: &str| NodeTemplate {
            id: TEST_SEED_ID.to_string(),
            title: "Research & Search".to_string(),
            root_node_type: "skill".to_string(),
            root_properties: json!({
                "use_for": description,
                "tool_whitelist": ["search_semantic"],
            }),
            child_node_type: Some("text".to_string()),
            tier: SeedTier::System,
            markdown_content: guidance.to_string(),
        };

        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&skill_tmpl(
                "Search v1",
                "Guidance v1.",
            ))
            .unwrap()])
            .await
            .unwrap();

        let nodes = service.query_nodes_by_type("skill", true).await.unwrap();
        let root = &nodes[0];
        let children = service.get_children(&root.id).await.unwrap();

        // User edits only the guidance child.
        service
            .update_node(
                &children[0].id,
                children[0].version,
                NodeUpdate::new().with_content("User's own guidance.".to_string()),
            )
            .await
            .unwrap();

        let root_after_edit = service.get_node(&root.id).await.unwrap().unwrap();
        assert_eq!(
            root_after_edit.properties["_seed"]["guidance_modified"], true,
            "editing a guidance child must stamp guidance_modified on the root"
        );
        assert!(
            !root_after_edit.properties["_seed"]
                .get("config_modified")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            "editing guidance must not stamp config_modified"
        );

        // Re-seed with BOTH config and guidance changed under the same seed_key.
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&skill_tmpl(
                "Search v2",
                "Guidance v2.",
            ))
            .unwrap()])
            .await
            .unwrap();

        let nodes = service.query_nodes_by_type("skill", true).await.unwrap();
        assert_eq!(nodes.len(), 1, "reconciliation must not duplicate the node");
        assert_eq!(
            SkillFields::from_node(&nodes[0]).unwrap().use_for,
            "Search v2",
            "unmodified config must still replace even though guidance is protected"
        );
        let children = service.get_children(&nodes[0].id).await.unwrap();
        assert_eq!(
            children[0].content, "User's own guidance.",
            "user-modified guidance must survive reseed despite the template changing"
        );
    }

    /// Symmetric case: editing only the root's config must not block an
    /// unrelated guidance-only template change from applying.
    #[tokio::test]
    async fn reseed_skips_modified_config_but_replaces_unmodified_guidance() {
        use crate::markdown::{prepare_nodes_from_template, NodeTemplate, SeedTier};

        let (service, _temp) = create_test_service().await;

        let skill_tmpl = |description: &str, guidance: &str| NodeTemplate {
            id: TEST_SEED_ID.to_string(),
            title: "Research & Search".to_string(),
            root_node_type: "skill".to_string(),
            root_properties: json!({
                "use_for": description,
                "tool_whitelist": ["search_semantic"],
            }),
            child_node_type: Some("text".to_string()),
            tier: SeedTier::System,
            markdown_content: guidance.to_string(),
        };

        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&skill_tmpl(
                "Search v1",
                "Guidance v1.",
            ))
            .unwrap()])
            .await
            .unwrap();

        let nodes = service.query_nodes_by_type("skill", true).await.unwrap();
        let root = &nodes[0];

        // User edits only the root's own properties (config).
        service
            .update_node(
                &root.id,
                root.version,
                NodeUpdate::new().with_properties(json!({"use_for": "User's own description"})),
            )
            .await
            .unwrap();

        let root_after_edit = service.get_node(&root.id).await.unwrap().unwrap();
        assert_eq!(
            root_after_edit.properties["_seed"]["config_modified"], true,
            "editing the root's properties must stamp config_modified"
        );
        assert!(
            !root_after_edit.properties["_seed"]
                .get("guidance_modified")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            "editing config must not stamp guidance_modified"
        );

        // Re-seed with BOTH config and guidance changed under the same seed_key.
        service
            .seed_nodes_from_templates(vec![prepare_nodes_from_template(&skill_tmpl(
                "Search v2",
                "Guidance v2.",
            ))
            .unwrap()])
            .await
            .unwrap();

        let nodes = service.query_nodes_by_type("skill", true).await.unwrap();
        assert_eq!(nodes.len(), 1, "reconciliation must not duplicate the node");
        assert_eq!(
            SkillFields::from_node(&nodes[0]).unwrap().use_for,
            "User's own description",
            "user-modified config must survive reseed despite the template changing"
        );
        let children = service.get_children(&nodes[0].id).await.unwrap();
        assert_eq!(
            children[0].content, "Guidance v2.",
            "unmodified guidance must still replace even though config is protected"
        );
    }

    /// `reset_seed_node` is the one path allowed to override a user-modified
    /// aspect — unlike `seed_nodes_from_templates`, it must discard the
    /// user's guidance edit even though `guidance_modified` is set, and clear
    /// the flag afterward so a plain reseed doesn't immediately re-protect it.
    #[tokio::test]
    async fn reset_seed_node_discards_modified_guidance_ignoring_flag() {
        use crate::markdown::{prepare_nodes_from_template, NodeTemplate, SeedTier};

        let (service, _temp) = create_test_service().await;

        let skill_tmpl = NodeTemplate {
            id: TEST_SEED_ID.to_string(),
            title: "Research & Search".to_string(),
            root_node_type: "skill".to_string(),
            root_properties: json!({"use_for": "Search v1"}),
            child_node_type: Some("text".to_string()),
            tier: SeedTier::System,
            markdown_content: "Guidance v1.".to_string(),
        };
        let prepared = prepare_nodes_from_template(&skill_tmpl).unwrap();

        service
            .seed_nodes_from_templates(vec![prepared.clone()])
            .await
            .unwrap();

        let nodes = service.query_nodes_by_type("skill", true).await.unwrap();
        let root = &nodes[0];
        let children = service.get_children(&root.id).await.unwrap();

        service
            .update_node(
                &children[0].id,
                children[0].version,
                NodeUpdate::new().with_content("User's own guidance.".to_string()),
            )
            .await
            .unwrap();

        let (config_reset, guidance_reset) = service
            .reset_seed_node(&prepared, false, true)
            .await
            .unwrap();
        assert!(!config_reset, "config reset was not requested");
        assert!(
            guidance_reset,
            "guidance reset was requested and node exists"
        );

        let nodes = service.query_nodes_by_type("skill", true).await.unwrap();
        assert_eq!(nodes.len(), 1, "reset must not duplicate the node");
        let children = service.get_children(&nodes[0].id).await.unwrap();
        assert_eq!(
            children[0].content, "Guidance v1.",
            "reset must discard the user's edit and restore the template's guidance"
        );
        assert!(
            !nodes[0].properties["_seed"]
                .get("guidance_modified")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            "reset must clear guidance_modified so a later reseed can replace again"
        );
    }

    /// Symmetric case for config, and confirms `--all`-style dual reset works
    /// in one call.
    #[tokio::test]
    async fn reset_seed_node_discards_modified_config_and_guidance_together() {
        use crate::markdown::{prepare_nodes_from_template, NodeTemplate, SeedTier};

        let (service, _temp) = create_test_service().await;

        let skill_tmpl = NodeTemplate {
            id: TEST_SEED_ID.to_string(),
            title: "Research & Search".to_string(),
            root_node_type: "skill".to_string(),
            root_properties: json!({"use_for": "Search v1"}),
            child_node_type: Some("text".to_string()),
            tier: SeedTier::System,
            markdown_content: "Guidance v1.".to_string(),
        };
        let prepared = prepare_nodes_from_template(&skill_tmpl).unwrap();

        service
            .seed_nodes_from_templates(vec![prepared.clone()])
            .await
            .unwrap();

        let nodes = service.query_nodes_by_type("skill", true).await.unwrap();
        let root = &nodes[0];
        let children = service.get_children(&root.id).await.unwrap();

        service
            .update_node(
                &root.id,
                root.version,
                NodeUpdate::new().with_properties(json!({"use_for": "User's own"})),
            )
            .await
            .unwrap();
        service
            .update_node(
                &children[0].id,
                children[0].version,
                NodeUpdate::new().with_content("User's own guidance.".to_string()),
            )
            .await
            .unwrap();

        let (config_reset, guidance_reset) = service
            .reset_seed_node(&prepared, true, true)
            .await
            .unwrap();
        assert!(config_reset);
        assert!(guidance_reset);

        let nodes = service.query_nodes_by_type("skill", true).await.unwrap();
        assert_eq!(
            SkillFields::from_node(&nodes[0]).unwrap().use_for,
            "Search v1",
            "--all reset must restore config to the template"
        );
        let children = service.get_children(&nodes[0].id).await.unwrap();
        assert_eq!(
            children[0].content, "Guidance v1.",
            "--all reset must restore guidance to the template"
        );
    }

    /// Tool seed templates carry a nested `parameter_schema` object as a plain
    /// flat property (see `skill_pipeline.rs::seed_tool_nodes`). That object must
    /// be namespaced under `"tool"`, the bucket of the schema that declares it,
    /// alongside the scalar fields rather than hoisted out beside it, where the
    /// read-path flattener would never find it. The subtype's own `handler`
    /// goes to the subtype's bucket. This also proves `_seed`, stamped on the
    /// same properties, still lands at the top level and does not collide with
    /// either namespace.
    #[tokio::test]
    async fn reseed_replaces_tool_tier_node_with_object_valued_property() {
        use crate::markdown::{prepare_nodes_from_template, NodeTemplate, SeedTier};

        let (service, _temp) = create_test_service().await;

        let tool_tmpl = |description: &str| NodeTemplate {
            id: TEST_SEED_ID.to_string(),
            title: "search_nodes".to_string(),
            root_node_type: "tool-native".to_string(),
            root_properties: json!({
                "handler": "search_nodes",
                "description": description,
                "parameter_schema": {"type": "object"},
                "enabled": true,
            }),
            child_node_type: None,
            tier: SeedTier::System,
            markdown_content: String::new(),
        };

        service
            .seed_nodes_from_templates(vec![
                prepare_nodes_from_template(&tool_tmpl("Search v1")).unwrap()
            ])
            .await
            .unwrap();

        let nodes = service.query_nodes_by_type("tool", true).await.unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].node_type, "tool-native");
        assert_eq!(nodes[0].properties["tool"]["description"], "Search v1");
        assert_eq!(
            nodes[0].properties["tool-native"],
            json!({ "handler": "search_nodes" }),
            "the subtype's bucket holds its own field and nothing inherited"
        );
        assert!(nodes[0].properties["tool"].get("handler").is_none());
        assert_eq!(
            nodes[0].properties["tool"]["parameter_schema"],
            json!({"type": "object"}),
            "the object-valued field must land inside the type namespace, not beside it"
        );
        assert!(
            nodes[0].properties.get("parameter_schema").is_none(),
            "the object-valued field must not be hoisted out as a sibling namespace"
        );
        assert!(
            nodes[0].properties.get("_seed").is_some(),
            "_seed must stay at the top level, not be swallowed by the type namespace"
        );

        service
            .seed_nodes_from_templates(vec![
                prepare_nodes_from_template(&tool_tmpl("Search v2")).unwrap()
            ])
            .await
            .unwrap();

        let nodes = service.query_nodes_by_type("tool", true).await.unwrap();
        assert_eq!(
            nodes.len(),
            1,
            "replace must not leave the stale tool node behind"
        );
        assert_eq!(nodes[0].properties["tool"]["description"], "Search v2");
    }

    /// A single `seed_nodes_from_templates` call, as the daemon issues it, mixes
    /// `agent-guidance` + `skill` + `tool` template groups together. Each is
    /// matched by its own id, so changing one type's content doesn't touch,
    /// skip, or duplicate a sibling type's unrelated node sharing the same
    /// batch.
    #[tokio::test]
    async fn reseed_handles_mixed_node_types_in_one_batch_independently() {
        use crate::markdown::{prepare_nodes_from_template, NodeTemplate, SeedTier};

        let (service, _temp) = create_test_service().await;

        let prompt_tmpl = seed_template("Core Identity", "Prompt v1.", SeedTier::System);
        let skill_tmpl = NodeTemplate {
            id: OTHER_TEST_SEED_ID.to_string(),
            title: "Research & Search".to_string(),
            root_node_type: "skill".to_string(),
            root_properties: json!({
                "use_for": "Skill v1",
                "tool_whitelist": ["search_semantic"],
            }),
            child_node_type: Some("text".to_string()),
            tier: SeedTier::System,
            markdown_content: "Guidance v1.".to_string(),
        };

        service
            .seed_nodes_from_templates(vec![
                prepare_nodes_from_template(&prompt_tmpl).unwrap(),
                prepare_nodes_from_template(&skill_tmpl).unwrap(),
            ])
            .await
            .unwrap();

        assert_eq!(
            service
                .query_nodes_by_type("agent-guidance", true)
                .await
                .unwrap()
                .len(),
            1, // only the Core Identity root — the skill's child is now "text"
            "expected only the Core Identity root"
        );
        assert_eq!(
            service
                .query_nodes_by_type("skill", true)
                .await
                .unwrap()
                .len(),
            1
        );

        // Only the prompt template changes this round.
        let prompt_v2 = seed_template("Core Identity", "Prompt v2.", SeedTier::System);
        service
            .seed_nodes_from_templates(vec![
                prepare_nodes_from_template(&prompt_v2).unwrap(),
                prepare_nodes_from_template(&skill_tmpl).unwrap(),
            ])
            .await
            .unwrap();

        let skills = service.query_nodes_by_type("skill", true).await.unwrap();
        assert_eq!(
            skills.len(),
            1,
            "unchanged skill template must not be duplicated by the prompt's replace"
        );
        assert_eq!(
            SkillFields::from_node(&skills[0]).unwrap().use_for,
            "Skill v1",
            "unchanged skill content must be untouched"
        );
    }

    /// A status-only typed update leaves `title` alone: without a
    /// `title_template`, content is the only thing a task's title depends on.
    #[tokio::test]
    async fn update_task_node_status_only_does_not_change_title() {
        use crate::models::{TaskNodeUpdate, TaskStatus};
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (service, _temp) = create_test_service().await;

        let id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: "Stable task content".to_string(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        let created = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(created.title.as_deref(), Some("Stable task content"));

        let update = TaskNodeUpdate {
            status: Some(TaskStatus::Done),
            ..Default::default()
        };
        let task = service
            .update_task_node(&id, created.version, update)
            .await
            .expect("update_task_node should succeed");
        assert_eq!(TaskProps::of(&task).status(), Some("done"));

        let refetched = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(
            refetched.title.as_deref(),
            Some("Stable task content"),
            "a status-only update must not touch title"
        );
    }

    /// ADR-076: `update_task_node` must reject a status string not present in
    /// `task.status`'s `core_values` + `user_values`. `TaskStatus` parses any
    /// string (`User(String)`), so the schema check in the shared update
    /// pipeline is what rejects an undeclared one.
    #[tokio::test]
    async fn update_task_node_rejects_status_not_in_schema_vocabulary() {
        use crate::models::{TaskNodeUpdate, TaskStatus};
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (service, _temp) = create_test_service().await;

        let id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: "Task".to_string(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let created = service.get_node(&id).await.unwrap().unwrap();

        let update = TaskNodeUpdate {
            status: Some(TaskStatus::User("backlog".to_string())),
            ..Default::default()
        };
        let err = service
            .update_task_node(&id, created.version, update)
            .await
            .expect_err("a status not declared in task.status's vocabulary must be rejected");

        assert!(
            err.to_string().contains("backlog"),
            "error should name the rejected value: {err}"
        );

        // The node must be untouched by the rejected write.
        let unchanged = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(unchanged.version, created.version);
    }

    /// The positive-path counterpart: once `add_field_values` extends
    /// `task.status`'s `user_values`, `update_task_node` must accept that
    /// value — the whole point of ADR-076's extension mechanism.
    #[tokio::test]
    async fn update_task_node_accepts_status_added_via_add_field_values() {
        use crate::models::{TaskNodeUpdate, TaskStatus};
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (service, _temp) = create_test_service().await;
        let service = std::sync::Arc::new(service);

        crate::schema::handle_update_schema(
            &service,
            json!({
                "schema_id": "task",
                "add_field_values": [{
                    "field": "status",
                    "values": [{"value": "backlog", "label": "Backlog"}]
                }]
            }),
        )
        .await
        .expect("add_field_values should succeed");

        let id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: "Task".to_string(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let created = service.get_node(&id).await.unwrap().unwrap();

        let update = TaskNodeUpdate {
            status: Some(TaskStatus::User("backlog".to_string())),
            ..Default::default()
        };
        let task = service
            .update_task_node(&id, created.version, update)
            .await
            .expect("a status added via add_field_values must be accepted");
        assert_eq!(TaskProps::of(&task).status(), Some("backlog"));
    }

    /// Set a `title_template` on the built-in "task" schema, preserving its other
    /// schema properties (isCore / schemaVersion / fields). Mirrors how the schema
    /// stores the template (`properties.titleTemplate` on the schema row, read
    /// back as `SchemaNode::title_template`).
    #[cfg(test)]
    async fn set_task_title_template(service: &NodeService, template: &str) {
        let schema_node = service
            .get_node("task")
            .await
            .unwrap()
            .expect("task schema node must exist");
        let mut properties = schema_node.properties.clone();
        properties["titleTemplate"] = json!(template);
        let update = crate::models::NodeUpdate {
            properties: Some(properties),
            ..Default::default()
        };
        service.update_node_unchecked("task", update).await.unwrap();
    }

    /// Create a `Ticket` schema (own field `state`) and a `Bug` schema that
    /// `extends` it (own field `severity`), then set `Bug`'s `title_template`
    /// to reference BOTH `state` (inherited, not redeclared on `Bug`) and
    /// `severity` (`Bug`'s own) — the extends-chain title-template scenario.
    ///
    /// `SchemaNodeBehavior::validate_schema_node` — run by every
    /// NodeService-level write to a schema node, `update_node_unchecked`
    /// included — only ever checks a template's tokens against the schema's
    /// OWN fields, not the extends chain, so it rejects this exact, valid
    /// reference. That chain-blindness is a related but separate gap from
    /// `compute_title`'s (it's a write-time *validation* check, not
    /// `compute_title`'s *interpolation*). Going straight to the store
    /// bypasses it to set up the fixture — standing in for how such a
    /// template could really reach storage (a relaxed future check, a
    /// sync-applied write, ADR-078 groundwork not yet finished everywhere).
    #[cfg(test)]
    async fn seed_bug_extends_ticket_with_title_template(service: &Arc<NodeService>) {
        crate::schema::handle_create_schema(
            service,
            json!({
                "name": "Ticket",
                "fields": [
                    { "name": "state", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("ticket schema creation failed");

        crate::schema::handle_create_schema(
            service,
            json!({
                "name": "Bug",
                "extends": "ticket",
                "fields": [
                    { "name": "severity", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("bug schema creation failed");

        let bug_schema = service
            .get_node("bug")
            .await
            .unwrap()
            .expect("bug schema node must exist");
        let mut properties = bug_schema.properties.clone();
        properties["titleTemplate"] = json!("{state}: {severity}");
        service
            .store
            .update_node(
                "bug",
                NodeUpdate {
                    properties: Some(properties),
                    ..Default::default()
                },
                None,
                crate::db::WriteContext::default(),
            )
            .await
            .unwrap();
    }

    /// With a `title_template` set on the task schema, a property-only update
    /// (no `content`) must recompute the indexed title from the template — a
    /// content-only guard would leave it stale.
    #[tokio::test]
    async fn update_task_node_property_only_recomputes_templated_title() {
        use crate::models::{Priority, TaskNodeUpdate};
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (service, _temp) = create_test_service().await;
        set_task_title_template(&service, "Priority: {priority}").await;

        let id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: String::new(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        let created = service.get_node(&id).await.unwrap().unwrap();

        // Priority-only update (no content) — the template now depends on it.
        let update = TaskNodeUpdate {
            priority: Some(Some(Priority::High)),
            ..Default::default()
        };
        service
            .update_task_node(&id, created.version, update)
            .await
            .expect("update_task_node should succeed");

        let refetched = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(
            refetched.title.as_deref(),
            Some("Priority: High"),
            "a property-only update must recompute a title_template-driven title"
        );
    }

    /// A templated task's title is computed from the *post-merge* node — the
    /// new property value, not the pre-update one (one write behind).
    #[tokio::test]
    async fn update_task_node_templated_title_uses_post_merge_properties() {
        use crate::models::{Priority, TaskNodeUpdate};
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (service, _temp) = create_test_service().await;
        set_task_title_template(&service, "Priority: {priority}").await;

        let id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: String::new(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        // Seed a prior priority so a stale read would produce a visibly wrong title.
        let created = service.get_node(&id).await.unwrap().unwrap();
        service
            .update_task_node(
                &id,
                created.version,
                TaskNodeUpdate {
                    priority: Some(Some(Priority::Low)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let seeded = service.get_node(&id).await.unwrap().unwrap();
        service
            .update_task_node(
                &id,
                seeded.version,
                TaskNodeUpdate {
                    priority: Some(Some(Priority::High)),
                    ..Default::default()
                },
            )
            .await
            .expect("update_task_node should succeed");

        let refetched = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(
            refetched.title.as_deref(),
            Some("Priority: High"),
            "title must come from the new (post-merge) priority, not the stale one"
        );
    }

    /// A type with a `titleTemplate` takes its name from the template's fields,
    /// so every write path rejects non-empty content on it — keyed on the
    /// template, so `person` and a user-defined templated type are held to it
    /// alike, while a template-less type keeps its content.
    #[tokio::test]
    async fn content_is_rejected_on_every_write_path_for_a_templated_type() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (service, _temp) = create_test_service().await;
        let service = Arc::new(service);
        crate::schema::handle_create_schema(
            &service,
            json!({
                "name": "Venue",
                "fields": [
                    { "name": "venue_name", "type": "text", "protection": "user", "indexed": false }
                ],
                "title_template": "{venue_name}"
            }),
        )
        .await
        .expect("venue schema creation failed");

        let cases = [
            ("person", "person takes its name from first_name/last_name"),
            ("venue", "venue takes its name from venue_name"),
        ];
        for (node_type, message) in cases {
            let create = |content: &str| CreateNodeParams {
                id: None,
                node_type: node_type.to_string(),
                content: content.to_string(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: json!({}),
                lifecycle_status: None,
            };
            let assert_rejected = |err: NodeServiceError, path: &str| {
                assert!(
                    err.to_string().contains(message),
                    "{node_type} via {path}: expected '{message}', got: {err}"
                );
            };

            // Create.
            let err = service
                .create_node_with_parent(create("Rowan"))
                .await
                .expect_err("create with content must be rejected");
            assert_rejected(err, "create");
            let id = service
                .create_node_with_parent(create(""))
                .await
                .expect("create without content succeeds");

            // Update.
            let node = service.get_node(&id).await.unwrap().unwrap();
            let err = service
                .update_node(
                    &id,
                    node.version,
                    NodeUpdate::new().with_content("Rowan".to_string()),
                )
                .await
                .expect_err("update with content must be rejected");
            assert_rejected(err, "update");

            // Retype a content-named node into the templated type.
            let text_id = service
                .create_node(Node::new(
                    "text".to_string(),
                    "Rowan".to_string(),
                    json!({}),
                ))
                .await
                .unwrap();
            let text = service.get_node(&text_id).await.unwrap().unwrap();
            let err = service
                .update_node(
                    &text_id,
                    text.version,
                    NodeUpdate::new().with_node_type(node_type.to_string()),
                )
                .await
                .expect_err("retyping a node with content must be rejected");
            assert_rejected(err, "retype");

            // Bulk create.
            let err = service
                .bulk_create(vec![Node::new(
                    node_type.to_string(),
                    "Rowan".to_string(),
                    json!({}),
                )])
                .await
                .expect_err("bulk create with content must be rejected");
            assert_rejected(err, "bulk_create");

            // Bulk update.
            let err = service
                .bulk_update(vec![(
                    id.clone(),
                    NodeUpdate::new().with_content("Rowan".to_string()),
                )])
                .await
                .expect_err("bulk update with content must be rejected");
            assert_rejected(err, "bulk_update");
        }

        // A template-less type keeps using content as its name.
        service
            .create_node(Node::new(
                "task".to_string(),
                "Draft the spec".to_string(),
                json!({}),
            ))
            .await
            .expect("a type without a title_template accepts content");
    }

    /// A caller-supplied title does not skip the rule: the insert path checks
    /// content whether or not it derives the title itself.
    #[tokio::test]
    async fn content_is_rejected_on_a_templated_create_with_a_preset_title() {
        let (service, _temp) = create_test_service().await;
        let mut node = Node::new("person".to_string(), "Rowan".to_string(), json!({}));
        node.title = Some("Rowan".to_string());
        let err = service
            .create_node(node)
            .await
            .expect_err("a preset title must not bypass the content rule");
        assert!(
            err.to_string()
                .contains("person takes its name from first_name/last_name"),
            "{err}"
        );
    }

    /// The rule guards writes that set content or change type, not every
    /// write: a node whose type gained a template after it was written can
    /// still be moved and have a field edited.
    #[tokio::test]
    async fn move_and_field_only_update_succeed_after_a_type_gains_a_template() {
        use crate::models::{Priority, TaskNodeUpdate};

        let (service, _temp) = create_test_service().await;
        let parent_id = service
            .create_node(Node::new(
                "text".to_string(),
                "Parent".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let task_id = service
            .create_node(Node::new(
                "task".to_string(),
                "Draft the spec".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        set_task_title_template(&service, "Priority: {priority}").await;

        let task = service.get_node(&task_id).await.unwrap().unwrap();
        service
            .update_task_node(
                &task_id,
                task.version,
                TaskNodeUpdate {
                    priority: Some(Some(Priority::High)),
                    ..Default::default()
                },
            )
            .await
            .expect("a field-only update must not trip the content rule");
        let task = service.get_node(&task_id).await.unwrap().unwrap();
        service
            .update_node(
                &task_id,
                task.version,
                NodeUpdate::new().with_properties(json!({ "priority": "high" })),
            )
            .await
            .expect("a field-only generic update must not trip the content rule");
        service
            .move_node_unchecked(
                &task_id,
                Some(&parent_id),
                crate::services::InsertPosition::End,
            )
            .await
            .expect("a move must not trip the content rule");
    }

    /// A `titleTemplate` on a subtype schema may reference a field
    /// only an ancestor in its `extends` chain (ADR-078) declares — the field
    /// is never redeclared on the subtype (redeclaration is itself rejected),
    /// so its value lives in the ancestor's property bucket, not the node's
    /// own. `compute_title` must resolve it from there rather than rendering
    /// it blank.
    ///
    /// The node's properties are given already in the bucketed storage shape
    /// (`{"ticket": {...}, "bug": {...}}`) `bucket_properties_by_owner`
    /// produces — the shape a fetched node actually has by the time an
    /// update recomputes its title (`rebucket_and_validate` runs before
    /// `compute_title`), which is where this bug bit.
    #[tokio::test]
    async fn title_template_resolves_an_inherited_field_across_extends_chain() {
        let (service, _temp) = create_test_service().await;
        let service = Arc::new(service);
        seed_bug_extends_ticket_with_title_template(&service).await;

        let node = Node::new(
            "bug".to_string(),
            String::new(),
            json!({
                "ticket": { "state": "open" },
                "bug": { "severity": "high" },
            }),
        );
        let title = service.compute_title(&node, Some(true)).await.unwrap();

        assert_eq!(
            title.as_deref(),
            Some("open: high"),
            "title_template must resolve `state` from the inherited `ticket` bucket, not just \
             bug's own"
        );
    }

    /// `with_titles` (bulk creation) caches a templated, extends-chain
    /// type's resolved `(fields, chain)` per `node_type` rather than calling
    /// `resolve_field_owners` again for every row — this exercises that
    /// cached path directly (`title_template_resolves_an_inherited_field_across_extends_chain`
    /// above only exercises `compute_title`'s uncached one) with two rows of
    /// the same templated type, so a caching bug would show on the second.
    #[tokio::test]
    async fn with_titles_resolves_an_inherited_field_across_extends_chain_for_every_row() {
        let (service, _temp) = create_test_service().await;
        let service = Arc::new(service);
        seed_bug_extends_ticket_with_title_template(&service).await;

        let rows = service
            .with_titles(vec![
                (
                    "bug-1".to_string(),
                    "bug".to_string(),
                    String::new(),
                    None,
                    0.0,
                    json!({ "ticket": { "state": "open" }, "bug": { "severity": "high" } }),
                ),
                (
                    "bug-2".to_string(),
                    "bug".to_string(),
                    String::new(),
                    None,
                    1.0,
                    json!({ "ticket": { "state": "closed" }, "bug": { "severity": "low" } }),
                ),
            ])
            .await
            .unwrap();

        let titles: Vec<Option<String>> = rows.into_iter().map(|row| row.6).collect();
        assert_eq!(
            titles,
            vec![
                Some("open: high".to_string()),
                Some("closed: low".to_string()),
            ],
            "every row must resolve `state` from the inherited `ticket` bucket, including rows \
             served from the per-type chain-resolution cache"
        );
    }

    // ========================================================================
    // ADR-078 extends-chain awareness on the bulk write paths (`bulk.rs`).
    // `crud.rs`'s single-node write paths all funnel through
    // `rebucket_and_validate`; these three bulk entry points didn't, so an
    // extending type's inherited field stayed in the node's own bucket
    // instead of moving to its declaring ancestor's.
    // ========================================================================

    /// `bulk_create` (the `Vec<Node>` entry point) now calls
    /// `rebucket_and_validate` per node instead of the non-bucketing
    /// `validate_node_against_schema`. `bulk_create` never normalizes flat
    /// properties (unlike `create_node`), so the input here is given
    /// already in "everything under the node's own type" shape — exactly
    /// what a caller unaware of the extends chain would produce, and
    /// exactly what `bulk_create` persisted verbatim before this fix.
    #[tokio::test]
    async fn bulk_create_rebuckets_an_inherited_field_into_the_ancestors_bucket() {
        let (service, _temp) = create_test_service().await;
        let service = Arc::new(service);

        crate::schema::handle_create_schema(
            &service,
            json!({
                "name": "Ticket",
                "fields": [
                    { "name": "priority", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("ticket schema creation failed");

        crate::schema::handle_create_schema(
            &service,
            json!({
                "name": "Bug",
                "extends": "ticket",
                "fields": [
                    { "name": "severity", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("bug schema creation failed");

        let node = Node::new(
            "bug".to_string(),
            "A bug".to_string(),
            json!({ "bug": { "priority": "high", "severity": "critical" } }),
        );

        let ids = service.bulk_create(vec![node]).await.unwrap();
        let created = service.get_node(&ids[0]).await.unwrap().unwrap();

        assert_eq!(
            created.properties,
            json!({
                "ticket": { "priority": "high" },
                "bug": { "severity": "critical" },
            }),
            "the inherited `priority` field must move to the `ticket` bucket, not stay in \
             `bug`'s own bucket alongside `severity`: {:?}",
            created.properties
        );
    }

    /// `bulk_update` now calls `rebucket_and_validate` on the merged
    /// candidate instead of the non-bucketing `validate_node_against_schema`,
    /// and computes `changed_properties` from the post-rebucket state.
    #[tokio::test]
    async fn bulk_update_rebuckets_an_inherited_field_into_the_ancestors_bucket() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (service, _temp) = create_test_service().await;
        let service = Arc::new(service);

        crate::schema::handle_create_schema(
            &service,
            json!({
                "name": "Ticket",
                "fields": [
                    { "name": "priority", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("ticket schema creation failed");

        crate::schema::handle_create_schema(
            &service,
            json!({
                "name": "Bug",
                "extends": "ticket",
                "fields": [
                    { "name": "severity", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("bug schema creation failed");

        let bug_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "bug".to_string(),
                content: "A bug".to_string(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: json!({ "priority": "high", "severity": "critical" }),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        // Flat client value for an inherited field — normalized then
        // deep-merged, same as the single-update path.
        service
            .bulk_update(vec![(
                bug_id.clone(),
                NodeUpdate::new().with_properties(json!({ "priority": "urgent" })),
            )])
            .await
            .unwrap();

        let updated = service.get_node(&bug_id).await.unwrap().unwrap();
        assert_eq!(
            updated.properties,
            json!({
                "ticket": { "priority": "urgent" },
                "bug": { "severity": "critical" },
            }),
            "the updated `priority` value must land in the inherited `ticket` bucket, not a \
             stray `bug.priority` key: {:?}",
            updated.properties
        );
    }

    /// `bulk_create_hierarchy` (and, via the shared
    /// `prepare_bulk_hierarchy_nodes` preamble, `bulk_create_hierarchy_in_tx`)
    /// now resolves the full
    /// `extends` chain per unique type and re-buckets each row's properties,
    /// instead of validating only against the type's own schema with no
    /// bucketing at all.
    #[tokio::test]
    async fn bulk_create_hierarchy_rebuckets_an_inherited_field_into_the_ancestors_bucket() {
        let (service, _temp) = create_test_service().await;
        let service = Arc::new(service);

        crate::schema::handle_create_schema(
            &service,
            json!({
                "name": "Ticket",
                "fields": [
                    { "name": "priority", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("ticket schema creation failed");

        crate::schema::handle_create_schema(
            &service,
            json!({
                "name": "Bug",
                "extends": "ticket",
                "fields": [
                    { "name": "severity", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("bug schema creation failed");

        let ids = service
            .bulk_create_hierarchy(vec![(
                "51661381-68f4-5929-918f-4839b3836216".to_string(),
                "bug".to_string(),
                "A bug".to_string(),
                None,
                0.0,
                json!({ "priority": "high", "severity": "critical" }),
            )])
            .await
            .unwrap();

        let created = service.get_node(&ids[0]).await.unwrap().unwrap();
        assert_eq!(
            created.properties,
            json!({
                "ticket": { "priority": "high" },
                "bug": { "severity": "critical" },
            }),
            "the inherited `priority` field must move to the `ticket` bucket for a \
             bulk-imported row: {:?}",
            created.properties
        );
    }

    /// The store's node-type check reads the schema registry live, so a
    /// custom extends-chain type registered after the store was opened is
    /// insertable through `bulk_create_hierarchy` in the same process — no
    /// reopen needed — while a type no schema declares is still rejected.
    #[tokio::test]
    async fn bulk_create_hierarchy_accepts_a_type_created_after_the_store_opened() {
        let (service, _temp) = create_test_service().await;
        let service = Arc::new(service);

        let unknown_row = |id: &str| {
            (
                id.to_string(),
                "incident".to_string(),
                "An incident".to_string(),
                None,
                0.0,
                json!({}),
            )
        };
        let err = service
            .bulk_create_hierarchy(vec![unknown_row("957ea383-f3c4-5d69-b0f5-e49fa1cd0f80")])
            .await
            .expect_err("a type with no schema must be rejected");
        assert!(
            err.to_string().contains("Invalid node type 'incident'"),
            "unexpected error: {err}"
        );

        for schema in [
            json!({ "name": "Ticket", "fields": [] }),
            json!({ "name": "Incident", "extends": "ticket", "fields": [] }),
        ] {
            crate::schema::handle_create_schema(&service, schema)
                .await
                .expect("schema creation failed");
        }

        let ids = service
            .bulk_create_hierarchy(vec![
                unknown_row("be7e72e7-9a9c-5dfd-b4a6-b58dd9b93270"),
                (
                    "61ad0af2-aa0e-541c-9d11-c2365144e83b".to_string(),
                    "incident".to_string(),
                    "A follow-up".to_string(),
                    Some("be7e72e7-9a9c-5dfd-b4a6-b58dd9b93270".to_string()),
                    1.0,
                    json!({}),
                ),
            ])
            .await
            .expect("a type registered after startup must be accepted");
        assert_eq!(
            ids,
            vec![
                "be7e72e7-9a9c-5dfd-b4a6-b58dd9b93270",
                "61ad0af2-aa0e-541c-9d11-c2365144e83b"
            ]
        );

        let child = service
            .get_node("61ad0af2-aa0e-541c-9d11-c2365144e83b")
            .await
            .unwrap()
            .expect("child row must exist");
        assert_eq!(child.node_type, "incident");
        let children = service
            .get_children("be7e72e7-9a9c-5dfd-b4a6-b58dd9b93270")
            .await
            .unwrap();
        assert_eq!(
            children.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            vec!["61ad0af2-aa0e-541c-9d11-c2365144e83b"]
        );
    }

    /// A schema whose own `fields` array is present but fails to deserialize
    /// (a field entry missing the required `type` key here) must fail the
    /// bulk-hierarchy write loudly. Before this fix,
    /// `serde_json::from_value(fields_json).ok()` collapsed a parse failure
    /// to `None`, indistinguishable from "this type has no schema at all" —
    /// every row of that type was silently inserted unvalidated and
    /// un-bucketed instead.
    #[tokio::test]
    async fn bulk_create_hierarchy_fails_loudly_on_a_malformed_schema_fields_array() {
        let (service, _temp) = create_test_service().await;
        let service = Arc::new(service);

        crate::schema::handle_create_schema(
            &service,
            json!({
                "name": "Gizmo",
                "fields": [
                    { "name": "widget", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("gizmo schema creation failed");

        // Corrupt the stored schema directly, bypassing `update_schema`'s
        // own validation — standing in for however malformed data could
        // really reach storage (a relaxed future check, a sync-applied
        // write, hand-edited data).
        let gizmo_schema = service
            .get_node("gizmo")
            .await
            .unwrap()
            .expect("gizmo schema node must exist");
        let mut properties = gizmo_schema.properties.clone();
        properties["fields"] = json!([{ "name": "widget" }]);
        service
            .store
            .update_node(
                "gizmo",
                NodeUpdate {
                    properties: Some(properties),
                    ..Default::default()
                },
                None,
                crate::db::WriteContext::default(),
            )
            .await
            .unwrap();

        let result = service
            .bulk_create_hierarchy(vec![(
                "gizmo-row-1".to_string(),
                "gizmo".to_string(),
                "A gizmo".to_string(),
                None,
                0.0,
                json!({}),
            )])
            .await;

        assert!(
            result.is_err(),
            "a malformed schema fields array must fail loudly, not silently skip validation \
             for the whole type"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Malformed schema fields") && err.contains("gizmo"),
            "error should name the malformed-schema cause and the type: {err}"
        );
    }

    /// `rebucket_and_validate` mutates `updated.properties` whenever the type
    /// has `extends`-chain fields, regardless of whether this particular
    /// update touched properties at all — so `bulk_update` must always
    /// re-persist the (possibly rebucketed) value, not only when the
    /// caller's `NodeUpdate` included `properties`. Before this was fixed,
    /// a content-only update left the in-memory rebucket unpersisted (the
    /// store column was skipped via `COALESCE`) while still emitting the
    /// mutated node in the `NodeUpdated` event — storage and event payload
    /// would disagree.
    #[tokio::test]
    async fn bulk_update_self_heals_a_stale_wrong_bucket_even_on_a_content_only_change() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (service, _temp) = create_test_service().await;
        let service = Arc::new(service);

        crate::schema::handle_create_schema(
            &service,
            json!({
                "name": "Ticket",
                "fields": [
                    { "name": "priority", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("ticket schema creation failed");

        crate::schema::handle_create_schema(
            &service,
            json!({
                "name": "Bug",
                "extends": "ticket",
                "fields": [
                    { "name": "severity", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("bug schema creation failed");

        let bug_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "bug".to_string(),
                content: "A bug".to_string(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: json!({ "priority": "high", "severity": "critical" }),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        // Corrupt storage directly to simulate stale, wrongly-bucketed data
        // (bypassing NodeService's own validation/bucketing) — standing in
        // for however such a row could really exist, e.g. written before
        // this fix shipped.
        service
            .store
            .update_node(
                &bug_id,
                NodeUpdate {
                    properties: Some(
                        json!({ "bug": { "priority": "high", "severity": "critical" } }),
                    ),
                    ..Default::default()
                },
                None,
                crate::db::WriteContext::default(),
            )
            .await
            .unwrap();

        // Content-only — the `NodeUpdate` carries no `properties` at all.
        service
            .bulk_update(vec![(
                bug_id.clone(),
                NodeUpdate::new().with_content("An updated bug".to_string()),
            )])
            .await
            .unwrap();

        let updated = service.get_node(&bug_id).await.unwrap().unwrap();
        assert_eq!(updated.content, "An updated bug");
        assert_eq!(
            updated.properties,
            json!({
                "ticket": { "priority": "high" },
                "bug": { "severity": "critical" },
            }),
            "a content-only bulk_update must still self-heal a stale wrong-bucket layout, \
             matching the single-node update paths: {:?}",
            updated.properties
        );
    }

    /// `bulk_update` now passes `node_type_changed` to `rebucket_and_validate`
    /// (rather than always `false`), matching every single-node update path
    /// (`crud.rs`'s `update_node_unchecked` et al.): a type change into an
    /// `extends`-chain type must default the new type's missing fields
    /// before validating, or a required-with-default inherited field the
    /// node never had reads as missing instead of taking its default.
    #[tokio::test]
    async fn bulk_update_applies_the_new_types_defaults_on_a_node_type_change() {
        let (service, _temp) = create_test_service().await;
        let service = Arc::new(service);

        crate::schema::handle_create_schema(
            &service,
            json!({
                "name": "Ticket",
                "fields": [
                    {
                        "name": "priority",
                        "type": "text",
                        "protection": "user",
                        "indexed": false,
                        "default": "normal"
                    }
                ]
            }),
        )
        .await
        .expect("ticket schema creation failed");

        crate::schema::handle_create_schema(
            &service,
            json!({
                "name": "Bug",
                "extends": "ticket",
                "fields": [
                    { "name": "severity", "type": "text", "protection": "user", "indexed": false }
                ]
            }),
        )
        .await
        .expect("bug schema creation failed");

        let node_id = service
            .create_node(Node::new(
                "text".to_string(),
                "Just text".to_string(),
                json!({}),
            ))
            .await
            .unwrap();

        service
            .bulk_update(vec![(
                node_id.clone(),
                NodeUpdate {
                    node_type: Some("bug".to_string()),
                    ..Default::default()
                },
            )])
            .await
            .unwrap();

        let updated = service.get_node(&node_id).await.unwrap().unwrap();
        assert_eq!(updated.node_type, "bug");
        assert_eq!(
            updated
                .properties
                .get("ticket")
                .and_then(|v| v.get("priority"))
                .and_then(|v| v.as_str()),
            Some("normal"),
            "a node_type change via bulk_update must default the new type's missing inherited \
             field, matching the single-node update paths: {:?}",
            updated.properties
        );
    }

    /// Converting a stored node to a task through the versioned
    /// `update_node`, the path a client's type conversion takes, stores the
    /// task's default status. Schema validation accepts the missing required
    /// field because it has a default, so without the default the row would
    /// be a task with no status, and a query filtering on the status the task
    /// has by default would never find it.
    #[tokio::test]
    async fn a_versioned_retype_stores_the_new_types_defaults() {
        let (service, _temp) = create_test_service().await;
        let id = service
            .create_node(Node::new(
                "text".to_string(),
                "Write the report".to_string(),
                json!({}),
            ))
            .await
            .unwrap();
        let version = service.get_node(&id).await.unwrap().unwrap().version;

        let retyped = service
            .update_node(
                &id,
                version,
                NodeUpdate::new().with_node_type("task".to_string()),
            )
            .await
            .unwrap();

        assert_eq!(retyped.node_type, "task");
        let stored = service.get_node(&id).await.unwrap().unwrap();
        assert_eq!(
            TaskProps::of(&stored).status(),
            Some("open"),
            "the retype must store the task's default status: {}",
            stored.properties
        );
        let open_tasks = service
            .query_nodes(
                NodeFilter::new()
                    .with_node_type("task".to_string())
                    .with_property_filter(
                        crate::models::PropertyFilter::new(
                            "$.status".to_string(),
                            FilterOperator::Equals,
                            json!("open"),
                        )
                        .unwrap(),
                    ),
            )
            .await
            .unwrap();
        assert_eq!(
            open_tasks.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            vec![id.as_str()],
            "the converted task must be found by its default status"
        );
    }

    // ========================================================================
    // build_node_tree_recursive guards.
    //
    // The adjacency list comes from relationship rows fetched separately from
    // the depth-bounded SQL ID walk, so a `has_child` back-edge reaches this
    // builder unfiltered. A Rust stack overflow aborts the process instead of
    // unwinding, so these cases must return an error rather than recurse.
    // ========================================================================

    /// Build (node_map, adjacency_list) from `(parent, children)` pairs. Every
    /// id named in the pairs gets a node, so the walk is never cut short by a
    /// missing `node_map` entry.
    fn tree_fixture(
        edges: &[(&str, &[&str])],
    ) -> (HashMap<String, Node>, HashMap<String, Vec<String>>) {
        let mut node_map = HashMap::new();
        let mut adjacency_list = HashMap::new();

        let add_node = |id: &str, map: &mut HashMap<String, Node>| {
            map.entry(id.to_string()).or_insert_with(|| {
                Node::new_with_id(
                    id.to_string(),
                    "text".to_string(),
                    format!("content of {id}"),
                    json!({}),
                )
            });
        };

        for (parent, children) in edges {
            add_node(parent, &mut node_map);
            for child in children.iter() {
                add_node(child, &mut node_map);
            }
            adjacency_list.insert(
                parent.to_string(),
                children.iter().map(|c| c.to_string()).collect(),
            );
        }

        (node_map, adjacency_list)
    }

    #[test]
    fn build_node_tree_recursive_returns_error_on_back_edge() {
        // a -> b -> c -> a : the back-edge would recurse forever unguarded.
        let (node_map, adjacency_list) =
            tree_fixture(&[("a", &["b"]), ("b", &["c"]), ("c", &["a"])]);
        let root = node_map.get("a").unwrap();

        let err = build_node_tree_recursive(root, &node_map, &adjacency_list, &HashMap::new())
            .expect_err("a cyclic adjacency list must return an error, not recurse");

        assert!(
            matches!(err, NodeServiceError::CorruptHierarchy(_)),
            "a cycle in stored data is a server-side fault, not caller error: {err}"
        );
        assert!(
            err.to_string().contains('a'),
            "error should name the repeated node: {err}"
        );
    }

    #[test]
    fn build_node_tree_recursive_returns_error_on_self_edge() {
        // The tightest cycle: a node listed as its own child.
        let (node_map, adjacency_list) = tree_fixture(&[("a", &["a"])]);
        let root = node_map.get("a").unwrap();

        let err = build_node_tree_recursive(root, &node_map, &adjacency_list, &HashMap::new())
            .expect_err("a self-referential edge must return an error, not recurse");

        assert!(
            matches!(err, NodeServiceError::CorruptHierarchy(_)),
            "self-edge should surface as CorruptHierarchy, got: {err}"
        );
    }

    /// Build a straight acyclic chain `n0 -> n1 -> ... -> n{edges}` and run the
    /// builder over it from `n0`. Acyclic by construction, so only the depth
    /// guard can stop it.
    fn build_chain_of_depth(edges: usize) -> Result<serde_json::Value, NodeServiceError> {
        let ids: Vec<String> = (0..=edges).map(|i| format!("n{i}")).collect();
        let child_ids: Vec<Vec<&str>> = ids.windows(2).map(|pair| vec![pair[1].as_str()]).collect();
        let spec: Vec<(&str, &[&str])> = ids
            .iter()
            .zip(child_ids.iter())
            .map(|(parent, children)| (parent.as_str(), children.as_slice()))
            .collect();

        let (node_map, adjacency_list) = tree_fixture(&spec);
        let root = node_map.get("n0").unwrap().clone();
        build_node_tree_recursive(&root, &node_map, &adjacency_list, &HashMap::new())
    }

    /// The ceiling must line up exactly with the SQL walk that feeds this
    /// builder. `get_subtree_with_relationships` seeds direct children at
    /// `depth = 1` and expands while `s.depth < 100`, so it emits rows up to
    /// MAX_TREE_DEPTH edges below the root. Accepting one edge fewer would
    /// reject a hierarchy the store returns happily — a page that fails to
    /// open on data that is not actually corrupt.
    ///
    /// Both sides of the boundary are asserted: a test that only checks a
    /// comfortably-too-deep chain passes under an off-by-one bound too.
    #[test]
    fn build_node_tree_recursive_accepts_a_chain_at_exactly_max_depth() {
        let tree = build_chain_of_depth(MAX_TREE_DEPTH).unwrap_or_else(|e| {
            panic!(
                "a chain {MAX_TREE_DEPTH} edges deep is within the SQL walk's reach \
                 and must build, but the depth guard rejected it: {e}"
            )
        });

        // Walk to the bottom to prove the whole chain materialized, not just
        // the root.
        let mut node = &tree;
        for edge in 0..MAX_TREE_DEPTH {
            let children = node["children"]
                .as_array()
                .unwrap_or_else(|| panic!("missing children array at edge {edge}"));
            assert_eq!(children.len(), 1, "chain node at edge {edge} has one child");
            node = &children[0];
        }
        assert_eq!(node["id"], format!("n{MAX_TREE_DEPTH}"));
    }

    #[test]
    fn build_node_tree_recursive_returns_error_one_edge_past_max_depth() {
        let err = build_chain_of_depth(MAX_TREE_DEPTH + 1)
            .expect_err("a chain deeper than MAX_TREE_DEPTH must return an error");

        assert!(
            matches!(err, NodeServiceError::CorruptHierarchy(_)),
            "excessive depth should surface as CorruptHierarchy, got: {err}"
        );
    }

    #[test]
    fn build_node_tree_recursive_builds_well_formed_tree_unchanged() {
        //     a
        //    / \
        //   b   c
        //   |
        //   d
        let (node_map, adjacency_list) =
            tree_fixture(&[("a", &["b", "c"]), ("b", &["d"]), ("c", &[])]);
        let root = node_map.get("a").unwrap();

        let tree = build_node_tree_recursive(root, &node_map, &adjacency_list, &HashMap::new())
            .expect("a well-formed tree must build successfully");

        assert_eq!(tree["id"], "a");
        assert_eq!(tree["uri"], "nodespace://a");
        assert_eq!(tree["content"], "content of a");

        let children = tree["children"].as_array().expect("children array");
        assert_eq!(children.len(), 2, "child order must be preserved");
        assert_eq!(children[0]["id"], "b");
        assert_eq!(children[1]["id"], "c");

        let grandchildren = children[0]["children"].as_array().expect("children array");
        assert_eq!(grandchildren.len(), 1);
        assert_eq!(grandchildren[0]["id"], "d");
        assert_eq!(grandchildren[0]["uri"], "nodespace://d");

        // Leaves still carry an empty array, not a missing key.
        assert_eq!(
            grandchildren[0]["children"].as_array().map(Vec::len),
            Some(0),
            "leaf nodes must keep an empty children array"
        );
        assert_eq!(children[1]["children"].as_array().map(Vec::len), Some(0));
    }

    #[test]
    fn build_node_tree_recursive_allows_repeat_across_sibling_branches() {
        // `shared` hangs off both b and c. That is malformed-but-acyclic data,
        // not a cycle: the visited set is path-scoped, so it must build rather
        // than falsely report a cycle.
        let (node_map, adjacency_list) = tree_fixture(&[
            ("a", &["b", "c"]),
            ("b", &["shared"]),
            ("c", &["shared"]),
            ("shared", &[]),
        ]);
        let root = node_map.get("a").unwrap();

        let tree = build_node_tree_recursive(root, &node_map, &adjacency_list, &HashMap::new())
            .expect("a node reachable via two sibling branches is not a cycle");

        let children = tree["children"].as_array().unwrap();
        assert_eq!(children[0]["children"][0]["id"], "shared");
        assert_eq!(children[1]["children"][0]["id"], "shared");
    }

    /// Build a `gadget --assigned_to--> widget` schema pair whose edge carries
    /// an enum `role` field, plus one instance of each type. Returns the
    /// service, ready for edge writes between `g1` and `w1`.
    async fn service_with_enum_edge_field() -> (std::sync::Arc<NodeService>, TempDir) {
        let (service, temp) = create_test_service().await;
        let service = std::sync::Arc::new(service);
        let store = service.store();

        for (id, title) in [("widget", "Widget"), ("gadget", "Gadget")] {
            store
                .create_node(
                    Node::new_with_id(
                        id.to_string(),
                        "schema".to_string(),
                        title.to_string(),
                        serde_json::json!({ "fields": [], "relationships": [] }),
                    ),
                    None,
                    None,
                )
                .await
                .unwrap();
        }

        let declarations: Vec<crate::models::schema::SchemaRelationship> =
            serde_json::from_value(serde_json::json!([{
                "name": "assigned_to",
                "targetType": "widget",
                "direction": "out",
                "cardinality": "many",
                "reverseName": "gadgets",
                "reverseCardinality": "many",
                "edgeFields": [
                    {
                        "name": "role",
                        "type": "enum",
                        "coreValues": [
                            {"value": "owner", "label": "Owner"},
                            {"value": "editor", "label": "Editor"},
                            {"value": "viewer", "label": "Viewer"}
                        ]
                    },
                    { "name": "note", "type": "text" }
                ]
            }]))
            .unwrap();
        service
            .set_schema_relationships("gadget", &declarations)
            .await
            .unwrap();

        for (id, node_type, title) in [
            (
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "gadget",
                "Gadget One",
            ),
            (
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                "widget",
                "Widget One",
            ),
        ] {
            store
                .create_node(
                    Node::new_with_id(
                        id.to_string(),
                        node_type.to_string(),
                        title.to_string(),
                        serde_json::json!({}),
                    ),
                    None,
                    None,
                )
                .await
                .unwrap();
        }

        (service, temp)
    }

    /// A declared enum value is accepted and stored on the edge.
    #[tokio::test]
    async fn create_relationship_accepts_a_declared_enum_edge_value() {
        let (service, _temp) = service_with_enum_edge_field().await;

        service
            .create_relationship(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "assigned_to",
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                serde_json::json!({"role": "owner"}),
            )
            .await
            .expect("a declared enum value must be accepted");

        let view = crate::ops::rel_ops::get_node_relationships(
            &service,
            "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
        )
        .await
        .unwrap();
        let group = view
            .groups
            .iter()
            .find(|g| g.relationship_name == "assigned_to" && g.direction == "out")
            .unwrap();
        assert_eq!(group.related[0].edge_properties["role"], "owner");
    }

    /// The case the issue is about: a typo'd RBAC role must not be stored as a
    /// silently-powerless permission.
    #[tokio::test]
    async fn create_relationship_rejects_an_undeclared_enum_edge_value() {
        let (service, _temp) = service_with_enum_edge_field().await;

        let err = service
            .create_relationship(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "assigned_to",
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                serde_json::json!({"role": "onwer"}),
            )
            .await
            .expect_err("a value outside the declared set must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("onwer") && msg.contains("role") && msg.contains("Owner (owner)"),
            "error should name the bad value, the field and the legal values, got: {msg}"
        );

        // Nothing was written.
        let view = crate::ops::rel_ops::get_node_relationships(
            &service,
            "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
        )
        .await
        .unwrap();
        let group = view
            .groups
            .iter()
            .find(|g| g.relationship_name == "assigned_to" && g.direction == "out")
            .unwrap();
        assert_eq!(group.count, 0, "rejected edge must not be persisted");
    }

    /// Case matters: `"Owner"` is a different value from `"owner"`.
    #[tokio::test]
    async fn create_relationship_rejects_a_wrongly_cased_enum_edge_value() {
        let (service, _temp) = service_with_enum_edge_field().await;
        assert!(service
            .create_relationship(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "assigned_to",
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                serde_json::json!({"role": "Owner"})
            )
            .await
            .is_err());
    }

    /// A non-enum edge field and an undeclared key are both left alone —
    /// validation is scoped to enum membership, not to edge data in general.
    #[tokio::test]
    async fn create_relationship_leaves_non_enum_and_undeclared_edge_keys_alone() {
        let (service, _temp) = service_with_enum_edge_field().await;

        service
            .create_relationship(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "assigned_to",
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                serde_json::json!({"role": "viewer", "note": "anything", "adhoc": 7}),
            )
            .await
            .expect("non-enum and undeclared edge keys must pass through");

        let view = crate::ops::rel_ops::get_node_relationships(
            &service,
            "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
        )
        .await
        .unwrap();
        let props = &view
            .groups
            .iter()
            .find(|g| g.relationship_name == "assigned_to" && g.direction == "out")
            .unwrap()
            .related[0]
            .edge_properties;
        assert_eq!(props["note"], "anything");
        assert_eq!(props["adhoc"], 7);
    }

    /// An omitted enum key is not a validation failure — `required` on an edge
    /// field is not enforced anywhere today, and this check does not change that.
    #[tokio::test]
    async fn create_relationship_allows_an_omitted_or_null_enum_edge_value() {
        let (service, _temp) = service_with_enum_edge_field().await;

        service
            .create_relationship(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "assigned_to",
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                serde_json::json!({}),
            )
            .await
            .expect("an omitted enum edge value must be accepted");
        service
            .create_relationship(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "assigned_to",
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                serde_json::json!({"role": serde_json::Value::Null}),
            )
            .await
            .expect("an explicit null must be accepted");
    }

    /// A non-string value for an enum edge field is rejected with a shape error.
    #[tokio::test]
    async fn create_relationship_rejects_a_non_string_enum_edge_value() {
        let (service, _temp) = service_with_enum_edge_field().await;

        let err = service
            .create_relationship(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "assigned_to",
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                serde_json::json!({"role": 3}),
            )
            .await
            .expect_err("a numeric enum value must be rejected");
        assert!(err.to_string().contains("must be a string"), "got: {err}");
    }

    /// A skill link's `offered` mark is read only as a JSON `true`, so any
    /// other value is refused on create and on update rather than stored as a
    /// mark that offers nothing.
    #[tokio::test]
    async fn a_boolean_edge_field_takes_only_a_boolean_or_null() {
        let (service, _temp) = create_test_service().await;
        let skill = crate::models::SkillFields::new("Record a decision.", &[], 2)
            .into_node("Recording a Decision");
        service.create_node(skill.clone()).await.unwrap();
        let link = |data: serde_json::Value| {
            service.create_relationship(
                &skill.id,
                crate::models::SKILL_APPLIES_TO,
                "decision",
                data,
            )
        };

        let err = link(serde_json::json!({ "offered": "true" }))
            .await
            .expect_err("a string is not a boolean");
        assert!(err.to_string().contains("is a boolean"), "got: {err}");

        link(serde_json::json!({ "offered": true })).await.unwrap();
        for value in [serde_json::json!(false), serde_json::Value::Null] {
            service
                .update_relationship_properties(
                    &skill.id,
                    crate::models::SKILL_APPLIES_TO,
                    "decision",
                    serde_json::json!({ "offered": value }),
                )
                .await
                .unwrap();
        }
        let err = service
            .update_relationship_properties(
                &skill.id,
                crate::models::SKILL_APPLIES_TO,
                "decision",
                serde_json::json!({ "offered": 1 }),
            )
            .await
            .expect_err("a number is not a boolean");
        assert!(err.to_string().contains("is a boolean"), "got: {err}");
    }

    /// End-to-end coverage for the person→task `assignee` relationship:
    /// assignment and clearing both work through the generic
    /// relationship API, with no task-specific or assignee-specific code path.
    /// Person declares `tasks` (Out/Many); task's `assignee` (reverse, One) is
    /// derived, never declared directly — mirrors project's `tasks`/`project`
    /// pair (`core_schemas.rs`).
    #[tokio::test]
    async fn person_task_assignee_relationship_assigns_and_clears_end_to_end() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (service, _temp) = create_test_service().await;
        let service = std::sync::Arc::new(service);

        let person_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "person".to_string(),
                content: String::new(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: serde_json::json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let task_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: "Ship the feature".to_string(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: serde_json::json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        // Assign: person -[tasks]-> task, using the name declared on person's
        // schema (mirrors project's declaration; task has no entry of its own).
        service
            .create_relationship(&person_id, "tasks", &task_id, serde_json::json!({}))
            .await
            .expect("assigning a task to a person must succeed");

        // Person's outbound side.
        let outbound = crate::ops::rel_ops::get_node_relationships(&service, &person_id)
            .await
            .unwrap();
        let out_group = outbound
            .groups
            .iter()
            .find(|g| g.relationship_name == "tasks" && g.direction == "out")
            .expect("person must show the outbound tasks relationship");
        assert_eq!(out_group.count, 1);
        assert_eq!(out_group.related[0].id, task_id);

        // Task's derived inverse: the reverse_name "assignee" surfaces via the
        // inbound side, not a declaration on task's own schema.
        let inbound = crate::ops::rel_ops::get_node_relationships(&service, &task_id)
            .await
            .unwrap();
        let in_group = inbound
            .groups
            .iter()
            .find(|g| g.relationship_name == "tasks" && g.direction == "in")
            .expect("task must show the inbound (assignee) side of the relationship");
        assert_eq!(in_group.count, 1);
        assert_eq!(in_group.related[0].id, person_id);
        assert_eq!(
            in_group.reverse_name, "assignee",
            "the inbound group's reverse_name is what actually encodes \"assignee\" \
             as a concept at runtime — must match the schema declaration"
        );

        // Clear: deleting the edge removes assignment on both sides.
        service
            .delete_relationship(&person_id, "tasks", &task_id)
            .await
            .expect("clearing an assignment must succeed");

        let outbound_after = crate::ops::rel_ops::get_node_relationships(&service, &person_id)
            .await
            .unwrap();
        let out_group_after = outbound_after
            .groups
            .iter()
            .find(|g| g.relationship_name == "tasks" && g.direction == "out")
            .expect("the relationship group still exists (declared), now empty");
        assert_eq!(
            out_group_after.count, 0,
            "cleared assignment must not persist"
        );
    }

    /// `reverse_cardinality` is enforced at the store layer, not merely
    /// documented: a `reverse_cardinality: One` target end (task's derived
    /// `assignee`, the inverse of person's outbound `tasks`) must not end up
    /// with two edges when a DIFFERENT source targets it. The forward
    /// `cardinality: Many` check never fires here — each person's own
    /// outgoing `tasks` count is 0 before their own call — so without the
    /// reverse-side check this would silently succeed and leave the task
    /// with two assignees.
    ///
    /// Enforced as replace, not reject: the second `create_relationship`
    /// evicts the first person's edge rather than failing. Reject was tried
    /// first and broke a real, already-shipped caller — the Linear
    /// `linear-cycle-rollover` recipe reassigns a task between cycles via
    /// add-then-remove (add the new edge, then remove the old one), which
    /// requires the add half to succeed while the old edge is still present.
    /// Rejecting here would make every reverse-cardinality-one reassignment
    /// a two-step dance (remove, then add) with no way to add-then-remove
    /// safely, which is exactly the crash-safety property that recipe
    /// depends on.
    #[tokio::test]
    async fn create_relationship_replaces_prior_edge_into_reverse_cardinality_one_target() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (service, _temp) = create_test_service().await;
        let service = std::sync::Arc::new(service);

        let person1_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "person".to_string(),
                content: String::new(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: serde_json::json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let person2_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "person".to_string(),
                content: String::new(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: serde_json::json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let task_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: "Ship the feature".to_string(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: serde_json::json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        let first = service
            .create_relationship(&person1_id, "tasks", &task_id, serde_json::json!({}))
            .await
            .expect("first assignment must succeed");
        assert!(first.replaced.is_empty(), "a plain create evicts nothing");

        let replaced = service
            .create_relationship(&person2_id, "tasks", &task_id, serde_json::json!({}))
            .await
            .expect("a second edge into a reverse-cardinality-one target must replace the first");
        assert_eq!(
            replaced.replaced,
            vec![StoredEdge {
                source_id: person1_id.clone(),
                relationship_name: "tasks".to_string(),
                target_id: task_id.clone(),
            }],
            "the evicted edge must be reported so callers can surface the reassignment"
        );

        // Re-asserting the current assignment is idempotent: nothing to evict.
        let repeat = service
            .create_relationship(&person2_id, "tasks", &task_id, serde_json::json!({}))
            .await
            .unwrap();
        assert!(
            repeat.replaced.is_empty(),
            "an idempotent repeat evicts nothing"
        );

        // The task must show exactly one assignee — person2, not both.
        let inbound = crate::ops::rel_ops::get_node_relationships(&service, &task_id)
            .await
            .unwrap();
        let in_group = inbound
            .groups
            .iter()
            .find(|g| g.relationship_name == "tasks" && g.direction == "in")
            .expect("task must show the inbound (assignee) side of the relationship");
        assert_eq!(
            in_group.count, 1,
            "the replaced edge must not leave the task with two assignees"
        );
        assert_eq!(in_group.related[0].id, person2_id);
        // The far end (the assignee side) holds many; this end holds one.
        assert_eq!(
            in_group.far_cardinality,
            crate::models::schema::RelationshipCardinality::Many
        );

        // person1's outbound side must no longer show the task.
        let person1_outbound = crate::ops::rel_ops::get_node_relationships(&service, &person1_id)
            .await
            .unwrap();
        let person1_group = person1_outbound
            .groups
            .iter()
            .find(|g| g.relationship_name == "tasks" && g.direction == "out")
            .expect("person1 still shows the declared (now empty) tasks group");
        // Seen from the person, the far end is the task's single assignee
        // slot — what tells the viewer a link here can steal an assignment.
        assert_eq!(
            person1_group.far_cardinality,
            crate::models::schema::RelationshipCardinality::One
        );
        assert_eq!(
            person1_group.count, 0,
            "person1's evicted edge must actually be gone, not merely hidden"
        );
    }

    /// The forward `cardinality: One` check is replace, matching the reverse
    /// side (see `create_relationship_replaces_prior_edge_into_reverse_cardinality_one_target`
    /// for why reject was rejected as the shared semantics). Uses a dedicated
    /// schema pair with `reverseCardinality: many` so only the forward check
    /// is in play.
    #[tokio::test]
    async fn create_relationship_replaces_prior_edge_from_cardinality_one_source() {
        let (service, _temp) = create_test_service().await;
        let service = std::sync::Arc::new(service);
        let store = service.store();

        store
            .create_node(
                Node::new_with_id(
                    "widget".to_string(),
                    "schema".to_string(),
                    "Widget".to_string(),
                    serde_json::json!({ "fields": [], "relationships": [] }),
                ),
                None,
                None,
            )
            .await
            .unwrap();
        store
            .create_node(
                Node::new_with_id(
                    "gadget".to_string(),
                    "schema".to_string(),
                    "Gadget".to_string(),
                    serde_json::json!({ "fields": [] }),
                ),
                None,
                None,
            )
            .await
            .unwrap();
        let declarations: Vec<crate::models::schema::SchemaRelationship> =
            serde_json::from_value(serde_json::json!([{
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

        store
            .create_node(
                Node::new_with_id(
                    "c842fee0-798a-56ce-a2a1-9d9b4d226b8c".to_string(),
                    "gadget".to_string(),
                    "Gadget One".to_string(),
                    serde_json::json!({}),
                ),
                None,
                None,
            )
            .await
            .unwrap();
        store
            .create_node(
                Node::new_with_id(
                    "5c115e74-4f2a-5af0-9741-d3d785a753b8".to_string(),
                    "widget".to_string(),
                    "Widget One".to_string(),
                    serde_json::json!({}),
                ),
                None,
                None,
            )
            .await
            .unwrap();
        store
            .create_node(
                Node::new_with_id(
                    "b3ab8c00-0ec7-5b5c-acd6-dd590aa18de0".to_string(),
                    "widget".to_string(),
                    "Widget Two".to_string(),
                    serde_json::json!({}),
                ),
                None,
                None,
            )
            .await
            .unwrap();

        service
            .create_relationship(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "primary_widget",
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                serde_json::json!({}),
            )
            .await
            .expect("first edge from a cardinality-one source must succeed");

        let replaced = service
            .create_relationship(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "primary_widget",
                "b3ab8c00-0ec7-5b5c-acd6-dd590aa18de0",
                serde_json::json!({}),
            )
            .await
            .expect("a second edge from a cardinality-one source must replace the first");
        assert_eq!(
            replaced.replaced,
            vec![StoredEdge {
                source_id: "c842fee0-798a-56ce-a2a1-9d9b4d226b8c".to_string(),
                relationship_name: "primary_widget".to_string(),
                target_id: "5c115e74-4f2a-5af0-9741-d3d785a753b8".to_string(),
            }]
        );

        let targets = service
            .get_related_nodes(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "primary_widget",
                "out",
            )
            .await
            .unwrap();
        assert_eq!(
            targets.len(),
            1,
            "g1 must hold exactly one primary_widget edge, not both"
        );
        assert_eq!(targets[0].id, "b3ab8c00-0ec7-5b5c-acd6-dd590aa18de0");
    }

    /// The exact scenario the reassignment machinery
    /// (`create_relationship_replaces_prior_edge_into_reverse_cardinality_one_target`'s
    /// doc) depends on: adding a new edge into a reverse-cardinality-one
    /// target that still has its old edge (add-before-remove) must succeed,
    /// and the OLD edge must actually be gone afterward — not because the
    /// caller removed it, but because the add itself replaced it. A
    /// since-removed `remove_relationship` of the same (now-gone) edge must
    /// then be a harmless no-op, matching `delete_relationship`'s documented
    /// idempotency.
    #[tokio::test]
    async fn add_then_remove_reassignment_survives_reverse_cardinality_one_replace() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (service, _temp) = create_test_service().await;
        let service = std::sync::Arc::new(service);

        let person1_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "person".to_string(),
                content: String::new(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: serde_json::json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let person2_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "person".to_string(),
                content: String::new(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: serde_json::json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();
        let task_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: "Ship the feature".to_string(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: serde_json::json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        service
            .create_relationship(&person1_id, "tasks", &task_id, serde_json::json!({}))
            .await
            .unwrap();

        // Add before remove — person2's edge is created while person1's is
        // still live.
        service
            .create_relationship(&person2_id, "tasks", &task_id, serde_json::json!({}))
            .await
            .expect("add-before-remove reassignment must succeed via replace");

        // The now-redundant remove of person1's already-evicted edge must be
        // a harmless no-op, not an error.
        service
            .delete_relationship(&person1_id, "tasks", &task_id)
            .await
            .expect("removing an already-replaced edge must be a no-op, not fail");

        let inbound = crate::ops::rel_ops::get_node_relationships(&service, &task_id)
            .await
            .unwrap();
        let in_group = inbound
            .groups
            .iter()
            .find(|g| g.relationship_name == "tasks" && g.direction == "in")
            .unwrap();
        assert_eq!(in_group.count, 1);
        assert_eq!(in_group.related[0].id, person2_id);
    }

    /// Concurrent reassignment must not leave a reverse-cardinality-one target
    /// with more than one live edge. Several real OS threads race to become
    /// task1's sole assignee (currently person1's); if the replace's
    /// read-existing / evict / insert sequence were not fully serialized —
    /// e.g. two callers each reading "person1 holds it" before either evicts —
    /// both could evict harmlessly (a no-op the second time) and both insert,
    /// leaving two live edges despite `reverse_cardinality: One`. The whole
    /// sequence runs inside one `NodeService::with_transaction`, which takes
    /// the store's single writer guard for its entire span (see
    /// `SqliteStore::with_transaction`), so every concurrent
    /// `create_relationship` call is fully serialized against every other
    /// one — this asserts that guarantee holds under genuine multi-thread
    /// contention, not just single-threaded cooperative scheduling.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_reassignment_never_leaves_two_live_edges_into_a_reverse_cardinality_one_target(
    ) {
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (service, _temp) = create_test_service().await;
        let service = std::sync::Arc::new(service);

        let make_person = || {
            let service = std::sync::Arc::clone(&service);
            async move {
                service
                    .create_node_with_parent(CreateNodeParams {
                        id: None,
                        node_type: "person".to_string(),
                        content: String::new(),
                        parent_id: None,
                        position: InsertPositionOwned::End,
                        properties: serde_json::json!({}),
                        lifecycle_status: None,
                    })
                    .await
                    .unwrap()
            }
        };

        let person1_id = make_person().await;
        const CHALLENGERS: usize = 6;
        let mut challenger_ids = Vec::with_capacity(CHALLENGERS);
        for _ in 0..CHALLENGERS {
            challenger_ids.push(make_person().await);
        }
        let task_id = service
            .create_node_with_parent(CreateNodeParams {
                id: None,
                node_type: "task".to_string(),
                content: "Ship the feature".to_string(),
                parent_id: None,
                position: InsertPositionOwned::End,
                properties: serde_json::json!({}),
                lifecycle_status: None,
            })
            .await
            .unwrap();

        service
            .create_relationship(&person1_id, "tasks", &task_id, serde_json::json!({}))
            .await
            .unwrap();

        // Every challenger starts at the barrier together, so the store sees
        // genuinely overlapping attempts rather than a de facto sequence.
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(CHALLENGERS));
        let mut handles = Vec::with_capacity(CHALLENGERS);
        for challenger_id in &challenger_ids {
            let challenger_id = challenger_id.clone();
            let service = std::sync::Arc::clone(&service);
            let task_id = task_id.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                service
                    .create_relationship(&challenger_id, "tasks", &task_id, serde_json::json!({}))
                    .await
            }));
        }
        for handle in handles {
            handle
                .await
                .expect("task must not panic")
                .expect("every concurrent reassignment attempt must succeed");
        }

        let inbound = crate::ops::rel_ops::get_node_relationships(&service, &task_id)
            .await
            .unwrap();
        let in_group = inbound
            .groups
            .iter()
            .find(|g| g.relationship_name == "tasks" && g.direction == "in")
            .unwrap();
        assert_eq!(
            in_group.count, 1,
            "reverse_cardinality: One must hold even under real concurrent writers — \
             exactly one edge must survive, not one per racing caller"
        );
        assert!(
            challenger_ids.contains(&in_group.related[0].id),
            "the survivor must be one of the challengers, not the original (evicted) person1"
        );
    }

    /// The in-place edit path is validated too — otherwise an edge created with
    /// a legal role could be edited into an illegal one.
    #[tokio::test]
    async fn update_relationship_properties_validates_enum_edge_values() {
        let (service, _temp) = service_with_enum_edge_field().await;

        service
            .create_relationship(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "assigned_to",
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                serde_json::json!({"role": "viewer"}),
            )
            .await
            .unwrap();

        let err = service
            .update_relationship_properties(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "assigned_to",
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                serde_json::json!({"role": "superuser"}),
            )
            .await
            .expect_err("an illegal enum value must be rejected on edit");
        assert!(err.to_string().contains("superuser"), "got: {err}");

        // The original value survives the rejected edit.
        let view = crate::ops::rel_ops::get_node_relationships(
            &service,
            "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
        )
        .await
        .unwrap();
        let group = view
            .groups
            .iter()
            .find(|g| g.relationship_name == "assigned_to" && g.direction == "out")
            .unwrap();
        assert_eq!(group.related[0].edge_properties["role"], "viewer");

        // A legal edit still goes through.
        service
            .update_relationship_properties(
                "c842fee0-798a-56ce-a2a1-9d9b4d226b8c",
                "assigned_to",
                "5c115e74-4f2a-5af0-9741-d3d785a753b8",
                serde_json::json!({"role": "editor"}),
            )
            .await
            .expect("a declared value must be accepted on edit");
    }

    /// A declared relationship's instance edge must carry its declaration's
    /// reverse name on the TRANSACTIONAL path too, not only the direct one.
    ///
    /// `create_relationship_in_tx` is `pub(crate)` and reached in production
    /// only through a playbook `add_relationship` action, so an integration
    /// test cannot drive it — and the existing invariant tests only exercise
    /// `member_of`, a built-in whose reverse is derived in SQL and therefore
    /// never touches the parameter this asserts. Without this test, reverting
    /// the threading on that one path is invisible: every core test binary
    /// stays green while declared instance edges silently write NULL again.
    #[tokio::test]
    async fn in_tx_declared_instance_edge_carries_the_declarations_reverse_name() {
        use crate::services::{CreateNodeParams, InsertPositionOwned};

        let (service, _temp) = create_test_service().await;

        let task = |content: &str| CreateNodeParams {
            id: None,
            node_type: "task".to_string(),
            content: content.to_string(),
            parent_id: None,
            position: InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        };

        let blocker = service
            .create_node_with_parent(task("blocker"))
            .await
            .unwrap();
        let blocked = service
            .create_node_with_parent(task("blocked"))
            .await
            .unwrap();

        let service_for_tx = service.clone();
        let (source, target) = (blocker.clone(), blocked.clone());
        service
            .with_transaction(move |tx| {
                let service = service_for_tx.clone();
                let (source, target) = (source.clone(), target.clone());
                Box::pin(async move {
                    service
                        .create_relationship_in_tx(tx, &source, "blocks", &target, json!({}))
                        .await
                })
            })
            .await
            .expect("an in-tx declared instance edge must be creatable");

        // `blocks` is declared on `task` with reverse `blocked_by`. The
        // built-in CASE has no arm for it, so a NULL here means the
        // declaration's name never reached the write.
        let mut rows = service
            .store
            .read()
            .await
            .unwrap()
            .query(
                "SELECT reverse_relationship_type FROM relationship \
                 WHERE in_node = ?1 AND out_node = ?2 AND relationship_type = 'blocks'",
                libsql::params![blocker.clone(), blocked.clone()],
            )
            .await
            .expect("reading the stored reverse name must succeed");
        let reverse: Option<String> = rows
            .next()
            .await
            .unwrap()
            .expect("the blocks edge must exist")
            .get(0)
            .unwrap();
        assert_eq!(
            reverse.as_deref(),
            Some("blocked_by"),
            "the in-tx path must store the declaration's reverse name, not NULL"
        );
    }

    /// A write is checked against the closed `provider` schema enum: every
    /// provider the app writes goes through, and nothing else does. A
    /// terminal chat is a type of its own, not a `pty` provider.
    #[tokio::test]
    async fn ai_chat_provider_enum_enforced_on_write() {
        let (service, _temp) = create_test_service().await;

        for provider in ["native", "openai-compat"] {
            let node = Node::new(
                "ai-chat-native".to_string(),
                "Chat".to_string(),
                json!({ "agent": "nodespace", "provider": provider }),
            );
            service
                .create_node(node)
                .await
                .unwrap_or_else(|e| panic!("provider '{provider}' must be accepted: {e}"));
        }

        for provider in ["anthropic", "gemini", "openai", "pty"] {
            let node = Node::new(
                "ai-chat-native".to_string(),
                "Chat".to_string(),
                json!({ "agent": "nodespace", "provider": provider }),
            );
            let err = service
                .create_node(node)
                .await
                .expect_err("an unknown provider must be rejected");
            assert!(
                err.to_string().contains(provider),
                "expected an invalid-provider error, got: {err}"
            );
        }
    }

    /// A chat's title requirement holds on update, not just on create.
    ///
    /// The behavior registry is consulted on every write path, so a node
    /// cannot be created with a title and then have it stripped. Without this
    /// the invariant would be a creation-time formality rather than a
    /// contract: a client could blank a chat's title in a second call and
    /// leave it in the state validation exists to prevent — one that reads as
    /// untitled to a human but does not match the sentinel the background
    /// titler claims, so it could never be auto-titled either.
    #[tokio::test]
    async fn ai_chat_title_requirement_holds_on_update() {
        let (service, _temp) = create_test_service().await;

        let node = Node::new(
            "ai-chat-native".to_string(),
            "Deployment runbook".to_string(),
            json!({ "agent": "nodespace" }),
        );
        let node_id = service.create_node(node).await.unwrap();
        let created = service.get_node(&node_id).await.unwrap().unwrap();

        for blank in ["", "   ", "\u{200B}"] {
            let err = service
                .update_node(
                    &node_id,
                    created.version,
                    NodeUpdate::new().with_content(blank.to_string()),
                )
                .await
                .expect_err("blanking an ai-chat title must be rejected on update");
            assert!(
                err.to_string().contains("content"),
                "expected a missing-content error, got: {err}"
            );
        }

        // The stored title is untouched by the rejected updates.
        let after = service.get_node(&node_id).await.unwrap().unwrap();
        assert_eq!(after.content, "Deployment runbook");

        // A real retitle, and a reset to the sentinel, both still go through —
        // the latter being what the UI sends when a user clears the title.
        service
            .update_node(
                &node_id,
                after.version,
                NodeUpdate::new().with_content("Untitled".to_string()),
            )
            .await
            .expect("resetting to the sentinel must be accepted");
    }
}
