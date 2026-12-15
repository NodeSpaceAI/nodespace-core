//! The upgrade steps: the only code that carries data from an older built-in
//! shape to a newer one. Step N takes a database at level N-1 to level N, and
//! only the upgrade runner ([`super::upgrade_if_needed`]) runs it.
//!
//! A step runs in its own transaction, which the runner commits after writing
//! the new level and hash as its last write. It is safe to run twice: it sets
//! values, inserts what is missing and deletes what is present, and never
//! increments. It moves only the data its change-log entries name, and leaves
//! seeded content a person edited as theirs. The shape-record gate fails when
//! a `migrate` or `rebuild` change above the floor has no step, or a step names
//! no such change ([`crate::shape_record::change_log::step_problems`]). A step
//! at or below the floor is deleted in the release that raises it.
//!
//! The daemon's upgrade tests run every step against each fixture database in
//! `shape-record/fixtures/`, made by running an earlier release
//! (`bun run upgrade:fixtures`), and the gate fails while step N has no
//! fixture of the newest release below level N
//! ([`crate::shape_record::gate::fixture_problems`]).

use anyhow::{Context, Result};
use futures::future::BoxFuture;

use crate::models::{AI_CHAT_ACP_PROJECT, AI_CHAT_ACP_TASK, AI_CHAT_WROTE};
use crate::shape_record::change_log::StepRef;

/// What a step returns when it runs: the number of rows it changed, for the
/// daemon log.
pub type StepFuture<'c> = BoxFuture<'c, Result<u64>>;

/// One upgrade step.
#[derive(Clone, Copy)]
pub struct Step {
    /// The level the step takes a database to, from the level below it.
    pub level: u32,
    /// The ids of the change-log entries the step implements.
    pub entries: &'static [&'static str],
    /// Moves the data, on the connection of the step's transaction.
    pub run: for<'c> fn(&'c libsql::Connection) -> StepFuture<'c>,
}

/// The steps this build carries, by level. Empty while the floor is the
/// build's own level.
pub const STEPS: &[Step] = &[
    Step {
        level: 3,
        entries: &[
            "skill-replaces-within-scope",
            "replies-are-comments",
            "task-needs-input-status",
            "acp-chat-project-link",
            "acp-chat-task-link",
            "terminal-chat-wrote-link",
            "capture-is-one-setting",
        ],
        run: level_three,
    },
    Step {
        level: 4,
        entries: &["decision-shapes-design-pages"],
        run: level_four,
    },
];

/// Level 4: the `decision` schema declares `shapes`, the link from a decision
/// to each design page it shapes.
fn level_four(conn: &libsql::Connection) -> StepFuture<'_> {
    Box::pin(async move { declare_schema_relationship(conn, "decision", "shapes").await })
}

/// Level 3: the seven `migrate` changes the release after 0.3.17 ships, one
/// after the other in the step's transaction.
fn level_three(conn: &libsql::Connection) -> StepFuture<'_> {
    Box::pin(async move {
        let declared = declare_skill_replacement(conn).await?;
        let replies = replies_become_comments(conn).await?;
        let needs_input = add_task_needs_input(conn).await?;
        let acp_project =
            declare_schema_relationship(conn, "ai-chat-acp", AI_CHAT_ACP_PROJECT).await?;
        let acp_task = declare_schema_relationship(conn, "ai-chat-acp", AI_CHAT_ACP_TASK).await?;
        let terminal_wrote =
            declare_schema_relationship(conn, "ai-chat-pty", AI_CHAT_WROTE).await?;
        let capture = capture_is_one_setting(conn).await?;
        Ok(declared + replies + needs_input + acp_project + acp_task + terminal_wrote + capture)
    })
}

/// The id of the settings node every database seeds.
const DATABASE_SETTINGS_ID: &str = nodespace_types::DATABASE_SETTINGS_NODE_ID;

