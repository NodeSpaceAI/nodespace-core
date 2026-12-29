//! One builder per core type, for tests.
//!
//! A test that needs a `Node`, a gRPC `CreateNodeRequest`, a `SchemaField`, a
//! `SchemaNode`, a `TaskNode` or a row in the `node` table builds it here
//! instead of spelling the struct out field by field. Each builder's `build`
//! holds the one full struct literal for its type that test code may contain,
//! so a change to the type's shape is a change to that builder and to the
//! type's own constructors, and to no test that uses the builder.
//!
//! The two `CreateNodeInput` types (the core operation's and the desktop
//! app's command input) have their builders next to the types, because a
//! crate that both of them depend on cannot depend on them in turn:
//! `nodespace_core::ops::CreateNodeInput::builder` and
//! `nodespace_app_test_support::CreateNodeInputBuilder`.
//!
//! The test `tests/it/literal_ceiling_test.rs` counts the full literals of
//! these types that remain outside the builders and fails when the count
//! changes. Add a builder setter instead of a literal.

mod create_node_request;
mod node;
mod raw_node_insert;
mod schema;
mod task;

pub use create_node_request::CreateNodeRequestBuilder;
pub use node::NodeBuilder;
pub use raw_node_insert::{RawNodeInsert, DEFAULT_TIMESTAMP, ROWS_PER_STATEMENT};
pub use schema::{SchemaFieldBuilder, SchemaNodeBuilder};
pub use task::{TaskNodeBuilder, TaskPropertiesBuilder};
