//! Core Schema Definitions
//!
//! This module contains the canonical definitions for all core schemas in NodeSpace.
//! These are the schemas that ship with the application and cannot be modified by users.
//!
//! ## Core Schemas
//!
//! - **task** - Task tracking with status, priority, dates
//! - **issue** - A task that is development work: its pull request, commits and review statuses
//! - **project** - A container for tasks
//! - **software-project** - A project with source code: its repository and checkout folder
//! - **spec** - What is being built and why; its criteria are checkbox children
//! - **decision** - What was decided; its body is its children
//! - **text** - Plain text content
//! - **date** - Daily note containers
//! - **header** - Markdown headers (h1-h6)
//! - **code-block** - Code blocks with syntax highlighting
//! - **quote-block** - Blockquotes for citations
//! - **ordered-list** - Numbered list items
//! - **checkbox** - Checkbox items
//! - **query** - Query/search nodes
//! - **ai-chat** - Abstract base of the chat family (agent, model, summary)
//! - **ai-chat-native** - A conversation run by NodeSpace's agent loop
//! - **ai-chat-pty** - An external coding agent in a terminal
//! - **ai-chat-acp** - An external agent driven over the Agent Client Protocol
//! - **ai-chat-message** - One message of a native or ACP chat, a child of its chat
//! - **comment** - A comment on a node, tied to it by its one `comment_on`
//!   edge, or a reply to such a comment, tied to it by its one `reply_to` edge
//! - **collection** - Collection containers
//! - **horizontal-line** - Horizontal rule / thematic break
//! - **table** - GFM markdown table
//! - **person** - Identity primitive (name, email)
//! - **database-settings** - Singleton anchor for database-level configuration and the owner `has_role` edge
//!
//! ## Usage
//!
//! Call `get_core_schemas()` to get all core schema definitions.

use crate::models::schema::{
    EdgeField, EnumValue, RelationshipCardinality, RelationshipDirection, SchemaField,
    SchemaProtectionLevel, SchemaRelationship,
};
use crate::models::{
    AiChatConfirmationStatus, AiChatMessageRole, AiChatPartKind, AiChatProvider,
    AiChatSessionStatus, AiChatToolKind, AiChatToolStatus, AiChatTurnOutcome, AiChatTurnStatus,
    CoreNodeType, DecisionStatus, IssueStatus, NodeEnvelope, SchemaNode, SpecStatus,
};
use chrono::Utc;
use nodespace_types::{CaptureContent, RelationshipPath};

/// The `database-settings` field that lists the extensions a reader needs in
/// order to read a database correctly (ADR-083 §2).
pub const REQUIRED_EXTENSIONS_FIELD: &str = "required_extensions";