/// Level 3: capture is one setting, whether a finished session's transcript
/// is saved. A database that had capture enabled at the `full` level keeps
/// saving transcripts; every other database saves none, so its
/// `capture_enabled` becomes false. The settings node loses `capture_content`,
/// and the stored `database-settings` schema loses that field and takes this
/// build's label and description for `capture_enabled`. A settings node that
/// holds neither key is left as it is. The stored schema still declaring
/// `capture_content` is what says the settings node is not converted yet: a
/// node with `capture_enabled` and no `capture_content` is otherwise one that
/// already is, and a second run leaves it alone.
async fn capture_is_one_setting(conn: &libsql::Connection) -> Result<u64> {
    let now = chrono::Utc::now().to_rfc3339();
    let mut changed = 0;
    if !stored_schema_declares_capture_content(conn).await? {
        return Ok(0);
    }

    let mut rows = conn
        .query(
            "SELECT properties FROM node WHERE id = ?1",
            libsql::params![DATABASE_SETTINGS_ID],
        )
        .await
        .context("Failed to read the settings node")?;
    let stored: Option<String> = match rows.next().await? {
        Some(row) => Some(
            row.get(0)
                .context("Failed to read the settings properties")?,
        ),
        None => None,
    };
    drop(rows);
    if let Some(raw) = stored {
        let mut props: serde_json::Value =
            serde_json::from_str(&raw).context("The settings properties are not JSON")?;
        if let Some(bucket) = props
            .get_mut("database-settings")
            .and_then(|b| b.as_object_mut())
        {
            let enabled = bucket.get("capture_enabled").and_then(|v| v.as_bool());
            let content = bucket.remove("capture_content");
            let saves_transcript =
                enabled == Some(true) && content.as_ref().and_then(|v| v.as_str()) == Some("full");
            if enabled == Some(true) && !saves_transcript {
                bucket.insert("capture_enabled".to_string(), serde_json::json!(false));
            }
            if content.is_some() || (enabled == Some(true) && !saves_transcript) {
                conn.execute(
                    "UPDATE node SET properties = ?2, version = version + 1, modified_at = ?3 \
                     WHERE id = ?1",
                    libsql::params![
                        DATABASE_SETTINGS_ID,
                        serde_json::to_string(&props)?,
                        now.clone()
                    ],
                )
                .await
                .context("Failed to update the settings node")?;
                changed += 1;
            }
        }
    }

    changed += capture_field_in_stored_schema(conn, &now).await?;
    Ok(changed)
}

/// Whether the stored `database-settings` schema still declares
/// `capture_content`.
async fn stored_schema_declares_capture_content(conn: &libsql::Connection) -> Result<bool> {
    let mut rows = conn
        .query(
            "SELECT properties FROM node WHERE id = 'database-settings'",
            (),
        )
        .await
        .context("Failed to read the stored database-settings schema")?;
    let Some(row) = rows.next().await? else {
        return Ok(false);
    };
    let raw: String = row.get(0)?;
    let props: serde_json::Value = serde_json::from_str(&raw)
        .context("The stored database-settings schema properties are not JSON")?;
    Ok(props
        .get("fields")
        .and_then(|f| f.as_array())
        .is_some_and(|fields| {
            fields
                .iter()
                .any(|f| f.get("name").and_then(|n| n.as_str()) == Some("capture_content"))
        }))
}

/// Remove `capture_content` from the stored `database-settings` schema and
/// replace its `capture_enabled` field with this build's.
async fn capture_field_in_stored_schema(conn: &libsql::Connection, now: &str) -> Result<u64> {
    let shipped = crate::models::core_schemas::get_core_schemas()
        .into_iter()
        .find(|schema| schema.envelope.id == "database-settings")
        .and_then(|schema| {
            schema
                .fields
                .into_iter()
                .find(|f| f.name == "capture_enabled")
        })
        .context("the core database-settings schema declares no 'capture_enabled'")?;
    let mut rows = conn
        .query(
            "SELECT properties FROM node WHERE id = 'database-settings'",
            (),
        )
        .await
        .context("Failed to read the stored database-settings schema")?;
    let Some(row) = rows.next().await? else {
        return Ok(0);
    };
    let raw: String = row.get(0)?;
    drop(rows);
    let mut props: serde_json::Value = serde_json::from_str(&raw)
        .context("The stored database-settings schema properties are not JSON")?;
    let Some(fields) = props.get_mut("fields").and_then(|v| v.as_array_mut()) else {
        return Ok(0);
    };
    let before = fields.clone();
    fields.retain(|f| f.get("name").and_then(|n| n.as_str()) != Some("capture_content"));
    let shipped = serde_json::to_value(&shipped)?;
    if let Some(field) = fields
        .iter_mut()
        .find(|f| f.get("name").and_then(|n| n.as_str()) == Some("capture_enabled"))
    {
        for key in ["friendlyName", "description"] {
            if let Some(value) = shipped.get(key) {
                field[key] = value.clone();
            }
        }
    }
    if *fields == before {
        return Ok(0);
    }
    conn.execute(
        "UPDATE node SET properties = ?1, version = version + 1, modified_at = ?2 \
         WHERE id = 'database-settings'",
        libsql::params![serde_json::to_string(&props)?, now],
    )
    .await
    .context("Failed to update the stored database-settings schema")?;
    Ok(1)
}

