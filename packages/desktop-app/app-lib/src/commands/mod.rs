//! Tauri commands for desktop app integration
//!
//! This module exposes Rust functionality to the frontend via Tauri commands.

pub mod agent_session;
pub mod chat_models;
pub mod collections;
pub mod comments;
pub mod conflicts;
pub mod database;
pub mod embeddings;
pub mod import;
pub mod local_agent;
pub mod nodes;
pub mod onboarding;
pub mod remote_image;
pub mod schemas;
pub mod seed_updates;
pub mod settings;
#[cfg(not(windows))]
mod shell_rc;
