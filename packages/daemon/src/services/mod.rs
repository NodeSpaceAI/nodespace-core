//! gRPC service implementations exposed by `nodespaced`.
//!
//! Each module wraps a slice of `packages/core` or `packages/agent` business
//! logic and adapts it to the tonic-generated service trait.

pub mod acp_sessions;
pub mod agent_session_service;
pub mod ai_chat_title;
pub mod assembly;
pub mod bound_chat;
pub mod capture_service;
pub mod chat_card;
pub mod chat_idle_gate;
pub mod chat_messages;
pub mod chat_pins;
pub mod database_manager;
pub mod database_service;
pub mod embeddings_service;
pub mod extensions;
pub mod import_service;
pub mod local_agent_service;
pub mod node_service;
pub mod remote_confirmation;
#[cfg(test)]
pub(crate) mod required_extensions_tests;
pub mod secret_service;
pub mod terminal_summary;

pub use agent_session_service::AgentSessionHandler;
pub use assembly::{
    build_database_services, build_shared_services, embedding_model_unavailable,
    install_approval_services, shared_model_load_in_flight, unrouted_services_if_default_refused,
    DatabaseRequiresExtensions, DatabaseServices, RequiredExtensionsUnreadable, SharedContext,
    SharedServices, SubtreeGateFactory,
};
pub use database_manager::{
    DatabaseEntry, DatabaseId, DatabaseListing, DatabaseManager, DatabaseStatus, Registry,
    RegistrySnapshot, RegistryUnusable,
};
pub use database_service::DatabaseServiceImpl;
pub use embeddings_service::{EmbeddingReady, EmbeddingsServiceImpl};
pub use extensions::{DaemonExtensions, DaemonExtensionsError};
pub use import_service::ImportServiceImpl;
pub use local_agent_service::{LocalAgentServiceImpl, SharedLocalAgent};
pub use node_service::NodeServiceImpl;
pub use secret_service::SecretServiceImpl;