/// Declare `relationship_name` (the ACP chat's `project` or `task`, the
/// terminal chat's `wrote`, the decision's `shapes`) on the stored core schema
/// `schema_id`. No node holds such an edge yet, so no other row changes.
async fn declare_schema_relationship(
    conn: &libsql::Connection,
    schema_id: &str,
    relationship_name: &str,
) -> Result<u64> {
    let schemas = crate::models::core_schemas::get_core_schemas();
    let relationship = schemas
        .iter()
        .find(|schema| schema.envelope.id == schema_id)
        .and_then(|schema| {
            schema
                .relationships
                .iter()
                .find(|rel| rel.name == relationship_name)
        })
        .with_context(|| {
            format!("the core {schema_id} schema declares no '{relationship_name}'")
        })?;
    let now = chrono::Utc::now().to_rfc3339();
    declare_core_relationship(conn, schema_id, relationship, &now).await
}

/// Insert the declaration row of `relationship` on the stored core schema
/// `schema_id` where it is missing, and raise the schema node's version.
/// Opening a database never adds a declaration to a core schema it already
/// holds, so a relationship a core schema gains is declared here. Returns the
/// rows added.
async fn declare_core_relationship(
    conn: &libsql::Connection,
    schema_id: &str,
    relationship: &crate::models::schema::SchemaRelationship,
    now: &str,
) -> Result<u64> {
    let out_node = crate::db::sqlite_store::declaration_out_node(schema_id, relationship);
    let added = conn
        .execute(
            "INSERT INTO relationship (id, in_node, out_node, relationship_type, \
             reverse_relationship_type, properties, version, created_at, modified_at) \
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7 \
             WHERE EXISTS (SELECT 1 FROM node WHERE id = ?2) \
             AND NOT EXISTS (SELECT 1 FROM relationship \
                             WHERE in_node = ?2 AND relationship_type = ?4)",
            libsql::params![
                uuid::Uuid::new_v4().to_string(),
                schema_id,
                out_node,
                relationship.name.clone(),
                relationship.reverse_name.clone(),
                serde_json::to_string(relationship)?,
                now
            ],
        )
        .await
        .with_context(|| {
            format!(
                "Failed to declare '{}' on the {schema_id} schema",
                relationship.name
            )
        })?;
    if added > 0 {
        conn.execute(
            "UPDATE node SET version = version + 1, modified_at = ?2 WHERE id = ?1",
            libsql::params![schema_id, now],
        )
        .await
        .with_context(|| format!("Failed to record the {schema_id} schema's new declaration"))?;
    }
    Ok(added)
}

/// Level 3: add `needs_input` to the stored `task` schema's `status` field,
/// declare `waiting_on` on the `task` schema, and bring the stored `issue`
/// schema's `status` description into step with this build. Preserves any
/// `userValues` the user added (deduplicating `needs_input` if it had been
/// added as a user value) and leaves every other field and node untouched.
async fn add_task_needs_input(conn: &libsql::Connection) -> Result<u64> {
    let schemas = crate::models::core_schemas::get_core_schemas();
    let task_schema = schemas
        .iter()
        .find(|schema| schema.envelope.id == "task")
        .context("this build declares no core task schema")?;
    let issue_schema = schemas
        .iter()
        .find(|schema| schema.envelope.id == "issue")
        .context("this build declares no core issue schema")?;
    let now = chrono::Utc::now().to_rfc3339();
    let mut changed = 0;

    // 1. Update `task` schema's `status` field (coreValues + description).
    let shipped_task_status = task_schema
        .fields
        .iter()
        .find(|f| f.name == "status")
        .context("the core task schema declares no 'status' field")?;
    changed += sync_core_status_field(conn, "task", shipped_task_status, &now).await?;

    // 2. Declare `waiting_on` on the stored `task` schema where missing.
    let waiting_on = task_schema
        .relationships
        .iter()
        .find(|rel| rel.name == crate::models::TASK_WAITING_ON)
        .context("the core task schema declares no 'waiting_on'")?;
    changed += declare_core_relationship(conn, "task", waiting_on, &now).await?;

    // 3. Update `issue` schema's `status` field description to match this build.
    let shipped_issue_status = issue_schema
        .fields
        .iter()
        .find(|f| f.name == "status")
        .context("the core issue schema declares no 'status' field")?;
    changed += sync_core_status_field(conn, "issue", shipped_issue_status, &now).await?;

    Ok(changed)
}

