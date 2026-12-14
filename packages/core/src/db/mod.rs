pub mod core_type_shape;
mod error;
pub mod events;
pub mod fractional_ordering;
pub(crate) mod json_path;
pub mod required_extensions;
pub mod schema;
pub mod shape_level;
mod sqlite_store;
pub mod upgrade;

pub use error::DatabaseError;
pub use events::{
    DomainEvent, EventEnvelope, EventMetadata, PlaybookExecutionContext, PropertyChange,
    RelationshipEvent, WriteContext,
};
pub use fractional_ordering::FractionalOrderCalculator;
pub(crate) use sqlite_store::path_reaches_condition;
pub(crate) use sqlite_store::refuse_author_link;
pub(crate) use sqlite_store::tx::Tx;
pub(crate) use sqlite_store::Placed;
pub(crate) use sqlite_store::{
    comment_move_refusal, composite_similarity_score, cosine_similarity, CreateTimes, MergeWrite,
    NodeMove,
};
pub use sqlite_store::{
    ensure_sqlite_vec_registered, AuthorLinkRefused, BulkHasChildOutcome, BulkNodeRow,
    ChildPlacement, FilledAuthors, KnowledgeListing, LeafDeleteOutcome, NotAPerson, PathReach,
    RelationshipRecord, ResolvedEntity, SqliteStore, StoreChange, StoreOperation,
    SubtreeDeleteOutcome, TreeInvariantRule, TreeInvariantViolation, VersionConflict,
};