/// A closed enum's values and labels, as a schema field's `core_values`, read
/// from the wire enum so the schema advertises exactly what the type holds.
fn enum_values<T: Copy>(
    all: &[(T, &'static str)],
    as_str: fn(T) -> &'static str,
) -> Vec<EnumValue> {
    all.iter()
        .map(|(value, label)| EnumValue::new(as_str(*value).to_string(), label.to_string()))
        .collect()
}

/// The shared shape of a `database-settings` field: a core field that is
/// optional, which each declaration fills in.
fn settings_field() -> SchemaField {
    SchemaField {
        name: String::new(),
        friendly_name: String::new(),
        field_type: crate::models::SchemaFieldType::Text,
        local_only: false,
        protection: SchemaProtectionLevel::Core,
        core_values: None,
        user_values: None,
        indexed: false,
        required: Some(false),
        extensible: None,
        default: None,
        description: None,
        item_type: None,
        fields: None,
        item_fields: None,
        unique: None,
        unique_case_insensitive: None,
    }
}

/// A text field of a provider config; a `required` one must be present.
fn provider_field(
    name: &str,
    friendly_name: &str,
    description: &str,
    required: bool,
) -> SchemaField {
    SchemaField {
        name: name.to_string(),
        friendly_name: friendly_name.to_string(),
        description: Some(description.to_string()),
        required: Some(required),
        ..settings_field()
    }
}

/// An optional free-text field a user writes.
fn text_field(name: &str, friendly_name: &str, description: &str) -> SchemaField {
    SchemaField {
        name: name.to_string(),
        friendly_name: friendly_name.to_string(),
        field_type: crate::models::SchemaFieldType::Text,
        local_only: false,
        protection: SchemaProtectionLevel::User,
        core_values: None,
        user_values: None,
        indexed: false,
        required: Some(false),
        extensible: None,
        default: None,
        description: Some(description.to_string()),
        item_type: None,
        fields: None,
        item_fields: None,
        unique: None,
        unique_case_insensitive: None,
    }
}

/// An optional web link: a title and an absolute URL.
fn link_field(name: &str, friendly_name: &str, description: &str) -> SchemaField {
    SchemaField {
        field_type: crate::models::SchemaFieldType::Link,
        ..text_field(name, friendly_name, description)
    }
}

/// An optional list of web links.
fn link_list_field(name: &str, friendly_name: &str, description: &str) -> SchemaField {
    SchemaField {
        field_type: crate::models::SchemaFieldType::Array,
        item_type: Some(crate::models::SchemaFieldType::Link),
        ..text_field(name, friendly_name, description)
    }
}

/// A field of a remote tool subtype: optional and core-protected, so a draft
/// may be incomplete (the behaviour requires the binding only when enabled).
fn remote_tool_field(
    name: &str,
    friendly_name: &str,
    field_type: crate::models::SchemaFieldType,
    description: &str,
) -> SchemaField {
    SchemaField {
        field_type,
        protection: SchemaProtectionLevel::Core,
        ..text_field(name, friendly_name, description)
    }
}

/// A closed enum field of a remote tool subtype.
fn remote_tool_enum(
    name: &str,
    friendly_name: &str,
    values: &[(&str, &str)],
    default: Option<serde_json::Value>,
    description: &str,
) -> SchemaField {
    SchemaField {
        core_values: Some(
            values
                .iter()
                .map(|(v, l)| EnumValue::new(v.to_string(), l.to_string()))
                .collect(),
        ),
        user_values: Some(vec![]),
        extensible: Some(false),
        default,
        ..remote_tool_field(
            name,
            friendly_name,
            crate::models::SchemaFieldType::Enum,
            description,
        )
    }
}

/// An array of text.
fn remote_tool_text_list(name: &str, friendly_name: &str, description: &str) -> SchemaField {
    SchemaField {
        item_type: Some(crate::models::SchemaFieldType::Text),
        ..remote_tool_field(
            name,
            friendly_name,
            crate::models::SchemaFieldType::Array,
            description,
        )
    }
}

/// An array of `{name, <value_field>}` objects.
fn remote_tool_pair_list(
    name: &str,
    friendly_name: &str,
    value_field: (&str, &str, &str),
    description: &str,
) -> SchemaField {
    let text = crate::models::SchemaFieldType::Text;
    SchemaField {
        item_type: Some(crate::models::SchemaFieldType::Object),
        item_fields: Some(vec![
            SchemaField {
                required: Some(true),
                ..remote_tool_field("name", "Name", text, "The name")
            },
            SchemaField {
                required: Some(true),
                ..remote_tool_field(value_field.0, value_field.1, text, value_field.2)
            },
        ]),
        ..remote_tool_field(
            name,
            friendly_name,
            crate::models::SchemaFieldType::Array,
            description,
        )
    }
}

/// The `auth` object of an http binding.
fn remote_tool_auth(schemes: &[(&str, &str)], description: &str) -> SchemaField {
    let text = crate::models::SchemaFieldType::Text;
    SchemaField {
        fields: Some(vec![
            SchemaField {
                required: Some(true),
                ..remote_tool_enum(
                    "scheme",
                    "Scheme",
                    schemes,
                    None,
                    "How the credential is sent",
                )
            },
            remote_tool_field(
                "header_name",
                "Header name",
                text,
                "The header that carries the credential; only for the header scheme",
            ),
            remote_tool_field(
                "secret",
                "Secret",
                text,
                "A credential reference, `keychain:<name>` or `env:<NAME>`, checked as a name only",
            ),
        ]),
        ..remote_tool_field(
            "auth",
            "Authentication",
            crate::models::SchemaFieldType::Object,
            description,
        )
    }
}

const TIMEOUT_DESCRIPTION: &str =
    "Seconds before the call is abandoned, from 1 to 300 (default 30)";

fn remote_tool_timeout() -> SchemaField {
    SchemaField {
        default: Some(serde_json::json!(30)),
        ..remote_tool_field(
            "timeout_seconds",
            "Timeout (seconds)",
            crate::models::SchemaFieldType::Number,
            TIMEOUT_DESCRIPTION,
        )
    }
}

fn remote_tool_cap(name: &str, friendly_name: &str, what: &str) -> SchemaField {
    SchemaField {
        default: Some(serde_json::json!(1_048_576)),
        ..remote_tool_field(
            name,
            friendly_name,
            crate::models::SchemaFieldType::Number,
            &format!("Largest {what} kept, in bytes, up to 10485760 (default 1048576)"),
        )
    }
}

/// Builds the schema of a remote tool subtype of `tool`.
fn remote_tool_schema(envelope: NodeEnvelope, fields: Vec<SchemaField>) -> SchemaNode {
    SchemaNode {
        envelope,
        extends: Some("tool".to_string()),
        is_core: true,
        is_abstract: false,
        children: Default::default(),
        parent: Default::default(),
        schema_version: 1,
        custom_fields: Vec::new(),
        fields,
        relationships: vec![],
        title_template: None,
        properties_header_summary_template: None,
        context_paths: Vec::new(),
    }
}

/// A required status field with a closed vocabulary. The seeded rules compare
/// its values by name, so a user cannot add one.
fn closed_status_field(
    name: &str,
    friendly_name: &str,
    core_values: Vec<EnumValue>,
    default: serde_json::Value,
    description: &str,
) -> SchemaField {
    SchemaField {
        field_type: crate::models::SchemaFieldType::Enum,
        protection: SchemaProtectionLevel::Core,
        core_values: Some(core_values),
        user_values: Some(vec![]),
        indexed: true,
        required: Some(true),
        extensible: Some(false),
        default: Some(default),
        ..text_field(name, friendly_name, description)
    }
}

/// A task's `status` field. An issue's is this field with two more values
/// ([`issue_status_field`]).
fn task_status_field() -> SchemaField {
    SchemaField {
        name: "status".to_string(),
        friendly_name: "Status".to_string(),
        field_type: crate::models::SchemaFieldType::Enum,
        local_only: false,
        protection: SchemaProtectionLevel::Core,
        core_values: Some(vec![
            EnumValue::new("open".to_string(), "Open".to_string()),
            EnumValue::new("in_progress".to_string(), "In Progress".to_string()),
            EnumValue::new("needs_input".to_string(), "Needs Input".to_string()),
            EnumValue::new("in_review".to_string(), "In Review".to_string()),
            EnumValue::new("done".to_string(), "Done".to_string()),
            EnumValue::new("cancelled".to_string(), "Cancelled".to_string()),
        ]),
        user_values: Some(vec![]),
        indexed: true,
        required: Some(true),
        extensible: Some(true),
        default: Some(serde_json::json!("open")),
        description: Some(
            "Current workflow state of the task: open (not started), in_progress \
             (actively being worked), needs_input (cannot go on without an answer \
             from the person named in waiting_on), in_review (the work is finished \
             and waiting on review, typically an open pull request), done \
             (completed), or cancelled (abandoned, not completed). Drives board \
             columns and completion rollups — a task counts toward \"done\" totals \
             only when this equals done."
                .to_string(),
        ),
        item_type: None,
        fields: None,
        item_fields: None,
        unique: None,
        unique_case_insensitive: None,
    }
}

/// An issue's `status` field (ADR-098): the one it inherits from `task`,
/// declared again with only the statuses the issue adds. Each added value maps
/// to the task status it reads as at `task` scope (ADR-078), so a rule or a
/// query written against `task` sees a status it knows. The task's own values
/// are not copied: the field's values are the task's current ones plus these,
/// each placed after the value it maps to, which gives the order a
/// board's columns and a status menu follow. The values, their labels and the
/// mapping are [`IssueStatus`]'s.
fn issue_status_field() -> SchemaField {
    let mut field = task_status_field();
    field.core_values = Some(
        IssueStatus::CORE
            .iter()
            .filter_map(|status| {
                status.own_label().map(|label| EnumValue {
                    value: status.as_str().to_string(),
                    label: label.to_string(),
                    maps_to: Some(status.task_status().as_str().to_string()),
                })
            })
            .collect(),
    );
    field.description = Some(
        "Current workflow state of the issue. A task's statuses (open, in_progress, \
         needs_input, in_review, done, cancelled) and two of its own: changes_requested \
         (reviewed, with findings to fix; reads as in_progress on a task) and \
         ready_to_merge (passed review, waiting to land; reads as in_review on a task). \
         The flow is open, in_progress, in_review, back to changes_requested or on to \
         ready_to_merge, then done, which means the change landed; needs_input pauses \
         work while waiting on the person named in waiting_on."
            .to_string(),
    );
    field
}

/// A many-to-many or one-to-many link another schema is reached through.
fn relationship(
    name: &str,
    target_type: CoreNodeType,
    cardinality: RelationshipCardinality,
    reverse_name: &str,
    reverse_cardinality: RelationshipCardinality,
    description: &str,
) -> SchemaRelationship {
    SchemaRelationship {
        name: name.to_string(),
        target_type: Some(target_type.as_str().to_string()),
        direction: RelationshipDirection::Out,
        cardinality,
        required: None,
        reverse_name: reverse_name.to_string(),
        reverse_cardinality,
        edge_fields: None,
        description: Some(description.to_string()),
    }
}

/// Get all core schema definitions as SchemaNode instances
///
/// Returns all core schemas, ready for seeding: `schema_node::to_node` gives
/// each one's node row and `schema_node::to_declarations` its declaration edges.
pub fn get_core_schemas() -> Vec<SchemaNode> {
    let now = Utc::now();
    let envelope = |id: &str, name: &str| NodeEnvelope {
        created_at: now,
        modified_at: now,
        ..NodeEnvelope::new_with_id(
            id.to_string(),
            CoreNodeType::Schema.as_str().to_string(),
            name.to_string(),
            serde_json::json!({}),
        )
    };

    let mut schemas = vec![
        // Task schema with status, priority, dates, and assignee
        SchemaNode {
            envelope: envelope("task", "Task"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                task_status_field(),
                SchemaField {
                    name: "priority".to_string(),
                    friendly_name: "Priority".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: false,
                    protection: SchemaProtectionLevel::User,
                    core_values: Some(vec![
                        EnumValue::new("highest".to_string(), "Highest".to_string()),
                        EnumValue::new("high".to_string(), "High".to_string()),
                        EnumValue::new("medium".to_string(), "Medium".to_string()),
                        EnumValue::new("low".to_string(), "Low".to_string()),
                        EnumValue::new("lowest".to_string(), "Lowest".to_string()),
                    ]),
                    user_values: Some(vec![]),
                    indexed: true,
                    required: Some(false),
                    extensible: Some(true),
                    default: None,
                    description: Some(
                        "Relative urgency for triage and sorting (highest, high, medium, \
                         low, lowest), independent of status. Sorting follows that urgency \
                         order rather than the alphabetical order of the values; \
                         user-defined values sort after all of them. Not a deadline — use \
                         due_date for that. Absent means no priority has been assigned."
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "due_date".to_string(),
                    friendly_name: "Due date".to_string(),
                    field_type: crate::models::SchemaFieldType::Date,
                    local_only: false,
                    protection: SchemaProtectionLevel::User,
                    core_values: None,
                    user_values: None,
                    indexed: true,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some(
                        "Date by which the task should be completed. Used for deadline \
                         reminders and overdue detection (a task is overdue when due_date is \
                         in the past and status is not done or cancelled). Absent means no \
                         deadline."
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "started_at".to_string(),
                    friendly_name: "Started at".to_string(),
                    field_type: crate::models::SchemaFieldType::Date,
                    local_only: false,
                    protection: SchemaProtectionLevel::User,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some(
                        "Date work on the task actually began, distinct from due_date (the \
                         deadline) and created_at (when the task record was made). Set once, \
                         when status first moves to in_progress or in_review; not required."
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "completed_at".to_string(),
                    friendly_name: "Completed at".to_string(),
                    field_type: crate::models::SchemaFieldType::Date,
                    local_only: false,
                    protection: SchemaProtectionLevel::User,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some(
                        "Date the task was finished. Set when status moves to done; used for \
                         completion-rate and cycle-time reporting alongside started_at. Absent \
                         while the task is open, in progress, or cancelled without a recorded \
                         finish date."
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
            ],
            // A task's assignee is the derived inverse of person's `tasks`
            // relationship declaration below (mirrors project ↔ task), and its
            // project the inverse of project's `tasks`; neither needs an entry
            // here. What task does declare is the task↔task links every
            // work-tracking tool treats as first-class: dependency (blocks),
            // a weak association (relates_to), and duplication (duplicates).
            //
            // All three are self-referential — the declaration edge is a
            // task→task self-edge, so both the forward and reverse name land
            // on the same node type. All are Many/Many and optional: absence
            // is the common case, and a task can block several others while
            // being blocked by several itself. Cycles (A blocks B blocks A)
            // are representable; nothing here validates against them, matching
            // every other non-`extends` relationship.
            //
            // None of these names belong in BUILTIN_RELATIONSHIP_NAMES: that
            // list is the built-in STRUCTURAL edges (member_of, has_child,
            // mentions, has_role) that declaration queries exclude, and a
            // schema-declared name resolves through the ordinary resolver
            // instead — same as project's `tasks`.
            relationships: vec![
                SchemaRelationship {
                    name: "blocks".to_string(),
                    target_type: Some("task".to_string()),
                    direction: RelationshipDirection::Out,
                    cardinality: RelationshipCardinality::Many,
                    required: None,
                    reverse_name: "blocked_by".to_string(),
                    reverse_cardinality: RelationshipCardinality::Many,
                    edge_fields: None,
                    description: Some(
                        "Tasks that cannot start/complete until this task is done".to_string(),
                    ),
                },
                SchemaRelationship {
                    name: "relates_to".to_string(),
                    target_type: Some("task".to_string()),
                    direction: RelationshipDirection::Out,
                    cardinality: RelationshipCardinality::Many,
                    required: None,
                    reverse_name: "related_from".to_string(),
                    reverse_cardinality: RelationshipCardinality::Many,
                    edge_fields: None,
                    description: Some(
                        "Tasks this task is related to, with no directional dependency".to_string(),
                    ),
                },
                SchemaRelationship {
                    name: "duplicates".to_string(),
                    target_type: Some("task".to_string()),
                    direction: RelationshipDirection::Out,
                    cardinality: RelationshipCardinality::Many,
                    required: None,
                    reverse_name: "duplicated_by".to_string(),
                    reverse_cardinality: RelationshipCardinality::Many,
                    edge_fields: None,
                    description: Some("The task(s) this task duplicates".to_string()),
                },
                SchemaRelationship {
                    name: crate::models::TASK_WAITING_ON.to_string(),
                    target_type: Some("person".to_string()),
                    direction: RelationshipDirection::Out,
                    cardinality: RelationshipCardinality::One,
                    required: None,
                    reverse_name: crate::models::TASK_AWAITED_BY.to_string(),
                    reverse_cardinality: RelationshipCardinality::Many,
                    edge_fields: None,
                    description: Some(
                        "The person whose answer this task cannot go on without. Names one \
                         person: naming another replaces them. Distinct from assignee, who \
                         does the work."
                            .to_string(),
                    ),
                },
            ],
            title_template: None,
            properties_header_summary_template: None,
            // What working on a task needs beside the task (ADR-094 §2): its
            // project. A user may change this; a later change to it here is
            // then put to the user rather than applied
            // (`NodeService::reconcile_core_context_paths`).
            context_paths: vec![RelationshipPath::from_names(["project"])],
        },
        // Project schema - container for tasks, milestones, related work.
        // Name is the node `content`; ownership/membership are graph edges, not
        // properties (Universal Graph). Enum values validated by the schema system.
        //
        // Intentionally not slash-command-creatable. Slash commands are reserved for
        // content primitives (text, headers, checkboxes, code, quotes, ordered lists,
        // rules, tables) plus `task`; entity types like `project` are containers set up
        // deliberately — by the agent, or via the schema/entity surfaces — rather than
        // typed in ad hoc mid-outline. If `/project` appears to be "missing", it is absent
        // by decision, not by oversight.
        //
        // This crate cannot enforce that: slash commands and the surfaces that keep
        // projects reachable are frontend concerns. The rule lives next to the plugin
        // registry, in the desktop app's `core-plugins.ts`.
        SchemaNode {
            envelope: envelope("project", "Project"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                SchemaField {
                    name: "status".to_string(),
                    friendly_name: "Status".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: Some(vec![
                        EnumValue::new("planning".to_string(), "Planning".to_string()),
                        EnumValue::new("active".to_string(), "Active".to_string()),
                        EnumValue::new("completed".to_string(), "Completed".to_string()),
                        EnumValue::new("cancelled".to_string(), "Cancelled".to_string()),
                    ]),
                    user_values: Some(vec![]),
                    indexed: true,
                    required: Some(true),
                    extensible: Some(true),
                    default: Some(serde_json::json!("planning")),
                    description: Some(
                        "Current stage of the project: planning (not yet started), active \
                         (underway), completed (finished successfully), or cancelled \
                         (abandoned). Distinct from an individual task's status."
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "priority".to_string(),
                    friendly_name: "Priority".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: false,
                    protection: SchemaProtectionLevel::User,
                    core_values: Some(vec![
                        EnumValue::new("highest".to_string(), "Highest".to_string()),
                        EnumValue::new("high".to_string(), "High".to_string()),
                        EnumValue::new("medium".to_string(), "Medium".to_string()),
                        EnumValue::new("low".to_string(), "Low".to_string()),
                        EnumValue::new("lowest".to_string(), "Lowest".to_string()),
                    ]),
                    user_values: Some(vec![]),
                    indexed: true,
                    required: Some(false),
                    extensible: Some(true),
                    default: None,
                    description: Some(
                        "Relative importance for triage across projects (highest, high, \
                         medium, low, lowest) — the same scale as task priority. Sorting \
                         follows that order rather than the alphabetical order of the \
                         values; user-defined values sort after all of them. Absent means \
                         no priority has been assigned."
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "start_date".to_string(),
                    friendly_name: "Start date".to_string(),
                    field_type: crate::models::SchemaFieldType::Date,
                    local_only: false,
                    protection: SchemaProtectionLevel::User,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some(
                        "Date work on the project is intended to begin (or began). Used with \
                         end_date to compute the project's planned or actual timeline."
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "end_date".to_string(),
                    friendly_name: "End date".to_string(),
                    field_type: crate::models::SchemaFieldType::Date,
                    local_only: false,
                    protection: SchemaProtectionLevel::User,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some(
                        "Date the project is intended to finish (or did finish). Paired with \
                         start_date to compute the project's planned or actual timeline; a \
                         project past its end_date while status is still active or planning \
                         reads as behind schedule."
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
            ],
            // A project has many tasks; the inverse (a task's single project) is
            // derived from this declaration, so `task` needs no entry of its own.
            // Seeding persists this as a relationship-table edge between the schema
            // nodes (see NodeService seeding / set_schema_declarations).
            relationships: vec![SchemaRelationship {
                name: "tasks".to_string(),
                target_type: Some("task".to_string()),
                direction: RelationshipDirection::Out,
                cardinality: RelationshipCardinality::Many,
                required: None,
                reverse_name: "project".to_string(),
                reverse_cardinality: RelationshipCardinality::One,
                edge_fields: None,
                description: Some("Tasks belonging to this project".to_string()),
            }],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Issue (ADR-098): a unit of development work, one change delivered by
        // one pull request. Everything a task has reaches it through
        // `extends`: its fields, relationships, context paths and rules. It
        // declares where the work landed, and two statuses for review on the
        // `status` it inherits.
        SchemaNode {
            envelope: envelope("issue", "Issue"),
            extends: Some(CoreNodeType::Task.as_str().to_string()),
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                issue_status_field(),
                link_field(
                    "pull_request",
                    "Pull request",
                    "The pull request that delivers the issue: its title and URL.",
                ),
                link_list_field(
                    "commits",
                    "Commits",
                    "The commits that deliver the issue, each a title and URL. Written as the \
                     whole list.",
                ),
            ],
            // An issue's spec is the derived inverse of the spec's `issues`
            // declaration; its decisions are declared here.
            relationships: vec![relationship(
                "decisions",
                CoreNodeType::Decision,
                RelationshipCardinality::Many,
                "issues",
                RelationshipCardinality::Many,
                "Decisions are carried out by issues, not by plain tasks: the decisions that \
                 govern how this issue is done",
            )],
            title_template: None,
            properties_header_summary_template: None,
            // What working on an issue needs beside the issue: the spec it
            // implements and the decisions that govern it and its spec.
            context_paths: vec![
                RelationshipPath::from_names(["spec"]),
                RelationshipPath::from_names(["decisions"]),
                RelationshipPath::from_names(["spec", "decisions"]),
            ],
        },
        // Software project (ADR-098): a project with source code. Everything
        // a project has reaches it through `extends`; it declares where the
        // source is.
        SchemaNode {
            envelope: envelope("software-project", "Software Project"),
            extends: Some(CoreNodeType::Project.as_str().to_string()),
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                // What binds a checkout to a software project: a client
                // compares the checkout's remote with this link's URL.
                link_field(
                    "repository",
                    "Repository",
                    "The project's source repository: its title and URL. A checkout of that \
                     repository belongs to this project.",
                ),
                // Where that checkout is on this machine (ADR-093 §8): an
                // absolute path, so it means nothing on another one.
                SchemaField {
                    local_only: true,
                    ..text_field(
                        "checkout_path",
                        "Checkout folder",
                        "The folder on this machine that holds the project's checkout. An \
                         agent session launched for the project runs there. It is set on \
                         each machine and stays on it.",
                    )
                },
            ],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Spec and decision (ADR-092): how work is tracked in every
        // database. The content of each is its title.
        //
        // Like `project`, none is slash-command-creatable: each is set up
        // deliberately, by the agent or through the entity surfaces.
        //
        // The status field of each carries the type's name (`spec_status`),
        // not `status`: a bare `status` reads as the task lifecycle to every
        // consumer that knows that name, and none of these is a unit of work.
        //
        // A spec's success criteria are its direct `checkbox` children
        // (ADR-092 §2), so there is no criteria field.
        SchemaNode {
            envelope: envelope("spec", "Spec"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                text_field(
                    "objective",
                    "Objective",
                    "What is being built, why, and for whom, in the requester's own terms, not \
                     a restatement of the title.",
                ),
                text_field(
                    "boundaries",
                    "Boundaries",
                    "What may always be done without asking, what needs sign-off first, and \
                     what must never be done.",
                ),
                closed_status_field(
                    "spec_status",
                    "Spec status",
                    enum_values(&SpecStatus::ALL, SpecStatus::as_str),
                    serde_json::json!(SpecStatus::default()),
                    "draft while being written; approved once the requester has confirmed it, \
                     which needs at least one checkbox child as a success criterion and is \
                     what lets its issues start; superseded once a newer spec \
                     replaces it, which locks its fields.",
                ),
            ],
            relationships: vec![
                relationship(
                    "issues",
                    CoreNodeType::Issue,
                    RelationshipCardinality::Many,
                    "spec",
                    RelationshipCardinality::Many,
                    "A spec's work is an issue, not a plain task: the issues that carry out \
                     this spec, linked directly so an issue's spec is one hop away. An issue \
                     may serve more than one spec.",
                ),
                relationship(
                    "decisions",
                    CoreNodeType::Decision,
                    RelationshipCardinality::Many,
                    "specs",
                    RelationshipCardinality::Many,
                    "Decisions that govern the work under this spec",
                ),
            ],
            title_template: None,
            properties_header_summary_template: None,
            // Reading a spec brings the decisions that govern it.
            context_paths: vec![RelationshipPath::from_names(["decisions"])],
        },
        // A decision's body is its children, so its status is its only field.
        SchemaNode {
            envelope: envelope("decision", "Decision"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![closed_status_field(
                "decision_status",
                "Decision status",
                enum_values(&DecisionStatus::ALL, DecisionStatus::as_str),
                serde_json::json!(DecisionStatus::default()),
                "proposed while under discussion, or agreed with no work filed yet; accepted \
                 once agreed with work outstanding (a linked task is not finished); in_effect \
                 once built or a rule in force; superseded once a newer decision replaces it, \
                 which locks it.",
            )],
            relationships: vec![relationship(
                "supersedes",
                CoreNodeType::Decision,
                RelationshipCardinality::Many,
                "superseded_by",
                RelationshipCardinality::Many,
                "The decisions this one replaces",
            )],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Text schema - plain text content (no extra fields)
        SchemaNode {
            envelope: envelope("text", "Text"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Date schema - daily note containers (no extra fields)
        SchemaNode {
            envelope: envelope("date", "Date"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Header schema - markdown headers (no extra fields)
        SchemaNode {
            envelope: envelope("header", "Header"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Code block schema - code with syntax highlighting (no extra fields)
        SchemaNode {
            envelope: envelope("code-block", "Code Block"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Quote block schema - blockquotes (no extra fields)
        SchemaNode {
            envelope: envelope("quote-block", "Quote Block"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Ordered list schema - numbered list items (no extra fields)
        SchemaNode {
            envelope: envelope("ordered-list", "Ordered List"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Horizontal line schema - thematic break (no extra fields)
        SchemaNode {
            envelope: envelope("horizontal-line", "Horizontal Line"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Table schema - GFM markdown table (no extra fields)
        SchemaNode {
            envelope: envelope("table", "Table"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Collection schema - hierarchical labels for organizing nodes
        SchemaNode {
            envelope: envelope("collection", "Collection"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![SchemaField {
                name: "description".to_string(),
                friendly_name: "Description".to_string(),
                field_type: crate::models::SchemaFieldType::Text,
                local_only: false,
                protection: SchemaProtectionLevel::Core,
                core_values: None,
                user_values: None,
                indexed: false,
                required: Some(false),
                extensible: None,
                default: None,
                description: Some("What the collection is for".to_string()),
                item_type: None,
                fields: None,
                item_fields: None,
                unique: None,
                unique_case_insensitive: None,
            }],
            relationships: vec![], // member_of is a native edge, not schema-defined
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Checkbox schema - pure content node with state encoded in content string
        SchemaNode {
            envelope: envelope("checkbox", "Checkbox"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // AI Chat (ADR-088): the abstract base of the chat family. Never
        // instantiated; every subtype inherits these fields in the `ai-chat` bucket.
        SchemaNode {
            envelope: envelope("ai-chat", "AI Chat"),
            extends: None,
            is_core: true,
            is_abstract: true,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                SchemaField {
                    name: "agent".to_string(),
                    friendly_name: "Agent".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: true,
                    required: Some(true),
                    extensible: None,
                    default: None,
                    description: Some("Who runs the conversation: nodespace, or a terminal harness (claude-code, codex, ...)".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "model".to_string(),
                    friendly_name: "Model".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: true,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("Model identifier used for this conversation, when known".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "summary".to_string(),
                    friendly_name: "Summary".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    // System field: written only by the terminal-session capture service (daemon `capture_service`), when a session ends.
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("Prose summary of the conversation".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "last_active".to_string(),
                    friendly_name: "Last active".to_string(),
                    field_type: crate::models::SchemaFieldType::Datetime,
                    local_only: false,
                    // System field: written only by the terminal-session capture service (daemon `capture_service`), when a session ends.
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: true,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("Timestamp of last activity".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
            ],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // AI Chat (native): a conversation run by NodeSpace's own agent loop, with
        // local inference or a compatible endpoint.
        SchemaNode {
            envelope: envelope("ai-chat-native", "AI Chat (Native)"),
            extends: Some("ai-chat".to_string()),
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                SchemaField {
                    name: "provider".to_string(),
                    friendly_name: "Provider".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: Some(enum_values(&AiChatProvider::ALL, AiChatProvider::as_str)),
                    user_values: Some(vec![]),
                    indexed: true,
                    required: Some(true),
                    extensible: Some(false),
                    default: Some(serde_json::json!(AiChatProvider::default())),
                    description: Some("Where this conversation's inference runs".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "turn_status".to_string(),
                    friendly_name: "Turn status".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: Some(enum_values(&AiChatTurnStatus::ALL, AiChatTurnStatus::as_str)),
                    user_values: Some(vec![]),
                    indexed: true,
                    required: Some(true),
                    extensible: Some(false),
                    default: Some(serde_json::json!(AiChatTurnStatus::default())),
                    description: Some("Inference turn state, daemon-owned".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "context_tokens".to_string(),
                    friendly_name: "Context tokens".to_string(),
                    field_type: crate::models::SchemaFieldType::Number,
                    local_only: false,
                    // System field: written only by the native chat engine; no writer exists yet, so no node holds a value.
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: Some(serde_json::json!(0)),
                    description: Some("Approximate token count of conversation context".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
            ],
            // The nodes a chat is bound to (ADR-090 §4). A pinned skill is
            // always a Stage-2 routing candidate in the chat; any other pinned
            // node is always in the turn's entity list. Any node can be
            // pinned, and one node can be pinned in many chats.
            relationships: vec![SchemaRelationship {
                name: nodespace_types::AI_CHAT_PINS.to_string(),
                target_type: None,
                direction: RelationshipDirection::Out,
                cardinality: RelationshipCardinality::Many,
                required: None,
                reverse_name: "pinned_in".to_string(),
                reverse_cardinality: RelationshipCardinality::Many,
                edge_fields: None,
                description: Some(
                    "Nodes this chat is bound to: a pinned skill is always offered, and any other pinned node is always in view"
                        .to_string(),
                ),
            }],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // AI Chat (terminal): an external coding agent in a terminal. It holds no
        // messages; capture records these fields and the base's `summary` when the
        // session ends. `session_id` (the harness's own id for the conversation)
        // and `transcript` never leave the machine.
        SchemaNode {
            envelope: envelope("ai-chat-pty", "AI Chat (Terminal)"),
            extends: Some("ai-chat".to_string()),
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                SchemaField {
                    name: "session_status".to_string(),
                    friendly_name: "Session status".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: Some(enum_values(&AiChatSessionStatus::ALL, AiChatSessionStatus::as_str)),
                    user_values: Some(vec![]),
                    indexed: true,
                    required: Some(true),
                    extensible: Some(false),
                    default: Some(serde_json::json!(AiChatSessionStatus::default())),
                    description: Some("Whether the terminal session is running".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "session_id".to_string(),
                    friendly_name: "Session id".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: true,
                    // System field: written only by the terminal-session capture service (daemon `capture_service`), when a session ends.
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("The agent's own id for the conversation, which its resume flag takes: names state on this machine, so it stays here".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "transcript".to_string(),
                    friendly_name: "Transcript".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: true,
                    // System field: written only by the terminal-session capture service (daemon `capture_service`), when a session ends.
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("Raw terminal scrollback: may hold secrets, tokens and absolute paths, so it stays on this machine".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "exit_code".to_string(),
                    friendly_name: "Exit code".to_string(),
                    field_type: crate::models::SchemaFieldType::Number,
                    local_only: false,
                    // System field: written only by the terminal-session capture service (daemon `capture_service`), when a session ends.
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("Exit code of the terminal session's process, once it has ended".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
            ],
            // The nodes the session wrote, recorded when it ends: one edge per
            // node, saying whether the session created it or changed it.
            relationships: vec![SchemaRelationship {
                name: nodespace_types::AI_CHAT_WROTE.to_string(),
                target_type: None,
                direction: RelationshipDirection::Out,
                cardinality: RelationshipCardinality::Many,
                required: None,
                reverse_name: "written_by".to_string(),
                reverse_cardinality: RelationshipCardinality::Many,
                edge_fields: Some(vec![EdgeField {
                    name: nodespace_types::AI_CHAT_PTY_WROTE_ACTION.to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    core_values: Some(vec![
                        EnumValue {
                            value: nodespace_types::AI_CHAT_PTY_WROTE_CREATED.to_string(),
                            label: "Created".to_string(),
                            maps_to: None,
                        },
                        EnumValue {
                            value: nodespace_types::AI_CHAT_PTY_WROTE_CHANGED.to_string(),
                            label: "Changed".to_string(),
                            maps_to: None,
                        },
                    ]),
                    indexed: None,
                    required: Some(true),
                    default: None,
                    target_type: None,
                    description: Some(
                        "Whether the session created the node or changed one that already existed"
                            .to_string(),
                    ),
                }]),
                description: Some("Nodes the session created or changed".to_string()),
            }],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // AI Chat (ACP): a conversation with an external agent driven over the
        // Agent Client Protocol. Its messages are `ai-chat-message` children.
        // `session_id` (the agent's own id for the session) never leaves the
        // machine. Its `project` link names the software project whose
        // checkout every session of the chat runs in, so a reopened session
        // runs where it ran. Its `task` link names the task every session of
        // the chat works on.
        SchemaNode {
            envelope: envelope("ai-chat-acp", "AI Chat (ACP)"),
            extends: Some("ai-chat".to_string()),
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                SchemaField {
                    name: "session_status".to_string(),
                    friendly_name: "Session status".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: Some(enum_values(&AiChatSessionStatus::ALL, AiChatSessionStatus::as_str)),
                    user_values: Some(vec![]),
                    indexed: true,
                    required: Some(true),
                    extensible: Some(false),
                    default: Some(serde_json::json!(AiChatSessionStatus::default())),
                    description: Some("Whether the agent session is running".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "session_id".to_string(),
                    friendly_name: "Session id".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: true,
                    // System field: written only by the ACP session writer in the daemon.
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("The agent's own id for the session, which its resume call takes: names state on this machine, so it stays here".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
            ],
            relationships: vec![SchemaRelationship {
                name: nodespace_types::AI_CHAT_ACP_PROJECT.to_string(),
                target_type: Some("software-project".to_string()),
                direction: RelationshipDirection::Out,
                cardinality: RelationshipCardinality::One,
                required: None,
                reverse_name: "acp_chats".to_string(),
                reverse_cardinality: RelationshipCardinality::Many,
                edge_fields: None,
                description: Some(
                    "The software project whose checkout this chat's sessions run in".to_string(),
                ),
            },
            SchemaRelationship {
                name: nodespace_types::AI_CHAT_ACP_TASK.to_string(),
                target_type: Some("task".to_string()),
                direction: RelationshipDirection::Out,
                cardinality: RelationshipCardinality::One,
                required: None,
                reverse_name: "acp_chats".to_string(),
                reverse_cardinality: RelationshipCardinality::Many,
                edge_fields: None,
                description: Some(
                    "The task this chat's sessions work on, named in every session's context"
                        .to_string(),
                ),
            }],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // AI chat message (ADR-088 §3): one message of a native or ACP chat, a
        // child of its chat in conversation order. An ACP chat records one
        // message per part of the agent's turn (`part_kind`, `tool_*`). Its
        // text is its content. What it wrote, looked up or asked to delete is
        // on edges, so the graph sees it.
        SchemaNode {
            envelope: envelope("ai-chat-message", "AI Chat Message"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                SchemaField {
                    name: "role".to_string(),
                    friendly_name: "Role".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: Some(enum_values(&AiChatMessageRole::ALL, AiChatMessageRole::as_str)),
                    user_values: Some(vec![]),
                    indexed: true,
                    required: Some(true),
                    extensible: Some(false),
                    default: Some(serde_json::json!(AiChatMessageRole::default())),
                    description: Some("Who sent the message".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "timestamp".to_string(),
                    friendly_name: "Timestamp".to_string(),
                    field_type: crate::models::SchemaFieldType::Datetime,
                    local_only: false,
                    // Core, not system: the app writes a user's own message, `timestamp` included.
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("When the message was sent".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "reasoning".to_string(),
                    friendly_name: "Reasoning".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    // System field: written only by the chat message appender (daemon `chat_messages::append_message`).
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("The model's chain-of-thought toward an assistant message".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "outcome".to_string(),
                    friendly_name: "Outcome".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: false,
                    // System field: written only by the chat message appender (daemon `chat_messages::append_message`).
                    protection: SchemaProtectionLevel::System,
                    core_values: Some(enum_values(&AiChatTurnOutcome::ALL, AiChatTurnOutcome::as_str)),
                    user_values: Some(vec![]),
                    indexed: false,
                    required: Some(false),
                    extensible: Some(false),
                    default: None,
                    description: Some("How the turn that produced an assistant message ended".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "options".to_string(),
                    friendly_name: "Options".to_string(),
                    field_type: crate::models::SchemaFieldType::Array,
                    local_only: false,
                    // System field: written only by the chat message appender (daemon `chat_messages::append_message`).
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("The choices offered with a clarifying question; the question is the content".to_string()),
                    item_type: Some(crate::models::SchemaFieldType::Text),
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "part_kind".to_string(),
                    friendly_name: "Part kind".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: false,
                    // System field: written only by the chat card service (daemon `chat_card`) for a confirmation card; the ACP chat engine will write the other parts.
                    protection: SchemaProtectionLevel::System,
                    core_values: Some(enum_values(&AiChatPartKind::ALL, AiChatPartKind::as_str)),
                    user_values: Some(vec![]),
                    indexed: false,
                    required: Some(false),
                    extensible: Some(false),
                    default: None,
                    description: Some("Which part of an agent's turn an ACP chat message is; absent on a whole message".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "tool_call_id".to_string(),
                    friendly_name: "Tool call id".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    // System field: written only by the ACP session writer in the daemon.
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("The agent's id for the tool call a message records".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "tool_title".to_string(),
                    friendly_name: "Tool title".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    // System field: written only by the ACP session writer in the daemon.
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("The tool call's title as the agent gave it".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "tool_kind".to_string(),
                    friendly_name: "Tool kind".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: false,
                    // System field: written only by the ACP session writer in the daemon.
                    protection: SchemaProtectionLevel::System,
                    core_values: Some(enum_values(&AiChatToolKind::ALL, AiChatToolKind::as_str)),
                    user_values: Some(vec![]),
                    indexed: false,
                    required: Some(false),
                    extensible: Some(false),
                    default: None,
                    description: Some("What kind of work the tool call does".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "tool_status".to_string(),
                    friendly_name: "Tool status".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: false,
                    // System field: written only by the ACP session writer in the daemon.
                    protection: SchemaProtectionLevel::System,
                    core_values: Some(enum_values(&AiChatToolStatus::ALL, AiChatToolStatus::as_str)),
                    user_values: Some(vec![]),
                    indexed: false,
                    required: Some(false),
                    extensible: Some(false),
                    default: None,
                    description: Some("Where the tool call stands".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "confirmation_id".to_string(),
                    friendly_name: "Confirmation id".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: true,
                    // System field: written only by the chat card service (daemon `chat_card`).
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("The id of the question a confirmation part records; it stays on this device".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "confirmation_digest".to_string(),
                    friendly_name: "Confirmation digest".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: true,
                    // System field: written only by the chat card service (daemon `chat_card`).
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("The daemon's digest of what the question showed; an answer carries it back; it stays on this device".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "confirmation_status".to_string(),
                    friendly_name: "Confirmation status".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: false,
                    // System field: written only by the chat card service (daemon `chat_card`), when a confirmation is answered.
                    protection: SchemaProtectionLevel::System,
                    core_values: Some(enum_values(&AiChatConfirmationStatus::ALL, AiChatConfirmationStatus::as_str)),
                    user_values: Some(vec![]),
                    indexed: false,
                    required: Some(false),
                    extensible: Some(false),
                    default: None,
                    description: Some("How the question stands".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "confirmation_arguments".to_string(),
                    friendly_name: "Confirmation arguments".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    // System field: written only by the chat card service (daemon `chat_card`).
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("The call's arguments as JSON text, whole".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "confirmation_credentials".to_string(),
                    friendly_name: "Confirmation credentials".to_string(),
                    field_type: crate::models::SchemaFieldType::Array,
                    local_only: false,
                    // System field: written only by the chat card service (daemon `chat_card`).
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("The credential references the call uses, one per entry; references only, never a value".to_string()),
                    item_type: Some(crate::models::SchemaFieldType::Text),
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
            ],
            relationships: vec![
                SchemaRelationship {
                    name: nodespace_types::AI_CHAT_WROTE.to_string(),
                    target_type: None,
                    direction: RelationshipDirection::Out,
                    cardinality: RelationshipCardinality::Many,
                    required: None,
                    reverse_name: "written_by".to_string(),
                    reverse_cardinality: RelationshipCardinality::Many,
                    edge_fields: Some(vec![
                        EdgeField {
                            name: "writes".to_string(),
                            field_type: crate::models::SchemaFieldType::Array,
                            core_values: None,
                            indexed: None,
                            required: Some(true),
                            default: None,
                            target_type: None,
                            description: Some("Each write the message made to the node, in call order: its tool, summary, canonical_args and the edges it replaced".to_string()),
                        },
                    ]),
                    description: Some("Nodes the message's turn wrote".to_string()),
                },
                SchemaRelationship {
                    name: nodespace_types::AI_CHAT_RESOLVED.to_string(),
                    target_type: None,
                    direction: RelationshipDirection::Out,
                    cardinality: RelationshipCardinality::Many,
                    required: None,
                    reverse_name: "resolved_by".to_string(),
                    reverse_cardinality: RelationshipCardinality::Many,
                    edge_fields: Some(vec![
                        EdgeField {
                            name: "tool".to_string(),
                            field_type: crate::models::SchemaFieldType::Text,
                            core_values: None,
                            indexed: None,
                            required: Some(true),
                            default: None,
                            target_type: None,
                            description: Some("The read tool that surfaced the node".to_string()),
                        },
                    ]),
                    description: Some("Nodes the message's turn looked up".to_string()),
                },
                SchemaRelationship {
                    name: nodespace_types::AI_CHAT_PENDING_DELETE.to_string(),
                    target_type: None,
                    direction: RelationshipDirection::Out,
                    cardinality: RelationshipCardinality::Many,
                    required: None,
                    reverse_name: "pending_delete_of".to_string(),
                    reverse_cardinality: RelationshipCardinality::Many,
                    edge_fields: Some(vec![
                        EdgeField {
                            name: "version".to_string(),
                            field_type: crate::models::SchemaFieldType::Number,
                            core_values: None,
                            indexed: None,
                            required: Some(true),
                            default: None,
                            target_type: None,
                            description: Some("The node's version when the delete was proposed".to_string()),
                        },
                        EdgeField {
                            name: "descendant_count".to_string(),
                            field_type: crate::models::SchemaFieldType::Number,
                            core_values: None,
                            indexed: None,
                            required: Some(true),
                            default: None,
                            target_type: None,
                            description: Some("How many nodes beneath it the delete was shown to remove".to_string()),
                        },
                    ]),
                    description: Some("Nodes the message asked to delete, held until the user answers".to_string()),
                },
            ],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Comment: a comment on a node, through its one `comment_on` edge, or
        // a reply to a comment on a node, through its one `reply_to` edge,
        // never both; seen only through the node. Its text is its content.
        // Both edges are written only by the comment operations, and a
        // `comment_on` edge is moved only by a merge.
        SchemaNode {
            envelope: envelope("comment", "Comment"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![],
            relationships: vec![
            SchemaRelationship {
                name: nodespace_types::COMMENT_ON.to_string(),
                target_type: None,
                direction: RelationshipDirection::Out,
                cardinality: RelationshipCardinality::One,
                required: Some(false),
                reverse_name: "commented_by".to_string(),
                reverse_cardinality: RelationshipCardinality::Many,
                edge_fields: Some(vec![
                        EdgeField {
                            name: "start".to_string(),
                            field_type: crate::models::SchemaFieldType::Number,
                            core_values: None,
                            indexed: None,
                            required: Some(false),
                            default: None,
                            target_type: None,
                            description: Some("Where the commented range starts in the node's displayed text, in UTF-16 code units; absent for a comment on the whole node".to_string()),
                        },
                        EdgeField {
                            name: "end".to_string(),
                            field_type: crate::models::SchemaFieldType::Number,
                            core_values: None,
                            indexed: None,
                            required: Some(false),
                            default: None,
                            target_type: None,
                            description: Some("Where the commented range ends in the node's displayed text, in UTF-16 code units; absent for a comment on the whole node".to_string()),
                        },
                        EdgeField {
                            name: "quote".to_string(),
                            field_type: crate::models::SchemaFieldType::Text,
                            core_values: None,
                            indexed: None,
                            required: Some(false),
                            default: None,
                            target_type: None,
                            description: Some("The displayed text the range covered when the comment was made; absent for a comment on the whole node".to_string()),
                        },
                ]),
                description: Some("The node the comment is on".to_string()),
            },
            SchemaRelationship {
                name: nodespace_types::REPLY_TO.to_string(),
                target_type: Some("comment".to_string()),
                direction: RelationshipDirection::Out,
                cardinality: RelationshipCardinality::One,
                required: Some(false),
                reverse_name: "replied_by".to_string(),
                reverse_cardinality: RelationshipCardinality::Many,
                edge_fields: None,
                description: Some("The comment on a node this comment replies to".to_string()),
            },
            ],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Query schema - saved query definitions
        SchemaNode {
            envelope: envelope("query", "Query"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                SchemaField {
                    name: "target_type".to_string(),
                    friendly_name: "Target type".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: true,
                    required: Some(true),
                    extensible: None,
                    default: Some(serde_json::json!("*")),
                    description: Some("Target node type to query (* for all)".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "filters".to_string(),
                    friendly_name: "Filters".to_string(),
                    field_type: crate::models::SchemaFieldType::Array,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(true),
                    extensible: None,
                    default: Some(serde_json::json!([])),
                    description: Some("Filter conditions array".to_string()),
                    item_type: Some(crate::models::SchemaFieldType::Object),
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "sorting".to_string(),
                    friendly_name: "Sorting".to_string(),
                    field_type: crate::models::SchemaFieldType::Array,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("Sorting configuration array".to_string()),
                    item_type: Some(crate::models::SchemaFieldType::Object),
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "limit".to_string(),
                    friendly_name: "Result limit".to_string(),
                    field_type: crate::models::SchemaFieldType::Number,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: Some(serde_json::json!(50)),
                    description: Some("Result limit".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "generated_by".to_string(),
                    friendly_name: "Generated by".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: Some(vec![
                        EnumValue::new("ai".to_string(), "AI Generated".to_string()),
                        EnumValue::new("user".to_string(), "User Created".to_string()),
                    ]),
                    user_values: Some(vec![]),
                    indexed: true,
                    required: Some(true),
                    extensible: Some(false),
                    default: Some(serde_json::json!("user")),
                    description: Some("Who created the query".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "generator_context".to_string(),
                    friendly_name: "Generator context".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: true,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("Parent chat ID for AI-generated queries".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "execution_count".to_string(),
                    friendly_name: "Execution count".to_string(),
                    field_type: crate::models::SchemaFieldType::Number,
                    local_only: false,
                    // System field: written only by the query runner; no writer exists yet, so no node holds a value.
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: Some(serde_json::json!(0)),
                    description: Some("Number of times query has been executed".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "last_executed".to_string(),
                    friendly_name: "Last executed".to_string(),
                    field_type: crate::models::SchemaFieldType::Datetime,
                    local_only: false,
                    // System field: written only by the query runner; no writer exists yet, so no node holds a value.
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("Timestamp of last execution".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "view_config".to_string(),
                    friendly_name: "View configuration".to_string(),
                    field_type: crate::models::SchemaFieldType::Object,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some(
                        "How the query renders: lastView (list, table or kanban) and \
                         kanban.groupBy"
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
            ],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Person schema — identity primitive (first_name, last_name, email).
        // A convergence collision on `email` is journaled as a
        // `UniqueFieldCollision` conflict record (ADR-068), not stored as a
        // property on the node. Display identity is composed by
        // title_template below, the single place the first/last composition
        // rule lives.
        SchemaNode {
            envelope: envelope("person", "Person"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                SchemaField {
                    name: "first_name".to_string(),
                    friendly_name: "First name".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: true,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some(
                        "First name; optional — a person may exist before a name is set"
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "last_name".to_string(),
                    friendly_name: "Last name".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: true,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some(
                        "Last name; optional — a person may exist before a name is set".to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "email".to_string(),
                    friendly_name: "Email".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: true,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("Email address (optional)".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    // Email is a claim, not an identity key: flagged unique so the
                    // UI can suggest an existing match pre-commit, never to reject
                    // a write. Case-insensitive because casing does not distinguish
                    // two otherwise-identical claims.
                    unique: Some(true),
                    unique_case_insensitive: Some(true),
                },
            ],
            // A person has many tasks; the inverse (a task's single assignee)
            // is derived from this declaration, so `task` needs no entry of
            // its own. Mirrors project's `tasks` relationship below.
            relationships: vec![
                SchemaRelationship {
                    name: "tasks".to_string(),
                    target_type: Some("task".to_string()),
                    direction: RelationshipDirection::Out,
                    cardinality: RelationshipCardinality::Many,
                    required: None,
                    reverse_name: "assignee".to_string(),
                    reverse_cardinality: RelationshipCardinality::One,
                    edge_fields: None,
                    description: Some("Tasks assigned to this person".to_string()),
                },
            ],
            // Whitespace-collapse + trim in interpolate_title_template_with_schema
            // degrades this correctly when one or both fields are empty: one absent
            // field yields just the other; both absent yields "".
            title_template: Some("{first_name} {last_name}".to_string()),
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Agent Guidance schema — unconditional, always-on base system-prompt
        // sections (identity, tool strategy, formatting rules, etc.), assembled
        // by PromptAssembler on every turn. Distinct from `skill`: skill nodes
        // are discovered on demand via search_skills and require a `use_for`
        // for semantic matching; agent-guidance nodes carry no discovery
        // metadata and are simply fetched by type. Supersedes the `prompt`
        // schema (ADR-057), which shipped with this same empty shape but no
        // name that described what it was for.
        SchemaNode {
            envelope: envelope("agent-guidance", "Agent Guidance"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Skill schema for agent skill definitions (ADR-030)
        SchemaNode {
            envelope: envelope("skill", "Skill"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                SchemaField {
                    name: "use_for".to_string(),
                    friendly_name: "What it's for".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: true,
                    required: Some(true),
                    extensible: None,
                    default: None,
                    description: Some(
                        "The requests this skill should handle, worded the way someone \
                         would ask. Short and specific."
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "not_for".to_string(),
                    friendly_name: "What it's NOT for".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some(
                        "Requests that sound similar but belong to another skill.".to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "tool_whitelist".to_string(),
                    friendly_name: "Tool whitelist".to_string(),
                    field_type: crate::models::SchemaFieldType::Array,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(true),
                    extensible: None,
                    default: Some(serde_json::json!([])),
                    description: Some("Tools available when this skill is active".to_string()),
                    item_type: Some(crate::models::SchemaFieldType::Text),
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "max_iterations".to_string(),
                    friendly_name: "Max iterations".to_string(),
                    field_type: crate::models::SchemaFieldType::Number,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: Some(serde_json::json!(
                        crate::models::DEFAULT_SKILL_MAX_ITERATIONS
                    )),
                    description: Some("Maximum ReAct loop iterations for this skill".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                closed_status_field(
                    "role",
                    "Role",
                    enum_values(&crate::models::SkillRole::ALL, crate::models::SkillRole::as_str),
                    serde_json::json!(crate::models::SkillRole::default().as_str()),
                    "tool: a capability the agent finds for a request. procedure: a way of \
                     working a record through its stages, handed over with the records it \
                     governs; skill search ranks it in its own lane and never lets it lead a \
                     request ahead of a tool skill.",
                ),
            ],
            // The schemas a skill is about are edges to those schema nodes,
            // not a list of ids on the skill. Skill search reads them to
            // choose which schemas' definitions a matched skill carries.
            // Many/Many and optional: most skills are general and link to
            // nothing, and one schema can have several skills.
            relationships: vec![
                SchemaRelationship {
                    name: crate::models::SKILL_APPLIES_TO.to_string(),
                    target_type: Some(crate::models::CoreNodeType::Schema.as_str().to_string()),
                    direction: RelationshipDirection::Out,
                    cardinality: RelationshipCardinality::Many,
                    required: None,
                    reverse_name: "skills".to_string(),
                    reverse_cardinality: RelationshipCardinality::Many,
                    // The mark that offers the skill for the linked type
                    // (nodespace://915b668f-932b-488b-bb2f-9f37a2b910f7).
                    // Unmarked, the link only says what the skill works on.
                    edge_fields: Some(vec![EdgeField {
                        name: crate::models::SKILL_APPLIES_TO_OFFERED.to_string(),
                        field_type: crate::models::SchemaFieldType::Boolean,
                        core_values: None,
                        indexed: None,
                        required: Some(false),
                        default: Some(serde_json::json!(false)),
                        target_type: None,
                        description: Some(
                            "Offer the skill when a request brings this type, or a subtype of \
                             it, into play, even when the skill's own text does not match the \
                             request"
                                .to_string(),
                        ),
                    }]),
                    description: Some(
                        "Schemas this skill is about; a matched skill carries their definitions"
                            .to_string(),
                    ),
                },
                // Hands the skill over with a node: a read of that node
                // returns it (ADR-094 §3). No target type, since a skill can
                // be attached to a node of any type. It says nothing about
                // which types the skill's operations concern; that is
                // `applies_to`.
                SchemaRelationship {
                    name: crate::models::SKILL_ATTACHED_TO.to_string(),
                    target_type: None,
                    direction: RelationshipDirection::Out,
                    cardinality: RelationshipCardinality::Many,
                    required: None,
                    reverse_name: crate::models::SKILL_ATTACHED_SKILLS.to_string(),
                    reverse_cardinality: RelationshipCardinality::Many,
                    edge_fields: None,
                    description: Some(
                        "Nodes this skill is handed over with; reading one returns the skill"
                            .to_string(),
                    ),
                },
                // A project's own skill takes the place of the shipped one it
                // was written to supersede, within its `scope`. One at most,
                // and never a chain: the write path refuses a replaced skill
                // that replaces another, and a replacement of a replacement.
                SchemaRelationship {
                    name: crate::models::SKILL_REPLACES.to_string(),
                    target_type: Some(crate::models::SKILL_NODE_TYPE.to_string()),
                    direction: RelationshipDirection::Out,
                    cardinality: RelationshipCardinality::One,
                    required: None,
                    reverse_name: crate::models::SKILL_REPLACED_BY.to_string(),
                    reverse_cardinality: RelationshipCardinality::Many,
                    edge_fields: None,
                    description: Some(
                        "The skill this one takes the place of, for reads within its scope"
                            .to_string(),
                    ),
                },
                // Where `replaces` takes effect: a read whose context reaches
                // one of these nodes, or a list or search given one. No
                // target type, so a project of any type can be a scope.
                SchemaRelationship {
                    name: crate::models::SKILL_SCOPE.to_string(),
                    target_type: None,
                    direction: RelationshipDirection::Out,
                    cardinality: RelationshipCardinality::Many,
                    required: None,
                    reverse_name: crate::models::SKILL_SCOPED_SKILLS.to_string(),
                    reverse_cardinality: RelationshipCardinality::Many,
                    edge_fields: None,
                    description: Some(
                        "Nodes, such as a project, within which this skill replaces the one it \
                         names"
                            .to_string(),
                    ),
                },
            ],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Play schema — a workflow definition node (`playbook-system.md`,
        // "Built-in Node Types"). The engine queries these by type at startup
        // and on every play mutation.
        //
        // `rules` is the play's rule array. It is NOT validated by the schema's
        // generic machinery: `create_node`/`update_node` call
        // `validate_play_rules` separately, which parses each rule's trigger,
        // conditions and actions. The field is declared here so a play node has
        // a real, inspectable type like every other core node — not to move
        // rule validation into the schema layer.
        //
        // Deliberately no `log`/`playbook_log` schema alongside this one:
        // `create_or_update_log_node` writes nine properties today, and
        // declaring them would switch on required-field and enum enforcement
        // over a surface that has never had it. ADR-076 records what that costs
        // when the declared vocabulary and the writing code have drifted
        // (`ai-chat.status`, 16 broken tests). Tracked separately.
        SchemaNode {
            envelope: envelope("play", "Play"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                SchemaField {
                    name: "rules".to_string(),
                    friendly_name: "Rules".to_string(),
                    field_type: crate::models::SchemaFieldType::Array,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    // Not `required`: a play node is created before its rules
                    // are filled in by some flows, and `validate_play_rules`
                    // is what enforces rule shape either way.
                    required: Some(false),
                    extensible: None,
                    default: Some(serde_json::json!([])),
                    description: Some(
                        "Rule definitions: each a trigger, conditions and actions".to_string(),
                    ),
                    item_type: Some(crate::models::SchemaFieldType::Object),
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "description".to_string(),
                    friendly_name: "Description".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: true,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("What this play automates, in one line".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                // The user's switch (ADR-087 §5). Only a user or an agent
                // changes it; the engine records its own verdicts in the
                // suspension fields below and never touches this one.
                SchemaField {
                    name: "enabled".to_string(),
                    friendly_name: "Enabled".to_string(),
                    field_type: crate::models::SchemaFieldType::Boolean,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: Some(serde_json::json!(true)),
                    description: Some(
                        "The user's on/off switch. The engine never changes it"
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                // The engine's suspension: a fact about this device's run, so
                // the three fields are system-owned and stay on the machine.
                SchemaField {
                    name: "suspended_reason".to_string(),
                    friendly_name: "Suspended reason".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    local_only: true,
                    // System field: written only by the playbook engine (`NodeService::record_play_suspension`).
                    protection: SchemaProtectionLevel::System,
                    core_values: Some(enum_values(
                        &crate::models::PlaySuspensionReason::ALL,
                        crate::models::PlaySuspensionReason::as_str,
                    )),
                    user_values: Some(vec![]),
                    indexed: false,
                    required: Some(false),
                    extensible: Some(false),
                    default: None,
                    description: Some(
                        "Why the engine took the play out of service on this device"
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "suspended_message".to_string(),
                    friendly_name: "Suspended message".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: true,
                    // System field: written only by the playbook engine (`NodeService::record_play_suspension`).
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some(
                        "The diagnostic the suspension was logged with"
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "suspended_at".to_string(),
                    friendly_name: "Suspended at".to_string(),
                    field_type: crate::models::SchemaFieldType::Datetime,
                    local_only: true,
                    // System field: written only by the playbook engine (`NodeService::record_play_suspension`).
                    protection: SchemaProtectionLevel::System,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some(
                        "When the engine suspended the play on this device"
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
            ],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Database Settings schema — the singleton anchor for the database's
        // own settings (ADR-095) and for the owner `has_role` edge (person →
        // this node). Every setting the daemon acts on is a field here, read
        // and written in the database a request is routed to. All fields live
        // in this base bucket, so they stay in place when the singleton is
        // retyped to a subtype (ADR-078, ADR-083 §2).
        SchemaNode {
            envelope: envelope("database-settings", "Database Settings"),
            extends: None,
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                SchemaField {
                    name: REQUIRED_EXTENSIONS_FIELD.to_string(),
                    friendly_name: "Required extensions".to_string(),
                    field_type: crate::models::SchemaFieldType::Array,
                    description: Some(
                        "Ids of the extensions a reader needs in order to read this database \
                         correctly. Empty by default. Core assigns no meaning to any entry; it \
                         refuses to open a database that lists an extension it does not support."
                            .to_string(),
                    ),
                    item_type: Some(crate::models::SchemaFieldType::Text),
                    default: Some(serde_json::json!([])),
                    ..settings_field()
                },
                SchemaField {
                    name: "capture_enabled".to_string(),
                    friendly_name: "Capture sessions".to_string(),
                    field_type: crate::models::SchemaFieldType::Boolean,
                    default: Some(serde_json::json!(false)),
                    description: Some(
                        "Whether a finished terminal session is saved to its chat node."
                            .to_string(),
                    ),
                    ..settings_field()
                },
                SchemaField {
                    name: "capture_content".to_string(),
                    friendly_name: "Capture content".to_string(),
                    field_type: crate::models::SchemaFieldType::Enum,
                    core_values: Some(enum_values(&CaptureContent::ALL, CaptureContent::as_str)),
                    default: Some(serde_json::json!(CaptureContent::MetadataOnly.as_str())),
                    description: Some("How much of a captured session is saved.".to_string()),
                    ..settings_field()
                },
                SchemaField {
                    name: "providers".to_string(),
                    friendly_name: "Providers".to_string(),
                    field_type: crate::models::SchemaFieldType::Array,
                    item_type: Some(crate::models::SchemaFieldType::Object),
                    item_fields: Some(vec![
                        provider_field(
                            "id",
                            "Id",
                            "A UUID. Chats refer to the provider as `openai-compat:<id>`.",
                            true,
                        ),
                        provider_field("name", "Name", "Display name in the model selector.", true),
                        provider_field(
                            "base_url",
                            "Base URL",
                            "Requests go to `<base_url>/chat/completions`.",
                            true,
                        ),
                        provider_field(
                            "api_key",
                            "API key",
                            "Sent as a bearer token. Empty when the endpoint needs none.",
                            false,
                        ),
                        provider_field(
                            "model",
                            "Model",
                            "The `model` field sent to the endpoint.",
                            false,
                        ),
                        SchemaField {
                            name: "routing_ok".to_string(),
                            friendly_name: "Routing verdicts".to_string(),
                            field_type: crate::models::SchemaFieldType::Object,
                            description: Some(
                                "The routing probe's verdict per served model. Dropped when the \
                                 endpoint or model changes."
                                    .to_string(),
                            ),
                            ..settings_field()
                        },
                    ]),
                    default: Some(serde_json::json!([])),
                    description: Some(
                        "The OpenAI-compatible providers this database has configured."
                            .to_string(),
                    ),
                    ..settings_field()
                },
            ],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Tool (ADR-086 §12): the abstract base of the tool family, a
        // searchable registry of what the agent can call. Never instantiated;
        // every subtype inherits these fields in the `tool` bucket, and the
        // subtype says where the tool comes from. Content is the tool's name.
        // The parameter schema is a JSON Schema document with its own
        // validator (`ToolNodeBehavior`), so it is an open object here.
        SchemaNode {
            envelope: envelope("tool", "Tool"),
            extends: None,
            is_core: true,
            is_abstract: true,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                SchemaField {
                    name: "description".to_string(),
                    friendly_name: "Description".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some(
                        "What the tool does; embedded with its name for discovery".to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "parameter_schema".to_string(),
                    friendly_name: "Parameter schema".to_string(),
                    field_type: crate::models::SchemaFieldType::Object,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some("JSON Schema for the parameters the tool takes".to_string()),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "enabled".to_string(),
                    friendly_name: "Enabled".to_string(),
                    field_type: crate::models::SchemaFieldType::Boolean,
                    local_only: true,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    // Off unless stated: a tool that is not native is
                    // offered only once someone has enabled it.
                    default: Some(serde_json::json!(false)),
                    description: Some(
                        "Whether the tool may be offered to the model; absent means off; a native \
                         tool always is. Declared local-only"
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    local_only: true,
                    ..remote_tool_field(
                        "approved_binding",
                        "Approved binding",
                        crate::models::SchemaFieldType::Text,
                        "The device approval tag: a keyed MAC, under a key kept on this device, over the tool's id, name, \
                         description and binding (every subtype field and the parameter schema). A tool is offered \
                         only while the tag verifies. Declared local-only",
                    )
                },
            ],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Tool (native): one of NodeSpace's built-in tools, run by a Rust
        // handler. Always trusted.
        SchemaNode {
            envelope: envelope("tool-native", "Tool (Native)"),
            extends: Some("tool".to_string()),
            is_core: true,
            is_abstract: false,
            children: Default::default(),
            parent: Default::default(),
            schema_version: 1,
            custom_fields: Vec::new(),
            fields: vec![
                SchemaField {
                    name: "handler".to_string(),
                    friendly_name: "Handler".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: true,
                    required: Some(true),
                    extensible: None,
                    default: None,
                    description: Some(
                        "Stable key resolving to the handler that runs the tool".to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
                SchemaField {
                    name: "cli_command".to_string(),
                    friendly_name: "CLI command".to_string(),
                    field_type: crate::models::SchemaFieldType::Text,
                    local_only: false,
                    protection: SchemaProtectionLevel::Core,
                    core_values: None,
                    user_values: None,
                    indexed: false,
                    required: Some(false),
                    extensible: None,
                    default: None,
                    description: Some(
                        "The `nodespace` command and subcommand that does what the tool does; unset when there is none"
                            .to_string(),
                    ),
                    item_type: None,
                    fields: None,
                    item_fields: None,
                    unique: None,
                    unique_case_insensitive: None,
                },
            ],
            relationships: vec![],
            title_template: None,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        },
        // Tool (MCP): a tool on an MCP server, reached over stdio or http.
        // One node per tool; the server fields repeat on each.
        remote_tool_schema(
            envelope("tool-mcp", "Tool (MCP)"),
            vec![
                remote_tool_enum(
                    "transport",
                    "Transport",
                    &[("stdio", "Stdio"), ("http", "HTTP")],
                    None,
                    "How the server is reached: a program NodeSpace starts (stdio) or a URL (http). Required before the tool is enabled",
                ),
                remote_tool_field("command", "Command", crate::models::SchemaFieldType::Text, "stdio: the executable, a bare name or an absolute path with no `..` segment, with no arguments and no shell syntax; the executor must put `--` before any model-supplied value"),
                remote_tool_text_list("args", "Arguments", "stdio: one argument per item, passed without a shell"),
                remote_tool_field("url", "URL", crate::models::SchemaFieldType::Text, "http: the server URL; https, or http only for a loopback host"),
                remote_tool_field("remote_tool_name", "Remote tool name", crate::models::SchemaFieldType::Text, "The tool's name on the server, which may differ from this node's name. Required before the tool is enabled"),
                remote_tool_pair_list("env", "Environment", ("secret", "Secret", "A credential reference, `keychain:<name>` or `env:<NAME>`, checked as a name only"), "stdio: environment variables for the server, each valued from a credential reference"),
                remote_tool_auth(&[("none", "None"), ("bearer", "Bearer token"), ("header", "Custom header")], "http: how the call authenticates; the credential is a reference"),
                remote_tool_timeout(),
            ],
        ),
        // Tool (REST): an HTTP endpoint.
        remote_tool_schema(
            envelope("tool-rest", "Tool (REST)"),
            vec![
                remote_tool_enum(
                    "method",
                    "Method",
                    &[("GET", "GET"), ("POST", "POST"), ("PUT", "PUT"), ("PATCH", "PATCH"), ("DELETE", "DELETE")],
                    None,
                    "The HTTP method. Required before the tool is enabled",
                ),
                remote_tool_field("url_template", "URL template", crate::models::SchemaFieldType::Text, "The absolute URL, starting with a literal http:// or https:// (http only for a loopback host). `{name}` placeholders may appear only after the host and port, and each names a property of the parameter schema; the executor must percent-encode each value it puts in one. Required before the tool is enabled"),
                remote_tool_text_list("query_params", "Query parameters", "The arguments sent as query parameters, each a property of the parameter schema"),
                remote_tool_enum(
                    "body",
                    "Body",
                    &[("none", "None"), ("json", "JSON")],
                    Some(serde_json::json!("none")),
                    "none sends no body; json sends the arguments not used in the URL or query as a JSON object. Not for GET",
                ),
                remote_tool_pair_list("headers", "Headers", ("value", "Value", "A fixed, non-secret value"), "Static headers; a credential goes in the authentication field"),
                remote_tool_auth(&[("none", "None"), ("bearer", "Bearer token"), ("basic", "Basic"), ("header", "Custom header")], "How the call authenticates; the credential is a reference"),
                remote_tool_timeout(),
                remote_tool_cap("max_response_bytes", "Maximum response (bytes)", "response"),
            ],
        ),
        // Tool (CLI): a command-line program run without a shell.
        remote_tool_schema(
            envelope("tool-cli", "Tool (CLI)"),
            vec![
                remote_tool_field("program", "Program", crate::models::SchemaFieldType::Text, "The executable: a bare name or an absolute path with no `..` segment, never a shell line, a relative path or an option. An interpreter such as sh is accepted: the device approval and the confirmation before a call are the guards, and an executor must put `--` before any model-supplied value. Required before the tool is enabled"),
                remote_tool_text_list("args", "Arguments", "One argument per item: a literal, or exactly one `{name}` placeholder naming a property of the parameter schema"),
                remote_tool_pair_list("env", "Environment", ("secret", "Secret", "A credential reference, `keychain:<name>` or `env:<NAME>`, checked as a name only"), "The environment the program gets, besides a fixed base list, each valued from a credential reference. Names that change which program runs or what it loads (PATH, LD_*, DYLD_*, NODE_OPTIONS, and similar) are refused"),
                remote_tool_timeout(),
                remote_tool_cap("max_output_bytes", "Maximum output (bytes)", "output"),
            ],
        ),
    ];

    // A core type's structural rules are the registry's (ADR-089): each
    // schema declares the rules its own type declares, so a client reading
    // the schemas sees what the database enforces.
    for schema in &mut schemas {
        if let Some(core) = CoreNodeType::from_id(&schema.envelope.id) {
            let declared = core.declared_structure();
            schema.children = declared.children.into();
            schema.parent = declared.parent.into();
        }
    }
    schemas
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_core_schemas_returns_all() {
        let schemas = get_core_schemas();
        // Assert the ids, not just the count: a bare length check reports
        // "expected 18, got 19" when a schema is added and says nothing about
        // which one, and passes unchanged if one is swapped for another.
        let mut ids: Vec<&str> = schemas.iter().map(|s| s.envelope.id.as_str()).collect();
        ids.sort_unstable();
        // Sorted, so this literal reads as a set rather than pinning the
        // declaration order in `get_core_schemas`.
        assert_eq!(
            ids,
            [
                "agent-guidance",
                "ai-chat",
                "ai-chat-acp",
                "ai-chat-message",
                "ai-chat-native",
                "ai-chat-pty",
                "checkbox",
                "code-block",
                "collection",
                "comment",
                "database-settings",
                "date",
                "decision",
                "header",
                "horizontal-line",
                "issue",
                "ordered-list",
                "person",
                "play",
                "project",
                "query",
                "quote-block",
                "skill",
                "software-project",
                "spec",
                "table",
                "task",
                "text",
                "tool",
                "tool-cli",
                "tool-mcp",
                "tool-native",
                "tool-rest",
            ]
        );
    }

    // ---- The core type registry, held to the seeded schemas (ADR-086 §3) ----

    use crate::models::{CoreNodeType, SchemaFieldType, TypeCategory, WireShape};

    fn core_schema(core: CoreNodeType) -> Option<SchemaNode> {
        get_core_schemas()
            .into_iter()
            .find(|s| s.envelope.id == core.as_str())
    }

    /// The effective fields of a core type's whole `extends` chain, nearest
    /// first. A field a subtype declares again (an issue's `status`) is the
    /// subtype's, as it is for a stored schema.
    fn chain_fields(core: CoreNodeType) -> Vec<SchemaField> {
        crate::schema::extends_chain::flatten_chain_fields(
            core.chain()
                .into_iter()
                .filter_map(core_schema)
                .map(|schema| schema.fields)
                .collect(),
        )
    }

    /// The seeded core schemas name exactly the registry's variants, except
    /// the `schema` meta-type, which has no schema of its own.
    #[test]
    fn the_seeded_schemas_are_exactly_the_registry_minus_the_meta_type() {
        let mut seeded: Vec<String> = get_core_schemas()
            .into_iter()
            .map(|s| s.envelope.id)
            .collect();
        seeded.sort();
        let mut registered: Vec<String> = CoreNodeType::ALL
            .into_iter()
            .filter(|core| *core != CoreNodeType::Schema)
            .map(|core| core.as_str().to_string())
            .collect();
        registered.sort();
        assert_eq!(seeded, registered);
        assert!(core_schema(CoreNodeType::Schema).is_none());
    }

    /// Every core behaviour has a seeded schema, and every seeded schema has a
    /// behaviour (the meta-type's behaviour is the one without a schema).
    #[test]
    fn every_core_behavior_has_a_schema_and_every_schema_a_behavior() {
        let registry = crate::behaviors::NodeBehaviorRegistry::new();
        for core in CoreNodeType::ALL {
            assert!(
                registry.get(core.as_str()).is_some(),
                "{core} has no behavior"
            );
        }
        for schema in get_core_schemas() {
            assert!(
                registry.get(&schema.envelope.id).is_some(),
                "seeded schema '{}' has no behavior",
                schema.envelope.id
            );
        }
        for type_name in registry.get_all_types() {
            let core = CoreNodeType::from_id(&type_name)
                .unwrap_or_else(|| panic!("behavior '{type_name}' is not a core type"));
            assert!(
                core == CoreNodeType::Schema || core_schema(core).is_some(),
                "behavior '{type_name}' has no seeded schema"
            );
        }
    }

    /// A type's category is computed over its whole `extends` chain: a
    /// primitive declares no fields, a structured type holds at least one
    /// object-valued field, and a flat type holds fields but no objects.
    #[test]
    fn each_category_matches_the_fields_its_chain_declares() {
        fn holds_objects(field: &SchemaField) -> bool {
            field.field_type == SchemaFieldType::Object
                || field.item_type == Some(SchemaFieldType::Object)
        }
        for core in CoreNodeType::ALL {
            // The meta-type's fields are the schema node's own typed
            // properties (`fields`, `relationships`), not a seeded schema.
            if core == CoreNodeType::Schema {
                assert_eq!(core.category(), TypeCategory::Structured);
                continue;
            }
            let fields = chain_fields(core);
            let computed = if fields.is_empty() {
                TypeCategory::Primitive
            } else if fields.iter().any(holds_objects) {
                TypeCategory::Structured
            } else {
                TypeCategory::Flat
            };
            assert_eq!(
                core.category(),
                computed,
                "{core}: the registry's category does not match its schema chain"
            );
        }
    }

    /// The registry's parent, abstract flag and title template are the
    /// schema's.
    #[test]
    fn registry_parents_abstract_flags_and_templates_match_the_schemas() {
        for core in CoreNodeType::ALL {
            let Some(schema) = core_schema(core) else {
                continue;
            };
            assert_eq!(
                schema.is_abstract,
                core.is_abstract(),
                "{core}: abstract flag"
            );
            assert_eq!(
                schema.extends.clone(),
                core.parent().map(|p| p.as_str().to_string()),
                "{core}: parent"
            );
            assert_eq!(
                schema.title_template.as_deref(),
                core.info().title_template,
                "{core}: title template"
            );
        }
    }

    /// Each seeded schema declares the structural rules the registry holds
    /// for its type, and survives the trip through storage.
    #[test]
    fn seeded_schemas_declare_the_registrys_structural_rules() {
        use crate::models::{SchemaChildrenRule, SchemaParentRule};
        for core in CoreNodeType::ALL {
            let Some(schema) = core_schema(core) else {
                continue;
            };
            let declared = core.declared_structure();
            assert_eq!(
                schema.children,
                SchemaChildrenRule::from(declared.children),
                "{core}: children rule"
            );
            assert_eq!(
                schema.parent,
                SchemaParentRule::from(declared.parent),
                "{core}: parent rule"
            );
            let stored = crate::models::schema_node::from_storage(
                crate::models::schema_node::to_node(&schema),
                Vec::new(),
            )
            .unwrap();
            assert_eq!(stored.children, schema.children, "{core}: stored children");
            assert_eq!(stored.parent, schema.parent, "{core}: stored parent");
        }
        let collection = core_schema(CoreNodeType::Collection).unwrap();
        assert_eq!(collection.parent, SchemaParentRule::MustBeRoot);
        let query = core_schema(CoreNodeType::Query).unwrap();
        assert_eq!(query.children, SchemaChildrenRule::None);
    }

    /// Core field names are snake_case, and
    /// no core field takes the `string` type the vocabulary no longer has.
    #[test]
    fn core_fields_are_snake_case() {
        for schema in get_core_schemas() {
            for field in &schema.fields {
                assert!(
                    field
                        .name
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                    "{}.{} is not snake_case",
                    schema.envelope.id,
                    field.name
                );
            }
        }
    }

    /// A type that travels typed promotes exactly its schema's fields, in the
    /// shape and with the writability the schema declares, and a type whose
    /// update is typed has promoted fields to write. The frontend's
    /// `TYPED_CORE_FIELDS` is generated from the promoted fields, so this is
    /// also what keeps it true to the schemas.
    #[test]
    fn typed_wire_shapes_promote_their_schemas_fields() {
        use crate::models::SchemaFieldType as T;
        use nodespace_types::PromotedShape as S;

        for core in CoreNodeType::ALL {
            let promoted = nodespace_types::core_promoted_fields(core);
            let has_typed_update = match core.wire() {
                WireShape::Typed { update } => update,
                WireShape::Generic | WireShape::Envelope => {
                    assert!(promoted.is_empty(), "{core} promotes nothing");
                    false
                }
            };
            if !has_typed_update {
                assert!(
                    nodespace_types::typed_update_fields(core).is_empty(),
                    "{core} has no typed update"
                );
            }
            // `schema` travels typed but promotes nothing through this list.
            if promoted.is_empty() {
                assert!(!has_typed_update, "{core}: a typed update needs fields");
                continue;
            }

            // A type promotes exactly the fields its schema chain declares:
            // its own, and for a subtype the ones it inherits.
            let fields = chain_fields(core);
            let mut declared: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
            declared.sort_unstable();
            let mut storage: Vec<&str> = promoted.iter().map(|f| f.storage).collect();
            storage.sort_unstable();
            assert_eq!(storage, declared, "{core}: promoted fields");

            for promoted in promoted {
                let field = fields
                    .iter()
                    .find(|f| f.name == promoted.storage)
                    .expect("declared above");
                let shape = match field.field_type {
                    T::Text | T::Enum | T::Datetime => S::Text,
                    T::Date => S::Date,
                    T::Number => S::Number,
                    T::Boolean => S::Boolean,
                    T::Array => S::Array,
                    // A link travels as its `{title, url}` object.
                    T::Object | T::Link => S::Object,
                };
                assert_eq!(promoted.shape, shape, "{core}.{}: shape", field.name);
                // `read_only` says what a typed update may set, so it follows
                // the schema's protection where there is a typed update and
                // is unset where there is none.
                assert_eq!(
                    promoted.read_only,
                    has_typed_update && field.protection == SchemaProtectionLevel::System,
                    "{core}.{}: read-only",
                    field.name
                );
            }
            if has_typed_update {
                assert_eq!(nodespace_types::typed_update_fields(core), promoted);
            }
        }
    }

    /// Engine diagnostics do not live in the graph: there is no `log` or
    /// `playbook_log` core schema, and Play errors are written to a log file
    /// instead. Pinned as a test because the absence is deliberate — a Play
    /// failure is operational telemetry, not knowledge, and writing it back
    /// into the substrate the engine watches is a self-trigger hazard.
    #[test]
    fn test_no_engine_diagnostic_schema_in_graph() {
        let schemas = get_core_schemas();
        for id in ["log", "playbook_log"] {
            assert!(
                !schemas.iter().any(|s| s.envelope.id == id),
                "`{id}` must not be a graph type — engine diagnostics go to the log file"
            );
        }
    }

    #[test]
    fn test_all_schemas_are_core() {
        let schemas = get_core_schemas();
        for schema in &schemas {
            assert!(
                schema.is_core,
                "Schema {} should be core",
                schema.envelope.id
            );
        }
    }

    #[test]
    fn test_task_schema_has_fields() {
        let schemas = get_core_schemas();
        let task = schemas.iter().find(|s| s.envelope.id == "task").unwrap();

        assert_eq!(task.fields.len(), 5);
        assert!(task.get_field("status").is_some());
        assert!(task.get_field("priority").is_some());
        assert!(task.get_field("due_date").is_some());
    }

    #[test]
    fn test_project_status_values() {
        let schemas = get_core_schemas();
        let project = schemas.iter().find(|s| s.envelope.id == "project").unwrap();
        let status = project.get_field("status").unwrap();

        // No `archived`: retiring a project is archiving the node (ADR-087).
        let values: Vec<&str> = status
            .core_values
            .as_ref()
            .unwrap()
            .iter()
            .map(|v| v.value.as_str())
            .collect();
        assert_eq!(values, ["planning", "active", "completed", "cancelled"]);
    }

    #[test]
    fn test_project_declares_tasks_relationship() {
        let schemas = get_core_schemas();
        let project = schemas.iter().find(|s| s.envelope.id == "project").unwrap();

        // project has-many tasks; the task-side inverse is derived from this one
        // declaration (task carries no relationships entry of its own).
        assert_eq!(project.relationships.len(), 1);
        let rel = &project.relationships[0];
        assert_eq!(rel.name, "tasks");
        assert_eq!(rel.target_type.as_deref(), Some("task"));
        assert_eq!(rel.cardinality, RelationshipCardinality::Many);
        assert_eq!(rel.reverse_name, "project");
        assert_eq!(rel.reverse_cardinality, RelationshipCardinality::One);

        let task = schemas.iter().find(|s| s.envelope.id == "task").unwrap();
        assert!(
            !task.relationships.iter().any(|r| r.name == "project"),
            "task's project link is the derived inverse, not its own declaration"
        );
    }

    #[test]
    fn test_person_declares_tasks_assignee_relationship() {
        let schemas = get_core_schemas();
        let person = schemas.iter().find(|s| s.envelope.id == "person").unwrap();

        // person has-many tasks (as assignee); the task-side inverse is derived
        // from this one declaration (task carries no `assignee` entry of its
        // own — mirrors project's `tasks` relationship).
        //
        // The count is asserted alongside the lookup so an accidental addition
        // to person still trips a test: `tasks`, no more. Who created a task is
        // the built-in `created_by` link, not a person relationship.
        assert_eq!(person.relationships.len(), 1);
        let rel = person
            .relationships
            .iter()
            .find(|r| r.name == "tasks")
            .expect("person declares tasks");
        assert_eq!(rel.target_type.as_deref(), Some("task"));
        assert_eq!(rel.cardinality, RelationshipCardinality::Many);
        assert_eq!(rel.reverse_name, "assignee");
        assert_eq!(rel.reverse_cardinality, RelationshipCardinality::One);

        let task = schemas.iter().find(|s| s.envelope.id == "task").unwrap();
        assert!(
            !task.relationships.iter().any(|r| r.name == "assignee"),
            "task's assignee link is the derived inverse, not its own declaration"
        );
    }

    #[test]
    fn test_task_declares_link_and_waiting_on_relationships() {
        let schemas = get_core_schemas();
        let task = schemas.iter().find(|s| s.envelope.id == "task").unwrap();

        // Exactly these four — an accidental fifth declaration
        // on task should trip a test rather than ride along unnoticed.
        assert_eq!(task.relationships.len(), 4);

        // Every one of these is task→task, Many/Many, and optional on both ends.
        for (name, reverse_name) in [
            ("blocks", "blocked_by"),
            ("relates_to", "related_from"),
            ("duplicates", "duplicated_by"),
        ] {
            let rel = task
                .relationships
                .iter()
                .find(|r| r.name == name)
                .unwrap_or_else(|| panic!("task declares {name}"));
            assert_eq!(
                rel.target_type.as_deref(),
                Some("task"),
                "{name} is self-referential"
            );
            assert_eq!(rel.direction, RelationshipDirection::Out);
            assert_eq!(rel.cardinality, RelationshipCardinality::Many);
            assert_eq!(rel.reverse_name, reverse_name);
            assert_eq!(rel.reverse_cardinality, RelationshipCardinality::Many);
            assert!(rel.required.is_none(), "{name} must be optional");
            assert!(rel.edge_fields.is_none());
        }

        let waiting = task
            .relationships
            .iter()
            .find(|r| r.name == crate::models::TASK_WAITING_ON)
            .expect("task declares waiting_on");
        assert_eq!(waiting.target_type.as_deref(), Some("person"));
        assert_eq!(waiting.direction, RelationshipDirection::Out);
        assert_eq!(waiting.cardinality, RelationshipCardinality::One);
        assert_eq!(waiting.reverse_name, crate::models::TASK_AWAITED_BY);
        assert_eq!(waiting.reverse_cardinality, RelationshipCardinality::Many);
        assert!(waiting.required.is_none());
        assert!(waiting.edge_fields.is_none());
    }

    /// ADR-092 §1: the two types carry exactly these fields, and each
    /// status field is a required closed enum with the listed values and
    /// default, typed by its own wire enum.
    #[test]
    fn spec_and_decision_declare_the_decided_fields() {
        use crate::models::{DecisionStatus, SpecStatus};

        let schemas = get_core_schemas();
        let find = |id: &str| schemas.iter().find(|s| s.envelope.id == id).unwrap();
        let names = |schema: &SchemaNode| -> Vec<String> {
            schema.fields.iter().map(|f| f.name.clone()).collect()
        };
        let values = |schema: &SchemaNode, field: &str| -> Vec<String> {
            let field = schema.get_field(field).unwrap();
            assert_eq!(field.field_type, SchemaFieldType::Enum);
            assert_eq!(field.extensible, Some(false), "a closed vocabulary");
            assert_eq!(field.required, Some(true));
            assert_eq!(field.user_values, Some(vec![]));
            field
                .core_values
                .as_ref()
                .unwrap()
                .iter()
                .map(|v| v.value.clone())
                .collect()
        };

        let spec = find("spec");
        assert_eq!(names(spec), ["objective", "boundaries", "spec_status"]);
        assert_eq!(
            values(spec, "spec_status"),
            ["draft", "approved", "superseded"]
        );
        assert_eq!(
            spec.get_field("spec_status").unwrap().default,
            Some(serde_json::json!("draft"))
        );
        assert_eq!(
            serde_json::json!(SpecStatus::default()),
            serde_json::json!("draft")
        );
        assert!(
            spec.get_field("success_criteria").is_none(),
            "a spec's criteria are its checkbox children"
        );

        let decision = find("decision");
        assert_eq!(names(decision), ["decision_status"]);
        assert_eq!(
            values(decision, "decision_status"),
            ["proposed", "accepted", "in_effect", "superseded"]
        );
        assert_eq!(
            decision.get_field("decision_status").unwrap().default,
            Some(serde_json::json!(DecisionStatus::default()))
        );
        assert_eq!(
            serde_json::json!(DecisionStatus::default()),
            serde_json::json!("proposed")
        );

        for id in ["spec", "decision"] {
            let schema = find(id);
            // The text fields are optional free text.
            for field in schema
                .fields
                .iter()
                .filter(|f| !f.name.ends_with("_status"))
            {
                assert_eq!(
                    field.field_type,
                    SchemaFieldType::Text,
                    "{id}.{}",
                    field.name
                );
                assert_eq!(field.required, Some(false), "{id}.{}", field.name);
            }
            // None carries a bare `status`: that name is the task lifecycle.
            assert!(schema.get_field("status").is_none(), "{id}");
        }
    }

    /// ADR-092 §3: the declared relationships, with their names,
    /// cardinalities and reverse names.
    #[test]
    fn the_model_relationships_have_the_decided_shape() {
        use RelationshipCardinality::{Many, One};

        let schemas = get_core_schemas();
        for (declared_on, name, target, cardinality, reverse_name, reverse_cardinality) in [
            ("spec", "issues", "issue", Many, "spec", Many),
            ("spec", "decisions", "decision", Many, "specs", Many),
            ("task", "waiting_on", "person", One, "awaited_by", Many),
            ("issue", "decisions", "decision", Many, "issues", Many),
            (
                "decision",
                "supersedes",
                "decision",
                Many,
                "superseded_by",
                Many,
            ),
        ] {
            let schema = schemas
                .iter()
                .find(|s| s.envelope.id == declared_on)
                .unwrap();
            let rel = schema
                .relationships
                .iter()
                .find(|r| r.name == name)
                .unwrap_or_else(|| panic!("{declared_on} declares {name}"));
            assert_eq!(
                rel.target_type.as_deref(),
                Some(target),
                "{declared_on}.{name}"
            );
            assert_eq!(rel.direction, RelationshipDirection::Out);
            assert_eq!(rel.cardinality, cardinality, "{declared_on}.{name}");
            assert_eq!(rel.reverse_name, reverse_name, "{declared_on}.{name}");
            assert_eq!(
                rel.reverse_cardinality, reverse_cardinality,
                "{declared_on}.{name}"
            );
            assert!(rel.required.is_none(), "{declared_on}.{name} is optional");
        }
        let count = |id: &str| {
            schemas
                .iter()
                .find(|s| s.envelope.id == id)
                .unwrap()
                .relationships
                .len()
        };
        assert_eq!(count("spec"), 2);
        assert_eq!(count("task"), 4);
        assert_eq!(count("issue"), 1);
        assert_eq!(count("decision"), 1);
    }

    /// ADR-098: the development fields are the subtypes', all optional, and
    /// the base types declare none of them.
    #[test]
    fn issue_and_software_project_declare_the_development_fields() {
        let schemas = get_core_schemas();
        let schema = |id: &str| schemas.iter().find(|s| s.envelope.id == id).unwrap();
        let field = |id: &str, name: &str| {
            schema(id)
                .get_field(name)
                .unwrap_or_else(|| panic!("{id} declares {name}"))
                .clone()
        };
        assert_eq!(schema("issue").extends.as_deref(), Some("task"));
        assert_eq!(
            schema("software-project").extends.as_deref(),
            Some("project")
        );

        let repository = field("software-project", "repository");
        assert_eq!(repository.field_type, SchemaFieldType::Link);
        assert_eq!(repository.required, Some(false));
        assert!(!repository.local_only);

        // An absolute path means nothing on another machine.
        let checkout_path = field("software-project", "checkout_path");
        assert_eq!(checkout_path.field_type, SchemaFieldType::Text);
        assert!(checkout_path.local_only);

        let pull_request = field("issue", "pull_request");
        assert_eq!(pull_request.field_type, SchemaFieldType::Link);
        assert_eq!(pull_request.required, Some(false));

        let commits = field("issue", "commits");
        assert_eq!(commits.field_type, SchemaFieldType::Array);
        assert_eq!(commits.item_type, Some(SchemaFieldType::Link));
        assert_eq!(commits.required, Some(false));

        let names =
            |id: &str| -> Vec<&str> { schema(id).fields.iter().map(|f| f.name.as_str()).collect() };
        assert_eq!(names("issue"), ["status", "pull_request", "commits"]);
        assert_eq!(names("software-project"), ["repository", "checkout_path"]);
        // A plain task and a plain project carry no development state.
        assert_eq!(
            names("task"),
            [
                "status",
                "priority",
                "due_date",
                "started_at",
                "completed_at"
            ]
        );
        assert_eq!(
            names("project"),
            ["status", "priority", "start_date", "end_date"]
        );
        // A software project declares no relationship or context path of its
        // own: a project's reach it through `extends`. An issue declares the
        // ones that tie it to specs and decisions, which a plain task lacks.
        assert!(schema("software-project").relationships.is_empty());
        assert!(schema("software-project").context_paths.is_empty());
        let issue = schema("issue");
        assert_eq!(
            issue
                .relationships
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            ["decisions"]
        );
        assert_eq!(issue.context_paths.len(), 3);
        assert_eq!(
            schema("task").context_paths,
            [RelationshipPath::from_names(["project"])]
        );
    }

    /// ADR-098 §1: an issue's status is a task's with two values added, each
    /// mapped to the task status it reads as. The schema stores only the two;
    /// the effective field is the task's current values plus them. The values,
    /// the labels and the mapping are `IssueStatus`'s, in both directions.
    #[test]
    fn issue_status_is_a_tasks_with_two_mapped_values() {
        use crate::models::TaskStatus;

        let schemas = get_core_schemas();
        let status = |id: &str| {
            schemas
                .iter()
                .find(|s| s.envelope.id == id)
                .unwrap()
                .get_field("status")
                .unwrap()
                .clone()
        };
        let task = status("task");
        // The issue schema stores only the two statuses it adds; the task's
        // five are inherited, not copied.
        let stored = status("issue");
        let stored_added: Vec<&str> = stored
            .core_values
            .iter()
            .flatten()
            .map(|v| v.value.as_str())
            .collect();
        assert_eq!(stored_added, ["changes_requested", "ready_to_merge"]);
        // The field an issue's nodes see: the task's values with those two
        // placed after the values they map to.
        let issue = crate::schema::extends_chain::flatten_chain_fields(
            ["issue", "task"]
                .into_iter()
                .map(|id| {
                    schemas
                        .iter()
                        .find(|s| s.envelope.id == id)
                        .unwrap()
                        .fields
                        .clone()
                })
                .collect(),
        )
        .into_iter()
        .find(|f| f.name == "status")
        .unwrap();
        let task_values = task.core_values.clone().unwrap();
        let issue_values = issue.core_values.clone().unwrap();

        // Everything but the values and the description is the task's field.
        assert_eq!(
            serde_json::to_value(SchemaField {
                core_values: task.core_values.clone(),
                description: task.description.clone(),
                ..issue.clone()
            })
            .unwrap(),
            serde_json::to_value(&task).unwrap()
        );
        // The task's values are all there, unchanged and unmapped, in the
        // task's order.
        let inherited: Vec<EnumValue> = issue_values
            .iter()
            .filter(|v| v.maps_to.is_none())
            .cloned()
            .collect();
        assert_eq!(inherited, task_values);
        assert!(task_values.iter().all(|v| v.maps_to.is_none()));
        // The whole list is in the order each added status follows the task
        // status it maps to.
        let order: Vec<&str> = issue_values.iter().map(|v| v.value.as_str()).collect();
        let workflow: Vec<&str> = IssueStatus::CORE.iter().map(IssueStatus::as_str).collect();
        assert_eq!(order, workflow);

        let added: Vec<(&str, Option<&str>)> = issue_values
            .iter()
            .filter(|v| v.maps_to.is_some())
            .map(|v| (v.value.as_str(), v.maps_to.as_deref()))
            .collect();
        assert_eq!(
            added,
            [
                ("changes_requested", Some("in_progress")),
                ("ready_to_merge", Some("in_review"))
            ]
        );

        // Schema to enum: every declared value is a named variant with the
        // declared mapping, and a mapped value reads as a core task status.
        for value in &issue_values {
            let variant = IssueStatus::from_value(&value.value);
            assert!(variant.is_core(), "{} is not a named variant", value.value);
            assert_eq!(variant.as_str(), value.value);
            match &value.maps_to {
                Some(target) => {
                    assert_eq!(variant.task_status().as_str(), target);
                    assert!(TaskStatus::from_value(target).is_core());
                    assert_eq!(variant.own_label(), Some(value.label.as_str()));
                }
                None => assert_eq!(variant.task_status().as_str(), value.value),
            }
        }
        // Enum to schema: every named variant is declared.
        let mut declared: Vec<&str> = issue_values.iter().map(|v| v.value.as_str()).collect();
        declared.sort_unstable();
        let mut named: Vec<&str> = IssueStatus::CORE.iter().map(IssueStatus::as_str).collect();
        named.sort_unstable();
        assert_eq!(declared, named);
        assert_eq!(
            issue.default,
            Some(serde_json::json!(IssueStatus::default().as_str()))
        );
    }

    /// Six core task statuses, in workflow order.
    #[test]
    fn task_status_has_six_core_values_in_order() {
        let schemas = get_core_schemas();
        let task = schemas.iter().find(|s| s.envelope.id == "task").unwrap();
        let values: Vec<&str> = task
            .get_field("status")
            .unwrap()
            .core_values
            .as_ref()
            .unwrap()
            .iter()
            .map(|v| v.value.as_str())
            .collect();
        assert_eq!(
            values,
            [
                "open",
                "in_progress",
                "needs_input",
                "in_review",
                "done",
                "cancelled"
            ]
        );
    }

    #[test]
    fn test_simple_schemas_have_no_fields() {
        let schemas = get_core_schemas();

        for id in &[
            "text",
            "date",
            "header",
            "code-block",
            "quote-block",
            "ordered-list",
            "checkbox",
        ] {
            let schema = schemas.iter().find(|s| s.envelope.id == *id).unwrap();
            assert!(
                schema.fields.is_empty(),
                "Schema {} should have no fields",
                id
            );
        }
    }

    #[test]
    fn test_collection_declares_only_an_optional_description() {
        // A collection is grouping only (ADR-083 §5): its one field says what
        // the collection is for, and it carries no access-control fields.
        let schemas = get_core_schemas();
        let collection = schemas
            .iter()
            .find(|s| s.envelope.id == "collection")
            .unwrap();

        let names: Vec<&str> = collection.fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["description"]);

        let description = collection.get_field("description").unwrap();
        assert_eq!(description.field_type, crate::models::SchemaFieldType::Text);
        assert_eq!(description.required, Some(false));
        assert_eq!(description.default, None);
    }

    #[test]
    fn test_person_email_field_is_optional() {
        // The description is seeded into every new database and shown to users
        // and agents, so it must describe the field alone.
        let schemas = get_core_schemas();
        let person = schemas.iter().find(|s| s.envelope.id == "person").unwrap();
        let email = person.get_field("email").expect("person has email");
        assert_eq!(email.required, Some(false));
        assert_eq!(
            email.description.as_deref(),
            Some("Email address (optional)")
        );
    }

    #[test]
    fn test_query_schema_has_fields() {
        let schemas = get_core_schemas();
        let query = schemas.iter().find(|s| s.envelope.id == "query").unwrap();

        assert_eq!(query.fields.len(), 9);
        assert!(query.get_field("target_type").is_some());
        assert!(query.get_field("filters").is_some());
        assert!(query.get_field("sorting").is_some());
        assert!(query.get_field("limit").is_some());
        assert!(query.get_field("generated_by").is_some());
        assert!(query.get_field("generator_context").is_some());
        assert!(query.get_field("execution_count").is_some());
        assert!(query.get_field("last_executed").is_some());
        assert!(query.get_field("view_config").is_some());
    }

    fn field_names(schema: &SchemaNode) -> Vec<&str> {
        schema.fields.iter().map(|f| f.name.as_str()).collect()
    }

    /// The chat family's fields, schema by schema (ADR-088 §1, §2). Each
    /// subtype declares only its own: the base's reach it through `extends`.
    #[test]
    fn test_the_ai_chat_family_declares_each_field_once() {
        let schemas = get_core_schemas();
        let find = |id: &str| schemas.iter().find(|s| s.envelope.id == id).unwrap();

        let base = find("ai-chat");
        assert!(base.is_abstract);
        assert_eq!(
            field_names(base),
            ["agent", "model", "summary", "last_active"]
        );
        assert_eq!(base.get_field("agent").unwrap().required, Some(true));
        assert!(base.get_field("agent").unwrap().default.is_none());

        let native = find("ai-chat-native");
        assert!(!native.is_abstract);
        assert_eq!(
            field_names(native),
            ["provider", "turn_status", "context_tokens"]
        );

        let pty = find("ai-chat-pty");
        assert!(!pty.is_abstract);
        assert_eq!(
            field_names(pty),
            ["session_status", "session_id", "transcript", "exit_code"]
        );

        let acp = find("ai-chat-acp");
        assert!(!acp.is_abstract);
        assert_eq!(field_names(acp), ["session_status", "session_id"]);
        // One project per chat, so every session of the chat runs in the
        // same checkout.
        assert_eq!(acp.relationships.len(), 2);
        let project = &acp.relationships[0];
        assert_eq!(project.name, nodespace_types::AI_CHAT_ACP_PROJECT);
        assert_eq!(project.target_type.as_deref(), Some("software-project"));
        assert_eq!(project.direction, RelationshipDirection::Out);
        assert_eq!(project.cardinality, RelationshipCardinality::One);
        assert_eq!(project.reverse_name, "acp_chats");
        // One task per chat, so every session of the chat names the same one.
        let task = &acp.relationships[1];
        assert_eq!(task.name, nodespace_types::AI_CHAT_ACP_TASK);
        assert_eq!(task.target_type.as_deref(), Some("task"));
        assert_eq!(task.direction, RelationshipDirection::Out);
        assert_eq!(task.cardinality, RelationshipCardinality::One);
        assert_eq!(task.reverse_name, "acp_chats");

        for subtype in [native, pty, acp] {
            assert_eq!(
                subtype.extends.as_deref(),
                Some("ai-chat"),
                "{} extends ai-chat",
                subtype.envelope.id
            );
        }
    }

    /// A message is a type of its own, not a chat: its text is its content,
    /// and what it wrote, looked up or asked to delete is three declared
    /// relationships with their edge fields (ADR-088 §3).
    #[test]
    fn test_the_ai_chat_message_schema_declares_its_fields_and_edges() {
        use crate::models::{SchemaChildrenRule, SchemaParentRule};

        let message = core_schema(CoreNodeType::AiChatMessage).unwrap();
        assert!(!message.is_abstract);
        assert_eq!(
            field_names(&message),
            [
                "role",
                "timestamp",
                "reasoning",
                "outcome",
                "options",
                "part_kind",
                "tool_call_id",
                "tool_title",
                "tool_kind",
                "tool_status",
                "confirmation_id",
                "confirmation_digest",
                "confirmation_status",
                "confirmation_arguments",
                "confirmation_credentials"
            ]
        );
        assert_eq!(message.extends, None);
        assert_eq!(message.children, SchemaChildrenRule::None);
        assert_eq!(
            message.parent,
            SchemaParentRule::MustHaveParentOf {
                types: vec!["ai-chat-acp".to_string(), "ai-chat-native".to_string()]
            }
        );

        let edges: Vec<(&str, &str, Vec<&str>)> = message
            .relationships
            .iter()
            .map(|rel| {
                (
                    rel.name.as_str(),
                    rel.reverse_name.as_str(),
                    rel.edge_fields
                        .iter()
                        .flatten()
                        .map(|f| f.name.as_str())
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            edges,
            [
                ("wrote", "written_by", vec!["writes"]),
                ("resolved", "resolved_by", vec!["tool"]),
                (
                    "pending_delete",
                    "pending_delete_of",
                    vec!["version", "descendant_count"]
                ),
            ]
        );
        // Any node can be written, looked up or held for deletion.
        assert!(message
            .relationships
            .iter()
            .all(|r| r.target_type.is_none()));

        // The conversation left the chat node: no list of messages, and no
        // list of the nodes it created.
        let native = core_schema(CoreNodeType::AiChatNative).unwrap();
        for gone in ["messages", "created_nodes"] {
            assert!(native.get_field(gone).is_none(), "{gone}");
        }
    }

    /// A native chat pins nodes through one declared relationship, to a node
    /// of any type (ADR-090 §4). The base and the terminal chat declare none.
    #[test]
    fn test_the_native_chat_declares_pins() {
        let native = core_schema(CoreNodeType::AiChatNative).unwrap();
        assert_eq!(native.relationships.len(), 1);
        let pins = &native.relationships[0];
        assert_eq!(pins.name, nodespace_types::AI_CHAT_PINS);
        assert_eq!(pins.reverse_name, "pinned_in");
        assert_eq!(pins.target_type, None);
        assert_eq!(pins.direction, RelationshipDirection::Out);
        assert_eq!(pins.cardinality, RelationshipCardinality::Many);
        assert_eq!(pins.reverse_cardinality, RelationshipCardinality::Many);
        assert!(pins.edge_fields.is_none());

        assert!(core_schema(CoreNodeType::AiChat)
            .unwrap()
            .relationships
            .is_empty());
        // The ACP chat declares its project link, and no pins.
        assert!(core_schema(CoreNodeType::AiChatAcp)
            .unwrap()
            .relationships
            .iter()
            .all(|r| r.name != nodespace_types::AI_CHAT_PINS));
    }

    /// A terminal chat records the nodes its session wrote on a `wrote` edge to
    /// a node of any type, saying whether the session created or changed it.
    #[test]
    fn test_the_terminal_chat_declares_the_nodes_its_session_wrote() {
        let pty = core_schema(CoreNodeType::AiChatPty).unwrap();
        assert_eq!(pty.relationships.len(), 1);
        let wrote = &pty.relationships[0];
        assert_eq!(wrote.name, nodespace_types::AI_CHAT_WROTE);
        assert_eq!(wrote.reverse_name, "written_by");
        assert_eq!(wrote.target_type, None);
        assert_eq!(wrote.direction, RelationshipDirection::Out);
        let edge_fields = wrote.edge_fields.as_ref().unwrap();
        assert_eq!(edge_fields.len(), 1);
        assert_eq!(
            edge_fields[0].name,
            nodespace_types::AI_CHAT_PTY_WROTE_ACTION
        );
        assert_eq!(edge_fields[0].required, Some(true));
        let values: Vec<&str> = edge_fields[0]
            .core_values
            .iter()
            .flatten()
            .map(|v| v.value.as_str())
            .collect();
        assert_eq!(values, ["created", "changed"]);
    }

    /// The machine-bound fields are `local_only`; everything else, the summary
    /// included, is not (ADR-061 §6, §7).
    #[test]
    fn test_only_the_session_id_and_transcript_are_local_only() {
        for schema in get_core_schemas() {
            if !CoreNodeType::from_id(&schema.envelope.id)
                .is_some_and(|c| c.is_a(CoreNodeType::AiChat))
            {
                continue;
            }
            for field in &schema.fields {
                let machine_bound = matches!(field.name.as_str(), "session_id" | "transcript");
                assert_eq!(
                    field.local_only, machine_bound,
                    "{}.{}: local_only",
                    schema.envelope.id, field.name
                );
            }
        }
    }

    /// The closed enums advertise exactly the wire enums' values, and a
    /// finished terminal session is `ended`: `archived` is governance's word
    /// (ADR-087), and no chat field takes it.
    #[test]
    fn test_ai_chat_enum_fields_match_the_wire_enums() {
        let schemas = get_core_schemas();
        let values = |schema_id: &str, field: &str| -> Vec<String> {
            schemas
                .iter()
                .find(|s| s.envelope.id == schema_id)
                .unwrap()
                .get_field(field)
                .unwrap()
                .core_values
                .as_ref()
                .unwrap()
                .iter()
                .map(|v| v.value.clone())
                .collect()
        };
        assert_eq!(
            values("ai-chat-native", "provider"),
            ["native", "openai-compat"]
        );
        assert_eq!(
            values("ai-chat-native", "turn_status"),
            ["idle", "processing"]
        );
        assert_eq!(values("ai-chat-pty", "session_status"), ["active", "ended"]);
        assert_eq!(values("ai-chat-acp", "session_status"), ["active", "ended"]);

        // A chat with no stored value reads as the enum's default, so the
        // schema's declared default must be that same value.
        let default = |schema_id: &str, field: &str| {
            let schema = schemas.iter().find(|s| s.envelope.id == schema_id).unwrap();
            schema.get_field(field).unwrap().default.clone()
        };
        assert_eq!(
            default("ai-chat-native", "provider"),
            Some(serde_json::json!("native"))
        );
        assert_eq!(
            default("ai-chat-native", "turn_status"),
            Some(serde_json::json!("idle"))
        );
        assert_eq!(
            default("ai-chat-pty", "session_status"),
            Some(serde_json::json!("active"))
        );
        assert_eq!(
            default("ai-chat-acp", "session_status"),
            Some(serde_json::json!("active"))
        );
        for schema in &schemas {
            for field in &schema.fields {
                for value in field.core_values.iter().flatten() {
                    assert_ne!(
                        value.value, "archived",
                        "{}.{} borrows governance's word",
                        schema.envelope.id, field.name
                    );
                }
            }
        }
    }

    /// No chat schema declares a prefixed field: the capture fields are
    /// core's own, under bare names.
    #[test]
    fn test_no_ai_chat_field_is_prefixed() {
        for schema in get_core_schemas() {
            if !schema.envelope.id.starts_with("ai-chat") {
                continue;
            }
            for field in &schema.fields {
                assert!(
                    !field.name.contains(':'),
                    "{}.{} is prefixed",
                    schema.envelope.id,
                    field.name
                );
            }
        }
    }

    /// A chat subtype's wire struct promotes exactly the fields its schema
    /// chain declares: its own and the base's.
    #[test]
    fn test_ai_chat_wire_structs_promote_their_whole_chain() {
        for core in [
            CoreNodeType::AiChat,
            CoreNodeType::AiChatNative,
            CoreNodeType::AiChatPty,
            CoreNodeType::AiChatAcp,
            CoreNodeType::AiChatMessage,
        ] {
            let mut declared: Vec<String> =
                chain_fields(core).into_iter().map(|f| f.name).collect();
            declared.sort_unstable();
            let mut promoted: Vec<String> = nodespace_types::core_promoted_fields(core)
                .iter()
                .map(|field| field.storage.to_string())
                .collect();
            promoted.sort_unstable();
            assert_eq!(promoted, declared, "{core}: promoted fields");
        }
    }

    #[test]
    fn test_agent_guidance_schema_has_fields() {
        let schemas = get_core_schemas();
        let agent_guidance = schemas
            .iter()
            .find(|s| s.envelope.id == "agent-guidance")
            .unwrap();

        assert_eq!(agent_guidance.fields.len(), 0);
    }

    #[test]
    fn test_skill_schema_has_fields() {
        let schemas = get_core_schemas();
        let skill = schemas.iter().find(|s| s.envelope.id == "skill").unwrap();

        assert_eq!(skill.fields.len(), 5);
        assert!(skill.get_field("role").is_some());
        assert!(skill.get_field("node_types").is_none());
        let applies_to = &skill.relationships[0];
        assert_eq!(applies_to.name, "applies_to");
        assert_eq!(applies_to.target_type.as_deref(), Some("schema"));
        assert_eq!(applies_to.reverse_name, "skills");
        // The link carries one field, the mark that offers the skill for the
        // type, and a link starts unmarked.
        let edge_fields = applies_to.edge_fields.as_deref().unwrap();
        assert_eq!(edge_fields.len(), 1);
        assert_eq!(edge_fields[0].name, crate::models::SKILL_APPLIES_TO_OFFERED);
        assert_eq!(edge_fields[0].field_type, SchemaFieldType::Boolean);
        assert_eq!(edge_fields[0].default, Some(serde_json::json!(false)));
        // A skill is attached to a node of any type, so the link names none.
        let attached_to = &skill.relationships[1];
        assert_eq!(attached_to.name, "attached_to");
        assert_eq!(attached_to.target_type, None);
        assert_eq!(attached_to.reverse_name, "attached_skills");
        assert_eq!(attached_to.cardinality, RelationshipCardinality::Many);
        assert_eq!(
            attached_to.reverse_cardinality,
            RelationshipCardinality::Many
        );
        // A skill replaces one skill at most, and one skill may be replaced
        // in several scopes.
        let replaces = &skill.relationships[2];
        assert_eq!(replaces.name, "replaces");
        assert_eq!(replaces.target_type.as_deref(), Some("skill"));
        assert_eq!(replaces.reverse_name, "replaced_by");
        assert_eq!(replaces.cardinality, RelationshipCardinality::One);
        assert_eq!(replaces.reverse_cardinality, RelationshipCardinality::Many);
        // A scope is a node of any type.
        let scope = &skill.relationships[3];
        assert_eq!(scope.name, "scope");
        assert_eq!(scope.target_type, None);
        assert_eq!(scope.reverse_name, "scoped_skills");
        assert_eq!(scope.cardinality, RelationshipCardinality::Many);
        assert_eq!(scope.reverse_cardinality, RelationshipCardinality::Many);
        assert_eq!(skill.relationships.len(), 4);
        // The labels the app shows for the two retrieval fields; "NOT" is
        // capitalised on purpose.
        let label = |name: &str| {
            skill
                .get_field(name)
                .map(|field| field.friendly_name.clone())
        };
        assert_eq!(label("use_for").as_deref(), Some("What it's for"));
        assert_eq!(label("not_for").as_deref(), Some("What it's NOT for"));
        assert!(skill.get_field("tool_whitelist").is_some());
        assert!(skill.get_field("max_iterations").is_some());

        // Verify tool_whitelist is an array of strings
        let whitelist = skill.get_field("tool_whitelist").unwrap();
        assert_eq!(whitelist.field_type, crate::models::SchemaFieldType::Array);
        assert_eq!(
            whitelist.item_type,
            Some(crate::models::SchemaFieldType::Text)
        );
    }

    #[test]
    fn test_database_settings_schema_declares_the_settings_fields() {
        // database-settings is a Core singleton anchor. Its fields are the
        // settings the daemon acts on (ADR-095), all in the base bucket.
        let schemas = get_core_schemas();
        let settings = schemas
            .iter()
            .find(|s| s.envelope.id == "database-settings")
            .expect("database-settings core schema exists");

        assert!(settings.is_core);
        assert_eq!(
            settings
                .fields
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "required_extensions",
                "capture_enabled",
                "capture_content",
                "providers"
            ]
        );
        let field = |name: &str| settings.fields.iter().find(|f| f.name == name).unwrap();
        assert_eq!(
            field("required_extensions").item_type,
            Some(crate::models::SchemaFieldType::Text)
        );
        assert_eq!(
            field("capture_enabled").default,
            Some(serde_json::json!(false))
        );
        assert_eq!(
            field("capture_content").default,
            Some(serde_json::json!("metadata_only"))
        );
        assert_eq!(field("providers").default, Some(serde_json::json!([])));
        assert_eq!(
            field("providers")
                .item_fields
                .as_ref()
                .unwrap()
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            vec!["id", "name", "base_url", "api_key", "model", "routing_ok"]
        );
    }

    #[test]
    fn test_schemas_convert_to_node() {
        let schemas = get_core_schemas();
        for schema in schemas {
            let node = crate::models::schema_node::to_node(&schema);
            assert_eq!(node.node_type, "schema");
            assert!(node.properties.get("isCore").unwrap().as_bool().unwrap());
        }
    }

    /// ADR-076 standing check: `TaskStatus`'s named variants and `task.status`'s
    /// seed `core_values` must stay consistent in both directions.
    ///
    /// A one-time audit only proves correctness at the moment it runs — this is
    /// what catches the *next* drift, e.g. a future `TaskStatus` variant added
    /// without a matching schema update, or vice versa, before it repeats the
    /// `ai-chat.status` incident (enabling enum validation broke 16 daemon
    /// tests because the schema's declared vocabulary and the code writing
    /// status values had silently drifted apart).
    #[test]
    fn test_task_status_variants_match_core_values_bidirectionally() {
        use crate::models::TaskStatus;

        let schemas = get_core_schemas();
        let task = schemas.iter().find(|s| s.envelope.id == "task").unwrap();
        let status_field = task.get_field("status").expect("task schema has status");
        let core_value_strings: Vec<&str> = status_field
            .core_values
            .as_ref()
            .expect("status field has core_values")
            .iter()
            .map(|ev| ev.value.as_str())
            .collect();

        // Every named TaskStatus variant (everything but the User(_) catch-all)
        // must have a corresponding core_values entry.
        for variant in &TaskStatus::CORE {
            assert!(
                core_value_strings.contains(&variant.as_str()),
                "TaskStatus::{:?} (\"{}\") has no matching entry in task.status's core_values \
                 ({:?}) — add it to core_schemas.rs's seed definition.",
                variant,
                variant.as_str(),
                core_value_strings
            );
        }

        // Every core_values entry must round-trip through TaskStatus::from_value
        // to a NAMED variant, not fall through to the User(_) catch-all — a
        // core_values entry with no corresponding variant is exactly the
        // reverse drift (schema declares a value the type doesn't know as a
        // first-class variant).
        for value in &core_value_strings {
            let parsed = TaskStatus::from_value(value);
            assert!(
                parsed.is_core(),
                "task.status's core_values entry '{}' does not parse to a named TaskStatus \
                 variant (got TaskStatus::User(_)) — add a matching variant to nodespace-types' TaskStatus \
                 or remove the stray core_values entry.",
                value
            );
        }

        assert_eq!(
            status_field.default,
            Some(serde_json::json!(TaskStatus::default())),
            "the schema default and TaskStatus::default() must agree"
        );
    }

    /// The `ProjectStatus` sibling of the task status check above:
    /// `project.status`'s `core_values` are exactly the named variants, in
    /// order, and its default is the enum's default.
    #[test]
    fn test_project_status_variants_match_core_values_bidirectionally() {
        use crate::models::ProjectStatus;

        let schemas = get_core_schemas();
        let project = schemas.iter().find(|s| s.envelope.id == "project").unwrap();
        let status_field = project
            .get_field("status")
            .expect("project schema has status");
        let core_values: Vec<&str> = status_field
            .core_values
            .as_ref()
            .expect("status field has core_values")
            .iter()
            .map(|ev| ev.value.as_str())
            .collect();

        assert_eq!(
            core_values,
            ProjectStatus::CORE
                .iter()
                .map(ProjectStatus::as_str)
                .collect::<Vec<_>>(),
            "project.status's core_values and ProjectStatus's named variants must list the same values"
        );
        for value in &core_values {
            assert!(
                ProjectStatus::from_value(value).is_core(),
                "project.status's core_values entry '{value}' parses to ProjectStatus::User(_)"
            );
        }
        assert_eq!(
            status_field.default,
            Some(serde_json::json!(ProjectStatus::default())),
            "the schema default and ProjectStatus::default() must agree"
        );
    }

    /// The `Priority` sibling of the ADR-076 status drift check above, run
    /// for every core type that shares the scale.
    ///
    /// Each type's `priority` must list exactly the named variants, in rank
    /// order. A named variant with no `core_values` entry is a value the type
    /// accepts but the schema rejects; a `core_values` entry with no named
    /// variant parses to `Priority::User(_)` — validating fine while reporting
    /// `is_core() == false`, so it is silently treated as a user extension of
    /// the very field that declares it, and sorts after the whole scale. The
    /// order is pinned too, so every type's picker lists the scale the same
    /// way the query service ranks it.
    #[test]
    fn test_priority_variants_match_core_values_bidirectionally() {
        use crate::models::Priority;

        let expected: Vec<&str> = [
            Priority::Highest,
            Priority::High,
            Priority::Medium,
            Priority::Low,
            Priority::Lowest,
        ]
        .iter()
        .map(|p| p.as_str())
        .collect();

        let schemas = get_core_schemas();
        for node_type in Priority::NODE_TYPES.map(|core| core.as_str()) {
            let schema = schemas
                .iter()
                .find(|s| s.envelope.id == node_type)
                .unwrap_or_else(|| panic!("no core schema for '{}'", node_type));
            let priority_field = schema
                .get_field("priority")
                .unwrap_or_else(|| panic!("{} schema has priority", node_type));
            let core_value_strings: Vec<&str> = priority_field
                .core_values
                .as_ref()
                .expect("priority field has core_values")
                .iter()
                .map(|ev| ev.value.as_str())
                .collect();

            assert_eq!(
                core_value_strings, expected,
                "{}.priority's core_values must be exactly the named Priority variants \
                 in rank order — update core_schemas.rs or nodespace-types' Priority so they agree.",
                node_type
            );
        }
    }

    /// The other direction of the check above: a core type that declares a
    /// `priority` field must be listed in `Priority::NODE_TYPES`. Otherwise
    /// its field would silently sort as text while looking like the shared
    /// scale — the divergence `project.priority` once had. Adding a core type
    /// with a deliberately different scale is fine, but it has to be a
    /// decision made here, not drift.
    #[test]
    fn test_every_core_priority_field_uses_the_shared_scale() {
        use crate::models::Priority;

        for schema in get_core_schemas() {
            if schema.get_field("priority").is_some() {
                assert!(
                    Priority::applies_to(&schema.envelope.id),
                    "core schema '{}' declares `priority` but is not in \
                     Priority::NODE_TYPES — add it there (and align its core_values), \
                     or document why its scale differs.",
                    schema.envelope.id
                );
            }
        }
    }

    /// The typed wire structs promote exactly the fields each core type's
    /// schema declares — no more, no fewer. `promoted_fields` is the single
    /// list the conversion, the CLI and the agent use, so a field added to a
    /// core schema without it would travel in `properties` and be invisible
    /// to every typed reader, and a stale entry would strip a field that no
    /// longer exists. (The frontend's `TYPED_CORE_FIELDS` is generated from this
    /// same list.)
    #[test]
    fn promoted_fields_match_each_typed_core_schema() {
        let schemas = get_core_schemas();
        for node_type in ["task", "person", "project", "query"] {
            let schema = schemas
                .iter()
                .find(|s| s.envelope.id == node_type)
                .unwrap_or_else(|| panic!("core schema '{}' missing", node_type));
            let mut declared: Vec<&str> = schema.fields.iter().map(|f| f.name.as_str()).collect();
            let mut promoted: Vec<&str> = crate::models::promoted_fields(node_type)
                .iter()
                .map(|field| field.storage)
                .collect();
            declared.sort_unstable();
            promoted.sort_unstable();
            assert_eq!(
                promoted, declared,
                "promoted_fields('{}') must list exactly the core schema's fields",
                node_type
            );
        }
    }
}