/// Bring the stored `status` field of core schema `schema_id` into step with
/// `shipped` (`coreValues` and `description`), preserving any `userValues`
/// that do not collide with the new core values.
async fn sync_core_status_field(
    conn: &libsql::Connection,
    schema_id: &str,
    shipped: &crate::models::SchemaField,
    now: &str,
) -> Result<u64> {
    let mut rows = conn
        .query(
            "SELECT properties FROM node WHERE id = ?1",
            libsql::params![schema_id],
        )
        .await
        .with_context(|| format!("Failed to read stored '{schema_id}' schema"))?;
    let Some(row) = rows
        .next()
        .await
        .with_context(|| format!("Failed to read stored '{schema_id}' schema"))?
    else {
        return Ok(0);
    };
    let raw: String = row
        .get(0)
        .with_context(|| format!("Failed to read '{schema_id}' schema properties"))?;
    drop(rows);

    let mut props: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("Stored '{schema_id}' schema properties are not JSON"))?;
    let Some(fields) = props.get_mut("fields").and_then(|v| v.as_array_mut()) else {
        return Ok(0);
    };
    let Some(status_field) = fields
        .iter_mut()
        .find(|f| f.get("name").and_then(|n| n.as_str()) == Some("status"))
        .and_then(|f| f.as_object_mut())
    else {
        return Ok(0);
    };

    let shipped_value = serde_json::to_value(shipped)?;
    let shipped_core_values = shipped_value.get("coreValues").cloned();
    let shipped_description = shipped_value.get("description").cloned();
    let mut updated = false;

    if let Some(core_values) = shipped_core_values {
        if status_field.get("coreValues") != Some(&core_values) {
            // Remove any user value that is now a core value so the vocabulary
            // stays duplicate-free.
            if let Some(core_names) = core_values.as_array() {
                let names: std::collections::HashSet<&str> = core_names
                    .iter()
                    .filter_map(|v| v.get("value").and_then(|s| s.as_str()))
                    .collect();
                if let Some(user_values) = status_field
                    .get_mut("userValues")
                    .and_then(|v| v.as_array_mut())
                {
                    user_values.retain(|v| {
                        v.get("value")
                            .and_then(|s| s.as_str())
                            .is_none_or(|name| !names.contains(name))
                    });
                }
            }
            status_field.insert("coreValues".to_string(), core_values);
            updated = true;
        }
    }
    if let Some(description) = shipped_description {
        if status_field.get("description") != Some(&description) {
            status_field.insert("description".to_string(), description);
            updated = true;
        }
    }
    if !updated {
        return Ok(0);
    }
    let next_raw = serde_json::to_string(&props)?;
    conn.execute(
        "UPDATE node SET properties = ?2, version = version + 1, modified_at = ?3 WHERE id = ?1",
        libsql::params![schema_id, next_raw, now],
    )
    .await
    .with_context(|| format!("Failed to update stored '{schema_id}' schema"))?;
    Ok(1)
}

/// The relationships level 3 declares on the core `skill` schema. Opening a
/// database creates only the core schemas it lacks and never rewrites the
/// declarations of one it holds, so only this step gives an existing database
/// the declarations a database created at level 3 is seeded with.
const SKILL_REPLACEMENT_DECLARATIONS: [&str; 2] =
    [crate::models::SKILL_REPLACES, crate::models::SKILL_SCOPE];

