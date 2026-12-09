//! The crate's integration tests, as one test binary.
//!
//! Every `tests/*.rs` file used to be its own binary, each linking the whole
//! dependency graph: ~100 links per gate run, and nextest starting each one to
//! list its tests. One binary per crate links once. nextest still runs every
//! test in its own process, so isolation between tests is unchanged. Add a
//! test file here as a module; run one file's tests with
//! `.tools/bin/cargo-nextest nextest run -p nodespace-agent --test it <module>::`.
//! Prefer nextest over a plain `cargo test` for anything but a single test:
//! `cargo test` runs the whole binary's tests as threads of one process.

mod conflict_tools;
mod create_question_task;
mod create_task;
mod decision_marker_golden;
mod extends_chain_tool_results_test;
mod get_related_nodes_both_direction;
mod golden_scenario6_handauthored;
mod golden_scenario6_sequence;
mod link_field_values;
mod live_create_node_document;
mod live_delete_resolved_incidents;
mod live_embedding_prefix_measurement;
mod live_openai_compat_routing;
mod live_openai_compat_smoke;
mod live_resolve_query_decomposition_shapes;
mod live_routing_probe;
mod live_skill_guidance_fetch;
mod live_skill_retrieval_stability;
mod live_small;
mod live_stage1_compound_intent;
mod live_stage1_golden_prompts;
mod live_stale_cli_stops;
mod live_type_chat_options;
mod live_typed_question_routing;
mod live_unset_schema_field;
mod live_update_node_noop_gate;
mod matrix_scenario_winnability;
mod node_context_tools;
mod pinned_skill_candidates;
mod play_tools;
mod prompt_assembly_snapshot;
mod record_fields_beside_markdown;
mod routing_latency;
mod run_query_tool;
mod search_nodes_enumerate;
mod search_nodes_excludes_conversations;
mod search_nodes_relationship_as_property;
mod search_skills_latency;
mod seed_tables;
mod shipped_skill_marks;
mod skill_confusion_matrix;
mod skill_guidance_fetch_mechanism;
mod skill_guidance_tool_commands;
mod workflow_seeds;