/// Level 3: declare `replaces` and `scope` on the stored `skill` schema, as
/// seeding declares them on a new database: one relationship row each, from
/// the schema node, with the declaration as its properties. A declaration
/// already there is left as it is. The schema node's version goes up when a
/// declaration is added, as every write of a schema's declarations does.
fn declare_skill_replacement(conn: &libsql::Connection) -> StepFuture<'_> {
    Box::pin(async move {
        let schema_id = crate::models::SKILL_NODE_TYPE;
        let skill = crate::models::core_schemas::get_core_schemas()
            .into_iter()
            .find(|schema| schema.envelope.id == schema_id)
            .context("this build declares no core skill schema")?;
        let now = chrono::Utc::now().to_rfc3339();
        let mut added = 0;
        for name in SKILL_REPLACEMENT_DECLARATIONS {
            let declaration = skill
                .relationships
                .iter()
                .find(|rel| rel.name == name)
                .with_context(|| format!("the core skill schema declares no '{name}'"))?;
            let out_node = crate::db::sqlite_store::declaration_out_node(schema_id, declaration);
            added += conn
                .execute(
                    "INSERT INTO relationship (id, in_node, out_node, relationship_type, \
                     reverse_relationship_type, properties, version, created_at, modified_at) \
                     SELECT ?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7 \
                     WHERE EXISTS (SELECT 1 FROM node WHERE id = ?2) \
                     AND NOT EXISTS (SELECT 1 FROM relationship \
                                     WHERE in_node = ?2 AND relationship_type = ?4)",
                    libsql::params![
                        uuid::Uuid::new_v4().to_string(),
                        schema_id,
                        out_node,
                        declaration.name.clone(),
                        declaration.reverse_name.clone(),
                        serde_json::to_string(declaration)?,
                        now.clone()
                    ],
                )
                .await
                .with_context(|| format!("Failed to declare '{name}' on the skill schema"))?;
        }
        if added > 0 {
            conn.execute(
                "UPDATE node SET version = version + 1, modified_at = ?2 WHERE id = ?1",
                libsql::params![schema_id, now],
            )
            .await
            .context("Failed to record the skill schema's new declarations")?;
        }
        Ok(added)
    })
}

/// The type a reply had before level 3, which this build no longer has.
const RETIRED_REPLY_TYPE: &str = "comment-reply";

/// Level 3: a reply is a comment with a `reply_to` edge to the comment it
/// replies to, and there is no reply type ("A comment is one type with
/// comment_on or reply_to").
///
/// Each `comment-reply` node under a comment loses its `has_child` edge,
/// gains a `reply_to` edge to that comment, dated when the reply was written,
/// and becomes a `comment`, in that order, so the structural rules a comment
/// declares (a root with no children) hold at the retype. Its id, content,
/// properties, version, times and author links are kept, so it is the same
/// reply, read through its comment as before. A reply under no comment cannot
/// be either and fails the step, which leaves the database as it was. Any
/// other child of a comment, which 0.3.17 allowed, is moved to the root with
/// its subtree, since a comment now takes no children. Each node the step
/// makes a root and that has no title is titled by its text without markdown,
/// as a write that makes a node a root titles it; its embedding is left to
/// the sweep that queues every root with none.
///
/// The stored schemas then become what seeding writes on a new database: the
/// `comment-reply` schema node and the registry rows of its type go, the
/// `comment` schema's declarations are rewritten from this build's (its
/// `comment_on` no longer required alone, its new `reply_to`), raising its
/// version when one changes, and the `comment` type's structural rule rows
/// become a root with no children.
fn replies_become_comments(conn: &libsql::Connection) -> StepFuture<'_> {
    Box::pin(async move {
        let mut changed = 0;
        let is_comment =
            crate::db::schema::is_a_sql("c.node_type", &[crate::models::CoreNodeType::Comment]);
        let mut rows = conn
            .query(
                &format!(
                    "SELECT r.id, c.id, r.created_at FROM node r \
                     JOIN relationship e ON e.out_node = r.id AND e.relationship_type = 'has_child' \
                     JOIN node c ON c.id = e.in_node \
                     WHERE r.node_type = ?1 AND {is_comment} ORDER BY r.id"
                ),
                libsql::params![RETIRED_REPLY_TYPE],
            )
            .await
            .context("Failed to read each reply and its comment")?;
        let mut replies: Vec<(String, String, String)> = Vec::new();
        while let Some(row) = rows.next().await? {
            replies.push((row.get(0)?, row.get(1)?, row.get(2)?));
        }
        drop(rows);
        for (reply, comment, written) in &replies {
            conn.execute(
                "DELETE FROM relationship WHERE out_node = ?1 AND relationship_type = 'has_child'",
                libsql::params![reply.clone()],
            )
            .await
            .context("Failed to take a reply out from under its comment")?;
            conn.execute(
                "INSERT INTO relationship (id, in_node, out_node, relationship_type, \
                 reverse_relationship_type, properties, version, created_at, modified_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, '{}', 1, ?6, ?6)",
                libsql::params![
                    uuid::Uuid::new_v4().to_string(),
                    reply.clone(),
                    comment.clone(),
                    crate::models::REPLY_TO,
                    REPLY_TO_REVERSE,
                    written.clone()
                ],
            )
            .await
            .context("Failed to link a reply to its comment")?;
            changed += conn
                .execute(
                    "UPDATE node SET node_type = ?2 WHERE id = ?1",
                    libsql::params![reply.clone(), crate::models::CoreNodeType::Comment.as_str()],
                )
                .await
                .context("Failed to make a reply a comment")?;
        }
        let mut stranded = conn
            .query(
                "SELECT id FROM node WHERE node_type = ?1 ORDER BY id",
                libsql::params![RETIRED_REPLY_TYPE],
            )
            .await
            .context("Failed to read the replies left")?;
        let mut left = Vec::new();
        while let Some(row) = stranded.next().await? {
            left.push(row.get::<String>(0)?);
        }
        if !left.is_empty() {
            anyhow::bail!(
                "{} repl{} under no comment, so {} cannot become a comment replying to one: {}",
                left.len(),
                if left.len() == 1 { "y is" } else { "ies are" },
                if left.len() == 1 { "it" } else { "they" },
                left.join(", ")
            );
        }
        drop(stranded);

        // Any other child of a comment, which 0.3.17 allowed, goes to the
        // root with what is under it: a comment takes no children now.
        let mut rows = conn
            .query(
                &format!(
                    "SELECT e.out_node FROM relationship e JOIN node c ON c.id = e.in_node \
                     WHERE e.relationship_type = 'has_child' AND {is_comment}"
                ),
                (),
            )
            .await
            .context("Failed to read a comment's other children")?;
        let mut rooted: Vec<String> = replies.iter().map(|(reply, _, _)| reply.clone()).collect();
        while let Some(row) = rows.next().await? {
            rooted.push(row.get(0)?);
        }
        drop(rows);
        changed += conn
            .execute(
                &format!(
                    "DELETE FROM relationship WHERE relationship_type = 'has_child' \
                     AND in_node IN (SELECT c.id FROM node c WHERE {is_comment})"
                ),
                (),
            )
            .await
            .context("Failed to move a comment's other children to the root")?;
        // A root is titled by its text, as every write that makes a node a
        // root titles it; a type titled some other way already has one.
        for id in &rooted {
            let mut rows = conn
                .query(
                    "SELECT content FROM node WHERE id = ?1 AND title IS NULL",
                    libsql::params![id.clone()],
                )
                .await
                .context("Failed to read a new root's text")?;
            let Some(row) = rows.next().await? else {
                continue;
            };
            let title = crate::utils::strip_markdown(&row.get::<String>(0)?);
            drop(rows);
            conn.execute(
                "UPDATE node SET title = ?2 WHERE id = ?1",
                libsql::params![id.clone(), title],
            )
            .await
            .context("Failed to title a new root")?;
        }

        changed += conn
            .execute(
                &format!(
                    "DELETE FROM node WHERE id = ?1 AND {}",
                    crate::db::schema::is_exactly_sql(
                        "node_type",
                        crate::models::CoreNodeType::Schema
                    )
                ),
                libsql::params![RETIRED_REPLY_TYPE],
            )
            .await
            .context("Failed to delete the reply schema")?;
        for table in [
            crate::db::schema::TYPE_ANCESTRY_TABLE,
            crate::db::schema::STRUCTURAL_RULE_TABLE,
        ] {
            let other = if table == crate::db::schema::TYPE_ANCESTRY_TABLE {
                "ancestor"
            } else {
                "target"
            };
            conn.execute(
                &format!("DELETE FROM {table} WHERE node_type = ?1 OR {other} = ?1"),
                libsql::params![RETIRED_REPLY_TYPE],
            )
            .await
            .with_context(|| format!("Failed to delete the reply type's rows from {table}"))?;
        }
        let comment = crate::models::CoreNodeType::Comment.as_str();
        conn.execute(
            &format!(
                "DELETE FROM {} WHERE node_type = ?1",
                crate::db::schema::STRUCTURAL_RULE_TABLE
            ),
            libsql::params![comment],
        )
        .await
        .context("Failed to clear the comment type's structural rules")?;
        conn.execute(
            &format!(
                "INSERT INTO {} (node_type, rule, target) VALUES (?1, ?2, ''), (?1, ?3, '')",
                crate::db::schema::STRUCTURAL_RULE_TABLE
            ),
            libsql::params![
                comment,
                crate::db::schema::structural_rule::CHILDREN_NONE,
                crate::db::schema::structural_rule::MUST_BE_ROOT
            ],
        )
        .await
        .context("Failed to record the comment type's structural rules")?;

        changed += redeclare_core_schema(conn, comment).await?;
        Ok(changed)
    })
}

/// The reverse name of a `reply_to` edge, as the core `comment` schema
/// declares it.
const REPLY_TO_REVERSE: &str = "replied_by";

/// Rewrite the stored structure and declarations of the core schema
/// `schema_id` to this build's, as seeding writes them on a new database: its
/// `children` and `parent` rules are set to the build's, each declaration row
/// that differs is set to the build's and each missing one is inserted. The
/// schema node's version goes up when one changes. Returns the rows changed.
async fn redeclare_core_schema(conn: &libsql::Connection, schema_id: &str) -> Result<u64> {
    let schema = crate::models::core_schemas::get_core_schemas()
        .into_iter()
        .find(|schema| schema.envelope.id == schema_id)
        .with_context(|| format!("this build declares no core '{schema_id}' schema"))?;
    let now = chrono::Utc::now().to_rfc3339();
    let mut changed = conn
        .execute(
            "UPDATE node SET properties = json_set(properties, '$.children', json(?2), \
                                                   '$.parent', json(?3)) \
             WHERE id = ?1 AND (json_extract(properties, '$.children') IS NOT json(?2) \
                                OR json_extract(properties, '$.parent') IS NOT json(?3))",
            libsql::params![
                schema_id,
                serde_json::to_string(&schema.children)?,
                serde_json::to_string(&schema.parent)?
            ],
        )
        .await
        .with_context(|| format!("Failed to set the structure of the '{schema_id}' schema"))?;
    for declaration in &schema.relationships {
        let out_node = crate::db::sqlite_store::declaration_out_node(schema_id, declaration);
        let properties = serde_json::to_string(declaration)?;
        changed += conn
            .execute(
                "UPDATE relationship SET properties = ?3, out_node = ?4, \
                 reverse_relationship_type = ?5, modified_at = ?6, version = version + 1 \
                 WHERE in_node = ?1 AND relationship_type = ?2 \
                 AND (properties IS NOT ?3 OR out_node IS NOT ?4 \
                      OR reverse_relationship_type IS NOT ?5)",
                libsql::params![
                    schema_id,
                    declaration.name.clone(),
                    properties.clone(),
                    out_node,
                    declaration.reverse_name.clone(),
                    now.clone()
                ],
            )
            .await
            .with_context(|| {
                format!("Failed to rewrite '{}' on '{schema_id}'", declaration.name)
            })?;
        changed += conn
            .execute(
                "INSERT INTO relationship (id, in_node, out_node, relationship_type, \
                 reverse_relationship_type, properties, version, created_at, modified_at) \
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7 \
                 WHERE EXISTS (SELECT 1 FROM node WHERE id = ?2) \
                 AND NOT EXISTS (SELECT 1 FROM relationship \
                                 WHERE in_node = ?2 AND relationship_type = ?4)",
                libsql::params![
                    uuid::Uuid::new_v4().to_string(),
                    schema_id,
                    out_node,
                    declaration.name.clone(),
                    declaration.reverse_name.clone(),
                    properties,
                    now.clone()
                ],
            )
            .await
            .with_context(|| {
                format!("Failed to declare '{}' on '{schema_id}'", declaration.name)
            })?;
    }
    if changed > 0 {
        conn.execute(
            "UPDATE node SET version = version + 1, modified_at = ?2 WHERE id = ?1",
            libsql::params![schema_id, now],
        )
        .await
        .with_context(|| format!("Failed to record the '{schema_id}' schema's declarations"))?;
    }
    Ok(changed)
}

/// The steps as the shape-record gate checks them.
pub fn step_refs(steps: &[Step]) -> Vec<StepRef> {
    steps
        .iter()
        .map(|s| StepRef {
            level: s.level,
            entries: s.entries.iter().map(|e| e.to_string()).collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{json, Value};

    use super::*;
    use crate::db::SqliteStore;
    use crate::services::NodeService;

    async fn connect(path: &std::path::Path) -> libsql::Connection {
        libsql::Builder::new_local(path)
            .build()
            .await
            .unwrap()
            .connect()
            .unwrap()
    }

    async fn properties(conn: &libsql::Connection, id: &str) -> Value {
        let mut rows = conn
            .query(
                "SELECT properties FROM node WHERE id = ?1",
                libsql::params![id],
            )
            .await
            .unwrap();
        let raw: String = rows.next().await.unwrap().unwrap().get(0).unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    /// A database as 0.3.17 left it: the settings node holds `enabled` and
    /// `content`, and the stored schema declares `capture_content`.
    async fn database_with(
        dir: &tempfile::TempDir,
        enabled: Option<bool>,
        content: Option<&str>,
    ) -> libsql::Connection {
        let path = dir.path().join("test.db");
        let mut store = Arc::new(SqliteStore::new(path.clone()).await.unwrap());
        drop(NodeService::new(&mut store).await.unwrap());
        drop(store);
        let conn = connect(&path).await;

        let mut bucket = serde_json::Map::new();
        bucket.insert("providers".to_string(), json!([]));
        if let Some(enabled) = enabled {
            bucket.insert("capture_enabled".to_string(), json!(enabled));
        }
        if let Some(content) = content {
            bucket.insert("capture_content".to_string(), json!(content));
        }
        conn.execute(
            "UPDATE node SET properties = ?2 WHERE id = ?1",
            libsql::params![
                DATABASE_SETTINGS_ID,
                json!({ "database-settings": bucket }).to_string()
            ],
        )
        .await
        .unwrap();

        let mut schema = properties(&conn, "database-settings").await;
        let fields = schema["fields"].as_array_mut().unwrap();
        fields.push(json!({ "name": "capture_content", "type": "enum" }));
        for field in fields.iter_mut() {
            if field["name"] == "capture_enabled" {
                field["description"] = json!("Whether a finished terminal session is saved.");
            }
        }
        conn.execute(
            "UPDATE node SET properties = ?1 WHERE id = 'database-settings'",
            libsql::params![schema.to_string()],
        )
        .await
        .unwrap();
        conn
    }

    async fn run(enabled: Option<bool>, content: Option<&str>) -> (Value, Value) {
        let dir = tempfile::TempDir::new().unwrap();
        let conn = database_with(&dir, enabled, content).await;
        capture_is_one_setting(&conn).await.unwrap();
        let settings = properties(&conn, DATABASE_SETTINGS_ID).await;
        let schema = properties(&conn, "database-settings").await;
        (settings["database-settings"].clone(), schema)
    }

    /// Capture enabled at `full` keeps saving transcripts; every other
    /// database saves none, and none keeps `capture_content`.
    #[tokio::test]
    async fn only_capture_enabled_at_full_keeps_saving_transcripts() {
        for (enabled, content, saves) in [
            (Some(true), Some("full"), true),
            (Some(true), Some("summary"), false),
            (Some(true), Some("metadata_only"), false),
            (Some(true), None, false),
            (Some(false), Some("full"), false),
            (Some(false), Some("summary"), false),
        ] {
            let (settings, _) = run(enabled, content).await;
            assert_eq!(
                settings["capture_enabled"],
                json!(saves),
                "enabled {enabled:?} at {content:?}"
            );
            assert!(settings.get("capture_content").is_none());
            assert_eq!(settings["providers"], json!([]));
        }
    }

    /// A database that never set either key stays as it was.
    #[tokio::test]
    async fn a_settings_node_without_capture_keys_is_left_as_it_is() {
        let (settings, _) = run(None, None).await;
        assert_eq!(settings, json!({ "providers": [] }));
    }

    /// The stored schema takes this build's capture field and loses the old
    /// one, and a second run changes nothing.
    #[tokio::test]
    async fn the_stored_schema_loses_capture_content_and_is_not_changed_again() {
        let dir = tempfile::TempDir::new().unwrap();
        let conn = database_with(&dir, Some(true), Some("full")).await;
        assert!(capture_is_one_setting(&conn).await.unwrap() > 0);
        let schema = properties(&conn, "database-settings").await;
        let names: Vec<&str> = schema["fields"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["name"].as_str())
            .collect();
        assert!(!names.contains(&"capture_content"));
        let enabled = schema["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "capture_enabled")
            .unwrap();
        assert!(enabled["description"]
            .as_str()
            .unwrap()
            .contains("transcript"));
        assert_eq!(capture_is_one_setting(&conn).await.unwrap(), 0);
    }
}
